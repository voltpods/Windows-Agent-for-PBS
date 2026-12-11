//! PBS Agent tray application.
//!
//! * no arguments: show the status window and the tray icon
//! * `--background`: start hidden in the tray (used at logon)
//! * `--settings`: settings-only window (legacy)
//! * `--approve <pid> <file> [--dev-pipe]`: elevated, windowless helper that
//!   approves a window for settings and restore after a UAC prompt (see elevate.rs)

#![windows_subsystem = "windows"]

mod app;
mod chrome;
mod elevate;
mod icons;
mod shared;
mod theme;
mod timefmt;
mod tray;
mod winutil;

use std::sync::{Arc, Mutex};

use eframe::egui;

use crate::shared::Shared;

fn main() -> eframe::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Elevated, windowless helper started for administrator approval (see elevate.rs).
    if let Some(i) = args.iter().position(|a| a == "--approve") {
        let dev_pipe = args.iter().any(|a| a == "--dev-pipe");
        let code = match (args.get(i + 1), args.get(i + 2)) {
            (Some(pid), Some(file)) => elevate::run_approve(pid, file, dev_pipe),
            _ => 2,
        };
        std::process::exit(code);
    }
    let background = args.iter().any(|a| a == "--background");
    let settings_only = args.iter().any(|a| a == "--settings");
    // Development aids: `--demo` simulates a running backup (`--demo-idle`: an idle one), `--page <name>`
    // opens a given screen (main, server, folders, schedule, history, logs).
    let demo_idle = args.iter().any(|a| a == "--demo-idle");
    let demo = demo_idle || args.iter().any(|a| a == "--demo");
    let page = args.iter().position(|a| a == "--page").and_then(|i| args.get(i + 1)).cloned();
    // A window of its own: no tray icon, no single-instance check, exits on close.
    let standalone = settings_only;

    if !standalone && !demo && !winutil::acquire_single_instance() {
        winutil::activate_existing();
        return Ok(());
    }

    let shared = Arc::new(Mutex::new(Shared::default()));
    if demo {
        shared::spawn_demo(shared.clone(), demo_idle);
    } else {
        shared::spawn_poller(shared.clone());
    }
    if !standalone {
        tray::spawn(shared.clone());
    }

    // Not WINDOW_TITLE: `activate_existing` finds the main window by its title.
    let title = if settings_only {
        "PBS Agent settings"
    } else {
        winutil::WINDOW_TITLE
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            // Sizes before chrome.rs gives the caption strip to the client area,
            // which then grows by the caption height (about 31 px at 100%).
            .with_inner_size([820.0, 470.0])
            .with_min_inner_size([780.0, 440.0])
            .with_visible(!background)
            .with_icon(icons::window_icon()),
        ..Default::default()
    };
    eframe::run_native(
        title,
        options,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, shared, standalone, page.as_deref(), background)))),
    )
}
