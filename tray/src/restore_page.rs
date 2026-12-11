//! The Restore page: pick a backup, browse its folders, tick files and
//! folders, choose where they go, and let the service restore them.
//!
//! Every restore request is admin-only on the service (it shows every user's
//! files and writes as SYSTEM). An unelevated window asks for approval once
//! (UAC, `elevate::approve`, shared with saving settings); the service then
//! accepts restore requests from this window's process until it is hidden or exits.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Local};
use eframe::egui::{self, RichText, vec2};

use agent_common::ipc::{
    self, EntryType, Request, Response, RestoreEntry, RestoreRequest, RestoreTarget, SnapshotSummary,
};
use agent_common::state::Outcome;
use agent_common::util::format_bytes;

use super::{App, Pending, Snap, elide_start, outcome_color, page_header};
use crate::theme::{self, Col, FAINT, Kind, MUTED, TEXT, faint, glyph, muted};
use crate::timefmt::{absolute, thousands};

/// `--demo`: answer from made-up data (set from `Shared::demo`).
static DEMO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Height kept below the file table for the destination and options.
const FOOTER_H: f32 = 74.0;

enum Loaded<T> {
    Ok(T),
    /// The service refused: this window isn't elevated or approved.
    Denied,
    Err(String),
}

fn call(req: Request) -> Response {
    if DEMO.load(std::sync::atomic::Ordering::Relaxed) {
        std::thread::sleep(std::time::Duration::from_millis(150));
        return crate::shared::demo_response(&req);
    }
    match ipc::call(&req) {
        Ok(r) => r,
        Err(e) => Response::Error { message: e.to_string() },
    }
}

/// Snapshots, and the folder each archive is backed up from.
type SnapshotList = (Vec<SnapshotSummary>, BTreeMap<String, String>);

fn list_snapshots() -> Loaded<SnapshotList> {
    match call(Request::ListSnapshots) {
        Response::Snapshots { snapshots, originals } => Loaded::Ok((snapshots, originals)),
        Response::AccessDenied { .. } => Loaded::Denied,
        Response::Error { message } => Loaded::Err(message),
        _ => Loaded::Err("Unexpected response from the service.".into()),
    }
}

fn browse(time: i64, archive: String, path: String) -> Loaded<Vec<RestoreEntry>> {
    match call(Request::BrowseSnapshot { time, archive, path }) {
        Response::Listing { entries } => Loaded::Ok(entries),
        Response::AccessDenied { .. } => Loaded::Denied,
        Response::Error { message } => Loaded::Err(message),
        _ => Loaded::Err("Unexpected response from the service.".into()),
    }
}

fn local_time(unix: i64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp(unix, 0).map(|t| t.with_timezone(&Local))
}

/// `users.pxar.didx` -> `users`.
fn archive_label(name: &str) -> &str {
    name.strip_suffix(".pxar.didx").unwrap_or(name)
}

#[derive(Default)]
pub(super) struct RestoreUi {
    snapshots: Vec<SnapshotSummary>,
    originals: BTreeMap<String, String>,
    loading: Option<Pending<Loaded<SnapshotList>>>,
    loaded: bool,
    denied: bool,
    error: Option<String>,

    snap: Option<i64>,
    archive: Option<String>,
    /// Folder being shown, as archive path components.
    path: Vec<String>,
    entries: Vec<RestoreEntry>,
    listing: Option<Pending<Loaded<Vec<RestoreEntry>>>>,
    list_error: Option<String>,
    /// Ticked names in the current folder.
    selected: BTreeSet<String>,

    to_original: bool,
    folder: String,
    overwrite: bool,
    permissions: bool,
    /// Waiting for the "replace files in the original location" confirmation.
    confirm: bool,
    starting: Option<Pending<Result<(), String>>>,
    msg: Option<String>,
    elevating: Option<Pending<Result<(), String>>>,
    /// The last restore result was dismissed (by its start time).
    dismissed: Option<chrono::DateTime<chrono::Utc>>,
}

impl RestoreUi {
    fn new() -> Self {
        Self { to_original: true, permissions: true, ..Default::default() }
    }

    fn reload(&mut self, ctx: &egui::Context) {
        self.loading = Some(Pending::spawn(ctx, list_snapshots));
        self.error = None;
    }

    fn open_folder(&mut self, ctx: &egui::Context, path: Vec<String>) {
        let (Some(time), Some(archive)) = (self.snap, self.archive.clone()) else { return };
        self.path = path;
        self.selected.clear();
        self.confirm = false;
        self.entries.clear();
        self.list_error = None;
        let p = self.path.join("/");
        self.listing = Some(Pending::spawn(ctx, move || browse(time, archive, p)));
    }

