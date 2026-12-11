//! Visual theme: near-black chrome, cool charcoal surfaces, 1 px hairlines
//! for structure, small corners, Inter for text and JetBrains Mono for
//! figures, Segoe icon glyphs.
//!
//! Colour has a job: Proxmox orange marks actions, the running state and
//! focus; green / amber / red are status only. Everything else is neutral.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Pos2, Rect, Response,
    RichText, Sense, Shadow, Stroke, StrokeKind, TextStyle, Ui, Vec2, pos2, vec2,
};

// ---------------------------------------------------------------- tokens

/// App bar and status bar: the darkest layer.
pub const CHROME: Color32 = Color32::from_rgb(0x0A, 0x0E, 0x11);
/// Page background.
pub const BG: Color32 = Color32::from_rgb(0x10, 0x14, 0x18);
/// Rail, cards, inputs.
pub const SURF: Color32 = Color32::from_rgb(0x17, 0x1B, 0x1F);
/// Table headers, hovered rows.
pub const SURF2: Color32 = Color32::from_rgb(0x1E, 0x22, 0x26);
/// Selected items, pressed controls.
pub const RAISE: Color32 = Color32::from_rgb(0x29, 0x2E, 0x34);
/// Hairlines: outlines and dividers.
pub const LINE: Color32 = Color32::from_rgb(0x33, 0x39, 0x3E);
/// Quieter dividers between table rows.
pub const SOFT: Color32 = Color32::from_rgb(0x25, 0x29, 0x2E);

pub const TEXT: Color32 = Color32::from_rgb(0xE9, 0xEB, 0xEE);
pub const MUTED: Color32 = Color32::from_rgb(0xA0, 0xA5, 0xAB);
pub const FAINT: Color32 = Color32::from_rgb(0x76, 0x7B, 0x80);

pub const ORANGE: Color32 = Color32::from_rgb(0xE5, 0x70, 0x00);
pub const ORANGE_HOVER: Color32 = Color32::from_rgb(0xF5, 0x82, 0x14);
pub const ORANGE_PRESSED: Color32 = Color32::from_rgb(0xC9, 0x62, 0x00);

pub const GREEN: Color32 = Color32::from_rgb(0x5C, 0xCB, 0x89);
pub const AMBER: Color32 = Color32::from_rgb(0xED, 0xCC, 0x48);
pub const RED: Color32 = Color32::from_rgb(0xF7, 0x5C, 0x61);
pub const OFF: Color32 = Color32::from_rgb(0x6D, 0x72, 0x77);

/// Window close button hover (the Windows caption red).
pub const CLOSE_HOVER: Color32 = Color32::from_rgb(0xC4, 0x2B, 0x1C);

/// Controls (buttons, inputs, chips).
pub const R_CONTROL: u8 = 4;
/// Containers (tables, cards, banners).
pub const R_BOX: u8 = 6;

pub const HAIRLINE: Stroke = Stroke { width: 1.0, color: LINE };

/// Body text size.
pub const BODY: f32 = 13.0;
/// Control height (buttons, single-line inputs).
pub const CONTROL_H: f32 = 30.0;

// ---------------------------------------------------------------- fonts

pub fn medium() -> FontFamily {
    FontFamily::Name("medium".into())
}

pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn mono_medium() -> FontFamily {
    FontFamily::Name("mono-medium".into())
}

/// Segoe Fluent Icons (Windows 11) or Segoe MDL2 Assets (Windows 10).
pub fn icons() -> FontFamily {
    FontFamily::Name("icons".into())
}

pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

