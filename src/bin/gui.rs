//! rgt-gui: the RGT window. All bus access happens in rgt::worker.

use eframe::egui::{self, Color32};
use egui_plot::{Line, Plot, PlotPoints};
use rgt::firmware;
use rgt::gpu::{self, GpuType, Kind, Rail, Setting};
use rgt::i2c::{self, LinuxBus, SimBus};
use rgt::pmbus;
use rgt::session::{self, Why};
use rgt::settings::Settings;
use rgt::stop;
use rgt::telemetry::{correct, Log, DEFAULT_TDC};
use rgt::tuner::{Change, Snapshot, Telemetry};
use rgt::worker::{self, AnyBus, Cmd, Msg, Poll};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

const POINTS: usize = 100;

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Detection,
    Rail(Rail),
    Profiles,
    Telemetry,
    Settings,
}

/// A change waiting for the user's yes.
struct Pending {
    title: String,
    changes: Vec<Change>,
    notes: Vec<String>,
    why: Why,
}

#[derive(Default)]
struct Series {
    t: VecDeque<[f64; 4]>, // time, mV, A, W (corrected)
    last: Option<Instant>,
    now: String,
}

impl Series {
    fn push(&mut self, p: [f64; 4]) {
        self.t.push_back(p);
        while self.t.len() > POINTS {
            self.t.pop_front();
        }
    }
}

struct Tele {
    on: BTreeMap<Rail, bool>,
    tbp: bool,
    tdc: f64,
    full: bool,
    logging: bool,
    log_dir: String,
    log: Option<Log>,
    series: BTreeMap<Rail, Series>,
    total: Series,
    latest: BTreeMap<Rail, (f64, f64)>, // raw W, corrected W
    began: Instant,
    sent: Poll,
}

struct App {
    cfg: Settings,
    sim: bool,
    tab: Tab,
    link: Option<(Sender<Cmd>, Receiver<Msg>)>,
    thread: Option<thread::JoinHandle<()>>,
    card: String,
    gpu: Option<GpuType>,
    live: Snapshot,
    edits: BTreeMap<Setting, i64>,
    pending: Option<Pending>,
    busy: bool,
    reboot_hint: bool,
    info: Option<String>,
    error: Option<String>,
    tele: Tele,
    data: PathBuf,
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

/// Setting value in the units the user edits: mV, or the raw gain field.
fn user_value(s: Setting, reg: u16) -> i64 {
    let f = reg & s.field_mask();
    if s.kind() == Kind::Vid { pmbus::vid_field_to_mv(f) as i64 } else { f as i64 }
}

fn range(s: Setting) -> std::ops::RangeInclusive<i64> {
    match s.kind() {
        Kind::Vid => {
            let (a, b) = gpu::vid_limits(s.rail);
            a as i64..=b as i64
        }
        Kind::IGain => gpu::IGAIN_RANGE.0 as i64..=gpu::IGAIN_RANGE.1 as i64,
        Kind::LlGain => gpu::LL_RANGE.0 as i64..=gpu::LL_RANGE.1 as i64,
    }
}

impl App {
    fn new(cfg: Settings, data: PathBuf) -> Self {
        let log_dir = cfg.text("log_directory").unwrap_or_else(|| data.join("logs").display().to_string());
        let full = cfg.text("logging_rate").is_some_and(|r| r.starts_with("Full"));
        App {
            cfg, sim: false, tab: Tab::Detection, link: None, thread: None, card: String::new(), gpu: None,
            live: Snapshot::new(), edits: BTreeMap::new(), pending: None, busy: false, reboot_hint: false,
            info: None, error: None, data, fw: FwPanel::default(),
            tele: Tele {
                on: BTreeMap::new(), tbp: false, tdc: DEFAULT_TDC, full, logging: false, log_dir, log: None,
                series: BTreeMap::new(), total: Series::default(), latest: BTreeMap::new(),
                began: Instant::now(), sent: Poll::default(),
            },
        }
    }

    fn close(&mut self) {
        if let Some(l) = self.tele.log.take() {
            l.stop();
        }
        self.link = None;
        // The worker finishes its current access, so a write is never cut off.
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.gpu = None;
        self.busy = false;
        self.pending = None;
        self.live.clear();
        self.edits.clear();
        self.tele.on.clear();
        self.tele.series.clear();
        self.tele.latest.clear();
        self.tele.tbp = false;
        self.tele.logging = false;
        self.tele.sent = Poll::default();
    }