    fn pick_snapshot(&mut self, ctx: &egui::Context, time: i64) {
        self.snap = Some(time);
        let archives = self.snapshots.iter().find(|s| s.time == time).map(|s| s.archives.clone()).unwrap_or_default();
        // Keep the archive when the new snapshot has it too; prefer one with an original location.
        if self.archive.as_ref().is_none_or(|a| !archives.contains(a)) {
            self.archive = archives
                .iter()
                .find(|a| self.originals.contains_key(*a))
                .or(archives.first())
                .cloned();
            self.path.clear();
        }
        let path = self.path.clone();
        self.open_folder(ctx, path);
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(res) = self.loading.as_ref().and_then(|p| p.take()) {
            self.loading = None;
            self.loaded = true;
            match res {
                Loaded::Ok((snapshots, originals)) => {
                    self.denied = false;
                    self.snapshots = snapshots;
                    self.originals = originals;
                    let keep = self.snap.filter(|t| self.snapshots.iter().any(|s| s.time == *t));
                    match keep.or(self.snapshots.first().map(|s| s.time)) {
                        Some(t) => self.pick_snapshot(ctx, t),
                        None => self.snap = None,
                    }
                }
                Loaded::Denied => self.denied = true,
                Loaded::Err(e) => self.error = Some(e),
            }
        }
        if let Some(res) = self.listing.as_ref().and_then(|p| p.take()) {
            self.listing = None;
            match res {
                Loaded::Ok(entries) => self.entries = entries,
                Loaded::Denied => self.denied = true,
                Loaded::Err(e) => self.list_error = Some(e),
            }
        }
        if let Some(res) = self.starting.as_ref().and_then(|p| p.take()) {
            self.starting = None;
            match res {
                Ok(()) => {
                    self.selected.clear();
                    self.msg = None;
                }
                Err(e) => self.msg = Some(e),
            }
        }
        if let Some(res) = self.elevating.as_ref().and_then(|p| p.take()) {
            self.elevating = None;
            match res {
                // Approved: this window may restore now.
                Ok(()) => {
                    self.denied = false;
                    self.loaded = false;
                    self.reload(ctx);
                }
                Err(e) => self.msg = Some(e),
            }
        }
    }

    fn can_original(&self) -> bool {
        self.archive.as_ref().is_some_and(|a| self.originals.contains_key(a))
    }

    fn request(&self) -> Option<RestoreRequest> {
        let paths: Vec<String> = if self.selected.is_empty() {
            vec![self.path.join("/")]
        } else {
            self.selected.iter().map(|n| self.path.iter().chain([n]).cloned().collect::<Vec<_>>().join("/")).collect()
        };
        let target = if self.to_original && self.can_original() {
            RestoreTarget::Original
        } else {
            RestoreTarget::Folder { path: self.folder.trim().to_string() }
        };
        Some(RestoreRequest {
            time: self.snap?,
            archive: self.archive.clone()?,
            paths,
            target,
            overwrite: self.overwrite,
            permissions: self.permissions,
        })
    }

    fn start(&mut self, ctx: &egui::Context) {
        let Some(req) = self.request() else { return };
        self.confirm = false;
        self.starting = Some(Pending::spawn(ctx, move || match call(Request::StartRestore(req)) {
            Response::Ok => Ok(()),
            Response::Error { message } | Response::AccessDenied { message } => Err(message),
            _ => Err("Unexpected response from the service.".into()),
        }));
    }
}

