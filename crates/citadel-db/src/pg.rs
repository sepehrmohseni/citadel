//! PostgreSQL through tokio-postgres' simple query protocol, so every value arrives as the text
//! the server renders, the way psql shows it.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures::StreamExt;
use futures::future::BoxFuture;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Sleep, timeout};
use tokio_postgres::config::SslMode;
use tokio_postgres::error::{ErrorPosition, SqlState};
use tokio_postgres::{AsyncMessage, CancelToken, Client, Config, Connection, NoTls};
use tokio_postgres::{SimpleQueryMessage, SimpleQueryRow, SimpleQueryStream};

use crate::quote::pg_literal;
use crate::tls::PgTls;
use crate::{
    CATALOG_TIMEOUT, Collector, Column, ColumnInfo, DbError, Dialer, Info, Limits,
    MAX_CATALOG_ROWS, Outcome, PING_TIMEOUT, Params, Result, ResultSet, ServerError, Stream,
    TableInfo, TlsMode, cell, chain, guess_numeric,
};

/// How many notices one statement keeps; a loop that raises millions must not exhaust memory.
const MAX_NOTICES: usize = 200;
const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a cancel request waits for the server to hang up, which it does once it has acted.
const CANCEL_DRAIN: Duration = Duration::from_secs(3);

pub(crate) struct Pg {
    client: Client,
    notices: mpsc::Receiver<String>,
    driver: JoinHandle<()>,
    version: String,
    tls: Option<PgTls>,
    /// The last statement failed, perhaps because the server ended the session.
    suspect: bool,
}

impl Pg {
    pub(crate) fn connect<'a>(params: &'a Params, dial: &'a Dialer) -> BoxFuture<'a, Result<Self>> {
        Box::pin(async move {
            let mut config = Config::new();
            config.user(&params.user).application_name("Citadel");
            if let Some(pw) = params.password.as_deref() {
                config.password(pw);
            }
            if let Some(db) = params.database.as_deref().filter(|d| !d.is_empty()) {
                config.dbname(db);
            }
            if params.read_only {
                // Every transaction of the session starts read-only; the server refuses writes, even
                // those hidden in functions.
                config.options("-c default_transaction_read_only=on");
            }
            let tls = match params.tls {
                TlsMode::Off => None,
                mode => Some(PgTls::new(mode, &params.host)?),
            };
            config.ssl_mode(if tls.is_some() {
                SslMode::Require
            } else {
                SslMode::Disable
            });
            let stream = dial().await.map_err(|e| DbError::Connect(e.to_string()))?;
            let (client, version, notices, driver) = match &tls {
                Some(t) => start(config.connect_raw(stream, t.clone()).await)?,
                None => start(config.connect_raw(stream, NoTls).await)?,
            };
            Ok(Self {
                client,
                notices,
                driver,
                version,
                tls,
                suspect: false,
            })
        })
    }