    fn connect(&mut self, sim: bool, ctx: &egui::Context) {
        self.close();
        self.error = None;
        self.info = None;
        self.sim = sim;
        self.busy = true;
        let bus: Result<AnyBus, String> = if sim {
            self.card = "Simulated RDNA3 card".into();
            Ok(Box::new(SimBus::rdna3()))
        } else {
            i2c::smu_adapter(None).and_then(|a| {
                self.card = format!("{} at {}, VBIOS {}, /dev/i2c-{}", a.pci_id(), a.pci_slot().unwrap_or_default(), a.vbios(), a.number);
                let b = LinuxBus::open(a.number).map_err(|e| format!("/dev/i2c-{}: {e}", a.number))?;
                let others = b.other_users();
                if !others.is_empty() {
                    return Err(format!("close the other programs using this bus first (PIDs {})", others.join(", ")));
                }
                Ok(Box::new(b) as AnyBus)
            })
        };
        let bus = match bus {
            Ok(b) => b,
            Err(e) => {
                self.busy = false;
                self.error = Some(e);
                return;
            }
        };
        let ((tx, crx), (mtx, rx)) = (channel(), channel());
        let (dir, ctx) = (if sim { self.data.join("simulated") } else { self.data.clone() }, ctx.clone());
        self.thread = Some(thread::spawn(move || worker::run(move || Ok(bus), dir, true, crx, mtx, move || ctx.request_repaint())));
        self.link = Some((tx, rx));
        self.tele.began = Instant::now();
    }

    fn send(&mut self, c: Cmd) {
        if let Some((tx, _)) = &self.link {
            let _ = tx.send(c);
        }
    }

    fn save_cfg(&mut self, key: &str, v: serde_json::Value) {
        if let Err(e) = self.cfg.set(key, v) {
            self.error = Some(e);
        }
    }

    fn drain(&mut self) {
        let mut msgs = Vec::new();
        if let Some((_, rx)) = &self.link {
            while let Ok(m) = rx.try_recv() {
                msgs.push(m);
            }
        }
        for m in msgs {
            match m {
                Msg::Connected { gpu, pages_fixed } => {
                    self.gpu = Some(gpu);
                    if !pages_fixed.is_empty() {
                        self.info = Some(format!("An earlier program left controllers on another page; reset: {pages_fixed:x?}"));
                    }
                }
                Msg::Settings(s) => {
                    self.busy = false;
                    // Keep what the user typed; drop edits that now match the card.
                    self.edits.retain(|k, v| s.get(k).is_some_and(|r| user_value(*k, *r) != *v));
                    for (k, reg) in &s {
                        if k.kind() == Kind::IGain && !self.sim && self.cfg.stock_igain(k.rail).is_none() {
                            let _ = self.cfg.set_stock_igain(k.rail, reg & k.field_mask());
                        }
                    }
                    self.live = s;
                }
                Msg::Planned { title, changes, notes, why } => {
                    self.busy = false;
                    self.edits.clear();
                    self.pending = Some(Pending { title, changes, notes, why });
                }
                Msg::Sample { rail, at, tel } => self.sample(rail, at, tel),
                Msg::Done(t) => {
                    self.info = Some(t);
                    self.error = None;
                }
                Msg::Error(e) => {
                    self.busy = false;
                    self.error = Some(e);
                }
                Msg::Fatal(e) => {
                    self.close();
                    self.tab = Tab::Detection;
                    self.error = Some(e);
                }
            }
        }
    }

