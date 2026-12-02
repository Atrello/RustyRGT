//! Remembered settings, with RGT.py's keys. Unknown keys are kept.

use crate::gpu::Rail;
use serde_json::{json, Map, Value};
use std::fs;
use std::path::PathBuf;

pub struct Settings {
    path: PathBuf,
    v: Map<String, Value>,
}

impl Settings {
    /// A broken file is an error rather than silently replaced.
    pub fn load(path: PathBuf) -> Result<Self, String> {
        let v = match fs::read_to_string(&path) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{}: {e}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        Ok(Self { path, v })
    }

    pub fn set(&mut self, key: &str, val: Value) -> Result<(), String> {
        self.v.insert(key.into(), val);
        let tmp = self.path.with_extension("tmp");
        let text = serde_json::to_string_pretty(&self.v).expect("plain JSON");
        fs::create_dir_all(self.path.parent().unwrap_or(".".as_ref()))
            .and_then(|_| fs::write(&tmp, text))
            .and_then(|_| fs::rename(&tmp, &self.path))
            .map_err(|e| format!("cannot save settings: {e}"))
    }

    /// The folder the settings file is in.
    pub fn dir(&self) -> PathBuf {
        self.path.parent().map(PathBuf::from).unwrap_or_default()
    }

    pub fn text(&self, key: &str) -> Option<String> {
        self.v.get(key)?.as_str().map(str::to_string)
    }

    pub fn flag(&self, key: &str) -> bool {
        self.v.get(key).and_then(Value::as_bool).unwrap_or(false)
    }

    pub fn polling_hz(&self) -> u32 {
        self.v.get("polling_rate").and_then(Value::as_u64).filter(|h| (1..=5).contains(h)).unwrap_or(1) as u32
    }

    /// GUI size in percent.
    pub fn zoom_percent(&self) -> u32 {
        self.v.get("ui_zoom").and_then(Value::as_u64).filter(|z| (50..=300).contains(z)).unwrap_or(100) as u32
    }

    /// IGain correction of power and current; on unless switched off.
    pub fn correction_on(&self) -> bool {
        self.v.get("correct_power_current").and_then(Value::as_bool).unwrap_or(true)
    }

    /// MangoHud size and position chosen in RustyRGT; anything invalid in
    /// the file is ignored, so the user's own MangoHud.conf value is kept.
    pub fn mangohud_look(&self) -> crate::mangohud::Look {
        let scale = self.v.get("mangohud_scale").and_then(Value::as_f64).filter(|s| s.is_finite() && *s > 0.0);
        let position = self.text("mangohud_position").filter(|p| crate::mangohud::POSITIONS.contains(&p.as_str()));
        crate::mangohud::Look { scale, position, power_in_gpu: self.flag("mangohud_power_in_gpu") }
    }

    pub fn stock_igain(&self, r: Rail) -> Option<u16> {
        let n = self.v.get("stock_igain")?.get(r.key())?.as_u64()?;
        u16::try_from(n).ok().filter(|n| (1..=2047).contains(n))
    }

    pub fn set_stock_igain(&mut self, r: Rail, igain: u16) -> Result<(), String> {
        let mut m = self.v.get("stock_igain").and_then(Value::as_object).cloned().unwrap_or_default();
        m.insert(r.key().into(), json!(igain));
        self.set("stock_igain", Value::Object(m))
    }
}
