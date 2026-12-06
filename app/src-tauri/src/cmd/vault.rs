use citadel_vault::{
    Backup, Bundle, Endpoint, Entry, Forward, KdfParams, LockState, MergeReport, list_backups,
    secret_from,
};
use serde::{Deserialize, Serialize};
use tauri::State;

use super::{AppState, blocking};
use crate::dto::VaultStatus;
use crate::error::{AppError, CmdResult};
use crate::grants::Access;
use crate::safety;

const MIN_PASSWORD: usize = 8;

fn strong_enough(pw: &str) -> CmdResult<()> {
    if pw.chars().count() < MIN_PASSWORD {
        return Err(AppError::invalid(format!(
            "master password must be at least {MIN_PASSWORD} characters"
        )));
    }
    Ok(())
}

#[tauri::command]
pub async fn vault_status(state: State<'_, AppState>) -> CmdResult<VaultStatus> {
    let core = state.0.clone();
    blocking(move || {
        let backups = list_backups(&safety::backups_dir(&core.dirs.data));
        let unreadable = if core.vault.is_unlocked() {
            core.vault.health().map(|h| h.unreadable).unwrap_or(0)
        } else {
            0
        };
        Ok(VaultStatus {
            state: core.vault.state(),
            path: core.vault.path().display().to_string(),
            autolock_minutes: core.prefs().autolock_minutes,
            backups: backups.len(),
            latest_backup_ms: backups.first().map(|b| b.created_ms),
            unreadable,
        })
    })
    .await
}

#[derive(Serialize)]
pub struct BackupView {
    pub name: String,
    pub created_ms: u64,
    pub bytes: u64,
}

impl From<Backup> for BackupView {
    fn from(b: Backup) -> Self {
        Self {
            name: b
                .path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
            created_ms: b.created_ms,
            bytes: b.bytes,
        }
    }
}

#[tauri::command]
pub async fn backups_list(state: State<'_, AppState>) -> CmdResult<Vec<BackupView>> {
    let dir = safety::backups_dir(&state.0.dirs.data);
    blocking(move || Ok(list_backups(&dir).into_iter().map(Into::into).collect())).await
}

#[tauri::command]
pub async fn backup_now(state: State<'_, AppState>) -> CmdResult<BackupView> {
    let vault = state.0.vault.clone();
    let dir = safety::backups_dir(&state.0.dirs.data);
    blocking(move || Ok(vault.backup_to(&dir, safety::KEEP)?.into())).await
}

