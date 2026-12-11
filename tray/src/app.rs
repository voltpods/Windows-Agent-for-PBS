//! The egui window: a custom app bar (the window caption, see chrome.rs),
//! an icon rail on the left, the page, and a status bar along the bottom.
//!
//! Visual language (see theme.rs): near-black chrome, cool charcoal surfaces,
//! 1 px hairlines for structure, small corners, mono figures. Proxmox orange
//! marks actions, the running state and focus. Pages never scroll; tables and
//! the log viewer scroll inside their own box.

use std::sync::{Arc, Mutex};

use chrono::Local;
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Layout, Margin, Rect, RichText, Sense, Stroke, pos2, vec2,
};

use agent_common::config::{Config, Source};
use agent_common::ipc::{self, Request, Response, Status};
use agent_common::schedule::{ScheduleKind, WEEKDAYS};
use agent_common::state::{Outcome, RunRecord, Trigger};
use agent_common::util::format_bytes;

use crate::icons::Level;
use crate::shared::{SharedRef, command};
use crate::theme::{self, Col, FAINT, Kind, Kpi, MUTED, TEXT, faint, figure, glyph, muted};
use crate::timefmt::{absolute, human_duration, relative, thousands};
use crate::winutil;

#[path = "restore_page.rs"]
mod restore_page;

const APPBAR_H: f32 = 36.0;
const STATUSBAR_H: f32 = 26.0;
const RAIL_W: f32 = 52.0;
const CAPTION_BTN_W: f32 = 46.0;
const FOOTER_H: f32 = 50.0;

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
        Level::Inactive => theme::OFF,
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
        Outcome::Warning => "Warnings",
        Outcome::Failed => "Failed",
        Outcome::Cancelled => "Cancelled",
    }
}

