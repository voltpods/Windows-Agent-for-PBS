//! The egui window: status view and settings, in a compact landscape layout.
//!
//! Visual language (see theme.rs): borderless tonal surfaces on dark charcoal,
//! one semibold headline per screen, Proxmox orange only for actions,
//! the running state and focus. Nothing scrolls at page level; only the log
//! viewer and a long folder list scroll inside their own panel.

use std::sync::{Arc, Mutex};

use chrono::Local;
use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Sense, vec2};

use agent_common::config::{Config, Source};
use agent_common::ipc::{self, Request, Response, Status};
use agent_common::schedule::{ScheduleKind, WEEKDAYS};
use agent_common::state::{Outcome, RunRecord, Trigger};
use agent_common::util::format_bytes;

use crate::icons::Level;
use crate::shared::{SharedRef, command};
use crate::theme::{self, MUTED, ORANGE, TEXT, faint, heading, muted};
use crate::timefmt::{absolute, human_duration, relative, thousands};
use crate::winutil;

const HISTORY_SLOTS: usize = 14;
const SIDEBAR_W: f32 = 150.0;

// ---------------------------------------------------------------- helpers

/// Result slot for work done on a background thread.
struct Pending<T>(Arc<Mutex<Option<T>>>);

impl<T: Send + 'static> Pending<T> {
    fn spawn(ctx: &egui::Context, f: impl FnOnce() -> T + Send + 'static) -> Self {
        let slot = Arc::new(Mutex::new(None));
        let (s, ctx) = (slot.clone(), ctx.clone());
        std::thread::spawn(move || {
            let v = f();
            *s.lock().unwrap() = Some(v);
            ctx.request_repaint();
        });
        Pending(slot)
    }

    fn take(&self) -> Option<T> {
        self.0.lock().unwrap().take()
    }
}

fn level_color(level: Level) -> Color32 {
    match level {
        Level::Ok => theme::GREEN,
        Level::Warning => theme::AMBER,
        Level::Error => theme::RED,
        Level::Running => theme::ORANGE,
        Level::Inactive => theme::FAINT,
    }
}

fn outcome_color(o: Outcome) -> Color32 {
    match o {
        Outcome::Success => theme::GREEN,
        Outcome::Warning | Outcome::Cancelled => theme::AMBER,
        Outcome::Failed => theme::RED,
    }
}

fn outcome_text(o: Outcome) -> &'static str {
    match o {
        Outcome::Success => "Completed",
        Outcome::Warning => "Completed with warnings",
        Outcome::Failed => "Failed",
        Outcome::Cancelled => "Cancelled",
    }
}

fn trigger_text(t: Trigger) -> &'static str {
    match t {
        Trigger::Manual => "Manual",
        Trigger::Scheduled => "Scheduled",
        Trigger::CatchUp => "Catch-up",
    }
}

// ---------------------------------------------------------------- settings state

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Connection,
    Backup,
    Schedule,
    History,
    Logs,
}

impl Tab {
    const ALL: [(Tab, &'static str); 5] = [
        (Tab::Connection, "Server"),
        (Tab::Backup, "Folders"),
        (Tab::Schedule, "Schedule"),
        (Tab::History, "History"),
        (Tab::Logs, "Logs"),
    ];

    fn title(self) -> &'static str {
        Tab::ALL.iter().find(|(t, _)| *t == self).map(|(_, n)| *n).unwrap_or("")
    }

    fn is_config(self) -> bool {
        !matches!(self, Tab::History | Tab::Logs)
    }
}

struct SettingsState {
    tab: Tab,
    config: Config,
    original: Config,
    can_edit: bool,
    new_secret: String,
    exclude_text: String,
    datastores: Vec<String>,
    test: Option<Pending<Response>>,
    test_msg: Option<(bool, String)>,
    fingerprint: Option<Pending<Response>>,
    fp_msg: Option<String>,
    save_msg: Option<(bool, String)>,
    /// An elevated save waiting for UAC approval / the helper.
    saving: Option<Pending<Result<(), String>>>,
    logs: Vec<String>,
    logs_loaded: bool,
}

impl SettingsState {
    fn load(tab: Tab) -> Result<Self, String> {
        match ipc::call(&Request::GetConfig) {
            Ok(Response::Config { config, can_edit }) => Ok(Self {
                tab,
                exclude_text: config.backup.exclude.join("\n"),
                original: config.clone(),
                config,
                can_edit,
                new_secret: String::new(),
                datastores: Vec::new(),
                test: None,
                test_msg: None,
                fingerprint: None,
                fp_msg: None,
                save_msg: None,
                saving: None,
                logs: Vec::new(),
                logs_loaded: false,
            }),
            Ok(Response::Error { message }) => Err(message),
            Ok(_) => Err("Unexpected response from the service.".into()),
            Err(err) => Err(err.to_string()),
        }
    }

