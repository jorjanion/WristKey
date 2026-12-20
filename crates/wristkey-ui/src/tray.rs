use crate::engine;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, Manager};
use wristkey_core::lock::lock_workstation;

pub fn setup_tray(app: &mut App) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open", "Open WristKey", true, None::<&str>)?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let pause_15_item = MenuItem::with_id(app, "pause_15", "Pause 15 minutes", true, None::<&str>)?;
    let pause_60_item = MenuItem::with_id(app, "pause_60", "Pause 1 hour", true, None::<&str>)?;
    let pause_indef_item = MenuItem::with_id(
        app,
        "pause_indef",
        "Pause until resumed",
        true,
        None::<&str>,
    )?;
    let resume_item = MenuItem::with_id(app, "resume", "Resume Protection", true, None::<&str>)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let lock_item = MenuItem::with_id(app, "lock", "Lock PC Now", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit WristKey", true, None::<&str>)?;

    let tray_menu = Menu::with_items(
        app,
        &[
            &open_item,
            &sep1,
            &pause_15_item,
            &pause_60_item,
            &pause_indef_item,
            &resume_item,
            &sep2,
            &lock_item,
            &quit_item,
        ],
    )?;

    let mut tray_builder = TrayIconBuilder::new()
        .tooltip("WristKey")
        .menu(&tray_menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "pause_15" => {
                engine::set_pause_minutes(Some(15));
                log::info!("[TRAY] Protection paused for 15 minutes.");
            }
            "pause_60" => {
                engine::set_pause_minutes(Some(60));
                log::info!("[TRAY] Protection paused for 1 hour.");
            }
            "pause_indef" => {
                engine::set_pause_minutes(None);
                log::info!("[TRAY] Protection paused until manually resumed.");
            }
            "resume" => {
                engine::resume_protection();
                log::info!("[TRAY] Protection resumed.");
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
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        tray_builder = tray_builder.icon(icon.clone());
    }
    let _tray = tray_builder.build(app)?;
    Ok(())
}

pub fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}
