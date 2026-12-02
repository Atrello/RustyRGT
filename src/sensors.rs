//! The amdgpu driver's own sensors (hwmon): board power, temperatures,
//! clocks and core voltage, as Goose Power Monitor reads them, plus GPM's
//! IGain power correction. Plain sysfs reads: nothing here touches the I2C bus.

use std::fs;
use std::path::{Path, PathBuf};

/// One reading. A sensor the driver does not offer, or that gave something
/// other than a number, is None.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Reading {
    /// Board power as the card reports it, in watts.
    pub power_w: Option<f64>,
    pub edge_c: Option<f64>,
    pub hotspot_c: Option<f64>,
    pub mem_c: Option<f64>,
    /// Core (VDDGFX) voltage in mV.
    pub core_mv: Option<f64>,
    pub sclk_mhz: Option<f64>,
    pub mclk_mhz: Option<f64>,
    /// The power limit the card runs at now, in watts.
    pub cap_w: Option<f64>,
    /// The highest limit the driver accepts: GPM's "max reportable power".
    pub cap_max_w: Option<f64>,
}

impl Reading {
    /// Hotspot minus edge.
    pub fn delta_c(&self) -> Option<f64> {
        Some(self.hotspot_c? - self.edge_c?)
    }
}

/// The files of one card's hwmon directory.
#[derive(Debug, Clone, PartialEq)]
pub struct Hwmon {
    pub dir: PathBuf,
    power: Option<PathBuf>,
    edge: Option<PathBuf>,
    hotspot: Option<PathBuf>,
    mem: Option<PathBuf>,
    core: Option<PathBuf>,
    sclk: Option<PathBuf>,
    mclk: Option<PathBuf>,
}

/// A whole number, as the driver writes it. Anything else is refused.
fn int(p: &Path) -> Option<i64> {
    let t = fs::read_to_string(p).ok()?;
    let t = t.trim();
    let digits = t.strip_prefix('-').unwrap_or(t);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    t.parse().ok()
}

fn label(dir: &Path, base: &str) -> Option<String> {
    fs::read_to_string(dir.join(format!("{base}_label"))).ok().map(|s| s.trim().to_lowercase())
}

/// Finds the amdgpu hwmon directory of the GPU at `pci_slot` under `root`
/// (normally "/"). Going by the slot of the SMU I2C adapter means an
/// integrated GPU, which is also "amdgpu", is never picked.
pub fn find_in(root: &Path, pci_slot: &str) -> Result<Hwmon, String> {
    if pci_slot.is_empty() || pci_slot.contains('/') || pci_slot.starts_with('.') {
        return Err(format!("{pci_slot:?} is not a PCI slot"));
    }
    let base = root.join("sys/bus/pci/devices").join(pci_slot).join("hwmon");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&base)
        .map_err(|e| format!("{}: {e}", base.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| fs::read_to_string(p.join("name")).is_ok_and(|n| n.trim() == "amdgpu"))
        .collect();
    dirs.sort();
    let dir = match dirs.len() {
        1 => dirs.remove(0),
        0 => return Err(format!("no amdgpu sensors under {}", base.display())),
        _ => return Err(format!("several amdgpu sensor folders under {}", base.display())),
    };
    let file = |f: &str| Some(dir.join(f)).filter(|p| p.exists());
    let mut h = Hwmon {
        // Older kernels have power1_average, newer ones power1_input.
        power: file("power1_average").or_else(|| file("power1_input")),
        edge: None,
        hotspot: None,
        mem: None,
        core: None,
        sclk: None,
        mclk: None,
        dir: dir.clone(),
    };
    for i in 1..=8 {
        let base = format!("temp{i}");
        let (Some(l), Some(f)) = (label(&dir, &base), file(&format!("{base}_input"))) else { continue };
        match l.as_str() {
            "edge" => h.edge = Some(f),
            "junction" | "hotspot" => h.hotspot = Some(f),
            "mem" | "memory" => h.mem = Some(f),
            _ => {}
        }
    }
    for i in 0..=4 {
        let base = format!("in{i}");
        if label(&dir, &base).as_deref() == Some("vddgfx") {
            h.core = file(&format!("{base}_input"));
        }
    }
    for i in 1..=4 {
        let base = format!("freq{i}");
        match label(&dir, &base).as_deref() {
            Some("sclk") => h.sclk = file(&format!("{base}_input")),
            Some("mclk") => h.mclk = file(&format!("{base}_input")),
            _ => {}
        }
    }
    Ok(h)
}