    fn edited_config(&self) -> Config {
        let mut c = self.config.clone();
        c.backup.exclude = self
            .exclude_text
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        c.backup.sources.retain(|s| !s.path.trim().is_empty());
        c
    }

    fn dirty(&self) -> bool {
        self.edited_config() != self.original || !self.new_secret.is_empty()
    }
}

// ---------------------------------------------------------------- app

enum View {
    Main,
    Settings,
}

pub struct App {
    shared: SharedRef,
    view: View,
    settings: Option<SettingsState>,
    settings_error: Option<String>,
    /// Elevated instance started only to edit settings: closing it exits.
    settings_only: bool,
    action_msg: Option<String>,
    /// Recent (seconds, bytes processed) samples of the running backup, for speed and ETA.
    samples: std::collections::VecDeque<(f64, u64)>,
}

/// Live figures derived from progress samples.
#[derive(Clone, Copy, Default)]
struct Live {
    /// Estimated fraction done, based on the size of the last backup.
    fraction: Option<f32>,
    /// Bytes per second read over the last few seconds.
    rate: Option<f64>,
    /// Seconds left at the current rate.
    eta: Option<i64>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, shared: SharedRef, settings_only: bool, page: Option<&str>) -> Self {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let hwnd = match cc.window_handle().map(|h| h.as_raw()) {
            Ok(RawWindowHandle::Win32(h)) => h.hwnd.get(),
            _ => 0,
        };
        {
            let mut s = shared.lock().unwrap();
            s.hwnd = hwnd;
            s.ctx = Some(cc.egui_ctx.clone());
        }
        theme::apply(&cc.egui_ctx);
        let mut app = Self {
            shared,
            view: View::Main,
            settings: None,
            settings_error: None,
            settings_only,
            action_msg: None,
            samples: Default::default(),
        };
        let page_tab = page.and_then(|p| match p {
            "server" => Some(Tab::Connection),
            "folders" => Some(Tab::Backup),
            "schedule" => Some(Tab::Schedule),
            "history" => Some(Tab::History),
            "logs" => Some(Tab::Logs),
            _ => None,
        });
        if let Some(tab) = page_tab {
            app.open_settings(tab);
        } else if settings_only {
            app.open_settings(Tab::Connection);
        }
        app
    }

    /// Record progress and derive speed / time left.
    fn update_live(&mut self, now: f64) -> Live {
        let status = self.shared.lock().unwrap().status.clone();
        let Some(st) = status.filter(|s| s.running) else {
            self.samples.clear();
            return Live::default();
        };
        let done = st.progress.as_ref().map(|p| p.stats.total_bytes).unwrap_or(0);
        if self.samples.back().is_none_or(|(_, b)| *b != done) {
            self.samples.push_back((now, done));
        }
        while self.samples.len() > 2 && now - self.samples.front().unwrap().0 > 8.0 {
            self.samples.pop_front();
        }
        let rate = match (self.samples.front(), self.samples.back()) {
            (Some((t0, b0)), Some((t1, b1))) if t1 - t0 >= 1.5 && b1 > b0 => Some((b1 - b0) as f64 / (t1 - t0)),
            _ => None,
        };
        let eta = match (rate, crate::shared::progress_estimate(&st)) {
            (Some(r), Some(total)) if total > done => Some(((total - done) as f64 / r) as i64),
            _ => None,
        };
        Live { fraction: crate::shared::progress_fraction(&st), rate, eta }
    }

    fn open_settings(&mut self, tab: Tab) {
        match SettingsState::load(tab) {
            Ok(s) => {
                self.settings = Some(s);
                self.settings_error = None;
            }
            Err(e) => {
                self.settings = None;
                self.settings_error = Some(e);
            }
        }
        self.view = View::Settings;
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Closing the window hides it to the tray (except for the elevated settings instance).
        if ctx.input(|i| i.viewport().close_requested()) && !self.settings_only {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            let hwnd = self.shared.lock().unwrap().hwnd;
            winutil::hide(hwnd);
            self.view = View::Main;
            self.settings = None;
        }
        let open_settings = std::mem::take(&mut self.shared.lock().unwrap().open_settings);
        if open_settings {
            self.open_settings(Tab::Connection);
        }
        if let Some(msg) = self.shared.lock().unwrap().flash.take() {
            self.action_msg = Some(msg);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::GROUND).inner_margin(Margin::symmetric(22, 18)))
            .show(ui, |ui| match self.view {
                View::Main => self.main_view(ui),
                View::Settings => self.settings_view(ui, &ctx),
            });
        let running = self.shared.lock().unwrap().status.as_ref().is_some_and(|s| s.running);
        if running {
            // Keeps the pulse and the elapsed time moving between status updates.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

// ---------------------------------------------------------------- main view

#[derive(Default)]
struct MainActions {
    open_settings: bool,
    open_history: bool,
    run_now: bool,
    cancel: bool,
    dismiss: bool,
}

impl App {
    fn main_view(&mut self, ui: &mut egui::Ui) {
        let (status, service_error, level, level_text) = {
            let s = self.shared.lock().unwrap();
            let (level, text) = s.level();
            (s.status.clone(), s.service_error.clone(), level, text)
        };
        let mut act = MainActions::default();
        let now = ui.input(|i| i.time);
        let live = self.update_live(now);

        // Top bar: state on the left, settings on the right.
        ui.horizontal(|ui| {
            if level == Level::Running {
                theme::pulse_dot(ui, level_color(level), now);
            } else {
                theme::dot(ui, level_color(level));
            }
            ui.label(RichText::new(&level_text).family(theme::semibold()).color(level_color(level)));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if status.is_some() && service_error.is_none() && theme::text_button(ui, "Settings").clicked() {
                    act.open_settings = true;
                }
            });
        });
        ui.add_space(14.0);

        if service_error.is_some() {
            ui.label(heading("The backup service isn't running", 22.0));
            ui.add_space(4.0);
            ui.label(muted(
                "Backups run in the PBS Agent Windows service. Reinstall PBS Agent, or start the \
                 PBSAgent service from Services.",
            ));
            return;
        }
        let Some(st) = status else {
            ui.spinner();
            return;
        };

        let action_msg = self.action_msg.clone();
        let left_w = ((ui.available_width() - 28.0) * 0.52).floor();
        theme::columns2(
            ui,
            left_w,
            28.0,
            |ui| {
                if let Some(msg) = &action_msg {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(msg).color(theme::AMBER));
                        act.dismiss = theme::text_button(ui, "Dismiss").clicked();
                    });
                    ui.add_space(6.0);
                }
                if !st.configured && !st.running {
                    setup_hero(ui, &st);
                    return;
                } else if st.running {
                    running_hero(ui, &st, live);
                } else {
                    idle_hero(ui, &st);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.label(faint("Recent backups, newest on the right"));
                    ui.add_space(-2.0);
                    act.open_history = history_strip(ui, &st.history, st.running, now);
                });
            },
            |ui| {
                if st.configured || st.running {
                    details(ui, &st);
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    let w = ui.available_width();
                    if st.running {
                        act.cancel = theme::secondary_button(ui, "Cancel backup", true, w).clicked();
                    } else if !st.configured {
                        act.open_settings = theme::primary_button(ui, "Set up backups", true, w).clicked();
                    } else {
                        act.run_now = theme::primary_button(ui, "Back up now", true, w).clicked();
                    }
                });
            },
        );

        if act.dismiss {
            self.action_msg = None;
        }
        if act.run_now {
            if let Err(e) = command(Request::RunNow) {
                self.action_msg = Some(e);
            }
        }
        if act.cancel {
            if let Err(e) = command(Request::Cancel) {
                self.action_msg = Some(e);
            }
        }
        if act.open_history {
            self.open_settings(Tab::History);
        } else if act.open_settings {
            self.open_settings(Tab::Connection);
        }
    }
}

