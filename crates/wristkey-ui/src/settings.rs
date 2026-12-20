use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex};
use wristkey_core::crypto::IrkResolver;
use wristkey_core::dpapi::IrkVault;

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
    #[serde(default)]
    pub skip_lock_in_fullscreen: bool,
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
            skip_lock_in_fullscreen: false,
        }
    }
}

pub static ENGINE_SETTINGS: LazyLock<Arc<Mutex<EngineSettings>>> =
    LazyLock::new(|| Arc::new(Mutex::new(load_settings())));

pub static IRK_RESOLVER: LazyLock<Arc<Mutex<Option<IrkResolver>>>> = LazyLock::new(|| {
    let initial = ENGINE_SETTINGS.lock().ok().and_then(|s| {
        s.target_irk_hex
            .as_deref()
            .and_then(|h| IrkResolver::from_hex(h).ok())
    });
    Arc::new(Mutex::new(initial))
});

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

pub fn load_settings() -> EngineSettings {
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

pub fn save_settings(settings: &EngineSettings) {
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

pub fn sync_autostart_path_if_enabled() {
    if crate::autostart::get_autostart_enabled() {
        let start_minimized = ENGINE_SETTINGS
            .lock()
            .ok()
            .map(|s| s.start_minimized)
            .unwrap_or(false);
        let _ = crate::autostart::set_autostart_enabled(true, start_minimized);
    }
}
