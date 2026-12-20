#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x08000000;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use wristkey_core::continuity::{TYPE_FIND_MY, TYPE_MAGIC_SWITCH, TYPE_NEARBY_INFO, TYPE_PROXIMITY_PAIRING};
use wristkey_core::crypto::{format_mac, IrkResolver};
use wristkey_core::dpapi::{CredentialVault, IrkVault, UserCredentials};
#[cfg(feature = "credprov-ipc")]
use wristkey_core::ipc::{IpcServer, IpcWatchStatus};
use wristkey_core::lock::{is_workstation_locked, lock_workstation};
use wristkey_core::registry::{hex_encode, read_paired_bluetooth_keys, PairedBluetoothKey};
use wristkey_core::sas::LockScreenController;
use wristkey_core::scanner::BleScanner;

#[derive(serde::Serialize, Clone, Debug)]
pub struct DiscoveredDeviceDto {
    pub mac: String,
    pub name: String,
    pub rssi: i16,
    pub on_wrist: bool,
    pub is_unlocked: bool,
    pub explicitly_off_wrist: bool,
    pub frame_type: String,
    pub action_label: String,
    pub raw_hex: String,
    pub irk_matched: bool,
    pub is_watch_candidate: bool,
    pub is_confirmed_watch: bool,
    pub has_continuity_state: bool,
    pub device_type: String,
    pub last_seen_ms_ago: u64,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct ProximityReadingDto {
    pub current_mac: String,
    pub device_name: String,
    pub is_confirmed_watch: bool,
    pub on_wrist: bool,
    pub is_unlocked: bool,
    pub explicitly_off_wrist: bool,
    pub rssi: f32,
    pub smoothed_rssi: f32,
    pub distance_meters: f32,
    pub is_near: bool,
    pub is_lost: bool,
    pub seconds_since_last_packet: f32,
    pub status_text: String,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct VaultStatusDto {
    pub domain: String,
    pub username: String,
    pub password_len: usize,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub download_url: String,
    pub release_notes: String,
}

struct DeviceEntry {
    device: DiscoveredDeviceDto,
    last_seen: Instant,
    last_confirmed_on_wrist: Option<Instant>,
    has_continuity_state: bool,
    smoothed_rssi_f32: f32,
}

fn default_true() -> bool {
    true
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
pub struct EngineSettings {
    pub auto_lock_enabled: bool,
    pub auto_unlock_enabled: bool,
    pub require_on_wrist: bool,
    pub lock_threshold_dbm: i32,
    pub unlock_threshold_dbm: i32,
    pub tracked_mac: Option<String>,
    #[serde(default)]
    pub target_irk_hex: Option<String>,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    #[serde(default)]
    pub start_minimized: bool,
}

impl Default for EngineSettings {
    fn default() -> Self {
        Self {
            auto_lock_enabled: true,
            auto_unlock_enabled: true,
            require_on_wrist: true,
            lock_threshold_dbm: -80,
            unlock_threshold_dbm: -58,
            tracked_mac: None,
            target_irk_hex: None,
            minimize_to_tray: true,
            start_minimized: false,
        }
    }
}

fn get_settings_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Ok(appdata) = std::env::var("APPDATA") {
            let p = PathBuf::from(appdata).join("WristKey");
            let _ = std::fs::create_dir_all(&p);
            return Some(p.join("settings.json"));
        }
    }
    None
}

fn load_settings() -> EngineSettings {
    let mut settings = if let Some(path) = get_settings_path() {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|data| serde_json::from_str::<EngineSettings>(&data).ok())
            .unwrap_or_default()
    } else {
        EngineSettings::default()
    };

    let irk_vault = IrkVault::new_default();
    if let Ok(vault_irk) = irk_vault.load() {
        if !vault_irk.is_empty() {
            settings.target_irk_hex = Some(vault_irk);
        }
    } else if let Some(ref legacy_irk) = settings.target_irk_hex {
        // Migrate legacy plaintext IRK out of settings.json into DPAPI-encrypted irk.vault
        let trimmed = legacy_irk.trim();
        if !trimmed.is_empty() && irk_vault.save(trimmed).is_ok() {
            save_settings(&settings);
        }
    }

    settings
}

fn save_settings(settings: &EngineSettings) {
    let irk_vault = IrkVault::new_default();
    match settings
        .target_irk_hex
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(irk) => {
            let _ = irk_vault.save(irk);
        }
        None => {
            let _ = irk_vault.clear();
        }
    }

    if let Some(path) = get_settings_path() {
        // Never persist target_irk_hex in plaintext inside settings.json
        let mut sanitized = settings.clone();
        sanitized.target_irk_hex = None;
        if let Ok(data) = serde_json::to_string_pretty(&sanitized) {
            let _ = std::fs::write(path, data);
        }
    }
}

static ENGINE_SETTINGS: std::sync::LazyLock<Arc<Mutex<EngineSettings>>> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(load_settings())));

static IRK_RESOLVER: std::sync::LazyLock<Arc<Mutex<Option<IrkResolver>>>> =
    std::sync::LazyLock::new(|| {
        let initial = ENGINE_SETTINGS
            .lock()
            .ok()
            .and_then(|s| s.target_irk_hex.as_deref().and_then(|h| IrkResolver::from_hex(h).ok()));
        Arc::new(Mutex::new(initial))
    });

static DEVICES: std::sync::LazyLock<Arc<Mutex<HashMap<String, DeviceEntry>>>> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(HashMap::new())));

fn compare_watch_priority(a: &DiscoveredDeviceDto, b: &DiscoveredDeviceDto) -> std::cmp::Ordering {
    b.irk_matched
        .cmp(&a.irk_matched)
        .then_with(|| b.is_confirmed_watch.cmp(&a.is_confirmed_watch))
        .then_with(|| b.on_wrist.cmp(&a.on_wrist))
        .then_with(|| b.rssi.cmp(&a.rssi))
}

#[tauri::command]
fn get_discovered_devices() -> Vec<DiscoveredDeviceDto> {
    let now = Instant::now();
    let mut results = Vec::new();

    if let Ok(mut lock) = DEVICES.lock() {
        // Drop devices not seen in the last 15 seconds
        lock.retain(|_, entry| now.duration_since(entry.last_seen).as_secs() < 15);

        for entry in lock.values() {
            // Return all nearby Apple Watch / Continuity watch candidates (including idle/screen-off)
            if entry.device.rssi >= -88 {
                let mut dev = entry.device.clone();
                dev.last_seen_ms_ago = now.duration_since(entry.last_seen).as_millis() as u64;
                results.push(dev);
            }
        }
    }

    // Sort order:
    // 1. IRK-matched watch FIRST
    // 2. Confirmed Apple Watches SECOND
    // 3. Confirmed on-wrist THIRD
    // 4. Highest RSSI (closest to desk) FOURTH
    results.sort_by(compare_watch_priority);

    // Keep up to 10 nearby candidates so coworkers' watches never mask the user's watch
    if results.len() > 10 {
        results.truncate(10);
    }

    results
}