pub fn find(pci_slot: &str) -> Result<Hwmon, String> {
    find_in(Path::new("/"), pci_slot)
}

impl Hwmon {
    pub fn read(&self) -> Reading {
        let get = |p: &Option<PathBuf>| p.as_deref().and_then(int);
        let pos = |p: &Option<PathBuf>| get(p).filter(|v| *v > 0);
        Reading {
            power_w: get(&self.power).filter(|v| *v >= 0).map(|v| v as f64 / 1e6),
            edge_c: get(&self.edge).map(|v| v as f64 / 1000.0),
            hotspot_c: get(&self.hotspot).map(|v| v as f64 / 1000.0),
            mem_c: get(&self.mem).map(|v| v as f64 / 1000.0),
            core_mv: get(&self.core).filter(|v| *v >= 0).map(|v| v as f64),
            sclk_mhz: get(&self.sclk).filter(|v| *v >= 0).map(|v| v as f64 / 1e6),
            mclk_mhz: get(&self.mclk).filter(|v| *v >= 0).map(|v| v as f64 / 1e6),
            cap_w: pos(&Some(self.dir.join("power1_cap"))).map(|v| v as f64 / 1e6),
            cap_max_w: pos(&Some(self.dir.join("power1_cap_max"))).map(|v| v as f64 / 1e6),
        }
    }

    /// Which sensors this card offers, for the Card page.
    pub fn describe(&self) -> String {
        let have: Vec<&str> = [
            (&self.power, "power"), (&self.edge, "edge"), (&self.hotspot, "hotspot"), (&self.mem, "memory"),
            (&self.core, "core voltage"), (&self.sclk, "shader clock"), (&self.mclk, "memory clock"),
        ]
        .into_iter()
        .filter(|(p, _)| p.is_some())
        .map(|(_, n)| n)
        .collect();
        if have.is_empty() { "none".into() } else { have.join(", ") }
    }
}

/// Paces sensor reads to the card: reads as often as the card puts out new
/// values, no faster. During short probes it reads every MIN seconds and
/// notes how often any value changes; between probes it reads at the median
/// change interval, between MIN and MAX. Probes repeat, so a quiet desktop
/// never leaves it slow once a game starts.
#[derive(Debug, Clone)]
pub struct Pacer {
    last: Option<Reading>,
    last_change: Option<f64>,
    gaps: Vec<f64>,
    probe_until: f64,
    next_probe: f64,
    period: f64,
}

impl Default for Pacer {
    fn default() -> Self {
        Pacer { last: None, last_change: None, gaps: vec![], probe_until: Pacer::PROBE, next_probe: f64::INFINITY, period: Pacer::MIN }
    }
}

impl Pacer {
    /// Fastest read interval: 20 Hz.
    pub const MIN: f64 = 0.05;
    /// Slowest: 1 Hz.
    pub const MAX: f64 = 1.0;
    const PROBE: f64 = 2.0;
    const EVERY: f64 = 15.0;

    /// Takes the reading made at `t` seconds; returns how long to wait
    /// before the next read.
    pub fn observe(&mut self, t: f64, r: &Reading) -> f64 {
        if t >= self.next_probe {
            self.probe_until = t + Self::PROBE;
            self.next_probe = f64::INFINITY;
            self.last_change = None;
            self.gaps.clear();
        }
        let changed = self.last.is_some_and(|l| l != *r);
        self.last = Some(*r);
        if t < self.probe_until {
            if changed {
                if let Some(lc) = self.last_change {
                    self.gaps.push(t - lc);
                }
                self.last_change = Some(t);
            }
            return Self::MIN;
        }
        if self.next_probe.is_infinite() {
            // A probe just ended.
            if self.gaps.len() >= 3 {
                self.gaps.sort_by(f64::total_cmp);
                self.period = self.gaps[self.gaps.len() / 2].clamp(Self::MIN, Self::MAX);
            } else if self.gaps.is_empty() && self.last_change.is_none() {
                // Nothing moved at all: idle, read slowly until the next probe.
                self.period = Self::MAX;
            }
            self.next_probe = t + Self::EVERY;
        }
        self.period
    }

    /// The read interval in use outside probes, in seconds.
    pub fn period(&self) -> f64 {
        self.period
    }
}

