//! Databases: saved connection profiles and scripts, open sessions, statements and the catalog.
//!
//! Each open connection (a "session" here) owns two database connections: the main one, which runs
//! the user's statements one at a time, and a read-only one for the schema browser and completion,
//! opened on first use so browsing works while a long statement runs. A connection that goes
//! through an SSH host holds a lease on that host's link, and dials the database over a
//! `direct-tcpip` channel every time it (re)connects.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use citadel_db::{
    self as db, ColumnInfo, Engine, Info, Kind, Limits, Outcome, Params, Session, Statement,
    TableInfo, TlsMode,
};
use citadel_ssh::LinkHandle;
use citadel_vault::{
    DbEngine, DbProfile, DbScript, DbTls, ExposeSecret, HostProfile, Id, Tone, Vault, VaultError,
    secret_from,
};
use serde::{Deserialize, Serialize};
use tauri::State;
use tauri::ipc::Channel;
use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncGuard};

use super::{AppState, blocking};
use crate::core::{Core, Lease, lock, parse_id};
use crate::error::{AppError, CmdResult};

/// How long a dial waits for the SSH link to come up.
const SSH_WAIT: Duration = Duration::from_secs(30);
const MAX_OPEN: usize = 32;
const MAX_SCRIPT: usize = 1 << 20;
const MAX_SAVED_SCRIPT: usize = 256 * 1024;
const MAX_PASSWORD: usize = 1024;
const PREVIEW: usize = 160;
const CLOSE_WAIT: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------------------------------------
// Saved profiles

#[derive(Serialize)]
pub struct DbProfileView {
    pub id: String,
    pub label: String,
    pub engine: DbEngine,
    pub via: Option<String>,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password_stored: bool,
    pub database: Option<String>,
    pub tls: DbTls,
    pub read_only: bool,
    pub tone: Tone,
    pub workspace: Option<String>,
    pub updated_ms: u64,
}

impl From<&DbProfile> for DbProfileView {
    fn from(p: &DbProfile) -> Self {
        Self {
            id: p.id.to_string(),
            label: p.label.clone(),
            engine: p.engine,
            via: p.via.map(|v| v.to_string()),
            host: p.host.clone(),
            port: p.port,
            user: p.user.clone(),
            password_stored: p.password.is_some(),
            database: p.database.clone(),
            tls: p.tls,
            read_only: p.read_only,
            tone: p.tone,
            workspace: p.workspace.clone(),
            updated_ms: p.updated_ms,
        }
    }
}

/// What to do with the stored password when a profile is saved.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PasswordInput {
    /// Keep whatever is stored (nothing, for a new profile).
    Keep,
    /// Store this password.
    Set { password: String },
    /// Store none: ask on every connect.
    Ask,
}

#[derive(Deserialize)]
pub struct DbProfileInput {
    pub id: Option<String>,
    pub label: String,
    pub engine: DbEngine,
    #[serde(default)]
    pub via: Option<String>,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: PasswordInput,
    #[serde(default)]
    pub database: Option<String>,
    #[serde(default)]
    pub tls: DbTls,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub tone: Tone,
    #[serde(default)]
    pub workspace: Option<String>,
}

fn clean(field: &str, value: &str, max: usize) -> CmdResult<String> {
    let v = value.trim();
    if v.is_empty() {
        return Err(AppError::invalid(format!("{field} is required")));
    }
    if v.len() > max || v.chars().any(char::is_control) {
        return Err(AppError::invalid(format!("{field} is malformed")));
    }
    Ok(v.to_owned())
}

fn optional(field: &str, value: Option<&str>, max: usize) -> CmdResult<Option<String>> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => clean(field, v, max).map(Some),
        None => Ok(None),
    }
}

fn check_password(pw: &str) -> CmdResult<()> {
    if pw.len() > MAX_PASSWORD || pw.contains('\0') {
        return Err(AppError::invalid("the password is malformed"));
    }
    Ok(())
}

/// Builds the profile `input` describes, on top of the stored one when it has an id. The result
/// is not saved.
fn build_profile(vault: &Vault, input: DbProfileInput) -> CmdResult<DbProfile> {
    let label = clean("label", &input.label, 128)?;
    let host = clean("server", &input.host, 253)?;
    if host.contains(char::is_whitespace) {
        return Err(AppError::invalid("server must not contain whitespace"));
    }
    if input.port == 0 {
        return Err(AppError::invalid("port must be between 1 and 65535"));
    }
    let user = clean("user", &input.user, 128)?;
    let database = optional("database", input.database.as_deref(), 128)?;
    let workspace = optional("workspace", input.workspace.as_deref(), 128)?;
    let via = match input
        .via
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        Some(raw) => {
            let id = parse_id(raw)?;
            vault
                .get::<HostProfile>(id)?
                .ok_or(AppError::NotFound("SSH host"))?;
            Some(id)
        }
        None => None,
    };
    let existing = match &input.id {
        Some(raw) => Some(
            vault
                .get::<DbProfile>(parse_id(raw)?)?
                .ok_or(AppError::NotFound("database connection"))?,
        ),
        None => None,
    };
    let password = match input.password {
        PasswordInput::Set { password } if !password.is_empty() => {
            check_password(&password)?;
            Some(secret_from(password))
        }
        PasswordInput::Set { .. } | PasswordInput::Ask => None,
        PasswordInput::Keep => existing.as_ref().and_then(|p| p.password.clone()),
    };
    let id = match &existing {
        Some(p) => p.id,
        None => Id::random()?,
    };
    Ok(DbProfile {
        id,
        label,
        engine: input.engine,
        via,
        host,
        port: input.port,
        user,
        password,
        database,
        tls: input.tls,
        read_only: input.read_only,
        tone: input.tone,
        workspace,
        updated_ms: existing.as_ref().map_or(0, |p| p.updated_ms),
    })
}