fn setup_hero(ui: &mut egui::Ui, st: &Status) {
    ui.label(heading("Connect to your backup server", 24.0));
    ui.add_space(4.0);
    ui.add(
        egui::Label::new(muted(
            "Add your Proxmox Backup Server, an API token and the folders to protect. \
             Backups then run on schedule in the background.",
        ))
        .wrap(),
    );
    if let Some(e) = &st.config_error {
        ui.add_space(4.0);
        ui.label(faint(format!("Missing: {e}")));
    }
}

fn idle_hero(ui: &mut egui::Ui, st: &Status) {
    ui.label(muted("Last backup"));
    match &st.last_run {
        None => {
            ui.label(heading("Never", 30.0));
            ui.label(muted("Run the first backup now, or wait for the schedule."));
        }
        Some(r) => {
            let finished = r.finished.with_timezone(&Local);
            ui.label(heading(relative(finished), 30.0));
            let took = human_duration((r.finished - r.started).num_seconds());
            ui.label(muted(format!("{}, took {took}", absolute(finished))));
            if r.outcome != Outcome::Success {
                ui.add_space(2.0);
                ui.add(egui::Label::new(RichText::new(&r.message).color(outcome_color(r.outcome))).wrap());
                if r.outcome == Outcome::Failed {
                    if let Some(ok) = &st.last_success {
                        ui.label(faint(format!("Last successful backup {}", relative(ok.finished.with_timezone(&Local)))));
                    }
                }
            }
        }
    }
}