#[tauri::command]
fn get_live_proximity(mac: Option<String>) -> ProximityReadingDto {
    let now = Instant::now();
    let unlock_threshold_dbm = ENGINE_SETTINGS
        .lock()
        .map(|s| s.unlock_threshold_dbm as f32)
        .unwrap_or(-58.0);

    let has_irk_configured = IRK_RESOLVER
        .lock()
        .ok()
        .map(|r| r.is_some())
        .unwrap_or(false);

    if let Ok(lock) = DEVICES.lock() {
        // If an IRK is configured and a matching watch is in range, always prefer the most recently seen IRK match.
        // This handles 15-minute RPA rotation deterministically and ignores coworkers' watches or other Apple devices.
        let irk_target = lock
            .values()
            .filter(|e| e.device.irk_matched && e.device.rssi >= -88)
            .max_by(|a, b| a.last_seen.cmp(&b.last_seen));

        let pick_best = || {
            let mut watches: Vec<_> = lock
                .values()
                .filter(|e| e.device.rssi >= -88)
                .collect();
            watches.sort_by(|a, b| compare_watch_priority(&a.device, &b.device));
            watches.first().copied()
        };

        let pick_fresh_watch_handoff = |old_mac: &str| {
            lock.values()
                .filter(|e| {
                    e.device.mac != old_mac
                        && e.device.is_confirmed_watch
                        && e.device.on_wrist
                        && now.duration_since(e.last_seen).as_secs_f32() < 3.0
                        && e.device.rssi >= -65
                })
                .max_by(|a, b| a.device.rssi.cmp(&b.device.rssi))
        };

        let target = if has_irk_configured || irk_target.is_some() {
            irk_target
        } else if let Some(ref m) = mac {
            if let Some(entry) = lock.get(m) {
                let elapsed = now.duration_since(entry.last_seen).as_secs_f32();
                // Allow RPA rotation handoff if the old MAC has been silent for >= 20 seconds
                // AND a replacement confirmed on-wrist Apple Watch is present at desk proximity (>= -65 dBm).
                if elapsed >= 20.0 {
                    Some(pick_fresh_watch_handoff(m).unwrap_or(entry))
                } else {
                    Some(entry)
                }
            } else {
                // Selected MAC left range/pruned: never hijack generic Apple candidates (Apple TV, iPad, iPhone).
                // Only allow seamless handoff to a confirmed on-wrist watch right at the desk.
                pick_fresh_watch_handoff(m)
            }
        } else {
            pick_best()
        };

        if let Some(entry) = target {
            let elapsed_secs = now.duration_since(entry.last_seen).as_secs_f32();

            // REAL-TIME SIGNAL FADE & SILENCE DECAY:
            // 0s to 8.0s: Steady smoothed RSSI during active Bluetooth transmissions.
            // > 8.0s: User walking away: fade at 2.0 dB/s.
            // > 25.0s: Completely out of range or silent: triggers is_lost = true.
            let effective_rssi = if elapsed_secs > 8.0 {
                let fade = (elapsed_secs - 8.0) * 2.0;
                (entry.smoothed_rssi_f32 - fade).max(-88.0)
            } else {
                entry.smoothed_rssi_f32
            };

            // Accurate Log-Distance Path Loss Model:
            // Reference at 1m is -58.0 dBm for Apple Watch on wrist; path loss exponent n = 2.4.
            let ratio = (-58.0 - effective_rssi) / (10.0 * 2.4);
            let distance_meters = (10.0_f32).powf(ratio).clamp(0.3, 8.0);

            let is_lost = elapsed_secs > 25.0 || effective_rssi <= -85.0;
            let is_near = effective_rssi >= unlock_threshold_dbm && !is_lost;

            // ON-WRIST REAL-TIME VALIDITY:
            // 1. If the watch explicitly transmitted an off-wrist/locked/charging frame (entry.device.on_wrist == false),
            //    it is immediately recognized as off-wrist (0s delay).
            // 2. If the watch was confirmed on-wrist, keep it valid for up to 20.0s of silence while seated at desk.
            let is_active_on_wrist = entry.device.on_wrist && elapsed_secs <= 20.0;
            let is_active_unlocked = entry.device.is_unlocked && elapsed_secs <= 20.0;

            let (display_name, display_on_wrist, display_unlocked) = if is_lost {
                ("Apple Watch (No signal / Out of range)".to_string(), false, false)
            } else if !entry.device.on_wrist {
                ("Apple Watch (Locked / Off wrist / Charging)".to_string(), false, false)
            } else if elapsed_secs > 20.0 {
                ("Apple Watch (No recent signal / Off wrist)".to_string(), false, false)
            } else {
                (entry.device.name.clone(), is_active_on_wrist, is_active_unlocked)
            };

            let status_text = if is_lost {
                "FAR / NO SIGNAL (Lock zone)".to_string()
            } else if !display_on_wrist {
                "OFF WRIST (Lock zone)".to_string()
            } else if is_near {
                "NEAR (At your desk / Unlocked)".to_string()
            } else if effective_rssi <= -76.0 {
                "MOVING AWAY (Approaching lock)".to_string()
            } else {
                "MID RANGE (In room)".to_string()
            };

            return ProximityReadingDto {
                current_mac: entry.device.mac.clone(),
                device_name: display_name,
                is_confirmed_watch: entry.device.is_confirmed_watch,
                on_wrist: display_on_wrist,
                is_unlocked: display_unlocked,
                explicitly_off_wrist: entry.device.explicitly_off_wrist,
                rssi: effective_rssi,
                smoothed_rssi: effective_rssi,
                distance_meters,
                is_near,
                is_lost,
                seconds_since_last_packet: elapsed_secs,
                status_text,
            };
        }
    }

    ProximityReadingDto {
        current_mac: "".to_string(),
        device_name: "Searching for your Apple Watch...".to_string(),
        is_confirmed_watch: false,
        on_wrist: false,
        is_unlocked: false,
        explicitly_off_wrist: false,
        rssi: -88.0,
        smoothed_rssi: -88.0,
        distance_meters: 8.0,
        is_near: false,
        is_lost: true,
        seconds_since_last_packet: 12.0,
        status_text: "NO SIGNAL (Put your watch on your wrist)".to_string(),
    }
}

#[tauri::command]
fn get_app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

#[tauri::command]
fn is_running_as_admin() -> bool {
    wristkey_core::registry::is_elevated()
}

#[tauri::command]
fn relaunch_as_admin() -> Result<(), String> {
    if wristkey_core::registry::is_elevated() {
        return Ok(());
    }

    let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_str = current_exe.to_string_lossy().to_string();

    let mut cmd = std::process::Command::new("powershell.exe");
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let status = cmd
        .args(&[
            "-WindowStyle",
            "Hidden",
            "-Command",
            &format!("Start-Process -FilePath '{}' -Verb RunAs", exe_str),
        ])
        .status()
        .map_err(|e| format!("Error launching UAC prompt: {}", e))?;

    if status.success() {
        std::process::exit(0);
    } else {
        Err("El usuario canceló la elevación de permisos UAC".to_string())
    }
}

