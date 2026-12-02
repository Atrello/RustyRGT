//! rgt-gui: the RustyRGT window. All bus access happens in rgt::worker; this file
//! owns the connection, the shared state and the frame around the pages.

mod card;
mod monitor;
mod profiles;
mod settings_page;
mod style;
mod tune;
#[cfg(test)]
mod tests;

use eframe::egui::{self, Key, KeyboardShortcut, Modifiers, RichText};
use rgt::gpu::{self, GpuType, Kind, Rail, Setting};
use rgt::i2c::{self, LinuxBus, SimBus};
use rgt::pmbus;
use rgt::sensors::{self, Reading};
use rgt::session::{self, Why};
use rgt::settings::Settings;
use rgt::stop;
use rgt::tuner::{Change, Snapshot, Telemetry};
use rgt::worker::{self, AnyBus, Cmd, Msg};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Page {
    Card,
    Tune,
    Profiles,
    Monitor,
    Settings,
}

impl Page {
    fn needs_card(self) -> bool {
        matches!(self, Page::Tune | Page::Profiles | Page::Monitor)
    }
}

/// A change set waiting for the user's yes in the review dialog.
struct Pending {
    title: String,
    changes: Vec<Change>,
    notes: Vec<String>,
    why: Why,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Level {
    Info,
    Warn,
    Error,
}

struct Entry {
    at: String,
    level: Level,
    text: String,
}

/// Everything that happened this session, newest last. The latest error
/// also shows as a banner until dismissed.
#[derive(Default)]
struct Activity {
    entries: Vec<Entry>,
    banner: Option<String>,
    open: bool,
}

impl Activity {
    fn push(&mut self, level: Level, text: impl Into<String>) {
        let text = text.into();
        if level == Level::Error {
            self.banner = Some(text.clone());
        }
        self.entries.push(Entry { at: chrono::Local::now().format("%H:%M:%S").to_string(), level, text });
        if self.entries.len() > 500 {
            self.entries.remove(0);
        }
    }
}

struct Conn {
    tx: Sender<Cmd>,
    rx: Receiver<Msg>,
    thread: Option<thread::JoinHandle<()>>,
}

/// What the sensor thread needs to feed MangoHud by itself, so in-game
/// values keep coming while the window is hidden behind a game (a hidden
/// window may not be redrawn at all). The window keeps it up to date.
#[derive(Default)]
struct MhShare {
    /// Set and stock Core IGain, read from the card.
    igain: Option<(u16, u16)>,
    correct: bool,
    /// The feed folder while MangoHud mode is on.
    dir: Option<PathBuf>,
    /// A write failure, for the window to report; the feed is then off.
    error: Option<String>,
}

/// The driver's sensors, read on their own thread so a slow sysfs read
/// never holds up the window.
struct Feed {
    rx: Receiver<(Instant, Reading)>,
    stop: Arc<AtomicBool>,
    /// Time between readings in ms, as matched to the card (for display).
    period_ms: Arc<AtomicU64>,
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct App {
    cfg: Settings,
    data: PathBuf,
    page: Page,
    conn: Option<Conn>,
    /// Some while the simulator is connected.
    sim: Option<GpuType>,
    card: String,
    pci_slot: Option<String>,
    gpu: Option<GpuType>,
    live: Snapshot,
    /// Text typed on the Tune page, per setting. Only real edits live here.
    drafts: BTreeMap<Setting, String>,
    pending: Option<Pending>,
    /// Commands sent and not yet finished; true marks ones the user waits on.
    queue: VecDeque<bool>,
    reboot_hint: bool,
    log: Activity,
    feed: Option<Feed>,
    mh: Arc<Mutex<MhShare>>,
    mon: monitor::Mon,
    prof: profiles::Prof,
    card_page: card::CardPage,
    set_page: settings_page::SetPage,
    applied_look: Option<(String, u32)>,
    title: String,
    startup_sim: Option<GpuType>,
    sim_stock: BTreeMap<Rail, u16>,
    /// Tests swap in a simulator with faults.
    #[cfg(test)]
    test_bus: Option<SimBus>,
}

/// Setting value in the units the user edits: mV, or the raw gain field.
fn user_value(s: Setting, reg: u16) -> i64 {
    let f = reg & s.field_mask();
    if s.kind() == Kind::Vid { pmbus::vid_field_to_mv(f) as i64 } else { f as i64 }
}

fn limits(s: Setting) -> (i64, i64) {
    match s.kind() {
        Kind::Vid => {
            let (a, b) = gpu::vid_limits(s.rail);
            (a as i64, b as i64)
        }
        Kind::IGain => (gpu::IGAIN_RANGE.0 as i64, gpu::IGAIN_RANGE.1 as i64),
        Kind::LlGain => (gpu::LL_RANGE.0 as i64, gpu::LL_RANGE.1 as i64),
    }
}

/// Parses what the user typed. Only surrounding spaces are forgiven.
fn parse_draft(text: &str) -> Result<i64, String> {
    gpu::parse_value(text.trim())
}

/// Writes one reading for MangoHud, if MangoHud mode is on. The lock is
/// held while writing, so switching the mode off never races a late write.
fn feed_mangohud(mh: &Mutex<MhShare>, r: &Reading) {
    let Ok(mut m) = mh.lock() else { return };
    let Some(d) = m.dir.clone() else { return };
    if let Err(e) = rgt::mangohud::write(&d, &rgt::mangohud::values(r, m.igain, m.correct)) {
        m.dir = None;
        m.error = Some(e);
    }
}

/// Opens a folder or file in the desktop's file manager without waiting.
fn open_path(p: &Path) {
    let p = p.to_path_buf();
    thread::spawn(move || {
        let _ = std::process::Command::new("xdg-open").arg(p).status();
    });
}

impl App {
    fn new(cfg: Settings, data: PathBuf) -> Self {
        let mon = monitor::Mon::new(&cfg, &data);
        let mut app = App {
            cfg, data, page: Page::Card, conn: None, sim: None, card: String::new(), pci_slot: None, gpu: None,
            live: Snapshot::new(), drafts: BTreeMap::new(), pending: None, queue: VecDeque::new(), reboot_hint: false,
            log: Activity::default(), feed: None, mh: Arc::default(), mon, prof: profiles::Prof::default(),
            card_page: card::CardPage::default(), set_page: settings_page::SetPage::default(), applied_look: None,
            title: String::new(), startup_sim: None, sim_stock: BTreeMap::new(),
            #[cfg(test)]
            test_bus: None,
        };
        // RustyRGT's own MangoHud config is rewritten at start, so it always
        // points at this version's feed folder.
        if app.cfg.flag("mangohud_feed") {
            app.set_mangohud(true);
        }
        app
    }