    pub(crate) fn cancel_handle(&self, dial: &Dialer) -> Cancel {
        Cancel {
            token: self.client.cancel_token(),
            dial: dial.clone(),
            tls: self.tls.clone(),
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.client.is_closed()
    }

    /// Whether the connection still works. The connection task sees the server hang up, but
    /// after a failed statement the hang-up may still be on its way, so ask with an empty query
    /// (answered even inside a failed transaction).
    pub(crate) fn healthy<'a>(&'a mut self) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if self.client.is_closed() {
                return false;
            }
            if !self.suspect {
                return true;
            }
            self.suspect = false;
            matches!(
                timeout(PING_TIMEOUT, query(&self.client, "")).await,
                Ok(Ok(_))
            )
        })
    }

    /// Ends the session politely, then stops the connection task if the server does not answer.
    pub(crate) fn close(self) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Self { client, driver, .. } = self;
            drop(client);
            let mut driver = driver;
            if timeout(Duration::from_secs(3), &mut driver).await.is_err() {
                driver.abort();
            }
        })
    }

    pub(crate) fn run<'a>(
        &'a mut self,
        sql: &'a str,
        limits: Limits,
        cancel_ok: bool,
        canceller: &'a crate::Canceller,
    ) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            // Notices left from an earlier statement or a catalog lookup belong to nobody now.
            while self.notices.try_recv().is_ok() {}
            let mut out = Outcome::default();
            if let Some(refusal) = copy_stdio(sql) {
                out.error = Some(ServerError {
                    message: refusal.to_owned(),
                    ..ServerError::default()
                });
                return out;
            }
            let stream = match query_raw(&self.client, sql).await {
                Ok(s) => s,
                Err(e) => {
                    out.error = Some(server_error(&e));
                    self.suspect = true;
                    return out;
                }
            };
            let mut stream = std::pin::pin!(stream);
            let mut current: Option<Collector> = None;
            let mut stopped = false;
            while let Some(message) = stream.next().await {
                match message {
                    Ok(SimpleQueryMessage::RowDescription(columns)) => {
                        if let Some(c) = current.take() {
                            out.sets.push(c.finish(None));
                        }
                        let columns = columns
                            .iter()
                            .map(|c| Column {
                                name: c.name().to_owned(),
                                ..Column::default()
                            })
                            .collect();
                        current = Some(Collector::new(columns, limits.rows));
                    }
                    Ok(SimpleQueryMessage::Row(row)) => {
                        let Some(c) = current.as_mut() else {
                            continue;
                        };
                        if c.full() {
                            continue;
                        }
                        if !c.push(values(&row)) && cancel_ok && !stopped {
                            // The rest would only be thrown away; stop the server sending it. This is
                            // awaited here so the request cannot reach the server after the next
                            // statement has started.
                            stopped = true;
                            if let Err(e) = canceller.cancel().await {
                                tracing::debug!(error = %e, "could not stop a cut-off query");
                            }
                        }
                    }
                    Ok(SimpleQueryMessage::CommandComplete(n)) => {
                        let set = match current.take() {
                            Some(c) => c.finish(Some(n)),
                            None => ResultSet {
                                count: Some(n),
                                ..ResultSet::default()
                            },
                        };
                        out.sets.push(set);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let ours = stopped && e.code() == Some(&SqlState::QUERY_CANCELED);
                        if !ours {
                            out.error = Some(server_error(&e));
                        }
                        break;
                    }
                }
            }
            if let Some(c) = current.take() {
                out.sets.push(c.finish(None));
            }
            for set in &mut out.sets {
                guess_numeric(set);
            }
            while let Ok(n) = self.notices.try_recv() {
                out.notices.push(n);
            }
            self.suspect = out.error.is_some();
            out
        })
    }

    fn rows<'a>(&'a self, sql: &'a str) -> BoxFuture<'a, Result<Vec<Vec<Option<String>>>>> {
        Box::pin(async move {
            let messages = match timeout(CATALOG_TIMEOUT, query(&self.client, sql)).await {
                Ok(r) => r.map_err(|e| {
                    if e.is_closed() {
                        DbError::Closed(chain(&e))
                    } else {
                        DbError::Server(server_error(&e))
                    }
                })?,
                Err(_) => return Err(DbError::Timeout(CATALOG_TIMEOUT.as_secs())),
            };
            let mut out = Vec::new();
            for m in messages {
                if let SimpleQueryMessage::Row(row) = m {
                    if out.len() >= MAX_CATALOG_ROWS {
                        break;
                    }
                    out.push(
                        (0..row.len())
                            .map(|i| row.try_get(i).ok().flatten().map(str::to_owned))
                            .collect(),
                    );
                }
            }
            Ok(out)
        })
    }

    pub(crate) fn info<'a>(&'a mut self, read_only: bool) -> BoxFuture<'a, Result<Info>> {
        Box::pin(async move {
            let rows = self
                .rows("SELECT current_database(), current_schema(), current_user")
                .await?;
            let row = rows.into_iter().next().unwrap_or_default();
            let get = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
            Ok(Info {
                engine: crate::Engine::Postgres,
                version: format!("PostgreSQL {}", self.version).trim().to_owned(),
                database: get(0),
                schema: get(1),
                user: get(2),
                read_only,
            })
        })
    }

    pub(crate) fn databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let rows = self
                .rows(
                    "SELECT datname FROM pg_catalog.pg_database \
                     WHERE datallowconn AND NOT datistemplate ORDER BY datname",
                )
                .await?;
            Ok(first_column(rows))
        })
    }

    pub(crate) fn schemas<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let rows = self
                .rows(
                    "SELECT nspname FROM pg_catalog.pg_namespace \
                     WHERE nspname !~ '^pg_(toast|temp_|toast_temp_)' \
                     ORDER BY nspname IN ('pg_catalog', 'information_schema'), nspname",
                )
                .await?;
            Ok(first_column(rows))
        })
    }

    pub(crate) fn tables<'a>(
        &'a mut self,
        schema: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TableInfo>>> {
        Box::pin(async move {
            let sql = format!(
                "SELECT c.relname, c.relkind, c.reltuples::bigint, \
                   CASE WHEN c.relkind IN ('r', 'm', 'p') \
                     THEN pg_catalog.pg_total_relation_size(c.oid) END, \
                   pg_catalog.obj_description(c.oid, 'pg_class') \
                 FROM pg_catalog.pg_class c \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {} AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                 ORDER BY c.relname",
                pg_literal(schema)
            );
            let rows = self.rows(&sql).await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    let mut r = r.into_iter();
                    let name = r.next().flatten()?;
                    let kind = match r.next().flatten().as_deref() {
                        Some("v") => "view",
                        Some("m") => "materialized view",
                        Some("f") => "foreign table",
                        _ => "table",
                    };
                    let rows = r.next().flatten().and_then(|v| v.parse::<i64>().ok());
                    let bytes = r.next().flatten().and_then(|v| v.parse::<i64>().ok());
                    let comment = r.next().flatten();
                    Some(TableInfo {
                        name,
                        kind: kind.to_owned(),
                        // reltuples is -1 (or 0 before PostgreSQL 14) until the table is analysed.
                        rows: rows.filter(|n| *n >= 0),
                        bytes,
                        comment,
                    })
                })
                .collect())
        })
    }

    pub(crate) fn columns<'a>(
        &'a mut self,
        schema: &'a str,
        table: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ColumnInfo>>> {
        Box::pin(async move {
            let only = table
                .map(|t| format!(" AND c.relname = {}", pg_literal(t)))
                .unwrap_or_default();
            let sql = format!(
                "SELECT c.relname, a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), \
                   NOT a.attnotnull, pg_catalog.pg_get_expr(d.adbin, d.adrelid), \
                   EXISTS (SELECT 1 FROM pg_catalog.pg_index i \
                     WHERE i.indrelid = c.oid AND i.indisprimary AND a.attnum = ANY (i.indkey)) \
                 FROM pg_catalog.pg_attribute a \
                 JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
                 LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE n.nspname = {} AND c.relkind IN ('r', 'p', 'v', 'm', 'f') \
                   AND a.attnum > 0 AND NOT a.attisdropped{only} \
                 ORDER BY c.relname, a.attnum",
                pg_literal(schema)
            );
            let rows = self.rows(&sql).await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    let mut r = r.into_iter();
                    Some(ColumnInfo {
                        table: r.next().flatten()?,
                        name: r.next().flatten()?,
                        data_type: r.next().flatten().unwrap_or_default(),
                        nullable: r.next().flatten().as_deref() == Some("t"),
                        default: r.next().flatten(),
                        primary_key: r.next().flatten().as_deref() == Some("t"),
                    })
                })
                .collect())
        })
    }
}

