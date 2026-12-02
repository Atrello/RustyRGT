//! Settings: look, monitor, current correction, stock IGain, firmware, about.

use crate::style::{self, Pal};
use crate::{open_path, App, Level};
use eframe::egui::{self, RichText};
use rgt::firmware;
use rgt::gpu::{GpuType, Rail};
use rgt::session;
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver};
use std::thread;

#[derive(Default)]
pub(crate) struct SetPage {
    stock: BTreeMap<Rail, String>,
    power: String,
    fw: FwPanel,
}

#[derive(Default)]
struct FwPanel {
    typed: String,
    read_steps: bool,
    job: Option<Receiver<String>>,
    result: Option<String>,
    status: Option<firmware::Status>,
}

/// Runs the CLI next to this program as root through pkexec, so the GUI
/// itself never has root. The CLI repeats every check.
fn fw_job(action: &'static str, ctx: egui::Context) -> Receiver<String> {
    let (tx, rx) = channel();
    thread::spawn(move || {
        let out = std::env::current_exe()
            .map(|e| e.with_file_name("rgt"))
            .and_then(|exe| std::process::Command::new("pkexec").arg(exe).args(["firmware", action, "--yes"]).output());
        let text = match out {
            Ok(o) if o.status.success() => format!("Firmware {action} finished. Reboot to load the change."),
            Ok(o) => format!("Firmware {action} FAILED ({}). {}", o.status, String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => format!("Firmware {action} could not start: {e}"),
        };
        let _ = tx.send(text);
        ctx.request_repaint();
    });
    rx
}

impl FwPanel {
    fn ui(&mut self, ui: &mut egui::Ui, p: Pal) -> Option<String> {
        let mut done = None;
        if let Some(r) = self.job.as_ref().and_then(|j| j.try_recv().ok()) {
            done = Some(r.clone());
            self.result = Some(r);
            self.job = None;
            self.status = None;
        }
        // Hashing the files is not free: only on open, after a job, or on request.
        let st = self.status.get_or_insert_with(|| firmware::Sys::real().status()).clone();
        let exe = std::env::current_exe().map(|e| e.with_file_name("rgt")).unwrap_or_else(|_| "rgt".into());
        style::label(ui, "Compatible firmware");
        let (ok, text) = match (st.state, st.active()) {
            (_, true) => (true, "Installed and running"),
            (firmware::State::Installed, false) => (false, "Installed, not running yet. Reboot to load it."),
            (firmware::State::Partial, _) => (false, "Partly installed. Uninstall, then install again."),
            (firmware::State::NotInstalled, _) => (false, "Not installed"),
        };
        ui.horizontal_wrapped(|ui| {
            style::dot(ui, if ok { p.ok } else { p.muted });
            ui.label(text);
        });
        if let Some(r) = &self.result {
            ui.label(RichText::new(r).strong());
        }
        if self.job.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Working. Do not close this window or reboot.");
            });
            return done;
        }
        if let Err(e) = &st.eligible {
            style::muted(ui, format!("Install is not offered here: {e}."));
        } else if st.state != firmware::State::Installed {
            ui.collapsing("Install", |ui| {
                ui.label(firmware::RISKS);
                ui.label(RichText::new(firmware::recovery(&exe)).monospace().size(12.0));
                if ui.button("Copy recovery steps").clicked() {
                    ui.ctx().copy_text(firmware::recovery(&exe));
                }
                ui.checkbox(&mut self.read_steps, "I have saved the recovery steps on another device");
                ui.horizontal(|ui| {
                    ui.label("Type INSTALL:");
                    ui.add(egui::TextEdit::singleline(&mut self.typed).desired_width(100.0));
                });
                let ok = self.read_steps && self.typed == "INSTALL";
                if style::primary(ui, ok, "Install (asks for admin password)").clicked() {
                    self.typed.clear();
                    self.job = Some(fw_job("install", ui.ctx().clone()));
                }
            });
        }
        ui.horizontal_wrapped(|ui| {
            if st.state == firmware::State::Installed && ui.button("Copy recovery steps").clicked() {
                ui.ctx().copy_text(firmware::recovery(&exe));
            }
            if st.state != firmware::State::NotInstalled && style::danger(ui, true, "Uninstall, back to stock").on_hover_text("Asks for your admin password").clicked() {
                self.job = Some(fw_job("uninstall", ui.ctx().clone()));
            }
            if style::ghost(ui, true, "Check again").clicked() {
                self.status = None;
            }
        });
        ui.collapsing("AMD firmware licence", |ui| ui.label(RichText::new(firmware::LICENSE).size(12.0)));
        done
    }
}