/// Made-up readings for the simulator, moving with time `t` in seconds. Like
/// a card, it puts out new values at a fixed rate: 10 per second.
pub fn simulated(t: f64) -> Reading {
    let t = (t * 10.0).floor() / 10.0;
    let load = 0.5 + 0.5 * (t * 0.35).sin() * (t * 0.11).cos();
    let hot = 62.0 + 28.0 * load;
    Reading {
        power_w: Some(60.0 + 240.0 * load),
        edge_c: Some(hot - 14.0 - 4.0 * load),
        hotspot_c: Some(hot),
        mem_c: Some(58.0 + 20.0 * load),
        core_mv: Some(780.0 + 300.0 * load),
        sclk_mhz: Some(1400.0 + 1300.0 * load),
        mclk_mhz: Some(1249.0),
        cap_w: Some(321.0),
        cap_max_w: Some(402.0),
    }
}

/// GPM's lowest power that is corrected, in watts.
pub const MIN_POWER: f64 = 5.0;

/// GPM's calculate_actual_power with its default correction factor of 0:
/// the scaling factor stock / set IGain is ramped in from MIN_POWER up to
/// `max_power`, and never goes below 1. Returns (corrected watts, scaling
/// factor, factor used at this power).
pub fn gpm_correct(reported: f64, igain: u16, stock: u16, max_power: f64) -> (f64, f64, f64) {
    let base = if igain != 0 { stock as f64 / igain as f64 } else { 1.0 };
    let scaled = if reported <= MIN_POWER {
        1.0
    } else if reported >= max_power {
        base
    } else if max_power - MIN_POWER <= 0.0 {
        1.0
    } else {
        1.0 + (base - 1.0) * ((reported - MIN_POWER) / (max_power - MIN_POWER))
    };
    let used = scaled.max(1.0);
    (reported * used, base, used)
}

