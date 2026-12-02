//! Headless GUI tests on the simulated card. No window, no hardware.

use super::*;
use crate::tune::stepped;
use std::fs;

struct T {
    a: App,
    c: egui::Context,
    dir: PathBuf,
    size: egui::Vec2,
}

impl T {
    fn new(name: &str) -> T {
        let dir = std::env::temp_dir().join(format!("rgt-gui-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let a = App::new(Settings::load(dir.join("settings.json")).unwrap(), dir.join("data"));
        let c = egui::Context::default();
        style::install(&c);
        T { a, c, dir, size: egui::vec2(1180.0, 800.0) }
    }

    fn sim(name: &str, g: GpuType) -> T {
        let mut t = T::new(name);
        t.a.connect(Some(g), &t.c.clone());
        t.until(|a| a.connected() && !a.live.is_empty() && !a.busy());
        t
    }

    fn with_bus(name: &str, b: SimBus) -> T {
        let mut t = T::new(name);
        t.a.test_bus = Some(b);
        t.a.connect(Some(GpuType::Rdna3), &t.c.clone());
        t.until(|a| a.connected() && !a.live.is_empty() && !a.busy());
        t
    }

    fn frame(&mut self) {
        let input = egui::RawInput { screen_rect: Some(egui::Rect::from_min_size(Default::default(), self.size)), ..Default::default() };
        let c = self.c.clone();
        let _ = c.run(input, |c| self.a.ui(c));
    }

    fn until(&mut self, f: impl Fn(&App) -> bool) {
        for _ in 0..600 {
            self.frame();
            if f(&self.a) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!("timed out; activity: {:?}", self.a.log.entries.iter().map(|e| &e.text).collect::<Vec<_>>());
    }

    fn idle(&mut self) {
        self.until(|a| !a.busy());
    }

    /// Data writes the worker journalled: one line before each write.
    fn journal(&self) -> usize {
        fs::read_to_string(self.a.work_dir().join("write-journal.log")).map(|t| t.lines().filter(|l| l.contains(" INTENT ")).count()).unwrap_or(0)
    }

    fn draft(&mut self, s: Setting, text: &str) {
        self.a.drafts.insert(s, text.to_string());
    }
}

impl Drop for T {
    fn drop(&mut self) {
        self.a.close();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

const CORE_VID: Setting = Setting::new(Rail::Gfx, Kind::Vid);
const CORE_IG: Setting = Setting::new(Rail::Gfx, Kind::IGain);
const MEM_VID: Setting = Setting::new(Rail::Mem, Kind::Vid);
const SOC_IG: Setting = Setting::new(Rail::Soc, Kind::IGain);

fn field(a: &App, s: Setting) -> u16 {
    a.live[&s] & s.field_mask()
}

#[test]
fn every_page_draws_in_every_look() {
    for g in [GpuType::Rdna3, GpuType::Rdna4] {
        let mut t = T::sim(&format!("pages-{g}"), g);
        t.a.mon.total_on = true;
        for r in g.rails() {
            t.a.mon.on.insert(*r, true);
        }
        t.until(|a| a.mon.total.now.is_some() && a.mon.drv.len() > 1);
        t.a.mon.groups = [monitor::Group::Power, monitor::Group::Temps, monitor::Group::Voltage, monitor::Group::Current,
            monitor::Group::Clocks, monitor::Group::Scaling].into_iter().collect();
        t.a.mon.calc_want = "350".into();
        t.draft(CORE_VID, "-50");
        t.draft(MEM_VID, "7");
        for (theme, zoom, size) in [("dark", 100, (1180.0, 800.0)), ("light", 200, (760.0, 520.0)), ("system", 80, (2560.0, 1440.0))] {
            t.a.cfg.set("theme", json(theme)).unwrap();
            t.a.cfg.set("ui_zoom", serde_json::json!(zoom)).unwrap();
            t.size = egui::vec2(size.0, size.1);
            for p in [Page::Card, Page::Tune, Page::Profiles, Page::Monitor, Page::Settings] {
                t.a.page = p;
                t.frame();
                t.frame();
                assert_eq!(t.a.page, p);
            }
            t.a.review();
            t.frame();
            t.a.pending = None;
        }
        t.a.log.open = true;
        t.frame();
        assert_eq!(t.journal(), 0, "drawing never writes");
    }
}

fn json(s: &str) -> serde_json::Value {
    serde_json::json!(s)
}

#[test]
fn invalid_input_blocks_and_sends_nothing() {
    let mut t = T::sim("invalid", GpuType::Rdna3);
    let bad = ["", " ", "+", "-", "++5", "+-5", "5.0", "0x10", "1e3", "５", "٥", "5 5", "abc", "-0x5",
        "99999999999999999999999", "-85", "405", "7", "-3", "1_0"];
    for b in bad {
        t.a.drafts.clear();
        t.draft(CORE_VID, b);
        let (ch, n) = t.a.wanted();
        assert_eq!(n, 1, "{b:?} must be invalid");
        assert!(ch.is_empty());
        t.a.review();
        assert!(t.a.pending.is_none(), "{b:?} must not open the dialog");
    }
    for (s, b) in [(CORE_IG, "0"), (CORE_IG, "2048"), (CORE_IG, "-1"), (MEM_VID, "150"), (MEM_VID, "-155")] {
        t.a.drafts.clear();
        t.draft(s, b);
        assert_eq!(t.a.wanted().1, 1, "{b:?}");
    }
    // One bad field blocks the good ones too.
    t.a.drafts.clear();
    t.draft(CORE_IG, "600");
    t.draft(MEM_VID, "7");
    assert_eq!(t.a.wanted().1, 1);
    t.a.review();
    assert!(t.a.pending.is_none());
    t.frame();
    assert_eq!(t.journal(), 0);
    // Range ends are allowed: full control.
    for (s, v) in [(CORE_VID, "400"), (CORE_VID, "-80"), (MEM_VID, "145"), (MEM_VID, "-150"), (CORE_IG, "1"), (CORE_IG, "2047"), (CORE_VID, " +25 ")] {
        t.a.drafts.clear();
        t.draft(s, v);
        assert_eq!(t.a.wanted().1, 0, "{v:?}");
    }
}

#[test]
fn several_rails_one_write_in_order() {
    let mut t = T::sim("multi", GpuType::Rdna3);
    t.draft(MEM_VID, "-25");
    t.draft(SOC_IG, "500");
    t.draft(CORE_VID, "-50");
    t.draft(CORE_IG, "683"); // equals the card: not a change
    let (ch, bad) = t.a.wanted();
    assert_eq!(bad, 0);
    let order: Vec<&str> = ch.iter().map(|c| c.setting.json_key()).collect();
    assert_eq!(order, ["GFX_VID", "SoC_CGO", "VRAM_VID"], "RGT.py's order");
    t.a.review();
    assert!(t.a.pending.is_some());
    for _ in 0..5 {
        t.frame(); // showing the dialog writes nothing
    }
    assert_eq!(t.journal(), 0);
    t.a.start_write();
    t.a.start_write(); // a second click does nothing
    t.idle();
    assert_eq!(field(&t.a, CORE_VID), pmbus::vid_mv_to_field(-50));
    assert_eq!(field(&t.a, MEM_VID), pmbus::vid_mv_to_field(-25));
    assert_eq!(field(&t.a, SOC_IG), 500);
    assert_eq!(field(&t.a, CORE_IG), 683);
    assert_eq!(t.journal(), 3, "exactly three writes");
    assert!(t.a.drafts.is_empty(), "drafts that now match the card are dropped");
    assert!(t.a.reboot_hint);
    assert!(t.a.log.banner.is_none());
}

#[test]
fn cancel_and_disconnect_write_nothing() {
    let mut t = T::sim("cancel", GpuType::Rdna3);
    t.draft(CORE_IG, "600");
    t.a.review();
    t.a.pending = None; // Cancel / Esc
    t.frame();
    assert_eq!(t.a.drafts.len(), 1, "cancel keeps the edit");
    t.a.review();
    assert!(t.a.pending.is_some());
    t.a.disconnect();
    assert!(t.a.pending.is_none() && t.a.drafts.is_empty() && t.a.page == Page::Card);
    t.a.start_write(); // nothing left to write, no connection
    t.frame();
    t.a.connect(Some(GpuType::Rdna3), &t.c.clone());
    t.until(|a| a.connected() && !a.busy());
    assert_eq!(field(&t.a, CORE_IG), 683);
    assert_eq!(t.journal(), 0);
}

#[test]
fn failed_write_keeps_edits_and_rolls_back() {
    let mut b = SimBus::rdna3();
    b.stuck.push((0x26, 0, 0x23)); // Mem offset ignores writes
    let mut t = T::with_bus("reject", b);
    t.draft(CORE_VID, "-50");
    t.draft(MEM_VID, "-25");
    t.a.review();
    t.a.start_write();
    t.idle();
    assert!(t.a.connected());
    assert!(t.a.log.banner.as_deref().is_some_and(|e| e.contains("rolled back")), "{:?}", t.a.log.banner);
    assert_eq!(field(&t.a, CORE_VID), 0, "Core was rolled back");
    assert_eq!(field(&t.a, MEM_VID), 0);
    assert_eq!(t.a.drafts.len(), 2, "what was typed is kept");
}

#[test]
fn unknown_state_disconnects() {
    let mut b = SimBus::rdna3();
    b.die_after_write = true;
    let mut t = T::with_bus("dead", b);
    t.a.page = Page::Tune;
    t.draft(CORE_IG, "600");
    t.a.review();
    t.a.start_write();
    t.until(|a| !a.connected());
    assert_eq!(t.a.page, Page::Card);
    assert!(t.a.log.banner.as_deref().is_some_and(|e| e.contains("unknown")));
    assert!(t.a.drafts.is_empty() && t.a.pending.is_none() && !t.a.busy());
    t.a.page = Page::Tune;
    t.frame();
    assert_eq!(t.a.page, Page::Card, "pages that need a card are closed");
}

#[test]
fn card_changes_under_an_edit() {
    let mut t = T::sim("under", GpuType::Rdna3);
    t.draft(CORE_IG, "600");
    t.draft(SOC_IG, "abc");
    t.a.send(Cmd::Apply(vec![Change { setting: CORE_IG, field: 600 }], Why::Change), true);
    t.idle();
    assert!(!t.a.drafts.contains_key(&CORE_IG), "edit equal to the new card value is dropped");
    assert_eq!(t.a.drafts.get(&SOC_IG).map(String::as_str), Some("abc"), "invalid text stays");
    t.draft(CORE_IG, "650");
    t.a.refresh();
    t.idle();
    assert_eq!(t.a.drafts.get(&CORE_IG).map(String::as_str), Some("650"));
}

#[test]
fn steps_snap_and_stop_at_the_ends() {
    let v = |x| stepped(CORE_VID, x, true, false);
    assert_eq!((v(0), v(7), v(-3), v(395), v(400)), (5, 10, 0, 400, 400));
    let d = |x| stepped(CORE_VID, x, false, false);
    assert_eq!((d(0), d(7), d(-3), d(-80), d(10)), (-5, 5, -5, -80, 5));
    assert_eq!(stepped(CORE_VID, 0, true, true), 50);
    assert_eq!(stepped(CORE_IG, 2040, true, true), 2047);
    assert_eq!(stepped(CORE_IG, 1, false, false), 1);
    assert_eq!(stepped(CORE_VID, i64::MAX, true, false), 400);
    assert_eq!(stepped(CORE_VID, i64::MIN, false, true), -80);
    for x in -200..500 {
        let s = stepped(CORE_VID, x, x % 2 == 0, false);
        assert!(gpu::validate(CORE_VID, s, None).is_ok(), "{x} -> {s}");
    }
}

#[test]
fn profile_names_are_checked() {
    use crate::profiles::file_name;
    assert_eq!(file_name(" daily uv ").as_deref(), Ok("daily uv.json"));
    assert_eq!(file_name("a.json").as_deref(), Ok("a.json"));
    for bad in ["", "  ", ".hidden", "../x", "a/b", "a\\b", "x\u{0}", "ü", &"x".repeat(101)] {
        assert!(file_name(bad).is_err(), "{bad:?}");
    }
}

#[test]
fn profiles_preview_save_and_restore() {
    let mut t = T::sim("prof", GpuType::Rdna3);
    let pdir = t.dir.join("profiles");
    fs::create_dir_all(&pdir).unwrap();
    fs::write(pdir.join("uv.json"), r#"{"GFX_VID":"0x1f6","GFX_CGO":"0x22ab"}"#).unwrap();
    fs::write(pdir.join("dup.json"), r#"{"GFX_VID":"0x0","GFX_VID":"0x5"}"#).unwrap();
    fs::write(pdir.join("rdna4.json"), r#"{"GFX_LLGAIN":"0x40"}"#).unwrap();
    t.a.cfg.set("profile_directory", serde_json::json!(pdir.display().to_string())).unwrap();
    t.a.page = Page::Profiles;
    t.frame();
    assert_eq!(t.a.prof.files.len(), 3);
    for (f, ok) in [("dup.json", false), ("rdna4.json", false), ("uv.json", true)] {
        t.a.prof.selected = Some(pdir.join(f));
        t.frame();
        let pv = t.a.prof.preview.as_ref().unwrap();
        assert_eq!(pv.result.is_ok(), ok, "{f}");
    }
    // Loading only plans; the dialog is the only way to write.
    t.a.send(Cmd::Plan(pdir.join("uv.json"), Why::Change), true);
    t.until(|a| a.pending.is_some());
    assert_eq!(t.journal(), 0);
    t.a.start_write(); // still busy planning: refused, dialog stays
    assert!(t.a.pending.is_some());
    t.idle();
    t.a.start_write();
    t.idle();
    assert_eq!(field(&t.a, CORE_VID), pmbus::vid_mv_to_field(-50));
    // Saving never overwrites.
    t.a.prof.name = "uv".into();
    t.a.save_profile();
    assert!(t.a.log.banner.as_deref().is_some_and(|e| e.contains("exists")));
    t.a.prof.name = "mine".into();
    t.a.save_profile();
    t.idle();
    assert!(pdir.join("mine.json").exists());
    // Backups: one on connect, one before the write. Restore the first.
    t.a.prof.refresh_soon();
    t.frame();
    let b = &t.a.prof.backups;
    assert_eq!(b.len(), 2, "{:?}", b.iter().map(|b| &b.path).collect::<Vec<_>>());
    assert!(b.iter().all(|b| b.differs == Ok(1)));
    let first = b.last().unwrap().path.clone();
    t.a.send(Cmd::Plan(first, Why::Restore), true);
    t.until(|a| a.pending.is_some());
    t.idle();
    t.a.start_write();
    t.idle();
    assert_eq!(field(&t.a, CORE_VID), 0);
}

#[test]
fn rdna4_has_load_line_and_no_usr() {
    let mut t = T::sim("r4", GpuType::Rdna4);
    let ll = Setting::new(Rail::Gfx, Kind::LlGain);
    assert!(t.a.live.contains_key(&ll));
    assert!(!t.a.gpu.unwrap().rails().contains(&Rail::Usr));
    t.draft(ll, "0");
    t.a.review();
    t.a.start_write();
    t.idle();
    assert_eq!(field(&t.a, ll), 0, "0 is allowed, with a warning");
    t.draft(ll, "256");
    assert_eq!(t.a.wanted().1, 1);
}

#[test]
fn monitor_corrects_every_rail_and_sums_board_power() {
    let mut t = T::sim("mon", GpuType::Rdna3);
    t.a.cfg.set("correct_power_current", serde_json::json!(true)).unwrap();
    t.a.send(Cmd::Apply(vec![Change { setting: SOC_IG, field: 256 }], Why::Change), true);
    t.idle();
    t.a.mon.total_on = true;
    t.until(|a| a.mon.total.now.is_some() && a.mon.series.get(&Rail::Soc).and_then(|s| s.now).is_some());
    let soc = t.a.mon.series[&Rail::Soc].now.unwrap();
    let f = 513.0 / 256.0;
    assert!((soc.a / soc.a_raw - f).abs() < 1e-9, "SoC corrected by stock/IGain");
    let core = t.a.mon.series[&Rail::Gfx].now.unwrap();
    assert_eq!((core.a, core.w), (core.a_raw, core.w_raw), "Core at stock: unchanged");
    let tot = t.a.mon.total.now.unwrap();
    assert!(tot.w > tot.w_raw);
    // Logging to a folder that cannot exist reports and stays off.
    t.a.mon.log_dir = "/proc/nope/logs".into();
    assert!(t.a.start_log().is_err());
    assert!(!t.a.mon.logging);
}

#[test]
fn args() {
    let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    assert_eq!(a(&[]), Ok(None));
    assert_eq!(a(&["--sim"]), Ok(Some(GpuType::Rdna3)));
    assert_eq!(a(&["--sim=rdna4"]), Ok(Some(GpuType::Rdna4)));
    assert!(a(&["--sim=rdna5"]).is_err() && a(&["--write"]).is_err());
}

#[test]
fn simulator_never_saves_stock() {
    let t = T::sim("stock", GpuType::Rdna3);
    assert!(t.a.cfg.stock_igain(Rail::Gfx).is_none());
    assert_eq!(t.a.stock(Rail::Gfx), Some(683));
}

#[test]
fn board_power_is_corrected_like_gpm_and_logged() {
    let mut t = T::sim("gpm", GpuType::Rdna3);
    // Stock Core IGain on the simulator is 683; lower it to 400.
    t.a.send(Cmd::Apply(vec![Change { setting: CORE_IG, field: 400 }], Why::Change), true);
    t.idle();
    assert_eq!(t.a.core_igain(), Some((400, 683)));
    t.a.mon.clear();
    t.until(|a| a.mon.drv_now.is_some_and(|d| d.cor_w.is_some()));
    let d = t.a.mon.drv_now.unwrap();
    let (w, base, used) = rgt::sensors::gpm_correct(d.r.power_w.unwrap(), 400, 683, 402.0);
    assert_eq!((d.cor_w, d.base, d.used), (Some(w), Some(base), Some(used)));
    assert!(w > d.r.power_w.unwrap());
    assert!(!d.core_a_vrm, "no Core rail polled: GPM's estimate");
    let est = w / (d.r.core_mv.unwrap().max(480.0) / 1000.0);
    assert!((d.core_a.unwrap() - est).abs() < 1e-9);
    assert!(t.a.mon.peaks.power.unwrap() >= w);

    // With the Core rail polled, core current is the VRM's own reading.
    t.a.mon.on.insert(Rail::Gfx, true);
    t.until(|a| a.mon.drv_now.is_some_and(|d| d.core_a_vrm));

    // CSV log: GPM's columns plus three per rail, an info file from the card.
    t.a.mon.log_dir = t.dir.join("logs").display().to_string();
    t.a.start_log().unwrap();
    let path = t.a.mon.log_path.clone().unwrap();
    assert!(path.file_name().unwrap().to_str().unwrap().starts_with("rustyrgt-400-"));
    let n = t.a.mon.drv.len();
    t.until(|a| a.mon.drv.len() >= n + 3);
    t.a.mon.stop_log();
    let text = fs::read_to_string(&path).unwrap();
    let mut lines = text.lines();
    let head = lines.next().unwrap();
    let cols = head.split(',').count();
    assert_eq!(cols, 14 + 3 * GpuType::Rdna3.rails().len());
    assert!(head.starts_with("Time (s),Scaling Factor,Dynamic Scaling Factor,Reported Power (W),Corrected Power (W)"));
    let rows: Vec<&str> = lines.collect();
    assert!(rows.len() >= 2);
    for r in &rows {
        let cells: Vec<&str> = r.split(',').collect();
        assert_eq!(cells.len(), cols, "{r}");
        assert!(!cells[4].is_empty() && !cells[14].is_empty(), "corrected power and Core VRM volts: {r}");
    }
    let info = fs::read_to_string(path.with_file_name(format!("{}-info.txt", path.file_stem().unwrap().to_str().unwrap()))).unwrap();
    assert!(info.contains("Core IGain: 400") && info.contains("Core stock IGain: 683") && info.contains("Max Reportable Power: 402 W"), "{info}");

    // Correction off: shown as reported, and the reason is given.
    t.a.cfg.set("correct_power_current", serde_json::json!(false)).unwrap();
    let k = t.a.mon.drv.len();
    t.until(|a| a.mon.drv.len() > k + 1);
    assert!(t.a.mon.drv_now.unwrap().cor_w.is_none());
    assert_eq!(t.a.uncorrected_why(), Some("Correction is off in Settings"));
    assert_eq!(t.journal(), 1, "monitoring never writes");
}

#[test]
fn igain_above_stock_is_never_scaled_down() {
    let mut t = T::sim("gpm-up", GpuType::Rdna3);
    t.a.send(Cmd::Apply(vec![Change { setting: CORE_IG, field: 900 }], Why::Change), true);
    t.idle();
    t.a.mon.clear();
    t.until(|a| a.mon.drv_now.is_some_and(|d| d.cor_w.is_some()));
    let d = t.a.mon.drv_now.unwrap();
    assert_eq!(d.cor_w, d.r.power_w);
    assert_eq!(d.used, Some(1.0));
}

#[test]
fn mangohud_mode_writes_its_own_config_and_blanks_on_disconnect() {
    let mut t = T::sim("mangohud", GpuType::Rdna3);
    t.a.mon.mh_dir = t.dir.join("mh");
    t.a.set_mangohud(true);
    let conf = fs::read_to_string(t.a.mangohud_conf()).unwrap();
    assert!(t.a.mangohud_conf().starts_with(&t.dir), "next to RustyRGT's settings, never MangoHud's own");
    assert!(conf.contains("legacy_layout=0") && conf.matches("exec=f=").count() == 6, "{conf}");
    t.frame();
    // No frames from here: the window may never be redrawn while a game
    // covers it, so the values must keep coming from the sensor thread.
    let p = t.a.mon.mh_dir.join("power");
    let first = fs::metadata(&p).and_then(|m| m.modified()).ok();
    let mut seen = vec![];
    for _ in 0..30 {
        thread::sleep(Duration::from_millis(100));
        if let Ok(v) = fs::read_to_string(&p) {
            if !seen.contains(&v) {
                seen.push(v);
            }
        }
    }
    assert!(fs::metadata(&p).and_then(|m| m.modified()).ok() > first, "rewritten without any frame");
    assert!(seen.iter().filter(|v| v.ends_with(" W")).count() >= 2, "values change without frames: {seen:?}");
    t.a.disconnect();
    assert_eq!(fs::read_to_string(t.a.mon.mh_dir.join("power")).unwrap(), "-");
    t.a.set_mangohud(false);
    assert!(!t.a.cfg.flag("mangohud_feed"));
}

#[test]
fn mangohud_size_and_position_go_into_the_config_live() {
    use rgt::mangohud::Look;
    let mut t = T::sim("mhlook", GpuType::Rdna3);
    t.a.mon.mh_dir = t.dir.join("mh");
    // Set while off: remembered, written when mode is switched on.
    t.a.set_mangohud_look(Look { scale: Some(1.5), ..Default::default() });
    assert!(!t.a.mangohud_conf().exists());
    t.a.set_mangohud(true);
    let path = t.a.mangohud_conf();
    let conf = || fs::read_to_string(&path).unwrap();
    assert!(conf().contains("font_scale=1.5\n") && !conf().contains("position="), "{}", conf());
    // While on, every change rewrites the config straight away.
    t.a.set_mangohud_look(Look { scale: Some(0.75), position: Some("bottom-right".into()), ..Default::default() });
    assert!(conf().contains("font_scale=0.75\nposition=bottom-right\n"), "{}", conf());
    // Invalid input is rejected and changes nothing.
    for bad in [Look { scale: Some(0.0), ..Default::default() }, Look { position: Some("nowhere".into()), ..Default::default() }] {
        t.a.set_mangohud_look(bad);
        assert!(conf().contains("font_scale=0.75\nposition=bottom-right\n"));
    }
    assert_eq!(t.a.cfg.mangohud_look(), Look { scale: Some(0.75), position: Some("bottom-right".into()), ..Default::default() });
    // Back to the user's own config: the keys go.
    // Corrected power under the GPU row; MangoHud's own power off.
    t.a.set_mangohud_look(Look { power_in_gpu: true, ..Default::default() });
    assert!(conf().contains("gpu_power=0\ngpu_stats\ncustom_text=Board power\n"), "{}", conf());
    assert_eq!(conf().matches("custom_text=Board power").count(), 1);
    t.a.set_mangohud_look(Look::default());
    assert!(!conf().contains("font_scale") && !conf().contains("position=") && !conf().contains("gpu_power"), "{}", conf());
    assert_eq!(t.a.cfg.mangohud_look(), Look::default());
    t.frame();
    t.a.set_mangohud(false);
}
