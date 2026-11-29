//! Notification-area icon. Runs on its own thread with its own message pump,
//! so it keeps working while the egui window is hidden.

use std::time::{Duration, Instant};

use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage};

use agent_common::ipc::Request;

use crate::icons::{Level, tray_icon};
use crate::shared::{SharedRef, command};
use crate::winutil;

pub fn spawn(shared: SharedRef) {
    std::thread::Builder::new()
        .name("tray".into())
        .spawn(move || {
            if let Err(err) = run(shared) {
                eprintln!("tray icon failed: {err}");
            }
        })
        .expect("spawn tray thread");
}

fn run(shared: SharedRef) -> anyhow::Result<()> {
    let open = MenuItem::new("Open PBS Agent", true, None);
    let backup_now = MenuItem::new("Back up now", true, None);
    let cancel = MenuItem::new("Cancel backup", false, None);
    let settings = MenuItem::new("Settings…", true, None);
    let quit = MenuItem::new("Exit tray icon", true, None);
    let menu = Menu::new();
    menu.append_items(&[
        &open,
        &PredefinedMenuItem::separator(),
        &backup_now,
        &cancel,
        &PredefinedMenuItem::separator(),
        &settings,
        &PredefinedMenuItem::separator(),
        &quit,
    ])?;

    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("PBS Agent")
        .with_icon(tray_icon(Level::Inactive))
        .build()?;

    let mut current_level = Level::Inactive;
    let mut current_tip = String::new();
    let mut last_refresh = Instant::now() - Duration::from_secs(10);

    loop {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        while let Ok(ev) = TrayIconEvent::receiver().try_recv() {
            match ev {
                TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
                | TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => show_window(&shared, false),
                _ => {}
            }
        }

        while let Ok(ev) = MenuEvent::receiver().try_recv() {
            if ev.id == open.id() {
                show_window(&shared, false);
            } else if ev.id == settings.id() {
                show_window(&shared, true);
            } else if ev.id == backup_now.id() {
                if let Err(e) = command(Request::RunNow) {
                    notify_error(&shared, &e);
                }
            } else if ev.id == cancel.id() {
                let _ = command(Request::Cancel);
            } else if ev.id == quit.id() {
                drop(tray);
                std::process::exit(0);
            }
        }

        if last_refresh.elapsed() >= Duration::from_millis(1000) {
            last_refresh = Instant::now();
            let (level, tip, running) = {
                let s = shared.lock().unwrap();
                let (level, _) = s.level();
                (level, s.tooltip(), s.status.as_ref().is_some_and(|st| st.running))
            };
            if level != current_level {
                let _ = tray.set_icon(Some(tray_icon(level)));
                current_level = level;
            }
            if tip != current_tip {
                let _ = tray.set_tooltip(Some(&tip));
                current_tip = tip;
            }
            cancel.set_enabled(running);
            backup_now.set_enabled(!running);
        }

        std::thread::sleep(Duration::from_millis(30));
    }
}

fn show_window(shared: &SharedRef, settings: bool) {
    let hwnd = {
        let mut s = shared.lock().unwrap();
        if settings {
            s.open_settings = true;
        }
        s.repaint();
        s.hwnd
    };
    show_unlocked(hwnd);
}

fn notify_error(shared: &SharedRef, msg: &str) {
    let hwnd = {
        let mut s = shared.lock().unwrap();
        s.flash = Some(msg.to_string());
        s.repaint();
        s.hwnd
    };
    show_unlocked(hwnd);
}

/// Show the egui window from this (tray) thread. Never call this while holding
/// the `Shared` lock: `ShowWindow` on another thread's window is a synchronous
/// SendMessage, the UI thread repaints inside it (eframe paints on resize), and
/// `App::logic` then waits for the lock: a deadlock that froze the whole app.
fn show_unlocked(hwnd: isize) {
    winutil::show(hwnd);
}