fn running_hero(ui: &mut egui::Ui, st: &Status, live: Live) {
    let p = st.progress.clone().unwrap_or_default();
    // What is happening right now ("Backing up C:\Users", "Creating VSS snapshot", ...).
    // The status line already says "Backing up", so name the folder being read instead.
    let phase = match p.phase.strip_prefix("Backing up ") {
        Some(folder) => format!("Reading {folder}"),
        None if p.phase.is_empty() => "Starting".into(),
        None => p.phase.clone(),
    };
    ui.label(muted(phase));

    let estimate = crate::shared::progress_estimate(st);
    match live.fraction {
        Some(f) => {
            ui.horizontal(|ui| {
                ui.label(heading(format!("{}%", (f * 100.0).floor() as u32), 30.0));
                ui.label(muted(format!(
                    "{} of about {}",
                    format_bytes(p.stats.total_bytes),
                    format_bytes(estimate.unwrap_or(0))
                )));
            });
        }
        None => {
            ui.label(heading(format_bytes(p.stats.total_bytes), 30.0));
        }
    }
    ui.add_space(4.0);
    theme::progress(ui, live.fraction);
    ui.add_space(2.0);

    // Time left on the left, current speed on the right.
    ui.horizontal(|ui| {
        let left = match live.eta {
            Some(s) if s < 60 => "Less than a minute left".to_string(),
            Some(s) => format!("About {} left", human_duration(s)),
            None if estimate.is_some_and(|t| p.stats.total_bytes > t) => "Larger than the last backup".into(),
            None => "Estimating time left".into(),
        };
        ui.label(RichText::new(left).color(TEXT));
        if let Some(r) = live.rate {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(muted(format!("{}/s", format_bytes(r as u64))));
            });
        }
    });

    if !p.current_path.is_empty() {
        ui.add_space(2.0);
        // Show the tail of long paths: the file name matters most.
        let path = elide_start(&p.current_path, 64);
        ui.add(egui::Label::new(faint(path)).truncate());
    }
}

/// Shorten from the left so the file name stays visible.
fn elide_start(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max {
        s.to_string()
    } else {
        let tail: String = s.chars().skip(n - (max - 1)).collect();
        format!("…{tail}")
    }
}

/// Recent runs as coloured blocks, oldest left. A running backup occupies the
/// newest slot as a pulsing orange block. Returns true when a run is clicked.
fn history_strip(ui: &mut egui::Ui, history: &[RunRecord], running: bool, now: f64) -> bool {
    let finished_slots = if running { HISTORY_SLOTS - 1 } else { HISTORY_SLOTS };
    let runs: Vec<&RunRecord> = history.iter().take(finished_slots).collect();
    let gap = 4.0;
    let w = ((ui.available_width() - gap * (HISTORY_SLOTS as f32 - 1.0)) / HISTORY_SLOTS as f32).max(6.0);
    let mut clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for i in (0..finished_slots).rev() {
            let (rect, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::click());
            match runs.get(i) {
                Some(r) => {
                    let mut c = outcome_color(r.outcome);
                    if resp.hovered() {
                        c = c.gamma_multiply(1.25);
                    }
                    ui.painter().rect_filled(rect, CornerRadius::same(3), c);
                    let tip = format!(
                        "{}\n{}\n{} uploaded, took {}",
                        absolute(r.started.with_timezone(&Local)),
                        outcome_text(r.outcome),
                        format_bytes(r.stats.uploaded_bytes),
                        human_duration((r.finished - r.started).num_seconds())
                    );
                    let resp = resp.on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand);
                    clicked |= resp.clicked();
                }
                None => {
                    ui.painter().rect_filled(rect, CornerRadius::same(3), theme::SURFACE);
                }
            }
        }
        if running {
            let (rect, _) = ui.allocate_exact_size(vec2(w, 20.0), Sense::hover());
            ui.painter().rect_filled(rect, CornerRadius::same(3), ORANGE.gamma_multiply(theme::pulse(now)));
        }
    });
    clicked
}

fn details(ui: &mut egui::Ui, st: &Status) {
    theme::panel(ui, |ui| {
        if st.running {
            let p = st.progress.clone().unwrap_or_default();
            if let Some(s) = p.started {
                let local = s.with_timezone(&Local);
                theme::row(ui, "Started", format!("{}, {}", local.format("%H:%M"), relative(local)));
            }
            theme::row(ui, "Files read", RichText::new(thousands(p.stats.files)).color(TEXT));
            theme::row(ui, "Changed data", format_bytes(p.stats.new_bytes));
            theme::row(ui, "Uploaded", format!("{} compressed", format_bytes(p.stats.uploaded_bytes)));
            theme::row(ui, "Unchanged", format!("{} reused", format_bytes(p.stats.reused_bytes)));
        } else {
            let next = match st.next_run {
                Some(n) => absolute(n.with_timezone(&Local)),
                None => "Not scheduled".into(),
            };
            theme::row(ui, "Next backup", RichText::new(next).color(TEXT));
            theme::row(ui, "Schedule", st.schedule.as_str());
        }
        if !st.server.is_empty() {
            theme::row(ui, "Server", st.server.as_str());
        }
        if !st.running {
            if let Some(r) = &st.last_success {
                theme::row(
                    ui,
                    "Last upload",
                    format!("{} of {}", format_bytes(r.stats.uploaded_bytes), format_bytes(r.stats.total_bytes)),
                );
                theme::row(ui, "Files", thousands(r.stats.files));
            }
        }
    });
}