fn load_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, bytes: &'static [u8]| {
        fonts.font_data.insert(name.into(), FontData::from_static(bytes).into());
    };
    add("inter", include_bytes!("../assets/fonts/Inter-Regular.ttf"));
    add("inter-medium", include_bytes!("../assets/fonts/Inter-Medium.ttf"));
    add("inter-semibold", include_bytes!("../assets/fonts/Inter-SemiBold.ttf"));
    add("jbmono", include_bytes!("../assets/fonts/JetBrainsMono-Regular.ttf"));
    add("jbmono-medium", include_bytes!("../assets/fonts/JetBrainsMono-Medium.ttf"));

    // egui's own fonts stay at the end of every chain as glyph fallbacks.
    let egui_prop = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let egui_mono = fonts.families.get(&FontFamily::Monospace).cloned().unwrap_or_default();
    let chain = |first: &str, rest: &[String]| {
        let mut v = vec![first.to_string()];
        v.extend(rest.iter().cloned());
        v
    };
    fonts.families.insert(FontFamily::Proportional, chain("inter", &egui_prop));
    fonts.families.insert(medium(), chain("inter-medium", &egui_prop));
    fonts.families.insert(semibold(), chain("inter-semibold", &egui_prop));
    fonts.families.insert(FontFamily::Monospace, chain("jbmono", &egui_mono));
    fonts.families.insert(mono_medium(), chain("jbmono-medium", &egui_mono));

    // Icon glyphs come from the system (not redistributable, present on every Windows 10/11).
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let icon_font = ["SegoeIcons.ttf", "segmdl2.ttf"]
        .iter()
        .find_map(|f| std::fs::read(format!(r"{dir}\Fonts\{f}")).ok());
    let mut icon_chain = Vec::new();
    if let Some(data) = icon_font {
        fonts.font_data.insert("segoe-icons".into(), FontData::from_owned(data).into());
        icon_chain.push("segoe-icons".to_string());
    }
    icon_chain.extend(egui_prop);
    fonts.families.insert(icons(), icon_chain);
    ctx.set_fonts(fonts);
}

// ---------------------------------------------------------------- icon glyphs (Segoe MDL2 code points)

pub mod glyph {
    pub const MINIMIZE: &str = "\u{E921}";
    pub const MAXIMIZE: &str = "\u{E922}";
    pub const RESTORE: &str = "\u{E923}";
    pub const CLOSE: &str = "\u{E8BB}";
    pub const STATUS: &str = "\u{EA18}"; // shield
    pub const HISTORY: &str = "\u{E81C}";
    pub const SERVER: &str = "\u{E968}";
    pub const FOLDER: &str = "\u{E8B7}";
    pub const SCHEDULE: &str = "\u{E787}";
    pub const LOGS: &str = "\u{E8FD}";
    pub const PLAY: &str = "\u{E768}";
    pub const STOP: &str = "\u{E71A}";
    pub const REFRESH: &str = "\u{E72C}";
    pub const ADD: &str = "\u{E710}";
    pub const DELETE: &str = "\u{E74D}";
    pub const LINK: &str = "\u{E71B}";
    pub const RESTORE_FILES: &str = "\u{E777}";
    pub const ADMIN: &str = "\u{E7EF}"; // shield with a person (UAC)
}

// ---------------------------------------------------------------- style

pub fn apply(ctx: &egui::Context) {
    load_fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(11.5)),
            (TextStyle::Body, FontId::proportional(BODY)),
            (TextStyle::Button, FontId::proportional(BODY)),
            (TextStyle::Heading, FontId::new(19.0, medium())),
            (TextStyle::Monospace, FontId::monospace(12.0)),
        ]
        .into();

        let s = &mut style.spacing;
        s.item_spacing = vec2(8.0, 6.0);
        s.button_padding = vec2(10.0, 4.0);
        s.interact_size = vec2(40.0, 26.0);
        s.window_margin = Margin::same(8);
        s.menu_margin = Margin::same(4);
        s.combo_width = 160.0;
        s.text_edit_width = 280.0;
        s.icon_width = 14.0;
        s.icon_width_inner = 8.0;
        s.icon_spacing = 7.0;
        // Overlay scroll bars: they appear over the content on hover and never
        // take layout width (a table's bar would otherwise sit outside its box).
        s.scroll = egui::style::ScrollStyle { bar_width: 6.0, floating_width: 3.0, ..egui::style::ScrollStyle::floating() };

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.override_text_color = None;
        v.panel_fill = BG;
        v.window_fill = SURF2;
        v.faint_bg_color = SURF;
        v.extreme_bg_color = SURF;
        v.text_edit_bg_color = Some(SURF);
        v.code_bg_color = SURF;
        v.window_stroke = HAIRLINE;
        v.window_corner_radius = CornerRadius::same(R_BOX);
        v.menu_corner_radius = CornerRadius::same(R_BOX);
        v.window_shadow = Shadow { offset: [0, 8], blur: 20, spread: 0, color: Color32::from_black_alpha(110) };
        v.popup_shadow = v.window_shadow;
        v.hyperlink_color = ORANGE;
        v.warn_fg_color = AMBER;
        v.error_fg_color = RED;
        v.selection.bg_fill = ORANGE.gamma_multiply(0.35);
        v.selection.stroke = Stroke::new(1.0, ORANGE);
        v.slider_trailing_fill = true;
        v.striped = false;
        v.text_cursor.stroke = Stroke::new(1.5, ORANGE);
        v.button_frame = true;

        let radius = CornerRadius::same(R_CONTROL);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURF;
        w.noninteractive.weak_bg_fill = SURF;
        w.noninteractive.bg_stroke = Stroke::new(1.0, SOFT);
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        w.noninteractive.corner_radius = radius;
        for (state, fill, line) in [
            (&mut w.inactive, SURF, LINE),
            (&mut w.hovered, SURF2, Color32::from_rgb(0x4A, 0x51, 0x57)),
            (&mut w.active, RAISE, Color32::from_rgb(0x4A, 0x51, 0x57)),
            (&mut w.open, SURF2, LINE),
        ] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::new(1.0, line);
            state.fg_stroke = Stroke::new(1.5, TEXT);
            state.corner_radius = radius;
            state.expansion = 0.0;
        }
    });
}