#[tauri::command]
pub async fn db_profiles_list(state: State<'_, AppState>) -> CmdResult<Vec<DbProfileView>> {
    let vault = state.0.vault.clone();
    blocking(move || {
        let mut all = vault.list::<DbProfile>()?;
        all.sort_by_cached_key(|p| p.label.to_lowercase());
        Ok(all.iter().map(DbProfileView::from).collect())
    })
    .await
}

#[tauri::command]
pub async fn db_profile_save(
    state: State<'_, AppState>,
    input: DbProfileInput,
) -> CmdResult<DbProfileView> {
    let vault = state.0.vault.clone();
    blocking(move || {
        let mut profile = build_profile(&vault, input)?;
        vault.put(&mut profile)?;
        Ok(DbProfileView::from(&profile))
    })
    .await
}

#[tauri::command]
pub async fn db_profile_delete(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let id = parse_id(&id)?;
    let vault = state.0.vault.clone();
    blocking(move || {
        vault
            .get::<DbProfile>(id)?
            .ok_or(AppError::NotFound("database connection"))?;
        // Scripts saved for this connection stay, available to every connection.
        for mut s in vault.list::<DbScript>()? {
            if s.database == Some(id) {
                s.database = None;
                vault.put(&mut s)?;
            }
        }
        vault.remove(id)?;
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Saved scripts

#[derive(Serialize)]
pub struct DbScriptView {
    pub id: String,
    pub label: String,
    pub database: Option<String>,
    pub body: String,
    pub updated_ms: u64,
}

impl From<&DbScript> for DbScriptView {
    fn from(s: &DbScript) -> Self {
        Self {
            id: s.id.to_string(),
            label: s.label.clone(),
            database: s.database.map(|d| d.to_string()),
            body: s.body.clone(),
            updated_ms: s.updated_ms,
        }
    }
}

#[tauri::command]
pub async fn db_scripts_list(state: State<'_, AppState>) -> CmdResult<Vec<DbScriptView>> {
    let vault = state.0.vault.clone();
    blocking(move || {
        let mut all = vault.list::<DbScript>()?;
        all.sort_by_cached_key(|s| s.label.to_lowercase());
        Ok(all.iter().map(DbScriptView::from).collect())
    })
    .await
}

#[tauri::command]
pub async fn db_script_save(
    state: State<'_, AppState>,
    id: Option<String>,
    label: String,
    database: Option<String>,
    body: String,
) -> CmdResult<DbScriptView> {
    let vault = state.0.vault.clone();
    blocking(move || {
        let label = clean("name", &label, 128)?;
        if body.trim().is_empty() || body.len() > MAX_SAVED_SCRIPT {
            return Err(AppError::invalid("a saved script must be 1 B to 256 KiB"));
        }
        let database = match database.as_deref().filter(|d| !d.is_empty()) {
            Some(raw) => {
                let id = parse_id(raw)?;
                vault
                    .get::<DbProfile>(id)?
                    .ok_or(AppError::NotFound("database connection"))?;
                Some(id)
            }
            None => None,
        };
        let mut script = match id {
            Some(raw) => vault
                .get::<DbScript>(parse_id(&raw)?)?
                .ok_or(AppError::NotFound("script"))?,
            None => DbScript {
                id: Id::random()?,
                label: String::new(),
                database: None,
                body: String::new(),
                updated_ms: 0,
            },
        };
        script.label = label;
        script.database = database;
        script.body = body;
        vault.put(&mut script)?;
        Ok(DbScriptView::from(&script))
    })
    .await
}

#[tauri::command]
pub async fn db_script_delete(state: State<'_, AppState>, id: String) -> CmdResult<()> {
    let id = parse_id(&id)?;
    let vault = state.0.vault.clone();
    blocking(move || {
        vault
            .get::<DbScript>(id)?
            .ok_or(AppError::NotFound("script"))?;
        vault.remove(id)?;
        Ok(())
    })
    .await
}

// ---------------------------------------------------------------------------------------------
// Open connections

/// One open connection, as the frontend knows it by number.
pub struct DbConn {
    profile: Id,
    engine: Engine,
    tone: Tone,
    read_only: bool,
    /// Kept for the catalog connection, which is opened later with the same settings.
    params: Params,
    dial: db::Dialer,
    main: AsyncMutex<Option<Session>>,
    meta: AsyncMutex<Option<Session>>,
    canceller: db::Canceller,
    /// The database the catalog connection should use (PostgreSQL browses one at a time).
    database: std::sync::Mutex<Option<String>>,
    busy: AtomicBool,
    stop: AtomicBool,
    closed: AtomicBool,
    _lease: Option<Lease>,
}

/// Marks a connection busy until dropped, however the work holding it ends.
struct Busy(Arc<DbConn>);

impl Busy {
    fn take(c: &Arc<DbConn>) -> CmdResult<Self> {
        c.busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| AppError::invalid("a statement is still running on this connection"))?;
        Ok(Self(c.clone()))
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.busy.store(false, Ordering::Release);
    }
}

fn engine_of(e: DbEngine) -> Engine {
    match e {
        DbEngine::Postgres => Engine::Postgres,
        DbEngine::Mysql => Engine::Mysql,
    }
}

fn tls_of(t: DbTls) -> TlsMode {
    match t {
        DbTls::Off => TlsMode::Off,
        DbTls::Encrypt => TlsMode::Encrypt,
        DbTls::Verify => TlsMode::Verify,
    }
}

fn ssh_dialer(handle: LinkHandle, host: String, port: u16) -> db::Dialer {
    Arc::new(move || {
        let (handle, host) = (handle.clone(), host.clone());
        Box::pin(async move {
            let sess = handle
                .session(SSH_WAIT)
                .await
                .map_err(|e| io::Error::other(format!("SSH: {e}")))?;
            let channel = sess.direct_tcpip(&host, port).await.map_err(|e| {
                io::Error::new(
                    io::ErrorKind::ConnectionRefused,
                    format!("the SSH server could not open {host}:{port}: {e}"),
                )
            })?;
            Ok(Box::new(channel) as db::Stream)
        })
    })
}

/// Everything needed to connect, taken from a profile while the vault is open.
struct Plan {
    params: Params,
    via: Option<Id>,
    tone: Tone,
    read_only: bool,
}

fn plan_for(vault: &Vault, profile: &DbProfile, password: Option<String>) -> CmdResult<Plan> {
    if let Some(via) = profile.via
        && vault.get::<HostProfile>(via)?.is_none()
    {
        return Err(AppError::invalid(
            "the SSH host this connection goes through was deleted; choose another in its settings",
        ));
    }
    let password = match password.filter(|p| !p.is_empty()) {
        Some(p) => {
            check_password(&p)?;
            Some(p)
        }
        None => profile
            .password
            .as_ref()
            .map(|p| p.expose_secret().to_owned()),
    };
    Ok(Plan {
        params: Params {
            engine: engine_of(profile.engine),
            host: profile.host.clone(),
            port: profile.port,
            user: profile.user.clone(),
            password,
            database: profile.database.clone(),
            tls: tls_of(profile.tls),
            read_only: profile.read_only,
        },
        via: profile.via,
        tone: profile.tone,
        read_only: profile.read_only,
    })
}

/// The dialer for a plan, plus the lease that keeps its SSH link up.
fn route(core: &Arc<Core>, plan: &Plan) -> CmdResult<(db::Dialer, Option<Lease>)> {
    Ok(match plan.via {
        Some(host) => {
            let (lease, handle) = core.lease(host)?;
            let dial = ssh_dialer(handle, plan.params.host.clone(), plan.params.port);
            (dial, Some(lease))
        }
        None => (
            db::tcp_dialer(plan.params.host.clone(), plan.params.port),
            None,
        ),
    })
}

fn unlocked(core: &Core) -> CmdResult<()> {
    if core.vault.is_unlocked() {
        Ok(())
    } else {
        Err(VaultError::Locked.into())
    }
}

fn conn(core: &Core, session: u32) -> CmdResult<Arc<DbConn>> {
    lock(&core.dbs)
        .get(&session)
        .cloned()
        .ok_or(AppError::NotFound("database session"))
}

#[derive(Serialize)]
pub struct OpenView {
    pub session: u32,
    pub profile: String,
    pub info: Info,
}

#[tauri::command]
pub async fn db_open(
    state: State<'_, AppState>,
    profile: String,
    password: Option<String>,
) -> CmdResult<OpenView> {
    let core = state.0.clone();
    unlocked(&core)?;
    let id = parse_id(&profile)?;
    if lock(&core.dbs).len() >= MAX_OPEN {
        return Err(AppError::invalid(
            "too many open database connections; close some first",
        ));
    }
    let vault = core.vault.clone();
    let plan = blocking(move || {
        let p = vault
            .get::<DbProfile>(id)?
            .ok_or(AppError::NotFound("database connection"))?;
        plan_for(&vault, &p, password)
    })
    .await?;
    let (dial, lease) = route(&core, &plan)?;
    let mut sess = Session::connect(plan.params.clone(), dial.clone()).await?;
    let info = match sess.info().await {
        Ok(info) => info,
        Err(e) => {
            sess.close().await;
            return Err(e.into());
        }
    };
    let entry = DbConn {
        profile: id,
        engine: plan.params.engine,
        tone: plan.tone,
        read_only: plan.read_only,
        database: std::sync::Mutex::new(Some(info.database.clone()).filter(|d| !d.is_empty())),
        canceller: sess.canceller(),
        params: plan.params,
        dial,
        main: AsyncMutex::new(Some(sess)),
        meta: AsyncMutex::new(None),
        busy: AtomicBool::new(false),
        stop: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        _lease: lease,
    };
    let session = core.next_id();
    lock(&core.dbs).insert(session, Arc::new(entry));
    Ok(OpenView {
        session,
        profile: id.to_string(),
        info,
    })
}

/// Connects with the settings in `input`, saved or not, reports what it found and disconnects:
/// the connection editor's "Test" button.
#[tauri::command]
pub async fn db_test(
    state: State<'_, AppState>,
    input: DbProfileInput,
    password: Option<String>,
) -> CmdResult<Info> {
    let core = state.0.clone();
    unlocked(&core)?;
    let vault = core.vault.clone();
    let plan = blocking(move || {
        let p = build_profile(&vault, input)?;
        plan_for(&vault, &p, password)
    })
    .await?;
    let (dial, _lease) = route(&core, &plan)?;
    let mut sess = Session::connect(plan.params.clone(), dial).await?;
    let info = sess.info().await;
    sess.close().await;
    Ok(info?)
}

async fn close_conn(c: Arc<DbConn>) {
    c.closed.store(true, Ordering::Release);
    c.stop.store(true, Ordering::Release);
    if c.busy.load(Ordering::Acquire) {
        let _ = tokio::time::timeout(CLOSE_WAIT, c.canceller.cancel()).await;
    }
    let meta = c.meta.lock().await.take();
    if let Some(s) = meta {
        let _ = tokio::time::timeout(CLOSE_WAIT, s.close()).await;
    }
    let main = c.main.lock().await.take();
    if let Some(s) = main {
        let _ = tokio::time::timeout(CLOSE_WAIT, s.close()).await;
    }
}

#[tauri::command]
pub async fn db_close(state: State<'_, AppState>, session: u32) -> CmdResult<()> {
    let gone = lock(&state.0.dbs).remove(&session);
    if let Some(c) = gone {
        tauri::async_runtime::spawn(close_conn(c));
    }
    Ok(())
}

/// Closes every open connection: the frontend that knew them is gone.
pub fn close_all(core: &Core) {
    let all: Vec<Arc<DbConn>> = lock(&core.dbs).drain().map(|(_, c)| c).collect();
    for c in all {
        tauri::async_runtime::spawn(close_conn(c));
    }
}

#[tauri::command]
pub async fn db_cancel(state: State<'_, AppState>, session: u32) -> CmdResult<()> {
    let c = conn(&state.0, session)?;
    c.stop.store(true, Ordering::Release);
    if c.busy.load(Ordering::Acquire) {
        c.canceller.cancel().await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Running statements

/// Byte offsets and the UTF-16 offsets the editor uses, converted walking forward.
struct Units<'a> {
    text: &'a str,
    byte: usize,
    units: u32,
}

impl<'a> Units<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            byte: 0,
            units: 0,
        }
    }

    /// The UTF-16 offset of byte offset `at`, which must sit on a character boundary.
    fn of(&mut self, at: usize) -> u32 {
        if at < self.byte {
            self.byte = 0;
            self.units = 0;
        }
        let at = at.min(self.text.len());
        let step = self.text.get(self.byte..at).map_or(0, |s| {
            s.chars()
                .map(|c| u32::try_from(c.len_utf16()).unwrap_or(2))
                .sum()
        });
        self.units = self.units.saturating_add(step);
        self.byte = at;
        self.units
    }
}

