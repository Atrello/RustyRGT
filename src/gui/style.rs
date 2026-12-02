//! Look and feel: neutral greys (true black in dark mode), colour only for
//! state (warning, error, ok) and for the graph lines.

use eframe::egui::{self, style::Selection, Color32, CornerRadius, Frame, Margin, RichText, Stroke, Theme, Visuals};

const fn rgb(x: u32) -> Color32 {
    Color32::from_rgb((x >> 16) as u8, (x >> 8) as u8, x as u8)
}

#[derive(Clone, Copy)]
pub struct Pal {
    pub win: Color32,
    pub panel: Color32,
    pub panel2: Color32,
    pub line: Color32,
    pub line2: Color32,
    pub fg: Color32,
    pub muted: Color32,
    pub faint: Color32,
    pub sel: Color32,
    pub sel_fg: Color32,
    pub warn: Color32,
    pub err: Color32,
    pub err_bg: Color32,
    pub ok: Color32,
    pub volts: Color32,
    pub amps: Color32,
    pub watts: Color32,
    pub total: Color32,
}

pub const DARK: Pal = Pal {
    win: rgb(0x0d0d0d),
    panel: rgb(0x141414),
    panel2: rgb(0x1c1c1c),
    line: rgb(0x262626),
    line2: rgb(0x383838),
    fg: rgb(0xe8e8e8),
    muted: rgb(0x8f8f8f),
    faint: rgb(0x5f5f5f),
    sel: rgb(0xe8e8e8),
    sel_fg: rgb(0x0d0d0d),
    warn: rgb(0xe0a840),
    err: rgb(0xff6b6b),
    err_bg: rgb(0x2a1414),
    ok: rgb(0x5cc78a),
    volts: rgb(0x4cc3e0),
    amps: rgb(0xe3b440),
    watts: rgb(0xff7a63),
    total: rgb(0xbdbdbd),
};

pub const LIGHT: Pal = Pal {
    win: rgb(0xf6f6f6),
    panel: rgb(0xffffff),
    panel2: rgb(0xefefef),
    line: rgb(0xdcdcdc),
    line2: rgb(0xc8c8c8),
    fg: rgb(0x141414),
    muted: rgb(0x6b6b6b),
    faint: rgb(0x9c9c9c),
    sel: rgb(0x141414),
    sel_fg: rgb(0xffffff),
    warn: rgb(0x9a5c00),
    err: rgb(0xc22d2d),
    err_bg: rgb(0xfbe6e6),
    ok: rgb(0x1d7f45),
    volts: rgb(0x1590b0),
    amps: rgb(0xb07d00),
    watts: rgb(0xc8432f),
    total: rgb(0x7a7a7a),
};

pub fn pal(ui: &egui::Ui) -> Pal {
    if ui.visuals().dark_mode { DARK } else { LIGHT }
}

fn visuals(p: Pal, dark: bool) -> Visuals {
    let mut v = if dark { Visuals::dark() } else { Visuals::light() };
    v.override_text_color = Some(p.fg);
    v.panel_fill = p.win;
    v.window_fill = p.panel;
    v.window_stroke = Stroke::new(1.0_f32, p.line2);
    v.extreme_bg_color = p.panel2;
    v.faint_bg_color = p.panel;
    v.code_bg_color = p.panel2;
    v.warn_fg_color = p.warn;
    v.error_fg_color = p.err;
    v.hyperlink_color = p.fg;
    v.selection = Selection { bg_fill: p.line2, stroke: Stroke::new(1.0_f32, p.fg) };
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_shadow = egui::epaint::Shadow::NONE;
    v.popup_shadow = egui::epaint::Shadow::NONE;
    let r = CornerRadius::same(6);
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.panel;
    w.noninteractive.weak_bg_fill = p.panel;
    w.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.line);
    w.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.fg);
    for (s, bg, stroke, fg) in [
        (&mut w.inactive, p.panel2, p.line, p.fg),
        (&mut w.hovered, p.line, p.line2, p.fg),
        (&mut w.active, p.line2, p.line2, p.fg),
        (&mut w.open, p.line, p.line2, p.fg),
    ] {
        s.bg_fill = bg;
        s.weak_bg_fill = bg;
        s.bg_stroke = Stroke::new(1.0_f32, stroke);
        s.fg_stroke = Stroke::new(1.0_f32, fg);
        s.corner_radius = r;
        s.expansion = 0.0;
    }
    v
}