#[tauri::command]
async fn check_for_updates() -> Result<Option<UpdateInfo>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let current_version = env!("CARGO_PKG_VERSION");

        let mut cmd = std::process::Command::new("curl.exe");
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let output = cmd
            .args(&[
                "-s",
                "-H",
                "User-Agent: WristKey",
                "--max-time",
                "4",
                "https://api.github.com/repos/jorjanion/WristKey/releases/latest",
            ])
            .output()
            .map_err(|e| format!("Failed to check for updates: {}", e))?;

        if !output.status.success() {
            return Ok(None);
        }

        let body = String::from_utf8_lossy(&output.stdout);
        let json: serde_json::Value = match serde_json::from_str(&body) {
            Ok(v) => v,
            Err(_) => return Ok(None),
        };

        let tag = json.get("tag_name").and_then(|v| v.as_str()).unwrap_or("");
        let latest_clean = tag.trim_start_matches('v');

        if !latest_clean.is_empty() && latest_clean != current_version {
            let mut download_url = json
                .get("html_url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();

            if let Some(assets) = json.get("assets").and_then(|v| v.as_array()) {
                for asset in assets {
                    if let Some(name) = asset.get("name").and_then(|v| v.as_str()) {
                        if name.ends_with(".exe") {
                            if let Some(url) = asset.get("browser_download_url").and_then(|v| v.as_str()) {
                                download_url = url.to_string();
                                break;
                            }
                        }
                    }
                }
            }

            let notes = json.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string();

            return Ok(Some(UpdateInfo {
                current_version: current_version.to_string(),
                latest_version: tag.to_string(),
                download_url,
                release_notes: notes,
            }));
        }

        Ok(None)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn download_and_install_update(download_url: String) -> Result<(), String> {
    if !download_url.starts_with("https://github.com/jorjanion/WristKey/releases/download/")
        || !download_url.ends_with(".exe")
    {
        return Err("Invalid update installer URL".to_string());
    }

    tauri::async_runtime::spawn_blocking(move || {
        let temp_dir = std::env::temp_dir();
        let target_exe = temp_dir.join("WristKey-Update.exe");
        let target_path = target_exe.to_string_lossy().to_string();

        let mut cmd = std::process::Command::new("curl.exe");
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let status = cmd
            .args(&["-f", "-L", "-s", "-o", &target_path, &download_url])
            .status()
            .map_err(|e| format!("Failed to start update download: {}", e))?;

        if !status.success() {
            return Err("Failed to download update installer".to_string());
        }

        let meta = std::fs::metadata(&target_exe)
            .map_err(|e| format!("Downloaded installer missing: {}", e))?;
        if meta.len() < 100_000 {
            let _ = std::fs::remove_file(&target_exe);
            return Err("Downloaded installer is unexpectedly small".to_string());
        }

        let mut header = [0u8; 2];
        {
            use std::io::Read;
            let mut file = std::fs::File::open(&target_exe)
                .map_err(|e| format!("Failed to inspect downloaded installer: {}", e))?;
            file.read_exact(&mut header)
                .map_err(|e| format!("Failed to read installer header: {}", e))?;
        }
        if &header != b"MZ" {
            let _ = std::fs::remove_file(&target_exe);
            return Err("Downloaded file is not a valid Windows executable".to_string());
        }

        #[cfg(windows)]
        {
            let ps_script = format!(
                "Wait-Process -Id {} -Timeout 5 -ErrorAction SilentlyContinue; Start-Sleep -Milliseconds 500; Start-Process -FilePath '{}'",
                std::process::id(),
                target_path.replace('\'', "''")
            );
            let mut run_cmd = std::process::Command::new("powershell.exe");
            run_cmd.creation_flags(CREATE_NO_WINDOW);
            run_cmd
                .args(&[
                    "-NoProfile",
                    "-NonInteractive",
                    "-WindowStyle",
                    "Hidden",
                    "-Command",
                    &ps_script,
                ])
                .spawn()
                .map_err(|e| format!("Failed to launch update installer: {}", e))?;
        }
        #[cfg(not(windows))]
        {
            std::process::Command::new(&target_exe)
                .spawn()
                .map_err(|e| format!("Failed to launch update installer: {}", e))?;
        }

        std::process::exit(0);
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn query_registry_keys() -> Result<Vec<PairedBluetoothKey>, String> {
    read_paired_bluetooth_keys().map_err(|e| e.to_string())
}

#[tauri::command]
fn verify_irk(irk: String) -> Result<bool, String> {
    IrkResolver::from_hex(&irk)
        .map(|_| true)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn save_credentials(domain: String, username: String, password: String) -> Result<(), String> {
    let creds = UserCredentials::new(domain, username, password);
    let vault = CredentialVault::new_default();
    vault.save(&creds).map_err(|e| e.to_string())
}

#[tauri::command]
fn test_vault() -> Result<VaultStatusDto, String> {
    let vault = CredentialVault::new_default();
    let creds = vault.load().map_err(|e| e.to_string())?;
    Ok(VaultStatusDto {
        domain: creds.domain.clone(),
        username: creds.username.clone(),
        password_len: creds.password.len(),
    })
}

#[tauri::command]
fn clear_credentials() -> Result<(), String> {
    let vault = CredentialVault::new_default();
    vault.clear().map_err(|e| e.to_string())
}

#[tauri::command]
fn test_windows_logon(domain: String, user: String, pass: String) -> wristkey_core::WindowsLogonResult {
    wristkey_core::validate_windows_logon(&domain, &user, &pass)
}

#[tauri::command]
fn get_system_user() -> wristkey_core::SystemUserInfo {
    wristkey_core::get_system_user_info()
}

#[tauri::command]
fn test_workstation_lock() -> Result<(), String> {
    lock_workstation().map_err(|e| e.to_string())
}

#[tauri::command]
fn get_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use std::process::Command;
        let mut cmd = Command::new("reg.exe");
        cmd.creation_flags(CREATE_NO_WINDOW);
        let output = cmd
            .args(&["query", r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run", "/v", "WristKey"])
            .output();
        if let Ok(out) = output {
            return out.status.success();
        }
    }
    false
}

#[tauri::command]
fn set_autostart_enabled(enabled: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::process::Command;
        if enabled {
            if let Ok(exe_path) = std::env::current_exe() {
                let path_str = exe_path.to_string_lossy().to_string();
                let start_minimized = ENGINE_SETTINGS
                    .lock()
                    .ok()
                    .map(|s| s.start_minimized)
                    .unwrap_or(false);
                let run_value = if start_minimized {
                    format!("\"{}\" --minimized", path_str)
                } else {
                    format!("\"{}\"", path_str)
                };
                let mut cmd = Command::new("reg.exe");
                cmd.creation_flags(CREATE_NO_WINDOW);
                let status = cmd
                    .args(&[
                        "add",
                        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                        "/v",
                        "WristKey",
                        "/t",
                        "REG_SZ",
                        "/d",
                        &run_value,
                        "/f",
                    ])
                    .status();
                if let Ok(s) = status {
                    if s.success() {
                        return Ok(());
                    }
                }
            }
            return Err("Failed to register WristKey in Windows startup".to_string());
        } else {
            let mut cmd = Command::new("reg.exe");
            cmd.creation_flags(CREATE_NO_WINDOW);
            let _ = cmd
                .args(&[
                    "delete",
                    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                    "/v",
                    "WristKey",
                    "/f",
                ])
                .status();
            return Ok(());
        }
    }
    #[cfg(not(windows))]
    Ok(())
}

fn sync_autostart_path_if_enabled() {
    if get_autostart_enabled() {
        let _ = set_autostart_enabled(true);
    }
}

fn resolve_watch_wrist_state(
    frame: &wristkey_core::continuity::AppleContinuityFrame,
    irk_matched: bool,
    prev_on_wrist: Option<bool>,
    prev_unlocked: Option<bool>,
    prev_explicitly_off_wrist: bool,
    on_wrist_grace_active: bool,
) -> (bool, bool, bool) {
    let is_state_frame =
        frame.message_type == TYPE_NEARBY_INFO || frame.message_type == TYPE_MAGIC_SWITCH;
    if !is_state_frame {
        if on_wrist_grace_active {
            return (
                prev_on_wrist.unwrap_or(irk_matched),
                prev_unlocked.unwrap_or(true),
                prev_explicitly_off_wrist,
            );
        }
        return (
            false,
            prev_unlocked.unwrap_or(true),
            prev_explicitly_off_wrist,
        );
    }

    if frame.is_on_wrist_and_unlocked {
        return (true, true, false);
    }

    if frame.is_explicitly_off_wrist() {
        return (false, false, true);
    }

    if prev_on_wrist == Some(true) && on_wrist_grace_active && !frame.is_locked {
        return (true, true, false);
    }

    (false, !frame.is_locked, false)
}

fn resolve_non_continuity_irk_state(
    has_continuity_state: bool,
    prev_on_wrist: Option<bool>,
    prev_unlocked: Option<bool>,
    prev_explicitly_off_wrist: bool,
    on_wrist_grace_active: bool,
) -> (bool, bool, bool) {
    if !has_continuity_state {
        // Pure non-Continuity BLE / GATT / Scan Response from an IRK-verified watch:
        // there is no optical wrist telemetry in these packets, so never falsely mark it locked/off-wrist.
        return (
            prev_on_wrist.unwrap_or(true),
            prev_unlocked.unwrap_or(true),
            false,
        );
    }

    if prev_explicitly_off_wrist {
        return (false, false, true);
    }

    let on_wrist = if prev_on_wrist == Some(true) {
        on_wrist_grace_active
    } else {
        false
    };

    (on_wrist, prev_unlocked.unwrap_or(true), false)
}

fn smooth_rssi(prev: Option<f32>, raw: i16) -> f32 {
    let raw_f = raw as f32;
    let Some(prev) = prev else {
        return raw_f;
    };
    let diff = (raw_f - prev).abs();

    // Outlier clamp for physical sanity: realistic RF multipath jump limit within 300ms is 12 dB.
    let clamped_raw = if (raw_f - prev) > 12.0 {
        prev + 12.0
    } else if (prev - raw_f) > 12.0 {
        prev - 12.0
    } else {
        raw_f
    };

    let alpha = if diff < 4.0 { 0.15 } else { 0.25 };
    (prev * (1.0 - alpha)) + (clamped_raw * alpha)
}

fn log_skipped_apple_packet(
    logged_skipped: &mut std::collections::HashSet<(u64, u8)>,
    mac: u64,
    mac_str: &str,
    rssi: i16,
    frame: &wristkey_core::continuity::AppleContinuityFrame,
) {
    if rssi >= -80 && logged_skipped.len() < 256 && logged_skipped.insert((mac, frame.message_type))
    {
        log::info!(
            "BLE Apple skipped [{}]: rssi={} dBm, type=0x{:02X} ({}), action={:?}, dev_class={:?}, raw={}",
            mac_str,
            rssi,
            frame.message_type,
            frame.message_type_name,
            frame.action_code,
            frame.device_class,
            hex_encode(&frame.raw_payload)
        );
    }
}

fn start_background_scanner() {
    std::thread::spawn(|| {
        let mut scanner = BleScanner::new();
        match scanner.start() {
            Ok(rx) => {
                log::info!("Live WinRT BLE scanner started for UI");
                let mut logged_skipped: std::collections::HashSet<(u64, u8)> =
                    std::collections::HashSet::new();
                while let Ok(event) = rx.recv() {
                    let irk_matched = IRK_RESOLVER
                        .lock()
                        .ok()
                        .and_then(|guard| guard.as_ref().map(|r| r.matches_rpa(event.mac)))
                        .unwrap_or(false);

                    let mac_str = format_mac(event.mac);

                    if !irk_matched {
                        let Some(ref frame) = event.apple_frame else {
                            continue;
                        };

                        // Filter out non-watch Apple accessories: AirTags / Find My trackers, AirPods
                        if frame.message_type == TYPE_FIND_MY
                            || frame.message_type == TYPE_PROXIMITY_PAIRING
                        {
                            log_skipped_apple_packet(
                                &mut logged_skipped,
                                event.mac,
                                &mac_str,
                                event.rssi,
                                frame,
                            );
                            continue;
                        }

                        let was_already_watch = DEVICES
                            .lock()
                            .ok()
                            .and_then(|lock| lock.get(&mac_str).map(|e| e.device.is_confirmed_watch))
                            .unwrap_or(false);

                        if !frame.is_confirmed_apple_watch()
                            && !frame.is_nearby_info_candidate()
                            && !was_already_watch
                        {
                            log_skipped_apple_packet(
                                &mut logged_skipped,
                                event.mac,
                                &mac_str,
                                event.rssi,
                                frame,
                            );
                            continue;
                        }
                    }

                    if let Ok(mut lock) = DEVICES.lock() {
                        let now = Instant::now();
                        let (
                            is_new,
                            prev_on_wrist,
                            prev_unlocked,
                            prev_explicitly_off_wrist,
                            prev_last_confirmed_on_wrist,
                            prev_has_continuity_state,
                            prev_frame_type,
                            prev_action_label,
                            prev_raw_hex,
                            was_confirmed,
                            prev_rssi,
                        ) = if let Some(existing) = lock.get(&mac_str) {
                            (
                                false,
                                Some(existing.device.on_wrist),
                                Some(existing.device.is_unlocked),
                                existing.device.explicitly_off_wrist,
                                existing.last_confirmed_on_wrist,
                                existing.has_continuity_state,
                                Some(existing.device.frame_type.clone()),
                                Some(existing.device.action_label.clone()),
                                Some(existing.device.raw_hex.clone()),
                                existing.device.is_confirmed_watch,
                                Some(existing.smoothed_rssi_f32),
                            )
                        } else {
                            (true, None, None, false, None, false, None, None, None, false, None)
                        };

                        let on_wrist_grace_active = prev_last_confirmed_on_wrist
                            .map(|t| now.duration_since(t).as_secs_f32() <= 15.0)
                            .unwrap_or(false);

                        let smoothed_rssi_f32 = smooth_rssi(prev_rssi, event.rssi);

                        let (
                            on_wrist,
                            is_unlocked,
                            explicitly_off_wrist,
                            last_confirmed_on_wrist,
                            has_continuity_state,
                            is_confirmed_watch,
                            frame_desc,
                            action_label,
                            raw_hex,
                            device_class,
                        ) = if let Some(ref frame) = event.apple_frame {
                            let is_state_frame = frame.message_type == TYPE_NEARBY_INFO
                                || frame.message_type == TYPE_MAGIC_SWITCH;
                            let (on_wrist, is_unlocked, explicitly_off_wrist) =
                                resolve_watch_wrist_state(
                                    frame,
                                    irk_matched,
                                    prev_on_wrist,
                                    prev_unlocked,
                                    prev_explicitly_off_wrist,
                                    on_wrist_grace_active,
                                );
                            let last_confirmed_on_wrist = if frame.is_on_wrist_and_unlocked {
                                Some(now)
                            } else if explicitly_off_wrist {
                                None
                            } else {
                                prev_last_confirmed_on_wrist
                            };
                            let has_continuity_state = prev_has_continuity_state || is_state_frame;
                            let confirmed =
                                irk_matched || was_confirmed || frame.is_confirmed_apple_watch();
                            let frame_desc = format!(
                                "{} (0x{:02X})",
                                frame.message_type_name, frame.message_type
                            );
                            let action_label = frame
                                .action_name
                                .clone()
                                .unwrap_or_else(|| frame.message_type_name.clone());
                            let raw_hex = hex_encode(&frame.raw_payload);
                            (
                                on_wrist,
                                is_unlocked,
                                explicitly_off_wrist,
                                last_confirmed_on_wrist,
                                has_continuity_state,
                                confirmed,
                                frame_desc,
                                action_label,
                                raw_hex,
                                frame.device_class,
                            )
                        } else {
                            // Only reachable when irk_matched is true (e.g. BLE Scan Response or GATT ad without 0x004C)
                            let (on_wrist, is_unlocked, explicitly_off_wrist) =
                                resolve_non_continuity_irk_state(
                                    prev_has_continuity_state,
                                    prev_on_wrist,
                                    prev_unlocked,
                                    prev_explicitly_off_wrist,
                                    on_wrist_grace_active,
                                );
                            let (frame_desc, action_label, raw_hex) = if prev_has_continuity_state {
                                (
                                    prev_frame_type.unwrap_or_else(|| "BLE (IRK)".to_string()),
                                    prev_action_label
                                        .clone()
                                        .unwrap_or_else(|| "IRK Match".to_string()),
                                    prev_raw_hex.unwrap_or_default(),
                                )
                            } else {
                                (
                                    "BLE (IRK)".to_string(),
                                    event
                                        .local_name
                                        .clone()
                                        .unwrap_or_else(|| "IRK BLE signal".to_string()),
                                    String::new(),
                                )
                            };
                            (
                                on_wrist,
                                is_unlocked,
                                explicitly_off_wrist,
                                prev_last_confirmed_on_wrist,
                                prev_has_continuity_state,
                                true,
                                frame_desc,
                                action_label,
                                raw_hex,
                                None,
                            )
                        };

                        let name = if irk_matched {
                            if on_wrist && has_continuity_state {
                                "Apple Watch (IRK verified · On wrist)".to_string()
                            } else if on_wrist {
                                "Apple Watch (IRK verified)".to_string()
                            } else {
                                "Apple Watch (IRK verified · Idle / Locked)".to_string()
                            }
                        } else if is_confirmed_watch {
                            if on_wrist {
                                "Apple Watch (On wrist & unlocked)".to_string()
                            } else {
                                "Apple Watch (Locked / Off wrist / Charging)".to_string()
                            }
                        } else if let Some(ref local_name) = event.local_name {
                            format!("{} (Apple BLE)", local_name)
                        } else {
                            "Apple Device (Unidentified BLE)".to_string()
                        };

                        if is_new
                            || prev_on_wrist != Some(on_wrist)
                            || prev_action_label.as_deref() != Some(action_label.as_str())
                        {
                            log::info!(
                                "BLE Watch state [{}]: rssi={} dBm, confirmed={}, irk={}, continuity={}, on_wrist={}, frame='{}', action='{}', dev_class={:?}, raw={}",
                                mac_str,
                                event.rssi,
                                is_confirmed_watch,
                                irk_matched,
                                has_continuity_state,
                                on_wrist,
                                frame_desc,
                                action_label,
                                device_class,
                                raw_hex
                            );
                        }

                        let dto = DiscoveredDeviceDto {
                            mac: mac_str.clone(),
                            name,
                            rssi: smoothed_rssi_f32.round() as i16,
                            on_wrist,
                            is_unlocked,
                            explicitly_off_wrist,
                            frame_type: frame_desc,
                            action_label,
                            raw_hex,
                            irk_matched,
                            is_watch_candidate: true,
                            is_confirmed_watch,
                            has_continuity_state,
                            device_type: if is_confirmed_watch {
                                "apple_watch".to_string()
                            } else {
                                "apple_candidate".to_string()
                            },
                            last_seen_ms_ago: 0,
                        };

                        lock.insert(
                            mac_str,
                            DeviceEntry {
                                device: dto,
                                last_seen: now,
                                last_confirmed_on_wrist,
                                has_continuity_state,
                                smoothed_rssi_f32,
                            },
                        );
                    }
                }
            }
            Err(e) => {
                log::error!("Failed to start BLE scanner: {:?}", e);
            }
        }
    });
}

#[tauri::command]
fn get_engine_settings() -> EngineSettings {
    if let Ok(guard) = ENGINE_SETTINGS.lock() {
        guard.clone()
    } else {
        EngineSettings::default()
    }
}

#[tauri::command]
fn update_engine_settings(mut new_settings: EngineSettings) -> Result<(), String> {
    new_settings.lock_threshold_dbm = new_settings.lock_threshold_dbm.clamp(-88, -50);
    new_settings.unlock_threshold_dbm = new_settings.unlock_threshold_dbm.clamp(-75, -45);
    if new_settings.lock_threshold_dbm >= new_settings.unlock_threshold_dbm - 2 {
        new_settings.lock_threshold_dbm = (new_settings.unlock_threshold_dbm - 3).max(-88);
    }
    let old_irk = ENGINE_SETTINGS
        .lock()
        .ok()
        .and_then(|g| g.target_irk_hex.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));

    let new_irk = new_settings
        .target_irk_hex
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let irk_changed = old_irk != new_irk;

    if irk_changed {
        let new_resolver = new_irk
            .as_deref()
            .map(IrkResolver::from_hex)
            .transpose()
            .map_err(|e| e.to_string())?;

        if let Ok(mut resolver_guard) = IRK_RESOLVER.lock() {
            *resolver_guard = new_resolver;
        }

        if let Ok(mut devices_guard) = DEVICES.lock() {
            for entry in devices_guard.values_mut() {
                entry.device.irk_matched = false;
            }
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

fn start_native_proximity_engine() {
    std::thread::spawn(|| {
        log::info!("WristKey Native Proximity Lock/Unlock Engine started");
        let startup_time = Instant::now();
        let mut session_armed = false;
        let mut consecutive_away_ticks: u32 = 0;
        let mut consecutive_near_ticks: u32 = 0;
        let mut lock_cooldown_until = Instant::now();

        loop {
            std::thread::sleep(std::time::Duration::from_millis(400));
            let now = Instant::now();

            let settings = if let Ok(s) = ENGINE_SETTINGS.lock() {
                s.clone()
            } else {
                continue;
            };

            let reading = get_live_proximity(settings.tracked_mac.clone());
            let currently_locked = is_workstation_locked();

            // ARMING LOGIC:
            // Respect require_on_wrist setting so Series 9 / candidate devices can also arm when require_on_wrist is disabled.
            if !session_armed {
                let can_arm = if settings.require_on_wrist {
                    reading.is_near && reading.is_confirmed_watch && reading.on_wrist && reading.is_unlocked
                } else {
                    reading.is_near && !reading.is_lost
                };
                if can_arm {
                    session_armed = true;
                    log::info!(
                        "[NATIVE ENGINE] Session ARMED (RSSI: {:.1} dBm, require_on_wrist={}). Active protection online!",
                        reading.rssi,
                        settings.require_on_wrist
                    );
                }
            }

            // EVALUATE AUTO-LOCK:
            // Must be enabled, workstation is currently unlocked, session must be armed,
            // startup grace period (10s) passed, and lock cooldown expired.
            if settings.auto_lock_enabled
                && !currently_locked
                && session_armed
                && now.duration_since(startup_time).as_secs() >= 10
                && now >= lock_cooldown_until
            {
                // What constitutes being "Away"?
                // 1. Explicit Off-Wrist: watch explicitly reported passcode lock, charger, or off-wrist,
                //    or remained idle without any on-wrist beacon beyond the 15s grace window.
                let explicit_off_wrist = settings.require_on_wrist
                    && reading.is_confirmed_watch
                    && (reading.explicitly_off_wrist || !reading.on_wrist)
                    && reading.seconds_since_last_packet <= 6.0;

                // 2. Physical Departure: device is lost or smoothed RSSI is below lock threshold
                let physical_departure = reading.is_lost || reading.rssi <= settings.lock_threshold_dbm as f32;

                if explicit_off_wrist {
                    consecutive_away_ticks += 1;
                    // For explicit off-wrist: require 6 ticks (2.4s) of confirmed off-wrist before locking
                    if consecutive_away_ticks >= 6 {
                        log::warn!("[NATIVE ENGINE] Watch removed from wrist or locked! Locking workstation.");
                        if lock_workstation().is_ok() {
                            consecutive_away_ticks = 0;
                            session_armed = false; // Disarm until put back on wrist
                            lock_cooldown_until = now + std::time::Duration::from_secs(8);
                        }
                    }
                } else if physical_departure {
                    consecutive_away_ticks += 1;
                    // For physical departure: require 12 ticks (4.8s) of continuous departure to filter out RF dips
                    if consecutive_away_ticks >= 12 {
                        log::warn!(
                            "[NATIVE ENGINE] Departure confirmed (RSSI: {:.1} dBm, Lost: {}). Locking workstation.",
                            reading.rssi, reading.is_lost
                        );
                        if lock_workstation().is_ok() {
                            consecutive_away_ticks = 0;
                            lock_cooldown_until = now + std::time::Duration::from_secs(8);
                        }
                    }
                } else {
                    consecutive_away_ticks = 0;
                }
            }

            // EVALUATE AUTO-UNLOCK:
            // Workstation must be locked, auto-unlock enabled, lock cooldown expired.
            if settings.auto_unlock_enabled && currently_locked && now >= lock_cooldown_until {
                let is_near = !reading.is_lost
                    && reading.seconds_since_last_packet < 3.0
                    && reading.rssi >= settings.unlock_threshold_dbm as f32
                    && (!settings.require_on_wrist || (reading.is_confirmed_watch && reading.on_wrist && reading.is_unlocked));

                if is_near {
                    consecutive_near_ticks += 1;
                    // Require 4 consecutive ticks (1.6s) of solid desk signal on wrist
                    if consecutive_near_ticks >= 4 {
                        log::info!(
                            "[NATIVE ENGINE] Auto-Unlock: Watch on wrist at desk ({:.1} dBm). Waking display!",
                            reading.rssi
                        );
                        LockScreenController::wake_and_prompt_logon();
                        consecutive_near_ticks = 0;
                        session_armed = true;
                        lock_cooldown_until = now + std::time::Duration::from_secs(8);
                    }
                } else {
                    consecutive_near_ticks = 0;
                }
            }
        }
    });
}

#[cfg(feature = "credprov-ipc")]
fn start_ipc_server() {
    let ipc = IpcServer::new();
    let _ = ipc.start(|| {
        let settings = if let Ok(s) = ENGINE_SETTINGS.lock() {
            s.clone()
        } else {
            return IpcWatchStatus::default();
        };

        let irk_verified = IRK_RESOLVER
            .lock()
            .ok()
            .map(|r| r.is_some())
            .unwrap_or(false);

        if !settings.auto_unlock_enabled || !irk_verified {
            return IpcWatchStatus {
                irk_verified,
                auto_unlock_enabled: settings.auto_unlock_enabled,
                ..IpcWatchStatus::default()
            };
        }

        let reading = get_live_proximity(settings.tracked_mac.clone());
        let is_ready = !reading.is_lost
            && reading.seconds_since_last_packet < 4.0
            && reading.rssi >= settings.unlock_threshold_dbm as f32
            && (!settings.require_on_wrist || (reading.on_wrist && reading.is_unlocked));

        IpcWatchStatus {
            is_ready,
            smoothed_rssi: Some(reading.rssi as f64),
            is_on_wrist: reading.on_wrist,
            is_locked: !reading.is_unlocked,
            irk_verified,
            auto_unlock_enabled: settings.auto_unlock_enabled,
        }
    });
}

#[tauri::command]
fn open_log_file() {
    if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
        let log_file = PathBuf::from(local_app_data).join("WristKey").join("wristkey.log");
        if log_file.exists() {
            let _ = std::process::Command::new("notepad.exe")
                .arg(log_file)
                .spawn();
        }
    }
}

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

        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&log_file) {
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
    start_background_scanner();
    start_native_proximity_engine();
    #[cfg(feature = "credprov-ipc")]
    start_ipc_server();

    tauri::Builder::default()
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
            use tauri::menu::{Menu, MenuItem};
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
            use tauri::Manager;

            let open_item = MenuItem::with_id(app, "open", "Open WristKey", true, None::<&str>)?;
            let lock_item = MenuItem::with_id(app, "lock", "Lock PC Now", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit WristKey", true, None::<&str>)?;
            let tray_menu = Menu::with_items(app, &[&open_item, &lock_item, &quit_item])?;

            let mut tray_builder = TrayIconBuilder::new()
                .tooltip("WristKey")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_menu_event(|app, event| match event.id.as_ref() {
                    "open" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }
                    "lock" => {
                        let _ = lock_workstation();
                    }
                    "quit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        if let Some(window) = tray.app_handle().get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.unminimize();
                            let _ = window.set_focus();
                        }
                    }
                });

            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            let _tray = tray_builder.build(app)?;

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
            get_discovered_devices,
            get_app_version,
            get_live_proximity,
            is_running_as_admin,
            relaunch_as_admin,
            check_for_updates,
            download_and_install_update,
            query_registry_keys,
            verify_irk,
            save_credentials,
            test_vault,
            clear_credentials,
            test_windows_logon,
            get_system_user,
            test_workstation_lock,
            get_autostart_enabled,
            set_autostart_enabled,
            get_engine_settings,
            update_engine_settings,
            open_log_file,
        ])
        .run(tauri::generate_context!())
        .expect("error while running WristKey application");
}