// ---------------------------------------------------------------- settings view

impl App {
    fn settings_view(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let settings_only = self.settings_only;
        let mut back = false;
        let mut retry = false;
        let tab = self.settings.as_ref().map(|s| s.tab).unwrap_or(Tab::Connection);
        let mut picked = None;
        let has_settings = self.settings.is_some();
        let shared = &self.shared;
        let settings = &mut self.settings;
        let settings_error = &self.settings_error;
        let hwnd = self.shared.lock().unwrap().hwnd;

        theme::columns2(
            ui,
            SIDEBAR_W,
            24.0,
            |ui| {
                if !settings_only {
                    back = theme::text_button(ui, "‹  Status").clicked();
                }
                ui.add_space(10.0);
                if has_settings {
                    for (t, name) in Tab::ALL {
                        if theme::nav_item(ui, name, tab == t).clicked() {
                            picked = Some(t);
                        }
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.label(faint(format!("PBS Agent {}", agent_common::VERSION)));
                });
            },
            |ui| {
                let Some(s) = settings.as_mut() else {
                    ui.label(heading("Settings", 20.0));
                    ui.add_space(8.0);
                    ui.label(RichText::new(settings_error.clone().unwrap_or_default()).color(theme::RED));
                    ui.add_space(8.0);
                    retry = theme::secondary_button(ui, "Try again", true, 0.0).clicked();
                    return;
                };

                ui.label(heading(tab.title(), 20.0));
                ui.add_space(10.0);

                if tab.is_config() {
                    // The form gets the space above a fixed-height footer (34 px buttons + gap).
                    let form_h = ui.available_height() - 48.0;
                    ui.allocate_ui_with_layout(
                        vec2(ui.available_width(), form_h),
                        egui::Layout::top_down(egui::Align::Min),
                        |ui| {
                            ui.set_min_height(form_h);
                            // Always editable; saving asks for UAC approval when needed.
                            // Locked only while a save is waiting for that approval.
                            ui.add_enabled_ui(s.saving.is_none(), |ui| match tab {
                                Tab::Connection => connection_tab(ui, ctx, s),
                                Tab::Backup => backup_tab(ui, s),
                                Tab::Schedule => schedule_tab(ui, s),
                                _ => {}
                            });
                        },
                    );
                    footer(ui, ctx, s, hwnd);
                } else if tab == Tab::Logs {
                    logs_tab(ui, s);
                } else {
                    history_tab(ui, shared);
                }
            },
        );

        if let (Some(t), Some(s)) = (picked, self.settings.as_mut()) {
            s.tab = t;
            ctx.request_repaint();
        }
        if back {
            self.view = View::Main;
            self.settings = None;
        } else if retry {
            self.open_settings(Tab::Connection);
        }
    }
}

fn footer(ui: &mut egui::Ui, ctx: &egui::Context, s: &mut SettingsState, hwnd: isize) {
    // Collect the result of an elevated save.
    if let Some(res) = s.saving.as_ref().and_then(|p| p.take()) {
        s.saving = None;
        s.save_msg = Some(match res {
            Ok(()) => {
                mark_saved(s);
                (true, "Saved".into())
            }
            Err(e) => (false, e),
        });
    }

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let dirty = s.dirty();
        if s.saving.is_some() {
            ui.spinner();
            ui.label(muted("Waiting for administrator approval"));
        } else if let Some((ok, msg)) = &s.save_msg {
            ui.add(egui::Label::new(RichText::new(msg).color(if *ok { theme::GREEN } else { theme::RED })).truncate())
                .on_hover_text(msg);
        } else if dirty && !s.can_edit {
            ui.label(faint("Saving asks for administrator approval"));
        } else if dirty {
            ui.label(faint("Unsaved changes"));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let idle = s.saving.is_none();
            if theme::primary_button(ui, "Save changes", dirty && idle, 130.0).clicked() {
                save(ctx, s, hwnd);
            }
            if theme::secondary_button(ui, "Discard", dirty && idle, 0.0).clicked() {
                s.config = s.original.clone();
                s.exclude_text = s.config.backup.exclude.join("\n");
                s.new_secret.clear();
                s.save_msg = None;
            }
        });
    });
}

/// The edits are now the stored configuration.
fn mark_saved(s: &mut SettingsState) {
    s.original = s.edited_config();
    s.config = s.original.clone();
    if !s.new_secret.is_empty() {
        s.config.server.secret_enc = "<stored>".into();
        s.original.server.secret_enc = "<stored>".into();
    }
    s.new_secret.clear();
}