fn trigger_text(t: Trigger) -> &'static str {
    match t {
        Trigger::Manual => "Manual",
        Trigger::Scheduled => "Scheduled",
        Trigger::CatchUp => "Catch-up",
        Trigger::Retry => "Retry",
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

// ---------------------------------------------------------------- pages

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Page {
    Status,
    History,
    Restore,
    Server,
    Folders,
    Schedule,
    Logs,
}

impl Page {
    /// Rail groups, separated by a short divider.
    const GROUPS: [&'static [Page]; 3] =
        [&[Page::Status, Page::History, Page::Restore], &[Page::Server, Page::Folders, Page::Schedule], &[Page::Logs]];

    fn title(self) -> &'static str {
        match self {
            Page::Status => "Status",
            Page::History => "History",
            Page::Restore => "Restore",
            Page::Server => "Server",
            Page::Folders => "Folders",
            Page::Schedule => "Schedule",
            Page::Logs => "Logs",
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Page::Status => glyph::STATUS,
            Page::History => glyph::HISTORY,
            Page::Restore => glyph::RESTORE_FILES,
            Page::Server => glyph::SERVER,
            Page::Folders => glyph::FOLDER,
            Page::Schedule => glyph::SCHEDULE,
            Page::Logs => glyph::LOGS,
        }
    }

    fn is_config(self) -> bool {
        matches!(self, Page::Server | Page::Folders | Page::Schedule)
    }

    /// `--page <name>` (development aid).
    pub fn from_arg(s: &str) -> Option<Page> {
        Some(match s {
            "status" | "main" => Page::Status,
            "history" => Page::History,
            "restore" => Page::Restore,
            "server" => Page::Server,
            "folders" => Page::Folders,
            "schedule" => Page::Schedule,
            "logs" => Page::Logs,
            _ => return None,
        })
    }
}

// ---------------------------------------------------------------- settings state

/// The configuration being edited on the Server, Folders and Schedule pages.
/// Edits survive switching pages; closing the window discards unsaved ones.
struct SettingsState {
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
}

impl SettingsState {
    fn load() -> Result<Self, String> {
        match ipc::call(&Request::GetConfig) {
            Ok(Response::Config { config, can_edit }) => Ok(Self {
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

    /// Unsaved changes on one page (for the rail marker).
    fn dirty_page(&self, page: Page) -> bool {
        let e = self.edited_config();
        match page {
            Page::Server => e.server != self.original.server || !self.new_secret.is_empty(),
            Page::Folders => e.backup != self.original.backup,
            Page::Schedule => e.schedule != self.original.schedule,
            _ => false,
        }
    }
}

// ---------------------------------------------------------------- app

pub struct App {
    shared: SharedRef,
    page: Page,
    settings: Option<SettingsState>,
    settings_error: Option<String>,
    /// The legacy settings-only window:
    /// closing it exits instead of hiding to the tray.
    standalone: bool,
    restore: Option<restore_page::RestoreUi>,
    action_msg: Option<String>,
    /// Recent (seconds, bytes processed) samples of the running backup, for speed and ETA.
    samples: std::collections::VecDeque<(f64, u64)>,
    /// `--background`: hide the window again once eframe has shown it (see `logic`).
    start_hidden: bool,
    /// The app bar is the window caption (chrome.rs installed).
    custom_caption: bool,
    logo: egui::TextureHandle,
    host: String,
    logs: Vec<String>,
    logs_loaded: bool,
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

/// What every part of the frame needs, read once from `Shared`.
struct Snap {
    status: Option<Status>,
    service_error: Option<String>,
    level: Level,
    level_text: String,
    now: f64,
    live: Live,
}

impl Snap {
    fn running(&self) -> bool {
        self.status.as_ref().is_some_and(|s| s.running)
    }
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        shared: SharedRef,
        standalone: bool,
        page: Option<&str>,
        start_hidden: bool,
    ) -> Self {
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
        let custom_caption = crate::chrome::install(hwnd);
        let icon = crate::icons::window_icon();
        let logo = cc.egui_ctx.load_texture(
            "logo",
            egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba),
            egui::TextureOptions::LINEAR,
        );
        let mut app = Self {
            shared,
            page: Page::Status,
            settings: None,
            settings_error: None,
            standalone,
            restore: None,
            action_msg: None,
            samples: Default::default(),
            start_hidden,
            custom_caption,
            logo,
            host: agent_common::util::hostname().to_lowercase(),
            logs: Vec::new(),
            logs_loaded: false,
        };
        let start = page.and_then(Page::from_arg).unwrap_or(if standalone { Page::Server } else { Page::Status });
        app.go(start);
        app
    }

    /// Switch pages, loading the configuration the first time a settings page opens.
    fn go(&mut self, page: Page) {
        if page.is_config() && self.settings.is_none() {
            self.load_settings();
        }
        if page == Page::Logs && self.page != Page::Logs {
            self.logs_loaded = false;
        }
        self.page = page;
    }

    fn load_settings(&mut self) {
        match SettingsState::load() {
            Ok(s) => {
                self.settings = Some(s);
                self.settings_error = None;
            }
            Err(e) => {
                self.settings = None;
                self.settings_error = Some(e);
            }
        }
    }

    /// Record progress and derive speed / time left.
    fn update_live(&mut self, status: Option<&Status>, now: f64) -> Live {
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
        let eta = match (rate, crate::shared::progress_estimate(st)) {
            (Some(r), Some(total)) if total > done => Some(((total - done) as f64 / r) as i64),
            _ => None,
        };
        Live { fraction: crate::shared::progress_fraction(st), rate, eta }
    }

    fn snapshot(&mut self, now: f64) -> Snap {
        let (status, service_error, level, level_text) = {
            let s = self.shared.lock().unwrap();
            let (level, text) = s.level();
            (s.status.clone(), s.service_error.clone(), level, text)
        };
        let live = self.update_live(status.as_ref(), now);
        Snap { status, service_error, level, level_text, now, live }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // eframe ignores `with_visible(false)`: it always shows the window after
        // painting the first frame. Viewport commands run after that within the same
        // frame, so hiding here keeps a `--background` start in the tray.
        if std::mem::take(&mut self.start_hidden) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        // Closing the window hides it to the tray (except for the elevated settings instance).
        if ctx.input(|i| i.viewport().close_requested()) && !self.standalone {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            let hwnd = self.shared.lock().unwrap().hwnd;
            winutil::hide(hwnd);
            self.page = Page::Status;
            self.restore = None;
            // Give up the administrator approval with the window (the service
            // also drops it when this process exits or after a while unused).
            crate::elevate::end_approval();
            self.settings = None;
            self.settings_error = None;
        }
        let open_settings = std::mem::take(&mut self.shared.lock().unwrap().open_settings);
        if open_settings {
            self.go(Page::Server);
        }
        if let Some(msg) = self.shared.lock().unwrap().flash.take() {
            self.action_msg = Some(msg);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let now = ui.input(|i| i.time);
        let snap = self.snapshot(now);

        egui::Panel::top("app-bar")
            .exact_size(APPBAR_H)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(theme::CHROME))
            .show(ui, |ui| self.app_bar(ui, &snap));
        egui::Panel::bottom("status-bar")
            .exact_size(STATUSBAR_H)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(theme::CHROME).inner_margin(Margin::symmetric(12, 0)))
            .show(ui, |ui| self.status_bar(ui, &snap));
        egui::Panel::left("rail")
            .exact_size(RAIL_W)
            .resizable(false)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(theme::SURF))
            .show(ui, |ui| self.rail(ui, &snap));
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG).inner_margin(Margin { left: 24, right: 24, top: 18, bottom: 14 }))
            .show(ui, |ui| match self.page {
                Page::Status => self.status_page(ui, &snap),
                Page::History => history_page(ui, &snap),
                Page::Restore => self.restore_page(ui, &snap),
                Page::Logs => self.logs_page(ui),
                Page::Server | Page::Folders | Page::Schedule => self.config_page(ui, &ctx),
            });

        if snap.running() || snap.status.as_ref().is_some_and(|s| s.restore.is_some()) {
            // Keeps the pulse and the elapsed time moving between status updates.
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
    }
}

// ---------------------------------------------------------------- chrome: app bar, rail, status bar

impl App {
    fn app_bar(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        let ctx = ui.ctx().clone();
        let bar = ui.max_rect();
        let maximized = ctx.input(|i| i.viewport().maximized.unwrap_or(false));

        // The whole bar moves the window; the buttons added later sit on top of it.
        if self.custom_caption {
            let caption = ui.interact(bar, ui.scope_id().with("caption"), Sense::click_and_drag());
            if caption.double_clicked() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
            } else if caption.drag_started_by(egui::PointerButton::Primary) {
                ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }

        let p = ui.painter().clone();
        let cy = bar.center().y;
        let mut x = bar.left() + 14.0;
        p.image(
            self.logo.id(),
            Rect::from_center_size(pos2(x + 8.0, cy), vec2(16.0, 16.0)),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::WHITE,
        );
        x += 16.0 + 10.0;
        let title = p.text(pos2(x, cy), Align2::LEFT_CENTER, "PBS Agent", FontId::new(13.0, theme::semibold()), TEXT);
        x = title.right() + 9.0;
        p.text(pos2(x, cy), Align2::LEFT_CENTER, &self.host, FontId::proportional(12.5), MUTED);

        // Live state in the middle of the bar.
        let mut state = snap.level_text.clone();
        if let Some(f) = snap.live.fraction {
            state = format!("{state} {}%", (f * 100.0).floor() as u32);
        }
        let font = FontId::new(12.5, theme::medium());
        let galley = ui.fonts_mut(|f| f.layout_no_wrap(state, font, TEXT));
        let chip_w = galley.size().x + 36.0;
        let chip = Rect::from_center_size(pos2(bar.center().x, cy), vec2(chip_w, 24.0));
        p.rect(chip, CornerRadius::same(theme::R_CONTROL), theme::SURF, theme::HAIRLINE, egui::StrokeKind::Inside);
        let color = level_color(snap.level);
        let a = if snap.level == Level::Running { theme::pulse(snap.now) } else { 1.0 };
        let dot = pos2(chip.left() + 13.0, cy);
        p.circle_filled(dot, 6.0, color.gamma_multiply(0.20 * a));
        p.circle_filled(dot, 3.5, color.gamma_multiply(a));
        p.galley(pos2(chip.left() + 24.0, cy - galley.size().y / 2.0), galley, TEXT);

        if !self.custom_caption {
            return;
        }
        // Window buttons, right to left.
        let buttons = [
            (glyph::CLOSE, "close"),
            (if maximized { glyph::RESTORE } else { glyph::MAXIMIZE }, "max"),
            (glyph::MINIMIZE, "min"),
        ];
        let mut right = bar.right();
        for (g, id) in buttons {
            let r = Rect::from_min_max(pos2(right - CAPTION_BTN_W, bar.top()), pos2(right, bar.bottom()));
            right -= CAPTION_BTN_W;
            let resp = ui.interact(r, ui.scope_id().with(id), Sense::click());
            let hover = resp.hovered();
            let (fill, fg) = match (id, hover, resp.is_pointer_button_down_on()) {
                ("close", true, _) => (theme::CLOSE_HOVER, Color32::WHITE),
                (_, true, true) => (theme::RAISE, TEXT),
                (_, true, false) => (theme::SURF2, TEXT),
                _ => (Color32::TRANSPARENT, MUTED),
            };
            p.rect_filled(r, 0, fill);
            p.text(r.center(), Align2::CENTER_CENTER, g, FontId::new(10.0, theme::icons()), fg);
            if resp.clicked() {
                match id {
                    "close" => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                    "max" => ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized)),
                    _ => ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true)),
                }
            }
        }
    }

    fn rail(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        let rail = ui.max_rect();
        let p = ui.painter().clone();
        p.vline(rail.right() - 0.5, rail.y_range(), theme::HAIRLINE);
        let cx = rail.center().x - 0.5;
        let mut y = rail.top() + 10.0;
        let mut nav = None;
        for (gi, group) in Page::GROUPS.iter().enumerate() {
            if gi > 0 {
                y += 5.0;
                p.hline((cx - 12.0)..=(cx + 12.0), y, Stroke::new(1.0, theme::LINE));
                y += 6.0;
            }
            for &page in group.iter() {
                let r = Rect::from_center_size(pos2(cx, y + 18.0), vec2(36.0, 36.0));
                y += 40.0;
                let resp = ui.interact(r, ui.scope_id().with(page.title()), Sense::click());
                let selected = self.page == page;
                let hover = resp.hovered();
                if selected {
                    p.rect_filled(r, CornerRadius::same(theme::R_CONTROL), theme::RAISE);
                    p.rect_filled(
                        Rect::from_min_size(pos2(rail.left(), r.top() + 9.0), vec2(2.5, 18.0)),
                        CornerRadius { nw: 0, sw: 0, ne: 2, se: 2 },
                        theme::ORANGE,
                    );
                } else if hover {
                    p.rect_filled(r, CornerRadius::same(theme::R_CONTROL), theme::SURF2);
                }
                let fg = if selected || hover { TEXT } else { MUTED };
                p.text(r.center(), Align2::CENTER_CENTER, page.glyph(), FontId::new(16.0, theme::icons()), fg);
                if let Some(c) = self.rail_badge(page, snap) {
                    let at = pos2(r.right() - 8.0, r.top() + 8.0);
                    p.circle_filled(at, 4.5, theme::SURF);
                    p.circle_filled(at, 3.0, c);
                }
                if resp.clicked() {
                    nav = Some(page);
                }
                resp.on_hover_text(page.title()).on_hover_cursor(egui::CursorIcon::PointingHand);
            }
        }
        if let Some(page) = nav {
            self.go(page);
        }
    }

    /// Small dot on a rail icon: problems on Status, unsaved edits on settings pages.
    fn rail_badge(&self, page: Page, snap: &Snap) -> Option<Color32> {
        match page {
            Page::Status => match snap.level {
                Level::Error => Some(theme::RED),
                Level::Warning => Some(theme::AMBER),
                _ if snap.service_error.is_some() => Some(theme::RED),
                _ => None,
            },
            p if p.is_config() => self.settings.as_ref().filter(|s| s.dirty_page(p)).map(|_| theme::ORANGE),
            _ => None,
        }
    }

    fn status_bar(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        let bar = ui.max_rect().expand2(vec2(12.0, 0.0));
        ui.painter().hline(bar.x_range(), bar.top() + 0.5, theme::HAIRLINE);
        let small = |t: &str| RichText::new(t).size(12.0).color(MUTED);
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let (c, t) = match (&snap.service_error, &snap.status) {
                (Some(_), _) => (theme::RED, "Service not running"),
                (None, None) => (theme::OFF, "Connecting to the service"),
                (None, Some(_)) => (theme::GREEN, "Service running"),
            };
            theme::dot(ui, c);
            ui.label(small(t));
            if let Some(st) = &snap.status {
                if !st.server.is_empty() {
                    ui.add_space(14.0);
                    ui.label(small(&st.server));
                }
                if st.restore.is_some() {
                    ui.add_space(14.0);
                    ui.label(RichText::new("Restoring files").size(12.0).color(theme::ORANGE));
                } else if let Some((n, retry)) = crate::shared::next_attempt(st) {
                    let what = if retry { "Trying again" } else { "Next backup" };
                    ui.add_space(14.0);
                    ui.label(small(&format!("{what} {}", absolute(n.with_timezone(&Local)))));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(format!("PBS Agent {}", agent_common::VERSION)).size(12.0).color(FAINT));
            });
        });
    }
}

