//! Monitor: the driver's GPU sensors with GPM's power correction, peaks and
//! graph groups, the VRM rails read over I2C (only the rails switched on are
//! polled), a CSV log, a power limit calculator and MangoHud mode.

use crate::style::{self, Pal};
use crate::{open_path, App, Level};
use eframe::egui::{self, Color32, RichText};
use egui_plot::{Legend, Line, Plot, PlotPoints};
use rgt::gpu::{Kind, Rail, Setting};
use rgt::pmbus;
use rgt::sensors::{self, Reading};
use rgt::settings::Settings;
use rgt::telemetry::Csv;
use rgt::tuner::Telemetry;
use rgt::worker::{Cmd, Poll};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Longest window kept, in seconds.
const KEEP: f64 = 600.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Metric {
    Volts,
    Amps,
    Watts,
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Pt {
    pub t: f64,
    pub mv: f64,
    pub a_raw: f64,
    pub w_raw: f64,
    /// Corrected when correction is on, else equal to the raw values.
    pub a: f64,
    pub w: f64,
}

impl Pt {
    fn get(&self, m: Metric) -> f64 {
        match m {
            Metric::Volts => self.mv,
            Metric::Amps => self.a,
            Metric::Watts => self.w,
        }
    }
    fn corrected(&self) -> bool {
        self.a != self.a_raw || self.w != self.w_raw
    }
}

#[derive(Default)]
pub(crate) struct Series {
    pub pts: VecDeque<Pt>,
    last: Option<Instant>,
    /// When the newest reading arrived.
    seen: Option<Instant>,
    pub now: Option<Pt>,
}

impl Series {
    fn push(&mut self, p: Pt) {
        self.pts.push_back(p);
        while self.pts.front().is_some_and(|f| p.t - f.t > KEEP) {
            self.pts.pop_front();
        }
    }
}

/// One reading of the driver's sensors, with GPM's correction applied.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Drv {
    pub t: f64,
    pub r: Reading,
    /// Corrected board power, when every input is known.
    pub cor_w: Option<f64>,
    /// stock / set Core IGain, and the factor used at this power.
    pub base: Option<f64>,
    pub used: Option<f64>,
    /// Core current: the VRM's reading when the Core rail is polled, else
    /// GPM's estimate of power / core voltage.
    pub core_a: Option<f64>,
    pub core_a_vrm: bool,
}

