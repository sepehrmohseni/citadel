#![forbid(unsafe_code)]
//! PostgreSQL and MySQL/MariaDB sessions for Citadel's database workspace.
//!
//! A session talks to the server over any byte stream a [`Dialer`] produces: an SSH
//! `direct-tcpip` channel when the database sits behind a host, or a TCP socket for a direct
//! connection. Scripts are split into statements client-side ([`split`]) and run one at a time,
//! like `psql` and the `mysql` client do, so each statement gets its own result, timing and error.
//! Every value comes back as text, the way the servers' own text protocols render it.

mod error;
mod my;
mod pg;
pub mod quote;
mod relay;
pub mod split;
mod tls;

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite};

pub use error::{DbError, Result, ServerError};
pub use split::{Kind, Statement, TxEffect, at_cursor, split};

/// How long dialling, the TLS handshake and the login may take together.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a catalog lookup may take.
pub const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);
/// The most characters of one value that are kept; longer values end with an ellipsis.
pub const MAX_CELL: usize = 64 * 1024;
/// The most bytes of values one statement keeps, whatever the row limit.
pub const MAX_RESULT_BYTES: usize = 48 << 20;
/// The most rows any statement keeps.
pub const MAX_ROWS: usize = 100_000;
/// The most catalog rows a lookup returns.
pub const MAX_CATALOG_ROWS: usize = 50_000;
/// How long a liveness check before a statement may take.
pub(crate) const PING_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Postgres,
    Mysql,
}

