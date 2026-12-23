use crate::autostart;
use crate::engine::{self, ProtectionStatusDto, MONITOR};
use crate::settings::{
    save_settings, sync_autostart_path_if_enabled, EngineSettings, ENGINE_SETTINGS, IRK_RESOLVER,
};
use crate::updater::{self, UpdateInfo};
use std::path::PathBuf;
use wristkey_core::crypto::IrkResolver;
use wristkey_core::dpapi::{CredentialVault, UserCredentials};
use wristkey_core::lock::lock_workstation;
use wristkey_core::proximity::{DiscoveredDevice, ProximityReading};
use wristkey_core::registry::{read_paired_bluetooth_keys, PairedBluetoothKey};

#[derive(serde::Serialize, Clone, Debug)]
pub struct VaultStatusDto {
    pub domain: String,
    pub username: String,
    pub password_len: usize,
}

#[tauri::command]
pub fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
pub fn get_discovered_devices() -> Vec<DiscoveredDevice> {
    engine::discovered_devices()
}

#[tauri::command]
pub fn get_live_proximity(mac: Option<String>) -> ProximityReading {
    engine::live_proximity(mac)
}

#[tauri::command]
pub fn get_protection_status() -> ProtectionStatusDto {
    engine::get_protection_status()
}

#[tauri::command]
pub fn set_protection_pause(minutes: Option<u64>) -> ProtectionStatusDto {
    engine::set_pause_minutes(minutes);
    engine::get_protection_status()
}

#[tauri::command]
pub fn resume_protection() -> ProtectionStatusDto {
    engine::resume_protection();
    engine::get_protection_status()
}

#[tauri::command]
pub fn is_running_as_admin() -> bool {
    wristkey_core::registry::is_elevated()
}

#[tauri::command]
pub fn relaunch_as_admin() -> Result<(), String> {
    autostart::relaunch_as_admin()
}

#[tauri::command]
pub async fn check_for_updates() -> Result<Option<UpdateInfo>, String> {
    tauri::async_runtime::spawn_blocking(updater::check_for_updates_blocking)
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn download_and_install_update(download_url: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        updater::download_and_install_update_blocking(download_url)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn query_registry_keys() -> Result<Vec<PairedBluetoothKey>, String> {
    read_paired_bluetooth_keys().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn verify_irk(irk: String) -> Result<bool, String> {
    IrkResolver::from_hex(&irk)
        .map(|_| true)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn save_credentials(domain: String, username: String, password: String) -> Result<(), String> {
    let creds = UserCredentials::new(domain, username, password);
    let vault = CredentialVault::new_default();
    vault.save(&creds).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn test_vault() -> Result<VaultStatusDto, String> {
    let vault = CredentialVault::new_default();
    let creds = vault.load().map_err(|e| e.to_string())?;
    Ok(VaultStatusDto {
        domain: creds.domain.clone(),
        username: creds.username.clone(),
        password_len: creds.password.len(),
    })
}

#[tauri::command]
pub fn clear_credentials() -> Result<(), String> {
    let vault = CredentialVault::new_default();
    vault.clear().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn test_windows_logon(
    domain: String,
    user: String,
    pass: String,
) -> wristkey_core::WindowsLogonResult {
    wristkey_core::validate_windows_logon(&domain, &user, &pass)
}

#[tauri::command]
pub fn get_system_user() -> wristkey_core::SystemUserInfo {
    wristkey_core::get_system_user_info()
}

#[tauri::command]
pub fn test_workstation_lock() -> Result<(), String> {
    lock_workstation().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_autostart_enabled() -> bool {
    autostart::get_autostart_enabled()
}

#[tauri::command]
pub fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    let start_minimized = ENGINE_SETTINGS
        .lock()
        .ok()
        .map(|s| s.start_minimized)
        .unwrap_or(false);
    autostart::set_autostart_enabled(enabled, start_minimized)
}

#[tauri::command]
pub fn get_engine_settings() -> EngineSettings {
    if let Ok(guard) = ENGINE_SETTINGS.lock() {
        guard.clone()
    } else {
        EngineSettings::default()
    }
}

#[tauri::command]
pub fn update_engine_settings(mut new_settings: EngineSettings) -> Result<(), String> {
    new_settings.lock_threshold_dbm = new_settings.lock_threshold_dbm.clamp(-88, -50);
    new_settings.unlock_threshold_dbm = new_settings.unlock_threshold_dbm.clamp(-75, -45);
    if new_settings.lock_threshold_dbm >= new_settings.unlock_threshold_dbm - 2 {
        new_settings.lock_threshold_dbm = (new_settings.unlock_threshold_dbm - 3).max(-88);
    }

    let old_irk = ENGINE_SETTINGS.lock().ok().and_then(|g| {
        g.target_irk_hex
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });

    let new_irk = new_settings
        .target_irk_hex
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if old_irk != new_irk {
        let new_resolver = new_irk
            .as_deref()
            .map(IrkResolver::from_hex)
            .transpose()
            .map_err(|e| e.to_string())?;

        if let Ok(mut resolver_guard) = IRK_RESOLVER.lock() {
            *resolver_guard = new_resolver;
        }

        if let Ok(mut mon) = MONITOR.lock() {
            mon.clear_irk_matches();
        }
    }

    let start_minimized_changed = ENGINE_SETTINGS
        .lock()
        .ok()
        .map(|g| g.start_minimized != new_settings.start_minimized)
        .unwrap_or(false);

    if let Ok(mut guard) = ENGINE_SETTINGS.lock() {
        *guard = new_settings.clone();
        save_settings(&new_settings);
    }

    if start_minimized_changed {
        sync_autostart_path_if_enabled();
    }
    Ok(())
}

#[tauri::command]
pub fn open_log_file() {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let log_file = PathBuf::from(local_app_data)
            .join("WristKey")
            .join("wristkey.log");
        autostart::open_file_in_default_app(&log_file);
    }
}

#[tauri::command]
pub fn get_recent_logs(max_lines: Option<usize>) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};

    const MAX_TAIL_BYTES: u64 = 64 * 1024;
    let limit = max_lines.unwrap_or(200).clamp(1, 500);

    let Ok(local_app_data) = std::env::var("LOCALAPPDATA") else {
        return Vec::new();
    };
    let log_file = PathBuf::from(local_app_data)
        .join("WristKey")
        .join("wristkey.log");

    let Ok(mut file) = std::fs::File::open(log_file) else {
        return Vec::new();
    };

    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };

    let len = meta.len();
    let start = len.saturating_sub(MAX_TAIL_BYTES);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }

    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }

    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    // Drop a potentially truncated first line if we seeked into the middle of the file
    if start > 0 && !lines.is_empty() {
        lines.remove(0);
    }
    let skip = lines.len().saturating_sub(limit);
    lines[skip..].iter().map(|l| (*l).to_string()).collect()
}