/// Page title with a muted subtitle and actions on the right.
fn page_header(ui: &mut egui::Ui, lead: Option<(Color32, bool, f64)>, title: &str, sub: &str, actions: impl FnOnce(&mut egui::Ui)) {
    let w = ui.available_width();
    ui.allocate_ui_with_layout(vec2(w, 44.0), Layout::right_to_left(Align::Center), |ui| {
        ui.set_min_size(vec2(w, 44.0));
        actions(ui);
        ui.add_space(12.0);
        ui.with_layout(Layout::top_down(Align::Min), |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.horizontal(|ui| {
                if let Some((c, pulse, now)) = lead {
                    if pulse {
                        theme::pulse_dot(ui, c, now);
                    } else {
                        theme::dot(ui, c);
                    }
                }
                ui.label(RichText::new(title).font(FontId::new(19.0, theme::medium())).color(TEXT));
            });
            if !sub.is_empty() {
                ui.add(egui::Label::new(muted(sub)).truncate());
            }
        });
    });
    ui.add_space(12.0);
}

// ---------------------------------------------------------------- Status page

impl App {
    fn status_page(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        let mut run_now = false;
        let mut cancel = false;
        let mut setup = false;
        let mut all_history = false;

        let lead = Some((level_color(snap.level), snap.level == Level::Running, snap.now));
        let Some(st) = snap.status.clone().filter(|_| snap.service_error.is_none()) else {
            page_header(ui, lead, &snap.level_text, "", |_| {});
            if snap.service_error.is_some() {
                theme::banner(
                    ui,
                    theme::RED,
                    "The backup service isn't running",
                    "Backups run in the PBS Agent Windows service. Start the PBSAgent service from Services, or reinstall PBS Agent.",
                    |_| {},
                );
            } else {
                ui.spinner();
            }
            return;
        };

        let sub = if st.running {
            let p = st.progress.clone().unwrap_or_default();
            match p.phase.strip_prefix("Backing up ") {
                Some(folder) => format!("Reading {folder}"),
                None if p.phase.is_empty() => "Starting".into(),
                None => p.phase,
            }
        } else if !st.configured {
            "Finish the setup to start protecting this computer.".into()
        } else {
            match &st.last_success {
                Some(r) => format!("Last successful backup {}", relative(r.finished.with_timezone(&Local))),
                None => "No successful backup yet.".into(),
            }
        };
        page_header(ui, lead, &snap.level_text, &sub, |ui| {
            if st.running {
                cancel = theme::button(ui, Kind::Danger, Some(glyph::STOP), "Cancel backup", true, 0.0).clicked();
            } else if !st.configured {
                setup = theme::button(ui, Kind::Primary, None, "Set up backups", true, 0.0).clicked();
            } else {
                run_now = theme::button(ui, Kind::Primary, Some(glyph::PLAY), "Back up now", true, 0.0).clicked();
            }
        });

        if let Some(msg) = self.action_msg.clone() {
            let mut dismiss = false;
            theme::banner(ui, theme::AMBER, &msg, "", |ui| {
                dismiss = theme::button(ui, Kind::Ghost, None, "Dismiss", true, 0.0).clicked();
            });
            if dismiss {
                self.action_msg = None;
            }
            ui.add_space(10.0);
        }

        if !st.configured && !st.running {
            let missing = st.config_error.clone().unwrap_or_default();
            theme::banner(
                ui,
                theme::ORANGE,
                "Connect to your backup server",
                "Add your Proxmox Backup Server, an API token and the folders to protect. Backups then run on schedule in the background.",
                |ui| {
                    setup |= theme::button(ui, Kind::Secondary, Some(glyph::SERVER), "Open server settings", true, 0.0).clicked();
                },
            );
            if !missing.is_empty() {
                ui.add_space(6.0);
                ui.label(faint(format!("Missing: {missing}")));
            }
        } else if st.running {
            running_figures(ui, &st, snap.live);
        } else {
            idle_figures(ui, &st);
        }

        if st.configured || st.running {
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                theme::section(ui, "Recent backups");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !st.history.is_empty() {
                        all_history = theme::link(ui, "View all").clicked();
                    }
                });
            });
            ui.add_space(4.0);
            if st.history.is_empty() {
                ui.label(muted("Completed backups appear here."));
            } else {
                let avail = ui.available_height();
                let fit = (((avail - theme::HEAD_H) / theme::ROW_H).floor() as usize).max(1);
                history_table(ui, "recent", &st.history[..st.history.len().min(fit)], avail, false);
            }
        }

        if run_now {
            if let Err(e) = command(Request::RunNow) {
                self.action_msg = Some(e);
            }
        }
        if cancel {
            if let Err(e) = command(Request::Cancel) {
                self.action_msg = Some(e);
            }
        }
        if setup {
            self.go(Page::Server);
        } else if all_history {
            self.go(Page::History);
        }
    }
}

