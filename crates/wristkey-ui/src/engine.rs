use crate::settings::{ENGINE_SETTINGS, IRK_RESOLVER};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use wristkey_core::lock::{
    is_fullscreen_app_active, is_workstation_locked, lock_workstation, start_session_power_monitor,
    system_resume_count,
};
use wristkey_core::proximity::{DiscoveredDevice, ProximityMonitor, ProximityReading};
use wristkey_core::sas::LockScreenController;
use wristkey_core::scanner::{BleScanner, RecvTimeoutError, ScannerHealth};

#[cfg(feature = "credprov-ipc")]
use wristkey_core::ipc::{IpcServer, IpcWatchStatus};

#[derive(Debug, Clone, Copy, Default)]
pub enum PauseMode {
    #[default]
    Active,
    Until(Instant),
    Indefinite,
}

#[derive(serde::Serialize, Clone, Debug)]
pub struct ProtectionStatusDto {
    pub paused: bool,
    pub remaining_seconds: Option<u64>,
    pub bluetooth_active: bool,
    pub bluetooth_error: Option<String>,
}

pub static MONITOR: LazyLock<Arc<Mutex<ProximityMonitor>>> =
    LazyLock::new(|| Arc::new(Mutex::new(ProximityMonitor::new())));

pub static PAUSE_STATE: LazyLock<Arc<Mutex<PauseMode>>> =
    LazyLock::new(|| Arc::new(Mutex::new(PauseMode::Active)));

pub static SCANNER_HEALTH: LazyLock<Arc<Mutex<ScannerHealth>>> = LazyLock::new(|| {
    Arc::new(Mutex::new(ScannerHealth {
        active: false,
        error: None,
    }))
});

pub fn set_pause_minutes(minutes: Option<u64>) {
    if let Ok(mut guard) = PAUSE_STATE.lock() {
        *guard = match minutes {
            Some(0) => PauseMode::Active,
            Some(mins) => PauseMode::Until(Instant::now() + Duration::from_secs(mins * 60)),
            None => PauseMode::Indefinite,
        };
    }
}

pub fn resume_protection() {
    if let Ok(mut guard) = PAUSE_STATE.lock() {
        *guard = PauseMode::Active;
    }
}

pub fn is_protection_paused() -> (bool, Option<u64>) {
    let Ok(mut guard) = PAUSE_STATE.lock() else {
        return (false, None);
    };
    match *guard {
        PauseMode::Active => (false, None),
        PauseMode::Indefinite => (true, None),
        PauseMode::Until(deadline) => {
            let now = Instant::now();
            if now >= deadline {
                *guard = PauseMode::Active;
                (false, None)
            } else {
                (true, Some(deadline.duration_since(now).as_secs()))
            }
        }
    }
}

pub fn get_protection_status() -> ProtectionStatusDto {
    let (paused, remaining_seconds) = is_protection_paused();
    let health = SCANNER_HEALTH
        .lock()
        .map(|h| h.clone())
        .unwrap_or(ScannerHealth {
            active: false,
            error: Some("Scanner status unavailable".to_string()),
        });
    ProtectionStatusDto {
        paused,
        remaining_seconds,
        bluetooth_active: health.active,
        bluetooth_error: health.error,
    }
}

pub fn discovered_devices() -> Vec<DiscoveredDevice> {
    if let Ok(mut mon) = MONITOR.lock() {
        mon.discovered_devices()
    } else {
        Vec::new()
    }
}

