//! Tune: every setting of the card on one page. Edits stay local until the
//! review dialog's Write button.

use crate::style::{self, Pal};
use crate::{limits, parse_draft, user_value, App};
use eframe::egui::{self, Key, Modifiers, RichText};
use rgt::gpu::{self, Kind, Setting};
use rgt::profile;

/// What a cell shows under its field.
enum Note {
    None,
    Invalid(String),
    Changed { was: String, warns: Vec<String> },
}

/// A few words for the Tune cell; the review dialog shows the full text.
fn short_warning(w: &str) -> String {
    if w.contains("below stock") {
        "Below stock: weaker current protection".into()
    } else if w.contains("raises voltage") {
        "Raises voltage".into()
    } else if w.contains("disable load-line") {
        "May disable load-line".into()
    } else if w.contains("droop") {
        "More droop under load".into()
    } else {
        w.split_once(": ").map(|x| x.1).unwrap_or(w).to_string()
    }
}

/// Short reason a typed value is refused. Whether it is refused is decided
/// by gpu::validate alone; this only words it.
fn why_invalid(s: Setting, text: &str) -> String {
    let Ok(v) = parse_draft(text) else {
        return if text.trim().is_empty() { "Enter a number".into() } else { "Whole numbers only".into() };
    };
    let (lo, hi) = limits(s);
    if v < lo || v > hi {
        format!("{lo} to {hi}")
    } else if s.kind() == Kind::Vid && v % 5 != 0 {
        "Steps of 5 mV".into()
    } else {
        "Not allowed".into()
    }
}

/// The next value for a step button or arrow key. Voltage snaps to 5 mV.
/// Stops at the ends of the range; typed values are never clamped.
pub(crate) fn stepped(s: Setting, from: i64, up: bool, big: bool) -> i64 {
    let (lo, hi) = limits(s);
    let n = if big { 10 } else { 1 };
    let f = from as i128;
    let v = if s.kind() == Kind::Vid {
        let step = 5 * n as i128;
        if up { f.div_euclid(5) * 5 + step } else { (f + 4).div_euclid(5) * 5 - step }
    } else if up {
        f + n as i128
    } else {
        f - n as i128
    };
    v.clamp(lo as i128, hi as i128) as i64
}

impl App {
    fn note(&self, s: Setting, cur_reg: u16) -> Note {
        let Some(text) = self.drafts.get(&s) else { return Note::None };
        let stock = self.stock(s.rail).filter(|_| s.kind() == Kind::IGain);
        match parse_draft(text).and_then(|v| gpu::validate(s, v, stock)) {
            Err(_) => Note::Invalid(why_invalid(s, text)),
            Ok((f, _)) if f == cur_reg & s.field_mask() => Note::None,
            Ok((_, warns)) => Note::Changed {
                was: s.describe(cur_reg & s.field_mask()),
                warns: warns.into_iter().map(|w| short_warning(&w.0)).collect(),
            },
        }
    }

    fn set_value(&mut self, s: Setting, v: i64) {
        let cur = self.live.get(&s).map(|r| user_value(s, *r));
        if Some(v) == cur {
            self.drafts.remove(&s);
        } else {
            self.drafts.insert(s, v.to_string());
        }
    }