/// The byte offset of UTF-16 offset `at` in `text`, rounded down to a character boundary.
fn byte_at(text: &str, at: u32) -> usize {
    let mut units = 0u32;
    for (b, c) in text.char_indices() {
        let next = units.saturating_add(u32::try_from(c.len_utf16()).unwrap_or(2));
        if next > at {
            return b;
        }
        units = next;
    }
    text.len()
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunScope {
    /// Every statement in the script.
    All,
    /// The statement at the cursor.
    Cursor { at: u32 },
    /// Every statement in the selection.
    Range { from: u32, to: u32 },
}

#[derive(Serialize)]
pub struct StatementView {
    pub from: u32,
    pub to: u32,
    pub kind: Kind,
    pub preview: String,
}

#[derive(Serialize)]
pub struct Reason {
    pub index: usize,
    pub preview: String,
    pub why: String,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunReply {
    /// Nothing ran: these statements need the user's go-ahead first.
    Confirm { reasons: Vec<Reason> },
    /// Running; events follow on the channel.
    Started { statements: Vec<StatementView> },
}

#[derive(Clone, Serialize)]
pub struct OutcomeView {
    #[serde(flatten)]
    pub outcome: Outcome,
    /// Where in the script the error points, as a UTF-16 offset.
    pub error_at: Option<u32>,
}

#[derive(Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunEvent {
    Running {
        index: usize,
    },
    Result {
        index: usize,
        outcome: Box<OutcomeView>,
    },
    Failed {
        index: usize,
        error: String,
    },
    Done {
        ran: usize,
        skipped: usize,
        cancelled: bool,
        in_transaction: bool,
        /// Manual-commit mode opened a transaction before the first statement.
        began: bool,
        ms: u64,
        info: Option<Info>,
    },
}

fn preview(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= PREVIEW {
        return flat;
    }
    let mut cut: String = flat.chars().take(PREVIEW - 1).collect();
    cut.push('…');
    cut
}

fn kind_text(kind: Kind) -> &'static str {
    match kind {
        Kind::Query => "reads data",
        Kind::Write => "changes data",
        Kind::Schema => "changes the schema or permissions",
        Kind::Transaction => "controls a transaction",
        Kind::Session => "changes session settings",
        Kind::Other => "may change data",
    }
}

