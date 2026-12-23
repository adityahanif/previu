//! Keeps Previu alive after its window closes.
//!
//! Nearly all of the time a file takes to open is WebView2 starting. Hiding the
//! window instead of destroying it means only the first open pays for that; the
//! single-instance plugin forwards every later one to this process. The tray
//! icon is what makes the hidden process visible, and holds its off switch.

use std::time::Duration;

use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Emitter, Manager, WebviewWindow, Window};
use webview2_com::Microsoft::Web::WebView2::Win32::{
    ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
};
use windows_core::Interface;
use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

/// Launch argument for a start without a window, used by the sign-in entry.
pub const BACKGROUND_ARG: &str = "--background";

/// How long the window stays hidden before WebView2 gives memory back. Long
/// enough for the frontend to have let go of the document, and for closing one
/// file to open the next to cost nothing.
const RELEASE_DELAY: Duration = Duration::from_secs(5);

const TRAY_ID: &str = "main";
const APP_KEY: &str = "Software\\Previu";
const KEEP_VALUE: &str = "KeepRunning";
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "Previu";

/// On unless the user turned it off.
fn keep_running() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(APP_KEY)
        .and_then(|key| key.get_value::<u32, _>(KEEP_VALUE))
        .map_or(true, |value| value != 0)
}

fn set_keep_running(on: bool) -> std::io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(APP_KEY)?;
    key.set_value(KEEP_VALUE, &u32::from(on))
}

fn starts_with_windows() -> bool {
    RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey(RUN_KEY)
        .and_then(|key| key.get_value::<String, _>(RUN_VALUE))
        .is_ok()
}

fn set_starts_with_windows(on: bool) -> std::io::Result<()> {
    let (key, _) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_KEY)?;
    if on {
        let exe = std::env::current_exe()?;
        key.set_value(RUN_VALUE, &format!("\"{}\" {BACKGROUND_ARG}", exe.display()))
    } else {
        key.delete_value(RUN_VALUE)
    }
}

/// Runtimes without this setting just keep their memory.
fn set_low_memory(window: &WebviewWindow, low: bool) {
    let level = if low {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
    } else {
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
    };
    let _ = window.with_webview(move |platform| {
        let _ = unsafe {
            platform
                .controller()
                .CoreWebView2()
                .and_then(|core| core.cast::<ICoreWebView2_19>())
                .and_then(|core| core.SetMemoryUsageTargetLevel(level))
        };
    });
}

/// Has WebView2 give back what it can, unless the window is shown again first.
pub fn release_memory_soon(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(RELEASE_DELAY);
        let handle = app.clone();
        // On the main thread, where the window is also shown, so that it cannot
        // appear between the check and the request.
        let _ = app.run_on_main_thread(move || {
            if let Some(window) = handle.get_webview_window("main") {
                if !window.is_visible().unwrap_or(true) {
                    set_low_memory(&window, true);
                }
            }
        });
    });
}

pub fn show_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        set_low_memory(&window, false);
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Hides the window in place of closing it. Returns false when it should close
/// for real, which ends the app.
pub fn hide_instead_of_close(window: &Window) -> bool {
    let app = window.app_handle();
    // Without a tray icon a hidden process would have no way to be quit.
    if !keep_running() || app.tray_by_id(TRAY_ID).is_none() || window.hide().is_err() {
        return false;
    }
    // The frontend lets go of the document, so nothing of it stays in memory.
    let _ = app.emit("previu:hidden", ());
    release_memory_soon(app);
    true
}

pub fn create_tray(app: &App) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, "open", "Open Previu", true, None::<&str>)?;
    let keep = CheckMenuItem::with_id(
        app,
        "keep",
        "Keep running when closed",
        true,
        keep_running(),
        None::<&str>,
    )?;
    let autostart = CheckMenuItem::with_id(
        app,
        "autostart",
        "Start with Windows",
        true,
        starts_with_windows(),
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    let separator = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&open, &keep, &autostart, &separator, &quit])?;

    let mut tray = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Previu")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "open" => show_window(app),
            "keep" => {
                let _ = set_keep_running(!keep_running());
                // Read back, so the tick shows what was actually stored.
                let on = keep_running();
                let _ = keep.set_checked(on);
                let hidden = app
                    .get_webview_window("main")
                    .is_some_and(|window| !window.is_visible().unwrap_or(true));
                if !on && hidden {
                    app.exit(0);
                }
            }
            "autostart" => {
                let _ = set_starts_with_windows(!starts_with_windows());
                let _ = autostart.set_checked(starts_with_windows());
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_window(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}