    fn busy(&self) -> bool {
        self.queue.iter().any(|b| *b)
    }

    fn connected(&self) -> bool {
        self.gpu.is_some() && self.conn.is_some()
    }

    /// Folder for backups and the journal: the simulator never mixes with the card.
    fn work_dir(&self) -> PathBuf {
        if self.sim.is_some() { self.data.join("simulated") } else { self.data.clone() }
    }

    fn close(&mut self) {
        self.mon.stop_log();
        self.blank_mangohud();
        // Dropping the sender ends the worker after its current access, so a
        // write is never cut off half way.
        if let Some(mut c) = self.conn.take() {
            drop(c.tx);
            if let Some(t) = c.thread.take() {
                let _ = t.join();
            }
        }
        self.gpu = None;
        self.sim = None;
        self.pci_slot = None;
        self.queue.clear();
        self.pending = None;
        self.live.clear();
        self.drafts.clear();
        self.sim_stock.clear();
        self.feed = None;
        self.mon.reset_connection();
        self.prof.forget();
    }

    fn disconnect(&mut self) {
        let was = self.connected();
        self.close();
        self.page = Page::Card;
        if was {
            self.log.push(Level::Info, "Disconnected.");
        }
    }

    fn connect(&mut self, sim: Option<GpuType>, ctx: &egui::Context) {
        self.close();
        self.log.banner = None;
        self.reboot_hint = false;
        let bus: Result<AnyBus, String> = match sim {
            Some(g) => {
                self.card = format!("Simulated {g}");
                let mut b = if g == GpuType::Rdna4 { SimBus::rdna4() } else { SimBus::rdna3() };
                b.wobble = true;
                #[cfg(test)]
                if let Some(t) = self.test_bus.take() {
                    b = t;
                }
                Ok(Box::new(b))
            }
            None => i2c::smu_adapter(None).and_then(|a| {
                self.card = format!("{} at {}, VBIOS {}, /dev/i2c-{}", a.pci_id(), a.pci_slot().unwrap_or_default(), a.vbios(), a.number);
                self.pci_slot = a.pci_slot();
                let b = LinuxBus::open(a.number).map_err(|e| format!("/dev/i2c-{}: {e}", a.number))?;
                let others = b.other_users();
                if !others.is_empty() {
                    return Err(format!("close the other programs using this bus first (PIDs {})", others.join(", ")));
                }
                Ok(Box::new(b) as AnyBus)
            }),
        };
        let bus = match bus {
            Ok(b) => b,
            Err(e) => {
                self.pci_slot = None;
                self.log.push(Level::Error, format!("Could not connect: {e}"));
                return;
            }
        };
        self.sim = sim;
        self.feed = self.start_feed(ctx.clone());
        let ((tx, crx), (mtx, rx)) = (channel(), channel());
        let dir = self.work_dir();
        let ctx = ctx.clone();
        let t = thread::spawn(move || worker::run(move || Ok(bus), dir, true, crx, mtx, move || ctx.request_repaint()));
        self.conn = Some(Conn { tx, rx, thread: Some(t) });
        self.queue.push_back(true); // the worker's first read
        self.mon.began = Instant::now();
    }