// ---------------------------------------------------------------- text helpers

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED)
}

pub fn faint(text: impl Into<String>) -> RichText {
    RichText::new(text).color(FAINT).size(12.0)
}

/// Figures, times and paths.
pub fn figure(text: impl Into<String>) -> RichText {
    RichText::new(text).font(mono(12.5)).color(TEXT)
}

fn text_width(ui: &Ui, text: &str, font: &FontId) -> f32 {
    ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font.clone(), TEXT).size().x)
}

fn focus_ring(ui: &Ui, resp: &Response, rect: Rect, radius: u8) {
    if resp.has_focus() {
        ui.painter().rect_stroke(rect.expand(2.0), CornerRadius::same(radius + 2), Stroke::new(1.0, ORANGE), StrokeKind::Outside);
    }
}

// ---------------------------------------------------------------- buttons

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Filled orange: the one main action on a page.
    Primary,
    /// Hairline outline: everything else.
    Secondary,
    /// Outline that turns red on hover: stop / remove.
    Danger,
    /// No frame until hovered.
    Ghost,
}

/// Button with an optional leading icon glyph. `width = 0` sizes to content.
pub fn button(ui: &mut Ui, kind: Kind, icon: Option<&str>, text: &str, enabled: bool, width: f32) -> Response {
    let font = FontId::new(BODY, medium());
    let icon_font = FontId::new(13.0, icons());
    let icon_w = if icon.is_some() { 13.0 + 7.0 } else { 0.0 };
    let content_w = icon_w + text_width(ui, text, &font);
    let w = if width > 0.0 { width } else { content_w + 24.0 };
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, CONTROL_H), sense);
    let down = enabled && resp.is_pointer_button_down_on();
    let hover = enabled && resp.hovered();
    let (fill, stroke, fg) = match kind {
        _ if !enabled => (Color32::TRANSPARENT, Stroke::new(1.0, SOFT), FAINT),
        Kind::Primary => (
            if down { ORANGE_PRESSED } else if hover { ORANGE_HOVER } else { ORANGE },
            Stroke::NONE,
            Color32::WHITE,
        ),
        Kind::Secondary => (
            if down { RAISE } else if hover { SURF2 } else { Color32::TRANSPARENT },
            Stroke::new(1.0, if hover { Color32::from_rgb(0x4A, 0x51, 0x57) } else { LINE }),
            TEXT,
        ),
        Kind::Danger => (
            if down { RED.gamma_multiply(0.30) } else if hover { RED.gamma_multiply(0.16) } else { Color32::TRANSPARENT },
            Stroke::new(1.0, if hover { RED } else { LINE }),
            if hover { RED } else { TEXT },
        ),
        Kind::Ghost => (if down { RAISE } else if hover { SURF2 } else { Color32::TRANSPARENT }, Stroke::NONE, if hover { TEXT } else { MUTED }),
    };
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(R_CONTROL), fill, stroke, StrokeKind::Inside);
    let mut x = rect.center().x - content_w / 2.0;
    if let Some(g) = icon {
        p.text(pos2(x + 6.5, rect.center().y), Align2::CENTER_CENTER, g, icon_font, fg);
        x += icon_w;
    }
    p.text(pos2(x, rect.center().y), Align2::LEFT_CENTER, text, font, fg);
    focus_ring(ui, &resp, rect, R_CONTROL);
    if enabled { resp.on_hover_cursor(egui::CursorIcon::PointingHand) } else { resp }
}