impl Engine {
    pub fn default_port(self) -> u16 {
        match self {
            Self::Postgres => 5432,
            Self::Mysql => 3306,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Postgres => "PostgreSQL",
            Self::Mysql => "MySQL",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TlsMode {
    /// Plain connection; the SSH channel already encrypts a tunnelled one.
    #[default]
    Off,
    /// Encrypt without checking the certificate (self-signed or private CAs).
    Encrypt,
    /// Encrypt and check the certificate and host name.
    Verify,
}

pub trait Io: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Io for T {}

/// A connected byte stream to the database server.
pub type Stream = Box<dyn Io>;

/// Opens a new stream to the database server each time it is called: for the session, for a
/// reconnect, and for out-of-band cancel requests.
pub type Dialer = Arc<dyn Fn() -> BoxFuture<'static, io::Result<Stream>> + Send + Sync>;

/// A dialer for a direct TCP connection to `host:port`.
pub fn tcp_dialer(host: String, port: u16) -> Dialer {
    Arc::new(move || {
        let host = host.clone();
        Box::pin(async move {
            let s = tokio::net::TcpStream::connect((host.as_str(), port)).await?;
            s.set_nodelay(true)?;
            Ok(Box::new(s) as Stream)
        })
    })
}

/// Everything needed to log in. `host` is the server's name as the route reaches it; TLS checks
/// the certificate against it.
#[derive(Clone)]
pub struct Params {
    pub engine: Engine,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: Option<String>,
    pub database: Option<String>,
    pub tls: TlsMode,
    pub read_only: bool,
}

impl Drop for Params {
    fn drop(&mut self) {
        if let Some(pw) = self.password.as_mut() {
            // Best effort: overwrite the bytes before the allocation is freed.
            let len = pw.len();
            pw.clear();
            pw.extend(std::iter::repeat_n('\0', len));
        }
    }
}

impl std::fmt::Debug for Params {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Params")
            .field("engine", &self.engine)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("database", &self.database)
            .field("tls", &self.tls)
            .field("read_only", &self.read_only)
            .finish()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Column {
    pub name: String,
    /// The server's type name when the protocol reports one (MySQL); empty otherwise.
    pub type_name: String,
    /// Known to hold numbers, so the grid aligns and sorts it as such.
    pub numeric: bool,
}

/// One result of a statement: rows, or the count of rows a command touched.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ResultSet {
    pub columns: Vec<Column>,
    pub rows: Vec<Vec<Option<String>>>,
    /// More rows existed than were kept.
    pub more: bool,
    /// Rows returned or affected, as the server counted them. For a cut-off query that was not
    /// stopped early this is the full count.
    pub count: Option<u64>,
    /// The server's summary for a command, such as `Records: 3  Duplicates: 0` (MySQL).
    pub info: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Outcome {
    pub sets: Vec<ResultSet>,
    pub error: Option<ServerError>,
    pub notices: Vec<String>,
    pub ms: u64,
    /// The session believes a transaction is open after this statement.
    pub in_transaction: bool,
    /// The session had to reconnect before running the statement.
    pub reconnected: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct Info {
    pub engine: Engine,
    pub version: String,
    pub database: String,
    pub schema: String,
    pub user: String,
    pub read_only: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct TableInfo {
    pub name: String,
    /// table, view, materialized view, foreign table.
    pub kind: String,
    pub rows: Option<i64>,
    pub bytes: Option<i64>,
    pub comment: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ColumnInfo {
    pub table: String,
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub primary_key: bool,
}

/// Limits for one statement.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub rows: usize,
}

enum Conn {
    Pg(pg::Pg),
    My(my::My),
}

#[derive(Clone)]
enum CancelTarget {
    Pg(pg::Cancel),
    My(my::Cancel),
}

/// Stops the statement a session is running, from any task. It stays valid across reconnects.
#[derive(Clone, Default)]
pub struct Canceller(Arc<std::sync::Mutex<Option<CancelTarget>>>);

impl Canceller {
    fn set(&self, target: CancelTarget) {
        if let Ok(mut slot) = self.0.lock() {
            *slot = Some(target);
        }
    }

    /// Asks the server to stop the running statement. Harmless when nothing is running.
    pub fn cancel(&self) -> BoxFuture<'static, Result<()>> {
        let target = self.0.lock().ok().and_then(|slot| slot.clone());
        Box::pin(async move {
            match target {
                Some(CancelTarget::Pg(c)) => c.cancel().await,
                Some(CancelTarget::My(c)) => c.cancel().await,
                None => Ok(()),
            }
        })
    }
}

pub struct Session {
    params: Params,
    dial: Dialer,
    conn: Option<Conn>,
    canceller: Canceller,
    in_tx: bool,
}

// The public methods return boxed `Send` futures. Awaited directly inside a spawned task, the
// drivers' borrowing futures run into rust-lang/rust#64552: rustc cannot prove the task `Send`
// for every lifetime. Boxing them here, where the lifetimes are concrete, settles it once.
impl Session {
    pub fn connect(params: Params, dial: Dialer) -> BoxFuture<'static, Result<Self>> {
        Box::pin(Self::connect_inner(params, dial))
    }

    /// Runs one statement. Errors the server reports for it are part of the outcome; an error is
    /// returned only when no connection could be made.
    pub fn run<'a>(
        &'a mut self,
        stmt: &'a Statement,
        limits: Limits,
    ) -> BoxFuture<'a, Result<Outcome>> {
        Box::pin(self.run_inner(stmt, limits))
    }

    pub fn info(&mut self) -> BoxFuture<'_, Result<Info>> {
        Box::pin(self.info_inner())
    }

    pub fn databases(&mut self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(self.databases_inner())
    }

    /// Schemas (PostgreSQL) or databases (MySQL, where they are the same thing).
    pub fn schemas(&mut self) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(self.schemas_inner())
    }

    pub fn tables<'a>(&'a mut self, schema: &'a str) -> BoxFuture<'a, Result<Vec<TableInfo>>> {
        Box::pin(self.tables_inner(schema))
    }

    /// The columns of one table, or of every table in the schema when `table` is `None`.
    pub fn columns<'a>(
        &'a mut self,
        schema: &'a str,
        table: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ColumnInfo>>> {
        Box::pin(self.columns_inner(schema, table))
    }