    /// Starts reading the driver's sensors: the card's own hwmon folder, or
    /// made-up values for the simulator.
    fn start_feed(&mut self, ctx: egui::Context) -> Option<Feed> {
        let hw = match (self.sim, &self.pci_slot) {
            (Some(_), _) => None,
            (None, Some(slot)) => match sensors::find(slot) {
                Ok(h) => Some(h),
                Err(e) => {
                    self.log.push(Level::Warn, format!("No driver sensors, so only the VRM rails can be shown: {e}"));
                    self.mon.drv_error = Some(e);
                    return None;
                }
            },
            (None, None) => {
                self.mon.drv_error = Some("the card's PCI slot is unknown".into());
                return None;
            }
        };
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let period_ms = Arc::new(AtomicU64::new(0));
        let (st, pm, mh) = (stop.clone(), period_ms.clone(), self.mh.clone());
        thread::spawn(move || {
            let t0 = Instant::now();
            let mut pacer = sensors::Pacer::default();
            while !st.load(Ordering::Relaxed) {
                let at = Instant::now();
                let r = match &hw {
                    Some(h) => h.read(),
                    None => sensors::simulated(t0.elapsed().as_secs_f64()),
                };
                feed_mangohud(&mh, &r);
                if tx.send((at, r)).is_err() {
                    break;
                }
                ctx.request_repaint();
                let wait = Duration::from_secs_f64(pacer.observe(at.duration_since(t0).as_secs_f64(), &r));
                pm.store((pacer.period() * 1000.0).round() as u64, Ordering::Relaxed);
                while !st.load(Ordering::Relaxed) && at.elapsed() < wait {
                    thread::sleep(Duration::from_millis(10));
                }
            }
            // Stopped: show "-" in game rather than the last values.
            if let Ok(m) = mh.lock() {
                if let Some(d) = &m.dir {
                    let _ = rgt::mangohud::write(d, &Default::default());
                }
            }
        });
        Some(Feed { rx, stop, period_ms })
    }

    /// Sends a command. `wait` marks commands the user waits on (spinner,
    /// buttons disabled).
    fn send(&mut self, c: Cmd, wait: bool) {
        if let Some(conn) = &self.conn {
            if conn.tx.send(c).is_ok() {
                self.queue.push_back(wait);
            }
        }
    }

    fn save_cfg(&mut self, key: &str, v: serde_json::Value) {
        if let Err(e) = self.cfg.set(key, v) {
            self.log.push(Level::Error, e);
        }
    }