// tokio-postgres' futures borrow the client. Awaited directly inside a larger future, rustc
// cannot prove that future `Send` for every lifetime (rust-lang/rust#64552), and the app needs
// `Send` futures. Boxing them here, where the lifetimes are concrete, settles it.

fn query<'a>(
    client: &'a Client,
    sql: &'a str,
) -> BoxFuture<'a, std::result::Result<Vec<SimpleQueryMessage>, tokio_postgres::Error>> {
    Box::pin(client.simple_query(sql))
}

fn query_raw<'a>(
    client: &'a Client,
    sql: &'a str,
) -> BoxFuture<'a, std::result::Result<SimpleQueryStream, tokio_postgres::Error>> {
    Box::pin(client.simple_query_raw(sql))
}

/// Starts the task that drives the connection, and passes notices on to the session.
#[allow(clippy::type_complexity)]
fn start<S, T>(
    connected: std::result::Result<(Client, Connection<S, T>), tokio_postgres::Error>,
) -> Result<(Client, String, mpsc::Receiver<String>, JoinHandle<()>)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (client, mut connection) = connected.map_err(|e| connect_error(&e))?;
    let version = connection
        .parameter("server_version")
        .unwrap_or_default()
        .to_owned();
    let (tx, rx) = mpsc::channel(MAX_NOTICES);
    let driver = tokio::spawn(async move {
        loop {
            match std::future::poll_fn(|cx| connection.poll_message(cx)).await {
                Some(Ok(AsyncMessage::Notice(n))) => {
                    let _ = tx.try_send(notice_text(&n));
                }
                Some(Ok(AsyncMessage::Notification(n))) => {
                    let _ = tx.try_send(format!("NOTIFY {}: {}", n.channel(), n.payload()));
                }
                Some(Ok(_)) => {}
                Some(Err(e)) => {
                    tracing::debug!(error = %chain(&e), "postgres connection ended");
                    break;
                }
                None => break,
            }
        }
    });
    Ok((client, version, rx, driver))
}