fn running_figures(ui: &mut egui::Ui, st: &Status, live: Live) {
    let p = st.progress.clone().unwrap_or_default();
    let estimate = crate::shared::progress_estimate(st);
    let done = p.stats.total_bytes;
    let (progress, progress_sub) = match (live.fraction, estimate) {
        (Some(f), Some(total)) => (format!("{}%", (f * 100.0).floor() as u32), format!("{} of about {}", format_bytes(done), format_bytes(total))),
        _ => (format_bytes(done), "read so far".into()),
    };
    let eta = match live.eta {
        Some(s) if s < 60 => "Less than a minute left".to_string(),
        Some(s) => format!("About {} left", human_duration(s)),
        None if estimate.is_some_and(|t| done > t) => "Larger than the last backup".into(),
        None => "Estimating time left".into(),
    };
    let started = p.started.map(|s| format!("started {}", relative(s.with_timezone(&Local)))).unwrap_or_default();
    theme::kpi_strip(
        ui,
        &[
            Kpi { label: "Progress".into(), value: progress, sub: progress_sub, color: theme::ORANGE },
            Kpi {
                label: "Speed".into(),
                value: live.rate.map(|r| format!("{}/s", format_bytes(r as u64))).unwrap_or_else(|| "-".into()),
                sub: eta,
                color: TEXT,
            },
            Kpi {
                label: "Changed data".into(),
                value: format_bytes(p.stats.new_bytes),
                sub: format!("{} uploaded", format_bytes(p.stats.uploaded_bytes)),
                color: TEXT,
            },
            Kpi {
                label: "Files read".into(),
                value: thousands(p.stats.files),
                sub: format!("{} unchanged", format_bytes(p.stats.reused_bytes)),
                color: TEXT,
            },
        ],
    );
    ui.add_space(10.0);
    theme::progress(ui, live.fraction, 4.0);
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        let w = ui.available_width();
        let path = elide_start(&p.current_path, 90);
        ui.allocate_ui_with_layout(vec2(w - 160.0, 18.0), Layout::left_to_right(Align::Center), |ui| {
            ui.add(egui::Label::new(RichText::new(path).font(theme::mono(11.5)).color(FAINT)).truncate());
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(faint(started));
        });
    });
}