pub fn live_proximity(mac: Option<String>) -> ProximityReading {
    let (unlock_threshold_dbm, require_on_wrist) = ENGINE_SETTINGS
        .lock()
        .map(|s| (s.unlock_threshold_dbm as f32, s.require_on_wrist))
        .unwrap_or((-58.0, true));

    let has_irk_configured = IRK_RESOLVER
        .lock()
        .ok()
        .map(|r| r.is_some())
        .unwrap_or(false);

    if let Ok(mon) = MONITOR.lock() {
        mon.live_proximity_with_handoff(
            mac.as_deref(),
            unlock_threshold_dbm,
            has_irk_configured,
            !require_on_wrist,
        )
    } else {
        ProximityMonitor::new().live_proximity_with_handoff(
            None,
            unlock_threshold_dbm,
            has_irk_configured,
            !require_on_wrist,
        )
    }
}

fn update_scanner_health(active: bool, error: Option<String>) {
    if let Ok(mut guard) = SCANNER_HEALTH.lock() {
        guard.active = active;
        guard.error = error;
    }
}

/// Runs the Windows BLE scanner in the background and automatically recovers
/// after Windows sleep/hibernation or unexpected Bluetooth radio restarts.
pub fn start_background_scanner() {
    start_session_power_monitor();

    std::thread::spawn(|| {
        let mut last_resume_count = system_resume_count();

        loop {
            let mut scanner = BleScanner::new();
            match scanner.start() {
                Ok(rx) => {
                    log::info!("Live WinRT BLE scanner started for UI");
                    update_scanner_health(true, None);

                    loop {
                        match rx.recv_timeout(Duration::from_millis(500)) {
                            Ok(event) => {
                                let resolver =
                                    IRK_RESOLVER.lock().ok().and_then(|guard| guard.clone());
                                if let Ok(mut mon) = MONITOR.lock() {
                                    mon.ingest_event(&event, resolver.as_ref());
                                }
                            }
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => {
                                log::warn!("BLE scanner event channel disconnected; restarting.");
                                break;
                            }
                        }

                        // Restart BLE watcher after Windows wakes from sleep/hibernation
                        let cur_resume = system_resume_count();
                        if cur_resume != last_resume_count {
                            last_resume_count = cur_resume;
                            log::info!(
                                "System resume detected (#{}); restarting WinRT BLE watcher.",
                                cur_resume
                            );
                            scanner.stop();
                            std::thread::sleep(Duration::from_secs(2));
                            break;
                        }

                        // Detect unexpected watcher stop (e.g. Bluetooth toggled off in Windows)
                        if scanner.was_stopped_unexpectedly() {
                            let h = scanner.health();
                            update_scanner_health(false, h.error);
                            scanner.stop();
                            std::thread::sleep(Duration::from_secs(4));
                            break;
                        }
                    }
                }
                Err(e) => {
                    let msg = format!(
                        "Bluetooth LE unavailable ({}). Ensure Bluetooth is turned on in Windows.",
                        e
                    );
                    log::error!("{}", msg);
                    update_scanner_health(false, Some(msg));
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
        }
    });
}

pub fn start_native_proximity_engine() {
    std::thread::spawn(|| {
        log::info!("WristKey Native Proximity Lock/Unlock Engine started");
        let startup_time = Instant::now();
        let mut session_armed = false;
        let mut consecutive_away_ticks: u32 = 0;
        let mut consecutive_near_ticks: u32 = 0;
        let mut lock_cooldown_until = Instant::now();
        let mut last_resume_count = system_resume_count();

        loop {
            std::thread::sleep(Duration::from_millis(400));
            let now = Instant::now();

            // Grace cooldown after system sleep/wake so BLE packets settle before evaluating lock
            let cur_resume = system_resume_count();
            if cur_resume != last_resume_count {
                last_resume_count = cur_resume;
                consecutive_away_ticks = 0;
                consecutive_near_ticks = 0;
                lock_cooldown_until = now + Duration::from_secs(12);
                continue;
            }

            let (paused, _) = is_protection_paused();
            if paused {
                consecutive_away_ticks = 0;
                consecutive_near_ticks = 0;
                continue;
            }

            let settings = if let Ok(s) = ENGINE_SETTINGS.lock() {
                s.clone()
            } else {
                continue;
            };

            let reading = live_proximity(settings.tracked_mac.clone());
            let currently_locked = is_workstation_locked();

            // ARMING LOGIC
            if !session_armed {
                let can_arm = if settings.require_on_wrist {
                    reading.is_near
                        && reading.is_confirmed_watch
                        && reading.on_wrist
                        && reading.is_unlocked
                } else {
                    reading.is_near && !reading.is_lost
                };
                if can_arm {
                    session_armed = true;
                    log::info!(
                        "[NATIVE ENGINE] Session ARMED [{}] (RSSI: {:.1} dBm, irk={}, continuity={}, require_on_wrist={}). Active protection online!",
                        reading.current_mac,
                        reading.rssi,
                        reading.irk_matched,
                        reading.has_continuity_state,
                        settings.require_on_wrist
                    );
                }
            }

            // EVALUATE AUTO-LOCK
            if settings.auto_lock_enabled
                && !currently_locked
                && session_armed
                && now.duration_since(startup_time).as_secs() >= 10
                && now >= lock_cooldown_until
            {
                if settings.skip_lock_in_fullscreen && is_fullscreen_app_active() {
                    consecutive_away_ticks = 0;
                    continue;
                }

                let explicit_off_wrist = settings.require_on_wrist
                    && reading.is_confirmed_watch
                    && reading.has_continuity_state
                    && (reading.explicitly_off_wrist || !reading.on_wrist)
                    && reading.seconds_since_last_packet <= 6.0;

                let physical_departure =
                    reading.is_lost || reading.rssi <= settings.lock_threshold_dbm as f32;

                if explicit_off_wrist {
                    consecutive_away_ticks += 1;
                    if consecutive_away_ticks >= 6 {
                        log::warn!(
                            "[NATIVE ENGINE] Watch [{}] removed from wrist or locked! Locking workstation.",
                            reading.current_mac
                        );
                        if lock_workstation().is_ok() {
                            consecutive_away_ticks = 0;
                            session_armed = false;
                            lock_cooldown_until = now + Duration::from_secs(8);
                        }
                    }
                } else if physical_departure {
                    consecutive_away_ticks += 1;
                    if consecutive_away_ticks >= 12 {
                        log::warn!(
                            "[NATIVE ENGINE] Departure confirmed [{}] (RSSI: {:.1} dBm, Lost: {}, irk={}, continuity={}). Locking workstation.",
                            reading.current_mac,
                            reading.rssi,
                            reading.is_lost,
                            reading.irk_matched,
                            reading.has_continuity_state
                        );
                        if lock_workstation().is_ok() {
                            consecutive_away_ticks = 0;
                            lock_cooldown_until = now + Duration::from_secs(8);
                        }
                    }
                } else {
                    consecutive_away_ticks = 0;
                }
            }

            // EVALUATE AUTO-UNLOCK (wake display & prompt lock screen)
            if settings.auto_unlock_enabled && currently_locked && now >= lock_cooldown_until {
                let is_near = !reading.is_lost
                    && reading.seconds_since_last_packet < 3.0
                    && reading.rssi >= settings.unlock_threshold_dbm as f32
                    && (!settings.require_on_wrist
                        || (reading.is_confirmed_watch && reading.on_wrist && reading.is_unlocked));

                if is_near {
                    consecutive_near_ticks += 1;
                    if consecutive_near_ticks >= 4 {
                        log::info!(
                            "[NATIVE ENGINE] Auto-Unlock: Watch on wrist at desk ({:.1} dBm). Waking display!",
                            reading.rssi
                        );
                        LockScreenController::wake_and_prompt_logon();
                        consecutive_near_ticks = 0;
                        session_armed = true;
                        lock_cooldown_until = now + Duration::from_secs(8);
                    }
                } else {
                    consecutive_near_ticks = 0;
                }
            }
        }
    });
}

#[cfg(feature = "credprov-ipc")]
pub fn start_ipc_server() {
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

        let reading = live_proximity(settings.tracked_mac.clone());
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

#[cfg(test)]
mod tests {
    use super::*;
    use wristkey_core::continuity::AppleContinuityFrame;
    use wristkey_core::crypto::IrkResolver;
    use wristkey_core::proximity::{
        resolve_non_continuity_irk_state, resolve_watch_wrist_state, TrackedDeviceEntry,
    };

    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct EntrySpec<'a> {
        mac: &'a str,
        name: &'a str,
        rssi: i16,
        on_wrist: bool,
        is_unlocked: bool,
        is_confirmed_watch: bool,
        irk_matched: bool,
        age_ms: u64,
    }

    fn make_entry(spec: EntrySpec<'_>) -> TrackedDeviceEntry {
        TrackedDeviceEntry {
            device: DiscoveredDevice {
                mac: spec.mac.to_string(),
                name: spec.name.to_string(),
                rssi: spec.rssi,
                on_wrist: spec.on_wrist,
                is_unlocked: spec.is_unlocked,
                explicitly_off_wrist: !spec.is_unlocked,
                frame_type: "Nearby Info (0x10)".to_string(),
                action_label: if spec.on_wrist {
                    "Watch On Wrist & Unlocked".to_string()
                } else {
                    "Idle User (Screen Off)".to_string()
                },
                raw_hex: "10051a44112233".to_string(),
                irk_matched: spec.irk_matched,
                is_watch_candidate: true,
                is_confirmed_watch: spec.is_confirmed_watch,
                has_continuity_state: true,
                activity_reporting_disabled: false,
                device_type: if spec.is_confirmed_watch {
                    "apple_watch".to_string()
                } else {
                    "apple_candidate".to_string()
                },
                last_seen_ms_ago: spec.age_ms,
            },
            last_seen: Instant::now() - Duration::from_millis(spec.age_ms),
            last_confirmed_on_wrist: if spec.on_wrist {
                Some(Instant::now() - Duration::from_millis(spec.age_ms))
            } else {
                None
            },
            has_continuity_state: true,
            smoothed_rssi_f32: spec.rssi as f32,
        }
    }

    #[test]
    fn test_device_filtering_and_multi_watch_visibility() {
        let _guard = TEST_LOCK.lock().unwrap();
        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                "AA:BB:CC:DD:EE:01".to_string(),
                make_entry(EntrySpec {
                    mac: "AA:BB:CC:DD:EE:01",
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -54,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
            mon.devices.insert(
                "AA:BB:CC:DD:EE:02".to_string(),
                make_entry(EntrySpec {
                    mac: "AA:BB:CC:DD:EE:02",
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -75,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
            mon.devices.insert(
                "AA:BB:CC:DD:EE:03".to_string(),
                make_entry(EntrySpec {
                    mac: "AA:BB:CC:DD:EE:03",
                    name: "Apple Watch (Far)",
                    rssi: -95,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let discovered = discovered_devices();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].mac, "AA:BB:CC:DD:EE:01");
        assert_eq!(discovered[1].mac, "AA:BB:CC:DD:EE:02");
        assert!(discovered[0].on_wrist);
        assert!(discovered[0].is_confirmed_watch);
    }

    #[test]
    fn test_series9_candidate_nearby_info_visible() {
        let _guard = TEST_LOCK.lock().unwrap();
        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                "AA:BB:CC:DD:EE:11".to_string(),
                make_entry(EntrySpec {
                    mac: "AA:BB:CC:DD:EE:11",
                    name: "Apple Device (Unidentified BLE)",
                    rssi: -56,
                    on_wrist: false,
                    is_unlocked: true,
                    is_confirmed_watch: false,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let discovered = discovered_devices();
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

        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                foreign_mac.clone(),
                make_entry(EntrySpec {
                    mac: &foreign_mac,
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -48,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
            mon.devices.insert(
                irk_mac.clone(),
                make_entry(EntrySpec {
                    mac: &irk_mac,
                    name: "Apple Watch (IRK verified · On wrist)",
                    rssi: -60,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: true,
                    age_ms: 0,
                }),
            );
        }

        let discovered = discovered_devices();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].mac, irk_mac);
        assert!(discovered[0].irk_matched);

        let reading = live_proximity(Some(foreign_mac));
        assert_eq!(reading.current_mac, irk_mac);
        assert!((reading.rssi - (-60.0)).abs() < 0.1);
    }

    #[test]
    fn test_live_proximity_steady_signal_and_distance() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mac = "AA:BB:CC:DD:EE:99".to_string();
        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                mac.clone(),
                make_entry(EntrySpec {
                    mac: &mac,
                    name: "Apple Watch (On wrist)",
                    rssi: -58,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let reading = live_proximity(Some(mac));
        assert!(reading.is_confirmed_watch);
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

        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                old_mac.clone(),
                make_entry(EntrySpec {
                    mac: &old_mac,
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -55,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 65000,
                }),
            );
            mon.devices.insert(
                new_mac.clone(),
                make_entry(EntrySpec {
                    mac: &new_mac,
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -54,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 300,
                }),
            );
        }

        let reading = live_proximity(Some(old_mac));
        assert_eq!(reading.current_mac, new_mac);
        assert!(reading.is_confirmed_watch);
        assert!(!reading.is_lost);
        assert!(reading.is_near);
        assert!((reading.rssi - (-54.0)).abs() < 0.1);
    }

    #[test]
    fn test_locked_or_off_wrist_watch_visible_and_reported_off_wrist() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mac = "AA:BB:CC:DD:EE:04".to_string();
        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                mac.clone(),
                make_entry(EntrySpec {
                    mac: &mac,
                    name: "Apple Watch (Locked / Off wrist)",
                    rssi: -50,
                    on_wrist: false,
                    is_unlocked: false,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let discovered = discovered_devices();
        assert_eq!(discovered.len(), 1);
        assert_eq!(discovered[0].mac, mac);
        assert!(!discovered[0].on_wrist);

        let reading = live_proximity(Some(mac));
        assert!(!reading.on_wrist);
        assert!(!reading.is_unlocked);
    }

    #[test]
    fn test_desk_watch_wins_over_candidate_order() {
        let _guard = TEST_LOCK.lock().unwrap();
        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                "AA:BB:CC:DD:EE:07".to_string(),
                make_entry(EntrySpec {
                    mac: "AA:BB:CC:DD:EE:07",
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -52,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
            mon.devices.insert(
                "AA:BB:CC:DD:EE:08".to_string(),
                make_entry(EntrySpec {
                    mac: "AA:BB:CC:DD:EE:08",
                    name: "Apple Device (Unidentified BLE)",
                    rssi: -44,
                    on_wrist: false,
                    is_unlocked: true,
                    is_confirmed_watch: false,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let discovered = discovered_devices();
        assert_eq!(discovered.len(), 2);
        assert_eq!(discovered[0].mac, "AA:BB:CC:DD:EE:07");
        assert!(discovered[0].is_confirmed_watch);
    }

    #[test]
    fn test_distant_watch_in_adjacent_room_not_hijacked_on_user_departure() {
        let _guard = TEST_LOCK.lock().unwrap();
        let user_mac = "AA:BB:CC:DD:EE:10".to_string();
        let distant_mac = "6A:81:D5:37:B0:8B".to_string();

        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                user_mac.clone(),
                make_entry(EntrySpec {
                    mac: &user_mac,
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -58,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 10000,
                }),
            );
            mon.devices.insert(
                distant_mac.clone(),
                make_entry(EntrySpec {
                    mac: &distant_mac,
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -81,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 200,
                }),
            );
        }

        let reading = live_proximity(Some(user_mac.clone()));
        assert_eq!(reading.current_mac, user_mac);
        assert_ne!(reading.current_mac, distant_mac);
        assert!(reading.rssi < -58.0);
    }

    #[test]
    fn test_live_proximity_uses_calibrated_unlock_threshold() {
        let _guard = TEST_LOCK.lock().unwrap();
        let mac = "AA:BB:CC:DD:EE:55".to_string();

        let prev_thresh = ENGINE_SETTINGS.lock().unwrap().unlock_threshold_dbm;
        ENGINE_SETTINGS.lock().unwrap().unlock_threshold_dbm = -68;

        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                mac.clone(),
                make_entry(EntrySpec {
                    mac: &mac,
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -65,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let reading = live_proximity(Some(mac));
        ENGINE_SETTINGS.lock().unwrap().unlock_threshold_dbm = prev_thresh;

        assert!(reading.is_near);
    }

    #[test]
    fn test_selected_watch_leaving_does_not_hijack_apple_tv_candidate() {
        let _guard = TEST_LOCK.lock().unwrap();
        let old_watch_mac = "AA:BB:CC:DD:EE:01".to_string();
        let apple_tv_mac = "AA:BB:CC:DD:EE:99".to_string();

        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                apple_tv_mac.clone(),
                make_entry(EntrySpec {
                    mac: &apple_tv_mac,
                    name: "Apple Device (Unidentified BLE)",
                    rssi: -48,
                    on_wrist: false,
                    is_unlocked: true,
                    is_confirmed_watch: false,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let reading = live_proximity(Some(old_watch_mac));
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
        if let Ok(mut mon) = MONITOR.lock() {
            mon.devices.clear();
            mon.devices.insert(
                other_watch_mac.clone(),
                make_entry(EntrySpec {
                    mac: &other_watch_mac,
                    name: "Apple Watch (On wrist & unlocked)",
                    rssi: -45,
                    on_wrist: true,
                    is_unlocked: true,
                    is_confirmed_watch: true,
                    irk_matched: false,
                    age_ms: 0,
                }),
            );
        }

        let reading = live_proximity(None);
        if let Ok(mut r) = IRK_RESOLVER.lock() {
            *r = None;
        }

        assert!(reading.is_lost);
        assert!(reading.current_mac.is_empty());
    }

    #[test]
    fn test_resolve_watch_wrist_state_and_non_continuity_behavior() {
        let handoff = AppleContinuityFrame::parse(&[0x0C, 0x04, 0x01, 0x02, 0x03, 0x04]).unwrap();
        let (on_wrist, unlocked, explicit_off) =
            resolve_watch_wrist_state(&handoff, false, Some(true), Some(true), false, true);
        assert!(on_wrist && unlocked && !explicit_off);

        let locked =
            AppleContinuityFrame::parse(&[0x10, 0x05, 0x13, 0x64, 0x11, 0x22, 0x33]).unwrap();
        let (on_wrist_l, unlocked_l, explicit_off_l) =
            resolve_watch_wrist_state(&locked, false, Some(true), Some(true), false, true);
        assert!(!on_wrist_l && !unlocked_l && explicit_off_l);

        let (nc_on, nc_un, nc_off) =
            resolve_non_continuity_irk_state(false, None, None, false, false);
        assert!(nc_on && nc_un && !nc_off);

        let (nc_off_on, nc_off_un, nc_off_exp) =
            resolve_non_continuity_irk_state(true, Some(false), Some(false), true, false);
        assert!(!nc_off_on && !nc_off_un && nc_off_exp);
    }

    #[test]
    fn test_pause_and_resume_protection() {
        set_pause_minutes(Some(15));
        let (paused, remaining) = is_protection_paused();
        assert!(paused);
        assert!(remaining.unwrap_or(0) > 0);

        resume_protection();
        let (paused_after, _) = is_protection_paused();
        assert!(!paused_after);
    }
}
