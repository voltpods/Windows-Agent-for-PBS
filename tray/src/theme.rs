//! Visual theme: warm charcoal surfaces, Proxmox orange, no outlines.
//!
//! Separation comes from tonal fills (ground < surface < raised), never from
//! strokes. Orange is reserved for actions, the running state and focus.

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Rect, Response, RichText,
    Sense, Shadow, Stroke, TextStyle, Ui, Vec2, pos2, vec2,
};

pub const GROUND: Color32 = Color32::from_rgb(0x17, 0x18, 0x1A);
pub const SURFACE: Color32 = Color32::from_rgb(0x20, 0x21, 0x24);
pub const RAISED: Color32 = Color32::from_rgb(0x2A, 0x2B, 0x2F);
pub const HOVER: Color32 = Color32::from_rgb(0x33, 0x34, 0x39);
pub const PRESSED: Color32 = Color32::from_rgb(0x3D, 0x3E, 0x44);

pub const TEXT: Color32 = Color32::from_rgb(0xEC, 0xEC, 0xEE);
pub const MUTED: Color32 = Color32::from_rgb(0x9B, 0x9C, 0xA3);
pub const FAINT: Color32 = Color32::from_rgb(0x6B, 0x6C, 0x73);

pub const ORANGE: Color32 = Color32::from_rgb(0xE5, 0x70, 0x00);
pub const ORANGE_HOVER: Color32 = Color32::from_rgb(0xF5, 0x82, 0x14);
pub const ORANGE_PRESSED: Color32 = Color32::from_rgb(0xC9, 0x62, 0x00);

pub const GREEN: Color32 = Color32::from_rgb(0x4F, 0xB2, 0x6E);
pub const AMBER: Color32 = Color32::from_rgb(0xD0, 0x9A, 0x3A);
pub const RED: Color32 = Color32::from_rgb(0xE5, 0x54, 0x4B);

pub const RADIUS: u8 = 8;

/// Semibold family name (falls back to regular if Segoe UI is unavailable).
pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn heading(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).family(semibold()).size(size).color(TEXT)
}

pub fn muted(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED)
}

pub fn faint(text: impl Into<String>) -> RichText {
    RichText::new(text).color(FAINT).size(12.0)
}

fn load_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let dir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let read = |name: &str| std::fs::read(format!(r"{dir}\Fonts\{name}")).ok();

    let regular = read("segoeui.ttf");
    let semi = read("seguisb.ttf");
    let mut semibold_chain = Vec::new();
    if let Some(data) = semi {
        fonts.font_data.insert("segoe-sb".into(), FontData::from_owned(data).into());
        semibold_chain.push("segoe-sb".to_string());
    }
    if let Some(data) = regular {
        fonts.font_data.insert("segoe".into(), FontData::from_owned(data).into());
        fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
        semibold_chain.push("segoe".to_string());
    }
    // Keep egui's fonts as glyph fallbacks.
    semibold_chain.extend(fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default());
    semibold_chain.dedup();
    fonts.families.insert(semibold(), semibold_chain);
    ctx.set_fonts(fonts);
}

pub fn apply(ctx: &egui::Context) {
    load_fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(13.5)),
            (TextStyle::Button, FontId::proportional(13.5)),
            (TextStyle::Heading, FontId::new(20.0, semibold())),
            (TextStyle::Monospace, FontId::monospace(12.0)),
        ]
        .into();

        let s = &mut style.spacing;
        s.item_spacing = vec2(8.0, 6.0);
        s.button_padding = vec2(12.0, 5.0);
        s.interact_size = vec2(40.0, 26.0);
        s.window_margin = Margin::same(10);
        s.menu_margin = Margin::same(6);
        s.combo_width = 160.0;
        s.text_edit_width = 280.0;
        s.icon_width = 16.0;
        s.icon_width_inner = 9.0;
        s.scroll = egui::style::ScrollStyle::floating();

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.panel_fill = GROUND;
        v.window_fill = RAISED;
        v.faint_bg_color = SURFACE;
        v.extreme_bg_color = RAISED; // text inputs
        v.code_bg_color = SURFACE;
        v.window_stroke = Stroke::NONE;
        v.window_corner_radius = CornerRadius::same(RADIUS);
        v.menu_corner_radius = CornerRadius::same(RADIUS);
        v.window_shadow = Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(90) };
        v.popup_shadow = v.window_shadow;
        v.hyperlink_color = ORANGE;
        v.warn_fg_color = AMBER;
        v.error_fg_color = RED;
        v.selection.bg_fill = ORANGE.gamma_multiply(0.30);
        v.selection.stroke = Stroke::new(1.5, ORANGE);
        v.slider_trailing_fill = true;
        v.striped = false;
        v.text_cursor.stroke = Stroke::new(2.0, ORANGE);

        let radius = CornerRadius::same(6);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::NONE;
        w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        w.noninteractive.corner_radius = radius;
        for (state, fill) in [(&mut w.inactive, RAISED), (&mut w.hovered, HOVER), (&mut w.active, PRESSED), (&mut w.open, HOVER)] {
            state.bg_fill = fill;
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::NONE;
            state.fg_stroke = Stroke::new(1.5, TEXT);
            state.corner_radius = radius;
            state.expansion = 0.0;
        }
    });
}

/// A borderless, tonal block.
pub fn panel<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    egui::Frame::new()
        .fill(SURFACE)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Label on the left, value on the right.
pub fn row(ui: &mut Ui, label: &str, value: impl Into<egui::WidgetText>) {
    ui.horizontal(|ui| {
        ui.label(muted(label));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add(egui::Label::new(value).truncate());
        });
    });
}