#[cfg(test)]
mod tests {
    use super::*;

    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn make_entry(
        mac: &str,
        name: &str,
        rssi: i16,
        on_wrist: bool,
        is_unlocked: bool,
        is_confirmed_watch: bool,
        irk_matched: bool,
        age_ms: u64,
    ) -> DeviceEntry {
        DeviceEntry {
            device: DiscoveredDeviceDto {
                mac: mac.to_string(),
                name: name.to_string(),
                rssi,
                on_wrist,
                is_unlocked,
                explicitly_off_wrist: !is_unlocked,
                frame_type: "Nearby Info (0x10)".to_string(),
                action_label: if on_wrist {
                    "Watch On Wrist & Unlocked".to_string()
                } else {
                    "Idle User (Screen Off)".to_string()
                },
                raw_hex: "10051a44112233".to_string(),
                irk_matched,
                is_watch_candidate: true,
                is_confirmed_watch,
                has_continuity_state: true,
                device_type: if is_confirmed_watch {
                    "apple_watch".to_string()
                } else {
                    "apple_candidate".to_string()
                },
                last_seen_ms_ago: age_ms,
            },
            last_seen: Instant::now() - std::time::Duration::from_millis(age_ms),
            last_confirmed_on_wrist: if on_wrist {
                Some(Instant::now() - std::time::Duration::from_millis(age_ms))
            } else {
                None
            },
            has_continuity_state: true,
            smoothed_rssi_f32: rssi as f32,
        }
    }