    /// Switches to another database. PostgreSQL needs a new connection for that; MySQL runs
    /// `USE`. Refused while a transaction is open.
    pub fn use_database<'a>(&'a mut self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.use_database_inner(name))
    }

    pub fn close(self) -> BoxFuture<'static, ()> {
        Box::pin(self.close_inner())
    }

    async fn connect_inner(params: Params, dial: Dialer) -> Result<Self> {
        let canceller = Canceller::default();
        let conn = open(&params, &dial, &canceller).await?;
        Ok(Self {
            params,
            dial,
            conn: Some(conn),
            canceller,
            in_tx: false,
        })
    }

    pub fn canceller(&self) -> Canceller {
        self.canceller.clone()
    }

    pub fn engine(&self) -> Engine {
        self.params.engine
    }

    pub fn in_transaction(&self) -> bool {
        self.in_tx
    }

    async fn info_inner(&mut self) -> Result<Info> {
        self.ready().await?;
        let read_only = self.params.read_only;
        match self.conn.as_mut() {
            Some(Conn::Pg(c)) => c.info(read_only).await,
            Some(Conn::My(c)) => c.info(read_only).await,
            None => Err(DbError::Closed("not connected".into())),
        }
    }

    /// Reconnects when the connection has dropped. Returns whether it did. An open transaction
    /// cannot survive that; the server rolled it back when the connection went.
    fn ready<'a>(&'a mut self) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move {
            let alive = match self.conn.as_mut() {
                Some(Conn::Pg(c)) => c.healthy().await,
                Some(Conn::My(c)) => c.healthy().await,
                None => false,
            };
            if alive {
                return Ok(false);
            }
            self.conn = None;
            self.in_tx = false;
            self.conn = Some(open(&self.params, &self.dial, &self.canceller).await?);
            Ok(true)
        })
    }

    async fn run_inner(&mut self, stmt: &Statement, limits: Limits) -> Result<Outcome> {
        let had_tx = self.in_tx;
        let reconnected = self.ready().await?;
        let limits = Limits {
            rows: limits.rows.clamp(1, MAX_ROWS),
        };
        let started = Instant::now();
        let cancel_ok = stmt.is_read() && !self.in_tx;
        let canceller = self.canceller.clone();
        let mut out = match self.conn.as_mut() {
            Some(Conn::Pg(c)) => c.run(&stmt.text, limits, cancel_ok, &canceller).await,
            Some(Conn::My(c)) => c.run(&stmt.text, limits, stmt.is_read(), &canceller).await,
            None => return Err(DbError::Closed("not connected".into())),
        };
        out.ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        out.reconnected = reconnected;
        if reconnected && had_tx {
            out.notices.insert(
                0,
                "The connection had dropped and was reopened; the server rolled back the open transaction."
                    .to_owned(),
            );
        }
        let broken = match &self.conn {
            Some(Conn::Pg(c)) => c.is_closed(),
            Some(Conn::My(c)) => c.is_broken(),
            None => true,
        };
        if broken {
            self.in_tx = false;
        } else if out.error.is_none() || self.params.engine == Engine::Postgres {
            // A failed statement in PostgreSQL leaves the transaction open but aborted, until a
            // ROLLBACK; a failed COMMIT ends it anyway.
            match stmt.tx {
                TxEffect::Begin if out.error.is_none() => self.in_tx = true,
                TxEffect::End => self.in_tx = false,
                _ => {}
            }
            // MySQL commits implicitly before and after most schema changes.
            if self.params.engine == Engine::Mysql && stmt.kind == Kind::Schema {
                self.in_tx = false;
            }
        }
        out.in_transaction = self.in_tx;
        Ok(out)
    }

    async fn databases_inner(&mut self) -> Result<Vec<String>> {
        self.ready().await?;
        match self.conn.as_mut() {
            Some(Conn::Pg(c)) => c.databases().await,
            Some(Conn::My(c)) => c.databases().await,
            None => Err(DbError::Closed("not connected".into())),
        }
    }

    async fn schemas_inner(&mut self) -> Result<Vec<String>> {
        self.ready().await?;
        match self.conn.as_mut() {
            Some(Conn::Pg(c)) => c.schemas().await,
            Some(Conn::My(c)) => c.databases().await,
            None => Err(DbError::Closed("not connected".into())),
        }
    }

    async fn tables_inner(&mut self, schema: &str) -> Result<Vec<TableInfo>> {
        self.ready().await?;
        match self.conn.as_mut() {
            Some(Conn::Pg(c)) => c.tables(schema).await,
            Some(Conn::My(c)) => c.tables(schema).await,
            None => Err(DbError::Closed("not connected".into())),
        }
    }

    async fn columns_inner(
        &mut self,
        schema: &str,
        table: Option<&str>,
    ) -> Result<Vec<ColumnInfo>> {
        self.ready().await?;
        match self.conn.as_mut() {
            Some(Conn::Pg(c)) => c.columns(schema, table).await,
            Some(Conn::My(c)) => c.columns(schema, table).await,
            None => Err(DbError::Closed("not connected".into())),
        }
    }

    async fn use_database_inner(&mut self, name: &str) -> Result<()> {
        if self.in_tx {
            return Err(DbError::Invalid(
                "finish the open transaction (COMMIT or ROLLBACK) before switching database".into(),
            ));
        }
        match self.params.engine {
            Engine::Postgres => {
                let mut params = self.params.clone();
                params.database = Some(name.to_owned());
                let conn = open(&params, &self.dial, &self.canceller).await?;
                if let Some(Conn::Pg(old)) = self.conn.replace(conn) {
                    old.close().await;
                }
                self.params = params;
                Ok(())
            }
            Engine::Mysql => {
                self.ready().await?;
                match self.conn.as_mut() {
                    Some(Conn::My(c)) => c.use_database(name).await?,
                    _ => return Err(DbError::Closed("not connected".into())),
                }
                self.params.database = Some(name.to_owned());
                Ok(())
            }
        }
    }

    async fn close_inner(mut self) {
        match self.conn.take() {
            Some(Conn::Pg(c)) => c.close().await,
            Some(Conn::My(c)) => c.close().await,
            None => {}
        }
    }
}