fn field(ui: &mut egui::Ui, name: &str, add: impl FnOnce(&mut egui::Ui)) {
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(egui::vec2(140.0, 22.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
            ui.set_min_width(140.0);
            ui.label(name);
        });
        add(ui);
    });
}

impl App {
    pub(crate) fn settings_ui(&mut self, ui: &mut egui::Ui) {
        let p = style::pal(ui);
        style::heading(ui, "Settings");
        ui.add_space(6.0);
        ui.columns(2, |c| {
            let (l, r) = c.split_at_mut(1);
            self.general_box(&mut l[0], p);
            self.firmware_box(&mut l[0], p);
            self.correction_box(&mut r[0], p);
            self.about_box(&mut r[0], p);
        });
    }

    fn general_box(&mut self, ui: &mut egui::Ui, p: Pal) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "General");
            let theme = self.cfg.text("theme").unwrap_or_else(|| "system".into());
            field(ui, "Theme", |ui| {
                let opts = [("system", "System"), ("dark", "Dark"), ("light", "Light")];
                if let Some(t) = style::segmented(ui, theme.as_str(), &opts) {
                    self.save_cfg("theme", json!(t));
                }
            });
            let zoom = self.cfg.zoom_percent();
            field(ui, "Size", |ui| {
                let mut z = zoom;
                egui::ComboBox::from_id_salt("zoom").width(90.0).selected_text(format!("{z}%")).show_ui(ui, |ui| {
                    for v in [80, 90, 100, 110, 125, 150, 175, 200] {
                        ui.selectable_value(&mut z, v, format!("{v}%"));
                    }
                });
                if z != zoom {
                    self.save_cfg("ui_zoom", json!(z));
                }
            });
            let hz = self.cfg.polling_hz();
            field(ui, "Monitor rate", |ui| {
                let mut h = hz;
                egui::ComboBox::from_id_salt("hz").width(90.0).selected_text(format!("{h} Hz")).show_ui(ui, |ui| {
                    for v in 1..=5 {
                        ui.selectable_value(&mut h, v, format!("{v} Hz"));
                    }
                });
                if h != hz {
                    self.save_cfg("polling_rate", json!(h));
                }
            });
            let dir = self.cfg.text("profile_directory").unwrap_or_default();
            field(ui, "Profiles", |ui| {
                ui.add(egui::Label::new(RichText::new(if dir.is_empty() { "Not chosen".into() } else { dir.clone() }).monospace().size(12.0).color(p.muted)).truncate());
            });
            ui.horizontal(|ui| {
                ui.add_space(148.0);
                if style::ghost(ui, true, "Change").clicked() {
                    if let Some(d) = rfd::FileDialog::new().pick_folder() {
                        self.save_cfg("profile_directory", json!(d.display().to_string()));
                    }
                }
            });
            let logs = self.mon.log_dir.clone();
            field(ui, "Logs", |ui| {
                ui.add(egui::Label::new(RichText::new(&logs).monospace().size(12.0).color(p.muted)).truncate());
            });
            ui.horizontal(|ui| {
                ui.add_space(148.0);
                if style::ghost(ui, !self.mon.logging, "Change").clicked() {
                    if let Some(d) = rfd::FileDialog::new().pick_folder() {
                        self.mon.log_dir = d.display().to_string();
                        self.save_cfg("log_directory", json!(self.mon.log_dir.clone()));
                    }
                }
            });
        });
        ui.add_space(4.0);
    }

    fn correction_box(&mut self, ui: &mut egui::Ui, p: Pal) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "Current correction");
            let mut on = self.cfg.flag("correct_power_current");
            if ui.checkbox(&mut on, "Correct Core current and power for IGain").changed() {
                self.save_cfg("correct_power_current", json!(on));
            }
            let rgt = self.cfg.rgt_correction();
            field(ui, "Method", |ui| {
                if let Some(m) = style::segmented(ui, rgt, &[(false, "Ratio"), (true, "RGT.py")]) {
                    self.save_cfg("correction_mode", json!(if m { "rgt" } else { "ratio" }));
                }
            });
            style::muted(ui, if rgt {
                "RGT.py's formula: ramps from no correction at 5 W to stock / IGain at the power limit."
            } else {
                "Reading x stock IGain / current IGain, at every load."
            });
            if rgt {
                let driver = match &self.power.read {
                    Some(Ok(c)) => format!("{:.0} W from the driver", c.watts),
                    Some(Err(_)) => "unknown (driver)".into(),
                    None if self.sim.is_some() => "unknown (simulator)".into(),
                    None => "connect to read it".into(),
                };
                field(ui, "Power limit", |ui| {
                    ui.label(&driver);
                });
                field(ui, "Override (W)", |ui| {
                    if self.set_page.power.is_empty() {
                        if let Some(w) = self.cfg.power_override() {
                            self.set_page.power = w.to_string();
                        }
                    }
                    ui.add(egui::TextEdit::singleline(&mut self.set_page.power).desired_width(70.0).font(egui::TextStyle::Monospace).char_limit(6));
                    let t = self.set_page.power.trim().to_string();
                    let parsed: Option<u32> = (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse().ok()).flatten().filter(|w| *w > 0);
                    if ui.add_enabled(parsed.is_some() && parsed != self.cfg.power_override(), egui::Button::new("Save").small()).clicked() {
                        self.save_cfg("power_limit_override_w", json!(parsed));
                    }
                    if self.cfg.power_override().is_some() && ui.button("Use driver").clicked() {
                        self.save_cfg("power_limit_override_w", serde_json::Value::Null);
                        self.set_page.power.clear();
                    }
                    if !t.is_empty() && parsed.is_none() {
                        ui.label(RichText::new("Whole watts above 0").size(12.0).color(p.err));
                    }
                });
                if self.power_limit().is_none() {
                    ui.label(RichText::new("No power limit known, so no correction is applied.").size(12.0).color(p.warn));
                }
            }
            ui.add_space(6.0);
            style::label(ui, "Stock IGain");
            let rails: Vec<Rail> = self.gpu.map(|g| g.rails().to_vec()).unwrap_or_else(|| GpuType::Rdna3.rails().to_vec());
            let sim = self.sim.is_some();
            egui::Grid::new("stock").num_columns(3).spacing([16.0, 6.0]).show(ui, |ui| {
                for r in rails {
                    let saved = self.stock(r);
                    ui.label(r.name());
                    // Only typed text is kept; otherwise the saved value shows.
                    let mut text = self.set_page.stock.get(&r).cloned().unwrap_or_else(|| saved.map(|v| v.to_string()).unwrap_or_default());
                    let resp = ui.add_enabled(!sim, egui::TextEdit::singleline(&mut text).desired_width(70.0).font(egui::TextStyle::Monospace).hint_text("unknown").char_limit(6));
                    if resp.changed() {
                        self.set_page.stock.insert(r, text.clone());
                    }
                    let t = text.trim().to_string();
                    let parsed: Option<u16> = (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse().ok()).flatten().filter(|v| (1..=2047).contains(v));
                    ui.horizontal(|ui| {
                        if !sim && ui.add_enabled(parsed.is_some() && parsed != saved, egui::Button::new("Save").small()).clicked() {
                            if let Some(v) = parsed {
                                match self.cfg.set_stock_igain(r, v) {
                                    Ok(()) => {
                                        self.set_page.stock.remove(&r);
                                        self.log.push(Level::Info, format!("Stock IGain for {} saved: {v}.", r.name()));
                                    }
                                    Err(e) => self.log.push(Level::Error, e),
                                }
                            }
                        }
                        if !t.is_empty() && parsed.is_none() {
                            ui.label(RichText::new("1 to 2047").size(12.0).color(p.err));
                        }
                    });
                    ui.end_row();
                }
            });
            style::muted(ui, if sim { "Read only while the simulator is connected." } else { "First value read from your card. Never written to it." });
        });
        ui.add_space(4.0);
    }

    fn firmware_box(&mut self, ui: &mut egui::Ui, p: Pal) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(r) = self.set_page.fw.ui(ui, p) {
                let level = if r.contains("FAILED") || r.contains("could not") { Level::Error } else { Level::Info };
                self.log.push(level, r);
            }
        });
    }

    fn about_box(&mut self, ui: &mut egui::Ui, p: Pal) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "About");
            egui::Grid::new("about").num_columns(2).spacing([16.0, 6.0]).show(ui, |ui| {
                ui.label(RichText::new("Version").color(p.muted));
                ui.label(env!("CARGO_PKG_VERSION"));
                ui.end_row();
                ui.label(RichText::new("Settings").color(p.muted));
                ui.add(egui::Label::new(RichText::new(session::config_dir().join("settings.json").display().to_string()).monospace().size(12.0)).truncate());
                ui.end_row();
                ui.label(RichText::new("Data").color(p.muted));
                ui.add(egui::Label::new(RichText::new(self.data.display().to_string()).monospace().size(12.0)).truncate());
                ui.end_row();
            });
            if style::ghost(ui, true, "Open data folder").clicked() {
                open_path(&self.data);
            }
        });
    }
}
