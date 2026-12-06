mod cmd;
mod core;
mod dto;
mod error;
mod grants;
mod hotkey;
mod mobile;
mod plan;
mod prefs;
mod safety;
mod updates;

use std::sync::Arc;

use citadel_vault::{AutoLock, Vault};
use tauri::{Manager, RunEvent};

use crate::cmd::AppState;
use crate::core::{Core, Dirs};
use crate::prefs::Prefs;
use crate::updates::Updates;

#[cfg(unix)]
#[allow(unsafe_code)]
fn harden() {
    let zero = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    unsafe {
        libc::setrlimit(libc::RLIMIT_CORE, &raw const zero);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
}

#[cfg(not(unix))]
fn harden() {}

#[cfg(target_os = "linux")]
fn on_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some()
        || std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .is_ok_and(|r| r.to_ascii_lowercase().contains("microsoft"))
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn webview_env() {
    let wsl = on_wsl();
    let nvidia = std::path::Path::new("/proc/driver/nvidia").exists();
    let mut vars = Vec::new();
    if wsl || nvidia {
        vars.push(("WEBKIT_DISABLE_DMABUF_RENDERER", "1"));
    }
    if wsl {
        vars.push(("WEBKIT_DISABLE_COMPOSITING_MODE", "1"));
    }
    for (key, value) in vars {
        if std::env::var_os(key).is_none() {
            unsafe { std::env::set_var(key, value) };
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn webview_env() {}

fn setup(app: &mut tauri::App) -> Result<(), Box<dyn std::error::Error>> {
    let paths = app.path();
    let dirs = Dirs {
        data: paths.app_data_dir()?,
        config: paths.app_config_dir()?,
        cache: paths.app_cache_dir()?,
    };
    std::fs::create_dir_all(&dirs.data)?;
    match safety::adopt_orphaned_vault(&dirs.data) {
        Ok(Some(from)) => {
            tracing::warn!(from = %from.display(), "recovered vault from a previous app directory")
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("could not look for a previous vault: {e}"),
    }
    match safety::preserve_before_upgrade(&dirs.data, env!("CARGO_PKG_VERSION")) {
        Ok(Some(copy)) => {
            tracing::info!(copy = %copy.display(), "saved a pre-upgrade copy of the vault")
        }
        Ok(None) => {}
        Err(e) => tracing::warn!("could not save a pre-upgrade copy: {e}"),
    }
    let prefs = Prefs::load(&dirs.config);
    let vault = Arc::new(Vault::open(dirs.data.join("vault.redb"))?);
    let idle = prefs.autolock();
    let autolock = tauri::async_runtime::block_on({
        let vault = vault.clone();
        async move { AutoLock::spawn(vault, idle) }
    });
    let core = Arc::new(Core::new(
        app.handle().clone(),
        vault,
        autolock,
        prefs,
        dirs,
    ));
    core.watch_vault();
    let chord = core.prefs().global_hotkey;
    let status = hotkey::apply(app.handle(), &core.hotkey, &chord);
    if let Some(err) = status.error {
        tracing::warn!("global shortcut {chord} unavailable: {err}");
    }
    let updates = Updates::new(app.handle().clone());
    updates::schedule(updates.clone(), core.clone());
    app.manage(updates);
    app.manage(AppState(core));
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    webview_env();
    harden();
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("CITADEL_LOG")
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(mobile::plugin());
    #[cfg(desktop)]
    let builder = builder
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(hotkey::handler)
                .build(),
        )
        .plugin(tauri_plugin_updater::Builder::new().build());
    let built = builder
        .setup(setup)
        .on_page_load(|webview, payload| {
            if payload.event() == tauri::webview::PageLoadEvent::Started
                && let Some(state) = webview.try_state::<AppState>()
            {
                state.0.detach_frontend();
            }
        })
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) => {
                if let Some(state) = window.try_state::<AppState>() {
                    state.0.grants.note_dropped(paths);
                }
            }
            #[cfg(desktop)]
            tauri::WindowEvent::Focused(on) => hotkey::focus_changed(*on),
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            cmd::pick::pick_open,
            cmd::pick::pick_save,
            cmd::pick::grant_dropped,
            cmd::fonts::fonts_list,
            cmd::session::session_load,
            cmd::session::session_save,
            cmd::fleet::fleet_run,
            cmd::fleet::fleet_cancel,
            cmd::ports::ports_list,
            cmd::ports::port_free,
            cmd::ports::open_local,
            cmd::ports::open_link,
            cmd::files::sftp_realpath,
            cmd::misc::hotkey_status,
            cmd::misc::hotkey_set,
            cmd::vault::vault_status,
            cmd::vault::vault_create,
            cmd::vault::vault_unlock,
            cmd::vault::vault_lock,
            cmd::vault::vault_change_password,
            cmd::vault::vault_export,
            cmd::vault::vault_import,
            cmd::vault::backups_list,
            cmd::vault::backup_now,
            cmd::vault::backup_restore,
            cmd::hosts::hosts_list,
            cmd::hosts::host_save,
            cmd::hosts::host_delete,
            cmd::hosts::canvas_move,
            cmd::hosts::identities_list,
            cmd::hosts::identity_generate,
            cmd::hosts::identity_import,
            cmd::hosts::identity_import_file,
            cmd::hosts::identity_agent,
            cmd::hosts::identity_delete,
            cmd::hosts::agent_keys,
            cmd::hosts::snippets_list,
            cmd::hosts::snippet_save,
            cmd::hosts::snippet_delete,
            cmd::hosts::known_hosts_list,
            cmd::hosts::known_host_delete,
            cmd::term::pty_open,
            cmd::term::pty_write,
            cmd::term::pty_ack,
            cmd::term::pty_resize,
            cmd::term::pty_close,
            cmd::tunnels::tunnels_list,
            cmd::tunnels::tunnel_save,
            cmd::tunnels::tunnel_delete,
            cmd::tunnels::tunnel_start,
            cmd::tunnels::tunnel_stop,
            cmd::files::sftp_home,
            cmd::files::sftp_list,
            cmd::files::sftp_mkdir,
            cmd::files::sftp_remove,
            cmd::files::sftp_rename,
            cmd::files::sftp_download,
            cmd::files::sftp_upload,
            cmd::files::sftp_read,
            cmd::files::sftp_write,
            cmd::telemetry::telemetry_start,
            cmd::telemetry::telemetry_stop,
            cmd::config::sshconfig_hosts,
            cmd::config::sshconfig_import,
            cmd::config::sshconfig_export,
            cmd::config::agents_list,
            cmd::sync::sync_targets_list,
            cmd::sync::sync_target_save,
            cmd::sync::sync_target_delete,
            cmd::sync::sync_run,
            cmd::misc::prefs_get,
            cmd::misc::prefs_set,
            cmd::misc::prompt_answer,
            cmd::misc::links_list,
            cmd::misc::link_reconnect,
            cmd::device::keep_alive,
            cmd::device::watch_disconnect,
            cmd::report::support_info,
            cmd::report::issue_open,
            updates::update_status,
            updates::update_check,
            updates::update_download,
            updates::update_install,
            updates::update_open,
            cmd::device::save_download,
            cmd::audit::vault_audit,
            cmd::audit::recording_save,
            cmd::db::db_profiles_list,
            cmd::db::db_profile_save,
            cmd::db::db_profile_delete,
            cmd::db::db_scripts_list,
            cmd::db::db_script_save,
            cmd::db::db_script_delete,
            cmd::db::db_open,
            cmd::db::db_test,
            cmd::db::db_close,
            cmd::db::db_cancel,
            cmd::db::db_run,
            cmd::db::db_schemas,
            cmd::db::db_tables,
            cmd::db::db_columns,
            cmd::db::db_use,
            cmd::db::db_sessions,
            cmd::device::export_save
        ])
        .build(tauri::generate_context!());
    let app = match built {
        Ok(app) => app,
        Err(e) => {
            tracing::error!("failed to start: {e}");
            std::process::exit(1);
        }
    };
    app.run(|handle, event| {
        if let RunEvent::Exit = event
            && let Some(state) = handle.try_state::<AppState>()
        {
            state.0.shutdown();
            if let Some(updates) = handle.try_state::<Arc<Updates>>() {
                updates.install_on_exit();
            }
        }
    });
}