    fn sample(&mut self, rail: Rail, at: Instant, tel: Telemetry) {
        let (w, ma) = (tel.watts(), tel.milliamps);
        let (mut cw, mut cma) = (w, ma);
        if self.cfg.flag("correct_power_current") && rail == Rail::Gfx {
            let reg = self.live.get(&Setting::new(Rail::Gfx, Kind::IGain));
            if let (Some(stock), Some(reg)) = (self.cfg.stock_igain(Rail::Gfx), reg) {
                (cw, cma) = correct(w, ma, pmbus::igain(*reg), stock, self.tele.tdc);
            }
        }
        let t = &mut self.tele;
        t.latest.insert(rail, (w, cw));
        let gap = Duration::from_secs_f64(0.9 / self.cfg.polling_hz() as f64);
        let secs = at.saturating_duration_since(t.began).as_secs_f64();
        let s = t.series.entry(rail).or_default();
        if s.last.is_some_and(|l| at.saturating_duration_since(l) < gap) {
            return;
        }
        s.last = Some(at);
        s.push([secs, tel.millivolts, cma / 1000.0, cw]);
        s.now = format!("{:.1} mV   {:.3} A   {:.3} W", tel.millivolts, ma / 1000.0, w);
        if cw != w {
            s.now += &format!("   corrected {:.3} A   {:.3} W", cma / 1000.0, cw);
        }
        if let Some(Err(e)) = t.log.as_mut().map(|l| l.line(secs, rail, tel.millivolts, cma)) {
            t.log = None;
            t.logging = false;
            self.error = Some(format!("log stopped: {e}"));
        }
        // Total once per round, when every rail has been read.
        let rails = self.gpu.map(|g| g.rails()).unwrap_or_default();
        let t = &mut self.tele;
        if t.tbp && rails.last() == Some(&rail) && rails.iter().all(|r| t.latest.contains_key(r)) {
            let (raw, cor) = t.latest.values().fold((0.0, 0.0), |a, v| (a.0 + v.0, a.1 + v.1));
            t.total.push([secs, 0.0, 0.0, cor]);
            t.total.now = if raw == cor { format!("{cor:.3} W") } else { format!("{raw:.3} W   corrected {cor:.3} W") };
        }
    }

    /// What the worker should poll, sent only when it changes.
    fn sync_poll(&mut self) {
        let Some(g) = self.gpu else { return };
        let t = &self.tele;
        let full = t.logging && t.full;
        let p = Poll {
            rails: g.rails().iter().copied().filter(|r| t.tbp || t.on.get(r) == Some(&true)).collect(),
            interval: if full { Duration::from_millis(50) } else { Duration::from_secs_f64(1.0 / self.cfg.polling_hz() as f64) },
            full_log_dir: full.then(|| t.log_dir.clone().into()),
        };
        if p != self.tele.sent {
            self.tele.sent = p.clone();
            self.send(Cmd::Poll(p));
        }
    }