fn idle_figures(ui: &mut egui::Ui, st: &Status) {
    let (last_value, last_sub, last_color) = match &st.last_run {
        None => ("Never".to_string(), "Run the first backup now".to_string(), TEXT),
        Some(r) => {
            let took = human_duration((r.finished - r.started).num_seconds());
            let color = if r.outcome == Outcome::Success { TEXT } else { outcome_color(r.outcome) };
            (relative(r.finished.with_timezone(&Local)), format!("{}, took {took}", outcome_text(r.outcome)), color)
        }
    };
    // A pending retry comes before the next regular run.
    let retry = st.retry.filter(|r| st.next_run.is_none_or(|n| r.at < n));
    let (next, next_sub) = match retry {
        Some(r) => (absolute(r.at.with_timezone(&Local)), format!("Retry {} of {}", r.attempt, st.retry_attempts.max(r.attempt))),
        None => (
            st.next_run.map(|n| absolute(n.with_timezone(&Local))).unwrap_or_else(|| "Not scheduled".into()),
            st.schedule.clone(),
        ),
    };
    let (uploaded, uploaded_sub, files, files_sub) = match &st.last_success {
        Some(r) => (
            format_bytes(r.stats.uploaded_bytes),
            format!("of {} read", format_bytes(r.stats.total_bytes)),
            thousands(r.stats.files),
            if r.stats.online_only > 0 {
                format!("{} online-only not included", thousands(r.stats.online_only))
            } else {
                "in the last backup".to_string()
            },
        ),
        None => ("-".into(), String::new(), "-".into(), "in the last backup".to_string()),
    };
    theme::kpi_strip(
        ui,
        &[
            Kpi { label: "Last backup".into(), value: last_value, sub: last_sub, color: last_color },
            Kpi { label: "Next backup".into(), value: next, sub: next_sub, color: TEXT },
            Kpi { label: "Last upload".into(), value: uploaded, sub: uploaded_sub, color: TEXT },
            Kpi { label: "Files".into(), value: files, sub: files_sub, color: TEXT },
        ],
    );
    if let Some(r) = st.last_run.as_ref().filter(|r| r.outcome != Outcome::Success) {
        ui.add_space(10.0);
        let color = outcome_color(r.outcome);
        let title = if r.outcome == Outcome::Failed { "The last backup failed" } else { "The last backup needs attention" };
        let message = match st.retry {
            Some(retry) if retry.at > chrono::Utc::now() => {
                format!("{}
Trying again {}.", r.message, relative(retry.at.with_timezone(&Local)))
            }
            Some(_) => format!("{}
Trying again shortly.", r.message),
            None => r.message.clone(),
        };
        theme::banner(ui, color, title, &message, |_| {});
    }
}

// ---------------------------------------------------------------- History

fn history_page(ui: &mut egui::Ui, snap: &Snap) {
    let history = snap.status.as_ref().map(|s| s.history.clone()).unwrap_or_default();
    let sub = match history.len() {
        0 => String::new(),
        1 => "The most recent backup".into(),
        n => format!("The {n} most recent backups"),
    };
    page_header(ui, None, "History", &sub, |_| {});
    if history.is_empty() {
        ui.label(muted("No backups yet. Completed backups appear here."));
        return;
    }
    let h = ui.available_height();
    history_table(ui, "history", &history, h, true);
}

fn history_table(ui: &mut egui::Ui, id: &str, runs: &[RunRecord], max_h: f32, full: bool) {
    let mut cols = vec![
        Col { title: "Started", width: 0.0, right: false },
        Col { title: "Result", width: 120.0, right: false },
        Col { title: "Trigger", width: 96.0, right: false },
    ];
    if full {
        cols.push(Col { title: "Files", width: 90.0, right: true });
    }
    cols.push(Col { title: "Uploaded", width: 100.0, right: true });
    cols.push(Col { title: "Took", width: 110.0, right: true });
    theme::table(ui, id, &cols, runs.len(), max_h, |ui, row, col| {
        let r = &runs[row];
        match (col, cols[col].title) {
            (0, _) => {
                theme::dot(ui, outcome_color(r.outcome));
                ui.label(figure(absolute(r.started.with_timezone(&Local))));
            }
            (_, "Result") => {
                let pill = theme::pill(ui, outcome_text(r.outcome), outcome_color(r.outcome));
                if r.outcome != Outcome::Success || r.stats.online_only > 0 {
                    pill.on_hover_text(&r.message);
                }
            }
            (_, "Trigger") => {
                ui.label(muted(trigger_text(r.trigger)));
            }
            (_, "Files") => {
                ui.label(figure(thousands(r.stats.files)));
            }
            (_, "Uploaded") => {
                ui.label(figure(format_bytes(r.stats.uploaded_bytes)));
            }
            _ => {
                ui.label(RichText::new(human_duration((r.finished - r.started).num_seconds())).color(MUTED));
            }
        }
    });
}

// ---------------------------------------------------------------- Logs

impl App {
    fn logs_page(&mut self, ui: &mut egui::Ui) {
        if !self.logs_loaded {
            self.reload_logs();
        }
        let mut refresh = false;
        page_header(ui, None, "Logs", "The service log, newest at the bottom", |ui| {
            refresh = theme::button(ui, Kind::Secondary, Some(glyph::REFRESH), "Refresh", true, 0.0).clicked();
        });
        if refresh {
            self.reload_logs();
        }
        let h = ui.available_height();
        egui::Frame::new()
            .fill(theme::CHROME)
            .stroke(theme::HAIRLINE)
            .corner_radius(CornerRadius::same(theme::R_BOX))
            .inner_margin(Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::ScrollArea::both().stick_to_bottom(true).max_height(h - 18.0).auto_shrink([false, false]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 3.0;
                    for line in &self.logs {
                        ui.add(egui::Label::new(log_line(line)).extend());
                    }
                });
            });
    }

    fn reload_logs(&mut self) {
        self.logs = match ipc::call(&Request::GetLogs { lines: 500 }) {
            Ok(Response::Logs { lines }) => lines,
            Ok(Response::Error { message }) => vec![message],
            Ok(_) => vec!["Unexpected response from the service.".into()],
            Err(e) => vec![e.to_string()],
        };
        self.logs_loaded = true;
    }
}