/// Square icon-only button with a tooltip.
pub fn icon_button(ui: &mut Ui, glyph: &str, tip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(CONTROL_H), Sense::click());
    let hover = resp.hovered();
    if hover {
        ui.painter().rect_filled(rect, CornerRadius::same(R_CONTROL), SURF2);
    }
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::new(14.0, icons()), if hover { TEXT } else { MUTED });
    resp.on_hover_text(tip).on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Inline orange text action.
pub fn link(ui: &mut Ui, text: &str) -> Response {
    let font = FontId::new(BODY, medium());
    let size = vec2(text_width(ui, text, &font), 18.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let color = if resp.hovered() || resp.has_focus() { ORANGE_HOVER } else { ORANGE };
    ui.painter().text(rect.left_center(), Align2::LEFT_CENTER, text, font, color);
    if resp.hovered() {
        ui.painter().hline(rect.x_range(), rect.bottom() - 1.0, Stroke::new(1.0, ORANGE_HOVER));
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

// ---------------------------------------------------------------- controls

/// Sliding toggle (30 x 17) with a label on its right.
pub fn toggle(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let font = FontId::proportional(BODY);
    let w = 30.0 + 10.0 + text_width(ui, label, &font);
    let (rect, mut resp) = ui.allocate_exact_size(vec2(w, 22.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    let enabled = ui.is_enabled();
    let t = ui.ctx().animate_bool_with_time(resp.id, *on, 0.12);
    let track = Rect::from_min_size(pos2(rect.left(), rect.center().y - 8.5), vec2(30.0, 17.0));
    let p = ui.painter();
    let fill = if *on { ORANGE } else { SURF2 };
    p.rect(track, CornerRadius::same(9), fill, Stroke::new(1.0, if *on { ORANGE } else { LINE }), StrokeKind::Inside);
    let knob_x = egui::lerp(track.left() + 8.5..=track.right() - 8.5, t);
    p.circle_filled(pos2(knob_x, track.center().y), 5.5, if *on { Color32::WHITE } else { MUTED });
    p.text(
        pos2(track.right() + 10.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        if enabled { TEXT } else { FAINT },
    );
    focus_ring(ui, &resp, track, 9);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Outlined chip; filled and brighter when selected.
pub fn chip(ui: &mut Ui, text: &str, selected: bool, min_w: f32) -> Response {
    let font = FontId::new(12.5, medium());
    let w = (text_width(ui, text, &font) + 22.0).max(min_w);
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 26.0), Sense::click());
    let enabled = ui.is_enabled();
    let hover = enabled && resp.hovered();
    let (fill, stroke, fg) = if selected {
        (RAISE, Stroke::new(1.0, Color32::from_rgb(0x5A, 0x61, 0x68)), TEXT)
    } else if hover {
        (SURF2, HAIRLINE, TEXT)
    } else {
        (Color32::TRANSPARENT, HAIRLINE, MUTED)
    };
    let fg = if enabled { fg } else { FAINT };
    ui.painter().rect(rect, CornerRadius::same(R_CONTROL), fill, stroke, StrokeKind::Inside);
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, font, fg);
    focus_ring(ui, &resp, rect, R_CONTROL);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Segmented control: a row of chips, one selected. Returns the clicked index.
pub fn segmented(ui: &mut Ui, items: &[&str], selected: usize) -> Option<usize> {
    let mut clicked = None;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for (i, item) in items.iter().enumerate() {
            if chip(ui, item, i == selected, 0.0).clicked() {
                clicked = Some(i);
            }
        }
    });
    clicked
}

/// Single-line input.
pub fn input<'t>(text: &'t mut dyn egui::TextBuffer) -> egui::TextEdit<'t> {
    egui::TextEdit::singleline(text)
        .margin(Margin::symmetric(9, 6))
        .min_size(vec2(0.0, CONTROL_H))
        .desired_width(f32::INFINITY)
        .align(Align2::LEFT_CENTER)
}

// ---------------------------------------------------------------- status marks

/// Filled status dot.
pub fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    paint_dot(ui.painter(), rect.center(), color);
}

