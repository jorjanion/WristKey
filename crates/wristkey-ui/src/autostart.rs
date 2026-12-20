use std::path::Path;

#[cfg(windows)]
const RUN_SUBKEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
#[cfg(windows)]
const RUN_VALUE_NAME: &str = "WristKey";

/// Returns whether WristKey is currently registered in `HKCU\...\Run`.
pub fn get_autostart_enabled() -> bool {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::WIN32_ERROR;
        use windows::Win32::System::Registry::{
            RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
        };

        let subkey_w: Vec<u16> = RUN_SUBKEY
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let val_w: Vec<u16> = RUN_VALUE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let mut h_key = HKEY::default();
        let open_res = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_READ,
                &mut h_key,
            )
        };
        if open_res != WIN32_ERROR(0) {
            return false;
        }

        let mut buf_len = 0u32;
        let query_res = unsafe {
            RegQueryValueExW(
                h_key,
                PCWSTR(val_w.as_ptr()),
                None,
                None,
                None,
                Some(&mut buf_len),
            )
        };
        unsafe {
            let _ = RegCloseKey(h_key);
        }
        query_res == WIN32_ERROR(0) && buf_len > 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Registers or removes WristKey in `HKCU\...\Run` using native Win32 Registry APIs.
pub fn set_autostart_enabled(enabled: bool, start_minimized: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, WIN32_ERROR};
        use windows::Win32::System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
            HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        };

        let subkey_w: Vec<u16> = RUN_SUBKEY
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let val_w: Vec<u16> = RUN_VALUE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        if enabled {
            let exe_path = std::env::current_exe().map_err(|e| e.to_string())?;
            let path_str = exe_path.to_string_lossy();
            let run_value = if start_minimized {
                format!("\"{}\" --minimized", path_str)
            } else {
                format!("\"{}\"", path_str)
            };
            let run_w: Vec<u16> = run_value.encode_utf16().chain(std::iter::once(0)).collect();

            let mut h_key = HKEY::default();
            let res = unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey_w.as_ptr()),
                    None,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut h_key,
                    None,
                )
            };
            if res != WIN32_ERROR(0) {
                return Err(format!("Failed to open Run registry key (code {})", res.0));
            }

            let set_res = unsafe {
                RegSetValueExW(
                    h_key,
                    PCWSTR(val_w.as_ptr()),
                    None,
                    REG_SZ,
                    Some(std::slice::from_raw_parts(
                        run_w.as_ptr() as *const u8,
                        run_w.len() * 2,
                    )),
                )
            };
            unsafe {
                let _ = RegCloseKey(h_key);
            }
            if set_res != WIN32_ERROR(0) {
                return Err(format!(
                    "Failed to register WristKey in Windows startup (code {})",
                    set_res.0
                ));
            }
            Ok(())
        } else {
            let mut h_key = HKEY::default();
            let open_res = unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    PCWSTR(subkey_w.as_ptr()),
                    None,
                    KEY_SET_VALUE,
                    &mut h_key,
                )
            };
            if open_res == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            if open_res != WIN32_ERROR(0) {
                return Err(format!(
                    "Failed to open Run registry key (code {})",
                    open_res.0
                ));
            }
            let del_res = unsafe { RegDeleteValueW(h_key, PCWSTR(val_w.as_ptr())) };
            unsafe {
                let _ = RegCloseKey(h_key);
            }
            if del_res != WIN32_ERROR(0) && del_res != ERROR_FILE_NOT_FOUND {
                return Err(format!(
                    "Failed to remove WristKey from Windows startup (code {})",
                    del_res.0
                ));
            }
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (enabled, start_minimized);
        Ok(())
    }
}

/// Relaunches the current executable with UAC elevation using native `ShellExecuteW("runas")`.
pub fn relaunch_as_admin() -> Result<(), String> {
    if wristkey_core::registry::is_elevated() {
        return Ok(());
    }

    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let current_exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let verb_w: Vec<u16> = "runas".encode_utf16().chain(std::iter::once(0)).collect();
        let exe_w: Vec<u16> = current_exe
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let hinst = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(exe_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };

        // ShellExecuteW returns a value > 32 on success
        if (hinst.0 as isize) > 32 {
            std::process::exit(0);
        } else {
            Err("UAC elevation was cancelled or failed.".to_string())
        }
    }

    #[cfg(not(windows))]
    {
        Err("UAC elevation is only supported on Windows.".to_string())
    }
}

/// Opens a file with the user's default Windows handler using native `ShellExecuteW("open")`.
pub fn open_file_in_default_app(path: &Path) {
    #[cfg(windows)]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        if !path.exists() {
            return;
        }
        let verb_w: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let path_w: Vec<u16> = path
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let _ = ShellExecuteW(
                None,
                PCWSTR(verb_w.as_ptr()),
                PCWSTR(path_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}
