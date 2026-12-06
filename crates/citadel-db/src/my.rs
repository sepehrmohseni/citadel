//! MySQL and MariaDB through mysql_async's text protocol, over a one-connection loopback relay
//! (see `relay.rs`), since the driver only connects to a host and port.

use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::StreamExt;
use futures::future::BoxFuture;
use mysql_async::consts::{ColumnFlags, ColumnType};
use mysql_async::prelude::Queryable;
use mysql_async::{Conn, IoError, Opts, OptsBuilder, Row, SslOpts, Value};
use tokio::time::timeout;

use crate::relay::Relay;
use crate::{
    CATALOG_TIMEOUT, Canceller, Collector, Column, ColumnInfo, DbError, Dialer, Engine, Info,
    Limits, MAX_CATALOG_ROWS, MAX_CELL, Outcome, PING_TIMEOUT, Params, Result, ResultSet,
    ServerError, TableInfo, TlsMode, cell, chain, quote,
};

const CANCEL_TIMEOUT: Duration = Duration::from_secs(15);
/// ER_QUERY_INTERRUPTED: the statement was stopped by KILL QUERY.
const INTERRUPTED: u16 = 1317;
/// How many warnings are fetched after a statement.
const MAX_WARNINGS: usize = 50;

/// A connection idle this long is pinged before use: servers drop idle sessions after
/// `wait_timeout`, and the driver only notices when it next reads.
const IDLE_CHECK: Duration = Duration::from_secs(30);

pub(crate) struct My {
    // Field order matters: the connection drops first, then the relay it runs through.
    conn: Conn,
    _relay: Relay,
    last_used: Instant,
    /// The last statement failed, perhaps because the connection is gone.
    suspect: bool,
}

impl My {
    pub(crate) fn connect<'a>(params: &'a Params, dial: &'a Dialer) -> BoxFuture<'a, Result<Self>> {
        Box::pin(async move {
            if params.tls != TlsMode::Off {
                // mysql_async builds its TLS configuration from the process-wide provider. Citadel only
                // compiles in ring, but say so explicitly; this fails harmlessly if one is installed.
                let _ = rustls::crypto::ring::default_provider().install_default();
            }
            let relay = Relay::open(dial)
                .await
                .map_err(|e| DbError::Connect(e.to_string()))?;
            let conn = Conn::new(opts(params, &relay, params.read_only))
                .await
                .map_err(|e| connect_error(&e, params.password.is_some()))?;
            Ok(Self {
                conn,
                _relay: relay,
                last_used: Instant::now(),
                suspect: false,
            })
        })
    }

    pub(crate) fn cancel_handle(&self, params: &Params, dial: &Dialer) -> Cancel {
        Cancel {
            params: Arc::new(params.clone()),
            dial: dial.clone(),
            id: self.conn.id(),
        }
    }

    pub(crate) fn is_broken(&self) -> bool {
        self.conn.is_disconnected()
    }