/// "2026-11-28 21:26:37  INFO message": time faint, level coloured, message.
fn log_line(line: &str) -> egui::text::LayoutJob {
    use egui::text::{LayoutJob, TextFormat};
    let fmt = |c: Color32| TextFormat { font_id: theme::mono(12.0), color: c, ..Default::default() };
    let mut job = LayoutJob::default();
    let parsed = (line.len() > 20 && line.as_bytes()[0].is_ascii_digit() && line.is_char_boundary(19))
        .then(|| line.split_at(19))
        .and_then(|(ts, rest)| rest.trim_start().split_once(' ').map(|(lvl, msg)| (ts, lvl, msg)));
    match parsed {
        Some((ts, lvl, msg)) => {
            let (lc, mc) = match lvl {
                "ERROR" => (theme::RED, theme::RED),
                "WARN" => (theme::AMBER, theme::AMBER),
                "INFO" => (theme::GREEN, TEXT),
                _ => (FAINT, MUTED),
            };
            job.append(ts, 0.0, fmt(FAINT));
            job.append(&format!("{lvl:<5}"), 14.0, fmt(lc));
            job.append(msg, 12.0, fmt(mc));
        }
        None => job.append(line, 0.0, fmt(MUTED)),
    }
    job
}

// ---------------------------------------------------------------- settings pages

impl App {
    fn config_page(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let page = self.page;
        let hwnd = self.shared.lock().unwrap().hwnd;
        let Some(s) = self.settings.as_mut() else {
            page_header(ui, None, page.title(), "", |_| {});
            let mut retry = false;
            let msg = self.settings_error.clone().unwrap_or_default();
            theme::banner(ui, theme::RED, "Couldn't load the settings", &msg, |ui| {
                retry = theme::button(ui, Kind::Secondary, Some(glyph::REFRESH), "Try again", true, 0.0).clicked();
            });
            if retry {
                self.load_settings();
            }
            return;
        };

        // Header, with page actions on the right.
        match page {
            Page::Server => page_header(ui, None, "Server", "Where backups go, and the API token used to sign in", |_| {}),
            Page::Folders => {
                let mut add = false;
                page_header(ui, None, "Folders", "Each folder becomes its own archive on the server", |ui| {
                    add = theme::button(ui, Kind::Secondary, Some(glyph::ADD), "Add folder", s.saving.is_none(), 0.0).clicked();
                });
                if add {
                    if let Some(dir) = rfd::FileDialog::new().set_title("Choose a folder to back up").pick_folder() {
                        s.config.backup.sources.push(Source { path: dir.display().to_string(), archive: String::new() });
                    }
                }
            }
            _ => {
                let summary = agent_common::schedule::describe(&s.config.schedule);
                page_header(ui, None, "Schedule", &summary, |_| {});
            }
        }

        // The form gets the space above a fixed-height footer.
        let form_h = ui.available_height() - FOOTER_H;
        ui.allocate_ui_with_layout(vec2(ui.available_width(), form_h), Layout::top_down(Align::Min), |ui| {
            ui.set_min_height(form_h);
            // Always editable; saving asks for UAC approval when needed.
            // Locked only while a save is waiting for that approval.
            ui.add_enabled_ui(s.saving.is_none(), |ui| match page {
                Page::Server => server_form(ui, ctx, s),
                Page::Folders => folders_form(ui, s),
                _ => schedule_form(ui, s),
            });
        });
        footer(ui, ctx, s, hwnd);
    }
}