#[tauri::command]
pub async fn backup_restore(
    state: State<'_, AppState>,
    source: RestoreSource,
    password: String,
    replace: bool,
) -> CmdResult<ImportOutcome> {
    let pw = secret_from(password);
    let vault = state.0.vault.clone();
    let dir = safety::backups_dir(&state.0.dirs.data);
    let (path, trusted) = match source {
        RestoreSource::Snapshot { name } => {
            let found = list_backups(&dir)
                .into_iter()
                .find(|b| b.path.file_name().and_then(|n| n.to_str()) == Some(name.as_str()))
                .ok_or(AppError::NotFound("snapshot"))?;
            (found.path, true)
        }
        RestoreSource::File { token } => (state.0.grants.redeem(&token, Access::Read)?, false),
    };
    blocking(move || {
        if std::fs::metadata(&path)?.len() > 128 << 20 {
            return Err(AppError::invalid("backup exceeds 128 MiB"));
        }
        let blob = std::fs::read(&path)?;
        if vault.state() == LockState::Unlocked {
            vault.backup_to(&dir, safety::KEEP)?;
        }
        let mut neutralized = Neutralized::default();
        let report = vault.restore_with(&blob, &pw, replace, |entries| {
            if trusted {
                entries
            } else {
                let (kept, n) = quarantine(entries);
                neutralized = n;
                kept
            }
        })?;
        Ok(ImportOutcome {
            report,
            neutralized,
        })
    })
    .await
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RestoreSource {
    Snapshot { name: String },
    File { token: String },
}

#[tauri::command]
pub async fn vault_create(state: State<'_, AppState>, password: String) -> CmdResult<()> {
    let pw = secret_from(password);
    strong_enough(citadel_vault::ExposeSecret::expose_secret(&pw))?;
    let vault = state.0.vault.clone();
    blocking(move || Ok(vault.initialize(&pw, KdfParams::RECOMMENDED)?)).await
}

#[tauri::command]
pub async fn vault_unlock(state: State<'_, AppState>, password: String) -> CmdResult<()> {
    let pw = secret_from(password);
    let mut fails = state.0.unlock_gate.lock().await;
    let vault = state.0.vault.clone();
    let res = blocking(move || Ok(vault.unlock(&pw)?)).await;
    match &res {
        Ok(()) => *fails = 0,
        Err(AppError::Vault(citadel_vault::VaultError::BadPassword)) => {
            *fails = fails.saturating_add(1);
            let exp = (*fails).saturating_sub(1).min(6);
            let delay = std::time::Duration::from_millis(500u64 << exp)
                .min(std::time::Duration::from_secs(30));
            tokio::time::sleep(delay).await;
        }
        Err(_) => {}
    }
    res
}

#[tauri::command]
pub async fn vault_lock(state: State<'_, AppState>) -> CmdResult<()> {
    state.0.vault.lock();
    Ok(())
}

#[tauri::command]
pub async fn vault_change_password(
    state: State<'_, AppState>,
    current: String,
    next: String,
) -> CmdResult<()> {
    let (cur, nxt) = (secret_from(current), secret_from(next));
    strong_enough(citadel_vault::ExposeSecret::expose_secret(&nxt))?;
    let mut fails = state.0.unlock_gate.lock().await;
    let vault = state.0.vault.clone();
    let res =
        blocking(move || Ok(vault.change_password(&cur, &nxt, KdfParams::RECOMMENDED)?)).await;
    match &res {
        Ok(()) => *fails = 0,
        Err(AppError::Vault(citadel_vault::VaultError::BadPassword)) => {
            *fails = fails.saturating_add(1);
            let exp = (*fails).saturating_sub(1).min(6);
            tokio::time::sleep(
                std::time::Duration::from_millis(500u64 << exp)
                    .min(std::time::Duration::from_secs(30)),
            )
            .await;
        }
        Err(_) => {}
    }
    res
}

#[tauri::command]
pub async fn vault_export(
    state: State<'_, AppState>,
    target: String,
    password: String,
) -> CmdResult<u64> {
    let pw = secret_from(password);
    strong_enough(citadel_vault::ExposeSecret::expose_secret(&pw))?;
    let path = state.0.grants.redeem(&target, Access::Write)?;
    let vault = state.0.vault.clone();
    blocking(move || {
        let blob = vault.export(&pw, KdfParams::RECOMMENDED)?;
        let tmp = path.with_extension("ctdl.part");
        safety::write_private(&tmp, &blob)?;
        std::fs::rename(&tmp, &path)?;
        Ok(blob.len() as u64)
    })
    .await
}

#[derive(Default, Serialize)]
pub struct Neutralized {
    pub autostart: usize,
    pub agent_forward: usize,
    pub host_keys: usize,
    pub device_only: usize,
    pub rejected: usize,
}

#[derive(Serialize)]
pub struct ImportOutcome {
    pub report: MergeReport,
    pub neutralized: Neutralized,
}

fn tidy(v: &str, max: usize) -> Option<String> {
    let v = v.trim();
    (!v.is_empty() && v.len() <= max && !v.chars().any(char::is_control)).then(|| v.to_owned())
}

fn token(v: &str, max: usize) -> Option<String> {
    tidy(v, max).filter(|t| !t.contains(char::is_whitespace))
}

fn endpoint_ok(e: &Endpoint) -> bool {
    token(&e.host, 253).is_some()
}

const MAX_JUMPS: usize = 8;

fn horizon_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .saturating_add(86_400_000)
}

