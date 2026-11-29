//! PBS Agent tray application.
//!
//! * no arguments: show the status window and the tray icon
//! * `--background`: start hidden in the tray (used at logon)
//! * `--settings`: settings-only window (legacy; saving now elevates via `--apply-config`)
//! * `--apply-config <file> [--dev-pipe]`: elevated, windowless helper used by "Save changes"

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
    // Elevated, windowless helper started by "Save changes" (see elevate.rs).
    if let Some(i) = args.iter().position(|a| a == "--apply-config") {
        let dev_pipe = args.iter().any(|a| a == "--dev-pipe");
        let code = args.get(i + 1).map(|p| elevate::run_apply(p, dev_pipe)).unwrap_or(2);
        std::process::exit(code);
    }
    let background = args.iter().any(|a| a == "--background");
    let settings_only = args.iter().any(|a| a == "--settings");
    // Development aids: `--demo` simulates a running backup (`--demo-idle`: an idle one), `--page <name>`
    // opens a given screen (main, server, folders, schedule, history, logs).
    let demo_idle = args.iter().any(|a| a == "--demo-idle");
    let demo = demo_idle || args.iter().any(|a| a == "--demo");
    let page = args.iter().position(|a| a == "--page").and_then(|i| args.get(i + 1)).cloned();

    if !settings_only && !demo && !winutil::acquire_single_instance() {
        winutil::activate_existing();
        return Ok(());
    }

    let shared = Arc::new(Mutex::new(Shared::default()));
    if demo {
        shared::spawn_demo(shared.clone(), demo_idle);
    } else {
        shared::spawn_poller(shared.clone());
    }
    if !settings_only {
        tray::spawn(shared.clone());
    }

    let title = if settings_only { "PBS Agent settings" } else { winutil::WINDOW_TITLE };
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
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, shared, settings_only, page.as_deref(), background)))),
    )
}
