//! Unified BLE discovery, smoothing, and proximity evaluation engine shared across WristKey.

use crate::continuity::{
    AppleContinuityFrame, ACTION_ACTIVITY_DISABLED, TYPE_FIND_MY, TYPE_MAGIC_SWITCH,
    TYPE_NEARBY_INFO, TYPE_PROXIMITY_PAIRING,
};
use crate::crypto::{format_mac, IrkResolver};
use crate::registry::hex_encode;
use crate::scanner::BleAdvertisementEvent;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

#[derive(Serialize, Clone, Debug)]
pub struct DiscoveredDevice {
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
    pub activity_reporting_disabled: bool,
    pub device_type: String,
    pub last_seen_ms_ago: u64,
}

#[derive(Serialize, Clone, Debug)]
pub struct ProximityReading {
    pub current_mac: String,
    pub device_name: String,
    pub is_confirmed_watch: bool,
    pub irk_matched: bool,
    pub has_continuity_state: bool,
    pub activity_reporting_disabled: bool,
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

#[derive(Clone, Debug)]
pub struct TrackedDeviceEntry {
    pub device: DiscoveredDevice,
    pub last_seen: Instant,
    pub last_confirmed_on_wrist: Option<Instant>,
    pub has_continuity_state: bool,
    pub smoothed_rssi_f32: f32,
}

pub fn compare_watch_priority(a: &DiscoveredDevice, b: &DiscoveredDevice) -> std::cmp::Ordering {
    b.irk_matched
        .cmp(&a.irk_matched)
        .then_with(|| b.is_confirmed_watch.cmp(&a.is_confirmed_watch))
        .then_with(|| b.on_wrist.cmp(&a.on_wrist))
        .then_with(|| b.rssi.cmp(&a.rssi))
}

/// Returns true if an RSSI reading in dBm is physically valid.
///
/// Filters Bluetooth Core Spec sentinel `-127 dBm` (RSSI unavailable, frequently emitted by
/// Intel/Windows BLE drivers) as well as impossible positive or ultra-low readings.
pub fn is_valid_rssi(rssi: i16) -> bool {
    (-110..=0).contains(&rssi)
}

/// Smooths RSSI with a 12 dB outlier clamp and adaptive EMA factor.
pub fn smooth_rssi(prev: Option<f32>, raw: i16) -> f32 {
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

/// Estimates distance in meters from RSSI using the unified log-distance path loss model.
pub fn estimate_distance_meters(rssi_dbm: f32) -> f32 {
    let ratio = (-58.0 - rssi_dbm) / (10.0 * 2.4);
    (10.0_f32).powf(ratio).clamp(0.3, 8.0)
}

pub fn resolve_watch_wrist_state(
    frame: &AppleContinuityFrame,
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

pub fn resolve_non_continuity_irk_state(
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

/// Manages discovered nearby Apple Watch devices and computes live proximity readings.
#[derive(Default)]
pub struct ProximityMonitor {
    pub devices: HashMap<String, TrackedDeviceEntry>,
    logged_skipped: HashSet<(u64, u8)>,
}

impl ProximityMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear_irk_matches(&mut self) {
        for entry in self.devices.values_mut() {
            entry.device.irk_matched = false;
        }
    }

    fn log_skipped_apple_packet(
        logged_skipped: &mut HashSet<(u64, u8)>,
        mac: u64,
        mac_str: &str,
        rssi: i16,
        frame: &AppleContinuityFrame,
    ) {
        if rssi >= -80
            && logged_skipped.len() < 256
            && logged_skipped.insert((mac, frame.message_type))
        {
            log::debug!(
                "BLE Apple skipped [{}]: rssi={} dBm, type=0x{:02X} ({}), action={:?}, dev_class={:?}",
                mac_str,
                rssi,
                frame.message_type,
                frame.message_type_name,
                frame.action_code,
                frame.device_class
            );
        }
    }

    /// Processes an incoming BLE advertisement event against an optional IRK resolver.
    pub fn ingest_event(&mut self, event: &BleAdvertisementEvent, resolver: Option<&IrkResolver>) {
        if !is_valid_rssi(event.rssi) {
            log::debug!(
                "Ignoring BLE advertisement from {} with invalid RSSI sentinel ({} dBm).",
                format_mac(event.mac),
                event.rssi
            );
            return;
        }

        let irk_matched = resolver.is_some_and(|r| r.matches_rpa(event.mac));
        let mac_str = format_mac(event.mac);

        if !irk_matched {
            let Some(ref frame) = event.apple_frame else {
                return;
            };

            if frame.message_type == TYPE_FIND_MY || frame.message_type == TYPE_PROXIMITY_PAIRING {
                Self::log_skipped_apple_packet(
                    &mut self.logged_skipped,
                    event.mac,
                    &mac_str,
                    event.rssi,
                    frame,
                );
                return;
            }

            let was_already_watch = self
                .devices
                .get(&mac_str)
                .is_some_and(|e| e.device.is_confirmed_watch);

            if !frame.is_confirmed_apple_watch()
                && !frame.is_nearby_info_candidate()
                && !was_already_watch
            {
                Self::log_skipped_apple_packet(
                    &mut self.logged_skipped,
                    event.mac,
                    &mac_str,
                    event.rssi,
                    frame,
                );
                return;
            }
        }

        let now = Instant::now();
        let (
            is_new,
            prev_on_wrist,
            prev_unlocked,
            prev_explicitly_off_wrist,
            prev_last_confirmed_on_wrist,
            prev_has_continuity_state,
            prev_activity_disabled,
            prev_frame_type,
            prev_action_label,
            prev_raw_hex,
            was_confirmed,
            prev_rssi,
        ) = if let Some(existing) = self.devices.get(&mac_str) {
            (
                false,
                Some(existing.device.on_wrist),
                Some(existing.device.is_unlocked),
                existing.device.explicitly_off_wrist,
                existing.last_confirmed_on_wrist,
                existing.has_continuity_state,
                existing.device.activity_reporting_disabled,
                Some(existing.device.frame_type.clone()),
                Some(existing.device.action_label.clone()),
                Some(existing.device.raw_hex.clone()),
                existing.device.is_confirmed_watch,
                Some(existing.smoothed_rssi_f32),
            )
        } else {
            (
                true, None, None, false, None, false, false, None, None, None, false, None,
            )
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
            activity_reporting_disabled,
            is_confirmed_watch,
            frame_desc,
            action_label,
            raw_hex,
            device_class,
        ) = if let Some(ref frame) = event.apple_frame {
            let is_state_frame =
                frame.message_type == TYPE_NEARBY_INFO || frame.message_type == TYPE_MAGIC_SWITCH;
            let (on_wrist, is_unlocked, explicitly_off_wrist) = resolve_watch_wrist_state(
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
            let activity_reporting_disabled = frame.action_code == Some(ACTION_ACTIVITY_DISABLED);
            let confirmed = irk_matched || was_confirmed || frame.is_confirmed_apple_watch();
            let frame_desc = format!("{} (0x{:02X})", frame.message_type_name, frame.message_type);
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
                activity_reporting_disabled,
                confirmed,
                frame_desc,
                action_label,
                raw_hex,
                frame.device_class,
            )
        } else {
            let (on_wrist, is_unlocked, explicitly_off_wrist) = resolve_non_continuity_irk_state(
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
                    prev_raw_hex.clone().unwrap_or_default(),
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
            let activity_reporting_disabled = if prev_has_continuity_state {
                prev_activity_disabled
            } else {
                false
            };
            (
                on_wrist,
                is_unlocked,
                explicitly_off_wrist,
                prev_last_confirmed_on_wrist,
                prev_has_continuity_state,
                activity_reporting_disabled,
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
            || (irk_matched && prev_raw_hex.as_deref() != Some(raw_hex.as_str()))
        {
            log::info!(
                "BLE Watch state [{}]: rssi={} dBm, confirmed={}, irk={}, continuity={}, on_wrist={}, unlocked={}, off_wrist={}, frame='{}', action='{}', dev_class={:?}, raw={}",
                mac_str,
                event.rssi,
                is_confirmed_watch,
                irk_matched,
                has_continuity_state,
                on_wrist,
                is_unlocked,
                explicitly_off_wrist,
                frame_desc,
                action_label,
                device_class,
                raw_hex
            );
        }

        let dto = DiscoveredDevice {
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
            activity_reporting_disabled,
            device_type: if is_confirmed_watch {
                "apple_watch".to_string()
            } else {
                "apple_candidate".to_string()
            },
            last_seen_ms_ago: 0,
        };

        self.devices.insert(
            mac_str,
            TrackedDeviceEntry {
                device: dto,
                last_seen: now,
                last_confirmed_on_wrist,
                has_continuity_state,
                smoothed_rssi_f32,
            },
        );
    }

    /// Prunes stale devices and returns up to 10 nearby candidates sorted by priority.
    pub fn discovered_devices(&mut self) -> Vec<DiscoveredDevice> {
        let now = Instant::now();
        self.devices
            .retain(|_, entry| now.duration_since(entry.last_seen).as_secs() < 15);

        let mut results: Vec<DiscoveredDevice> = self
            .devices
            .values()
            .filter(|entry| entry.device.rssi >= -88)
            .map(|entry| {
                let mut dev = entry.device.clone();
                dev.last_seen_ms_ago = now.duration_since(entry.last_seen).as_millis() as u64;
                dev
            })
            .collect();

        results.sort_by(compare_watch_priority);
        results.truncate(10);
        results
    }

    /// Evaluates the live proximity reading for the tracked watch.
    pub fn live_proximity(
        &self,
        selected_mac: Option<&str>,
        unlock_threshold_dbm: f32,
        has_irk_configured: bool,
    ) -> ProximityReading {
        self.live_proximity_with_handoff(
            selected_mac,
            unlock_threshold_dbm,
            has_irk_configured,
            false,
        )
    }

    /// Evaluates the live proximity reading, optionally allowing handoff to a desk-range
    /// candidate MAC when `require_on_wrist` is disabled and the previous MAC rotated.
    pub fn live_proximity_with_handoff(
        &self,
        selected_mac: Option<&str>,
        unlock_threshold_dbm: f32,
        has_irk_configured: bool,
        allow_candidate_handoff: bool,
    ) -> ProximityReading {
        let now = Instant::now();

        let irk_target = self
            .devices
            .values()
            .filter(|e| e.device.irk_matched && e.device.rssi >= -88)
            .max_by(|a, b| a.last_seen.cmp(&b.last_seen));

        let pick_best = || {
            let mut watches: Vec<_> = self
                .devices
                .values()
                .filter(|e| e.device.rssi >= -88)
                .collect();
            watches.sort_by(|a, b| compare_watch_priority(&a.device, &b.device));
            watches.first().copied()
        };

        let pick_fresh_watch_handoff = |old_mac: &str| {
            let confirmed = self
                .devices
                .values()
                .filter(|e| {
                    e.device.mac != old_mac
                        && e.device.is_confirmed_watch
                        && e.device.on_wrist
                        && now.duration_since(e.last_seen).as_secs_f32() < 3.0
                        && e.device.rssi >= -65
                })
                .max_by(|a, b| a.device.rssi.cmp(&b.device.rssi));

            if confirmed.is_some() || !allow_candidate_handoff {
                return confirmed;
            }

            self.devices
                .values()
                .filter(|e| {
                    e.device.mac != old_mac
                        && now.duration_since(e.last_seen).as_secs_f32() < 3.0
                        && e.device.rssi >= -55
                })
                .max_by(|a, b| a.device.rssi.cmp(&b.device.rssi))
        };

        let target = if has_irk_configured || irk_target.is_some() {
            irk_target
        } else if let Some(m) = selected_mac {
            if let Some(entry) = self.devices.get(m) {
                let elapsed = now.duration_since(entry.last_seen).as_secs_f32();
                if elapsed >= 20.0 {
                    Some(pick_fresh_watch_handoff(m).unwrap_or(entry))
                } else {
                    Some(entry)
                }
            } else {
                pick_fresh_watch_handoff(m)
            }
        } else {
            pick_best()
        };

        if let Some(entry) = target {
            let elapsed_secs = now.duration_since(entry.last_seen).as_secs_f32();

            let effective_rssi = if elapsed_secs > 8.0 {
                let fade = (elapsed_secs - 8.0) * 2.0;
                (entry.smoothed_rssi_f32 - fade).max(-88.0)
            } else {
                entry.smoothed_rssi_f32
            };

            let distance_meters = estimate_distance_meters(effective_rssi);
            let is_lost = elapsed_secs > 25.0 || effective_rssi <= -85.0;
            let is_near = effective_rssi >= unlock_threshold_dbm && !is_lost;

            let is_active_on_wrist = entry.device.on_wrist && elapsed_secs <= 20.0;
            let is_active_unlocked = entry.device.is_unlocked && elapsed_secs <= 20.0;

            let (display_name, display_on_wrist, display_unlocked) = if is_lost {
                (
                    "Apple Watch (No signal / Out of range)".to_string(),
                    false,
                    false,
                )
            } else if !entry.device.on_wrist {
                (
                    "Apple Watch (Locked / Off wrist / Charging)".to_string(),
                    false,
                    false,
                )
            } else if elapsed_secs > 20.0 {
                (
                    "Apple Watch (No recent signal / Off wrist)".to_string(),
                    false,
                    false,
                )
            } else {
                (
                    entry.device.name.clone(),
                    is_active_on_wrist,
                    is_active_unlocked,
                )
            };

            let status_text = if is_lost {
                "FAR / NO SIGNAL (Lock zone)".to_string()
            } else if entry.device.irk_matched && !entry.has_continuity_state {
                if is_near {
                    "NEAR (IRK proximity · No wrist telemetry)".to_string()
                } else if effective_rssi <= -76.0 {
                    "MOVING AWAY (IRK proximity)".to_string()
                } else {
                    "MID RANGE (IRK proximity)".to_string()
                }
            } else if !display_on_wrist {
                "OFF WRIST (Lock zone)".to_string()
            } else if is_near {
                "NEAR (At your desk / Unlocked)".to_string()
            } else if effective_rssi <= -76.0 {
                "MOVING AWAY (Approaching lock)".to_string()
            } else {
                "MID RANGE (In room)".to_string()
            };

            return ProximityReading {
                current_mac: entry.device.mac.clone(),
                device_name: display_name,
                is_confirmed_watch: entry.device.is_confirmed_watch,
                irk_matched: entry.device.irk_matched,
                has_continuity_state: entry.has_continuity_state,
                activity_reporting_disabled: entry.device.activity_reporting_disabled,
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

        ProximityReading {
            current_mac: String::new(),
            device_name: "Searching for your Apple Watch...".to_string(),
            is_confirmed_watch: false,
            irk_matched: false,
            has_continuity_state: false,
            activity_reporting_disabled: false,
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_valid_rssi_filters_sentinels() {
        assert!(!is_valid_rssi(-127));
        assert!(!is_valid_rssi(-120));
        assert!(!is_valid_rssi(10));
        assert!(is_valid_rssi(-105));
        assert!(is_valid_rssi(-58));
        assert!(is_valid_rssi(-40));
        assert!(is_valid_rssi(0));
    }

    #[test]
    fn test_ingest_event_ignores_invalid_rssi_sentinel() {
        let irk_hex = "ec0234a357c8ad05341010a60a397d9b";
        let resolver = IrkResolver::from_hex(irk_hex).unwrap();
        // Valid RPA for this IRK: prand 0x708194, hash 0x0dfbaa
        let mac: u64 = 0x7081_940d_fbaa;
        let mac_str = format_mac(mac);

        let mut mon = ProximityMonitor::new();
        let bad_event = BleAdvertisementEvent {
            mac,
            rssi: -127,
            local_name: None,
            apple_frame: None,
            timestamp: Instant::now(),
        };
        mon.ingest_event(&bad_event, Some(&resolver));
        assert!(mon.devices.is_empty());

        let good_event = BleAdvertisementEvent {
            mac,
            rssi: -58,
            local_name: None,
            apple_frame: None,
            timestamp: Instant::now(),
        };
        mon.ingest_event(&good_event, Some(&resolver));
        assert_eq!(mon.devices.get(&mac_str).unwrap().device.rssi, -58);

        // A subsequent -127 sentinel must not pull smoothed RSSI down
        mon.ingest_event(&bad_event, Some(&resolver));
        assert_eq!(mon.devices.get(&mac_str).unwrap().device.rssi, -58);

        // IRK without Continuity reports has_continuity_state == false honestly
        let reading = mon.live_proximity(None, -60.0, true);
        assert!(reading.irk_matched);
        assert!(!reading.has_continuity_state);
        assert!(!reading.activity_reporting_disabled);
        assert!(reading.status_text.contains("No wrist telemetry"));
    }

    #[test]
    fn test_activity_reporting_disabled_flag_set_on_0x01() {
        let irk_hex = "ec0234a357c8ad05341010a60a397d9b";
        let resolver = IrkResolver::from_hex(irk_hex).unwrap();
        let mac: u64 = 0x7081_940d_fbaa;
        let mac_str = format_mac(mac);

        let frame =
            AppleContinuityFrame::parse(&[0x10, 0x06, 0x31, 0x1e, 0x08, 0xfe, 0xf2, 0xf3]).unwrap();
        let mut mon = ProximityMonitor::new();
        mon.ingest_event(
            &BleAdvertisementEvent {
                mac,
                rssi: -52,
                local_name: None,
                apple_frame: Some(frame),
                timestamp: Instant::now(),
            },
            Some(&resolver),
        );

        let dev = &mon.devices.get(&mac_str).unwrap().device;
        assert!(dev.activity_reporting_disabled);

        let reading = mon.live_proximity(None, -60.0, true);
        assert!(reading.irk_matched);
        assert!(reading.has_continuity_state);
        assert!(reading.activity_reporting_disabled);
    }

    #[test]
    fn test_candidate_handoff_only_when_allowed() {
        let frame =
            AppleContinuityFrame::parse(&[0x10, 0x06, 0x17, 0x1e, 0x08, 0x99, 0x25, 0x24]).unwrap();
        let candidate_mac: u64 = 0x41BE_AB98_122B;
        let candidate_mac_str = format_mac(candidate_mac);

        let mut mon = ProximityMonitor::new();
        mon.ingest_event(
            &BleAdvertisementEvent {
                mac: candidate_mac,
                rssi: -45,
                local_name: None,
                apple_frame: Some(frame),
                timestamp: Instant::now(),
            },
            None,
        );

        let strict =
            mon.live_proximity_with_handoff(Some("AA:BB:CC:DD:EE:01"), -58.0, false, false);
        assert!(strict.is_lost);
        assert!(strict.current_mac.is_empty());

        let relaxed =
            mon.live_proximity_with_handoff(Some("AA:BB:CC:DD:EE:01"), -58.0, false, true);
        assert!(!relaxed.is_lost);
        assert_eq!(relaxed.current_mac, candidate_mac_str);
    }
}