    #[test]
    fn test_device_filtering_and_multi_watch_visibility() {
        let _guard = TEST_LOCK.lock().unwrap();
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();

            // 1. User's Apple Watch SE on wrist right at desk (-54 dBm)
            lock.insert(
                "AA:BB:CC:DD:EE:01".to_string(),
                make_entry(
                    "AA:BB:CC:DD:EE:01",
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -54,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );

            // 2. Coworker's Apple Watch in office (-75 dBm)
            lock.insert(
                "AA:BB:CC:DD:EE:02".to_string(),
                make_entry(
                    "AA:BB:CC:DD:EE:02",
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -75,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );

            // 3. Out-of-range device (-95 dBm)
            lock.insert(
                "AA:BB:CC:DD:EE:03".to_string(),
                make_entry(
                    "AA:BB:CC:DD:EE:03",
                    "Apple Watch (Lejos)",
                    -95,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );
        }

        let discovered = get_discovered_devices();

        // Both watches in range must be visible (no truncate(1)), sorted by RSSI, out-of-range pruned
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].mac, "AA:BB:CC:DD:EE:01");
        assert_eq!(discovered[1].mac, "AA:BB:CC:DD:EE:02");
        assert!(discovered[0].on_wrist);
        assert!(discovered[0].is_confirmed_watch);
    }

