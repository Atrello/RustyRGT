//! Profiles: saved profiles with a preview of what each would change, and
//! the automatic backups. Loading goes through the same review dialog.

use crate::style::{self, Pal};
use crate::{open_path, App, Level};
use eframe::egui::{self, RichText};
use rgt::gpu::{GpuType, Setting};
use rgt::profile;
use rgt::session::Why;
use rgt::tuner::Snapshot;
use rgt::worker::Cmd;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

pub(crate) struct Backup {
    pub path: PathBuf,
    pub when: String,
    pub before_restore: bool,
    /// Settings that differ from the card; Err if the file cannot be used.
    pub differs: Result<usize, String>,
}

/// (setting, card field, profile field) rows, notes, warnings.
pub(crate) type PlanView = (Vec<(Setting, u16, u16)>, Vec<String>, Vec<String>);

pub(crate) struct Preview {
    path: PathBuf,
    mtime: Option<SystemTime>,
    live: Snapshot,
    pub result: Result<PlanView, String>,
}

#[derive(Default)]
pub(crate) struct Prof {
    pub files: Vec<PathBuf>,
    pub backups: Vec<Backup>,
    listed_at: Option<Instant>,
    pub selected: Option<PathBuf>,
    pub preview: Option<Preview>,
    pub name: String,
}

impl Prof {
    pub fn refresh_soon(&mut self) {
        self.listed_at = None;
    }

    pub fn forget(&mut self) {
        self.preview = None;
        self.backups.clear();
        self.listed_at = None;
    }
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// A profile name typed in the app, as a file name. Refuses anything that
/// could point outside the folder.
pub(crate) fn file_name(name: &str) -> Result<String, String> {
    let n = name.trim();
    let n = n.strip_suffix(".json").unwrap_or(n);
    if n.is_empty() {
        return Err("Type a name first".into());
    }
    if n.len() > 100 {
        return Err("Name is too long".into());
    }
    if n.starts_with('.') || !n.chars().all(|c| c.is_ascii_alphanumeric() || " _-.".contains(c)) {
        return Err("Use letters, numbers, spaces, dots, - and _ only".into());
    }
    Ok(format!("{n}.json"))
}

fn plan(path: &Path, gpu: GpuType, live: &Snapshot) -> Result<PlanView, String> {
    let raw = profile::load_raw(path)?;
    let pl = profile::plan(&raw, gpu, live, None)?;
    let rows = pl.changes.iter()
        .filter_map(|c| live.get(&c.setting).map(|r| (c.setting, r & c.setting.field_mask(), c.field)))
        .collect();
    Ok((rows, pl.notes, pl.cautions.into_iter().map(|c| c.0).collect()))
}

/// "backup-<nanos>.json" to a local time.
fn when(name: &str) -> String {
    let digits: String = name.chars().filter(|c| c.is_ascii_digit()).collect();
    let Ok(ns) = digits.parse::<u128>() else { return name.to_string() };
    let secs = (ns / 1_000_000_000) as i64;
    match chrono::DateTime::from_timestamp(secs, 0) {
        Some(t) => {
            let t = t.with_timezone(&chrono::Local);
            if t.date_naive() == chrono::Local::now().date_naive() { t.format("Today %H:%M:%S").to_string() } else { t.format("%b %d %H:%M").to_string() }
        }
        None => name.to_string(),
    }
}

impl App {
    fn profile_dir(&self) -> String {
        self.cfg.text("profile_directory").unwrap_or_default()
    }

