//! State shared between the UI, the tray thread and the status poller.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{Local, Utc};
use eframe::egui;

use agent_common::ipc::{self, Request, Response, Status};
use agent_common::state::Outcome;

use crate::icons::Level;

#[derive(Default)]
pub struct Shared {
    pub status: Option<Status>,
    pub service_error: Option<String>,
    pub hwnd: isize,
    pub ctx: Option<egui::Context>,
    /// Set by the tray menu: open the settings view next time the UI runs.
    pub open_settings: bool,
    /// Transient message to show in the window (e.g. a failed tray command).
    pub flash: Option<String>,
}

pub type SharedRef = Arc<Mutex<Shared>>;

impl Shared {
    pub fn repaint(&self) {
        if let Some(ctx) = &self.ctx {
            ctx.request_repaint();
        }
    }

    /// Overall state for the icon colour, plus a one-line description.
    pub fn level(&self) -> (Level, String) {
        if self.service_error.is_some() {
            return (Level::Inactive, "Service not running".into());
        }
        let Some(st) = &self.status else {
            return (Level::Inactive, "Connecting".into());
        };
        if st.running {
            return (Level::Running, "Backing up".into());
        }
        if !st.configured {
            return (Level::Inactive, "Not set up".into());
        }
        match &st.last_run {
            None => (Level::Warning, "No backups yet".into()),
            Some(r) => match r.outcome {
                Outcome::Failed => (Level::Error, "Last backup failed".into()),
                Outcome::Cancelled => (Level::Warning, "Last backup cancelled".into()),
                Outcome::Warning => (Level::Warning, "Backed up with warnings".into()),
                Outcome::Success => {
                    // Overdue if the next run was due more than an hour ago without a run.
                    let overdue = st.next_run.is_some_and(|n| Utc::now() - n > chrono::Duration::hours(1));
                    if overdue {
                        (Level::Warning, "Backup overdue".into())
                    } else {
                        (Level::Ok, "Protected".into())
                    }
                }
            },
        }
    }

    pub fn tooltip(&self) -> String {
        let (_, line) = self.level();
        let mut tip = format!("PBS Agent: {line}");
        if let Some(pct) = self.status.as_ref().and_then(progress_fraction) {
            tip.push_str(&format!(", {}%", (pct * 100.0).floor() as u32));
        }
        if let Some(st) = &self.status {
            if let Some(r) = &st.last_success {
                tip.push_str(&format!("\nLast backup: {}", crate::timefmt::relative(r.finished.with_timezone(&Local))));
            }
            if let Some(n) = st.next_run {
                tip.push_str(&format!("\nNext backup: {}", crate::timefmt::absolute(n.with_timezone(&Local))));
            }
        }
        // Windows limits tray tooltips to 127 characters.
        tip.chars().take(127).collect()
    }
}

/// Poll the service status in the background.
pub fn spawn_poller(shared: SharedRef) {
    std::thread::Builder::new()
        .name("status-poller".into())
        .spawn(move || {
            loop {
                let result = ipc::call_timeout(&Request::GetStatus, Duration::from_secs(5));
                let running = {
                    let mut s = shared.lock().unwrap();
                    match result {
                        Ok(Response::Status(st)) => {
                            s.status = Some(*st);
                            s.service_error = None;
                        }
                        Ok(Response::Error { message }) => s.service_error = Some(message),
                        Ok(_) => s.service_error = Some("unexpected response".into()),
                        Err(err) => {
                            s.service_error = Some(err.to_string());
                        }
                    }
                    s.repaint();
                    s.status.as_ref().is_some_and(|st| st.running)
                };
                std::thread::sleep(Duration::from_millis(if running { 1000 } else { 4000 }));
            }
        })
        .expect("spawn poller");
}

/// Size of the last successful backup, used to estimate progress of the running one.
pub fn progress_estimate(st: &Status) -> Option<u64> {
    st.last_success.as_ref().map(|r| r.stats.total_bytes).filter(|t| *t > 0)
}

/// Estimated fraction done (0..0.99) of a running backup, if it can be estimated.
pub fn progress_fraction(st: &Status) -> Option<f32> {
    if !st.running {
        return None;
    }
    let done = st.progress.as_ref()?.stats.total_bytes;
    let total = progress_estimate(st)?;
    (done > 0).then(|| (done as f32 / total as f32).min(0.99))
}