    fn ui(&mut self, ctx: &egui::Context) {
        self.drain();
        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                let mut tabs = vec![(Tab::Detection, "Detection")];
                if let Some(g) = self.gpu {
                    tabs.extend(g.rails().iter().map(|r| (Tab::Rail(*r), r.name())));
                    tabs.extend([(Tab::Profiles, "Profiles"), (Tab::Telemetry, "Telemetry")]);
                }
                tabs.push((Tab::Settings, "Settings"));
                for (t, n) in tabs {
                    ui.selectable_value(&mut self.tab, t, n);
                }
                if self.sim && self.gpu.is_some() {
                    ui.strong("SIMULATED");
                }
                if self.busy {
                    ui.spinner();
                }
            });
        });
        egui::TopBottomPanel::bottom("warn").show(ctx, |ui| {
            if let Some(e) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            if let Some(i) = &self.info {
                ui.label(i);
            }
            ui.colored_label(Color32::from_rgb(220, 60, 60), "WARNING: you can damage your GPU. Confirm every action.");
        });
        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Detection => self.detection(ui),
            Tab::Rail(r) => self.rail(ui, r),
            Tab::Profiles => self.profiles(ui),
            Tab::Telemetry => self.telemetry(ui),
            Tab::Settings => {
                egui::ScrollArea::vertical().show(ui, |ui| self.fw.ui(ui));
            }
        });
        self.confirm(ctx);
        self.sync_poll();
    }

    fn detection(&mut self, ui: &mut egui::Ui) {
        if ui.button("Detect GPU").clicked() {
            self.connect(false, ui.ctx());
        }
        if ui.button("Use simulated card").clicked() {
            self.connect(true, ui.ctx());
        }
        match self.gpu {
            Some(g) => {
                ui.strong(format!("{g} board detected, controller IDs check out."));
                ui.label(&self.card);
            }
            None => {
                ui.label("Close RGT.py and other I2C tools first: they ignore this program's lock.");
                if !std::path::Path::new("/sys/class/i2c-dev").exists()
                    && ui.button("Load the i2c-dev module (asks for admin password)").clicked()
                {
                    match std::process::Command::new("pkexec").args(["/usr/bin/modprobe", "i2c-dev"]).status() {
                        Ok(s) if s.success() => self.info = Some("i2c-dev loaded.".into()),
                        r => self.error = Some(format!("could not load i2c-dev: {r:?}")),
                    }
                }
                ui.label("Permission denied? Run: sudo usermod -aG i2c $USER, then log in again.");
            }
        }
        if self.reboot_hint {
            ui.separator();
            ui.label("The Core voltage offset changed. RGT recommends a reboot so the driver reloads and boosting settles.");
        }
    }

    fn rail(&mut self, ui: &mut egui::Ui, rail: Rail) {
        let Some(g) = self.gpu else { return };
        let rows: Vec<Setting> = g.settings().into_iter().filter(|s| s.rail == rail).collect();
        ui.heading(format!("{} settings", rail.name()));
        egui::Grid::new("rail").num_columns(4).striped(true).show(ui, |ui| {
            for s in &rows {
                let Some(&reg) = self.live.get(s) else { continue };
                let cur = user_value(*s, reg);
                ui.label(s.label());
                ui.label(format!("now {} (0x{reg:04X})", s.describe(reg & s.field_mask())));
                // Only real user edits are stored. Storing the shown value would turn
                // it into an edit as soon as the card's value changed.
                let mut value = self.edits.get(s).copied().unwrap_or(cur);
                let v = &mut value;
                let step = if s.kind() == Kind::Vid { 5 } else { 1 };
                ui.horizontal(|ui| {
                    if ui.small_button("-").clicked() {
                        *v = (*v - step).max(*range(*s).start());
                    }
                    // Typed only: no dragging, so a stray mouse move cannot change it.
                    let mut text = ui.data_mut(|d| d.get_temp::<String>(ui.id().with(s.json_key())).unwrap_or_else(|| v.to_string()));
                    let r = ui.add(egui::TextEdit::singleline(&mut text).desired_width(60.0));
                    if r.has_focus() || r.changed() {
                        ui.data_mut(|d| d.insert_temp(ui.id().with(s.json_key()), text.clone()));
                    } else {
                        ui.data_mut(|d| d.remove::<String>(ui.id().with(s.json_key())));
                    }
                    if r.changed() {
                        match gpu::parse_value(text.trim()) {
                            Ok(n) => *v = n,
                            Err(_) => *v = i64::MIN, // invalid until it parses
                        }
                    }
                    if ui.small_button("+").clicked() {
                        *v = (*v + step).min(*range(*s).end());
                    }
                });
                if value == cur {
                    self.edits.remove(s);
                } else {
                    self.edits.insert(*s, value);
                }
                match gpu::validate(*s, value, None) {
                    Ok((f, _)) if value != cur => ui.strong(format!("-> {}", s.describe(f))),
                    Ok(_) => ui.label(""),
                    Err(_) => ui.colored_label(ui.visuals().error_fg_color, format!("must be {:?}{}", range(*s), if step == 5 { " in steps of 5" } else { "" })),
                };
                ui.end_row();
            }
        });
        if let Some(mut stock) = self.cfg.stock_igain(rail) {
            ui.horizontal(|ui| {
                ui.label("Stock IGain (for current correction):");
                if ui.add(egui::DragValue::new(&mut stock).range(1..=2047)).changed() && !self.sim {
                    if let Err(e) = self.cfg.set_stock_igain(rail, stock) {
                        self.error = Some(e);
                    }
                }
            });
        }
        ui.horizontal(|ui| {
            if ui.add_enabled(!self.busy, egui::Button::new("Read current values")).clicked() {
                for s in &rows {
                    self.edits.remove(s);
                }
                self.busy = true;
                self.send(Cmd::Refresh);
            }
            let wanted = self.wanted(&rows);
            let ok = !self.busy && matches!(&wanted, Ok(c) if !c.is_empty());
            if ui.add_enabled(ok, egui::Button::new("Apply changes (confirm required)")).clicked() {
                self.pending = Some(Pending { title: format!("{} settings", rail.name()), changes: wanted.unwrap_or_default(), notes: vec![], why: Why::Change });
            }
        });
    }

    /// Changed rows as validated changes. Any invalid row blocks all of them.
    fn wanted(&self, rows: &[Setting]) -> Result<Vec<Change>, String> {
        let mut out = Vec::new();
        for s in rows {
            let (Some(&reg), Some(&v)) = (self.live.get(s), self.edits.get(s)) else { continue };
            if v != user_value(*s, reg) {
                out.push(Change { setting: *s, field: gpu::validate(*s, v, None)?.0 });
            }
        }
        Ok(out)
    }

    fn confirm(&mut self, ctx: &egui::Context) {
        let Some(p) = &self.pending else { return };
        let (mut go, mut cancel) = (false, false);
        egui::Modal::new(egui::Id::new("confirm")).show(ctx, |ui| {
            ui.heading("Write to the GPU?");
            ui.label(&p.title);
            let mut n = 0;
            for c in &p.changes {
                let mask = c.setting.field_mask();
                let Some(now) = self.live.get(&c.setting).map(|r| r & mask) else { continue };
                if now == c.field {
                    continue;
                }
                n += 1;
                ui.strong(format!("{}: {} -> {}", c.setting.label(), c.setting.describe(now), c.setting.describe(c.field)));
                let v = user_value(c.setting, c.field);
                let stock = self.cfg.stock_igain(c.setting.rail).filter(|_| c.setting.kind() == Kind::IGain);
                for w in gpu::validate(c.setting, v, stock).map(|r| r.1).unwrap_or_default() {
                    ui.colored_label(ui.visuals().warn_fg_color, w.0);
                }
            }
            for x in &p.notes {
                ui.label(x);
            }
            if n == 0 {
                ui.label("Nothing would change.");
            } else {
                ui.label("Risk of instability, overheating or damage. A backup is saved first.");
            }
            ui.horizontal(|ui| {
                cancel = ui.button("Cancel").clicked();
                go = ui.add_enabled(n > 0 && !self.busy, egui::Button::new("Write")).clicked();
            });
        });
        if go {
            self.start_write();
        } else if cancel {
            self.pending = None;
        }
    }

    fn start_write(&mut self) {
        let Some(p) = self.pending.take() else { return };
        self.reboot_hint |= p.changes.iter().any(|c| c.setting == Setting::new(Rail::Gfx, Kind::Vid)
            && self.live.get(&c.setting).is_some_and(|r| r & pmbus::VID_MASK != c.field));
        self.edits.clear();
        self.busy = true;
        self.info = None;
        self.error = None;
        self.send(Cmd::Apply(p.changes, p.why));
    }

    fn profiles(&mut self, ui: &mut egui::Ui) {
        let mut dir = self.cfg.text("profile_directory").unwrap_or_default();
        ui.horizontal(|ui| {
            ui.label("Profile directory:");
            let typed = ui.text_edit_singleline(&mut dir).changed();
            let picked = ui.button("Browse").clicked().then(|| rfd::FileDialog::new().pick_folder()).flatten();
            if let Some(p) = &picked {
                dir = p.display().to_string();
            }
            if typed || picked.is_some() {
                self.save_cfg("profile_directory", json!(dir));
            }
        });
        let mut files: Vec<PathBuf> = std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        files.sort();
        let mut open = None;
        ui.group(|ui| {
            ui.label(format!("{} profiles found", files.len()));
            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                for f in &files {
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!self.busy, egui::Button::new("Load")).clicked() {
                            open = Some(f.clone());
                        }
                        ui.label(f.file_name().unwrap_or_default().to_string_lossy());
                    });
                }
            });
        });
        ui.horizontal(|ui| {
            ui.add_enabled_ui(!self.busy, |ui| {
                let json = || rfd::FileDialog::new().set_directory(&dir).add_filter("JSON", &["json"]);
                if ui.button("Load from file").clicked() {
                    open = json().pick_file().or(open.take());
                }
                if ui.button("Save profile").clicked() {
                    if let Some(mut p) = json().set_file_name("profile.json").save_file() {
                        p.set_extension("json");
                        if let Some(d) = p.parent() {
                            self.save_cfg("profile_directory", json!(d.display().to_string()));
                        }
                        if p.exists() {
                            self.error = Some("that file exists; choose a new name (profiles are never overwritten)".into());
                        } else {
                            self.send(Cmd::SaveProfile(p));
                        }
                    }
                }
                if ui.button("Restore from backup").clicked() {
                    self.busy = true;
                    self.send(Cmd::PlanLastBackup);
                }
            });
        });
        if let Some(p) = open {
            self.busy = true;
            self.send(Cmd::Plan(p, Why::Change));
        }
        ui.label("Loading shows every change first. Nothing is written until you confirm.");
    }

    fn telemetry(&mut self, ui: &mut egui::Ui) {
        let Some(g) = self.gpu else { return };
        ui.horizontal_wrapped(|ui| {
            for r in g.rails() {
                ui.checkbox(self.tele.on.entry(*r).or_insert(false), r.name());
            }
            ui.checkbox(&mut self.tele.tbp, "Total (TBP)");
            let mut c = self.cfg.flag("correct_power_current");
            if ui.checkbox(&mut c, "Correct current").changed() {
                self.save_cfg("correct_power_current", json!(c));
            }
            ui.label("TDC (A):");
            ui.add(egui::DragValue::new(&mut self.tele.tdc).range(100.0..=1000.0).speed(1.0));
            let hz = self.cfg.polling_hz();
            let mut new = hz;
            egui::ComboBox::from_label("Update rate").selected_text(format!("{hz} Hz")).show_ui(ui, |ui| {
                for h in 1..=5 {
                    ui.selectable_value(&mut new, h, format!("{h} Hz"));
                }
            });
            if new != hz {
                self.save_cfg("polling_rate", json!(new));
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.add_enabled_ui(!self.tele.logging, |ui| {
                ui.label("Log directory:");
                let mut ch = ui.text_edit_singleline(&mut self.tele.log_dir).changed();
                if ui.button("Browse").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        self.tele.log_dir = p.display().to_string();
                        ch = true;
                    }
                }
                if ch {
                    let d = self.tele.log_dir.clone();
                    self.save_cfg("log_directory", json!(d));
                }
                let was = self.tele.full;
                ui.radio_value(&mut self.tele.full, false, "Graph rate");
                ui.radio_value(&mut self.tele.full, true, "Full (up to 20 Hz)");
                if was != self.tele.full {
                    let t = if self.tele.full { "Full (20Hz)" } else { "Graph" };
                    self.save_cfg("logging_rate", json!(t));
                }
            });
            if ui.checkbox(&mut self.tele.logging, "Enable logging").changed() {
                if let Some(l) = self.tele.log.take() {
                    l.stop();
                }
                if self.tele.logging && !self.tele.full {
                    match Log::start(self.tele.log_dir.as_ref()) {
                        Ok(l) => {
                            self.info = Some(format!("Logging to {}", l.path.display()));
                            self.tele.log = Some(l);
                        }
                        Err(e) => {
                            self.tele.logging = false;
                            self.error = Some(e);
                        }
                    }
                }
            }
        });
        ui.separator();
        let shown: Vec<Rail> = g.rails().iter().copied().filter(|r| self.tele.on.get(r) == Some(&true)).collect();
        egui::ScrollArea::vertical().show(ui, |ui| {
            let cols = if ui.available_width() < 800.0 { 1 } else { 2 };
            for pair in shown.chunks(cols) {
                ui.columns(pair.len(), |cs| {
                    for (ui, r) in cs.iter_mut().zip(pair) {
                        let Some(s) = self.tele.series.get(r) else { continue };
                        ui.strong(r.name());
                        ui.label(&s.now);
                        for (i, n, c) in [(1, "Voltage (mV)", Color32::from_rgb(0, 170, 200)), (2, "Current (A)", Color32::from_rgb(200, 160, 0)), (3, "Power (W)", Color32::from_rgb(220, 60, 60))] {
                            plot(ui, &format!("{}{i}", r.key()), n, s, i, c);
                        }
                    }
                });
            }
            if self.tele.tbp {
                ui.strong("Total board power (sum of these rails)");
                ui.label(&self.tele.total.now);
                plot(ui, "tbp", "Power (W)", &self.tele.total, 3, Color32::from_rgb(200, 60, 200));
            }
        });
    }
}