fn focus_ring(ui: &Ui, resp: &Response, rect: Rect) {
    if resp.has_focus() {
        ui.painter().rect_stroke(rect.expand(2.0), CornerRadius::same(RADIUS + 2), Stroke::new(1.5, ORANGE), egui::StrokeKind::Outside);
    }
}

/// Filled orange call-to-action.
pub fn primary_button(ui: &mut Ui, text: &str, enabled: bool, width: f32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 34.0), if enabled { Sense::click() } else { Sense::hover() });
    let fill = if !enabled {
        RAISED
    } else if resp.is_pointer_button_down_on() {
        ORANGE_PRESSED
    } else if resp.hovered() {
        ORANGE_HOVER
    } else {
        ORANGE
    };
    let text_color = if enabled { Color32::WHITE } else { FAINT };
    ui.painter().rect_filled(rect, CornerRadius::same(RADIUS), fill);
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, FontId::new(14.0, semibold()), text_color);
    focus_ring(ui, &resp, rect);
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

/// Quiet filled button for secondary actions.
pub fn secondary_button(ui: &mut Ui, text: &str, enabled: bool, width: f32) -> Response {
    let galley_w = ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), FontId::proportional(13.5), TEXT).size().x);
    let w = if width > 0.0 { width } else { galley_w + 28.0 };
    let h = 34.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(w, h), if enabled { Sense::click() } else { Sense::hover() });
    let fill = if !enabled {
        SURFACE
    } else if resp.is_pointer_button_down_on() {
        PRESSED
    } else if resp.hovered() {
        HOVER
    } else {
        RAISED
    };
    ui.painter().rect_filled(rect, CornerRadius::same(RADIUS), fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        FontId::proportional(13.5),
        if enabled { TEXT } else { FAINT },
    );
    focus_ring(ui, &resp, rect);
    resp
}

/// Text-only button (muted, orange on hover) for navigation.
pub fn text_button(ui: &mut Ui, text: &str) -> Response {
    text_button_colored(ui, text, MUTED)
}

/// Orange text link for an inline action.
pub fn link(ui: &mut Ui, text: &str) -> Response {
    text_button_colored(ui, text, ORANGE)
}

fn text_button_colored(ui: &mut Ui, text: &str, base: Color32) -> Response {
    let font = FontId::proportional(13.5);
    let size = ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font.clone(), TEXT).size());
    let (rect, resp) = ui.allocate_exact_size(size + vec2(4.0, 6.0), Sense::click());
    let color = if resp.hovered() || resp.has_focus() {
        if base == ORANGE { ORANGE_HOVER } else { ORANGE }
    } else {
        base
    };
    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, text, font, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Tab label with an orange underline when selected.
pub fn tab(ui: &mut Ui, text: &str, selected: bool) -> Response {
    let font = FontId::new(13.5, if selected { semibold() } else { FontFamily::Proportional });
    let size = ui.fonts_mut(|f| f.layout_no_wrap(text.to_string(), font.clone(), TEXT).size());
    let (rect, resp) = ui.allocate_exact_size(vec2(size.x + 4.0, size.y + 12.0), Sense::click());
    let color = if selected {
        TEXT
    } else if resp.hovered() {
        ORANGE
    } else {
        MUTED
    };
    ui.painter().text(pos2(rect.center().x, rect.top() + size.y / 2.0 + 2.0), egui::Align2::CENTER_CENTER, text, font, color);
    if selected {
        let line = Rect::from_min_max(pos2(rect.left(), rect.bottom() - 2.5), pos2(rect.right(), rect.bottom()));
        ui.painter().rect_filled(line, CornerRadius::same(1), ORANGE);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Small filled circle used as a status indicator.
pub fn dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

/// Thin progress bar. `fraction = None` shows an indeterminate sweep.
pub fn progress(ui: &mut Ui, fraction: Option<f32>) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(3), RAISED);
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
        p.rect_filled(fill, CornerRadius::same(3), ORANGE);
    }
}

/// Borderless single-line input.
pub fn input<'t>(text: &'t mut dyn egui::TextBuffer) -> egui::TextEdit<'t> {
    egui::TextEdit::singleline(text).margin(Margin::symmetric(8, 5)).desired_width(f32::INFINITY)
}

/// Sidebar navigation entry: filled when selected, with an orange marker.
pub fn nav_item(ui: &mut Ui, text: &str, selected: bool) -> Response {
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 30.0), Sense::click());
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, CornerRadius::same(6), RAISED);
        let bar = Rect::from_min_size(pos2(rect.left(), rect.top() + 7.0), vec2(3.0, rect.height() - 14.0));
        p.rect_filled(bar, CornerRadius::same(2), ORANGE);
    } else if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(6), SURFACE);
    }
    let font = FontId::new(13.5, if selected { semibold() } else { FontFamily::Proportional });
    let color = if selected { TEXT } else { MUTED };
    p.text(pos2(rect.left() + 14.0, rect.center().y), egui::Align2::LEFT_CENTER, text, font, color);
    focus_ring(ui, &resp, rect);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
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

/// Opacity for the single "live" pulse (0.45..1.0, ~1.4 s period).
pub fn pulse(time: f64) -> f32 {
    let phase = (time * std::f64::consts::TAU / 1.4).sin() as f32;
    0.725 + 0.275 * phase
}

/// Status dot that pulses while something is in progress.
pub fn pulse_dot(ui: &mut Ui, color: Color32, time: f64) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
    let a = pulse(time);
    ui.painter().circle_filled(rect.center(), 7.0, color.gamma_multiply(0.18 * a));
    ui.painter().circle_filled(rect.center(), 4.5, color.gamma_multiply(a));
}