fn save(ctx: &egui::Context, s: &mut SettingsState, hwnd: isize) {
    let req = Request::SetConfig {
        config: s.edited_config(),
        new_secret: (!s.new_secret.trim().is_empty()).then(|| s.new_secret.trim().to_string()),
    };
    s.save_msg = None;
    if !s.can_edit {
        // Not elevated: an elevated helper (UAC prompt) applies the change.
        s.saving = Some(Pending::spawn(ctx, move || crate::elevate::apply_elevated(&req, hwnd)));
        return;
    }
    s.save_msg = Some(match ipc::call(&req) {
        Ok(Response::Ok) => {
            mark_saved(s);
            (true, "Saved".into())
        }
        Ok(Response::Error { message }) | Ok(Response::AccessDenied { message }) => (false, message),
        Ok(_) => (false, "Unexpected response from the service.".into()),
        Err(e) => (false, e.to_string()),
    });
}

/// Field label above its input.
fn field(ui: &mut egui::Ui, label: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.label(muted(label));
    ui.add_space(-2.0);
    add(ui);
    ui.add_space(4.0);
}

fn subhead(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).family(theme::semibold()).color(TEXT));
}

fn connection_tab(ui: &mut egui::Ui, ctx: &egui::Context, s: &mut SettingsState) {
    // Collect finished background results.
    if let Some(r) = s.test.as_ref().and_then(|p| p.take()) {
        s.test = None;
        s.test_msg = Some(match r {
            Response::TestResult { ok, message, datastores } => {
                s.datastores = datastores;
                (ok, message)
            }
            Response::Error { message } => (false, message),
            _ => (false, "Unexpected response from the service.".into()),
        });
    }
    if let Some(r) = s.fingerprint.as_ref().and_then(|p| p.take()) {
        s.fingerprint = None;
        match r {
            Response::Fingerprint { fingerprint, subject } => {
                s.fp_msg = Some(format!("Received from {subject}. Compare it with the fingerprint shown on the PBS dashboard."));
                s.config.server.fingerprint = fingerprint;
            }
            Response::Error { message } => s.fp_msg = Some(message),
            _ => {}
        }
    }

    let srv = &mut s.config.server;
    let new_secret = &mut s.new_secret;
    let datastores = &s.datastores;
    egui::Grid::new("server-grid").num_columns(2).spacing([16.0, 0.0]).min_col_width((ui.available_width() - 16.0) / 2.0).show(ui, |ui| {
        let col = |ui: &mut egui::Ui, label: &str, add: &mut dyn FnMut(&mut egui::Ui)| {
            ui.vertical(|ui| field(ui, label, |ui| add(ui)));
        };
        col(ui, "Server address", &mut |ui| {
            ui.add(theme::input(&mut srv.host).hint_text("pbs.example.lan"));
        });
        col(ui, "Port", &mut |ui| {
            ui.add(egui::DragValue::new(&mut srv.port).range(1..=65535));
        });
        ui.end_row();
        col(ui, "API token ID", &mut |ui| {
            ui.add(theme::input(&mut srv.auth_id).hint_text("backup@pbs!windows"));
        });
        let stored = srv.has_secret();
        col(ui, "API token secret", &mut |ui| {
            let hint = if stored { "Stored. Leave empty to keep it." } else { "Shown once when the token was created" };
            ui.add(theme::input(new_secret).password(true).hint_text(hint));
        });
        ui.end_row();
        col(ui, "Datastore", &mut |ui| {
            if datastores.is_empty() {
                ui.add(theme::input(&mut srv.datastore).hint_text("Name, e.g. BackupStore"));
            } else {
                egui::ComboBox::from_id_salt("ds")
                    .width(ui.available_width())
                    .selected_text(if srv.datastore.is_empty() { "Choose" } else { srv.datastore.as_str() })
                    .show_ui(ui, |ui| {
                        for d in datastores {
                            ui.selectable_value(&mut srv.datastore, d.clone(), d);
                        }
                    });
            }
        });
        col(ui, "Namespace (optional)", &mut |ui| {
            ui.add(theme::input(&mut srv.namespace));
        });
        ui.end_row();
    });

    let srv = &mut s.config.server;
    // Label row with the "get it from the server" action on the right.
    ui.horizontal(|ui| {
        ui.label(muted("Certificate fingerprint"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let busy = s.fingerprint.is_some();
            if busy {
                ui.spinner();
            } else if theme::link(ui, "Get from server").clicked() && !srv.host.trim().is_empty() {
                let (host, port) = (srv.host.trim().to_string(), srv.port);
                s.fp_msg = None;
                s.fingerprint = Some(Pending::spawn(ctx, move || {
                    ipc::call(&Request::FetchFingerprint { host, port }).unwrap_or_else(|e| Response::Error { message: e.to_string() })
                }));
            }
            if let Some(m) = &s.fp_msg {
                ui.add(egui::Label::new(faint(m)).truncate()).on_hover_text(m);
            }
        });
    });
    ui.add_space(-2.0);
    ui.add(
        theme::input(&mut srv.fingerprint)
            .hint_text("Leave empty if the server has a trusted certificate")
            .font(egui::TextStyle::Monospace),
    );

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let busy = s.test.is_some();
        if theme::secondary_button(ui, "Test connection", !busy, 0.0).clicked() {
            let server = s.config.server.clone();
            let secret = (!s.new_secret.trim().is_empty()).then(|| s.new_secret.trim().to_string());
            s.test_msg = None;
            s.test = Some(Pending::spawn(ctx, move || {
                ipc::call(&Request::TestConnection { server, new_secret: secret })
                    .unwrap_or_else(|e| Response::Error { message: e.to_string() })
            }));
        }
        if busy {
            ui.spinner();
        }
        // Result (or a hint) beside the button, wrapping onto a second line if needed.
        let w = ui.available_width();
        ui.allocate_ui_with_layout(vec2(w, 34.0), egui::Layout::top_down(egui::Align::Min), |ui| {
            let text = match &s.test_msg {
                Some((ok, msg)) => RichText::new(msg).size(12.5).color(if *ok { theme::GREEN } else { theme::RED }),
                None => faint("The token needs the DatastoreBackup role on the datastore."),
            };
            ui.add(egui::Label::new(text).wrap());
        });
    });
}