fn footer(ui: &mut egui::Ui, ctx: &egui::Context, s: &mut SettingsState, hwnd: isize) {
    // Collect the result of a save.
    if let Some(res) = s.saving.as_ref().and_then(|p| p.take()) {
        s.saving = None;
        s.can_edit |= crate::elevate::approved();
        s.save_msg = Some(match res {
            Ok(()) => {
                mark_saved(s);
                (true, "Saved".into())
            }
            Err(e) => (false, e),
        });
    }

    let top = ui.cursor().top() + 8.0;
    ui.painter().hline(ui.max_rect().x_range(), top, theme::HAIRLINE);
    ui.add_space(18.0);
    ui.horizontal(|ui| {
        let dirty = s.dirty();
        if s.saving.is_some() {
            ui.spinner();
            let approved = s.can_edit || crate::elevate::approved();
            ui.label(muted(if approved { "Saving" } else { "Waiting for administrator approval" }));
        } else if let Some((ok, msg)) = &s.save_msg {
            ui.add(egui::Label::new(RichText::new(msg).color(if *ok { theme::GREEN } else { theme::RED })).truncate())
                .on_hover_text(msg);
        } else if dirty && !s.can_edit && !crate::elevate::approved() {
            ui.label(faint("Unsaved changes. Saving asks for administrator approval."));
        } else if dirty {
            ui.label(faint("Unsaved changes"));
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let idle = s.saving.is_none();
            if theme::button(ui, Kind::Primary, None, "Save changes", dirty && idle, 0.0).clicked() {
                save(ctx, s, hwnd);
            }
            if theme::button(ui, Kind::Secondary, None, "Discard", dirty && idle, 0.0).clicked() {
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
    // Asks for administrator approval (UAC) first if the window has none yet.
    s.saving = Some(Pending::spawn(ctx, move || crate::elevate::save_config(&req, hwnd)));
}

fn server_form(ui: &mut egui::Ui, ctx: &egui::Context, s: &mut SettingsState) {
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
                s.fp_msg = Some(format!("Received from {subject}. Compare it with the fingerprint on the PBS dashboard."));
                s.config.server.fingerprint = fingerprint;
            }
            Response::Error { message } => s.fp_msg = Some(message),
            _ => {}
        }
    }

    let gap = 16.0;
    let half = ((ui.available_width() - gap) / 2.0).floor();
    let srv = &mut s.config.server;
    let new_secret = &mut s.new_secret;
    let datastores = &s.datastores;
    let hint = if srv.has_secret() { "Stored. Leave empty to keep it." } else { "Shown once when the token was created" };
    let pair = |ui: &mut egui::Ui, left: &mut dyn FnMut(&mut egui::Ui), right: &mut dyn FnMut(&mut egui::Ui)| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.allocate_ui_with_layout(vec2(half, 52.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(half);
                left(ui)
            });
            ui.allocate_ui_with_layout(vec2(half, 52.0), Layout::top_down(Align::Min), |ui| {
                ui.set_width(half);
                right(ui)
            });
        });
    };
    pair(
        ui,
        &mut |ui| {
            theme::field(ui, "Server address", |ui| {
                ui.add(theme::input(&mut srv.host).hint_text("pbs.example.lan"));
            })
        },
        &mut |ui| {
            theme::field(ui, "Port", |ui| {
                ui.add_sized(vec2(90.0, theme::CONTROL_H), egui::DragValue::new(&mut srv.port).range(1..=65535));
            })
        },
    );
    pair(
        ui,
        &mut |ui| {
            theme::field(ui, "API token ID", |ui| {
                ui.add(theme::input(&mut srv.auth_id).hint_text("backup@pbs!windows"));
            })
        },
        &mut |ui| {
            theme::field(ui, "API token secret", |ui| {
                ui.add(theme::input(new_secret).password(true).hint_text(hint));
            })
        },
    );
    pair(
        ui,
        &mut |ui| {
            theme::field(ui, "Datastore", |ui| {
                if datastores.is_empty() {
                    ui.add(theme::input(&mut srv.datastore).hint_text("Name, e.g. BackupStore"));
                } else {
                    egui::ComboBox::from_id_salt("ds")
                        .width(ui.available_width())
                        .height(theme::CONTROL_H)
                        .selected_text(if srv.datastore.is_empty() { "Choose" } else { srv.datastore.as_str() })
                        .show_ui(ui, |ui| {
                            for d in datastores {
                                ui.selectable_value(&mut srv.datastore, d.clone(), d);
                            }
                        });
                }
            })
        },
        &mut |ui| {
            theme::field(ui, "Namespace (optional)", |ui| {
                ui.add(theme::input(&mut srv.namespace));
            })
        },
    );

    // Fingerprint: label row with the "get it from the server" action on the right.
    let srv = &mut s.config.server;
    ui.horizontal(|ui| {
        ui.label(RichText::new("Certificate fingerprint").size(12.0).color(MUTED));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if s.fingerprint.is_some() {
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
    ui.add_space(-3.0);
    ui.add(
        theme::input(&mut srv.fingerprint)
            .hint_text("Leave empty if the server has a trusted certificate")
            .font(egui::TextStyle::Monospace),
    );

    ui.add_space(12.0);
    ui.horizontal(|ui| {
        let busy = s.test.is_some();
        if theme::button(ui, Kind::Secondary, Some(glyph::LINK), "Test connection", !busy, 0.0).clicked() {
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
        ui.add_space(4.0);
        let w = ui.available_width();
        ui.allocate_ui_with_layout(vec2(w, theme::CONTROL_H), Layout::left_to_right(Align::Center), |ui| {
            match &s.test_msg {
                Some((ok, msg)) => {
                    theme::dot(ui, if *ok { theme::GREEN } else { theme::RED });
                    ui.add(egui::Label::new(RichText::new(msg).color(if *ok { theme::GREEN } else { theme::RED })).wrap());
                }
                None => {
                    ui.add(egui::Label::new(faint("The token needs the DatastoreBackup role on the datastore.")).wrap());
                }
            }
        });
    });
}

fn folders_form(ui: &mut egui::Ui, s: &mut SettingsState) {
    let left_w = ((ui.available_width() - 24.0) * 0.58).floor();
    let exclude_text = &mut s.exclude_text;
    let b = &mut s.config.backup;
    let keep = KeepOptions {
        acls: &mut b.preserve_acls,
        streams: &mut b.preserve_streams,
        symlinks: &mut b.store_symlinks,
        online_only: &mut b.download_online_only,
        online_limit_mb: b.online_only_limit_mb,
    };
    let sources = &mut b.sources;
    theme::columns2(
        ui,
        left_w,
        24.0,
        |ui| {
            let keep_h = 84.0;
            if sources.is_empty() {
                theme::boxed(ui, Margin::symmetric(14, 12), |ui| {
                    ui.label(muted("No folders yet. Add a folder, or back up every user profile:"));
                    ui.add_space(4.0);
                    if theme::link(ui, r"Add C:\Users").clicked() {
                        sources.push(Source { path: r"C:\Users".into(), archive: "users".into() });
                    }
                });
                keep_options(ui, keep);
                return;
            }
            let mut remove = None;
            let cols = [
                Col { title: "Folder", width: 0.0, right: false },
                Col { title: "Archive name", width: 150.0, right: false },
                Col { title: "", width: 40.0, right: true },
            ];
            let h = (ui.available_height() - keep_h).max(80.0);
            theme::table(ui, "folders", &cols, sources.len(), h, |ui, row, col| {
                let src = &mut sources[row];
                match col {
                    0 => {
                        ui.add(egui::Label::new(RichText::new(&src.path).color(TEXT)).truncate()).on_hover_text(&src.path);
                    }
                    1 => {
                        let hint = src.effective_archive();
                        ui.add(
                            egui::TextEdit::singleline(&mut src.archive)
                                .hint_text(hint)
                                .font(egui::TextStyle::Monospace)
                                .margin(Margin::symmetric(6, 3))
                                .desired_width(ui.available_width()),
                        );
                    }
                    _ => {
                        if theme::icon_button(ui, glyph::DELETE, "Remove this folder").clicked() {
                            remove = Some(row);
                        }
                    }
                }
            });
            if let Some(i) = remove {
                sources.remove(i);
            }
            keep_options(ui, keep);
        },
        |ui| {
            theme::section(ui, "Skip");
            ui.label(faint(r"One pattern per line, e.g. *\Downloads or *.iso"));
            ui.add(
                egui::TextEdit::multiline(exclude_text)
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .margin(Margin::symmetric(8, 6))
                    .font(egui::TextStyle::Monospace),
            );
            ui.add_space(2.0);
            theme::toggle(ui, &mut b.default_excludes, "Skip temp files and caches")
                .on_hover_text("Page file, hibernation file, temp folders, browser caches, recycle bin");
            theme::toggle(ui, &mut b.use_vss, "Use a shadow copy for open files");
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(muted("Parallel uploads"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_sized(vec2(64.0, 26.0), egui::DragValue::new(&mut b.upload_concurrency).range(1..=32));
                });
            });
            ui.add_space(4.0);
            theme::field(ui, "Backup ID on the server", |ui| {
                let hint = agent_common::util::hostname();
                ui.add(theme::input(&mut b.backup_id).hint_text(hint));
            });
        },
    );
}

/// The "Also keep" toggles (borrowed fields of `BackupConfig`, so the other
/// column can keep its own borrows).
struct KeepOptions<'a> {
    acls: &'a mut bool,
    streams: &'a mut bool,
    symlinks: &'a mut bool,
    online_only: &'a mut bool,
    online_limit_mb: u64,
}

