//! Card: connect to the card or the simulator, and check the system.

use crate::style::{self, Pal};
use crate::{App, Level};
use eframe::egui::{self, RichText};
use rgt::gpu::{GpuType, Kind, Setting};
use rgt::i2c;
use rgt::power::{self, PowerCap};
use std::sync::mpsc::{channel, Receiver};
use std::thread;

pub(crate) struct Checks {
    pub i2c_dev: bool,
    /// (device, PCI id, PCI slot)
    pub adapter: Result<(String, String, Option<String>), String>,
    pub access: Option<Result<(), String>>,
    pub power: Option<Result<PowerCap, String>>,
    /// Which of the driver's GPU sensors exist.
    pub sensors: Option<Result<String, String>>,
}

#[derive(Default)]
pub(crate) struct CardPage {
    pub checks: Option<Checks>,
    modprobe: Option<Receiver<Result<(), String>>>,
}

/// Read-only look at the system. Opening the device file sends nothing on
/// the bus; it only shows whether permissions allow it.
fn run_checks(connected_real: bool) -> Checks {
    let i2c_dev = std::path::Path::new("/sys/class/i2c-dev").exists();
    let a = i2c::smu_adapter(None);
    let adapter = a.as_ref().map(|a| (format!("/dev/i2c-{}", a.number), a.pci_id(), a.pci_slot())).map_err(|e| e.clone());
    let access = match &adapter {
        Ok((dev, _, _)) if !connected_real => Some(
            std::fs::OpenOptions::new().read(true).write(true).open(dev).map(|_| ()).map_err(|e| e.to_string()),
        ),
        _ => None,
    };
    let slot = adapter.as_ref().ok().and_then(|a| a.2.clone());
    let power = slot.as_ref().map(|s| power::read_cap(s));
    let sensors = slot.as_ref().map(|s| rgt::sensors::find(s).map(|h| h.describe()));
    Checks { i2c_dev, adapter, access, power, sensors }
}

fn row(ui: &mut egui::Ui, p: Pal, ok: Option<bool>, name: &str, value: &str) {
    style::kv(ui, name, value, if ok == Some(false) { p.err } else { p.fg });
}