pub fn paint_dot(p: &egui::Painter, c: Pos2, color: Color32) {
    p.circle_filled(c, 6.0, color.gamma_multiply(0.18));
    p.circle_filled(c, 3.5, color);
}

/// Opacity for the "live" pulse (0.35..1.0, ~1.4 s period).
pub fn pulse(time: f64) -> f32 {
    let phase = (time * std::f64::consts::TAU / 1.4).sin() as f32;
    0.675 + 0.325 * phase
}

pub fn pulse_dot(ui: &mut Ui, color: Color32, time: f64) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    let a = pulse(time);
    ui.painter().circle_filled(rect.center(), 6.0, color.gamma_multiply(0.22 * a));
    ui.painter().circle_filled(rect.center(), 3.5, color.gamma_multiply(a));
}

/// Status pill: 20 px tall, fully rounded, tinted fill, coloured text. Returns its width.
pub fn pill(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let font = FontId::new(12.0, medium());
    let w = text_width(ui, text, &font) + 16.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same(R_CONTROL), color.gamma_multiply(0.16));
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, font, color);
    resp
}

/// Thin progress bar. `fraction = None` shows an indeterminate sweep.
pub fn progress(ui: &mut Ui, fraction: Option<f32>, height: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let p = ui.painter();
    let r = CornerRadius::same((height / 2.0) as u8);
    p.rect_filled(rect, r, RAISE);
    let fill = match fraction {
        Some(f) => Rect::from_min_size(rect.min, vec2(rect.width() * f.clamp(0.0, 1.0), rect.height())),
        None => {
            let t = ui.input(|i| i.time) as f32;
            let seg = rect.width() * 0.25;
            let x = rect.left() + ((t * 0.6).fract() * (rect.width() + seg)) - seg;
            ui.ctx().request_repaint();
            Rect::from_min_max(pos2(x.max(rect.left()), rect.top()), pos2((x + seg).min(rect.right()), rect.bottom()))
        }
    };
    if fill.width() > 0.0 {
        p.rect_filled(fill, r, ORANGE);
    }
}

// ---------------------------------------------------------------- containers

/// Hairline-outlined box on the surface colour.
pub fn boxed<R>(ui: &mut Ui, margin: Margin, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURF)
        .stroke(HAIRLINE)
        .corner_radius(CornerRadius::same(R_BOX))
        .inner_margin(margin)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Section label: small, medium weight, muted.
pub fn section(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).family(medium()).size(12.0).color(MUTED));
}

/// Field label above its input.
pub fn field(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.label(RichText::new(label).size(12.0).color(MUTED));
    ui.add_space(-3.0);
    add(ui);
    ui.add_space(3.0);
}

/// One KPI cell for [`kpi_strip`].
pub struct Kpi {
    pub label: String,
    pub value: String,
    pub sub: String,
    pub color: Color32,
}

/// Row of key figures in one outlined box, divided by hairlines.
pub fn kpi_strip(ui: &mut Ui, cells: &[Kpi]) {
    let h = 72.0;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    let p = ui.painter();
    p.rect(rect, CornerRadius::same(R_BOX), SURF, HAIRLINE, StrokeKind::Inside);
    let n = cells.len().max(1) as f32;
    let cw = rect.width() / n;
    for (i, c) in cells.iter().enumerate() {
        let x0 = rect.left() + cw * i as f32;
        if i > 0 {
            p.vline(x0, rect.y_range().shrink(12.0), Stroke::new(1.0, SOFT));
        }
        let left = x0 + 14.0;
        let clip = Rect::from_min_max(pos2(x0, rect.top()), pos2(x0 + cw - 8.0, rect.bottom()));
        let p = p.with_clip_rect(clip);
        p.text(pos2(left, rect.top() + 18.0), Align2::LEFT_CENTER, &c.label, FontId::proportional(12.0), MUTED);
        p.text(pos2(left, rect.top() + 39.0), Align2::LEFT_CENTER, &c.value, FontId::new(16.0, mono_medium()), c.color);
        p.text(pos2(left, rect.top() + 58.0), Align2::LEFT_CENTER, &c.sub, FontId::proportional(11.5), FAINT);
    }
}