/// The statements a run covers, with their offsets relative to the whole script.
fn pick(engine: Engine, script: &str, scope: &RunScope) -> Vec<Statement> {
    match *scope {
        RunScope::All => db::split(engine, script),
        RunScope::Cursor { at } => {
            let all = db::split(engine, script);
            db::at_cursor(&all, byte_at(script, at))
                .cloned()
                .into_iter()
                .collect()
        }
        RunScope::Range { from, to } => {
            let (a, b) = (byte_at(script, from.min(to)), byte_at(script, from.max(to)));
            db::split(engine, &script[a..b])
                .into_iter()
                .map(|mut s| {
                    s.start += a;
                    s.end += a;
                    s
                })
                .collect()
        }
    }
}

/// Why each statement needs a go-ahead, if any does.
fn reasons(stmts: &[Statement], tone: Tone) -> Vec<Reason> {
    let mut out = Vec::new();
    for (index, s) in stmts.iter().enumerate() {
        let why = if let Some(d) = &s.danger {
            Some(format!("it {d}"))
        } else if tone == Tone::Production
            && matches!(s.kind, Kind::Write | Kind::Schema | Kind::Other)
        {
            Some(format!(
                "it {} on a production connection",
                kind_text(s.kind)
            ))
        } else {
            None
        };
        if let Some(why) = why {
            out.push(Reason {
                index,
                preview: preview(&s.text),
                why,
            });
        }
    }
    out
}