fn open<'a>(
    params: &'a Params,
    dial: &'a Dialer,
    canceller: &'a Canceller,
) -> BoxFuture<'a, Result<Conn>> {
    Box::pin(async move {
        let attempt = async {
            match params.engine {
                Engine::Postgres => {
                    let c = pg::Pg::connect(params, dial).await?;
                    canceller.set(CancelTarget::Pg(c.cancel_handle(dial)));
                    Ok(Conn::Pg(c))
                }
                Engine::Mysql => {
                    let c = my::My::connect(params, dial).await?;
                    canceller.set(CancelTarget::My(c.cancel_handle(params, dial)));
                    Ok(Conn::My(c))
                }
            }
        };
        match tokio::time::timeout(CONNECT_TIMEOUT, attempt).await {
            Ok(r) => r,
            Err(_) => Err(DbError::Timeout(CONNECT_TIMEOUT.as_secs())),
        }
    })
}

/// An error and its causes on one line, without repeating a cause the message already contains.
pub(crate) fn chain(e: &dyn std::error::Error) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        let more = cause.to_string();
        if !more.is_empty() && !text.contains(&more) {
            text.push_str(": ");
            text.push_str(&more);
        }
        source = cause.source();
    }
    text
}

/// Marks the columns whose values all read as plain numbers, for protocols that do not say
/// (PostgreSQL's text results). Leading zeros mean a code, not a number, so they stay text.
pub(crate) fn guess_numeric(set: &mut ResultSet) {
    for (i, col) in set.columns.iter_mut().enumerate() {
        if col.numeric || !col.type_name.is_empty() {
            continue;
        }
        let mut any = false;
        let all = set.rows.iter().all(|row| match row.get(i) {
            Some(Some(v)) => {
                any = true;
                looks_numeric(v)
            }
            _ => true,
        });
        col.numeric = any && all;
    }
}

