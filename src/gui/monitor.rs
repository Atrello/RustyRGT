//! Monitor: live readings from the controllers, graphs and logging. Only the
//! rails switched on here are polled.

use crate::style::{self, Pal};
use crate::{open_path, App, Level};
use eframe::egui::{self, Color32, RichText};
use egui_plot::{Line, Plot, PlotPoints};
use rgt::gpu::Rail;
use rgt::settings::Settings;
use rgt::telemetry::Log;
use rgt::tuner::Telemetry;
use rgt::worker::{Cmd, Poll};
use serde_json::json;
use std::collections::{BTreeMap, VecDeque};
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

pub(crate) struct Mon {
    pub on: BTreeMap<Rail, bool>,
    pub total_on: bool,
    pub metric: Metric,
    pub window: u32,
    pub paused: bool,
    pub full: bool,
    pub logging: bool,
    pub log_dir: String,
    log: Option<Log>,
    log_path: Option<PathBuf>,
    log_started: Option<Instant>,
    pub series: BTreeMap<Rail, Series>,
    pub total: Series,
    latest: BTreeMap<Rail, (f64, f64)>,
    pub began: Instant,
    sent: Poll,
}

impl Mon {
    pub fn new(cfg: &Settings, data: &Path) -> Self {
        Mon {
            on: BTreeMap::new(), total_on: false, metric: Metric::Watts, window: 120, paused: false,
            full: cfg.text("logging_rate").is_some_and(|r| r.starts_with("Full")),
            logging: false,
            log_dir: cfg.text("log_directory").unwrap_or_else(|| data.join("logs").display().to_string()),
            log: None, log_path: None, log_started: None,
            series: BTreeMap::new(), total: Series::default(), latest: BTreeMap::new(),
            began: Instant::now(), sent: Poll::default(),
        }
    }

    pub fn stop_log(&mut self) {
        if let Some(l) = self.log.take() {
            l.stop();
        }
        self.logging = false;
        self.log_started = None;
        self.log_path = None;
    }

    pub fn reset_connection(&mut self) {
        self.stop_log();
        self.on.clear();
        self.total_on = false;
        self.paused = false;
        self.clear();
        self.sent = Poll::default();
    }

    pub fn clear(&mut self) {
        self.series.clear();
        self.total = Series::default();
        self.latest.clear();
    }

    /// Records one reading. `cor` is the corrected (W, mA), if correction
    /// applies. Errors only come from the log file.
    pub fn sample(&mut self, rail: Rail, at: Instant, tel: Telemetry, cor: Option<(f64, f64)>, rails: &[Rail], hz: u32) -> Result<(), String> {
        let (w, ma) = (tel.watts(), tel.milliamps);
        let (cw, cma) = cor.unwrap_or((w, ma));
        self.latest.insert(rail, (w, cw));
        let t = at.saturating_duration_since(self.began).as_secs_f64();
        let pt = Pt { t, mv: tel.millivolts, a_raw: ma / 1000.0, w_raw: w, a: cma / 1000.0, w: cw };
        let s = self.series.entry(rail).or_default();
        s.now = Some(pt);
        let gap = Duration::from_secs_f64(0.9 / hz.max(1) as f64);
        if s.last.is_some_and(|l| at.saturating_duration_since(l) < gap) {
            return Ok(());
        }
        s.last = Some(at);
        if !self.paused {
            s.push(pt);
        }
        let mut res = Ok(());
        if let Some(Err(e)) = self.log.as_mut().map(|l| l.line(t, rail, tel.millivolts, cma)) {
            self.stop_log();
            res = Err(format!("Logging stopped: {e}"));
        }
        // Board power once per round, when every rail has been read.
        if self.total_on && rails.last() == Some(&rail) && rails.iter().all(|r| self.latest.contains_key(r)) {
            let (raw, c) = self.latest.values().fold((0.0, 0.0), |a, v| (a.0 + v.0, a.1 + v.1));
            let p = Pt { t, w_raw: raw, w: c, ..Default::default() };
            self.total.now = Some(p);
            if !self.paused {
                self.total.push(p);
            }
        }
        res
    }

