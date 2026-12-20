use log::{error, info, warn};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Once;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum LockError {
    #[error("Windows API LockWorkStation failed")]
    LockFailed,
    #[error("LockWorkStation is not supported on this operating system")]
    UnsupportedPlatform,
}

static MONITOR_STARTED: Once = Once::new();
static WTS_MONITOR_ACTIVE: AtomicBool = AtomicBool::new(false);
static WTS_SESSION_LOCKED: AtomicBool = AtomicBool::new(false);
static SYSTEM_RESUME_COUNT: AtomicU64 = AtomicU64::new(0);

/// Locks the current interactive Windows desktop session immediately.
///
/// Calls the native `user32!LockWorkStation()` API.
pub fn lock_workstation() -> Result<(), LockError> {
    #[cfg(windows)]
    {
        use windows::Win32::System::Shutdown::LockWorkStation;

        info!("Triggering Windows workstation lock (LockWorkStation)...");
        let result = unsafe { LockWorkStation() };
        if result.is_ok() {
            info!("Workstation locked successfully.");
            Ok(())
        } else {
            let err = std::io::Error::last_os_error();
            error!("LockWorkStation returned error: {}", err);
            Err(LockError::LockFailed)
        }
    }

    #[cfg(not(windows))]
    {
        info!("[MOCK] Workstation lock triggered (simulated non-windows platform).");
        Ok(())
    }
}

/// Detects whether the current Windows desktop is locked.
///
/// When `start_session_power_monitor()` is active, this uses exact `WM_WTSSESSION_CHANGE`
/// (`WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`) state, avoiding UAC Secure Desktop false positives.
/// Otherwise it falls back to `OpenInputDesktop`.
pub fn is_workstation_locked() -> bool {
    if WTS_MONITOR_ACTIVE.load(Ordering::SeqCst) {
        return WTS_SESSION_LOCKED.load(Ordering::SeqCst);
    }

    #[cfg(windows)]
    {
        use windows::Win32::System::StationsAndDesktops::{
            CloseDesktop, OpenInputDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
        };

        const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;

        unsafe {
            match OpenInputDesktop(
                DESKTOP_CONTROL_FLAGS(0),
                false,
                DESKTOP_ACCESS_FLAGS(DESKTOP_SWITCHDESKTOP),
            ) {
                Ok(h_desktop) => {
                    let _ = CloseDesktop(h_desktop);
                    false
                }
                Err(_) => true,
            }
        }
    }

    #[cfg(not(windows))]
    {
        false
    }
}

/// Returns how many times Windows has resumed from sleep or hibernation since startup.
pub fn system_resume_count() -> u64 {
    SYSTEM_RESUME_COUNT.load(Ordering::SeqCst)
}

/// Returns true if a fullscreen application (video, game, or presentation) is currently active.
pub fn is_fullscreen_app_active() -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::UI::Shell::{
            SHQueryUserNotificationState, QUNS_BUSY, QUNS_PRESENTATION_MODE,
            QUNS_RUNNING_D3D_FULL_SCREEN,
        };

        match unsafe { SHQueryUserNotificationState() } {
            Ok(state) => {
                state == QUNS_BUSY
                    || state == QUNS_RUNNING_D3D_FULL_SCREEN
                    || state == QUNS_PRESENTATION_MODE
            }
            Err(_) => false,
        }
    }

    #[cfg(not(windows))]
    {
        false
    }
}

/// Starts a background message-only Win32 window listening for:
/// - `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`) for exact lock state
/// - `WM_POWERBROADCAST` (`PBT_APMRESUMEAUTOMATIC` / `PBT_APMRESUMESUSPEND`) to detect system wake
pub fn start_session_power_monitor() {
    MONITOR_STARTED.call_once(|| {
        #[cfg(windows)]
        {
            std::thread::spawn(|| {
                run_windows_session_monitor();
            });
        }
    });
}

#[cfg(windows)]
fn run_windows_session_monitor() {
    use windows::core::w;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::RemoteDesktop::{
        WTSRegisterSessionNotification, WTSUnRegisterSessionNotification, NOTIFY_FOR_THIS_SESSION,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, RegisterClassW,
        TranslateMessage, HWND_MESSAGE, MSG, PBT_APMRESUMEAUTOMATIC, PBT_APMRESUMESUSPEND,
        WM_POWERBROADCAST, WM_WTSSESSION_CHANGE, WNDCLASSW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK,
    };

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_WTSSESSION_CHANGE => {
                let event = wparam.0 as u32;
                if event == WTS_SESSION_LOCK {
                    WTS_SESSION_LOCKED.store(true, Ordering::SeqCst);
                    info!("[SESSION] Windows session locked (WTS_SESSION_LOCK).");
                } else if event == WTS_SESSION_UNLOCK {
                    WTS_SESSION_LOCKED.store(false, Ordering::SeqCst);
                    info!("[SESSION] Windows session unlocked (WTS_SESSION_UNLOCK).");
                }
                LRESULT(0)
            }
            WM_POWERBROADCAST => {
                let event = wparam.0 as u32;
                if event == PBT_APMRESUMEAUTOMATIC || event == PBT_APMRESUMESUSPEND {
                    let count = SYSTEM_RESUME_COUNT.fetch_add(1, Ordering::SeqCst) + 1;
                    info!(
                        "[POWER] Windows resumed from sleep/hibernation (resume #{}).",
                        count
                    );
                }
                LRESULT(1)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    unsafe {
        let h_instance = match GetModuleHandleW(None) {
            Ok(h) => h,
            Err(e) => {
                warn!("Session/power monitor failed GetModuleHandleW: {}", e);
                return;
            }
        };

        let class_name = w!("WristKeySessionPowerMonitorClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wnd_proc),
            hInstance: h_instance.into(),
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            Default::default(),
            class_name,
            w!("WristKeySessionMonitor"),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(h_instance.into()),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                warn!("Session/power monitor failed CreateWindowExW: {}", e);
                return;
            }
        };

        if WTSRegisterSessionNotification(hwnd, NOTIFY_FOR_THIS_SESSION).is_ok() {
            WTS_MONITOR_ACTIVE.store(true, Ordering::SeqCst);
            info!("Windows WTS session & power event monitor active.");
        } else {
            warn!("WTSRegisterSessionNotification failed; falling back to OpenInputDesktop.");
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = WTSUnRegisterSessionNotification(hwnd);
        WTS_MONITOR_ACTIVE.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_workstation_locked_callable() {
        // Must be callable without crashing or panicking
        let _ = is_workstation_locked();
    }

    #[test]
    fn test_is_fullscreen_app_active_callable() {
        let _ = is_fullscreen_app_active();
    }
}