impl Drv {
    /// Board power to show: corrected if it could be, else as reported.
    pub fn power(&self) -> Option<f64> {
        self.cor_w.or(self.r.power_w)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Peaks {
    pub power: Option<f64>,
    pub current: Option<f64>,
    pub hotspot: Option<f64>,
    pub sclk: Option<f64>,
}

fn peak(p: &mut Option<f64>, v: Option<f64>) {
    if let Some(v) = v.filter(|v| v.is_finite()) {
        *p = Some(p.map_or(v, |o| o.max(v)));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum Group {
    Power,
    Temps,
    Voltage,
    Current,
    Clocks,
    Scaling,
}

const GROUPS: [(Group, &str); 6] = [
    (Group::Power, "Power"), (Group::Temps, "Temperatures"), (Group::Voltage, "Core voltage"),
    (Group::Current, "Core current"), (Group::Clocks, "Clocks"), (Group::Scaling, "Scaling"),
];

pub(crate) struct Mon {
    pub on: BTreeMap<Rail, bool>,
    pub total_on: bool,
    pub metric: Metric,
    pub window: u32,
    pub paused: bool,
    pub full: bool,
    pub logging: bool,
    pub log_dir: String,
    csv: Option<Csv>,
    pub log_path: Option<PathBuf>,
    log_started: Option<Instant>,
    pub series: BTreeMap<Rail, Series>,
    pub total: Series,
    latest: BTreeMap<Rail, (f64, f64)>,
    pub began: Instant,
    sent: Poll,
    /// Driver sensor history and the newest reading.
    pub drv: VecDeque<Drv>,
    pub drv_now: Option<Drv>,
    pub drv_error: Option<String>,
    pub peaks: Peaks,
    pub groups: BTreeSet<Group>,
    pub calc_want: String,
    /// Folder of the MangoHud feed files.
    pub mh_dir: PathBuf,
}

impl Mon {
    pub fn new(cfg: &Settings, data: &Path) -> Self {
        Mon {
            on: BTreeMap::new(), total_on: false, metric: Metric::Watts, window: 120, paused: false,
            full: cfg.text("logging_rate").is_some_and(|r| r.starts_with("Full")),
            logging: false,
            log_dir: cfg.text("log_directory").unwrap_or_else(|| data.join("logs").display().to_string()),
            csv: None, log_path: None, log_started: None,
            series: BTreeMap::new(), total: Series::default(), latest: BTreeMap::new(),
            began: Instant::now(), sent: Poll::default(),
            drv: VecDeque::new(), drv_now: None, drv_error: None, peaks: Peaks::default(),
            groups: [Group::Power, Group::Temps].into_iter().collect(), calc_want: String::new(), mh_dir: rgt::mangohud::dir(data),
        }
    }

    pub fn stop_log(&mut self) {
        self.csv = None;
        self.logging = false;
        self.log_started = None;
        self.log_path = None;
    }

    pub fn reset_connection(&mut self) {
        self.stop_log();
        self.on.clear();
        self.total_on = false;
        self.paused = false;
        self.drv_error = None;
        self.clear();
        self.peaks = Peaks::default();
        self.sent = Poll::default();
    }

    pub fn clear(&mut self) {
        self.series.clear();
        self.total = Series::default();
        self.latest.clear();
        self.drv.clear();
        self.drv_now = None;
    }

    /// Records one rail reading. `cor` is the corrected (W, mA), if
    /// correction applies.
    pub fn sample(&mut self, rail: Rail, at: Instant, tel: Telemetry, cor: Option<(f64, f64)>, rails: &[Rail], hz: u32) {
        let (w, ma) = (tel.watts(), tel.milliamps);
        let (cw, cma) = cor.unwrap_or((w, ma));
        self.latest.insert(rail, (w, cw));
        let t = at.saturating_duration_since(self.began).as_secs_f64();
        let pt = Pt { t, mv: tel.millivolts, a_raw: ma / 1000.0, w_raw: w, a: cma / 1000.0, w: cw };
        let s = self.series.entry(rail).or_default();
        s.now = Some(pt);
        s.seen = Some(at);
        let gap = Duration::from_secs_f64(0.9 / hz.max(1) as f64);
        if s.last.is_some_and(|l| at.saturating_duration_since(l) < gap) {
            return;
        }
        s.last = Some(at);
        if !self.paused {
            s.push(pt);
        }
        // Rails total once per round, when every rail has been read.
        if self.total_on && rails.last() == Some(&rail) && rails.iter().all(|r| self.latest.contains_key(r)) {
            let (raw, c) = self.latest.values().fold((0.0, 0.0), |a, v| (a.0 + v.0, a.1 + v.1));
            let p = Pt { t, w_raw: raw, w: c, ..Default::default() };
            self.total.now = Some(p);
            if !self.paused {
                self.total.push(p);
            }
        }
    }

    /// The newest reading of a rail, if it is recent (a rail that was
    /// switched off keeps its last reading, which must not be used).
    pub fn fresh(&self, rail: Rail, at: Instant) -> Option<Pt> {
        let s = self.series.get(&rail)?;
        s.seen.filter(|l| at.saturating_duration_since(*l) < Duration::from_millis(2500)).and(s.now)
    }

    /// Records one driver reading. `igain` is (set, stock) of the Core rail.
    /// Errors only come from the log file.
    pub fn drv_sample(&mut self, at: Instant, r: Reading, igain: Option<(u16, u16)>, correct: bool, rails: &[Rail]) -> Result<(), String> {
        let t = at.saturating_duration_since(self.began).as_secs_f64();
        let mut d = Drv { t, r, ..Default::default() };
        if let (true, Some(p), Some((set, stock)), Some(max)) = (correct, r.power_w, igain, r.cap_max_w) {
            let (w, base, used) = sensors::gpm_correct(p, set, stock, max);
            (d.cor_w, d.base, d.used) = (Some(w), Some(base), Some(used));
        }
        match self.fresh(Rail::Gfx, at) {
            Some(core) => (d.core_a, d.core_a_vrm) = (Some(core.a), true),
            // GPM: power / core voltage, with the voltage taken as at least 480 mV.
            None => d.core_a = d.power().zip(r.core_mv).map(|(w, mv)| w / (mv.max(480.0) / 1000.0)),
        }
        peak(&mut self.peaks.power, d.power());
        peak(&mut self.peaks.current, d.core_a);
        peak(&mut self.peaks.hotspot, r.hotspot_c);
        peak(&mut self.peaks.sclk, r.sclk_mhz);
        self.drv_now = Some(d);
        if !self.paused {
            self.drv.push_back(d);
            while self.drv.front().is_some_and(|f| t - f.t > KEEP) {
                self.drv.pop_front();
            }
        }
        if self.csv.is_none() {
            return Ok(());
        }
        let f = |v: Option<f64>, n: usize| v.filter(|v| v.is_finite()).map(|v| format!("{v:.n$}"));
        let since = self.log_started.map(|s| at.saturating_duration_since(s).as_secs_f64()).unwrap_or(0.0);
        let mut row = vec![
            Some(format!("{since:.3}")), f(d.base, 2), f(d.used, 2), f(r.power_w, 1), f(d.power(), 1), f(r.core_mv, 1),
            f(r.hotspot_c, 1), f(r.edge_c, 1), f(r.delta_c(), 1), f(r.mem_c, 1), f(r.sclk_mhz, 1), f(d.core_a, 1),
            f(self.peaks.power, 1), f(self.peaks.current, 1),
        ];
        for rail in rails {
            let p = self.fresh(*rail, at);
            row.extend([f(p.map(|p| p.mv), 1), f(p.map(|p| p.a), 3), f(p.map(|p| p.w), 3)]);
        }
        if let Some(Err(e)) = self.csv.as_mut().map(|c| c.row(&row)) {
            self.stop_log();
            return Err(format!("Logging stopped: {e}"));
        }
        Ok(())
    }
}

/// GPM's CSV columns, then three per rail.
pub(crate) fn csv_columns(rails: &[Rail]) -> Vec<String> {
    let mut c: Vec<String> = [
        "Time (s)", "Scaling Factor", "Dynamic Scaling Factor", "Reported Power (W)", "Corrected Power (W)", "Core Voltage (mV)",
        "Hotspot Temp (°C)", "Edge Temp (°C)", "Junction Delta (°C)", "Memory Temp (°C)", "Shader Clock (MHz)", "Core Current (A)",
        "Max Power Draw (W)", "Max Current (A)",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    for r in rails {
        c.extend([format!("{} VRM Voltage (mV)", r.name()), format!("{} VRM Current (A)", r.name()), format!("{} VRM Power (W)", r.name())]);
    }
    c
}

fn unit(m: Metric) -> &'static str {
    match m {
        Metric::Volts => "mV",
        Metric::Amps => "A",
        Metric::Watts => "W",
    }
}

fn fmt(m: Metric, v: f64) -> String {
    match m {
        Metric::Volts => format!("{v:.0}"),
        _ => format!("{v:.1}"),
    }
}

fn graph(ui: &mut egui::Ui, id: &str, s: &Series, m: Metric, c: Color32, h: f32, window: f64) {
    let Some(end) = s.pts.back().map(|p| p.t) else {
        ui.add_space(h);
        return;
    };
    let pts: Vec<[f64; 2]> = s.pts.iter().filter(|p| end - p.t <= window).map(|p| [p.t, p.get(m)]).collect();
    let lo = pts.iter().map(|p| p[1]).fold(f64::INFINITY, f64::min);
    let u = unit(m);
    Plot::new(id)
        .height(h)
        .show_axes(false)
        .show_grid(false)
        .show_background(false)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .include_x(end - window)
        .include_x(end)
        .set_margin_fraction(egui::vec2(0.0, 0.12))
        .label_formatter(move |_, v| format!("{} {u}", fmt(m, v.y)))
        .show(ui, |pu| pu.line(Line::new(PlotPoints::from(pts)).color(c).width(1.5_f32).fill(lo as f32).fill_alpha(0.1_f32)));
}

/// A named, coloured line of (time, value) points.
type PlotLine<'a> = (&'a str, Color32, Vec<[f64; 2]>);

/// A graph of several lines sharing one unit, with a legend.
fn multi(ui: &mut egui::Ui, id: &str, lines: Vec<PlotLine>, u: &'static str, dec: usize, h: f32, window: f64) {
    let end = lines.iter().filter_map(|l| l.2.last().map(|p| p[0])).fold(f64::NEG_INFINITY, f64::max);
    if !end.is_finite() {
        ui.add_space(h);
        return;
    }
    Plot::new(id)
        .height(h)
        .legend(Legend::default().position(egui_plot::Corner::LeftTop))
        .show_x(false)
        .show_grid([false, true])
        .y_grid_spacer(few_marks)
        .x_axis_formatter(|_, _| String::new())
        .y_axis_formatter(move |m, _| format!("{:.dec$} {u}", m.value))
        .y_axis_min_width(54.0)
        .show_background(false)
        .allow_drag(false)
        .allow_zoom(false)
        .allow_scroll(false)
        .allow_boxed_zoom(false)
        .allow_double_click_reset(false)
        .include_x(end - window)
        .include_x(end)
        .set_margin_fraction(egui::vec2(0.0, 0.15))
        .label_formatter(move |name, v| if name.is_empty() { String::new() } else { format!("{name}: {:.dec$} {u}", v.y) })
        .show(ui, |pu| {
            for (name, c, pts) in lines {
                if !pts.is_empty() {
                    pu.line(Line::new(PlotPoints::from(pts)).name(name).color(c).width(1.5_f32));
                }
            }
        });
}

/// Y grid lines at a round step, three to five across the range, so the
/// labels never crowd.
fn few_marks(g: egui_plot::GridInput) -> Vec<egui_plot::GridMark> {
    let (lo, hi) = g.bounds;
    let range = hi - lo;
    if !(range.is_finite() && range > 0.0) {
        return vec![];
    }
    let raw = range / 5.0;
    let mag = 10f64.powf(raw.log10().floor());
    let step = [1.0, 2.0, 2.5, 5.0, 10.0].iter().map(|m| m * mag).find(|s| *s >= raw).unwrap_or(10.0 * mag);
    let mut v = (lo / step).ceil() * step;
    let mut out = vec![];
    while v <= hi && out.len() < 20 {
        out.push(egui_plot::GridMark { value: v, step_size: step });
        v += step;
    }
    out
}

/// Outer width of a readout tile.
const TILE_W: f32 = 156.0;

/// One big readout with a caption and up to two small lines under it.
fn tile(ui: &mut egui::Ui, p: Pal, name: &str, value: String, unit: &str, notes: &[String], tip: &str) {
    style::box_frame(p).inner_margin(egui::Margin::symmetric(12, 10)).show(ui, |ui| {
        ui.set_width(TILE_W - 26.0);
        ui.set_min_height(78.0);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            style::label(ui, name);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(RichText::new(value).monospace().size(22.0).strong());
                ui.label(RichText::new(unit).size(12.0).color(p.muted));
            });
            for n in notes {
                ui.label(RichText::new(n).size(11.5).color(p.muted));
            }
        });
    })
    .response
    .on_hover_text(tip);
}

