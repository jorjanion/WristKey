#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod autostart;
mod commands;
mod engine;
mod settings;
mod tray;
mod updater;

use settings::{sync_autostart_path_if_enabled, ENGINE_SETTINGS};
use std::path::PathBuf;
use tauri::Manager;

fn init_file_logging() {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let log_dir = PathBuf::from(local_app_data).join("WristKey");
        let _ = std::fs::create_dir_all(&log_dir);
        let log_file = log_dir.join("wristkey.log");

        // Truncate if file exceeds 2 MB
        if let Ok(meta) = std::fs::metadata(&log_file) {
            if meta.len() > 2 * 1024 * 1024 {
                let _ = std::fs::remove_file(&log_file);
            }
        }

        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_file)
        {
            let target = Box::new(file);
            let _ = env_logger::Builder::from_default_env()
                .target(env_logger::Target::Pipe(target))
                .filter_level(log::LevelFilter::Info)
                .format(|buf, record| {
                    use std::io::Write;
                    writeln!(
                        buf,
                        "[{} {:<5} {}] {}",
                        wristkey_core::format_local_timestamp(),
                        record.level(),
                        record.target(),
                        record.args()
                    )
                })
                .try_init();
            log::info!("=== WristKey Logging Online ===");
            return;
        }
    }
    let _ = env_logger::try_init();
}

fn main() {
    init_file_logging();
    sync_autostart_path_if_enabled();
    engine::start_background_scanner();
    engine::start_native_proximity_engine();
    #[cfg(feature = "credprov-ipc")]
    engine::start_ipc_server();

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            tray::show_main_window(app);
        }))
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let minimize_to_tray = ENGINE_SETTINGS
                    .lock()
                    .ok()
                    .map(|s| s.minimize_to_tray)
                    .unwrap_or(true);
                if minimize_to_tray {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        })
        .setup(|app| {
            tray::setup_tray(app)?;

            let launched_minimized = std::env::args().any(|a| a == "--minimized")
                || ENGINE_SETTINGS
                    .lock()
                    .ok()
                    .map(|s| s.start_minimized)
                    .unwrap_or(false);

            if let Some(window) = app.get_webview_window("main") {
                if let Some(icon) = app.default_window_icon() {
                    let _ = window.set_icon(icon.clone());
                }
                if launched_minimized {
                    let _ = window.hide();
                }
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_version,
            commands::get_discovered_devices,
            commands::get_live_proximity,
            commands::get_protection_status,
            commands::set_protection_pause,
            commands::resume_protection,
            commands::is_running_as_admin,
            commands::relaunch_as_admin,
            commands::check_for_updates,
            commands::download_and_install_update,
            commands::query_registry_keys,
            commands::verify_irk,
            commands::save_credentials,
            commands::test_vault,
            commands::clear_credentials,
            commands::test_windows_logon,
            commands::get_system_user,
            commands::test_workstation_lock,
            commands::get_autostart_enabled,
            commands::set_autostart_enabled,
            commands::get_engine_settings,
            commands::update_engine_settings,
            commands::open_log_file,
            commands::get_recent_logs,
        ])
        .run(tauri::generate_context!())
        .expect("error while running WristKey application");
}
