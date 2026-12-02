//! Current correction and log files, as in RGT.py.

use crate::gpu::Rail;
use chrono::Local;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_TDC: f64 = 327.0;

/// RGT.py's apply_igain_correction: (power W, current mA).
pub fn correct(power: f64, ma: f64, igain: u16, stock: u16, max_power: f64) -> (f64, f64) {
    const MIN: f64 = 5.0;
    let base = if igain != 0 { stock as f64 / igain as f64 } else { 1.0 };
    let scaled = if power <= MIN {
        1.0
    } else if power >= max_power {
        base
    } else if max_power - MIN <= 0.0 {
        1.0
    } else {
        1.0 + (base - 1.0) * ((power - MIN) / (max_power - MIN))
    };
    let f = scaled.max(1.0);
    (power * f, ma * f)
}

/// Plain IGain correction: the controller's current reading scales with
/// IGain, so the true value is the reading times stock / current IGain, at
/// every load. Works in both directions. (power W, current mA).
pub fn correct_ratio(power: f64, ma: f64, igain: u16, stock: u16) -> (f64, f64) {
    if igain == 0 || stock == 0 {
        return (power, ma);
    }
    let f = stock as f64 / igain as f64;
    (power * f, ma * f)
}

pub struct Log {
    f: File,
    pub path: PathBuf,
}

impl Log {
    pub fn start(dir: &Path) -> Result<Log, String> {
        let now = Local::now();
        let path = dir.join(format!("telemetry_{}.log", now.format("%Y-%m-%d_%H-%M-%S")));
        let e = |e: std::io::Error| format!("{}: {e}", path.display());
        std::fs::create_dir_all(dir).map_err(e)?;
        let mut f = File::options().write(true).create_new(true).open(&path).map_err(e)?;
        write!(f, "Telemetry Log Started at {}\n\nTime (s)\tRail\tVoltage (mV)\tCurrent (A)\tPower (W)\n",
            now.format("%Y-%m-%d %H:%M:%S")).map_err(e)?;
        Ok(Log { f, path })
    }

    pub fn line(&mut self, t: f64, r: Rail, mv: f64, ma: f64) -> Result<(), String> {
        let key = if r == Rail::Mem { "mem" } else { r.key() }; // RGT.py's log name
        writeln!(self.f, "{t:.3}\t{key}\t{mv:.1}\t{:.3}\t{:.3}", ma / 1000.0, mv * ma / 1e6).map_err(|e| e.to_string())
    }

    pub fn stop(mut self) {
        let _ = write!(self.f, "\nTelemetry Log Stopped at {}\n", Local::now().format("%Y-%m-%d %H:%M:%S"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn correction_matches_rgt_py() {
        // Values worked out from apply_igain_correction by hand.
        assert_eq!(correct(4.0, 1000.0, 600, 683, 327.0), (4.0, 1000.0));
        assert_eq!(correct(400.0, 1000.0, 341, 682, 327.0), (800.0, 2000.0));
        assert_eq!(correct(166.0, 100.0, 341, 682, 327.0), (249.0, 150.0)); // halfway
        assert_eq!(correct(400.0, 1000.0, 700, 683, 327.0), (400.0, 1000.0)); // never below raw
    }

    #[test]
    fn ratio_correction() {
        assert_eq!(correct_ratio(100.0, 1000.0, 600, 600), (100.0, 1000.0));
        assert_eq!(correct_ratio(100.0, 1000.0, 341, 682), (200.0, 2000.0));
        assert_eq!(correct_ratio(4.0, 1000.0, 341, 682), (8.0, 2000.0), "no ramp at low load");
        assert_eq!(correct_ratio(100.0, 1000.0, 1366, 683), (50.0, 500.0), "above stock reads high");
        assert_eq!(correct_ratio(100.0, 1000.0, 0, 683), (100.0, 1000.0));
    }

    #[test]
    fn log_format() {
        let d = std::env::temp_dir().join(format!("rgt-log-{}", std::process::id()));
        let mut l = Log::start(&d).unwrap();
        l.line(1.5, Rail::Mem, 1355.0, 13750.0).unwrap();
        let p = l.path.clone();
        l.stop();
        let t = std::fs::read_to_string(p).unwrap();
        assert!(t.contains("1.500\tmem\t1355.0\t13.750\t18.631\n"), "{t}");
        assert!(t.contains("Log Stopped"));
        std::fs::remove_dir_all(d).unwrap();
    }
}