    /// Whether the connection still works, pinging the server when it has been idle or the last
    /// statement failed.
    pub(crate) fn healthy<'a>(&'a mut self) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            if self.conn.is_disconnected() {
                return false;
            }
            if !self.suspect && self.last_used.elapsed() < IDLE_CHECK {
                return true;
            }
            let alive = matches!(timeout(PING_TIMEOUT, self.conn.ping()).await, Ok(Ok(())));
            self.used(!alive);
            alive
        })
    }

    fn used(&mut self, failed: bool) {
        self.last_used = Instant::now();
        self.suspect = failed;
    }

    pub(crate) fn close(self) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let Self {
                conn,
                _relay: relay,
                ..
            } = self;
            let _ = timeout(Duration::from_secs(3), conn.disconnect()).await;
            drop(relay);
        })
    }

    pub(crate) fn run<'a>(
        &'a mut self,
        sql: &'a str,
        limits: Limits,
        cancel_ok: bool,
        canceller: &'a Canceller,
    ) -> BoxFuture<'a, Outcome> {
        Box::pin(async move {
            let mut out = Outcome::default();
            let mut stopped = false;
            let mut failed = false;
            {
                let mut result = match self.conn.query_iter(sql).await {
                    Ok(r) => r,
                    Err(e) => {
                        out.error = Some(server_error(&e));
                        self.used(true);
                        return out;
                    }
                };
                loop {
                    let mut stream = match result.stream::<Row>().await {
                        Ok(Some(s)) => s,
                        Ok(None) => break,
                        Err(e) => {
                            out.error = Some(server_error(&e));
                            failed = true;
                            break;
                        }
                    };
                    let meta = stream.columns();
                    if meta.is_empty() {
                        // A command: no rows, only the count the server reports.
                        let info = stream.info().trim().to_owned();
                        out.sets.push(ResultSet {
                            count: Some(stream.affected_rows()),
                            info: (!info.is_empty()).then_some(info),
                            ..ResultSet::default()
                        });
                        while stream.next().await.is_some() {}
                        continue;
                    }
                    let binary: Vec<Shape> = meta.iter().map(shape).collect();
                    let mut collector =
                        Collector::new(meta.iter().map(column).collect(), limits.rows);
                    let mut seen: u64 = 0;
                    let mut error = None;
                    while let Some(row) = stream.next().await {
                        match row {
                            Ok(row) => {
                                seen += 1;
                                if collector.full() {
                                    continue;
                                }
                                let values = (0..row.len())
                                    .map(|i| text(row.as_ref(i), binary.get(i).copied()))
                                    .collect();
                                if !collector.push(values) && cancel_ok && !stopped {
                                    // Stop the server sending rows that would only be skipped. Awaited
                                    // here: KILL QUERY is done once it returns, so it cannot hit the
                                    // next statement.
                                    stopped = true;
                                    if let Err(e) = canceller.cancel().await {
                                        tracing::debug!(error = %e, "could not stop a cut-off query");
                                    }
                                }
                            }
                            Err(e) => {
                                error = Some(e);
                                break;
                            }
                        }
                    }
                    let interrupted = matches!(
                        &error,
                        Some(mysql_async::Error::Server(s)) if s.code == INTERRUPTED
                    );
                    let count = error.is_none().then_some(seen);
                    out.sets.push(collector.finish(count));
                    if let Some(e) = error {
                        if !(stopped && interrupted) {
                            out.error = Some(server_error(&e));
                        }
                        failed = true;
                        break;
                    }
                }
            }
            if !failed && !self.conn.is_disconnected() && self.conn.get_warnings() > 0 {
                out.notices = self.warnings().await;
            }
            self.used(out.error.is_some());
            out
        })
    }

    /// The server's warnings for the last statement, as notices.
    fn warnings<'a>(&'a mut self) -> BoxFuture<'a, Vec<String>> {
        Box::pin(async move {
            let rows: Vec<Row> = match self.conn.query("SHOW WARNINGS").await {
                Ok(rows) => rows,
                Err(_) => return Vec::new(),
            };
            rows.iter()
                .take(MAX_WARNINGS)
                .map(|r| {
                    let get = |i: usize| text(r.as_ref(i), None).unwrap_or_default();
                    format!("{}: {} ({})", get(0), get(2), get(1))
                })
                .collect()
        })
    }

    fn rows<'a>(
        &'a mut self,
        sql: &'a str,
        args: Vec<Value>,
    ) -> BoxFuture<'a, Result<Vec<Vec<Option<String>>>>> {
        Box::pin(async move {
            let fut = async {
                if args.is_empty() {
                    self.conn.query::<Row, _>(sql).await
                } else {
                    self.conn.exec::<Row, _, _>(sql, args).await
                }
            };
            let done = timeout(CATALOG_TIMEOUT, fut).await;
            self.used(!matches!(done, Ok(Ok(_))));
            let rows = match done {
                Ok(r) => r.map_err(|e| {
                    if matches!(e, mysql_async::Error::Io(_)) {
                        DbError::Closed(chain(&e))
                    } else {
                        DbError::Server(server_error(&e))
                    }
                })?,
                Err(_) => return Err(DbError::Timeout(CATALOG_TIMEOUT.as_secs())),
            };
            Ok(rows
                .iter()
                .take(MAX_CATALOG_ROWS)
                .map(|r| (0..r.len()).map(|i| text(r.as_ref(i), None)).collect())
                .collect())
        })
    }

    pub(crate) fn info<'a>(&'a mut self, read_only: bool) -> BoxFuture<'a, Result<Info>> {
        Box::pin(async move {
            let rows = self
                .rows("SELECT VERSION(), DATABASE(), CURRENT_USER()", Vec::new())
                .await?;
            let row = rows.into_iter().next().unwrap_or_default();
            let get = |i: usize| row.get(i).cloned().flatten().unwrap_or_default();
            let version = get(0);
            let product = if version.to_ascii_lowercase().contains("mariadb") {
                "MariaDB"
            } else {
                "MySQL"
            };
            // "10.11.6-MariaDB-0+deb12u1" → "10.11.6"; "8.0.36" stays.
            let number = version.split('-').next().unwrap_or_default();
            let database = get(1);
            Ok(Info {
                engine: Engine::Mysql,
                version: format!("{product} {number}").trim().to_owned(),
                schema: database.clone(),
                database,
                user: get(2),
                read_only,
            })
        })
    }

    pub(crate) fn databases<'a>(&'a mut self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move {
            let rows = self
                .rows(
                    "SELECT schema_name FROM information_schema.schemata \
                     ORDER BY schema_name IN \
                       ('information_schema', 'mysql', 'performance_schema', 'sys'), schema_name",
                    Vec::new(),
                )
                .await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| r.into_iter().next().flatten())
                .collect())
        })
    }

    pub(crate) fn tables<'a>(
        &'a mut self,
        schema: &'a str,
    ) -> BoxFuture<'a, Result<Vec<TableInfo>>> {
        Box::pin(async move {
            let rows = self
                .rows(
                    "SELECT table_name, table_type, table_rows, data_length + index_length, \
                       table_comment \
                     FROM information_schema.tables WHERE table_schema = ? ORDER BY table_name",
                    vec![Value::from(schema)],
                )
                .await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    let mut r = r.into_iter();
                    let name = r.next().flatten()?;
                    let kind = match r.next().flatten().as_deref() {
                        Some("VIEW" | "SYSTEM VIEW") => "view",
                        Some("SEQUENCE") => "sequence",
                        _ => "table",
                    };
                    let rows = r.next().flatten().and_then(|v| v.parse::<i64>().ok());
                    let bytes = r.next().flatten().and_then(|v| v.parse::<i64>().ok());
                    let comment = r.next().flatten().filter(|c| !c.is_empty());
                    Some(TableInfo {
                        name,
                        kind: kind.to_owned(),
                        rows,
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
            let mut args = vec![Value::from(schema)];
            let only = match table {
                Some(t) => {
                    args.push(Value::from(t));
                    " AND table_name = ?"
                }
                None => "",
            };
            let sql = format!(
                "SELECT table_name, column_name, column_type, is_nullable = 'YES', column_default, \
                   column_key = 'PRI' \
                 FROM information_schema.columns WHERE table_schema = ?{only} \
                 ORDER BY table_name, ordinal_position"
            );
            let rows = self.rows(&sql, args).await?;
            Ok(rows
                .into_iter()
                .filter_map(|r| {
                    let mut r = r.into_iter();
                    Some(ColumnInfo {
                        table: r.next().flatten()?,
                        name: r.next().flatten()?,
                        data_type: r.next().flatten().unwrap_or_default(),
                        nullable: r.next().flatten().as_deref() == Some("1"),
                        default: r.next().flatten(),
                        primary_key: r.next().flatten().as_deref() == Some("1"),
                    })
                })
                .collect())
        })
    }

    pub(crate) fn use_database<'a>(&'a mut self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let sql = format!("USE {}", quote::ident(Engine::Mysql, name));
            let done = self.conn.query_drop(sql).await;
            self.used(done.is_err());
            done.map_err(|e| DbError::Server(server_error(&e)))
        })
    }
}