/// A folder name in the file list: plain text that opens the folder when
/// clicked, orange and underlined on hover.
fn folder_name(ui: &mut egui::Ui, name: &str) -> egui::Response {
    let resp = ui.add(egui::Label::new(RichText::new(name).color(TEXT)).truncate().sense(egui::Sense::click()));
    if resp.hovered() {
        let r = resp.rect;
        ui.painter().rect_filled(r, 0, theme::BG);
        ui.painter().text(r.left_center(), egui::Align2::LEFT_CENTER, name, egui::FontId::proportional(theme::BODY), theme::ORANGE_HOVER);
        ui.painter().hline(r.x_range(), r.bottom() - 2.0, egui::Stroke::new(1.0, theme::ORANGE_HOVER));
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Open this folder")
}

impl App {
    pub(super) fn restore_page(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        let ctx = ui.ctx().clone();
        let (hwnd, demo) = {
            let s = self.shared.lock().unwrap();
            (s.hwnd, s.demo)
        };
        DEMO.store(demo, std::sync::atomic::Ordering::Relaxed);
        let r = self.restore.get_or_insert_with(RestoreUi::new);
        if !r.loaded && r.loading.is_none() {
            r.reload(&ctx);
        }
        r.poll(&ctx);

        let status = snap.status.as_ref();
        let running = status.and_then(|s| s.restore.clone());
        let busy = running.is_some() || snap.running() || r.starting.is_some();
        let can_original = r.can_original();
        // The user's choice is kept; it only applies where the archive has one.
        let to_original = r.to_original && can_original;
        let orig_path = r.archive.as_ref().and_then(|a| r.originals.get(a)).cloned().unwrap_or_default();
        let browsing = !r.denied && r.error.is_none() && r.snap.is_some();
        let label = match (r.selected.len(), r.path.is_empty()) {
            (0, true) => "Restore everything".to_string(),
            (0, false) => "Restore this folder".to_string(),
            (1, _) => "Restore 1 item".to_string(),
            (n, _) => format!("Restore {n} items"),
        };
        let ready = browsing
            && !busy
            && !r.confirm
            && r.listing.is_none()
            && r.list_error.is_none()
            && (to_original || !r.folder.trim().is_empty());

        let mut refresh = false;
        let mut go = false;
        page_header(ui, None, "Restore", "Pick a backup, then the files to get back.", |ui| {
            if browsing {
                go = theme::button(ui, Kind::Primary, Some(glyph::PLAY), &label, ready, 0.0).clicked();
                ui.add_space(4.0);
            }
            if !r.denied {
                refresh = theme::icon_button(ui, glyph::REFRESH, "Reload the list of backups").clicked();
            }
        });
        if refresh {
            r.reload(&ctx);
        }
        let mut start = false;
        if go {
            if r.overwrite && to_original {
                r.confirm = true;
            } else {
                start = true;
            }
        }

        // Running or finished restore.
        if let Some(p) = &running {
            let mut cancel = false;
            let body = format!(
                "{} files, {} written{}  {}",
                thousands(p.stats.files),
                format_bytes(p.stats.bytes),
                if p.stats.skipped > 0 { format!(", {} left as they were", thousands(p.stats.skipped)) } else { String::new() },
                elide_start(&p.current_path, 60)
            );
            theme::banner(ui, theme::ORANGE, &format!("Restoring to {}", p.target), &body, |ui| {
                cancel = theme::button(ui, Kind::Danger, Some(glyph::STOP), "Cancel", true, 0.0).clicked();
            });
            if cancel {
                if let Err(e) = super::command(Request::Cancel) {
                    r.msg = Some(e);
                }
            }
            ui.add_space(10.0);
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        } else if let Some(last) = status.and_then(|s| s.last_restore.clone()).filter(|l| r.dismissed != Some(l.started)) {
            let title = match last.outcome {
                Outcome::Success => format!("Restored to {}", last.target),
                Outcome::Warning => format!("Restored to {}, with problems", last.target),
                Outcome::Cancelled => "Restore cancelled".to_string(),
                Outcome::Failed => "The restore failed".to_string(),
            };
            let mut dismiss = false;
            theme::banner(ui, outcome_color(last.outcome), &title, &last.message, |ui| {
                dismiss = theme::button(ui, Kind::Ghost, None, "Dismiss", true, 0.0).clicked();
            });
            if dismiss {
                r.dismissed = Some(last.started);
            }
            ui.add_space(10.0);
        }
        if let Some(msg) = r.msg.clone() {
            let mut dismiss = false;
            theme::banner(ui, theme::AMBER, &msg, "", |ui| {
                dismiss = theme::button(ui, Kind::Ghost, None, "Dismiss", true, 0.0).clicked();
            });
            if dismiss {
                r.msg = None;
            }
            ui.add_space(10.0);
        }
        if r.confirm {
            let (mut replace, mut back) = (false, false);
            theme::banner(
                ui,
                theme::AMBER,
                "Replace existing files?",
                &format!("Files that are already in {orig_path} are overwritten with the backed-up versions."),
                |ui| {
                    replace = theme::button(ui, Kind::Danger, None, "Replace files", !busy, 0.0).clicked();
                    back = theme::button(ui, Kind::Ghost, None, "Back", true, 0.0).clicked();
                },
            );
            if replace {
                start = true;
            }
            if back {
                r.confirm = false;
            }
            ui.add_space(10.0);
        }

        if r.denied {
            let mut open = false;
            theme::banner(
                ui,
                theme::ORANGE,
                "Restoring needs administrator rights",
                "Backups hold every user's files, and restoring writes them back with full rights. \
                 Windows asks for approval once, then you can restore here until you close this window.",
                |ui| {
                    let label = if r.elevating.is_some() { "Waiting for approval" } else { "Continue" };
                    open = theme::button(ui, Kind::Primary, Some(glyph::ADMIN), label, r.elevating.is_none(), 0.0)
                        .clicked();
                },
            );
            if open {
                r.msg = None;
                r.elevating = Some(Pending::spawn(&ctx, move || crate::elevate::approve(hwnd)));
            }
            return;
        }
        if let Some(err) = r.error.clone() {
            let mut retry = false;
            theme::banner(ui, theme::RED, "Couldn't list the backups", &err, |ui| {
                retry = theme::button(ui, Kind::Secondary, None, "Try again", true, 0.0).clicked();
            });
            if retry {
                r.reload(&ctx);
            }
            return;
        }
        if r.snapshots.is_empty() {
            if r.loading.is_some() || !r.loaded {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(muted("Asking the server for backups"));
                });
            } else {
                ui.label(muted("There are no backups of this computer on the server yet."));
            }
            return;
        }

        let archives = r.snapshots.iter().find(|s| Some(s.time) == r.snap).map(|s| s.archives.clone()).unwrap_or_default();
        let mut pick_snap = None;
        let mut pick_archive = None;
        let mut nav: Option<Vec<String>> = None;

        theme::columns2(
            ui,
            214.0,
            16.0,
            |ui| {
                theme::section(ui, "Backups");
                ui.add_space(2.0);
                let snaps = &r.snapshots;
                let selected = r.snap;
                let cols = [Col { title: "Date", width: 0.0, right: false }, Col { title: "Size", width: 58.0, right: true }];
                let ev = theme::table_select(
                    ui,
                    "restore-snapshots",
                    &cols,
                    snaps.len(),
                    ui.available_height(),
                    |i| Some(snaps[i].time) == selected,
                    |ui, row, col| {
                        let s = &snaps[row];
                        match col {
                            0 => {
                                let when = local_time(s.time).map(absolute).unwrap_or_default();
                                ui.label(RichText::new(when).font(theme::mono(11.5)).color(TEXT));
                            }
                            _ => {
                                ui.label(faint(s.size.map(format_bytes).unwrap_or_default()));
                            }
                        }
                    },
                );
                if let Some(i) = ev.clicked.or(ev.double_clicked) {
                    pick_snap = Some(snaps[i].time);
                }
            },
            |ui| {
                // Archive (one per backed-up folder) and the folder path.
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if archives.len() > 1 {
                        for a in &archives {
                            if theme::chip(ui, archive_label(a), r.archive.as_deref() == Some(a.as_str()), 0.0).clicked() {
                                pick_archive = Some(a.clone());
                            }
                        }
                        ui.add_space(6.0);
                    }
                    let root = r.archive.as_deref().map(archive_label).unwrap_or("Files").to_string();
                    if r.path.is_empty() {
                        if archives.len() <= 1 {
                            ui.label(RichText::new(root).family(theme::medium()).color(TEXT));
                        }
                    } else if theme::link(ui, &root).clicked() {
                        nav = Some(Vec::new());
                    }
                    for (i, part) in r.path.iter().enumerate() {
                        ui.label(faint("›"));
                        if i + 1 == r.path.len() {
                            ui.label(RichText::new(part).family(theme::medium()).color(TEXT));
                        } else if theme::link(ui, part).clicked() {
                            nav = Some(r.path[..=i].to_vec());
                        }
                    }
                });
                ui.add_space(6.0);

                let table_h = (ui.available_height() - FOOTER_H).max(theme::HEAD_H + theme::ROW_H);
                if let Some(err) = r.list_error.clone() {
                    ui.allocate_ui(vec2(ui.available_width(), table_h), |ui| {
                        theme::banner(ui, theme::RED, "Couldn't open this folder", &err, |_| {});
                    });
                } else if r.listing.is_some() {
                    ui.allocate_ui(vec2(ui.available_width(), table_h), |ui| {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(muted("Reading the backup"));
                        });
                        ui.set_min_height(table_h);
                    });
                } else if r.entries.is_empty() {
                    ui.allocate_ui(vec2(ui.available_width(), table_h), |ui| {
                        ui.label(muted("This folder is empty."));
                        ui.set_min_height(table_h);
                    });
                } else {
                    let entries = &r.entries;
                    let selected = &mut r.selected;
                    let cols = [
                        Col { title: "", width: 26.0, right: false },
                        Col { title: "Name", width: 0.0, right: false },
                        Col { title: "Size", width: 78.0, right: true },
                        Col { title: "Modified", width: 128.0, right: false },
                    ];
                    let sel = selected.clone();
                    let ev = theme::table_select(
                        ui,
                        "restore-files",
                        &cols,
                        entries.len(),
                        table_h,
                        |i| sel.contains(&entries[i].name),
                        |ui, row, col| {
                            let e = &entries[row];
                            match col {
                                0 => {
                                    let (g, c) = if sel.contains(&e.name) {
                                        ("\u{E73A}", theme::ORANGE)
                                    } else {
                                        ("\u{E739}", FAINT)
                                    };
                                    ui.label(RichText::new(g).family(theme::icons()).size(14.0).color(c));
                                }
                                1 => {
                                    let icon = match e.kind {
                                        EntryType::Dir => glyph::FOLDER,
                                        EntryType::Link => glyph::LINK,
                                        _ => "\u{E8A5}",
                                    };
                                    ui.label(RichText::new(icon).family(theme::icons()).size(13.0).color(MUTED));
                                    if e.kind == EntryType::Dir {
                                        if folder_name(ui, &e.name).clicked() {
                                            nav = Some(r.path.iter().cloned().chain([e.name.clone()]).collect());
                                        }
                                    } else {
                                        ui.add(egui::Label::new(RichText::new(&e.name).color(TEXT)).truncate());
                                    }
                                }
                                2 => {
                                    if e.kind == EntryType::File {
                                        ui.label(RichText::new(format_bytes(e.size)).font(theme::mono(12.0)).color(MUTED));
                                    }
                                }
                                _ => {
                                    let when = local_time(e.mtime).map(absolute).unwrap_or_default();
                                    ui.label(RichText::new(when).font(theme::mono(12.0)).color(FAINT));
                                }
                            }
                        },
                    );
                    if let Some(i) = ev.double_clicked.filter(|i| entries[*i].kind == EntryType::Dir) {
                        nav = Some(r.path.iter().cloned().chain([entries[i].name.clone()]).collect());
                    } else if let Some(i) = ev.clicked {
                        let name = &entries[i].name;
                        if !selected.remove(name) {
                            selected.insert(name.clone());
                        }
                    }
                }

                // Destination and options.
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    ui.label(muted("Restore to"));
                    let items: &[&str] = if can_original { &["Original location", "Another folder"] } else { &["A folder"] };
                    let current = if to_original { 0 } else { items.len() - 1 };
                    if let Some(i) = theme::segmented(ui, items, current) {
                        if can_original {
                            r.to_original = i == 0;
                        }
                        r.confirm = false;
                    }
                    if to_original {
                        ui.add(egui::Label::new(RichText::new(&orig_path).font(theme::mono(12.0)).color(MUTED)).truncate());
                    } else {
                        // Exact size: the input's margins come on top of a desired width.
                        let w = (ui.available_width() - theme::CONTROL_H - 8.0).max(90.0);
                        ui.add_sized(
                            vec2(w, theme::CONTROL_H),
                            theme::input(&mut r.folder).hint_text(r"D:\Restored").font(egui::TextStyle::Monospace),
                        );
                        if theme::icon_button(ui, glyph::FOLDER, "Choose a folder").clicked() {
                            if let Some(dir) = rfd::FileDialog::new().set_title("Restore into this folder").pick_folder() {
                                r.folder = dir.display().to_string();
                            }
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 18.0;
                    if theme::toggle(ui, &mut r.overwrite, "Replace existing files")
                        .on_hover_text("Off: files that are already there are left alone, and only missing ones come back.")
                        .changed()
                    {
                        r.confirm = false;
                    }
                    theme::toggle(ui, &mut r.permissions, "Restore permissions")
                        .on_hover_text("Owners and access lists (ACLs) as they were backed up");
                });
            },
        );

        if let Some(t) = pick_snap.filter(|t| Some(*t) != r.snap) {
            r.pick_snapshot(&ctx, t);
        } else if let Some(a) = pick_archive {
            r.archive = Some(a);
            r.open_folder(&ctx, Vec::new());
        } else if let Some(path) = nav {
            r.open_folder(&ctx, path);
        }
        if start {
            r.start(&ctx);
        }
    }
}