    pub(crate) fn start_log(&mut self) -> Result<String, String> {
        self.stop_log();
        if self.full {
            // The worker writes it, at polling speed.
            self.logging = true;
            self.log_started = Some(Instant::now());
            return Ok(format!("Logging at full rate to {}", self.log_dir));
        }
        let l = Log::start(self.log_dir.as_ref())?;
        let msg = format!("Logging to {}", l.path.display());
        self.log_path = Some(l.path.clone());
        self.log = Some(l);
        self.logging = true;
        self.log_started = Some(Instant::now());
        Ok(msg)
    }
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

impl App {
    /// Tells the worker what to poll, only when that changes.
    pub(crate) fn sync_poll(&mut self) {
        let Some(g) = self.gpu else { return };
        let m = &self.mon;
        let full = m.logging && m.full;
        let p = Poll {
            rails: g.rails().iter().copied().filter(|r| m.total_on || m.on.get(r) == Some(&true)).collect(),
            interval: if full { Duration::from_millis(50) } else { Duration::from_secs_f64(1.0 / self.cfg.polling_hz() as f64) },
            full_log_dir: full.then(|| m.log_dir.clone().into()),
        };
        if p != self.mon.sent {
            self.mon.sent = p.clone();
            self.send(Cmd::Poll(p), false);
        }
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
                egui::ComboBox::from_id_salt("window").width(80.0).selected_text(window_name(self.mon.window)).show_ui(ui, |ui| {
                    for w in [30, 120, 300, 600] {
                        ui.selectable_value(&mut self.mon.window, w, window_name(w));
                    }
                });
                if let Some(m) = style::segmented(ui, self.mon.metric, &[(Metric::Volts, "Volts"), (Metric::Amps, "Amps"), (Metric::Watts, "Watts")]) {
                    self.mon.metric = m;
                }
            });
        });
        // Rail switches. Each one switched on is polled.
        ui.horizontal_wrapped(|ui| {
            let toggle = |ui: &mut egui::Ui, on: &mut bool, name: &str, tip: &str| {
                let t = RichText::new(name).size(12.5).color(if *on { p.fg } else { p.muted });
                let b = egui::Button::new(if *on { t.strong() } else { t }).fill(if *on { p.panel2 } else { Color32::TRANSPARENT })
                    .stroke(egui::Stroke::new(1.0_f32, if *on { p.line2 } else { p.line })).corner_radius(99);
                if ui.add(b).on_hover_text(tip).clicked() {
                    *on = !*on;
                }
            };
            toggle(ui, &mut self.mon.total_on, "Board power", "Sum of every rail. Polls all rails.");
            for r in g.rails() {
                let mut on = self.mon.on.get(r) == Some(&true);
                toggle(ui, &mut on, r.name(), "Poll this rail");
                self.mon.on.insert(*r, on);
            }
        });
        ui.add_space(6.0);
        let corr_on = self.cfg.flag("correct_power_current");
        if self.mon.total_on {
            style::box_frame(p).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.set_width(190.0);
                        style::label(ui, "Board power");
                        match self.mon.total.now {
                            Some(t) => {
                                ui.label(RichText::new(format!("{:.1} W", t.w)).monospace().size(28.0).strong());
                                if t.corrected() {
                                    style::muted(ui, format!("corrected, raw {:.1} W", t.w_raw));
                                }
                            }
                            None => {
                                style::muted(ui, "Waiting for every rail");
                            }
                        }
                    });
                    ui.vertical(|ui| graph(ui, "total", &self.mon.total, Metric::Watts, p.total, 70.0, window));
                });
            });
            ui.add_space(4.0);
        }
        let shown: Vec<Rail> = g.rails().iter().copied().filter(|r| self.mon.on.get(r) == Some(&true)).collect();
        if shown.is_empty() && !self.mon.total_on {
            ui.add_space(20.0);
            style::muted(ui, "Switch on a rail to start reading it.");
        }
        let cols = ((ui.available_width() / 330.0).floor() as usize).clamp(1, 3);
        for row in shown.chunks(cols) {
            ui.columns(cols, |cs| {
                for (ui, r) in cs.iter_mut().zip(row) {
                    self.rail_card(ui, p, *r, window, corr_on);
                }
            });
        }
        if self.mon.logging || self.mon.total_on || !shown.is_empty() {
            ui.add_space(8.0);
            self.log_row(ui, p);
        }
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
                    match self.mon.start_log() {
                        Ok(m) => self.log.push(Level::Info, m),
                        Err(e) => self.log.push(Level::Error, format!("Cannot start logging: {e}")),
                    }
                }
                if let Some(full) = style::segmented(ui, self.mon.full, &[(false, "Graph rate"), (true, "Full rate")]) {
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