fn backup_tab(ui: &mut egui::Ui, s: &mut SettingsState) {
    let left_w = ((ui.available_width() - 20.0) * 0.55).floor();
    let exclude_text = &mut s.exclude_text;
    let b = &mut s.config.backup;
    theme::columns2(
        ui,
        left_w,
        20.0,
        |ui| {
            subhead(ui, "Folders to back up");
            ui.label(faint("Each folder becomes its own archive on the server."));
            let list_h = (ui.available_height() - 44.0).max(60.0);
            let mut remove = None;
            egui::ScrollArea::vertical().max_height(list_h).auto_shrink([false, true]).show(ui, |ui| {
                ui.set_max_width(ui.available_width() - 12.0);
                if b.sources.is_empty() {
                    ui.label(muted("No folders yet."));
                }
                for (i, src) in b.sources.iter_mut().enumerate() {
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            // Line 1: folder path (truncated) and Remove on the right.
                            let w = ui.available_width();
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    vec2(w - 66.0, 20.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add(egui::Label::new(RichText::new(&src.path).color(TEXT)).truncate())
                                            .on_hover_text(&src.path);
                                    },
                                );
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if theme::text_button(ui, "Remove").clicked() {
                                        remove = Some(i);
                                    }
                                });
                            });
                            // Line 2: archive name on the server.
                            ui.horizontal(|ui| {
                                ui.label(faint("Archive name"));
                                let hint = src.effective_archive();
                                ui.add(
                                    egui::TextEdit::singleline(&mut src.archive)
                                        .hint_text(hint)
                                        .margin(Margin::symmetric(6, 2))
                                        .desired_width(140.0),
                                );
                            });
                        });
                }
            });
            if let Some(i) = remove {
                b.sources.remove(i);
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.horizontal(|ui| {
                    if theme::secondary_button(ui, "Add folder", true, 0.0).clicked() {
                        if let Some(dir) = rfd::FileDialog::new().set_title("Choose a folder to back up").pick_folder() {
                            b.sources.push(Source { path: dir.display().to_string(), archive: String::new() });
                        }
                    }
                    if theme::link(ui, r"Add C:\Users").on_hover_text("All user profiles").clicked() {
                        b.sources.push(Source { path: r"C:\Users".into(), archive: "users".into() });
                    }
                });
            });
        },
        |ui| {
            subhead(ui, "Skip");
            ui.label(faint(r"One pattern per line, e.g. *\Downloads or *.iso"));
            ui.add(
                egui::TextEdit::multiline(exclude_text)
                    .desired_rows(4)
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(8, 6))
                    .font(egui::TextStyle::Monospace),
            );
            ui.checkbox(&mut b.default_excludes, "Skip temp files and caches")
                .on_hover_text("Page file, hibernation file, temp folders, browser caches, recycle bin");
            ui.checkbox(&mut b.use_vss, "Use a shadow copy for open files");
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(muted("Parallel uploads"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add(egui::DragValue::new(&mut b.upload_concurrency).range(1..=32));
                });
            });
            field(ui, "Backup ID on the server", |ui| {
                let hint = agent_common::util::hostname();
                ui.add(theme::input(&mut b.backup_id).hint_text(hint));
            });
        },
    );
}