    fn drain(&mut self) {
        let readings: Vec<(Instant, Reading)> = self.feed.as_ref().map(|f| f.rx.try_iter().collect()).unwrap_or_default();
        for (at, r) in readings {
            self.drv_sample(at, r);
        }
        let mut msgs = Vec::new();
        if let Some(c) = &self.conn {
            while let Ok(m) = c.rx.try_recv() {
                msgs.push(m);
            }
        }
        for m in msgs {
            match m {
                Msg::Connected { gpu, pages_fixed } => {
                    self.gpu = Some(gpu);
                    self.log.push(Level::Info, format!("Connected to {}. Backup saved.", self.card));
                    if !pages_fixed.is_empty() {
                        self.log.push(Level::Warn, format!("An earlier program left controllers on another page; reset: {pages_fixed:x?}"));
                    }
                    if self.page == Page::Card {
                        self.page = Page::Tune;
                    }
                }
                Msg::Settings(s) => {
                    // Keep what the user typed; drop edits that now match the card.
                    self.drafts.retain(|k, t| match (s.get(k), parse_draft(t)) {
                        (Some(r), Ok(v)) => user_value(*k, *r) != v,
                        _ => true,
                    });
                    for (k, reg) in &s {
                        if k.kind() != Kind::IGain {
                            continue;
                        }
                        if self.sim.is_some() {
                            self.sim_stock.entry(k.rail).or_insert(reg & k.field_mask());
                        } else if self.cfg.stock_igain(k.rail).is_none() {
                            let _ = self.cfg.set_stock_igain(k.rail, reg & k.field_mask());
                        }
                    }
                    self.live = s;
                }
                Msg::Planned { title, changes, notes, why } => {
                    self.pending = Some(Pending { title, changes, notes, why });
                }
                Msg::Sample { rail, at, tel } => self.sample(rail, at, tel),
                Msg::Done(t) => {
                    self.log.push(Level::Info, t);
                    self.prof.refresh_soon();
                }
                Msg::Error(e) => self.log.push(Level::Error, e),
                Msg::Fatal(e) => {
                    self.close();
                    self.page = Page::Card;
                    self.log.push(Level::Error, e);
                }
                Msg::Idle => {
                    self.queue.pop_front();
                }
            }
        }
    }

    /// Stock IGain field for a rail: saved from the real card, or for the
    /// simulator the values it started with (never saved).
    fn stock(&self, r: Rail) -> Option<u16> {
        if self.sim.is_some() { self.sim_stock.get(&r).copied() } else { self.cfg.stock_igain(r) }
    }

    /// Changed Tune fields as validated changes, in RGT.py's order, plus the
    /// number of fields that are not valid. Any invalid field blocks writing.
    fn wanted(&self) -> (Vec<Change>, usize) {
        let mut out = Vec::new();
        let mut bad = 0;
        for (s, text) in &self.drafts {
            let Some(&reg) = self.live.get(s) else { continue };
            match parse_draft(text).and_then(|v| gpu::validate(*s, v, None).map(|r| r.0)) {
                Ok(f) if f != reg & s.field_mask() => out.push(Change { setting: *s, field: f }),
                Ok(_) => {}
                Err(_) => bad += 1,
            }
        }
        out.sort_by_key(|c| c.setting.apply_order());
        (out, bad)
    }

    fn review(&mut self) {
        let (changes, bad) = self.wanted();
        if bad == 0 && !changes.is_empty() && !self.busy() && self.pending.is_none() {
            self.pending = Some(Pending { title: "Tune".into(), changes, notes: vec![], why: Why::Change });
        }
    }

    fn refresh(&mut self) {
        if self.connected() && !self.busy() {
            self.send(Cmd::Refresh, true);
        }
    }

    fn start_write(&mut self) {
        let Some(p) = self.pending.take() else { return };
        if self.busy() {
            self.pending = Some(p);
            return;
        }
        let core = Setting::new(Rail::Gfx, Kind::Vid);
        self.reboot_hint |= p.changes.iter().any(|c| c.setting == core && self.live.get(&core).is_some_and(|r| r & pmbus::VID_MASK != c.field));
        self.log.banner = None;
        // Drafts stay until the card reads back the same value, so a failed
        // write never loses what was typed.
        self.send(Cmd::Apply(p.changes, p.why), true);
    }