fn plot(ui: &mut egui::Ui, id: &str, name: &str, s: &Series, i: usize, c: Color32) {
    let pts: PlotPoints = s.t.iter().map(|p| [p[0], p[i]]).collect();
    Plot::new(id).height(120.0).y_axis_label(name).allow_scroll(false).allow_drag(false).allow_zoom(false)
        .show(ui, |p| p.line(Line::new(pts).color(c).name(name)));
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if stop::requested() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.ui(ctx);
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        self.close();
    }
}

fn main() -> eframe::Result {
    stop::install();
    let cfg = Settings::load(session::config_dir().join("settings.json")).unwrap_or_else(|e| {
        eprintln!("rgt-gui: {e}. Fix or delete that file.");
        std::process::exit(2)
    });
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1200.0, 900.0]),
        ..Default::default()
    };
    eframe::run_native("RGT - RDNA GPU Tuner (Rust)", opts, Box::new(|_| Ok(Box::new(App::new(cfg, session::data_dir())))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(name: &str) -> (App, egui::Context) {
        let d = std::env::temp_dir().join(format!("rgt-gui-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        (App::new(Settings::load(d.join("settings.json")).unwrap(), d), egui::Context::default())
    }
    fn frame(a: &mut App, c: &egui::Context) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Default::default(), egui::vec2(1200.0, 900.0))),
            ..Default::default()
        };
        let _ = c.run(input, |c| a.ui(c));
    }
    fn wait(a: &mut App, c: &egui::Context, f: impl Fn(&App) -> bool) {
        for _ in 0..500 {
            frame(a, c);
            if f(a) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out: error {:?}", a.error);
    }
    const IG: Setting = Setting::new(Rail::Gfx, Kind::IGain);

    /// Draws every tab without a window, on the simulated card.
    #[test]
    fn every_tab_draws() {
        let (mut a, c) = app("tabs");
        a.connect(true, &c);
        wait(&mut a, &c, |a| !a.live.is_empty());
        for r in GpuType::Rdna3.rails() {
            a.tele.on.insert(*r, true);
        }
        a.tele.tbp = true;
        wait(&mut a, &c, |a| !a.tele.total.t.is_empty());
        let mut tabs: Vec<Tab> = GpuType::Rdna3.rails().iter().map(|r| Tab::Rail(*r)).collect();
        tabs.extend([Tab::Detection, Tab::Profiles, Tab::Telemetry, Tab::Settings]);
        for t in tabs {
            a.tab = t;
            frame(&mut a, &c);
            frame(&mut a, &c);
        }
        a.close();
    }

    #[test]
    fn edit_confirm_write_restore() {
        let (mut a, c) = app("write");
        a.connect(true, &c);
        wait(&mut a, &c, |a| !a.live.is_empty() && !a.busy);
        a.tab = Tab::Rail(Rail::Gfx);
        for bad in [0, 2048, i64::MIN] {
            a.edits.insert(IG, bad);
            assert!(a.wanted(&[IG]).is_err());
        }
        a.edits.insert(IG, 1);
        frame(&mut a, &c);
        let ch = a.wanted(&[IG]).unwrap();
        assert_eq!((ch.len(), ch[0].field), (1, 1));
        a.pending = Some(Pending { title: "t".into(), changes: ch, notes: vec![], why: Why::Change });
        for _ in 0..5 {
            frame(&mut a, &c); // showing the dialog must not write
        }
        assert_eq!(a.live[&IG], 0x22AB);
        a.start_write();
        wait(&mut a, &c, |a| a.live[&IG] == 0x2001 && !a.busy);
        assert!(a.error.is_none());
        frame(&mut a, &c);
        assert!(a.edits.is_empty(), "a shown value must not become an edit");
        assert!(a.wanted(&[IG]).unwrap().is_empty());
        a.send(Cmd::PlanLastBackup);
        wait(&mut a, &c, |a| a.pending.is_some());
        a.start_write();
        wait(&mut a, &c, |a| a.live[&IG] == 0x22AB);
        a.close();
    }

    #[test]
    fn simulation_does_not_touch_saved_stock() {
        let (mut a, c) = app("stock");
        a.connect(true, &c);
        wait(&mut a, &c, |a| !a.live.is_empty());
        assert!(a.cfg.stock_igain(Rail::Gfx).is_none());
        a.close();
    }
}