/// Finds where a MySQL syntax error points: it quotes the text from that spot on ("near '…' at
/// line N") rather than giving an offset.
fn mysql_near(stmt: &str, message: &str) -> Option<u32> {
    let rest = message.split_once("near '")?.1;
    let (near, line) = rest.rsplit_once("' at line ")?;
    let line: usize = line.trim().parse().ok()?;
    let line_start = if line <= 1 {
        0
    } else {
        stmt.match_indices('\n').nth(line - 2)?.0 + 1
    };
    // MySQL quotes at most 80 bytes, possibly cut mid-character; a shorter prefix still finds it.
    let probe: String = near.chars().take(24).collect();
    if probe.is_empty() {
        return None;
    }
    let found = stmt.get(line_start..)?.find(&probe)? + line_start;
    u32::try_from(stmt[..found].chars().count() + 1).ok()
}

/// `shift` is how many characters Citadel put in front of the statement (an `EXPLAIN `).
fn error_at(
    engine: Engine,
    script: &str,
    stmt: &Statement,
    shift: usize,
    out: &Outcome,
) -> Option<u32> {
    let err = out.error.as_ref()?;
    let position = err.position.or_else(|| {
        (engine == Engine::Mysql && err.code.as_deref() == Some("1064"))
            .then(|| mysql_near(&stmt.text, &err.message))
            .flatten()
    })?;
    let chars = usize::try_from(position.checked_sub(1)?)
        .ok()?
        .saturating_sub(shift);
    let within: u32 = stmt
        .text
        .chars()
        .skip(shift)
        .take(chars)
        .map(|c| u32::try_from(c.len_utf16()).unwrap_or(2))
        .sum();
    Some(Units::new(script).of(stmt.start).saturating_add(within))
}