    fn sample(&mut self, rail: Rail, at: Instant, tel: Telemetry) {
        let (w, ma) = (tel.watts(), tel.milliamps);
        let mut cor = None;
        // Every rail is corrected with its own stock and current IGain.
        if self.cfg.correction_on() {
            let reg = self.live.get(&Setting::new(rail, Kind::IGain));
            if let (Some(stock), Some(reg)) = (self.stock(rail), reg) {
                cor = Some(rgt::telemetry::correct_ratio(w, ma, pmbus::igain(*reg), stock));
            }
        }
        let rails = self.gpu.map(|g| g.rails()).unwrap_or_default();
        let hz = self.cfg.polling_hz();
        self.mon.sample(rail, at, tel, cor, rails, hz);
    }

    fn look(&mut self, ctx: &egui::Context) {
        let theme = self.cfg.text("theme").unwrap_or_else(|| "system".into());
        let zoom = self.cfg.zoom_percent();
        if self.applied_look.as_ref() != Some(&(theme.clone(), zoom)) {
            ctx.set_theme(match theme.as_str() {
                "dark" => egui::ThemePreference::Dark,
                "light" => egui::ThemePreference::Light,
                _ => egui::ThemePreference::System,
            });
            ctx.set_zoom_factor(zoom as f32 / 100.0);
            self.applied_look = Some((theme, zoom));
        }
        let title = match (self.gpu, self.sim) {
            (Some(g), Some(_)) => format!("RustyRGT - simulated {g}"),
            (Some(g), None) => format!("RustyRGT - {g} {}", self.pci_slot.clone().unwrap_or_default()),
            _ => "RustyRGT".into(),
        };
        if title != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.title = title;
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.pending.is_some() {
            return;
        }
        let refresh = ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::R)));
        let review = ctx.input_mut(|i| i.consume_shortcut(&KeyboardShortcut::new(Modifiers::COMMAND, Key::Enter)));
        if refresh {
            self.refresh();
        }
        if review && self.page == Page::Tune {
            self.review();
        }
    }

    fn ui(&mut self, ctx: &egui::Context) {
        if let Some(g) = self.startup_sim.take() {
            self.connect(Some(g), ctx);
        }
        self.drain();
        self.look(ctx);
        self.shortcuts(ctx);
        if !self.connected() && self.page.needs_card() {
            self.page = Page::Card;
        }
        self.header(ctx);
        self.activity(ctx);
        self.nav(ctx);
        if self.page == Page::Tune {
            self.tune_bar(ctx);
        }
        let p = if ctx.style().visuals.dark_mode { style::DARK } else { style::LIGHT };
        egui::CentralPanel::default().frame(egui::Frame::new().fill(p.win).inner_margin(egui::Margin::symmetric(22, 18))).show(ctx, |ui| {
            if let Some(e) = self.log.banner.clone() {
                if style::banner(ui, &e, p.err, p.err_bg, Some("Dismiss")) {
                    self.log.banner = None;
                }
                ui.add_space(4.0);
            }
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| match self.page {
                Page::Card => self.card_ui(ui),
                Page::Tune => self.tune_ui(ui),
                Page::Profiles => self.profiles_ui(ui),
                Page::Monitor => self.monitor_ui(ui),
                Page::Settings => self.settings_ui(ui),
            });
        });
        self.confirm(ctx);
        self.sync_poll();
    }

    fn header(&mut self, ctx: &egui::Context) {
        let p = if ctx.style().visuals.dark_mode { style::DARK } else { style::LIGHT };
        egui::TopBottomPanel::top("header").frame(egui::Frame::new().fill(p.win).inner_margin(egui::Margin::symmetric(16, 9)))
            .show_separator_line(true).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("RustyRGT").strong().size(15.0));
                ui.add_space(4.0);
                let (text, c) = match (self.gpu, self.sim) {
                    (Some(g), Some(_)) => (format!("Simulated {g}"), p.warn),
                    (Some(g), None) => (format!("{g}  {}", self.pci_slot.clone().unwrap_or_default()), p.ok),
                    _ if self.conn.is_some() => ("Connecting".into(), p.muted),
                    _ => ("Not connected".into(), p.muted),
                };
                egui::Frame::new().stroke(egui::Stroke::new(1.0_f32, p.line2)).corner_radius(99).inner_margin(egui::Margin::symmetric(9, 2)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        style::dot(ui, c);
                        ui.label(RichText::new(text).size(12.0).strong().color(c));
                    });
                });
                if self.busy() {
                    ui.spinner();
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if self.conn.is_some() && style::ghost(ui, true, "Disconnect").clicked() {
                        self.disconnect();
                    }
                    ui.label(RichText::new("Writes can damage your GPU").size(12.5).color(p.err));
                });
            });
        });
    }

    fn nav(&mut self, ctx: &egui::Context) {
        let p = if ctx.style().visuals.dark_mode { style::DARK } else { style::LIGHT };
        egui::SidePanel::left("nav").resizable(false).exact_width(150.0)
            .frame(egui::Frame::new().fill(p.win).inner_margin(egui::Margin::symmetric(8, 12))).show(ctx, |ui| {
            let (changes, bad) = self.wanted();
            let badge = changes.len() + bad;
            let item = |ui: &mut egui::Ui, page: &mut Page, me: Page, name: &str, enabled: bool, badge: usize| {
                let on = *page == me;
                let text = RichText::new(name).size(14.0).color(if on { p.fg } else { p.muted });
                let b = egui::Button::new(if on { text.strong() } else { text })
                    .fill(if on { p.panel2 } else { egui::Color32::TRANSPARENT })
                    .stroke(egui::Stroke::NONE)
                    .min_size(egui::vec2(ui.available_width(), 32.0));
                let r = ui.add_enabled(enabled, b);
                if badge > 0 {
                    let c = r.rect.right_center() - egui::vec2(18.0, 0.0);
                    ui.painter().circle_filled(c, 9.0, p.sel);
                    ui.painter().text(c, egui::Align2::CENTER_CENTER, badge.to_string(), egui::FontId::proportional(11.0), p.sel_fg);
                }
                let r = if enabled { r } else { r.on_disabled_hover_text("Connect to a card first") };
                if r.clicked() {
                    *page = me;
                }
            };
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                let c = self.connected();
                item(ui, &mut self.page, Page::Card, "Card", true, 0);
                item(ui, &mut self.page, Page::Tune, "Tune", c, badge);
                item(ui, &mut self.page, Page::Profiles, "Profiles", c, 0);
                item(ui, &mut self.page, Page::Monitor, "Monitor", c, 0);
            });
            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                item(ui, &mut self.page, Page::Settings, "Settings", true, 0);
            });
        });
    }

    fn activity(&mut self, ctx: &egui::Context) {
        let p = if ctx.style().visuals.dark_mode { style::DARK } else { style::LIGHT };
        let color = |l: Level| match l {
            Level::Info => p.muted,
            Level::Warn => p.warn,
            Level::Error => p.err,
        };
        egui::TopBottomPanel::bottom("activity").frame(egui::Frame::new().fill(p.win).inner_margin(egui::Margin::symmetric(16, 6)))
            .show(ctx, |ui| {
            if self.log.open {
                egui::ScrollArea::vertical().max_height(160.0).stick_to_bottom(true).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for e in &self.log.entries {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(&e.at).monospace().size(12.0).color(p.faint));
                            ui.label(RichText::new(&e.text).size(12.5).color(if e.level == Level::Info { p.fg } else { color(e.level) }));
                        });
                    }
                });
                ui.separator();
            }
            ui.horizontal(|ui| {
                let n = self.log.entries.len();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let t = format!("{} activity ({n})", if self.log.open { "Hide" } else { "Show" });
                    if style::ghost(ui, true, &t).clicked() {
                        self.log.open = !self.log.open;
                    }
                    if let Some(e) = self.log.entries.last() {
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.add(egui::Label::new(RichText::new(&e.text).size(12.5).color(color(e.level))).truncate());
                        });
                    }
                });
            });
        });
    }

    /// The only way anything is written: this dialog's Write button.
    fn confirm(&mut self, ctx: &egui::Context) {
        let Some(pend) = &self.pending else { return };
        let p = if ctx.style().visuals.dark_mode { style::DARK } else { style::LIGHT };
        let (mut go, mut cancel) = (false, false);
        let busy = self.busy();
        let r = egui::Modal::new(egui::Id::new("confirm")).frame(style::box_frame(p).inner_margin(20)).show(ctx, |ui| {
            ui.set_width(520.0);
            style::heading(ui, "Write to the GPU?");
            if pend.title != "Tune" {
                style::muted(ui, &pend.title);
            }
            let mut n = 0;
            egui::Grid::new("confirm-grid").num_columns(3).spacing([18.0, 8.0]).show(ui, |ui| {
                style::label(ui, "Setting");
                style::label(ui, "Now");
                style::label(ui, "New");
                ui.end_row();
                for c in &pend.changes {
                    let mask = c.setting.field_mask();
                    let Some(now) = self.live.get(&c.setting).map(|r| r & mask) else { continue };
                    if now == c.field {
                        continue;
                    }
                    n += 1;
                    let stock = self.stock(c.setting.rail).filter(|_| c.setting.kind() == Kind::IGain);
                    let warns = gpu::validate(c.setting, user_value(c.setting, c.field), stock).map(|r| r.1).unwrap_or_default();
                    ui.vertical(|ui| {
                        ui.set_width(250.0);
                        ui.label(c.setting.label());
                        for w in warns {
                            let t = w.0.strip_prefix(&format!("{}: ", c.setting.label())).unwrap_or(&w.0);
                            let mut ch = t.chars();
                            let t: String = ch.next().map(|f| f.to_uppercase().chain(ch).collect()).unwrap_or_default();
                            ui.label(RichText::new(t).size(12.0).color(p.warn));
                        }
                    });
                    ui.label(RichText::new(c.setting.describe(now)).monospace().color(p.muted));
                    ui.label(RichText::new(c.setting.describe(c.field)).monospace().strong());
                    ui.end_row();
                }
            });
            for x in &pend.notes {
                style::muted(ui, x);
            }
            let others = self.drafts.len();
            if pend.title != "Tune" && others > 0 {
                style::muted(ui, format!("Your {others} unsaved Tune edit(s) are not part of this and are kept."));
            }
            if n == 0 {
                style::muted(ui, "Nothing would change.");
            } else {
                style::muted(ui, "A backup is saved first. Failed writes are undone.");
            }
            ui.add_space(4.0);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if n == 1 { "Write 1 change".to_string() } else { format!("Write {n} changes") };
                go = style::primary(ui, n > 0 && !busy, &label).clicked();
                cancel = style::ghost(ui, true, "Cancel").clicked();
            });
        });
        if go {
            self.start_write();
        } else if cancel || r.should_close() {
            self.pending = None;
            self.log.push(Level::Info, "Cancelled. Nothing was written.");
        }
    }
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