/// `--demo`: feed the UI a simulated backup instead of polling the service.
/// `--demo-idle`: the same history, but nothing running (the idle Status page).
/// For UI development only; nothing is backed up.
pub fn spawn_demo(shared: SharedRef, idle: bool) {
    use agent_common::state::{Outcome, Progress, RunRecord, RunStats, Trigger};
    std::thread::Builder::new()
        .name("demo".into())
        .spawn(move || {
            let hours = |h: i64| Utc::now() - chrono::Duration::hours(h);
            let record = |h: i64, mins: i64, outcome, up: u64| {
                let started = hours(h);
                RunRecord {
                    started,
                    finished: started + chrono::Duration::minutes(mins),
                    trigger: Trigger::Scheduled,
                    outcome,
                    message: if outcome == Outcome::Warning {
                        "Completed with 2 warning(s): unable to open C:/Users/matt/Outlook/archive.pst".into()
                    } else {
                        "Backup completed".into()
                    },
                    snapshot: "host/desktop/demo".into(),
                    stats: RunStats { files: 48_211, total_bytes: 61_203_775_488, uploaded_bytes: up, ..Default::default() },
                }
            };
            let history: Vec<RunRecord> = (0..9)
                .map(|i| {
                    let o = if i == 3 { Outcome::Warning } else { Outcome::Success };
                    record(7 + 24 * i, 12 + i % 4, o, 700_000_000 + i as u64 * 90_000_000)
                })
                .collect();
            let files = [
                r"C:\Users\matt\Documents\Projects\pbs-agent\target\release\deps\libh2.rlib",
                r"C:\Users\matt\Pictures\2026\Japan\IMG_4412.HEIC",
                r"C:\Users\matt\AppData\Roaming\Code\User\workspaceStorage\state.vscdb",
                r"C:\Users\matt\Videos\Captures\Proxmox walkthrough.mp4",
                r"C:\Users\matt\Documents\Taxes\2026\receipts.xlsx",
            ];
            let total: u64 = 61_203_775_488;
            let started = Utc::now() - chrono::Duration::seconds(214);
            let mut done: u64 = (total as f64 * 0.37) as u64;
            let mut uploaded: u64 = 412_000_000;
            let mut tick: u64 = 0;
            loop {
                tick += 1;
                // ~140 MiB/s read, with some jitter; a little of it is new data.
                let step = 140 * 1024 * 1024 / 4 + (tick % 7) * 9 * 1024 * 1024;
                done = (done + step).min(total + total / 50);
                uploaded += step / 40;
                let mut st = Status {
                    version: agent_common::VERSION.into(),
                    configured: true,
                    running: true,
                    progress: Some(Progress {
                        started: Some(started),
                        phase: r"Backing up C:\Users".into(),
                        current_archive: "users.pxar.didx".into(),
                        current_path: files[(tick / 6) as usize % files.len()].replace('\\', "/"),
                        stats: RunStats {
                            files: done / 1_270_000,
                            dirs: done / 9_000_000,
                            total_bytes: done,
                            new_bytes: uploaded * 2,
                            uploaded_bytes: uploaded,
                            reused_bytes: done.saturating_sub(uploaded * 2),
                            ..Default::default()
                        },
                    }),
                    last_run: history.first().cloned(),
                    last_success: history.first().cloned(),
                    next_run: Some(Utc::now() + chrono::Duration::hours(14)),
                    schedule: "Daily at 02:00".into(),
                    server: "backups on pbs.lan".into(),
                    history: history.clone(),
                    ..Default::default()
                };
                if idle {
                    st.running = false;
                    st.progress = None;
                }
                {
                    let mut s = shared.lock().unwrap();
                    s.status = Some(st);
                    s.service_error = None;
                    s.repaint();
                }
                std::thread::sleep(Duration::from_millis(250));
            }
        })
        .expect("spawn demo");
}

/// Fire-and-forget IPC command; returns an error message on failure.
pub fn command(req: Request) -> Result<(), String> {
    match ipc::call(&req) {
        Ok(Response::Ok) => Ok(()),
        Ok(Response::Error { message }) | Ok(Response::AccessDenied { message }) => Err(message),
        Ok(_) => Err("unexpected response".into()),
        Err(err) => Err(err.to_string()),
    }
}