/// A pill-shaped on/off switch.
fn chip(ui: &mut egui::Ui, p: Pal, on: &mut bool, name: &str, tip: &str) {
    let t = RichText::new(name).size(12.5).color(if *on { p.fg } else { p.muted });
    let b = egui::Button::new(if *on { t.strong() } else { t }).fill(if *on { p.panel2 } else { Color32::TRANSPARENT })
        .stroke(egui::Stroke::new(1.0_f32, if *on { p.line2 } else { p.line })).corner_radius(99);
    if ui.add(b).on_hover_text(tip).clicked() {
        *on = !*on;
    }
}

fn num(v: Option<f64>, dec: usize) -> String {
    v.filter(|v| v.is_finite()).map(|v| format!("{v:.dec$}")).unwrap_or_else(|| "-".into())
}

impl App {
    /// Tells the worker what to poll, only when that changes.
    pub(crate) fn sync_poll(&mut self) {
        self.sync_mangohud();
        let hz = self.cfg.polling_hz();
        let Some(g) = self.gpu else { return };
        let m = &self.mon;
        let full = m.logging && m.full;
        let p = Poll {
            rails: g.rails().iter().copied().filter(|r| m.total_on || m.on.get(r) == Some(&true)).collect(),
            interval: if full { Duration::from_millis(50) } else { Duration::from_secs_f64(1.0 / hz as f64) },
            full_log_dir: full.then(|| m.log_dir.clone().into()),
        };
        if p != self.mon.sent {
            self.mon.sent = p.clone();
            self.send(Cmd::Poll(p), false);
        }
    }