/// Installs both themes; the preference picks one.
pub fn install(ctx: &egui::Context) {
    ctx.set_visuals_of(Theme::Dark, visuals(DARK, true));
    ctx.set_visuals_of(Theme::Light, visuals(LIGHT, false));
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 8.0);
        s.spacing.button_padding = egui::vec2(10.0, 5.0);
        s.spacing.interact_size.y = 26.0;
        s.spacing.window_margin = Margin::same(18);
    });
}

pub fn box_frame(p: Pal) -> Frame {
    Frame::new().fill(p.panel).stroke(Stroke::new(1.0_f32, p.line)).corner_radius(8).inner_margin(14)
}

pub fn primary(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    let p = pal(ui);
    let b = egui::Button::new(RichText::new(text).strong().color(p.sel_fg)).fill(p.sel).stroke(Stroke::new(1.0_f32, p.sel));
    ui.add_enabled(enabled, b)
}

pub fn ghost(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    let p = pal(ui);
    ui.add_enabled(enabled, egui::Button::new(RichText::new(text).color(p.muted)).frame(false))
}

pub fn danger(ui: &mut egui::Ui, enabled: bool, text: &str) -> egui::Response {
    let p = pal(ui);
    ui.add_enabled(enabled, egui::Button::new(RichText::new(text).color(p.err)))
}

/// Small uppercase section label.
pub fn label(ui: &mut egui::Ui, text: &str) {
    let p = pal(ui);
    ui.label(RichText::new(text.to_uppercase()).size(11.0).color(p.muted).strong());
}

pub fn heading(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(20.0).strong());
}

pub fn muted(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let p = pal(ui);
    ui.label(RichText::new(text.into()).color(p.muted).size(12.5))
}

/// A coloured dot, for status.
pub fn dot(ui: &mut egui::Ui, c: Color32) {
    let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
    ui.painter().circle_filled(r.center(), 3.5, c);
}

/// A message bar with an optional button on the right; returns true if clicked.
pub fn banner(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32, button: Option<&str>) -> bool {
    let p = pal(ui);
    let mut hit = false;
    Frame::new().fill(bg).stroke(Stroke::new(1.0_f32, if bg == p.win { p.line2 } else { bg })).corner_radius(7).inner_margin(Margin::symmetric(12, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.add(egui::Label::new(RichText::new(text).color(fg)).wrap());
            if let Some(b) = button {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    hit = ghost(ui, true, b).clicked();
                });
            }
        });
    });
    hit
}

/// Segmented control. Returns the picked value if it changed.
pub fn segmented<T: PartialEq + Copy>(ui: &mut egui::Ui, cur: T, opts: &[(T, &str)]) -> Option<T> {
    let p = pal(ui);
    let mut out = None;
    Frame::new().stroke(Stroke::new(1.0_f32, p.line)).corner_radius(7).inner_margin(2).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        // Inside a right-to-left parent the row runs backwards, so the
        // options are added in reverse to read the same either way.
        let rtl = ui.layout().prefer_right_to_left();
        ui.horizontal(|ui| {
            let order: Vec<&(T, &str)> = if rtl { opts.iter().rev().collect() } else { opts.iter().collect() };
            for (v, name) in order {
                let on = *v == cur;
                let t = RichText::new(*name).size(12.5).color(if on { p.fg } else { p.muted });
                let b = egui::Button::new(if on { t.strong() } else { t }).fill(if on { p.panel2 } else { Color32::TRANSPARENT }).stroke(Stroke::NONE);
                if ui.add(b).clicked() && !on {
                    out = Some(*v);
                }
            }
        });
    });
    out
}

/// Width of the name column in key/value rows.
pub const KEY_W: f32 = 110.0;

/// One "name  value" row that never grows wider than the space it has: the
/// value wraps onto more lines instead.
pub fn kv(ui: &mut egui::Ui, name: &str, value: &str, color: Color32) {
    let p = pal(ui);
    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(egui::vec2(KEY_W, 18.0), egui::Layout::left_to_right(egui::Align::Min), |ui| {
            ui.set_width(KEY_W);
            ui.add(egui::Label::new(RichText::new(name).color(p.muted)).truncate());
        });
        ui.add(egui::Label::new(RichText::new(value).color(color)).wrap());
    });
}
