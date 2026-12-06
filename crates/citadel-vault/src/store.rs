use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chacha20poly1305::XChaCha20Poly1305;
use redb::{
    Database, ReadOnlyTable, ReadTransaction, ReadableDatabase, ReadableTable, TableDefinition,
    TableError, WriteTransaction,
};
use secrecy::SecretString;
use serde::Serialize;
use tokio::sync::watch;
use tokio::time::Instant;

use crate::envelope::{self, Bundle, HEADER_LEN, KeyHeader, Sealed};
use crate::kdf::KdfParams;
use crate::model::sealed::Sealed as _;
use crate::model::{
    DbProfile, DbScript, Entry, HostProfile, IdentityKey, KnownHost, LIVE_TABLES, Record, Snippet,
    SyncTarget, Tombstone, TunnelSpec,
};
use crate::{Id, Result, VaultError, codec, crypto};

type Table = TableDefinition<'static, [u8; 16], &'static [u8]>;

const META: TableDefinition<'static, &'static str, &'static [u8]> = TableDefinition::new("meta");
const HEADER_KEY: &str = "header";
const FORMAT_KEY: &str = "format";
const RETIRED_KEY: &str = "retired";
const MAX_RETIRED: usize = 8;
pub const STORE_FORMAT: u32 = 1;
const BACKUP_PREFIX: &str = "citadel-";
const BACKUP_EXT: &str = ".ctdl";
const CACHE_BYTES: usize = 4 << 20;
const AAD_DOMAIN: &[u8] = b"citadel.record.v1";
const FUTURE_SKEW_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LockState {
    Uninitialized,
    Locked,
    Unlocked,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportMode {
    Merge,
    Replace,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct MergeReport {
    pub added: usize,
    pub updated: usize,
    pub deleted: usize,
    pub unchanged: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Health {
    pub records: usize,
    pub unreadable: usize,
    pub generation: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Backup {
    pub path: PathBuf,
    pub created_ms: u64,
    pub generation: u64,
    pub bytes: u64,
}

impl Backup {
    fn parse(path: PathBuf, bytes: u64) -> Option<Self> {
        let name = path.file_name()?.to_str()?;
        let core = name.strip_prefix(BACKUP_PREFIX)?.strip_suffix(BACKUP_EXT)?;
        let (ms, gen_hex) = core.split_once('-')?;
        Some(Self {
            created_ms: ms.parse().ok()?,
            generation: u64::from_str_radix(gen_hex, 16).ok()?,
            path,
            bytes,
        })
    }
}

pub fn list_backups(dir: &Path) -> Vec<Backup> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<Backup> = rd
        .filter_map(std::result::Result::ok)
        .filter_map(|e| {
            let bytes = e.metadata().ok().filter(fs::Metadata::is_file)?.len();
            Backup::parse(e.path(), bytes)
        })
        .collect();
    out.sort_by_key(|b| std::cmp::Reverse((b.generation, b.created_ms)));
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Absorbed {
    pub report: MergeReport,
    pub rekeyed: bool,
    pub header_adopted: bool,
}

struct Session {
    cipher: XChaCha20Poly1305,
    last_use: Instant,
    last_wall: u64,
}

fn mark(s: &mut Session) {
    s.last_use = Instant::now();
    s.last_wall = now_ms();
}

fn not_from_the_future(mut e: Entry) -> Entry {
    let horizon = now_ms().saturating_add(FUTURE_SKEW_MS);
    if e.stamp() > horizon {
        e.set_stamp(horizon);
    }
    e
}

pub struct Vault {
    db: Database,
    path: PathBuf,
    session: Mutex<Option<Session>>,
    state: watch::Sender<LockState>,
    clock: AtomicU64,
    idle_limit_ms: AtomicU64,
}

fn table(name: &'static str) -> Table {
    TableDefinition::new(name)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

fn record_aad(kind: &str, id: Id) -> Vec<u8> {
    let mut aad = Vec::with_capacity(AAD_DOMAIN.len() + kind.len() + 18);
    aad.extend_from_slice(AAD_DOMAIN);
    aad.push(0);
    aad.extend_from_slice(kind.as_bytes());
    aad.push(0);
    aad.extend_from_slice(id.as_bytes());
    aad
}

fn open_ro(
    txn: &ReadTransaction,
    def: Table,
) -> Result<Option<ReadOnlyTable<[u8; 16], &'static [u8]>>> {
    match txn.open_table(def) {
        Ok(t) => Ok(Some(t)),
        Err(TableError::TableDoesNotExist(_)) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn seal_record<R: Record>(cipher: &XChaCha20Poly1305, rec: &R) -> Result<Vec<u8>> {
    let plain = codec::encode(rec)?;
    crypto::seal(cipher, &record_aad(R::TABLE, rec.id()), &plain)
}

fn open_record<R: Record>(cipher: &XChaCha20Poly1305, key: [u8; 16], blob: &[u8]) -> Result<R> {
    let id = Id::from_bytes(key);
    let plain = crypto::open(cipher, &record_aad(R::TABLE, id), blob)?;
    let rec: R = codec::decode(&plain)?;
    if rec.id() != id {
        return Err(VaultError::Tampered);
    }
    Ok(rec)
}

fn scan<R: Record>(
    txn: &ReadTransaction,
    cipher: &XChaCha20Poly1305,
    skipped: &mut Vec<Id>,
) -> Result<Vec<R>> {
    let Some(t) = open_ro(txn, table(R::TABLE))? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for row in t.iter()? {
        let (k, v) = row?;
        match open_record::<R>(cipher, k.value(), v.value()) {
            Ok(rec) => out.push(rec),
            Err(VaultError::Tampered | VaultError::Truncated) if R::TABLE == KnownHost::TABLE => {
                return Err(VaultError::Tampered);
            }
            Err(
                VaultError::Decode(_)
                | VaultError::Tampered
                | VaultError::Truncated
                | VaultError::BadId,
            ) => {
                skipped.push(Id::from_bytes(k.value()));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn gather<R: Record>(
    txn: &ReadTransaction,
    cipher: &XChaCha20Poly1305,
    out: &mut BTreeMap<Id, Entry>,
    skipped: &mut Vec<Id>,
) -> Result<()> {
    for rec in scan::<R>(txn, cipher, skipped)? {
        out.insert(rec.id(), rec.into_entry());
    }
    Ok(())
}

fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("part");
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp)?;
    f.write_all(body)?;
    f.sync_all()?;
    drop(f);
    fs::rename(&tmp, path)?;
    Ok(())
}

fn insert<R: Record>(txn: &WriteTransaction, cipher: &XChaCha20Poly1305, rec: &R) -> Result<()> {
    let blob = seal_record(cipher, rec)?;
    txn.open_table(table(R::TABLE))?
        .insert(rec.id().as_bytes(), blob.as_slice())?;
    Ok(())
}

fn evict(txn: &WriteTransaction, id: Id) -> Result<bool> {
    let mut live = false;
    for name in LIVE_TABLES {
        live |= txn
            .open_table(table(name))?
            .remove(id.as_bytes())?
            .is_some();
    }
    Ok(live)
}

fn purge(txn: &WriteTransaction, id: Id) -> Result<()> {
    evict(txn, id)?;
    txn.open_table(table(Tombstone::TABLE))?
        .remove(id.as_bytes())?;
    Ok(())
}

fn store(txn: &WriteTransaction, cipher: &XChaCha20Poly1305, entry: &Entry) -> Result<()> {
    purge(txn, entry.id())?;
    match entry {
        Entry::Host(r) => insert(txn, cipher, r),
        Entry::Identity(r) => insert(txn, cipher, r),
        Entry::Tunnel(r) => insert(txn, cipher, r),
        Entry::Snippet(r) => insert(txn, cipher, r),
        Entry::KnownHost(r) => insert(txn, cipher, r),
        Entry::SyncTarget(r) => insert(txn, cipher, r),
        Entry::Tombstone(r) => insert(txn, cipher, r),
        Entry::Database(r) => insert(txn, cipher, r),
        Entry::Script(r) => insert(txn, cipher, r),
    }
}

fn wipe(txn: &WriteTransaction) -> Result<()> {
    for name in LIVE_TABLES.into_iter().chain([Tombstone::TABLE]) {
        txn.delete_table(table(name))?;
        txn.open_table(table(name))?;
    }
    Ok(())
}

fn write_header(txn: &WriteTransaction, header: &KeyHeader) -> Result<()> {
    let mut meta = txn.open_table(META)?;
    meta.insert(HEADER_KEY, header.encode().as_slice())?;
    meta.insert(FORMAT_KEY, STORE_FORMAT.to_le_bytes().as_slice())?;
    Ok(())
}

/// Remembers a key header replaced by a password change, so a synced copy still sealed under it
/// can be recognised as this vault's own older copy rather than a different vault to join.
fn retire_header(txn: &WriteTransaction, old: &KeyHeader) -> Result<()> {
    let mut meta = txn.open_table(META)?;
    let mut list = meta
        .get(RETIRED_KEY)?
        .map(|v| v.value().to_vec())
        .unwrap_or_default();
    list.extend_from_slice(&old.encode());
    let keep = MAX_RETIRED * HEADER_LEN;
    if list.len() > keep {
        list = list.split_off(list.len() - keep);
    }
    meta.insert(RETIRED_KEY, list.as_slice())?;
    Ok(())
}

fn wins_tie(local: &Entry, incoming: &Entry) -> bool {
    match (local.is_tombstone(), incoming.is_tombstone()) {
        (true, false) => true,
        (false, true) => false,
        _ => match (codec::encode(local), codec::encode(incoming)) {
            (Ok(a), Ok(b)) => *b > *a,
            _ => false,
        },
    }
}

fn classify(local: Option<&Entry>, incoming: &Entry, report: &mut MergeReport) -> bool {
    match local {
        None if incoming.is_tombstone() => true,
        None => {
            report.added += 1;
            true
        }
        Some(l)
            if incoming.stamp() > l.stamp()
                || (incoming.stamp() == l.stamp() && wins_tie(l, incoming)) =>
        {
            match (l.is_tombstone(), incoming.is_tombstone()) {
                (false, true) => report.deleted += 1,
                (true, false) => report.added += 1,
                (true, true) => {}
                (false, false) => report.updated += 1,
            }
            true
        }
        Some(_) => {
            report.unchanged += 1;
            false
        }
    }
}

impl Vault {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(dir) = path
            .parent()
            .filter(|d| !d.as_os_str().is_empty() && !d.exists())
        {
            fs::create_dir_all(dir)?;
            restrict(dir, 0o700)?;
        }
        let db = Database::builder()
            .set_cache_size(CACHE_BYTES)
            .create(&path)?;
        restrict(&path, 0o600)?;
        let vault = Self {
            db,
            path,
            session: Mutex::new(None),
            state: watch::Sender::new(LockState::Uninitialized),
            clock: AtomicU64::new(0),
            idle_limit_ms: AtomicU64::new(0),
        };
        match vault.read_format()? {
            Some(f) if f > STORE_FORMAT => return Err(VaultError::NewerFormat(f)),
            None if vault.read_header()?.is_some() => {
                let txn = vault.db.begin_write()?;
                txn.open_table(META)?
                    .insert(FORMAT_KEY, STORE_FORMAT.to_le_bytes().as_slice())?;
                txn.commit()?;
            }
            _ => {}
        }
        if vault.read_header()?.is_some() {
            vault.state.send_replace(LockState::Locked);
        }
        Ok(vault)
    }

    pub fn health(&self) -> Result<Health> {
        self.with_cipher_quiet(|cipher| {
            let mut skipped = Vec::new();
            let snap = self.snapshot_counting(cipher, &mut skipped)?;
            Ok(Health {
                records: snap.values().filter(|e| !e.is_tombstone()).count(),
                unreadable: skipped.len(),
                generation: snap.values().map(Entry::stamp).max().unwrap_or(0),
            })
        })
    }

    pub fn backup_to(&self, dir: &Path, keep: usize) -> Result<Backup> {
        let generation = self.health()?.generation;
        let blob = self.sync_blob()?;
        if !dir.exists() {
            fs::create_dir_all(dir)?;
        }
        restrict(dir, 0o700)?;
        let mut created_ms = now_ms();
        let named = |ms: u64| {
            dir.join(format!(
                "{BACKUP_PREFIX}{ms:013}-{generation:x}{BACKUP_EXT}"
            ))
        };
        let mut path = named(created_ms);
        while path.exists() || list_backups(dir).iter().any(|b| b.created_ms == created_ms) {
            created_ms += 1;
            path = named(created_ms);
        }
        write_atomic(&path, &blob)?;
        let others: Vec<Backup> = list_backups(dir)
            .into_iter()
            .filter(|b| b.path != path)
            .collect();
        for old in others.into_iter().skip(keep.max(1).saturating_sub(1)) {
            let _ = fs::remove_file(&old.path);
        }
        Ok(Backup {
            path,
            created_ms,
            generation,
            bytes: blob.len() as u64,
        })
    }

    pub fn restore(
        &self,
        blob: &[u8],
        password: &SecretString,
        replace: bool,
    ) -> Result<MergeReport> {
        self.restore_with(blob, password, replace, |entries| entries)
    }

    pub fn restore_with(
        &self,
        blob: &[u8],
        password: &SecretString,
        replace: bool,
        vet: impl FnOnce(Vec<Entry>) -> Vec<Entry>,
    ) -> Result<MergeReport> {
        let sealed = Sealed::parse(blob)?;
        if self.state() == LockState::Uninitialized {
            let dek = sealed.header.unwrap_key(password)?;
            let cipher = crypto::cipher(&dek);
            let mut bundle = sealed.open(&cipher)?;
            bundle.entries = vet(bundle.entries);
            let txn = self.db.begin_write()?;
            write_header(&txn, &sealed.header)?;
            for name in LIVE_TABLES.into_iter().chain([Tombstone::TABLE]) {
                txn.open_table(table(name))?;
            }
            let mut report = MergeReport::default();
            for e in &bundle.entries {
                self.observe(e.stamp());
                if !e.is_tombstone() {
                    report.added += 1;
                }
                store(&txn, &cipher, e)?;
            }
            txn.commit()?;
            self.install(cipher);
            return Ok(report);
        }
        let local = self.with_cipher(|cipher| match sealed.open(cipher) {
            Ok(bundle) => Ok(Some(bundle)),
            Err(VaultError::Tampered) => Ok(None),
            Err(e) => Err(e),
        })?;
        let mut bundle = match local {
            Some(b) => b,
            None => sealed.open(&crypto::cipher(&sealed.header.unwrap_key(password)?))?,
        };
        bundle.entries = vet(bundle.entries);
        if replace {
            self.replace(&bundle.entries)
        } else {
            self.merge(bundle.entries)
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn state(&self) -> LockState {
        *self.state.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<LockState> {
        self.state.subscribe()
    }

    pub fn is_unlocked(&self) -> bool {
        self.guard().is_some()
    }

    pub fn is_initialized(&self) -> bool {
        self.state() != LockState::Uninitialized
    }

    pub fn initialize(&self, password: &SecretString, kdf: KdfParams) -> Result<()> {
        if self.read_header()?.is_some() {
            return Err(VaultError::AlreadyInitialized);
        }
        let dek = crypto::random_key()?;
        let header = KeyHeader::wrap(password, &dek, kdf, self.tick())?;
        let txn = self.db.begin_write()?;
        write_header(&txn, &header)?;
        for name in LIVE_TABLES.into_iter().chain([Tombstone::TABLE]) {
            txn.open_table(table(name))?;
        }
        txn.commit()?;
        self.install(crypto::cipher(&dek));
        Ok(())
    }

    pub fn unlock(&self, password: &SecretString) -> Result<()> {
        let header = self.header()?;
        let dek = header.unwrap_key(password)?;
        self.install(crypto::cipher(&dek));
        Ok(())
    }

    pub fn lock(&self) {
        let prev = self.guard().take();
        if prev.is_some() {
            drop(prev);
            self.state.send_replace(LockState::Locked);
        }
    }

    pub fn touch(&self) {
        let limit = self.idle_limit_ms.load(Ordering::SeqCst);
        let expired = limit > 0
            && self
                .idle_for()
                .is_some_and(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX) >= limit);
        if expired {
            self.lock();
            return;
        }
        if let Some(s) = self.guard().as_mut() {
            mark(s);
        }
    }

    pub fn set_idle_limit(&self, limit: Option<Duration>) {
        let ms = limit.map_or(0, |d| {
            u64::try_from(d.as_millis()).unwrap_or(u64::MAX).max(1)
        });
        self.idle_limit_ms.store(ms, Ordering::SeqCst);
    }

    pub fn idle_for(&self) -> Option<Duration> {
        self.guard().as_ref().map(|s| {
            let wall = Duration::from_millis(now_ms().saturating_sub(s.last_wall));
            s.last_use.elapsed().max(wall)
        })
    }

    pub fn kdf_params(&self) -> Result<KdfParams> {
        Ok(self.header()?.kdf)
    }

    pub fn change_password(
        &self,
        current: &SecretString,
        next: &SecretString,
        kdf: KdfParams,
    ) -> Result<()> {
        if !self.is_unlocked() {
            return Err(VaultError::Locked);
        }
        let header = self.header()?;
        drop(header.unwrap_key(current)?);
        let dek = crypto::random_key()?;
        let epoch = self.tick().max(header.epoch.saturating_add(1));
        let fresh = KeyHeader::wrap(next, &dek, kdf, epoch)?;
        let rotated = crypto::cipher(&dek);
        let mut guard = self.guard();
        let sess = guard.as_mut().ok_or(VaultError::Locked)?;
        if self.header()? != header {
            return Err(VaultError::BadPassword);
        }
        let mut skipped = Vec::new();
        let all = self.snapshot_counting(&sess.cipher, &mut skipped)?;
        if !skipped.is_empty() {
            return Err(VaultError::Unreadable(skipped.len()));
        }
        let txn = self.db.begin_write()?;
        wipe(&txn)?;
        for e in all.values() {
            store(&txn, &rotated, e)?;
        }
        write_header(&txn, &fresh)?;
        retire_header(&txn, &header)?;
        txn.commit()?;
        sess.cipher = rotated;
        mark(sess);
        Ok(())
    }

    pub fn put<R: Record>(&self, rec: &mut R) -> Result<()> {
        self.with_cipher(|cipher| {
            rec.set_stamp(self.tick());
            let txn = self.db.begin_write()?;
            purge(&txn, rec.id())?;
            insert(&txn, cipher, rec)?;
            txn.commit()?;
            Ok(())
        })
    }

    pub fn get<R: Record>(&self, id: Id) -> Result<Option<R>> {
        self.with_cipher(|cipher| self.read_one(cipher, id))
    }

    /// Like [`Vault::get`], but does not count as activity for auto-lock. For background work
    /// such as redialing a dropped connection.
    pub fn peek<R: Record>(&self, id: Id) -> Result<Option<R>> {
        self.with_cipher_quiet(|cipher| self.read_one(cipher, id))
    }

    pub fn list<R: Record>(&self) -> Result<Vec<R>> {
        self.with_cipher(|cipher| scan(&self.db.begin_read()?, cipher, &mut Vec::new()))
    }

    /// Like [`Vault::list`], but does not count as activity for auto-lock.
    pub fn peek_all<R: Record>(&self) -> Result<Vec<R>> {
        self.with_cipher_quiet(|cipher| scan(&self.db.begin_read()?, cipher, &mut Vec::new()))
    }

    fn read_one<R: Record>(&self, cipher: &XChaCha20Poly1305, id: Id) -> Result<Option<R>> {
        let txn = self.db.begin_read()?;
        let Some(t) = open_ro(&txn, table(R::TABLE))? else {
            return Ok(None);
        };
        let Some(blob) = t.get(id.as_bytes())? else {
            return Ok(None);
        };
        open_record(cipher, *id.as_bytes(), blob.value()).map(Some)
    }

    pub fn remove(&self, id: Id) -> Result<bool> {
        self.with_cipher(|cipher| {
            let txn = self.db.begin_write()?;
            let live = evict(&txn, id)?;
            if live {
                insert(
                    &txn,
                    cipher,
                    &Tombstone {
                        id,
                        updated_ms: self.tick(),
                    },
                )?;
            }
            txn.commit()?;
            Ok(live)
        })
    }

    pub fn entries(&self) -> Result<Vec<Entry>> {
        self.with_cipher(|cipher| Ok(self.snapshot(cipher)?.into_values().collect()))
    }

    pub fn export(&self, password: &SecretString, kdf: KdfParams) -> Result<Vec<u8>> {
        let bundle = Bundle {
            created_ms: self.tick(),
            entries: self.entries()?,
        };
        bundle.seal(password, kdf)
    }

    pub fn import(
        &self,
        blob: &[u8],
        password: &SecretString,
        mode: ImportMode,
    ) -> Result<MergeReport> {
        let bundle = Bundle::open(blob, password)?;
        match mode {
            ImportMode::Merge => self.merge(bundle.entries),
            ImportMode::Replace => self.replace(&bundle.entries),
        }
    }

    pub fn merge(&self, incoming: Vec<Entry>) -> Result<MergeReport> {
        self.with_cipher(|cipher| self.merge_with(cipher, incoming))
    }

    pub fn replace(&self, entries: &[Entry]) -> Result<MergeReport> {
        self.with_cipher(|cipher| {
            // Records this build cannot read (written by a newer Citadel) are in no snapshot or
            // backup either; wiping them here would lose them for good.
            let mut skipped = Vec::new();
            let before = self.snapshot_counting(cipher, &mut skipped)?;
            if !skipped.is_empty() {
                return Err(VaultError::Unreadable(skipped.len()));
            }
            for e in entries {
                self.observe(e.stamp());
            }
            let txn = self.db.begin_write()?;
            wipe(&txn)?;
            let mut report = MergeReport::default();
            let mut kept = std::collections::BTreeSet::new();
            for e in entries {
                if !e.is_tombstone() {
                    report.added += 1;
                }
                kept.insert(e.id());
                let mut fresh = e.clone();
                fresh.set_stamp(self.tick());
                store(&txn, cipher, &fresh)?;
            }
            for (id, old) in &before {
                if !old.is_tombstone() && !kept.contains(id) {
                    report.deleted += 1;
                    let grave = Entry::Tombstone(Tombstone {
                        id: *id,
                        updated_ms: self.tick(),
                    });
                    store(&txn, cipher, &grave)?;
                }
            }
            txn.commit()?;
            Ok(report)
        })
    }

    pub fn sync_blob(&self) -> Result<Vec<u8>> {
        self.with_cipher_quiet(|cipher| {
            let header = self.header()?;
            let bundle = Bundle {
                created_ms: self.tick(),
                entries: self.snapshot(cipher)?.into_values().collect(),
            };
            envelope::seal(cipher, &header, &bundle)
        })
    }

    pub fn absorb(&self, blob: &[u8], password: Option<&SecretString>) -> Result<Absorbed> {
        let sealed = Sealed::parse(blob)?;
        let fast = self.with_cipher(|cipher| match sealed.open(cipher) {
            Ok(bundle) => {
                let local = self.header()?;
                let horizon = now_ms().saturating_add(FUTURE_SKEW_MS);
                let adopt = sealed.header != local
                    && sealed.header.epoch > local.epoch
                    && sealed.header.epoch <= horizon;
                let report = self.merge_with(cipher, bundle.entries)?;
                if adopt {
                    self.observe(sealed.header.epoch);
                    let txn = self.db.begin_write()?;
                    write_header(&txn, &sealed.header)?;
                    txn.commit()?;
                }
                Ok(Some(Absorbed {
                    report,
                    rekeyed: false,
                    header_adopted: adopt,
                }))
            }
            Err(VaultError::Tampered) => Ok(None),
            Err(e) => Err(e),
        })?;
        if let Some(done) = fast {
            return Ok(done);
        }
        let password = password.ok_or(VaultError::ForeignKey)?;
        let dek = sealed.header.unwrap_key(password)?;
        let remote = crypto::cipher(&dek);
        let bundle = sealed.open(&remote)?;
        if self.retired_headers()?.contains(&sealed.header) {
            // The remote copy is still sealed under a key this vault retired when its password
            // was changed. Keep the current key: merge the records and let the next push re-seal
            // the remote copy under it.
            let report = self.with_cipher(|cipher| self.merge_with(cipher, bundle.entries))?;
            return Ok(Absorbed {
                report,
                rekeyed: false,
                header_adopted: false,
            });
        }
        self.rekey(remote, &sealed.header, bundle.entries)
    }

    fn rekey(
        &self,
        remote: XChaCha20Poly1305,
        header: &KeyHeader,
        incoming: Vec<Entry>,
    ) -> Result<Absorbed> {
        let mut guard = self.guard();
        let sess = guard.as_mut().ok_or(VaultError::Locked)?;
        let mut skipped = Vec::new();
        let mut merged = self.snapshot_counting(&sess.cipher, &mut skipped)?;
        if !skipped.is_empty() {
            return Err(VaultError::Unreadable(skipped.len()));
        }
        let mut report = MergeReport::default();
        for e in incoming {
            let e = not_from_the_future(e);
            self.observe(e.stamp());
            if classify(merged.get(&e.id()), &e, &mut report) {
                merged.insert(e.id(), e);
            }
        }
        let txn = self.db.begin_write()?;
        wipe(&txn)?;
        for e in merged.values() {
            store(&txn, &remote, e)?;
        }
        write_header(&txn, header)?;
        txn.commit()?;
        sess.cipher = remote;
        mark(sess);
        Ok(Absorbed {
            report,
            rekeyed: true,
            header_adopted: true,
        })
    }

    fn merge_with(&self, cipher: &XChaCha20Poly1305, incoming: Vec<Entry>) -> Result<MergeReport> {
        let mut unreadable = Vec::new();
        let local = self.snapshot_counting(cipher, &mut unreadable)?;
        let mut report = MergeReport::default();
        let txn = self.db.begin_write()?;
        for e in incoming {
            if unreadable.contains(&e.id()) {
                report.unchanged += 1;
                continue;
            }
            let e = not_from_the_future(e);
            self.observe(e.stamp());
            if classify(local.get(&e.id()), &e, &mut report) {
                store(&txn, cipher, &e)?;
            }
        }
        txn.commit()?;
        Ok(report)
    }

    fn snapshot(&self, cipher: &XChaCha20Poly1305) -> Result<BTreeMap<Id, Entry>> {
        self.snapshot_counting(cipher, &mut Vec::new())
    }

    fn snapshot_counting(
        &self,
        cipher: &XChaCha20Poly1305,
        skipped: &mut Vec<Id>,
    ) -> Result<BTreeMap<Id, Entry>> {
        let txn = self.db.begin_read()?;
        let mut out = BTreeMap::new();
        gather::<HostProfile>(&txn, cipher, &mut out, skipped)?;
        gather::<IdentityKey>(&txn, cipher, &mut out, skipped)?;
        gather::<TunnelSpec>(&txn, cipher, &mut out, skipped)?;
        gather::<Snippet>(&txn, cipher, &mut out, skipped)?;
        gather::<KnownHost>(&txn, cipher, &mut out, skipped)?;
        gather::<SyncTarget>(&txn, cipher, &mut out, skipped)?;
        gather::<DbProfile>(&txn, cipher, &mut out, skipped)?;
        gather::<DbScript>(&txn, cipher, &mut out, skipped)?;
        gather::<Tombstone>(&txn, cipher, &mut out, skipped)?;
        Ok(out)
    }

    fn with_cipher<T>(&self, f: impl FnOnce(&XChaCha20Poly1305) -> Result<T>) -> Result<T> {
        let mut guard = self.guard();
        let sess = guard.as_mut().ok_or(VaultError::Locked)?;
        mark(sess);
        f(&sess.cipher)
    }

    /// Runs `f` with the cipher without resetting the auto-lock idle timer, so background work
    /// (periodic snapshots, reconnects) cannot keep the vault unlocked forever.
    fn with_cipher_quiet<T>(&self, f: impl FnOnce(&XChaCha20Poly1305) -> Result<T>) -> Result<T> {
        let guard = self.guard();
        let sess = guard.as_ref().ok_or(VaultError::Locked)?;
        f(&sess.cipher)
    }

    fn install(&self, cipher: XChaCha20Poly1305) {
        if let Ok(header) = self.header() {
            self.observe(header.epoch);
        }
        if let Some(max) = self
            .snapshot(&cipher)
            .ok()
            .and_then(|snap| snap.values().map(Entry::stamp).max())
        {
            self.observe(max);
        }
        *self.guard() = Some(Session {
            cipher,
            last_use: Instant::now(),
            last_wall: now_ms(),
        });
        self.state.send_replace(LockState::Unlocked);
    }

    fn guard(&self) -> MutexGuard<'_, Option<Session>> {
        self.session.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read_header(&self) -> Result<Option<KeyHeader>> {
        let txn = self.db.begin_read()?;
        let t = match txn.open_table(META) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let raw = t.get(HEADER_KEY)?;
        raw.map(|v| KeyHeader::decode(v.value())).transpose()
    }

    fn read_format(&self) -> Result<Option<u32>> {
        let txn = self.db.begin_read()?;
        let t = match txn.open_table(META) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let raw = t.get(FORMAT_KEY)?;
        Ok(raw.and_then(|v| v.value().try_into().ok().map(u32::from_le_bytes)))
    }

    fn header(&self) -> Result<KeyHeader> {
        self.read_header()?.ok_or(VaultError::Uninitialized)
    }

    fn retired_headers(&self) -> Result<Vec<KeyHeader>> {
        let txn = self.db.begin_read()?;
        let t = match txn.open_table(META) {
            Ok(t) => t,
            Err(TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(e.into()),
        };
        let Some(raw) = t.get(RETIRED_KEY)? else {
            return Ok(Vec::new());
        };
        let headers: Vec<KeyHeader> = raw
            .value()
            .as_chunks::<HEADER_LEN>()
            .0
            .iter()
            .filter_map(|c| KeyHeader::decode(c).ok())
            .collect();
        Ok(headers)
    }

    fn tick(&self) -> u64 {
        let now = now_ms();
        let mut last = self.clock.load(Ordering::SeqCst);
        loop {
            let next = now.max(last.saturating_add(1));
            match self
                .clock
                .compare_exchange_weak(last, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return next,
                Err(seen) => last = seen,
            }
        }
    }

    fn observe(&self, stamp: u64) {
        self.clock.fetch_max(stamp, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> Result<()> {
    Ok(())
}