    /// (set, stock) IGain of the Core rail, both from the card.
    pub(crate) fn core_igain(&self) -> Option<(u16, u16)> {
        let reg = self.live.get(&Setting::new(Rail::Gfx, Kind::IGain))?;
        Some((pmbus::igain(*reg), self.stock(Rail::Gfx)?))
    }

    pub(crate) fn drv_sample(&mut self, at: Instant, r: Reading) {
        let ig = self.core_igain();
        let rails = self.gpu.map(|g| g.rails()).unwrap_or_default();
        if let Err(e) = self.mon.drv_sample(at, r, ig, self.cfg.correction_on(), rails) {
            self.log.push(Level::Error, e);
        }
    }

    /// Keeps the sensor thread's MangoHud inputs current, and reports a
    /// failed feed.
    pub(crate) fn sync_mangohud(&mut self) {
        let on = self.cfg.flag("mangohud_feed");
        let (igain, correct) = (self.core_igain(), self.cfg.correction_on());
        let err = {
            let Ok(mut m) = self.mh.lock() else { return };
            m.igain = igain;
            m.correct = correct;
            let err = m.error.take();
            m.dir = (on && err.is_none()).then(|| self.mon.mh_dir.clone());
            err
        };
        if let Some(e) = err {
            self.save_cfg("mangohud_feed", json!(false));
            self.log.push(Level::Error, format!("MangoHud mode stopped: {e}"));
        }
    }

    /// Shows "-" in MangoHud, so it never keeps showing old values.
    pub(crate) fn blank_mangohud(&mut self) {
        let Ok(mut m) = self.mh.lock() else { return };
        if self.cfg.flag("mangohud_feed") || m.dir.is_some() {
            m.dir = None;
            let _ = rgt::mangohud::write(&self.mon.mh_dir, &Default::default());
        }
    }