    fn list_profiles(&mut self, force: bool) {
        if !force && self.prof.listed_at.is_some_and(|t| t.elapsed() < Duration::from_secs(3)) {
            return;
        }
        let dir = self.profile_dir();
        let mut files: Vec<PathBuf> = if dir.is_empty() { vec![] } else {
            std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "json") && p.is_file()).collect()
        };
        files.sort();
        files.truncate(1000);
        self.prof.files = files;
        let mut b: Vec<PathBuf> = std::fs::read_dir(self.work_dir().join("backups")).into_iter().flatten().flatten().map(|e| e.path())
            .filter(|p| p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                (n.starts_with("backup-") || n.starts_with("before-restore-")) && n.ends_with(".json")
            }))
            .collect();
        // Names hold the time, so sorting by the number part sorts by time.
        b.sort_by_key(|p| p.file_name().map(|n| n.to_string_lossy().chars().filter(|c| c.is_ascii_digit()).collect::<String>()).unwrap_or_default());
        b.reverse();
        b.truncate(20);
        let gpu = self.gpu;
        self.prof.backups = b.into_iter().map(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            let differs = match gpu {
                Some(g) => plan(&path, g, &self.live).map(|(rows, _, _)| rows.iter().filter(|r| r.1 != r.2).count()),
                None => Err("not connected".into()),
            };
            Backup { when: when(&name), before_restore: name.starts_with("before-restore-"), path, differs }
        }).collect();
        self.prof.listed_at = Some(Instant::now());
    }

    fn update_preview(&mut self) {
        let (Some(path), Some(g)) = (self.prof.selected.clone(), self.gpu) else {
            self.prof.preview = None;
            return;
        };
        let m = mtime(&path);
        if self.prof.preview.as_ref().is_some_and(|p| p.path == path && p.mtime == m && p.live == self.live) {
            return;
        }
        let result = plan(&path, g, &self.live);
        self.prof.preview = Some(Preview { path, mtime: m, live: self.live.clone(), result });
    }

    pub(crate) fn save_profile(&mut self) {
        let dir = self.profile_dir();
        if dir.is_empty() {
            self.log.push(Level::Error, "Choose a profile folder first.");
            return;
        }
        match file_name(&self.prof.name) {
            Err(e) => self.log.push(Level::Error, e),
            Ok(f) => {
                let p = Path::new(&dir).join(f);
                if p.exists() {
                    self.log.push(Level::Error, format!("{} exists. Profiles are never overwritten; choose a new name.", p.display()));
                } else {
                    self.send(Cmd::SaveProfile(p.clone()), true);
                    self.prof.selected = Some(p);
                    self.prof.name.clear();
                    self.prof.refresh_soon();
                }
            }
        }
    }

    pub(crate) fn profiles_ui(&mut self, ui: &mut egui::Ui) {
        if self.gpu.is_none() {
            return;
        }
        let p = style::pal(ui);
        self.list_profiles(false);
        self.update_preview();
        let dir = self.profile_dir();
        ui.horizontal(|ui| {
            style::heading(ui, "Profiles");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if style::ghost(ui, !dir.is_empty(), "Open folder").clicked() {
                    open_path(Path::new(&dir));
                }
                if style::ghost(ui, true, "Change folder").clicked() {
                    if let Some(d) = rfd::FileDialog::new().pick_folder() {
                        self.save_cfg("profile_directory", json!(d.display().to_string()));
                        self.list_profiles(true);
                    }
                }
                ui.add(egui::Label::new(RichText::new(if dir.is_empty() { "No folder chosen".to_string() } else { dir.clone() }).monospace().size(12.0).color(p.faint)).truncate());
            });
        });
        ui.add_space(6.0);
        let busy = self.busy();
        ui.columns(2, |c| {
            let (l, r) = c.split_at_mut(1);
            self.profile_list(&mut l[0], p, busy);
            self.profile_detail(&mut r[0], p, busy);
        });
        ui.add_space(6.0);
        self.backup_list(ui, p, busy);
    }

    fn profile_list(&mut self, ui: &mut egui::Ui, p: Pal, busy: bool) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            style::label(ui, "Saved");
            if self.prof.files.is_empty() {
                style::muted(ui, "No profiles in this folder.");
            }
            egui::ScrollArea::vertical().id_salt("plist").max_height(240.0).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.with_layout(egui::Layout::top_down_justified(egui::Align::LEFT), |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for f in self.prof.files.clone() {
                        let name = f.file_name().unwrap_or_default().to_string_lossy().into_owned();
                        let on = self.prof.selected.as_ref() == Some(&f);
                        if ui.selectable_label(on, name).clicked() {
                            self.prof.selected = Some(f);
                        }
                    }
                });
            });
            ui.horizontal(|ui| {
                let r = ui.add(egui::TextEdit::singleline(&mut self.prof.name).hint_text("New profile name").desired_width(ui.available_width() - 70.0).char_limit(100));
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if (ui.add_enabled(!busy, egui::Button::new("Save")).on_hover_text("Save the card's current values").clicked() || enter) && !busy {
                    self.save_profile();
                }
            });
            if style::ghost(ui, true, "Open a file elsewhere").clicked() {
                if let Some(f) = rfd::FileDialog::new().add_filter("JSON", &["json"]).pick_file() {
                    self.prof.selected = Some(f);
                }
            }
        });
    }

    fn profile_detail(&mut self, ui: &mut egui::Ui, p: Pal, busy: bool) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let Some(pv) = &self.prof.preview else {
                style::label(ui, "Preview");
                style::muted(ui, "Pick a profile to see what it would change.");
                return;
            };
            ui.label(RichText::new(pv.path.file_name().unwrap_or_default().to_string_lossy()).strong());
            let mut load = false;
            match &pv.result {
                Err(e) => {
                    style::banner(ui, &format!("Can't be loaded: {e}"), p.err, p.err_bg, None);
                }
                Ok((rows, notes, warns)) => {
                    let n = rows.iter().filter(|r| r.1 != r.2).count();
                    egui::Grid::new("pv").num_columns(3).spacing([18.0, 6.0]).striped(false).show(ui, |ui| {
                        style::label(ui, "Setting");
                        style::label(ui, "Card");
                        style::label(ui, "Profile");
                        ui.end_row();
                        for (s, now, new) in rows {
                            ui.label(s.label());
                            ui.label(RichText::new(s.describe(*now)).monospace().color(p.muted));
                            let t = RichText::new(s.describe(*new)).monospace();
                            ui.label(if now == new { t.color(p.faint) } else { t.strong() });
                            ui.end_row();
                        }
                    });
                    for w in warns {
                        ui.label(RichText::new(w).size(12.0).color(p.warn));
                    }
                    for x in notes {
                        style::muted(ui, x);
                    }
                    ui.horizontal(|ui| {
                        load = style::primary(ui, !busy && n > 0, "Load").on_hover_text("Shows the review dialog; nothing is written before you confirm").clicked();
                        if n == 0 {
                            style::muted(ui, "Already matches the card.");
                        }
                    });
                }
            }
            if load {
                let path = pv.path.clone();
                self.send(Cmd::Plan(path, Why::Change), true);
            }
        });
    }

    fn backup_list(&mut self, ui: &mut egui::Ui, p: Pal, busy: bool) {
        style::box_frame(p).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                style::label(ui, "Backups");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if style::ghost(ui, true, "Open folder").clicked() {
                        open_path(&self.work_dir().join("backups"));
                    }
                });
            });
            if self.prof.backups.is_empty() {
                style::muted(ui, "No backups yet.");
                return;
            }
            let mut restore = None;
            egui::Grid::new("backups").num_columns(4).spacing([24.0, 6.0]).show(ui, |ui| {
                style::label(ui, "Taken");
                style::label(ui, "Kind");
                style::label(ui, "Differs");
                ui.label("");
                ui.end_row();
                for b in &self.prof.backups {
                    ui.label(RichText::new(&b.when).monospace());
                    style::muted(ui, if b.before_restore { "Before a restore" } else { "Automatic" });
                    match &b.differs {
                        Ok(n) => ui.label(RichText::new(n.to_string()).monospace().color(if *n == 0 { p.faint } else { p.fg })),
                        Err(e) => ui.label(RichText::new("unreadable").color(p.err)).on_hover_text(e),
                    };
                    let ok = !busy && matches!(b.differs, Ok(n) if n > 0);
                    if ui.add_enabled(ok, egui::Button::new("Restore").small()).on_hover_text("Shows the review dialog first").clicked() {
                        restore = Some(b.path.clone());
                    }
                    ui.end_row();
                }
            });
            if let Some(path) = restore {
                self.send(Cmd::Plan(path, Why::Restore), true);
            }
        });
    }
}