fn schedule_tab(ui: &mut egui::Ui, s: &mut SettingsState) {
    let sc = &mut s.config.schedule;
    ui.checkbox(&mut sc.enabled, "Back up automatically");
    ui.add_space(6.0);
    ui.add_enabled_ui(sc.enabled, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            for (kind, name) in [
                (ScheduleKind::Daily, "Every day"),
                (ScheduleKind::Weekly, "On certain days"),
                (ScheduleKind::Interval, "Every few hours"),
            ] {
                if theme::tab(ui, name, sc.kind == kind).clicked() {
                    sc.kind = kind;
                }
            }
        });
        ui.add_space(10.0);
        match sc.kind {
            ScheduleKind::Daily | ScheduleKind::Weekly => {
                if sc.kind == ScheduleKind::Weekly {
                    ui.horizontal_wrapped(|ui| {
                        for (name, _) in WEEKDAYS {
                            let mut on = sc.days.iter().any(|d| d.eq_ignore_ascii_case(name));
                            let label = format!("{}{}", name[..1].to_uppercase(), &name[1..]);
                            if ui.toggle_value(&mut on, label).changed() {
                                sc.days.retain(|d| !d.eq_ignore_ascii_case(name));
                                if on {
                                    sc.days.push(name.to_string());
                                }
                            }
                        }
                    });
                    ui.add_space(6.0);
                }
                ui.horizontal(|ui| {
                    ui.label(muted("At"));
                    let valid = chrono::NaiveTime::parse_from_str(sc.time.trim(), "%H:%M").is_ok();
                    let mut edit = egui::TextEdit::singleline(&mut sc.time).margin(Margin::symmetric(8, 5)).desired_width(64.0);
                    if !valid {
                        edit = edit.text_color(theme::RED);
                    }
                    ui.add(edit);
                    ui.label(faint("24-hour time, HH:MM"));
                });
            }
            ScheduleKind::Interval => {
                ui.horizontal(|ui| {
                    ui.label(muted("Every"));
                    ui.add(egui::DragValue::new(&mut sc.interval_hours).range(1..=168));
                    ui.label(muted("hours"));
                });
            }
        }
        ui.add_space(6.0);
        ui.checkbox(&mut sc.run_missed, "If the computer was off, back up soon after it starts");
    });
    ui.add_space(14.0);
    theme::panel(ui, |ui| {
        theme::row(ui, "Summary", RichText::new(agent_common::schedule::describe(sc)).color(ORANGE));
    });
}

fn logs_tab(ui: &mut egui::Ui, s: &mut SettingsState) {
    if !s.logs_loaded {
        reload_logs(s);
    }
    let h = ui.available_height() - 36.0;
    egui::Frame::new().fill(theme::SURFACE).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(10)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        egui::ScrollArea::both().stick_to_bottom(true).max_height(h - 20.0).auto_shrink([false, false]).show(ui, |ui| {
            for line in &s.logs {
                let c = if line.contains(" ERROR ") {
                    theme::RED
                } else if line.contains(" WARN ") {
                    theme::AMBER
                } else {
                    MUTED
                };
                ui.add(egui::Label::new(RichText::new(line).monospace().color(c)).extend());
            }
        });
    });
    ui.add_space(6.0);
    if theme::text_button(ui, "Refresh").clicked() {
        reload_logs(s);
    }
}

fn reload_logs(s: &mut SettingsState) {
    s.logs = match ipc::call(&Request::GetLogs { lines: 500 }) {
        Ok(Response::Logs { lines }) => lines,
        Ok(Response::Error { message }) => vec![message],
        Ok(_) => vec!["Unexpected response from the service.".into()],
        Err(e) => vec![e.to_string()],
    };
    s.logs_loaded = true;
}

fn history_tab(ui: &mut egui::Ui, shared: &SharedRef) {
    let history: Vec<RunRecord> = shared.lock().unwrap().status.as_ref().map(|s| s.history.clone()).unwrap_or_default();
    if history.is_empty() {
        ui.label(muted("No backups yet. Completed backups appear here."));
        return;
    }
    // As many rows as fit: the page never scrolls.
    let row_h = 30.0;
    let fit = ((ui.available_height() / row_h).floor() as usize).max(1);
    let w = ui.available_width();
    for (i, r) in history.iter().take(fit).enumerate() {
        let (rect, resp) = ui.allocate_exact_size(vec2(w, row_h - 2.0), Sense::hover());
        if i % 2 == 0 {
            ui.painter().rect_filled(rect, CornerRadius::same(6), theme::SURFACE);
        }
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect.shrink2(vec2(10.0, 0.0)))
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let ui = &mut child;
        theme::dot(ui, outcome_color(r.outcome));
        // Fixed-width, left-aligned cells so the columns line up.
        let cell = |ui: &mut egui::Ui, width: f32, text: RichText| {
            ui.allocate_ui_with_layout(vec2(width, row_h - 2.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_min_width(width);
                ui.add(egui::Label::new(text).truncate());
            });
        };
        cell(ui, 140.0, RichText::new(absolute(r.started.with_timezone(&Local))).color(TEXT));
        cell(ui, 172.0, RichText::new(outcome_text(r.outcome)).color(outcome_color(r.outcome)));
        cell(ui, 78.0, muted(trigger_text(r.trigger)));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(muted(human_duration((r.finished - r.started).num_seconds())));
            ui.label(RichText::new(format_bytes(r.stats.uploaded_bytes)).color(TEXT));
        });
        if r.outcome != Outcome::Success {
            resp.on_hover_text(&r.message);
        }
    }
    if history.len() > fit {
        ui.label(faint(format!("{} older backups not shown", history.len() - fit)));
    }
}