fn opts(params: &Params, relay: &Relay, read_only: bool) -> Opts {
    let mut b = OptsBuilder::default()
        .ip_or_hostname(relay.addr.ip().to_string())
        .tcp_port(relay.addr.port())
        // Otherwise the driver sees a loopback address and switches to the local server's socket.
        .prefer_socket(false)
        .tcp_nodelay(true)
        .user(Some(params.user.clone()))
        .pass(params.password.clone())
        .db_name(params.database.clone().filter(|d| !d.is_empty()))
        .stmt_cache_size(0);
    if read_only {
        // Writes fail inside every transaction of the session, autocommitted ones included.
        // Schema changes are not transactional, so the session also refuses them client-side.
        b = b.init(vec!["SET SESSION TRANSACTION READ ONLY"]);
    }
    match params.tls {
        TlsMode::Off => {}
        TlsMode::Encrypt => {
            b = b.ssl_opts(
                SslOpts::default()
                    .with_danger_accept_invalid_certs(true)
                    .with_danger_skip_domain_validation(true),
            );
        }
        TlsMode::Verify => {
            // The driver connects to the relay's loopback address; check the real name instead.
            b = b.ssl_opts(
                SslOpts::default()
                    .with_danger_tls_hostname_override(Some(params.host.trim().to_owned())),
            );
        }
    }
    b.into()
}