fn elapsed_ms(t: Instant) -> u64 {
    u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn db_run(
    state: State<'_, AppState>,
    session: u32,
    script: String,
    scope: RunScope,
    limit: u32,
    stop_on_error: bool,
    confirmed: bool,
    explain: bool,
    manual: bool,
    feed: Channel<RunEvent>,
) -> CmdResult<RunReply> {
    let core = state.0.clone();
    unlocked(&core)?;
    if script.len() > MAX_SCRIPT {
        return Err(AppError::invalid("the script exceeds 1 MiB"));
    }
    let c = conn(&core, session)?;
    let mut stmts = pick(c.engine, &script, &scope);
    if stmts.is_empty() {
        return Err(AppError::invalid("there is no statement to run here"));
    }
    if explain {
        stmts = explained(stmts)?;
    }
    if c.read_only
        && let Some((i, s)) = stmts.iter().enumerate().find(|(_, s)| !s.read_only_ok())
    {
        let which = if stmts.len() > 1 {
            format!("statement {} ", i + 1)
        } else {
            String::new()
        };
        return Err(AppError::invalid(format!(
            "this connection is read-only and {which}{}, so nothing was run",
            kind_text(s.kind)
        )));
    }
    if !confirmed {
        let reasons = reasons(&stmts, c.tone);
        if !reasons.is_empty() {
            return Ok(RunReply::Confirm { reasons });
        }
    }
    let busy = Busy::take(&c)?;
    c.stop.store(false, Ordering::Release);
    let mut units = Units::new(&script);
    let views: Vec<StatementView> = stmts
        .iter()
        .map(|s| StatementView {
            from: units.of(s.start),
            to: units.of(s.end),
            kind: s.kind,
            preview: preview(&s.text),
        })
        .collect();
    let limits = Limits {
        rows: usize::try_from(limit)
            .unwrap_or(db::MAX_ROWS)
            .clamp(1, db::MAX_ROWS),
    };
    let run = Run {
        begin: manual && !c.read_only && needs_tx(c.engine, &stmts),
        script,
        stmts,
        limits,
        stop_on_error,
        shift: if explain { EXPLAIN.chars().count() } else { 0 },
    };
    tauri::async_runtime::spawn(run_all(busy, run, feed));
    Ok(RunReply::Started { statements: views })
}

const EXPLAIN: &str = "EXPLAIN ";

/// Turns statements into `EXPLAIN` of them, which plans without running them.
fn explained(stmts: Vec<Statement>) -> CmdResult<Vec<Statement>> {
    stmts
        .into_iter()
        .map(|s| {
            if !matches!(s.kind, Kind::Query | Kind::Write) {
                return Err(AppError::invalid(
                    "EXPLAIN works on queries and data changes only",
                ));
            }
            Ok(Statement {
                text: format!("{EXPLAIN}{}", s.text),
                kind: Kind::Query,
                danger: None,
                tx: db::TxEffect::None,
                ..s
            })
        })
        .collect()
}

/// Whether manual-commit mode should open a transaction before running `stmts`: they change
/// something the server can take back, and the script does not manage transactions itself.
fn needs_tx(engine: Engine, stmts: &[Statement]) -> bool {
    let changes = stmts.iter().any(|s| match s.kind {
        Kind::Write | Kind::Other => true,
        // PostgreSQL rolls back schema changes too; MySQL commits around them.
        Kind::Schema => engine == Engine::Postgres,
        _ => false,
    });
    changes
        && stmts
            .iter()
            .all(|s| s.tx == db::TxEffect::None && !outside_tx_only(engine, &s.text))
}

/// PostgreSQL statements that refuse to run inside a transaction block.
fn outside_tx_only(engine: Engine, text: &str) -> bool {
    if engine != Engine::Postgres {
        return false;
    }
    let head: String = text
        .split_whitespace()
        .take(4)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_uppercase();
    [
        "VACUUM",
        "CLUSTER",
        "REINDEX",
        "CREATE DATABASE",
        "DROP DATABASE",
        "CREATE TABLESPACE",
        "DROP TABLESPACE",
        "ALTER SYSTEM",
    ]
    .iter()
    .any(|p| head.starts_with(p))
        || text.to_ascii_uppercase().contains("CONCURRENTLY")
}

struct Run {
    /// Open a transaction first (manual-commit mode).
    begin: bool,
    script: String,
    stmts: Vec<Statement>,
    limits: Limits,
    stop_on_error: bool,
    shift: usize,
}

async fn run_all(busy: Busy, run: Run, feed: Channel<RunEvent>) {
    let c = busy.0.clone();
    let started = Instant::now();
    let mut ran = 0usize;
    let mut in_transaction = false;
    let mut began = false;
    let mut info = None;
    let mut guard = c.main.lock().await;
    match guard.as_mut() {
        None => {
            let _ = feed.send(RunEvent::Failed {
                index: 0,
                error: "the connection was closed".to_owned(),
            });
        }
        Some(sess) => {
            in_transaction = sess.in_transaction();
            let mut refresh = false;
            let mut go = true;
            if run.begin && !in_transaction {
                let begin = db::split(c.engine, "BEGIN");
                if let Some(stmt) = begin.first() {
                    let failure = match sess.run(stmt, run.limits).await {
                        Ok(out) => {
                            in_transaction = out.in_transaction;
                            out.error.map(|e| e.to_string())
                        }
                        Err(e) => Some(e.to_string()),
                    };
                    match failure {
                        None => began = true,
                        Some(e) => {
                            go = false;
                            let _ = feed.send(RunEvent::Failed {
                                index: 0,
                                error: format!(
                                    "could not start a transaction, so nothing ran: {e}"
                                ),
                            });
                        }
                    }
                }
            }
            for (index, stmt) in run.stmts.iter().enumerate() {
                if !go || c.stop.load(Ordering::Acquire) {
                    break;
                }
                let _ = feed.send(RunEvent::Running { index });
                let result = sess.run(stmt, run.limits).await;
                ran += 1;
                refresh |= stmt.kind == Kind::Session;
                match result {
                    Ok(out) => {
                        in_transaction = out.in_transaction;
                        refresh |= out.reconnected;
                        let failed = out.error.is_some();
                        let error_at = error_at(c.engine, &run.script, stmt, run.shift, &out);
                        let _ = feed.send(RunEvent::Result {
                            index,
                            outcome: Box::new(OutcomeView {
                                outcome: out,
                                error_at,
                            }),
                        });
                        if failed && run.stop_on_error {
                            break;
                        }
                    }
                    Err(e) => {
                        in_transaction = sess.in_transaction();
                        let _ = feed.send(RunEvent::Failed {
                            index,
                            error: e.to_string(),
                        });
                        break;
                    }
                }
            }
            if refresh {
                info = sess.info().await.ok();
            }
        }
    }
    drop(guard);
    if let Some(i) = &info {
        let now = Some(i.database.clone()).filter(|d| !d.is_empty());
        let changed = {
            let mut db = lock(&c.database);
            let changed = *db != now;
            *db = now;
            changed
        };
        if changed {
            let old = c.meta.lock().await.take();
            if let Some(m) = old {
                tauri::async_runtime::spawn(async move {
                    let _ = tokio::time::timeout(CLOSE_WAIT, m.close()).await;
                });
            }
        }
    }
    let cancelled = c.stop.load(Ordering::Acquire);
    // Free the connection before saying so, so a run started on `Done` is not refused.
    drop(busy);
    let _ = feed.send(RunEvent::Done {
        ran,
        skipped: run.stmts.len().saturating_sub(ran),
        cancelled,
        in_transaction,
        began,
        ms: elapsed_ms(started),
        info,
    });
}

// ---------------------------------------------------------------------------------------------
// Catalog

/// The catalog connection, opened on first use.
async fn meta(c: &DbConn) -> CmdResult<AsyncGuard<'_, Option<Session>>> {
    let mut guard = c.meta.lock().await;
    if c.closed.load(Ordering::Acquire) {
        return Err(AppError::NotFound("database session"));
    }
    if guard.is_none() {
        let mut params = c.params.clone();
        params.read_only = true;
        params.database = lock(&c.database).clone();
        *guard = Some(Session::connect(params, c.dial.clone()).await?);
    }
    Ok(guard)
}