fn notice_text(n: &tokio_postgres::error::DbError) -> String {
    let mut s = format!("{}: {}", n.severity(), n.message());
    if let Some(d) = n.detail() {
        s.push_str("\nDETAIL: ");
        s.push_str(d);
    }
    if let Some(h) = n.hint() {
        s.push_str("\nHINT: ");
        s.push_str(h);
    }
    s
}

fn values(row: &SimpleQueryRow) -> Vec<Option<String>> {
    (0..row.len())
        .map(|i| match row.try_get(i) {
            Ok(v) => v.map(cell),
            // Only text that is not UTF-8 fails, from a database in SQL_ASCII.
            Err(_) => Some("\u{fffd}".to_owned()),
        })
        .collect()
}

fn first_column(rows: Vec<Vec<Option<String>>>) -> Vec<String> {
    rows.into_iter()
        .filter_map(|r| r.into_iter().next().flatten())
        .collect()
}

/// COPY with STDIN or STDOUT needs psql's client-side data stream. STDIN in particular would leave
/// the server waiting for data that never comes, so such statements are refused before sending.
fn copy_stdio(sql: &str) -> Option<&'static str> {
    let upper = sql.to_ascii_uppercase();
    let words: Vec<&str> = upper
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .collect();
    if words.first() != Some(&"COPY") {
        return None;
    }
    if words.contains(&"STDIN") {
        Some(
            "COPY … FROM STDIN needs a client data stream; use INSERT, or psql's \\copy in a terminal.",
        )
    } else if words.contains(&"STDOUT") {
        Some(
            "COPY … TO STDOUT is not supported here; run the SELECT and export the result instead.",
        )
    } else {
        None
    }
}

pub(crate) fn server_error(e: &tokio_postgres::Error) -> ServerError {
    match e.as_db_error() {
        Some(db) => ServerError {
            message: db.message().to_owned(),
            code: Some(db.code().code().to_owned()),
            detail: db.detail().map(str::to_owned),
            hint: db.hint().map(str::to_owned),
            position: match db.position() {
                Some(ErrorPosition::Original(p)) => Some(*p),
                _ => None,
            },
        },
        None => ServerError {
            message: chain(e),
            ..ServerError::default()
        },
    }
}

