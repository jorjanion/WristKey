use crate::continuity::{
    AppleContinuityFrame, APPLE_COMPANY_ID, TYPE_MAGIC_SWITCH, TYPE_NEARBY_INFO,
};
pub use crossbeam_channel::RecvTimeoutError;
use crossbeam_channel::{unbounded, Receiver, Sender};
use log::{debug, error, info, warn};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum ScannerError {
    #[error("Failed to initialize Windows Bluetooth watcher: {0}")]
    WinRtError(String),
    #[error("Scanner is already running")]
    AlreadyRunning,
    #[error("Platform not supported for BLE scanning")]
    UnsupportedPlatform,
}

/// Live health state of the Windows Bluetooth LE scanner.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ScannerHealth {
    pub active: bool,
    pub error: Option<String>,
}

/// An advertisement packet received from Bluetooth Low Energy.
#[derive(Debug, Clone)]
pub struct BleAdvertisementEvent {
    /// 48-bit Bluetooth MAC address.
    pub mac: u64,
    /// Received Signal Strength Indicator in dBm.
    pub rssi: i16,
    /// Advertised BLE local name if present.
    pub local_name: Option<String>,
    /// Parsed Apple Continuity data if present (Company ID 0x004C).
    pub apple_frame: Option<AppleContinuityFrame>,
    /// Instant when the packet was captured.
    pub timestamp: Instant,
}

fn section_priority(frame: &AppleContinuityFrame) -> u8 {
    if frame.is_confirmed_apple_watch() && frame.is_on_wrist_and_unlocked {
        4
    } else if frame.is_confirmed_apple_watch() {
        3
    } else if frame.message_type == TYPE_NEARBY_INFO || frame.message_type == TYPE_MAGIC_SWITCH {
        2
    } else {
        1
    }
}

