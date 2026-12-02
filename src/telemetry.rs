//! Current correction and log files: RGT.py's rail log and a GPM-style CSV.

use crate::gpu::Rail;
use chrono::Local;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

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

/// A CSV log in GPM's layout: one header row, then one row per reading,
/// written through at once so nothing is lost if the program stops. A
/// sibling "-info.txt" holds the settings the log was taken with.
pub struct Csv {
    f: File,
    pub path: PathBuf,
    pub info: PathBuf,
    cols: usize,
}

impl Csv {
    /// `stem` is used as given in the file names, so it must be a plain name.
    pub fn start(dir: &Path, stem: &str, columns: &[String], info: &[String]) -> Result<Csv, String> {
        if stem.is_empty() || stem.contains('/') || stem.starts_with('.') {
            return Err(format!("{stem:?} is not a file name"));
        }
        let path = dir.join(format!("{stem}.csv"));
        let info_path = dir.join(format!("{stem}-info.txt"));
        fn e(p: &Path) -> impl Fn(std::io::Error) -> String + '_ {
            move |e| format!("{}: {e}", p.display())
        }
        std::fs::create_dir_all(dir).map_err(e(dir))?;
        let mut i = File::options().write(true).create_new(true).open(&info_path).map_err(e(&info_path))?;
        let mut f = File::options().write(true).create_new(true).open(&path).map_err(e(&path))?;
        writeln!(i, "RustyRGT log\nStarted at: {}", Local::now().format("%Y-%m-%d %H:%M:%S")).map_err(e(&info_path))?;
        for l in info {
            writeln!(i, "{l}").map_err(e(&info_path))?;
        }
        writeln!(f, "{}", columns.iter().map(|c| quote(c)).collect::<Vec<_>>().join(",")).map_err(e(&path))?;
        Ok(Csv { f, path, info: info_path, cols: columns.len() })
    }

    /// One row; empty cells for values that are missing.
    pub fn row(&mut self, cells: &[Option<String>]) -> Result<(), String> {
        if cells.len() != self.cols {
            return Err(format!("{} cells for {} columns", cells.len(), self.cols));
        }
        let line = cells.iter().map(|c| c.as_deref().map(quote).unwrap_or_default()).collect::<Vec<_>>().join(",");
        writeln!(self.f, "{line}").map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

fn quote(s: &str) -> String {
    if s.contains([',', '"', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn csv_format() {
        let d = std::env::temp_dir().join(format!("rgt-csv-{}", std::process::id()));
        let cols: Vec<String> = ["Time (s)", "Power, W", "Edge Temp (°C)"].iter().map(|s| s.to_string()).collect();
        let mut c = Csv::start(&d, "400-20261202_190000", &cols, &["Stock iGain: 683".into()]).unwrap();
        c.row(&[Some("0.000".into()), None, Some("61.0".into())]).unwrap();
        assert!(c.row(&[None]).is_err());
        let t = std::fs::read_to_string(&c.path).unwrap();
        assert_eq!(t, "Time (s),\"Power, W\",Edge Temp (°C)\n0.000,,61.0\n");
        assert!(std::fs::read_to_string(&c.info).unwrap().contains("Stock iGain: 683\n"));
        assert!(Csv::start(&d, "400-20261202_190000", &cols, &[]).is_err(), "never overwrites");
        assert!(Csv::start(&d, "../x", &cols, &[]).is_err());
        std::fs::remove_dir_all(d).unwrap();
    }
}