fn connect_error(e: &tokio_postgres::Error) -> DbError {
    if let Some(db) = e.as_db_error() {
        // Class 28: invalid authorization specification (bad password, no pg_hba entry).
        if db.code().code().starts_with("28") {
            return DbError::Auth(db.message().to_owned());
        }
        return DbError::Server(server_error(e));
    }
    let text = chain(e);
    if text.contains("password missing") {
        DbError::NeedsPassword
    } else if text.starts_with("error performing TLS handshake") {
        DbError::Tls(text)
    } else {
        DbError::Connect(text)
    }
}

/// What it takes to cancel the running statement: a second connection carrying the session's
/// secret key.
#[derive(Clone)]
pub(crate) struct Cancel {
    token: CancelToken,
    dial: Dialer,
    tls: Option<PgTls>,
}

impl Cancel {
    pub(crate) fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let attempt = async {
                let stream = (self.dial)()
                    .await
                    .map_err(|e| DbError::Connect(e.to_string()))?;
                let stream = DrainOnShutdown::new(stream);
                let sent: BoxFuture<'_, std::result::Result<(), tokio_postgres::Error>> =
                    match &self.tls {
                        Some(tls) => Box::pin(self.token.cancel_query_raw(stream, tls.clone())),
                        None => Box::pin(self.token.cancel_query_raw(stream, NoTls)),
                    };
                let sent = sent.await;
                sent.map_err(|e| DbError::Connect(chain(&e)))
            };
            match timeout(CANCEL_TIMEOUT, attempt).await {
                Ok(r) => r,
                Err(_) => Err(DbError::Timeout(CANCEL_TIMEOUT.as_secs())),
            }
        })
    }
}

/// After the cancel request is written, waits for the server to hang up, which it does once it
/// has signalled the statement to stop. Without this the request could still be in flight when
/// the session sends its next statement.
struct DrainOnShutdown {
    inner: Stream,
    shut: bool,
    deadline: Option<Pin<Box<Sleep>>>,
}

impl DrainOnShutdown {
    fn new(inner: Stream) -> Self {
        Self {
            inner,
            shut: false,
            deadline: None,
        }
    }
}

impl AsyncRead for DrainOnShutdown {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for DrainOnShutdown {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        if !this.shut {
            // A stream that cannot half-close still lets the server hang up on its own.
            let _ = ready!(Pin::new(&mut this.inner).poll_shutdown(cx));
            this.shut = true;
        }
        let deadline = this
            .deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(CANCEL_DRAIN)));
        if deadline.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Ok(()));
        }
        let mut scratch = [0u8; 256];
        loop {
            let mut buf = ReadBuf::new(&mut scratch);
            match Pin::new(&mut this.inner).poll_read(cx, &mut buf) {
                Poll::Ready(Ok(())) if buf.filled().is_empty() => return Poll::Ready(Ok(())),
                Poll::Ready(Ok(())) => continue,
                Poll::Ready(Err(_)) => return Poll::Ready(Ok(())),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_with_client_streams_is_refused() {
        assert!(copy_stdio("COPY t FROM STDIN").is_some());
        assert!(copy_stdio("copy (select 1) to stdout with csv").is_some());
        assert!(copy_stdio("COPY t FROM '/tmp/x.csv'").is_none());
        assert!(copy_stdio("SELECT 'stdin'").is_none());
    }

    #[tokio::test]
    async fn drain_waits_for_the_server_to_hang_up() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
        let (near, mut far) = duplex(64);
        let mut s = DrainOnShutdown::new(Box::new(near));
        s.write_all(b"cancel").await.unwrap();
        let server = tokio::spawn(async move {
            let mut buf = [0u8; 6];
            far.read_exact(&mut buf).await.unwrap();
            far.write_all(b"bye").await.unwrap();
            drop(far);
            buf
        });
        s.shutdown().await.unwrap();
        assert_eq!(&server.await.unwrap(), b"cancel");
    }
}