fn live(slot: &mut Option<Session>) -> CmdResult<&mut Session> {
    slot.as_mut().ok_or(AppError::NotFound("database session"))
}

#[derive(Serialize)]
pub struct SchemasView {
    pub databases: Vec<String>,
    pub schemas: Vec<String>,
}

#[tauri::command]
pub async fn db_schemas(state: State<'_, AppState>, session: u32) -> CmdResult<SchemasView> {
    unlocked(&state.0)?;
    let c = conn(&state.0, session)?;
    let mut g = meta(&c).await?;
    let s = live(&mut g)?;
    let databases = s.databases().await?;
    let schemas = match c.engine {
        Engine::Mysql => databases.clone(),
        Engine::Postgres => s.schemas().await?,
    };
    Ok(SchemasView { databases, schemas })
}

#[tauri::command]
pub async fn db_tables(
    state: State<'_, AppState>,
    session: u32,
    schema: String,
) -> CmdResult<Vec<TableInfo>> {
    unlocked(&state.0)?;
    let c = conn(&state.0, session)?;
    let mut g = meta(&c).await?;
    Ok(live(&mut g)?.tables(&schema).await?)
}

#[tauri::command]
pub async fn db_columns(
    state: State<'_, AppState>,
    session: u32,
    schema: String,
    table: Option<String>,
) -> CmdResult<Vec<ColumnInfo>> {
    unlocked(&state.0)?;
    let c = conn(&state.0, session)?;
    let mut g = meta(&c).await?;
    Ok(live(&mut g)?.columns(&schema, table.as_deref()).await?)
}

/// Switches the connection to another database on the same server.
#[tauri::command]
pub async fn db_use(state: State<'_, AppState>, session: u32, database: String) -> CmdResult<Info> {
    unlocked(&state.0)?;
    let c = conn(&state.0, session)?;
    let name = clean("database", &database, 128)?;
    let busy = Busy::take(&c)?;
    let info = {
        let mut g = c.main.lock().await;
        let s = live(&mut g)?;
        s.use_database(&name).await?;
        s.info().await?
    };
    *lock(&c.database) = Some(info.database.clone()).filter(|d| !d.is_empty());
    let old = c.meta.lock().await.take();
    drop(busy);
    if let Some(m) = old {
        tauri::async_runtime::spawn(async move {
            let _ = tokio::time::timeout(CLOSE_WAIT, m.close()).await;
        });
    }
    Ok(info)
}

/// Which saved connection an open session belongs to, for the frontend after a reload.
#[derive(Serialize)]
pub struct OpenSummary {
    pub session: u32,
    pub profile: String,
    pub busy: bool,
}