/// A table column: header text and width (0 = take the rest).
pub struct Col {
    pub title: &'static str,
    pub width: f32,
    pub right: bool,
}

pub const ROW_H: f32 = 34.0;
pub const HEAD_H: f32 = 30.0;

/// Outlined table: header strip, then `rows` rows drawn by `cell(ui, row, col)`.
/// The body scrolls inside the box when it doesn't fit `max_h`.
pub fn table(ui: &mut Ui, id: &str, cols: &[Col], rows: usize, max_h: f32, cell: impl FnMut(&mut Ui, usize, usize)) {
    table_impl(ui, id, cols, rows, max_h, false, |_| false, cell);
}

/// Clicks on the rows of a [`table_select`].
#[derive(Default, Clone, Copy)]
pub struct RowEvents {
    pub clicked: Option<usize>,
    pub double_clicked: Option<usize>,
}

/// [`table`] whose rows can be clicked; `selected(row)` rows are highlighted
/// (RAISE fill with an orange edge, like the rail).
pub fn table_select(
    ui: &mut Ui,
    id: &str,
    cols: &[Col],
    rows: usize,
    max_h: f32,
    selected: impl Fn(usize) -> bool,
    cell: impl FnMut(&mut Ui, usize, usize),
) -> RowEvents {
    table_impl(ui, id, cols, rows, max_h, true, selected, cell)
}