fn looks_numeric(v: &str) -> bool {
    let body = v.strip_prefix('-').unwrap_or(v);
    let (mantissa, exponent) = match body.find(['e', 'E']) {
        Some(at) => (&body[..at], Some(&body[at + 1..])),
        None => (body, None),
    };
    let (int, frac) = match mantissa.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (mantissa, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(int) || (int.len() > 1 && int.starts_with('0')) {
        return false;
    }
    if frac.is_some_and(|f| !digits(f)) {
        return false;
    }
    match exponent {
        Some(e) => digits(e.strip_prefix(['+', '-']).unwrap_or(e)),
        None => true,
    }
}

/// Text for one value: at most [`MAX_CELL`] characters, with an ellipsis when cut.
pub(crate) fn cell(text: &str) -> String {
    match text.char_indices().nth(MAX_CELL) {
        Some((at, _)) => {
            let mut s = text[..at].to_owned();
            s.push('…');
            s
        }
        None => text.to_owned(),
    }
}

/// Collects rows into a result set within the row limit and the byte budget.
pub(crate) struct Collector {
    set: ResultSet,
    limit: usize,
    budget: usize,
}

impl Collector {
    pub(crate) fn new(columns: Vec<Column>, limit: usize) -> Self {
        Self {
            set: ResultSet {
                columns,
                ..ResultSet::default()
            },
            limit,
            budget: MAX_RESULT_BYTES,
        }
    }

    /// Adds a row; returns `false` once the set is full and the rest is being skipped.
    pub(crate) fn push(&mut self, row: Vec<Option<String>>) -> bool {
        if self.set.more {
            return false;
        }
        let size: usize = row.iter().map(|v| v.as_ref().map_or(1, String::len)).sum();
        if self.set.rows.len() >= self.limit || size > self.budget {
            self.set.more = true;
            return false;
        }
        self.budget -= size;
        self.set.rows.push(row);
        true
    }

    pub(crate) fn full(&self) -> bool {
        self.set.more
    }

    pub(crate) fn finish(mut self, count: Option<u64>) -> ResultSet {
        self.set.count = count;
        self.set
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_values_are_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_CELL + 10);
        let c = cell(&long);
        assert_eq!(c.chars().count(), MAX_CELL + 1);
        assert!(c.ends_with('…'));
        assert_eq!(cell("short"), "short");
    }

    #[test]
    fn collector_stops_at_the_row_limit() {
        let mut c = Collector::new(vec![Column::default()], 2);
        assert!(c.push(vec![Some("a".into())]));
        assert!(c.push(vec![None]));
        assert!(!c.push(vec![Some("c".into())]));
        assert!(c.full());
        let set = c.finish(Some(3));
        assert_eq!(set.rows.len(), 2);
        assert!(set.more);
        assert_eq!(set.count, Some(3));
    }

    #[test]
    fn numbers_are_recognised_but_codes_are_not() {
        for yes in ["0", "42", "-7", "3.14", "0.5", "1e10", "2.5E-3", "-0.0"] {
            assert!(looks_numeric(yes), "{yes}");
        }
        for no in [
            "", "-", "01234", "1.", ".5", "1e", "abc", "1,000", "NaN", "12a", "1.2.3",
        ] {
            assert!(!looks_numeric(no), "{no}");
        }
        let mut set = ResultSet {
            columns: vec![Column::default(), Column::default(), Column::default()],
            rows: vec![
                vec![Some("1".into()), Some("x".into()), None],
                vec![Some("2.5".into()), Some("3".into()), None],
            ],
            ..ResultSet::default()
        };
        guess_numeric(&mut set);
        let numeric: Vec<bool> = set.columns.iter().map(|c| c.numeric).collect();
        assert_eq!(numeric, [true, false, false]);
    }

    // Compile-time check that sessions can be driven from spawned tasks, as the app does. Run in an
    // owning `async move` block like `tokio::spawn`'s, the way the problem shows up.
    #[allow(dead_code)]
    fn sessions_work_in_spawned_tasks(p: Params, stmt: Statement) {
        fn spawnable<F: std::future::Future + Send + 'static>(_: F) {}
        spawnable(async move {
            let mut s = Session::connect(p, tcp_dialer(String::new(), 0)).await?;
            let c = s.canceller();
            c.cancel().await?;
            s.run(&stmt, Limits { rows: 1 }).await?;
            s.info().await?;
            s.databases().await?;
            s.schemas().await?;
            s.tables("").await?;
            s.columns("", None).await?;
            s.use_database("").await?;
            s.close().await;
            Ok::<(), DbError>(())
        });
    }

    #[test]
    fn params_debug_hides_the_password() {
        let p = Params {
            engine: Engine::Postgres,
            host: "db".into(),
            port: 5432,
            user: "u".into(),
            password: Some("hunter2".into()),
            database: None,
            tls: TlsMode::Off,
            read_only: false,
        };
        assert!(!format!("{p:?}").contains("hunter2"));
    }
}