/// GPM's calculate_set_power_limit: the limit to set so the card really
/// draws `actual` watts. Returns (set watts, factor used).
pub fn gpm_set_for(actual: f64, igain: u16, stock: u16, max_power: f64) -> (f64, f64) {
    let base = if igain != 0 { stock as f64 / igain as f64 } else { 1.0 };
    if base <= 1.0 || actual <= MIN_POWER {
        return (actual, 1.0);
    }
    if actual >= max_power * base {
        return (actual / base, base);
    }
    // actual = s * (1 + k (s - m) / p), solved for s in [m, max].
    let (k, p, m) = (base - 1.0, max_power - MIN_POWER, MIN_POWER);
    if p <= 0.0 {
        return (actual, 1.0);
    }
    let (a, b, c) = (k, p - k * m, -actual * p);
    let d = b * b - 4.0 * a * c;
    let s = (-b + d.sqrt()) / (2.0 * a);
    if d < 0.0 || !(m..=max_power).contains(&s) {
        return (actual / base, base);
    }
    (s, 1.0 + k * (s - m) / p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgt-sensors-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    fn hwmon(root: &Path, slot: &str, n: u32, files: &[(&str, &str)]) {
        let h = root.join("sys/bus/pci/devices").join(slot).join(format!("hwmon/hwmon{n}"));
        fs::create_dir_all(&h).unwrap();
        for (f, v) in files {
            fs::write(h.join(f), v).unwrap();
        }
    }

    /// A layout like a 7900 XTX on a recent kernel: power1_input only.
    const XTX: &[(&str, &str)] = &[
        ("name", "amdgpu\n"), ("power1_input", "287000000\n"), ("power1_cap", "321000000\n"), ("power1_cap_max", "402000000\n"),
        ("temp1_label", "edge\n"), ("temp1_input", "61000\n"), ("temp2_label", "junction\n"), ("temp2_input", "83000\n"),
        ("temp3_label", "mem\n"), ("temp3_input", "70000\n"), ("in0_label", "vddgfx\n"), ("in0_input", "1012\n"),
        ("freq1_label", "sclk\n"), ("freq1_input", "2650000000\n"), ("freq2_label", "mclk\n"), ("freq2_input", "1249000000\n"),
    ];

    #[test]
    fn reads_the_card_and_never_the_igpu() {
        let r = tree("xtx");
        hwmon(&r, "0000:03:00.0", 2, XTX);
        hwmon(&r, "0000:0f:00.0", 3, &[("name", "amdgpu\n"), ("power1_input", "9000000\n")]);
        hwmon(&r, "0000:03:00.0", 9, &[("name", "nvme\n")]);
        let h = find_in(&r, "0000:03:00.0").unwrap();
        let s = h.read();
        assert_eq!(s.power_w, Some(287.0));
        assert_eq!((s.edge_c, s.hotspot_c, s.mem_c), (Some(61.0), Some(83.0), Some(70.0)));
        assert_eq!(s.delta_c(), Some(22.0));
        assert_eq!((s.core_mv, s.sclk_mhz, s.mclk_mhz), (Some(1012.0), Some(2650.0), Some(1249.0)));
        assert_eq!((s.cap_w, s.cap_max_w), (Some(321.0), Some(402.0)));
        assert_eq!(find_in(&r, "0000:0f:00.0").unwrap().read().power_w, Some(9.0));
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn prefers_average_and_skips_bad_values() {
        let r = tree("bad");
        hwmon(&r, "0000:03:00.0", 1, &[("name", "amdgpu\n"), ("power1_average", "100000000\n"), ("power1_input", "5\n"),
            ("temp1_label", "edge\n"), ("temp1_input", "abc\n"), ("temp2_label", "junction\n"), ("temp2_input", "\n"),
            ("in0_label", "vddgfx\n"), ("in0_input", "-5\n"), ("power1_cap", "0\n")]);
        let s = find_in(&r, "0000:03:00.0").unwrap().read();
        assert_eq!(s.power_w, Some(100.0));
        assert_eq!((s.edge_c, s.hotspot_c, s.core_mv, s.cap_w, s.delta_c()), (None, None, None, None, None));
        for slot in ["", "../x", ".", "a/b"] {
            assert!(find_in(&r, slot).is_err(), "{slot:?}");
        }
        assert!(find_in(&r, "0000:99:00.0").is_err());
        hwmon(&r, "0000:03:00.0", 2, &[("name", "amdgpu\n")]);
        assert!(find_in(&r, "0000:03:00.0").is_err(), "two folders is ambiguous");
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn pacer_matches_the_card() {
        // A card with new values every 0.1 s.
        let mut p = Pacer::default();
        let mut t = 0.0;
        while t < 10.0 {
            let wait = p.observe(t, &simulated(t));
            assert!((Pacer::MIN..=Pacer::MAX).contains(&wait));
            t += wait;
        }
        assert!((p.period() - 0.1).abs() < 0.02, "{}", p.period());
        // Nothing changes: slows to 1 Hz, then probes again and speeds up.
        let mut p = Pacer::default();
        let still = simulated(0.0);
        let mut t = 0.0;
        while t < 5.0 {
            t += p.observe(t, &still);
        }
        assert_eq!(p.period(), Pacer::MAX);
        while t < 40.0 {
            t += p.observe(t, &simulated(t));
        }
        assert!((p.period() - 0.1).abs() < 0.02, "{}", p.period());
        // Faster than 20 Hz is never used.
        let mut p = Pacer::default();
        let mut t = 0.0;
        let mut n = 0.0;
        while t < 5.0 {
            n += 1.0;
            t += p.observe(t, &Reading { power_w: Some(n), ..Default::default() });
        }
        assert!((p.period() - Pacer::MIN).abs() < 1e-9, "{}", p.period());
    }

    /// Same numbers as GPM's pl_calc.py gives.
    #[test]
    fn matches_gpm() {
        // Stock 683, set 400: base 1.7075.
        let (w, base, used) = gpm_correct(203.5, 400, 683, 402.0);
        assert!((base - 1.7075).abs() < 1e-9);
        assert!((used - 1.353_75).abs() < 1e-9);
        assert!((w - 275.488_125).abs() < 1e-6);
        assert_eq!(gpm_correct(4.0, 400, 683, 402.0).0, 4.0);
        assert_eq!(gpm_correct(500.0, 400, 683, 402.0).2, base);
        // IGain above stock: GPM never scales down.
        assert_eq!(gpm_correct(200.0, 800, 683, 402.0), (200.0, 683.0 / 800.0, 1.0));
        assert_eq!(gpm_correct(200.0, 0, 683, 402.0).0, 200.0);
        // The inverse lands back on the same reading.
        for set in [6.0, 50.0, 203.5, 321.0, 401.0] {
            let actual = gpm_correct(set, 400, 683, 402.0).0;
            let (back, _) = gpm_set_for(actual, 400, 683, 402.0);
            assert!((back - set).abs() < 1e-6, "{set} -> {actual} -> {back}");
        }
        assert_eq!(gpm_set_for(800.0, 400, 683, 402.0).0, 800.0 / base);
        assert_eq!(gpm_set_for(250.0, 683, 683, 402.0), (250.0, 1.0));
    }
}