#[allow(clippy::too_many_arguments)]
fn table_impl(
    ui: &mut Ui,
    id: &str,
    cols: &[Col],
    rows: usize,
    max_h: f32,
    selectable: bool,
    selected: impl Fn(usize) -> bool,
    mut cell: impl FnMut(&mut Ui, usize, usize),
) -> RowEvents {
    let mut events = RowEvents::default();
    let w = ui.available_width();
    let fixed: f32 = cols.iter().map(|c| c.width).sum();
    let flex_n = cols.iter().filter(|c| c.width == 0.0).count().max(1) as f32;
    let pad = 14.0;
    let flex_w = ((w - 2.0 * pad - fixed) / flex_n).max(40.0);
    let widths: Vec<f32> = cols.iter().map(|c| if c.width == 0.0 { flex_w } else { c.width }).collect();
    let body_h = (rows as f32 * ROW_H).min((max_h - HEAD_H).max(ROW_H));
    let total = vec2(w, HEAD_H + body_h);
    let (outer, _) = ui.allocate_exact_size(total, Sense::hover());
    let p = ui.painter().clone();
    p.rect(outer, CornerRadius::same(R_BOX), BG, Stroke::NONE, StrokeKind::Inside);
    // Header.
    let head = Rect::from_min_size(outer.min, vec2(w, HEAD_H));
    p.rect_filled(head, CornerRadius { nw: R_BOX, ne: R_BOX, sw: 0, se: 0 }, SURF);
    let mut x = outer.left() + pad;
    for (c, cw) in cols.iter().zip(&widths) {
        let (pos, align) = if c.right { (pos2(x + cw - 8.0, head.center().y), Align2::RIGHT_CENTER) } else { (pos2(x, head.center().y), Align2::LEFT_CENTER) };
        p.text(pos, align, c.title, FontId::new(12.0, medium()), MUTED);
        x += cw;
    }
    p.hline(outer.x_range(), head.bottom() - 0.5, HAIRLINE);
    // Body.
    let body = Rect::from_min_max(pos2(outer.left(), head.bottom()), outer.max);
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body).layout(egui::Layout::top_down(egui::Align::Min)));
    egui::ScrollArea::vertical().id_salt(id).max_height(body_h).auto_shrink([false, false]).show(&mut child, |ui| {
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        let row_w = ui.available_width();
        for r in 0..rows {
            let sense = if selectable { Sense::click() } else { Sense::hover() };
            let (row, resp) = ui.allocate_exact_size(vec2(row_w, ROW_H), sense);
            // By position, not `resp.hovered()`: a link in a cell (a folder
            // name) takes the hover from the row, which made the highlight flicker.
            let hovered = ui.rect_contains_pointer(row);
            if selected(r) {
                ui.painter().rect_filled(row, 0, RAISE);
                ui.painter().rect_filled(Rect::from_min_size(row.min, vec2(2.5, ROW_H)), 0, ORANGE);
            } else if hovered {
                ui.painter().rect_filled(row, 0, SURF);
            }
            if selectable && hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if resp.double_clicked() {
                events.double_clicked = Some(r);
            } else if resp.clicked() {
                events.clicked = Some(r);
            }
            if r + 1 < rows {
                ui.painter().hline(row.x_range(), row.bottom() - 0.5, Stroke::new(1.0, SOFT));
            }
            let mut x = row.left() + pad;
            for (ci, (c, cw)) in cols.iter().zip(&widths).enumerate() {
                let cell_rect = Rect::from_min_size(pos2(x, row.top()), vec2(cw - 8.0, ROW_H));
                let layout = if c.right {
                    egui::Layout::right_to_left(egui::Align::Center)
                } else {
                    egui::Layout::left_to_right(egui::Align::Center)
                };
                let mut cui = ui.new_child(egui::UiBuilder::new().max_rect(cell_rect).layout(layout));
                cui.set_clip_rect(cell_rect.intersect(ui.clip_rect()));
                cui.spacing_mut().item_spacing = vec2(8.0, 0.0);
                if selectable {
                    // Selectable text would take the pointer from the row: the
                    // highlight dropped and a click on the text selected text
                    // instead of the row.
                    cui.style_mut().interaction.selectable_labels = false;
                }
                cell(&mut cui, r, ci);
                x += cw;
            }
        }
    });
    p.rect_stroke(outer, CornerRadius::same(R_BOX), HAIRLINE, StrokeKind::Inside);
    events
}

/// Message strip with a coloured left edge (info, warning or error).
pub fn banner(ui: &mut Ui, color: Color32, title: &str, body: &str, add_actions: impl FnOnce(&mut Ui)) {
    let resp = egui::Frame::new()
        .fill(color.gamma_multiply(0.08))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.45)))
        .corner_radius(CornerRadius::same(R_BOX))
        .inner_margin(Margin { left: 16, right: 12, top: 10, bottom: 10 })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let text_w = (ui.available_width() - 190.0).max(200.0);
                ui.vertical(|ui| {
                    ui.set_width(text_w);
                    ui.label(RichText::new(title).family(medium()).color(TEXT));
                    if !body.is_empty() {
                        ui.add(egui::Label::new(muted(body)).wrap());
                    }
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), add_actions);
            });
        });
    let r = resp.response.rect;
    ui.painter().rect_filled(
        Rect::from_min_size(r.min, vec2(3.0, r.height())),
        CornerRadius { nw: R_BOX, sw: R_BOX, ne: 0, se: 0 },
        color,
    );
}

/// Split the remaining space into two top-aligned columns of full height.
pub fn columns2(ui: &mut Ui, left_width: f32, gap: f32, left: impl FnOnce(&mut Ui), right: impl FnOnce(&mut Ui)) {
    let h = ui.available_height();
    let rw = (ui.available_width() - left_width - gap).max(100.0);
    let spacing = ui.spacing().item_spacing;
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing = vec2(0.0, spacing.y);
        ui.allocate_ui_with_layout(vec2(left_width, h), egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing = spacing;
            ui.set_min_size(vec2(left_width, h));
            left(ui);
        });
        ui.add_space(gap);
        ui.allocate_ui_with_layout(vec2(rw, h), egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.spacing_mut().item_spacing = spacing;
            ui.set_min_size(vec2(rw, h));
            right(ui);
        });
    });
}