pub(crate) fn server_error(e: &mysql_async::Error) -> ServerError {
    match e {
        mysql_async::Error::Server(s) => ServerError {
            message: s.message.clone(),
            code: Some(s.code.to_string()),
            detail: (!s.state.is_empty()).then(|| format!("SQLSTATE {}", s.state)),
            hint: None,
            position: None,
        },
        other => ServerError {
            message: chain(other),
            ..ServerError::default()
        },
    }
}

fn connect_error(e: &mysql_async::Error, had_password: bool) -> DbError {
    match e {
        // 1045 access denied, 1044 no access to the database, 1698 socket-auth-only user,
        // 1251 client cannot do the auth method.
        mysql_async::Error::Server(s) if matches!(s.code, 1045 | 1044 | 1698 | 1251) => {
            if s.code == 1045 && !had_password {
                DbError::NeedsPassword
            } else {
                DbError::Auth(s.message.clone())
            }
        }
        mysql_async::Error::Server(_) => DbError::Server(server_error(e)),
        mysql_async::Error::Io(IoError::Tls(_)) => DbError::Tls(chain(e)),
        // A refused certificate arrives from the TLS stream as an I/O error.
        mysql_async::Error::Io(IoError::Io(io)) => {
            match io.get_ref().and_then(|i| i.downcast_ref::<rustls::Error>()) {
                Some(tls) => DbError::Tls(tls.to_string()),
                None => DbError::Connect(chain(e)),
            }
        }
        _ => DbError::Connect(chain(e)),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shape {
    Text,
    /// Bytes shown as hexadecimal.
    Binary,
    /// BIT(n), shown as a number.
    Bits,
}

fn shape(c: &mysql_async::Column) -> Shape {
    use ColumnType::*;
    let binary_charset = c.character_set() == 63;
    match c.column_type() {
        MYSQL_TYPE_BIT => Shape::Bits,
        MYSQL_TYPE_GEOMETRY => Shape::Binary,
        MYSQL_TYPE_TINY_BLOB
        | MYSQL_TYPE_MEDIUM_BLOB
        | MYSQL_TYPE_LONG_BLOB
        | MYSQL_TYPE_BLOB
        | MYSQL_TYPE_VAR_STRING
        | MYSQL_TYPE_STRING
        | MYSQL_TYPE_VARCHAR
            if binary_charset =>
        {
            Shape::Binary
        }
        _ => Shape::Text,
    }
}

fn column(c: &mysql_async::Column) -> Column {
    use ColumnType::*;
    let binary = c.character_set() == 63;
    let flags = c.flags();
    let name = match c.column_type() {
        MYSQL_TYPE_DECIMAL | MYSQL_TYPE_NEWDECIMAL => "decimal",
        MYSQL_TYPE_TINY => "tinyint",
        MYSQL_TYPE_SHORT => "smallint",
        MYSQL_TYPE_INT24 => "mediumint",
        MYSQL_TYPE_LONG => "int",
        MYSQL_TYPE_LONGLONG => "bigint",
        MYSQL_TYPE_FLOAT => "float",
        MYSQL_TYPE_DOUBLE => "double",
        MYSQL_TYPE_NULL => "null",
        MYSQL_TYPE_TIMESTAMP | MYSQL_TYPE_TIMESTAMP2 => "timestamp",
        MYSQL_TYPE_DATE | MYSQL_TYPE_NEWDATE => "date",
        MYSQL_TYPE_TIME | MYSQL_TYPE_TIME2 => "time",
        MYSQL_TYPE_DATETIME | MYSQL_TYPE_DATETIME2 => "datetime",
        MYSQL_TYPE_YEAR => "year",
        MYSQL_TYPE_BIT => "bit",
        MYSQL_TYPE_JSON => "json",
        MYSQL_TYPE_ENUM => "enum",
        MYSQL_TYPE_SET => "set",
        MYSQL_TYPE_GEOMETRY => "geometry",
        MYSQL_TYPE_VECTOR => "vector",
        _ if flags.contains(ColumnFlags::ENUM_FLAG) => "enum",
        _ if flags.contains(ColumnFlags::SET_FLAG) => "set",
        MYSQL_TYPE_TINY_BLOB | MYSQL_TYPE_MEDIUM_BLOB | MYSQL_TYPE_LONG_BLOB | MYSQL_TYPE_BLOB => {
            if binary {
                "blob"
            } else {
                "text"
            }
        }
        MYSQL_TYPE_VARCHAR | MYSQL_TYPE_VAR_STRING => {
            if binary {
                "varbinary"
            } else {
                "varchar"
            }
        }
        MYSQL_TYPE_STRING => {
            if binary {
                "binary"
            } else {
                "char"
            }
        }
        _ => "",
    };
    let numeric = matches!(
        c.column_type(),
        MYSQL_TYPE_DECIMAL
            | MYSQL_TYPE_NEWDECIMAL
            | MYSQL_TYPE_TINY
            | MYSQL_TYPE_SHORT
            | MYSQL_TYPE_INT24
            | MYSQL_TYPE_LONG
            | MYSQL_TYPE_LONGLONG
            | MYSQL_TYPE_FLOAT
            | MYSQL_TYPE_DOUBLE
            | MYSQL_TYPE_YEAR
            | MYSQL_TYPE_BIT
    );
    // The server flags BIT and YEAR unsigned too; only say so for the number types.
    let unsigned = numeric
        && !matches!(c.column_type(), MYSQL_TYPE_BIT | MYSQL_TYPE_YEAR)
        && flags.contains(ColumnFlags::UNSIGNED_FLAG);
    Column {
        name: c.name_str().into_owned(),
        type_name: if unsigned && !name.is_empty() {
            format!("{name} unsigned")
        } else {
            name.to_owned()
        },
        numeric,
    }
}

/// One value as text. The text protocol sends everything as bytes; the other variants only come
/// from prepared statements (catalog lookups).
fn text(v: Option<&Value>, shape: Option<Shape>) -> Option<String> {
    match v? {
        Value::NULL => None,
        Value::Bytes(b) => Some(match shape {
            Some(Shape::Binary) => hex(b),
            Some(Shape::Bits) => bits(b),
            _ => cell(&String::from_utf8_lossy(b)),
        }),
        Value::Int(n) => Some(n.to_string()),
        Value::UInt(n) => Some(n.to_string()),
        Value::Float(n) => Some(n.to_string()),
        Value::Double(n) => Some(n.to_string()),
        Value::Date(y, mo, d, h, mi, s, us) => Some(if *us > 0 {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{us:06}")
        } else if (*h, *mi, *s) == (0, 0, 0) {
            format!("{y:04}-{mo:02}-{d:02}")
        } else {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}")
        }),
        Value::Time(neg, d, h, mi, s, us) => {
            let hours = u64::from(*d) * 24 + u64::from(*h);
            let sign = if *neg { "-" } else { "" };
            Some(if *us > 0 {
                format!("{sign}{hours:02}:{mi:02}:{s:02}.{us:06}")
            } else {
                format!("{sign}{hours:02}:{mi:02}:{s:02}")
            })
        }
    }
}

fn hex(b: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let keep = b.len().min(MAX_CELL / 2);
    let mut s = String::with_capacity(keep * 2 + 3);
    s.push_str("0x");
    for byte in &b[..keep] {
        s.push(char::from(DIGITS[usize::from(byte >> 4)]));
        s.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    if keep < b.len() {
        s.push('…');
    }
    s
}

/// BIT(n) arrives as big-endian bytes; up to 64 bits read as a number, wider ones as hex.
fn bits(b: &[u8]) -> String {
    if b.len() > 8 {
        return hex(b);
    }
    b.iter()
        .fold(0u64, |n, byte| (n << 8) | u64::from(*byte))
        .to_string()
}

/// Stops the running statement with KILL QUERY from a second connection.
#[derive(Clone)]
pub(crate) struct Cancel {
    params: Arc<Params>,
    dial: Dialer,
    id: u32,
}

impl Cancel {
    pub(crate) fn cancel<'a>(&'a self) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let attempt = async {
                let relay = Relay::open(&self.dial)
                    .await
                    .map_err(|e| DbError::Connect(e.to_string()))?;
                let mut conn = Conn::new(opts(&self.params, &relay, false))
                    .await
                    .map_err(|e| connect_error(&e, true))?;
                let killed = conn.query_drop(format!("KILL QUERY {}", self.id)).await;
                let _ = conn.disconnect().await;
                drop(relay);
                match killed {
                    Ok(()) => Ok(()),
                    // 1094: unknown thread; the session ended meanwhile.
                    Err(mysql_async::Error::Server(s)) if s.code == 1094 => Ok(()),
                    Err(e) => Err(DbError::Server(server_error(&e))),
                }
            };
            match timeout(CANCEL_TIMEOUT, attempt).await {
                Ok(r) => r,
                Err(_) => Err(DbError::Timeout(CANCEL_TIMEOUT.as_secs())),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_values_are_shown_as_hex() {
        assert_eq!(hex(&[0x00, 0xab, 0x10]), "0x00AB10");
        assert_eq!(bits(&[0x01]), "1");
        assert_eq!(bits(&[0x01, 0x00]), "256");
        let v = Value::Bytes(vec![0xff, 0x00]);
        assert_eq!(
            text(Some(&v), Some(Shape::Binary)).as_deref(),
            Some("0xFF00")
        );
        assert_eq!(text(Some(&Value::NULL), None), None);
    }

    #[test]
    fn prepared_values_read_as_text() {
        assert_eq!(text(Some(&Value::Int(-3)), None).as_deref(), Some("-3"));
        let d = Value::Date(2024, 2, 9, 0, 0, 0, 0);
        assert_eq!(text(Some(&d), None).as_deref(), Some("2024-02-09"));
        let dt = Value::Date(2024, 2, 9, 13, 5, 7, 0);
        assert_eq!(
            text(Some(&dt), None).as_deref(),
            Some("2024-02-09 13:05:07")
        );
        let t = Value::Time(true, 1, 2, 3, 4, 0);
        assert_eq!(text(Some(&t), None).as_deref(), Some("-26:03:04"));
    }
}
