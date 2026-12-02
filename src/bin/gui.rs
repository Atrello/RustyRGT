//! rgt-gui: first GUI version. Shows settings and telemetry and previews
//! changes. It opens the bus with Policy::ReadOnly, so it cannot write a
//! setting. Starts on the simulated card; the real card needs a click.

use eframe::egui;
use rgt::firmware;
use rgt::gpu::{self, GpuType, Kind, Rail, Setting};
use rgt::i2c::{self, Bus, LinuxBus, SimBus};
use rgt::stop;
use rgt::tuner::{Snapshot, Telemetry, Tuner};
use rgt::vr::{Policy, Vr};
use std::collections::BTreeMap;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

type AnyBus = Box<dyn Bus + Send>;

enum Cmd {
    Refresh,
    Poll(bool),
}

enum Msg {
    Connected(GpuType),
    Settings(Snapshot),
    Telemetry(Rail, Telemetry),
    Error(String),
}

fn open(sim: bool) -> Result<AnyBus, String> {
    if sim {
        return Ok(Box::new(SimBus::rdna3()));
    }
    let a = i2c::smu_adapter(None)?;
    let bus = LinuxBus::open(a.number).map_err(|e| format!("/dev/i2c-{}: {e}", a.number))?;
    Ok(Box::new(bus))
}

/// Owns the bus. Any error stops polling, so a failing bus is never hammered.
fn worker(sim: bool, rx: Receiver<Cmd>, tx: Sender<Msg>, ctx: egui::Context) {
    let send = |m| {
        let _ = tx.send(m);
        ctx.request_repaint();
    };
    let mut t = match open(sim)
        .and_then(|b| Tuner::connect(Vr::new(b, Policy::ReadOnly)).map_err(|e| e.to_string()))
    {
        Ok(t) => t,
        Err(e) => return send(Msg::Error(e)),
    };
    send(Msg::Connected(t.gpu));
    let mut polling = false;
    let mut pending = Some(Cmd::Refresh);
    loop {
        match pending.take() {
            Some(Cmd::Refresh) => match t.snapshot() {
                Ok(s) => send(Msg::Settings(s)),
                Err(e) => send(Msg::Error(e.to_string())),
            },
            Some(Cmd::Poll(on)) => polling = on,
            None => {}
        }
        if polling {
            for &r in t.gpu.rails() {
                match t.telemetry(r) {
                    Ok(v) => send(Msg::Telemetry(r, v)),
                    Err(e) => {
                        polling = false;
                        send(Msg::Error(format!("{}: {e}. Polling stopped.", r.name())));
                        break;
                    }
                }
            }
        }
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(c) => pending = Some(c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[derive(Default)]
struct App {
    sim: bool,
    link: Option<(Sender<Cmd>, Receiver<Msg>)>,
    thread: Option<thread::JoinHandle<()>>,
    gpu: Option<GpuType>,
    settings: Snapshot,
    telemetry: BTreeMap<Rail, Telemetry>,
    edits: BTreeMap<Setting, String>,
    polling: bool,
    error: Option<String>,
    show_settings: bool,
    fw: FwPanel,
}

#[derive(Default)]
struct FwPanel {
    typed: String,
    read_steps: bool,
    job: Option<Receiver<String>>,
    result: Option<String>,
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
            Ok(o) if o.status.success() => format!("{action} finished. Reboot to load the change."),
            Ok(o) => format!("{action} FAILED ({}).\n{}", o.status, String::from_utf8_lossy(&o.stderr).trim()),
            Err(e) => format!("{action} could not start: {e}"),
        };
        let _ = tx.send(text);
        ctx.request_repaint();
    });
    rx
}

impl FwPanel {
    fn ui(&mut self, ui: &mut egui::Ui) {
        if let Some(r) = self.job.as_ref().and_then(|j| j.try_recv().ok()) {
            self.result = Some(r);
            self.job = None;
        }
        let st = firmware::Sys::real().status();
        let exe = std::env::current_exe().map(|e| e.with_file_name("rgt")).unwrap_or_else(|_| "rgt".into());
        ui.heading("Compatible GPU firmware");
        ui.label(format!("Override files: {:?}. {}", st.state,
            if st.active() { "The compatible firmware is running." } else { "The running firmware is not the override." }));
        if let Some(r) = &self.result {
            ui.strong(r);
        }
        if self.job.is_some() {
            ui.label("Working. Do not close this window or reboot.");
            return;
        }
        ui.separator();
        if let Err(e) = &st.eligible {
            ui.label(format!("Install is not offered here: {e}."));
        } else if st.state != firmware::State::Installed {
            ui.label(firmware::RISKS);
            ui.strong(firmware::recovery(&exe));
            if ui.button("Copy recovery steps").clicked() {
                ui.ctx().copy_text(firmware::recovery(&exe));
            }
            ui.checkbox(&mut self.read_steps, "I have saved the recovery steps on another device");
            ui.horizontal(|ui| {
                ui.label("Type INSTALL:");
                ui.text_edit_singleline(&mut self.typed);
            });
            let ok = self.read_steps && self.typed == "INSTALL";
            if ui.add_enabled(ok, egui::Button::new("Install (asks for admin password)")).clicked() {
                self.typed.clear();
                self.job = Some(fw_job("install", ui.ctx().clone()));
            }
        }
        if st.state != firmware::State::NotInstalled
            && ui.button("Uninstall, back to stock firmware (asks for admin password)").clicked()
        {
            self.job = Some(fw_job("uninstall", ui.ctx().clone()));
        }
        ui.collapsing("AMD firmware licence", |ui| ui.label(firmware::LICENSE));
    }
}