const USAGE: &str = "usage: rgt-gui [--sim[=rdna3|rdna4]]\n  --sim   start on the simulated card (never touches hardware)";

fn parse_args(args: &[String]) -> Result<Option<GpuType>, String> {
    let mut sim = None;
    for a in args {
        sim = Some(match a.as_str() {
            "--sim" | "--sim=rdna3" => GpuType::Rdna3,
            "--sim=rdna4" => GpuType::Rdna4,
            "-h" | "--help" => return Err(String::new()),
            _ => return Err(format!("unknown argument {a:?}")),
        });
    }
    Ok(sim)
}

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let sim = match parse_args(&args) {
        Ok(s) => s,
        Err(e) => {
            if !e.is_empty() {
                eprintln!("rgt-gui: {e}");
            }
            eprintln!("{USAGE}");
            std::process::exit(if e.is_empty() { 0 } else { 2 });
        }
    };
    stop::install();
    let cfg = Settings::load(session::config_dir().join("settings.json")).unwrap_or_else(|e| {
        eprintln!("rgt-gui: {e}. Fix or delete that file.");
        std::process::exit(2)
    });
    let opts = eframe::NativeOptions {
        // With vsync, a window hidden behind a fullscreen game on Wayland can
        // block in buffer swap until shown again, and KDE then reports it as
        // not responding. Repaints are paced by the app anyway.
        vsync: false,
        viewport: egui::ViewportBuilder::default().with_inner_size([1180.0, 800.0]).with_min_inner_size([760.0, 520.0]).with_title("RustyRGT").with_app_id("rustyrgt"),
        ..Default::default()
    };
    eframe::run_native("RustyRGT", opts, Box::new(move |cc| {
        style::install(&cc.egui_ctx);
        let mut app = App::new(cfg, session::data_dir());
        app.startup_sim = sim;
        Ok(Box::new(app))
    }))
}