    fn cell(&mut self, ui: &mut egui::Ui, p: Pal, s: Setting, editable: bool) {
        let Some(&reg) = self.live.get(&s) else {
            ui.label("");
            return;
        };
        let cur = user_value(s, reg);
        let id = egui::Id::new(("tune", s.json_key()));
        // Keys for the focused field, taken before the text box sees them.
        let (mut step, mut revert) = (None, false);
        if editable && ui.memory(|m| m.has_focus(id)) {
            ui.input_mut(|i| {
                for (k, up) in [(Key::ArrowUp, true), (Key::ArrowDown, false)] {
                    if i.consume_key(Modifiers::SHIFT, k) {
                        step = Some((up, true));
                    } else if i.consume_key(Modifiers::NONE, k) {
                        step = Some((up, false));
                    }
                }
                revert = i.consume_key(Modifiers::NONE, Key::Escape);
            });
        }
        let note = self.note(s, reg);
        let (lo, hi) = limits(s);
        let tip = match s.kind() {
            Kind::Vid => format!("{lo} to {hi} mV in steps of 5. Up/Down steps, Shift for 10 steps, Esc reverts."),
            _ => {
                let stock = self.stock(s.rail).filter(|_| s.kind() == Kind::IGain).map(|v| format!(" Stock {v}.")).unwrap_or_default();
                format!("{lo} to {hi}.{stock} Register 0x{reg:04X}. Up/Down steps, Shift for 10 steps, Esc reverts.")
            }
        };
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
            ui.horizontal(|ui| {
                let mark = match note {
                    Note::Invalid(_) => Some(p.err),
                    Note::Changed { .. } => Some(p.fg),
                    Note::None => None,
                };
                let (r, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                if let Some(c) = mark {
                    ui.painter().circle_filled(r.center(), 3.0, c);
                }
                let small = |t: &str| egui::Button::new(RichText::new(t).size(15.0).color(p.muted)).frame(false).min_size(egui::vec2(24.0, 26.0));
                if ui.add_enabled(editable, small("−")).on_hover_text("Step down").clicked() {
                    step = Some((false, ui.input(|i| i.modifiers.shift)));
                }
                let mut text = self.drafts.get(&s).cloned().unwrap_or_else(|| cur.to_string());
                let color = match note {
                    Note::Invalid(_) => p.err,
                    _ => p.fg,
                };
                let te = egui::TextEdit::singleline(&mut text)
                    .id(id)
                    .desired_width(76.0)
                    .horizontal_align(egui::Align::RIGHT)
                    .font(egui::TextStyle::Monospace)
                    .text_color(color)
                    .char_limit(24)
                    .margin(egui::vec2(8.0, 5.0));
                let r = ui.add_enabled(editable, te).on_hover_text(&tip);
                if r.changed() {
                    self.drafts.insert(s, text);
                }
                if r.lost_focus() && self.drafts.get(&s).is_some_and(|t| parse_draft(t) == Ok(cur)) {
                    self.drafts.remove(&s);
                }
                if ui.add_enabled(editable, small("+")).on_hover_text("Step up").clicked() {
                    step = Some((true, ui.input(|i| i.modifiers.shift)));
                }
                let unit = match s.kind() {
                    Kind::Vid => "mV",
                    Kind::LlGain => "",
                    Kind::IGain => "",
                };
                ui.add_sized([20.0, 20.0], egui::Label::new(RichText::new(unit).size(12.0).color(p.faint)));
                if self.drafts.contains_key(&s)
                    && ui.add_enabled(editable, egui::Button::new(RichText::new("revert").size(12.0).color(p.faint)).frame(false)).on_hover_text("Revert to the card's value").clicked()
                {
                    revert = true;
                }
            });
            match &note {
                Note::None => {}
                Note::Invalid(m) => {
                    ui.horizontal(|ui| {
                        ui.add_space(36.0);
                        ui.label(RichText::new(m).size(12.0).color(p.err));
                    });
                }
                Note::Changed { was, warns } => {
                    ui.horizontal_wrapped(|ui| {
                        ui.add_space(36.0);
                        ui.label(RichText::new(format!("was {was}")).size(12.0).color(p.muted));
                        for w in warns {
                            ui.label(RichText::new(format!("· {w}")).size(12.0).color(p.warn));
                        }
                    });
                }
            }
        });
        if !editable {
            return;
        }
        if revert {
            self.drafts.remove(&s);
        } else if let Some((up, big)) = step {
            let from = self.drafts.get(&s).and_then(|t| parse_draft(t).ok()).unwrap_or(cur);
            self.set_value(s, stepped(s, from, up, big));
        }
    }

    pub(crate) fn tune_ui(&mut self, ui: &mut egui::Ui) {
        let Some(g) = self.gpu else { return };
        let p = style::pal(ui);
        ui.horizontal(|ui| {
            style::heading(ui, "Tune");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if style::ghost(ui, !self.busy(), "Re-read").on_hover_text("Read every value from the card again (Ctrl+R)").clicked() {
                    self.refresh();
                }
                if style::ghost(ui, !self.live.is_empty(), "Copy as profile").on_hover_text("Copy the card's values as profile JSON").clicked() {
                    ui.ctx().copy_text(profile::snapshot_to_json(&self.live));
                    self.log.push(crate::Level::Info, "Copied the card's values as a profile.");
                }
            });
        });
        if self.reboot_hint {
            ui.add_space(4.0);
            if style::banner(ui, "Core offset changed. A reboot is recommended so the driver reloads and boosting settles.", p.warn, p.win, Some("Dismiss")) {
                self.reboot_hint = false;
            }
        }
        ui.add_space(8.0);
        let kinds: Vec<Kind> = [Kind::Vid, Kind::IGain, Kind::LlGain].into_iter()
            .filter(|k| g.settings().iter().any(|s| s.kind() == *k)).collect();
        let editable = !self.busy() && self.pending.is_none();
        style::box_frame(p).inner_margin(egui::Margin::symmetric(16, 4)).show(ui, |ui| {
            ui.set_width(ui.available_width());
            const RAIL_W: f32 = 90.0;
            let col = ((ui.available_width() - RAIL_W) / kinds.len() as f32).max(250.0);
            let row = |ui: &mut egui::Ui, h: f32, first: &mut dyn FnMut(&mut egui::Ui), cells: &mut dyn FnMut(&mut egui::Ui, usize)| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    ui.allocate_ui_with_layout(egui::vec2(RAIL_W, h), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_min_size(egui::vec2(RAIL_W, h));
                        first(ui)
                    });
                    for i in 0..kinds.len() {
                        ui.allocate_ui_with_layout(egui::vec2(col, h), egui::Layout::top_down(egui::Align::LEFT), |ui| {
                            ui.set_min_size(egui::vec2(col, h));
                            ui.add_space(((h - 30.0) / 2.0).clamp(0.0, 10.0));
                            cells(ui, i)
                        });
                    }
                });
            };
            row(ui, 34.0, &mut |ui| style::label(ui, "Rail"), &mut |ui, i| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(36.0);
                    style::label(ui, match kinds[i] {
                        Kind::Vid => "Voltage offset",
                        Kind::IGain => "IGain",
                        Kind::LlGain => "Load-line gain",
                    })
                });
            });
            for r in g.rails() {
                let y = ui.cursor().top();
                ui.painter().hline(ui.max_rect().x_range(), y, egui::Stroke::new(1.0_f32, p.line));
                let has_note = kinds.iter().any(|k| {
                    let s = Setting::new(*r, *k);
                    self.drafts.contains_key(&s) && self.live.get(&s).is_some_and(|reg| !matches!(self.note(s, *reg), Note::None))
                });
                let h = if has_note { 66.0 } else { 50.0 };
                row(ui, h, &mut |ui| {
                    ui.label(RichText::new(r.name()).strong());
                }, &mut |ui, i| {
                    let s = Setting::new(*r, kinds[i]);
                    if s.location(g).is_some() {
                        self.cell(ui, p, s, editable);
                    }
                });
            }
        });
    }

    /// The bar under Tune with the pending count and Review and write.
    pub(crate) fn tune_bar(&mut self, ctx: &egui::Context) {
        let p = if ctx.style().visuals.dark_mode { style::DARK } else { style::LIGHT };
        egui::TopBottomPanel::bottom("tune-bar").show_separator_line(false)
            .frame(egui::Frame::new().fill(p.win).inner_margin(egui::Margin { left: 22, right: 22, top: 10, bottom: 12 })).show(ctx, |ui| {
            let (changes, bad) = self.wanted();
            ui.horizontal(|ui| {
                match (bad, changes.len()) {
                    (b, _) if b > 0 => ui.label(RichText::new(format!("Fix {b} invalid value{} to continue", if b == 1 { "" } else { "s" })).color(p.err)),
                    (_, 0) => ui.label(RichText::new("No changes").color(p.faint)),
                    (_, n) => ui.label(format!("{n} change{}", if n == 1 { "" } else { "s" })),
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let ok = bad == 0 && !changes.is_empty() && !self.busy() && self.pending.is_none();
                    if style::primary(ui, ok, "Review and write").on_hover_text("Shows every change first (Ctrl+Enter)").clicked() {
                        self.review();
                    }
                    if style::ghost(ui, !self.drafts.is_empty() && !self.busy(), "Discard").clicked() {
                        self.drafts.clear();
                    }
                });
            });
        });
    }
}