impl App {
    fn connect(&mut self, sim: bool, ctx: &egui::Context) {
        let (ctx2, (ctx_tx, ctx_rx), (msg_tx, msg_rx)) = (ctx.clone(), channel(), channel());
        self.close(); // releases the bus lock first
        *self = App { sim, link: Some((ctx_tx, msg_rx)), ..Default::default() };
        self.thread = Some(thread::spawn(move || worker(sim, ctx_rx, msg_tx, ctx2)));
    }

    fn close(&mut self) {
        self.link = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }

    fn send(&self, c: Cmd) {
        if let Some((tx, _)) = &self.link {
            let _ = tx.send(c);
        }
    }

    fn drain(&mut self) {
        let Some((_, rx)) = &self.link else { return };
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Connected(g) => self.gpu = Some(g),
                Msg::Settings(s) => self.settings = s,
                Msg::Telemetry(r, t) => {
                    self.telemetry.insert(r, t);
                }
                Msg::Error(e) => {
                    self.polling = false;
                    self.error = Some(e);
                }
            }
        }
    }
}

/// What a typed value would do, using the same limits as the CLI.
fn preview(s: Setting, reg: u16, text: &str, stock: Option<u16>) -> Result<String, String> {
    let v: i64 = gpu::parse_value(text.trim())?;
    let (field, cautions) = gpu::validate(s, v, stock)?;
    let new = (reg & !s.field_mask()) | field;
    let mut out = format!("{} (0x{reg:04X} -> 0x{new:04X})", s.describe(field));
    for c in cautions {
        out += &format!("  warning: {}", c.0);
    }
    Ok(out)
}

impl eframe::App for App {
    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.close();
    }

    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.drain();
        if stop::requested() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint_after(Duration::from_millis(250));
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Simulated card").clicked() {
                    self.connect(true, ctx);
                }
                if ui.button("Connect to real card (reads + page selects)").clicked() {
                    self.connect(false, ctx);
                }
                ui.toggle_value(&mut self.show_settings, "Settings");
                ui.label(match self.gpu {
                    Some(g) => format!("{g}, {}, read-only", if self.sim { "SIMULATED" } else { "real card" }),
                    None => "not connected".into(),
                });
            });
            if self.show_settings {
                egui::ScrollArea::vertical().show(ui, |ui| self.fw.ui(ui));
                return;
            }
            if let Some(e) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            if self.gpu.is_none() {
                return;
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.heading("Settings");
                    if ui.button("Refresh").clicked() {
                        self.send(Cmd::Refresh);
                    }
                });
                ui.label("Typing a value only previews it. This version cannot write.");
                egui::Grid::new("settings").striped(true).show(ui, |ui| {
                    for (&s, &reg) in &self.settings {
                        ui.label(s.label());
                        ui.label(s.describe(reg & s.field_mask()));
                        let text = self.edits.entry(s).or_default();
                        ui.add(egui::TextEdit::singleline(text).desired_width(70.0).hint_text(
                            if s.kind() == Kind::Vid { "mV" } else { "value" },
                        ));
                        if !text.trim().is_empty() {
                            match preview(s, reg, text, Some(reg & s.field_mask())) {
                                Ok(p) => ui.label(p),
                                Err(e) => ui.colored_label(ui.visuals().error_fg_color, e),
                            };
                        }
                        ui.end_row();
                    }
                });
                ui.separator();
                ui.heading("Telemetry");
                if ui.checkbox(&mut self.polling, "Poll about once a second").changed() {
                    self.send(Cmd::Poll(self.polling));
                }
                egui::Grid::new("telemetry").striped(true).show(ui, |ui| {
                    for (r, t) in &self.telemetry {
                        ui.label(r.name());
                        ui.label(format!("{:.0} mV", t.millivolts));
                        ui.label(format!("{:.2} A", t.milliamps / 1000.0));
                        ui.label(format!("{:.2} W", t.watts()));
                        ui.end_row();
                    }
                });
            });
        });
    }
}

fn main() -> eframe::Result {
    stop::install();
    eframe::run_native(
        "RGT (Rust)",
        eframe::NativeOptions::default(),
        Box::new(|cc| {
            let mut app = App::default();
            app.connect(true, &cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_uses_limits_and_keeps_other_bits() {
        let s = Setting::new(Rail::Gfx, Kind::IGain);
        assert!(preview(s, 0x22AB, "680", Some(683)).unwrap().contains("0x22A8"));
        assert!(preview(s, 0x22AB, "4000", None).is_err());
        assert!(preview(s, 0x22AB, "x", Some(683)).is_err());
    }

    #[test]
    fn worker_reads_simulated_card() {
        let (_tx, rx) = channel::<Cmd>();
        let (mtx, mrx) = channel();
        thread::spawn(move || worker(true, rx, mtx, egui::Context::default()));
        assert!(matches!(mrx.recv_timeout(Duration::from_secs(5)), Ok(Msg::Connected(GpuType::Rdna3))));
        match mrx.recv_timeout(Duration::from_secs(5)) {
            Ok(Msg::Settings(s)) => assert_eq!(s.len(), 10),
            _ => panic!("no snapshot"),
        }
    }
}