/// Background BLE Scanner using Windows WinRT APIs.
pub struct BleScanner {
    event_sender: Option<Sender<BleAdvertisementEvent>>,
    #[cfg(windows)]
    watcher: Option<windows::Devices::Bluetooth::Advertisement::BluetoothLEAdvertisementWatcher>,
    is_running: bool,
    watcher_stopped: Arc<AtomicBool>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl Default for BleScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl BleScanner {
    pub fn new() -> Self {
        Self {
            event_sender: None,
            #[cfg(windows)]
            watcher: None,
            is_running: false,
            watcher_stopped: Arc::new(AtomicBool::new(false)),
            last_error: Arc::new(Mutex::new(None)),
        }
    }

    /// Starts scanning for BLE advertisements in active mode.
    /// Returns a crossbeam Receiver channel that emits events.
    pub fn start(&mut self) -> Result<Receiver<BleAdvertisementEvent>, ScannerError> {
        if self.is_running {
            return Err(ScannerError::AlreadyRunning);
        }

        self.watcher_stopped.store(false, Ordering::SeqCst);
        if let Ok(mut err) = self.last_error.lock() {
            *err = None;
        }

        let (sender, receiver) = unbounded::<BleAdvertisementEvent>();
        self.event_sender = Some(sender.clone());

        #[cfg(windows)]
        {
            use windows::Devices::Bluetooth::Advertisement::*;
            use windows::Foundation::TypedEventHandler;
            use windows::Storage::Streams::DataReader;

            let watcher = BluetoothLEAdvertisementWatcher::new()
                .map_err(|e| ScannerError::WinRtError(e.to_string()))?;

            // Active scanning prompts peripherals for scan response packets (more metadata)
            watcher
                .SetScanningMode(BluetoothLEScanningMode::Active)
                .map_err(|e| ScannerError::WinRtError(e.to_string()))?;

            let tx = sender;
            watcher
                .Received(&TypedEventHandler::new(
                    move |_sender,
                          args: windows::core::Ref<BluetoothLEAdvertisementReceivedEventArgs>| {
                        if let Some(args) = args.as_ref() {
                            let mac = args.BluetoothAddress().unwrap_or(0);
                            let Ok(rssi) = args.RawSignalStrengthInDBm() else {
                                return Ok(());
                            };
                            // Filter Bluetooth Core Spec sentinel (-127 = RSSI unavailable) and invalid readings
                            if !crate::proximity::is_valid_rssi(rssi) {
                                return Ok(());
                            }

                            let mut local_name: Option<String> = None;
                            let mut apple_frame: Option<AppleContinuityFrame> = None;

                            if let Ok(ad) = args.Advertisement() {
                                if let Ok(name) = ad.LocalName() {
                                    let s = name.to_string();
                                    if !s.is_empty() {
                                        local_name = Some(s);
                                    }
                                }
                                if let Ok(sections) = ad.ManufacturerData() {
                                    let count = sections.Size().unwrap_or(0);
                                    for i in 0..count {
                                        if let Ok(section) = sections.GetAt(i) {
                                            if let Ok(company_id) = section.CompanyId() {
                                                if company_id == APPLE_COMPANY_ID {
                                                    if let Ok(buffer) = section.Data() {
                                                        if let Ok(reader) =
                                                            DataReader::FromBuffer(&buffer)
                                                        {
                                                            let len =
                                                                buffer.Length().unwrap_or(0)
                                                                    as usize;
                                                            let mut raw = vec![0u8; len];
                                                            if reader.ReadBytes(&mut raw).is_ok() {
                                                                if let Some(parsed) =
                                                                    AppleContinuityFrame::parse(
                                                                        &raw,
                                                                    )
                                                                {
                                                                    debug!(
                                                                        "Apple BLE {:012X} [RSSI: {}] type=0x{:02X} action={:?} dev_class={:?} raw={:02X?}",
                                                                        mac,
                                                                        rssi,
                                                                        parsed.message_type,
                                                                        parsed.action_code,
                                                                        parsed.device_class,
                                                                        raw
                                                                    );
                                                                    let replace = apple_frame
                                                                        .as_ref()
                                                                        .is_none_or(|current| {
                                                                            section_priority(
                                                                                &parsed,
                                                                            ) > section_priority(
                                                                                current,
                                                                            )
                                                                        });
                                                                    if replace {
                                                                        apple_frame = Some(parsed);
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }

                            let event = BleAdvertisementEvent {
                                mac,
                                rssi,
                                local_name,
                                apple_frame,
                                timestamp: Instant::now(),
                            };

                            let _ = tx.send(event);
                        }
                        Ok(())
                    },
                ))
                .map_err(|e| ScannerError::WinRtError(e.to_string()))?;

            let stopped_flag = self.watcher_stopped.clone();
            let err_store = self.last_error.clone();
            let _ = watcher.Stopped(&TypedEventHandler::new(
                move |_sender,
                      args: windows::core::Ref<BluetoothLEAdvertisementWatcherStoppedEventArgs>| {
                    stopped_flag.store(true, Ordering::SeqCst);
                    let msg = args
                        .as_ref()
                        .and_then(|a| a.Error().ok())
                        .map(|e| format!("Bluetooth LE scanner stopped ({:?}). Check that Bluetooth is enabled in Windows.", e))
                        .unwrap_or_else(|| "Bluetooth LE scanner stopped.".to_string());
                    warn!("{}", msg);
                    if let Ok(mut guard) = err_store.lock() {
                        *guard = Some(msg);
                    }
                    Ok(())
                },
            ));

            watcher
                .Start()
                .map_err(|e| ScannerError::WinRtError(e.to_string()))?;

            info!("Windows BLE AdvertisementWatcher started (Active Scanning mode).");
            self.watcher = Some(watcher);
            self.is_running = true;
        }

        #[cfg(not(windows))]
        {
            info!("[MOCK] BleScanner started on non-windows platform.");
            self.is_running = true;
        }

        Ok(receiver)
    }

    /// Stops the Bluetooth scanner.
    pub fn stop(&mut self) {
        if !self.is_running {
            return;
        }

        #[cfg(windows)]
        {
            if let Some(watcher) = self.watcher.take() {
                if let Err(e) = watcher.Stop() {
                    error!("Error stopping BluetoothLEAdvertisementWatcher: {}", e);
                } else {
                    info!("BluetoothLEAdvertisementWatcher stopped.");
                }
            }
        }

        self.event_sender = None;
        self.is_running = false;
    }

    pub fn is_running(&self) -> bool {
        self.is_running && !self.watcher_stopped.load(Ordering::SeqCst)
    }

    pub fn was_stopped_unexpectedly(&self) -> bool {
        self.watcher_stopped.load(Ordering::SeqCst)
    }

    pub fn health(&self) -> ScannerHealth {
        let error = self.last_error.lock().ok().and_then(|g| g.clone());
        ScannerHealth {
            active: self.is_running(),
            error,
        }
    }
}

impl Drop for BleScanner {
    fn drop(&mut self) {
        self.stop();
    }
}