/// Windows metadata and cloud-file options, below the folder list.
fn keep_options(ui: &mut egui::Ui, k: KeepOptions) {
    ui.add_space(10.0);
    theme::section(ui, "Also keep");
    egui::Grid::new("keep_options").num_columns(2).spacing(vec2(24.0, 4.0)).show(ui, |ui| {
        theme::toggle(ui, k.acls, "Permissions")
            .on_hover_text("Owner and access control list (ACL) of every file and folder");
        theme::toggle(ui, k.symlinks, "Symlinks and junctions")
            .on_hover_text("Stored as links. Their targets are never followed.");
        ui.end_row();
        theme::toggle(ui, k.streams, "Alternate data streams")
            .on_hover_text("Extra NTFS streams up to 64 KiB each, such as the \"downloaded from the internet\" mark");
        theme::toggle(ui, k.online_only, "Online-only cloud files").on_hover_text(format!(
            "Download OneDrive \"online-only\" files to back them up, then free the space again. \
             Up to {} per backup. Off: they're left out, since their data is in the cloud.",
            format_bytes(k.online_limit_mb.saturating_mul(1024 * 1024))
        ));
        ui.end_row();
    });
}

fn schedule_form(ui: &mut egui::Ui, s: &mut SettingsState) {
    let sc = &mut s.config.schedule;
    theme::toggle(ui, &mut sc.enabled, "Back up automatically");
    ui.add_space(12.0);
    ui.add_enabled_ui(sc.enabled, |ui| {
        let kinds = [ScheduleKind::Daily, ScheduleKind::Weekly, ScheduleKind::Interval];
        theme::section(ui, "Repeat");
        let current = kinds.iter().position(|k| *k == sc.kind).unwrap_or(0);
        if let Some(i) = theme::segmented(ui, &["Every day", "On certain days", "Every few hours"], current) {
            sc.kind = kinds[i];
        }
        ui.add_space(12.0);
        match sc.kind {
            ScheduleKind::Daily | ScheduleKind::Weekly => {
                if sc.kind == ScheduleKind::Weekly {
                    theme::section(ui, "Days");
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        for (name, _) in WEEKDAYS {
                            let on = sc.days.iter().any(|d| d.eq_ignore_ascii_case(name));
                            let label = format!("{}{}", name[..1].to_uppercase(), &name[1..]);
                            if theme::chip(ui, &label, on, 48.0).clicked() {
                                sc.days.retain(|d| !d.eq_ignore_ascii_case(name));
                                if !on {
                                    sc.days.push(name.to_string());
                                }
                            }
                        }
                    });
                    ui.add_space(12.0);
                }
                theme::section(ui, "Time");
                ui.horizontal(|ui| {
                    let valid = chrono::NaiveTime::parse_from_str(sc.time.trim(), "%H:%M").is_ok();
                    let mut edit = theme::input(&mut sc.time).desired_width(70.0).font(egui::TextStyle::Monospace);
                    if !valid {
                        edit = edit.text_color(theme::RED);
                    }
                    ui.add(edit);
                    ui.label(faint("24-hour time, HH:MM"));
                });
            }
            ScheduleKind::Interval => {
                theme::section(ui, "Every");
                ui.horizontal(|ui| {
                    ui.add_sized(vec2(64.0, 26.0), egui::DragValue::new(&mut sc.interval_hours).range(1..=168));
                    ui.label(muted("hours"));
                });
            }
        }
        ui.add_space(14.0);
        theme::section(ui, "When a backup can't run");
        theme::toggle(ui, &mut sc.run_missed, "If the computer was off, back up soon after it starts");
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            theme::toggle(ui, &mut sc.retry_failed, "If a backup fails, try again")
                .on_hover_text("For scheduled backups. Each retry waits twice as long as the one before.");
            ui.add_enabled_ui(sc.retry_failed, |ui| {
                ui.add_space(8.0);
                ui.label(muted("up to"));
                ui.add_sized(vec2(44.0, 24.0), egui::DragValue::new(&mut sc.retry_attempts).range(1..=10));
                ui.label(muted("times, first after"));
                ui.add_sized(vec2(52.0, 24.0), egui::DragValue::new(&mut sc.retry_delay_minutes).range(1..=720));
                ui.label(muted("minutes"));
            });
        });
        ui.add_space(6.0);
        theme::toggle(ui, &mut sc.wake_to_run, "Wake the computer from sleep to back up").on_hover_text(
            "Wakes the computer a minute before a scheduled backup or retry.              Windows only does this if \"Allow wake timers\" is on in the power plan.",
        );
    });
}