#[tauri::command]
pub async fn db_sessions(state: State<'_, AppState>) -> CmdResult<Vec<OpenSummary>> {
    Ok(lock(&state.0.dbs)
        .iter()
        .map(|(id, c)| OpenSummary {
            session: *id,
            profile: c.profile.to_string(),
            busy: c.busy.load(Ordering::Acquire),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets_convert_between_bytes_and_utf16() {
        let s = "a€😀b";
        // a=1 byte/1 unit, €=3/1, 😀=4/2, b=1/1
        assert_eq!(byte_at(s, 0), 0);
        assert_eq!(byte_at(s, 1), 1);
        assert_eq!(byte_at(s, 2), 4);
        // Inside the surrogate pair rounds down to the character's start.
        assert_eq!(byte_at(s, 3), 4);
        assert_eq!(byte_at(s, 4), 8);
        assert_eq!(byte_at(s, 99), s.len());
        let mut u = Units::new(s);
        assert_eq!(u.of(1), 1);
        assert_eq!(u.of(4), 2);
        assert_eq!(u.of(8), 4);
        assert_eq!(u.of(9), 5);
        // Going back restarts the walk.
        assert_eq!(u.of(4), 2);
    }

    #[test]
    fn scopes_pick_the_right_statements() {
        let script = "select 1;\nselect 'é';\nselect 3;";
        let all = pick(Engine::Postgres, script, &RunScope::All);
        assert_eq!(all.len(), 3);
        // The cursor in the second statement (after the é, in UTF-16 units).
        let at = u32::try_from("select 1;\nselect 'é".encode_utf16().count()).unwrap();
        let one = pick(Engine::Postgres, script, &RunScope::Cursor { at });
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].text, "select 'é'");
        // A selection covering the last two, given backwards.
        let from = u32::try_from(script.encode_utf16().count()).unwrap();
        let to = u32::try_from("select 1;\n".encode_utf16().count()).unwrap();
        let range = pick(Engine::Postgres, script, &RunScope::Range { from, to });
        assert_eq!(range.len(), 2);
        assert_eq!(&script[range[0].start..range[0].end], "select 'é'");
        assert_eq!(&script[range[1].start..range[1].end], "select 3");
    }

    #[test]
    fn risky_statements_need_a_go_ahead() {
        let stmts = db::split(
            Engine::Postgres,
            "select 1; delete from t; update t set a = 1 where id = 2; drop table t",
        );
        let plain = reasons(&stmts, Tone::Development);
        assert_eq!(
            plain.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![1, 3]
        );
        let prod = reasons(&stmts, Tone::Production);
        assert_eq!(
            prod.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert!(prod[1].why.contains("production"));
    }

    #[test]
    fn explain_wraps_queries_and_refuses_the_rest() {
        let stmts = db::split(Engine::Postgres, "delete from t where id = 1");
        let out = explained(stmts).unwrap();
        assert_eq!(out[0].text, "EXPLAIN delete from t where id = 1");
        assert_eq!(out[0].kind, Kind::Query);
        assert!(out[0].read_only_ok());
        assert!(explained(db::split(Engine::Postgres, "drop table t")).is_err());
    }

    #[test]
    fn error_positions_map_into_the_script() {
        let script = "select 1;\nselect ¤ from t";
        let stmts = db::split(Engine::Postgres, script);
        let out = Outcome {
            error: Some(db::ServerError {
                message: "syntax error".into(),
                position: Some(8),
                ..Default::default()
            }),
            ..Default::default()
        };
        let at = error_at(Engine::Postgres, script, &stmts[1], 0, &out).unwrap();
        let expect = u32::try_from("select 1;\nselect ".encode_utf16().count()).unwrap();
        assert_eq!(at, expect);
        // With "EXPLAIN " in front, the server counts from the start of that.
        let shifted = Outcome {
            error: Some(db::ServerError {
                position: Some(16),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(
            error_at(Engine::Postgres, script, &stmts[1], 8, &shifted),
            Some(expect)
        );
    }

    #[test]
    fn mysql_syntax_errors_are_located_from_the_quoted_text() {
        let stmt = "select *\nfrom t\nwhere x = = 1";
        let msg = "You have an error in your SQL syntax; check the manual that corresponds to your MariaDB server version for the right syntax to use near '= 1' at line 3";
        let pos = mysql_near(stmt, msg).unwrap();
        let at = usize::try_from(pos - 1).unwrap();
        assert_eq!(&stmt[at..], "= 1");
        assert_eq!(mysql_near(stmt, "near '' at line 1"), None);
        assert_eq!(mysql_near(stmt, "no position here"), None);
    }

    #[test]
    fn manual_commit_wraps_only_what_a_transaction_can_hold() {
        let pg = |sql: &str| needs_tx(Engine::Postgres, &db::split(Engine::Postgres, sql));
        let my = |sql: &str| needs_tx(Engine::Mysql, &db::split(Engine::Mysql, sql));
        assert!(pg("update t set a = 1 where id = 2"));
        assert!(pg("select 1; alter table t add column b int"));
        assert!(!pg("select 1"));
        assert!(!pg("begin; update t set a = 1 where id = 2; commit"));
        assert!(!pg("update t set a = 1 where id = 2; vacuum t"));
        assert!(!pg("create index concurrently i on t (a)"));
        assert!(my("delete from t where id = 1"));
        assert!(!my("alter table t add column b int"));
    }

    #[test]
    fn previews_are_flat_and_short() {
        assert_eq!(preview("select\n  1,\n\t2"), "select 1, 2");
        let long = "x".repeat(500);
        assert_eq!(preview(&long).chars().count(), PREVIEW);
        assert!(preview(&long).ends_with('…'));
    }
}