    #[test]
    fn test_series9_candidate_nearby_info_visible() {
        let _guard = TEST_LOCK.lock().unwrap();
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                "AA:BB:CC:DD:EE:11".to_string(),
                make_entry(
                    "AA:BB:CC:DD:EE:11",
                    "Dispositivo Apple (Candidato Apple Watch)",
                    -56,
                    false,
                    true,
                    false,
                    false,
                    0,
                ),
            );
        }

        let discovered = get_discovered_devices();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].mac, "AA:BB:CC:DD:EE:11");
        assert!(!discovered[0].is_confirmed_watch);
        assert_eq!(discovered[0].device_type, "apple_candidate");
    }

    #[test]
    fn test_irk_matched_watch_prioritized_over_closer_foreign_watch() {
        let _guard = TEST_LOCK.lock().unwrap();
        let foreign_mac = "AA:BB:CC:DD:EE:21".to_string();
        let irk_mac = "AA:BB:CC:DD:EE:22".to_string();

        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            // Closer foreign watch (-48 dBm, no IRK)
            lock.insert(
                foreign_mac.clone(),
                make_entry(
                    &foreign_mac,
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -48,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );
            // User's IRK-matched watch (-60 dBm)
            lock.insert(
                irk_mac.clone(),
                make_entry(
                    &irk_mac,
                    "Apple Watch (IRK verificado · En muñeca)",
                    -60,
                    true,
                    true,
                    true,
                    true,
                    0,
                ),
            );
        }

        let discovered = get_discovered_devices();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].mac, irk_mac);
        assert!(discovered[0].irk_matched);

        let reading = get_live_proximity(Some(foreign_mac));
        assert_eq!(reading.current_mac, irk_mac);
        assert!((reading.rssi - (-60.0)).abs() < 0.1);
    }

    #[test]
    fn test_live_proximity_steady_signal_and_distance() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mac = "AA:BB:CC:DD:EE:99".to_string();
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                mac.clone(),
                make_entry(&mac, "Apple Watch (En tu muñeca)", -58, true, true, true, false, 0),
            );
        }

        let reading = get_live_proximity(Some(mac));
        assert_eq!(reading.is_confirmed_watch, true);
        assert!((reading.rssi - (-58.0)).abs() < 0.01);
        assert!((reading.distance_meters - 1.0).abs() < 0.1);
        assert!(reading.is_near);
        assert!(!reading.is_lost);
    }

    #[test]
    fn test_mac_address_rotation_seamless_handoff() {
        let _guard = TEST_LOCK.lock().unwrap();
        let old_mac = "11:22:33:44:55:01".to_string();
        let new_mac = "11:22:33:44:55:02".to_string();

        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            // Old MAC silent for 65s
            lock.insert(
                old_mac.clone(),
                make_entry(
                    &old_mac,
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -55,
                    true,
                    true,
                    true,
                    false,
                    65000,
                ),
            );
            // New rotated MAC advertising on wrist (seen 0.3s ago)
            lock.insert(
                new_mac.clone(),
                make_entry(
                    &new_mac,
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -54,
                    true,
                    true,
                    true,
                    false,
                    300,
                ),
            );
        }

        let reading = get_live_proximity(Some(old_mac));
        assert_eq!(reading.current_mac, new_mac);
        assert_eq!(reading.is_confirmed_watch, true);
        assert!(!reading.is_lost);
        assert!(reading.is_near);
        assert!((reading.rssi - (-54.0)).abs() < 0.1);
    }

    #[test]
    fn test_locked_or_off_wrist_watch_visible_and_reported_off_wrist() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mac = "AA:BB:CC:DD:EE:04".to_string();
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                mac.clone(),
                make_entry(
                    &mac,
                    "Apple Watch (Bloqueado / Fuera de muñeca)",
                    -50,
                    false,
                    false,
                    true,
                    false,
                    0,
                ),
            );
        }

        let discovered = get_discovered_devices();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].mac, mac);
        assert!(!discovered[0].on_wrist);

        let reading = get_live_proximity(Some(mac));
        assert!(!reading.on_wrist);
        assert!(!reading.is_unlocked);
    }

    #[test]
    fn test_watch_active_screen_on_or_interaction_discovered() {
        let _guard = TEST_LOCK.lock().unwrap();
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                "AA:BB:CC:DD:EE:05".to_string(),
                make_entry(
                    "AA:BB:CC:DD:EE:05",
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -52,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );
        }

        let discovered = get_discovered_devices();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].mac, "AA:BB:CC:DD:EE:05");
        assert!(discovered[0].on_wrist);
        assert!(discovered[0].is_confirmed_watch);
    }

    #[test]
    fn test_desk_watch_wins_over_candidate_order() {
        let _guard = TEST_LOCK.lock().unwrap();
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                "AA:BB:CC:DD:EE:07".to_string(),
                make_entry(
                    "AA:BB:CC:DD:EE:07",
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -52,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );
            lock.insert(
                "AA:BB:CC:DD:EE:08".to_string(),
                make_entry(
                    "AA:BB:CC:DD:EE:08",
                    "Dispositivo Apple (Candidato Apple Watch)",
                    -44,
                    false,
                    true,
                    false,
                    false,
                    0,
                ),
            );
        }

        // Confirmed Apple Watch on wrist must sort FIRST even if candidate has higher RSSI
        let discovered = get_discovered_devices();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].mac, "AA:BB:CC:DD:EE:07");
        assert!(discovered[0].is_confirmed_watch);
    }

    #[test]
    fn test_distant_watch_in_adjacent_room_not_hijacked_on_user_departure() {
        let _guard = TEST_LOCK.lock().unwrap();
        let user_mac = "AA:BB:CC:DD:EE:10".to_string();
        let distant_mac = "6A:81:D5:37:B0:8B".to_string();

        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                user_mac.clone(),
                make_entry(
                    &user_mac,
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -58,
                    true,
                    true,
                    true,
                    false,
                    10000,
                ),
            );
            lock.insert(
                distant_mac.clone(),
                make_entry(
                    &distant_mac,
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -81,
                    true,
                    true,
                    true,
                    false,
                    200,
                ),
            );
        }

        let reading = get_live_proximity(Some(user_mac.clone()));
        assert_eq!(reading.current_mac, user_mac);
        assert_ne!(reading.current_mac, distant_mac);
        assert!(reading.rssi < -58.0);
    }

    #[test]
    fn test_iphone_with_screen_on_strictly_rejected_as_apple_watch() {
        use wristkey_core::continuity::AppleContinuityFrame;
        let raw_iphone = vec![0x10, 0x05, 0x17, 0x04, 0xAA, 0xBB, 0xCC];
        let frame = AppleContinuityFrame::parse(&raw_iphone).expect("Must parse");

        assert!(!frame.is_confirmed_apple_watch());
        assert!(!frame.is_on_wrist);
        assert!(!frame.is_on_wrist_and_unlocked);
        assert!(!frame.is_apple_watch());
    }

    #[test]
    fn test_apple_watch_se_hardware_device_class_discovered_and_on_wrist() {
        let _guard = TEST_LOCK.lock().unwrap();
        use wristkey_core::continuity::AppleContinuityFrame;
        let raw_watch = vec![0x10, 0x07, 0x3B, 0x1F, 0x2E, 0xD6, 0xDB, 0x68, 0x28];
        let frame = AppleContinuityFrame::parse(&raw_watch).expect("Must parse Watch SE frame");

        assert!(frame.is_confirmed_apple_watch());
        assert!(frame.is_on_wrist);
        assert!(frame.is_on_wrist_and_unlocked);

        let mac = "68:DF:DA:84:95:A9".to_string();
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                mac.clone(),
                make_entry(
                    &mac,
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -45,
                    frame.is_on_wrist_and_unlocked,
                    !frame.is_locked,
                    frame.is_confirmed_apple_watch(),
                    false,
                    0,
                ),
            );
        }

        let discovered = get_discovered_devices();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].mac, mac);
        assert!(discovered[0].is_confirmed_watch);
        assert!(discovered[0].on_wrist);
        assert_eq!(discovered[0].rssi, -45);
    }

    #[test]
    fn test_watch_on_charger_and_silence_reported_off_wrist() {
        let _guard = TEST_LOCK.lock().unwrap();
        let charger_mac = "73:DD:A6:75:F4:B2".to_string();

        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                charger_mac.clone(),
                make_entry(
                    &charger_mac,
                    "Apple Watch (Bloqueado / Fuera de muñeca / En cargador)",
                    -44,
                    false,
                    false,
                    true,
                    false,
                    100,
                ),
            );
        }

        let reading = get_live_proximity(Some(charger_mac.clone()));
        assert!(!reading.on_wrist);
        assert!(!reading.is_unlocked);
        assert!(reading.device_name.contains("Charging") || reading.device_name.contains("Off wrist"));

        // When a watch goes silent for > 20.0 seconds:
        if let Ok(mut lock) = DEVICES.lock() {
            if let Some(entry) = lock.get_mut(&charger_mac) {
                entry.device.on_wrist = true;
                entry.last_seen = Instant::now() - std::time::Duration::from_millis(21000);
            }
        }

        let reading_silent = get_live_proximity(Some(charger_mac));
        assert!(!reading_silent.on_wrist);
        assert!(!reading_silent.is_unlocked);
        assert!(reading_silent.device_name.contains("No recent signal") || reading_silent.device_name.contains("Off wrist"));
    }

    #[test]
    fn test_live_proximity_uses_calibrated_unlock_threshold() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mac = "AA:BB:CC:DD:EE:55".to_string();

        let prev_thresh = ENGINE_SETTINGS.lock().unwrap().unlock_threshold_dbm;
        ENGINE_SETTINGS.lock().unwrap().unlock_threshold_dbm = -68;

        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                mac.clone(),
                make_entry(
                    &mac,
                    "Apple Watch (En tu muñeca y desbloqueado)",
                    -65,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );
        }

        let reading = get_live_proximity(Some(mac));
        ENGINE_SETTINGS.lock().unwrap().unlock_threshold_dbm = prev_thresh;

        assert!(reading.is_near);
    }

    #[test]
    fn test_resolve_watch_wrist_state_preserves_state_on_handoff_and_idle() {
        use wristkey_core::continuity::AppleContinuityFrame;

        // Handoff (0x0C) frame must preserve prior on-wrist state within the 15s grace window
        let handoff = AppleContinuityFrame::parse(&[0x0C, 0x04, 0x01, 0x02, 0x03, 0x04]).unwrap();
        let (on_wrist, unlocked, explicit_off) =
            resolve_watch_wrist_state(&handoff, false, Some(true), Some(true), false, true);
        assert!(on_wrist);
        assert!(unlocked);
        assert!(!explicit_off);

        // Unlocked Nearby Info Idle (action 0x03, locked=0) must not flicker off-wrist during grace
        let idle = AppleContinuityFrame::parse(&[0x10, 0x05, 0x13, 0x44, 0x11, 0x22, 0x33]).unwrap();
        let (on_wrist_idle, unlocked_idle, explicit_off_idle) =
            resolve_watch_wrist_state(&idle, false, Some(true), Some(true), false, true);
        assert!(on_wrist_idle);
        assert!(unlocked_idle);
        assert!(!explicit_off_idle);

        // Once grace expires (>15s without an on-wrist beacon), Idle/Handoff transitions to off-wrist
        let (on_wrist_expired, unlocked_expired, explicit_off_expired) =
            resolve_watch_wrist_state(&idle, false, Some(true), Some(true), false, false);
        assert!(!on_wrist_expired);
        assert!(unlocked_expired);
        assert!(!explicit_off_expired);

        let (on_wrist_handoff_expired, _, _) =
            resolve_watch_wrist_state(&handoff, false, Some(true), Some(true), false, false);
        assert!(!on_wrist_handoff_expired);

        // Locked Nearby Info (status bit 0x20 set) must immediately mark explicitly off-wrist
        let locked = AppleContinuityFrame::parse(&[0x10, 0x05, 0x13, 0x64, 0x11, 0x22, 0x33]).unwrap();
        let (on_wrist_locked, unlocked_locked, explicit_off_locked) =
            resolve_watch_wrist_state(&locked, false, Some(true), Some(true), false, true);
        assert!(!on_wrist_locked);
        assert!(!unlocked_locked);
        assert!(explicit_off_locked);

        // Magic Switch off-wrist (0x03) must immediately mark explicitly off-wrist
        let magic_off = AppleContinuityFrame::parse(&[0x0B, 0x03, 0x01, 0x02, 0x03]).unwrap();
        let (on_wrist_ms, unlocked_ms, explicit_off_ms) =
            resolve_watch_wrist_state(&magic_off, false, Some(true), Some(true), false, true);
        assert!(!on_wrist_ms);
        assert!(!unlocked_ms);
        assert!(explicit_off_ms);
    }

    #[test]
    fn test_selected_watch_leaving_does_not_hijack_apple_tv_candidate() {
        let _guard = TEST_LOCK.lock().unwrap();
        let old_watch_mac = "AA:BB:CC:DD:EE:01".to_string();
        let apple_tv_mac = "AA:BB:CC:DD:EE:99".to_string();

        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                apple_tv_mac.clone(),
                make_entry(
                    &apple_tv_mac,
                    "Apple Device (Apple Watch candidate)",
                    -48,
                    false,
                    true,
                    false,
                    false,
                    0,
                ),
            );
        }

        let reading = get_live_proximity(Some(old_watch_mac));
        assert!(reading.is_lost);
        assert!(reading.current_mac.is_empty());
    }

    #[test]
    fn test_irk_configured_never_falls_back_to_non_irk_device() {
        let _guard = TEST_LOCK.lock().unwrap();
        let other_watch_mac = "AA:BB:CC:DD:EE:77".to_string();
        let resolver = IrkResolver::from_hex("00112233445566778899aabbccddeeff").unwrap();

        if let Ok(mut r) = IRK_RESOLVER.lock() {
            *r = Some(resolver);
        }
        if let Ok(mut lock) = DEVICES.lock() {
            lock.clear();
            lock.insert(
                other_watch_mac.clone(),
                make_entry(
                    &other_watch_mac,
                    "Apple Watch (On wrist & unlocked)",
                    -45,
                    true,
                    true,
                    true,
                    false,
                    0,
                ),
            );
        }

        let reading = get_live_proximity(None);
        if let Ok(mut r) = IRK_RESOLVER.lock() {
            *r = None;
        }

        assert!(reading.is_lost);
        assert!(reading.current_mac.is_empty());
    }

    #[test]
    fn test_resolve_non_continuity_irk_state_behavior() {
        // 1. IRK watch that has never emitted Continuity telemetry must NOT be falsely marked locked/off-wrist
        let (on_wrist, unlocked, explicit_off) =
            resolve_non_continuity_irk_state(false, None, None, false, false);
        assert!(on_wrist);
        assert!(unlocked);
        assert!(!explicit_off);

        // 2. IRK watch with prior Continuity on-wrist preserves on-wrist when a Scan Response arrives during grace
        let (on_wrist_g, unlocked_g, explicit_off_g) =
            resolve_non_continuity_irk_state(true, Some(true), Some(true), false, true);
        assert!(on_wrist_g);
        assert!(unlocked_g);
        assert!(!explicit_off_g);

        // 3. IRK watch with prior Continuity state expires after grace if no on-wrist Continuity beacons arrive
        let (on_wrist_exp, unlocked_exp, explicit_off_exp) =
            resolve_non_continuity_irk_state(true, Some(true), Some(true), false, false);
        assert!(!on_wrist_exp);
        assert!(unlocked_exp);
        assert!(!explicit_off_exp);

        // 4. IRK watch explicitly marked off-wrist via Continuity stays explicitly off-wrist on Scan Response
        let (on_wrist_off, unlocked_off, explicit_off_off) =
            resolve_non_continuity_irk_state(true, Some(false), Some(false), true, false);
        assert!(!on_wrist_off);
        assert!(!unlocked_off);
        assert!(explicit_off_off);
    }
}