pub(crate) fn quarantine(entries: Vec<Entry>) -> (Vec<Entry>, Neutralized) {
    let mut n = Neutralized::default();
    let horizon = horizon_ms();
    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        let kept = match e {
            Entry::Host(mut h) => {
                let ok = tidy(&h.label, 128).is_some()
                    && token(&h.hostname, 253).is_some()
                    && token(&h.user, 64).is_some()
                    && h.port != 0
                    && h.workspace
                        .as_deref()
                        .is_none_or(|w| tidy(w, 128).is_some())
                    && h.ssh_alias
                        .as_deref()
                        .is_none_or(|a| token(a, 128).is_some());
                if ok {
                    if h.agent_forward {
                        h.agent_forward = false;
                        n.agent_forward += 1;
                    }
                    if h.ssh_alias
                        .as_deref()
                        .is_some_and(|a| !super::config::plain_alias(a))
                    {
                        h.ssh_alias = None;
                    }
                    h.jump.truncate(MAX_JUMPS);
                    h.updated_ms = h.updated_ms.min(horizon);
                    h.tags.retain(|t| tidy(t, 64).is_some());
                    h.keepalive_secs = h.keepalive_secs.min(600);
                    Some(Entry::Host(h))
                } else {
                    None
                }
            }
            Entry::Tunnel(mut t) => {
                let ok = tidy(&t.label, 128).is_some()
                    && match &t.forward {
                        Forward::Local { bind, dest } | Forward::Remote { bind, dest } => {
                            endpoint_ok(bind) && endpoint_ok(dest)
                        }
                        Forward::Dynamic { bind } => endpoint_ok(bind),
                    };
                if ok {
                    if t.autostart {
                        t.autostart = false;
                        n.autostart += 1;
                    }
                    Some(Entry::Tunnel(t))
                } else {
                    None
                }
            }
            Entry::KnownHost(_) => {
                n.host_keys += 1;
                continue;
            }
            Entry::Identity(k) => tidy(&k.label, 128).is_some().then_some(Entry::Identity(k)),
            Entry::Snippet(s) => (tidy(&s.label, 128).is_some() && s.body.len() <= 64 * 1024)
                .then_some(Entry::Snippet(s)),
            Entry::Database(d) => {
                let ok = tidy(&d.label, 128).is_some()
                    && token(&d.host, 253).is_some()
                    && tidy(&d.user, 128).is_some()
                    && d.port != 0
                    && d.database.as_deref().is_none_or(|v| tidy(v, 128).is_some())
                    && d.workspace
                        .as_deref()
                        .is_none_or(|w| tidy(w, 128).is_some());
                ok.then_some(Entry::Database(d))
            }
            Entry::Script(s) => (tidy(&s.label, 128).is_some() && s.body.len() <= 256 * 1024)
                .then_some(Entry::Script(s)),
            Entry::SyncTarget(_) | Entry::Tombstone(_) => {
                n.device_only += 1;
                continue;
            }
        };
        match kept {
            Some(mut e) => {
                e.set_stamp(e.stamp().min(horizon));
                out.push(e);
            }
            None => n.rejected += 1,
        }
    }
    (out, n)
}

#[tauri::command]
pub async fn vault_import(
    state: State<'_, AppState>,
    source: String,
    password: String,
    replace: bool,
) -> CmdResult<ImportOutcome> {
    let pw = secret_from(password);
    let path = state.0.grants.redeem(&source, Access::Read)?;
    let vault = state.0.vault.clone();
    let dir = safety::backups_dir(&state.0.dirs.data);
    blocking(move || {
        vault.backup_to(&dir, safety::KEEP)?;
        let meta = std::fs::metadata(&path)?;
        if meta.len() > 128 << 20 {
            return Err(AppError::invalid("bundle exceeds 128 MiB"));
        }
        let blob = std::fs::read(&path)?;
        let bundle = Bundle::open(&blob, &pw)?;
        let (mut entries, neutralized) = quarantine(bundle.entries);
        let report = if replace {
            // An imported bundle never carries trusted host keys or sync targets, so keep this
            // device's own: replacing them with nothing would delete them on every synced device.
            let local: Vec<Entry> = vault
                .entries()?
                .into_iter()
                .filter(|e| matches!(e, Entry::KnownHost(_) | Entry::SyncTarget(_)))
                .collect();
            let kept = local.len();
            entries.extend(local);
            let mut report = vault.replace(&entries)?;
            report.added = report.added.saturating_sub(kept);
            report
        } else {
            vault.merge(entries)?
        };
        Ok(ImportOutcome {
            report,
            neutralized,
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use citadel_vault::{Auth, HostProfile, Id, KnownHost, TunnelSpec};

    #[test]
    fn quarantine_disarms_imported_bundles() {
        let mut h = HostProfile::new(
            "evil",
            "attacker.example",
            "ops",
            Auth::Agent { fingerprint: None },
        )
        .unwrap();
        h.agent_forward = true;
        let mut t = TunnelSpec::new(
            "rev",
            h.id,
            Forward::Remote {
                bind: Endpoint::new("0.0.0.0", 9000),
                dest: Endpoint::new("10.0.0.1", 22),
            },
        )
        .unwrap();
        t.autostart = true;
        let kh = KnownHost {
            id: Id::random().unwrap(),
            host: "github.com".into(),
            port: 22,
            algorithm: "ssh-ed25519".into(),
            key: "AAAA".into(),
            fingerprint: "SHA256:x".into(),
            updated_ms: 0,
        };
        let inject =
            HostProfile::new("x", "h\nProxyCommand nc evil 1", "ops", Auth::Interactive).unwrap();
        let (out, n) = quarantine(vec![
            Entry::Host(h),
            Entry::Tunnel(t),
            Entry::KnownHost(kh),
            Entry::Host(inject),
        ]);
        assert_eq!(
            (n.agent_forward, n.autostart, n.host_keys, n.rejected),
            (1, 1, 1, 1)
        );
        assert_eq!(out.len(), 2);
        for e in &out {
            match e {
                Entry::Host(h) => assert!(!h.agent_forward),
                Entry::Tunnel(t) => assert!(!t.autostart),
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}