    /// Why board power is shown uncorrected, if it is.
    pub(crate) fn uncorrected_why(&self) -> Option<&'static str> {
        let d = self.mon.drv_now?;
        if d.cor_w.is_some() || d.r.power_w.is_none() {
            return None;
        }
        Some(if !self.cfg.correction_on() {
            "Correction is off in Settings"
        } else if self.core_igain().is_none() {
            "Stock Core IGain is not known yet"
        } else {
            "The driver gives no highest power limit"
        })
    }

    /// Starts the CSV log, named like GPM's: set IGain and time. The info
    /// file next to it records what the card was set to, all read from it.
    pub(crate) fn start_log(&mut self) -> Result<String, String> {
        self.mon.stop_log();
        let g = self.gpu.ok_or("not connected")?;
        let rails = g.rails();
        let ig = self.core_igain();
        let stem = format!("rustyrgt-{}-{}", ig.map(|i| i.0.to_string()).unwrap_or_else(|| "x".into()), chrono::Local::now().format("%Y%m%d_%H%M%S"));
        let mut info = vec![format!("Card: {}", self.card)];
        for r in rails {
            for k in [Kind::Vid, Kind::IGain, Kind::LlGain] {
                let s = Setting::new(*r, k);
                if let Some(reg) = self.live.get(&s) {
                    let kn = match k {
                        Kind::Vid => "VID offset",
                        Kind::IGain => "IGain",
                        Kind::LlGain => "Load-line",
                    };
                    info.push(format!("{} {kn}: {}", r.name(), s.describe(reg & s.field_mask())));
                }
            }
            if let Some(st) = self.stock(*r) {
                info.push(format!("{} stock IGain: {st}", r.name()));
            }
        }
        let d = self.mon.drv_now;
        let w = |v: Option<f64>| v.map(|v| format!("{v:.0} W")).unwrap_or_else(|| "unknown".into());
        info.push(format!("Power limit: {}", w(d.and_then(|d| d.r.cap_w))));
        info.push(format!("Max Reportable Power: {}", w(d.and_then(|d| d.r.cap_max_w))));
        info.push(format!("Min Reportable Power: {:.1} W", sensors::MIN_POWER));
        info.push("Correction Factor: 0.00".into());
        info.push(format!("Correction: {}", if self.cfg.correction_on() { "on" } else { "off" }));
        info.push(format!("GPU sensor rate: matched to the card, {}", self.sensor_rate().unwrap_or_else(|| "not measured yet".into())));
        info.push(format!("VRM rail rate: {} Hz", self.cfg.polling_hz()));
        let csv = Csv::start(self.mon.log_dir.as_ref(), &stem, &csv_columns(rails), &info)?;
        let msg = format!("Logging to {}", csv.path.display());
        self.mon.log_path = Some(csv.path.clone());
        self.mon.csv = Some(csv);
        self.mon.logging = true;
        self.mon.log_started = Some(Instant::now());
        Ok(msg)
    }

    pub(crate) fn monitor_ui(&mut self, ui: &mut egui::Ui) {
        let Some(g) = self.gpu else { return };
        let p = style::pal(ui);
        let window = self.mon.window as f64;
        ui.horizontal(|ui| {
            style::heading(ui, "Monitor");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let t = if self.mon.paused { "Resume" } else { "Pause" };
                if style::ghost(ui, true, t).on_hover_text("Freeze the graphs; readings keep updating").clicked() {
                    self.mon.paused = !self.mon.paused;
                }
                if style::ghost(ui, true, "Clear").on_hover_text("Clear the graphs").clicked() {
                    self.mon.clear();
                }
                if style::ghost(ui, true, "Reset peaks").clicked() {
                    self.mon.peaks = Peaks::default();
                }
                let on = self.cfg.flag("mangohud_feed");
                let t = if on { "MangoHud mode on" } else { "MangoHud mode" };
                if style::ghost(ui, true, t).on_hover_text("Show these readings in games through MangoHud").clicked() {
                    self.set_mangohud(!on);
                }
                egui::ComboBox::from_id_salt("window").width(80.0).selected_text(window_name(self.mon.window)).show_ui(ui, |ui| {
                    for w in [30, 120, 300, 600] {
                        ui.selectable_value(&mut self.mon.window, w, window_name(w));
                    }
                });
            });
        });
        self.gpu_section(ui, p, window);
        ui.add_space(10.0);
        self.rails_section(ui, p, g.rails(), window);
        ui.add_space(8.0);
        self.calc_box(ui, p);
        ui.add_space(8.0);
        self.mangohud_row(ui, p);
        ui.add_space(4.0);
        self.log_row(ui, p);
    }

    /// The GPU sensor read rate, as matched to the card.
    pub(crate) fn sensor_rate(&self) -> Option<String> {
        let ms = self.feed.as_ref()?.period_ms.load(std::sync::atomic::Ordering::Relaxed);
        (ms > 0).then(|| format!("{:.0} Hz", 1000.0 / ms as f64))
    }

    fn gpu_section(&mut self, ui: &mut egui::Ui, p: Pal, window: f64) {
        ui.horizontal(|ui| {
            style::label(ui, "GPU");
            if let Some(r) = self.sensor_rate() {
                ui.label(RichText::new(format!("{r}, matched to the card")).size(11.0).color(p.faint))
                    .on_hover_text("Read as often as the card puts out new values (up to 20 Hz), measured again every 15 s");
            }
        });
        if let Some(e) = &self.mon.drv_error {
            style::muted(ui, format!("The driver's sensors cannot be read: {e}"));
            return;
        }
        let Some(d) = self.mon.drv_now else {
            style::muted(ui, "Waiting for the first reading");
            return;
        };
        let pk = self.mon.peaks;
        let why = self.uncorrected_why();
        let mut tiles: Vec<(&str, String, &str, Vec<String>, String)> = vec![];
        let mut notes = vec![];
        if d.cor_w.is_some() {
            notes.push(format!("reported {} W", num(d.r.power_w, 1)));
            notes.push(format!("factor {} (full {})", num(d.used, 2), num(d.base, 2)));
        } else if why.is_some() {
            notes.push("not corrected".into());
        }
        notes.push(format!("peak {} W", num(pk.power, 1)));
        let tip = match why {
            Some(w) => format!("As the card reports it. {w}."),
            None => "Board power corrected with GPM's formula: the stock / set Core IGain factor, ramped in from 5 W \
                up to the driver's highest power limit. Factor is the one used at this power; full is stock / set IGain."
                .into(),
        };
        tiles.push(("Board power", num(d.power(), 1), "W", notes, tip));
        tiles.push(("Hotspot", num(d.r.hotspot_c, 1), "°C",
            vec![format!("edge {}, delta {}", num(d.r.edge_c, 0), num(d.r.delta_c(), 0)), format!("peak {} °C", num(pk.hotspot, 1))],
            "Hotspot (junction) temperature; edge and hotspot minus edge".into()));
        tiles.push(("Memory", num(d.r.mem_c, 1), "°C", vec![], "Memory temperature".into()));
        tiles.push(("Core voltage", num(d.r.core_mv, 0), "mV", vec![], "VDDGFX as the driver reports it".into()));
        let src = if d.core_a_vrm { "from the VRM" } else { "estimated" };
        tiles.push(("Core current", num(d.core_a, 1), "A", vec![src.into(), format!("peak {} A", num(pk.current, 1))],
            "From the Core VRM when that rail is switched on below; otherwise GPM's estimate: board power / core voltage".into()));
        tiles.push(("Shader clock", num(d.r.sclk_mhz, 0), "MHz",
            vec![format!("memory {} MHz", num(d.r.mclk_mhz, 0)), format!("peak {} MHz", num(pk.sclk, 0))], "Shader and memory clock".into()));
        let gap = ui.spacing().item_spacing.x;
        let per = (((ui.available_width() + gap) / (TILE_W + gap)).floor() as usize).clamp(1, tiles.len());
        for row in tiles.chunks(per) {
            ui.horizontal(|ui| {
                for (name, v, u, notes, tip) in row {
                    tile(ui, p, name, v.clone(), u, notes, tip);
                }
            });
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            for (gr, name) in GROUPS {
                let mut on = self.mon.groups.contains(&gr);
                chip(ui, p, &mut on, name, "Show this graph");
                if on { self.mon.groups.insert(gr) } else { self.mon.groups.remove(&gr) };
            }
        });
        let end = d.t;
        let pts = |f: &dyn Fn(&Drv) -> Option<f64>| -> Vec<[f64; 2]> {
            self.mon.drv.iter().filter(|x| end - x.t <= window).filter_map(|x| f(x).filter(|v| v.is_finite()).map(|v| [x.t, v])).collect()
        };
        for gr in self.mon.groups.clone() {
            let (lines, u, dec): (Vec<PlotLine>, &str, usize) = match gr {
                Group::Power => (vec![("Corrected", p.watts, pts(&|x| x.cor_w)), ("Reported", p.total, pts(&|x| x.r.power_w))], "W", 0),
                Group::Temps => (vec![
                    ("Hotspot", p.watts, pts(&|x| x.r.hotspot_c)), ("Edge", p.amps, pts(&|x| x.r.edge_c)),
                    ("Memory", p.volts, pts(&|x| x.r.mem_c)), ("Delta", p.total, pts(&|x| x.r.delta_c())),
                ], "°C", 0),
                Group::Voltage => (vec![("Core", p.volts, pts(&|x| x.r.core_mv))], "mV", 0),
                Group::Current => (vec![("Core", p.amps, pts(&|x| x.core_a))], "A", 0),
                Group::Clocks => (vec![("Shader", p.watts, pts(&|x| x.r.sclk_mhz)), ("Memory", p.volts, pts(&|x| x.r.mclk_mhz))], "MHz", 0),
                Group::Scaling => (vec![("Used", p.amps, pts(&|x| x.used)), ("Full", p.total, pts(&|x| x.base))], "x", 2),
            };
            let name = GROUPS.iter().find(|g| g.0 == gr).map(|g| g.1).unwrap_or_default();
            ui.add_space(4.0);
            style::box_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                style::label(ui, name);
                multi(ui, &format!("grp-{gr:?}"), lines, u, dec, 140.0, window);
            });
        }
    }

    fn rails_section(&mut self, ui: &mut egui::Ui, p: Pal, rails: &[Rail], window: f64) {
        ui.horizontal(|ui| {
            style::label(ui, "VRM rails");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if let Some(m) = style::segmented(ui, self.mon.metric, &[(Metric::Volts, "Volts"), (Metric::Amps, "Amps"), (Metric::Watts, "Watts")]) {
                    self.mon.metric = m;
                }
            });
        });
        // Rail switches. Each one switched on is polled over I2C.
        ui.horizontal_wrapped(|ui| {
            chip(ui, p, &mut self.mon.total_on, "Rails total", "Sum of every rail's VRM reading. Polls all rails.");
            for r in rails {
                let mut on = self.mon.on.get(r) == Some(&true);
                chip(ui, p, &mut on, r.name(), "Poll this rail's VRM");
                self.mon.on.insert(*r, on);
            }
        });
        ui.add_space(4.0);
        let corr_on = self.cfg.correction_on();
        if self.mon.total_on {
            style::box_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(190.0);
                        style::label(ui, "Rails total");
                        match self.mon.total.now {
                            Some(t) => {
                                ui.label(RichText::new(format!("{:.1} W", t.w)).monospace().size(24.0).strong());
                                if t.corrected() {
                                    style::muted(ui, format!("corrected, raw {:.1} W", t.w_raw));
                                }
                            }
                            None => {
                                style::muted(ui, "Waiting for every rail");
                            }
                        }
                    });
                    ui.vertical(|ui| graph(ui, "total", &self.mon.total, Metric::Watts, p.total, 64.0, window));
                });
            });
            ui.add_space(4.0);
        }
        let shown: Vec<Rail> = rails.iter().copied().filter(|r| self.mon.on.get(r) == Some(&true)).collect();
        if shown.is_empty() && !self.mon.total_on {
            style::muted(ui, "Switch on a rail to read its VRM.");
        }
        let cols = ((ui.available_width() / 330.0).floor() as usize).clamp(1, 3);
        for row in shown.chunks(cols) {
            ui.columns(cols, |cs| {
                for (ui, r) in cs.iter_mut().zip(row) {
                    self.rail_card(ui, p, *r, window, corr_on);
                }
            });
        }
    }

    /// GPM's power limit calculator, filled from the card.
    fn calc_box(&mut self, ui: &mut egui::Ui, p: Pal) {
        let Some(d) = self.mon.drv_now else { return };
        let (Some(cap), Some(max)) = (d.r.cap_w, d.r.cap_max_w) else { return };
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "Power limit");
            let Some((set, stock)) = self.core_igain().filter(|_| self.cfg.correction_on()) else {
                style::muted(ui, format!("Set to {cap:.0} W. With correction on and stock Core IGain known, this shows what that really allows."));
                return;
            };
            let (actual, base, _) = sensors::gpm_correct(cap, set, stock, max);
            if base <= 1.0 {
                ui.label(format!("Set to {cap:.0} W. Core IGain {set} is at or above stock ({stock}), so the card draws what it reports."));
                return;
            }
            ui.horizontal_wrapped(|ui| {
                ui.label(format!("Set to {cap:.0} W, which really allows about"));
                ui.label(RichText::new(format!("{actual:.0} W")).strong());
                style::muted(ui, format!("at Core IGain {set}, stock {stock}"));
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("To really draw");
                ui.add(egui::TextEdit::singleline(&mut self.mon.calc_want).desired_width(60.0).font(egui::TextStyle::Monospace).char_limit(5).hint_text("300"));
                let t = self.mon.calc_want.trim();
                let want: Option<f64> = (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse().ok()).flatten().filter(|w| *w > 0.0);
                match want {
                    Some(w) => {
                        let (s, _) = sensors::gpm_set_for(w, set, stock, max);
                        ui.label("W, set the limit to");
                        ui.label(RichText::new(format!("{s:.0} W")).strong());
                        if let (Some(lo), true) = (Some(max), s > max) {
                            ui.label(RichText::new(format!("(above the driver's highest, {lo:.0} W)")).size(12.0).color(p.warn));
                        }
                    }
                    None if !t.is_empty() => {
                        ui.label(RichText::new("Whole watts above 0").size(12.0).color(p.err));
                    }
                    None => {
                        ui.label("W.");
                    }
                }
            });
            style::muted(ui, "The limit itself is set in your driver tool (for example LACT); RustyRGT only reads it.");
        });
    }

    fn rail_card(&mut self, ui: &mut egui::Ui, p: Pal, r: Rail, window: f64, corr_on: bool) {
        let m = self.mon.metric;
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let s = self.mon.series.get(&r);
            ui.horizontal(|ui| {
                ui.label(RichText::new(r.name()).strong());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(s) = s {
                        let end = s.pts.back().map(|p| p.t).unwrap_or(0.0);
                        let max = s.pts.iter().filter(|p| end - p.t <= window).map(|p| p.get(m)).fold(f64::NEG_INFINITY, f64::max);
                        if max.is_finite() {
                            ui.label(RichText::new(format!("max {} {}", fmt(m, max), unit(m))).size(12.0).color(p.faint));
                        }
                    }
                    if corr_on && s.and_then(|s| s.now).is_some_and(|n| n.corrected()) {
                        ui.label(RichText::new("corrected").size(12.0).color(p.muted)).on_hover_text("Current and power are corrected for IGain");
                    }
                });
            });
            let now = s.and_then(|s| s.now);
            ui.columns(3, |c| {
                for (ui, (k, col)) in c.iter_mut().zip([(Metric::Volts, p.volts), (Metric::Amps, p.amps), (Metric::Watts, p.watts)]) {
                    let v = now.map(|n| fmt(k, n.get(k))).unwrap_or_else(|| "-".into());
                    let mut t = RichText::new(v).monospace().size(19.0).strong().color(col);
                    if k == m {
                        t = t.underline();
                    }
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 3.0;
                        ui.label(t);
                        ui.label(RichText::new(unit(k)).size(11.0).color(p.muted));
                    });
                }
            });
            match s {
                Some(s) => {
                    let col = match m {
                        Metric::Volts => p.volts,
                        Metric::Amps => p.amps,
                        Metric::Watts => p.watts,
                    };
                    graph(ui, &format!("g-{}", r.key()), s, m, col, 64.0, window);
                }
                None => {
                    ui.add_space(64.0);
                }
            }
        });
    }

    /// Switches MangoHud mode. On: writes RustyRGT's MangoHud config (from a
    /// copy of the user's) and starts feeding values. Off: shows "-".
    pub(crate) fn set_mangohud(&mut self, on: bool) {
        if on {
            let Some(user) = self.write_mangohud_conf() else { return };
            let from = if user { ", with your MangoHud.conf copied in" } else { "" };
            self.log.push(Level::Info, format!("MangoHud mode on. Config written to {}{from}.", self.mangohud_conf().display()));
        } else {
            self.blank_mangohud();
            self.log.push(Level::Info, "MangoHud mode off.");
        }
        self.save_cfg("mangohud_feed", json!(on));
        self.sync_mangohud();
    }

    /// Writes RustyRGT's MangoHud config with the chosen size and position.
    /// Some(whether the user's MangoHud.conf was copied in), None on error.
    fn write_mangohud_conf(&mut self) -> Option<bool> {
        let user = rgt::mangohud::user_config_path().and_then(|p| std::fs::read_to_string(p).ok());
        let look = self.cfg.mangohud_look();
        match rgt::mangohud::write_config(&self.mangohud_conf(), user.as_deref(), &self.mon.mh_dir, &look) {
            Ok(()) => Some(user.is_some()),
            Err(e) => {
                self.log.push(Level::Error, format!("Cannot write the MangoHud config: {e}"));
                None
            }
        }
    }

    /// Saves a new MangoHud size and position. With MangoHud mode on the
    /// config is rewritten, and a running game's MangoHud reloads it.
    pub(crate) fn set_mangohud_look(&mut self, look: rgt::mangohud::Look) {
        if let Err(e) = look.check() {
            self.log.push(Level::Error, e);
            return;
        }
        self.save_cfg("mangohud_scale", look.scale.map(|s| json!(s)).unwrap_or(serde_json::Value::Null));
        self.save_cfg("mangohud_position", look.position.as_ref().map(|p| json!(p)).unwrap_or(serde_json::Value::Null));
        self.save_cfg("mangohud_power_in_gpu", json!(look.power_in_gpu));
        if self.cfg.flag("mangohud_feed") {
            self.write_mangohud_conf();
        }
    }

    /// MangoHud size and position controls.
    pub(crate) fn mangohud_look_ui(&mut self, ui: &mut egui::Ui) {
        let now = self.cfg.mangohud_look();
        let mut look = now.clone();
        let mut done = false;
        ui.horizontal_wrapped(|ui| {
            ui.label("Size");
            let shown = look.scale.map(|s| format!("{}x", rgt::mangohud::scale_text(s))).unwrap_or_else(|| "Your config".into());
            egui::ComboBox::from_id_salt("mh_scale").width(110.0).selected_text(shown).show_ui(ui, |ui| {
                done |= ui.selectable_value(&mut look.scale, None, "Your config")
                    .on_hover_text("Whatever your MangoHud.conf says, else MangoHud's normal size").changed();
                for v in [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0] {
                    done |= ui.selectable_value(&mut look.scale, Some(v), format!("{}x", rgt::mangohud::scale_text(v))).changed();
                }
            });
            if let Some(s) = look.scale.as_mut() {
                let r = ui.add(egui::DragValue::new(s).speed(0.01).range(0.1..=f64::MAX).max_decimals(2).suffix("x"))
                    .on_hover_text("Drag or type any size");
                done |= r.changed();
            }
            ui.add_space(8.0);
            ui.label("Position");
            let name = |p: &str| {
                let mut c = p.replace('-', " ");
                c[..1].make_ascii_uppercase();
                c
            };
            let shown = look.position.as_deref().map(name).unwrap_or_else(|| "Your config".into());
            egui::ComboBox::from_id_salt("mh_pos").width(130.0).selected_text(shown).show_ui(ui, |ui| {
                done |= ui.selectable_value(&mut look.position, None, "Your config").changed();
                for p in rgt::mangohud::POSITIONS {
                    done |= ui.selectable_value(&mut look.position, Some(p.to_string()), name(p)).changed();
                }
            });
        });
        done |= ui.checkbox(&mut look.power_in_gpu, "Corrected power in MangoHud's GPU section")
            .on_hover_text("Shows corrected board power on the row right under MangoHud's GPU row and switches off \
                MangoHud's own GPU power, which is the uncorrected reading. MangoHud has no way to put a \
                value inside the GPU row itself.")
            .changed();
        if done && look != now {
            self.set_mangohud_look(look);
        }
    }

    /// RustyRGT's own MangoHud config, next to its settings.
    pub(crate) fn mangohud_conf(&self) -> PathBuf {
        self.cfg.dir().join("mangohud.conf")
    }

    /// Shown while MangoHud mode is on: how to start a game with it.
    fn mangohud_row(&mut self, ui: &mut egui::Ui, p: Pal) {
        if !self.cfg.flag("mangohud_feed") {
            return;
        }
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "MangoHud mode");
            let launch = rgt::mangohud::launch_option(&self.mangohud_conf());
            ui.horizontal_wrapped(|ui| {
                ui.label("Start games with this launch option:");
                ui.add(egui::Label::new(RichText::new(&launch).monospace().size(12.0)).truncate());
            });
            ui.horizontal_wrapped(|ui| {
                if ui.button("Copy launch option").clicked() {
                    ui.ctx().copy_text(launch.clone());
                    self.log.push(Level::Info, "Launch option copied. In Steam: game Properties, Launch Options.");
                }
                if style::ghost(ui, true, "Copy config lines").on_hover_text("Only the RustyRGT lines, to add to a MangoHud config yourself").clicked() {
                    ui.ctx().copy_text(rgt::mangohud::config_lines(&self.mon.mh_dir));
                }
                if style::ghost(ui, true, "Open config").clicked() {
                    open_path(&self.mangohud_conf());
                }
            });
            self.mangohud_look_ui(ui);
            style::muted(ui, "Size and position change in-game straight away. \
                Keep RustyRGT open and connected while you play. Without it the lines show \"-\". \
                Changed your own MangoHud.conf? Switch MangoHud mode off and on to copy it in again.");
        });
    }

    fn log_row(&mut self, ui: &mut egui::Ui, p: Pal) {
        ui.horizontal_wrapped(|ui| {
            if self.mon.logging {
                style::dot(ui, p.err);
                ui.label("Logging");
                let secs = self.mon.log_started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                ui.label(RichText::new(format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)).monospace().color(p.muted));
                let place = self.mon.log_path.clone().map(|p| p.display().to_string()).unwrap_or_else(|| self.mon.log_dir.clone());
                ui.add(egui::Label::new(RichText::new(place).monospace().size(12.0).color(p.faint)).truncate());
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::danger(ui, true, "Stop").clicked() {
                        self.mon.stop_log();
                        self.log.push(Level::Info, "Logging stopped.");
                    }
                    if style::ghost(ui, true, "Open folder").clicked() {
                        open_path(Path::new(&self.mon.log_dir));
                    }
                });
            } else {
                if ui.button("Start logging").on_hover_text(format!("Writes to {}", self.mon.log_dir)).clicked() {
                    match self.start_log() {
                        Ok(m) => self.log.push(Level::Info, m),
                        Err(e) => self.log.push(Level::Error, format!("Cannot start logging: {e}")),
                    }
                }
                if let Some(full) = style::segmented(ui, self.mon.full, &[(false, "CSV"), (true, "CSV + fast rail log")]) {
                    self.mon.full = full;
                    let t = if full { "Full (20Hz)" } else { "Graph" };
                    self.save_cfg("logging_rate", json!(t));
                }
            }
        });
    }
}

fn window_name(w: u32) -> String {
    if w < 60 { format!("{w} s") } else { format!("{} min", w / 60) }
}