impl App {
    pub(crate) fn card_ui(&mut self, ui: &mut egui::Ui) {
        let p = style::pal(ui);
        if let Some(r) = self.card_page.modprobe.as_ref().and_then(|j| j.try_recv().ok()) {
            self.card_page.modprobe = None;
            match r {
                Ok(()) => self.log.push(Level::Info, "i2c-dev loaded."),
                Err(e) => self.log.push(Level::Error, format!("Could not load i2c-dev: {e}")),
            }
            self.card_page.checks = None;
        }
        let real = self.connected() && self.sim.is_none();
        if self.card_page.checks.is_none() {
            self.card_page.checks = Some(run_checks(real));
        }
        style::heading(ui, "Card");
        ui.add_space(6.0);
        // Side by side when wide enough, stacked otherwise; neither box ever
        // grows past its share.
        if ui.available_width() >= 760.0 {
            ui.columns(2, |c| {
                let (l, r) = c.split_at_mut(1);
                self.connect_box(&mut l[0], p);
                self.checks_box(&mut r[0], p);
            });
        } else {
            self.connect_box(ui, p);
            ui.add_space(6.0);
            self.checks_box(ui, p);
        }
        if let Some(g) = self.gpu {
            ui.add_space(6.0);
            style::box_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                style::label(ui, "Current values");
                let kinds: Vec<Kind> = [Kind::Vid, Kind::IGain, Kind::LlGain].into_iter().filter(|k| g.settings().iter().any(|s| s.kind() == *k)).collect();
                egui::Grid::new("values").num_columns(kinds.len() + 1).spacing([40.0, 6.0]).show(ui, |ui| {
                    style::label(ui, "Rail");
                    for k in &kinds {
                        style::label(ui, match k {
                            Kind::Vid => "Offset",
                            Kind::IGain => "IGain",
                            Kind::LlGain => "Load-line",
                        });
                    }
                    ui.end_row();
                    for r in g.rails() {
                        ui.label(r.name());
                        for k in &kinds {
                            let s = Setting::new(*r, *k);
                            let t = self.live.get(&s).map(|reg| s.describe(reg & s.field_mask())).unwrap_or_default();
                            ui.label(RichText::new(t).monospace());
                        }
                        ui.end_row();
                    }
                });
            });
        }
    }

    fn connect_box(&mut self, ui: &mut egui::Ui, p: Pal) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "Connect");
            let mut go: Option<Option<GpuType>> = None;
            if self.conn.is_none() {
                ui.horizontal(|ui| {
                    if style::primary(ui, true, "Connect to card").clicked() {
                        go = Some(None);
                    }
                    ui.menu_button("Simulator", |ui| {
                        for g in [GpuType::Rdna3, GpuType::Rdna4] {
                            if ui.button(format!("Simulated {g}")).clicked() {
                                go = Some(Some(g));
                                ui.close_menu();
                            }
                        }
                    });
                });
                style::muted(ui, "Close RGT.py and other I2C tools first. They ignore this program's lock.");
            } else {
                ui.vertical(|ui| {
                    let board = match (self.gpu, self.sim) {
                        (Some(g), Some(_)) => format!("{g}, simulated"),
                        (Some(g), None) => g.to_string(),
                        _ => "Connecting".into(),
                    };
                    row(ui, p, None, "Board", &board);
                    row(ui, p, None, "Device", &self.card);
                    if self.gpu.is_some() {
                        row(ui, p, Some(true), "Controllers", "IDs match");
                        row(ui, p, None, "Backup", "Saved on connect");
                    }
                });
                if style::ghost(ui, true, "Disconnect").clicked() {
                    self.disconnect();
                }
            }
            if let Some(sim) = go {
                self.connect(sim, ui.ctx());
                self.card_page.checks = None;
            }
        });
    }

    fn checks_box(&mut self, ui: &mut egui::Ui, p: Pal) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "System check");
            let Some(c) = &self.card_page.checks else { return };
            let mut load = false;
            ui.vertical(|ui| {
                row(ui, p, Some(c.i2c_dev), "i2c-dev", if c.i2c_dev { "Loaded" } else { "Not loaded" });
                match &c.adapter {
                    Ok((dev, id, _)) => row(ui, p, Some(true), "SMU adapter", &format!("{dev}  {id}")),
                    Err(e) => row(ui, p, Some(false), "SMU adapter", e),
                }
                match &c.access {
                    Some(Ok(())) => row(ui, p, Some(true), "Access", "OK"),
                    Some(Err(e)) => row(ui, p, Some(false), "Access", e),
                    None => {}
                }
                match &c.power {
                    Some(Ok(pc)) => {
                        let d = pc.default.map(|d| format!(", default {d:.0} W")).unwrap_or_default();
                        row(ui, p, None, "Power limit", &format!("{:.0} W{d}", pc.watts));
                    }
                    Some(Err(e)) => row(ui, p, None, "Power limit", &format!("unknown: {e}")),
                    None => {}
                }
                match &c.sensors {
                    Some(Ok(s)) => row(ui, p, None, "GPU sensors", s),
                    Some(Err(e)) => row(ui, p, None, "GPU sensors", &format!("none: {e}")),
                    None => {}
                }
            });
            let (no_dev, permission) = (!c.i2c_dev, matches!(&c.access, Some(Err(e)) if e.contains("ermission")));
            if permission {
                style::muted(ui, "Run: sudo usermod -aG i2c $USER, then log out and in again.");
            }
            ui.horizontal(|ui| {
                if no_dev && self.card_page.modprobe.is_none() {
                    load = ui.button("Load i2c-dev").on_hover_text("Asks for your admin password").clicked();
                }
                if self.card_page.modprobe.is_some() {
                    ui.spinner();
                }
                if style::ghost(ui, true, "Check again").clicked() {
                    self.card_page.checks = None;
                }
            });
            if load {
                // pkexec waits for the password; never on the UI thread.
                let (tx, rx) = channel();
                let ctx = ui.ctx().clone();
                thread::spawn(move || {
                    let r = match std::process::Command::new("pkexec").args(["/usr/bin/modprobe", "i2c-dev"]).status() {
                        Ok(s) if s.success() => Ok(()),
                        Ok(s) => Err(s.to_string()),
                        Err(e) => Err(e.to_string()),
                    };
                    let _ = tx.send(r);
                    ctx.request_repaint();
                });
                self.card_page.modprobe = Some(rx);
            }
        });
    }
}
