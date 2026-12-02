//! Profile and backup files, compatible with RGT.py's JSON:
//! `{"GFX_VID": "0x5", "GFX_CGO": "0x22ab", ...}` holding raw register values.

use crate::gpu::{self, Caution, GpuType, Kind, Setting};
use crate::pmbus;
use crate::tuner::{Change, Snapshot};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::Path;

pub type RawProfile = BTreeMap<String, String>;

pub fn snapshot_to_json(snap: &Snapshot) -> String {
    let m: RawProfile = snap.iter().map(|(s, v)| (s.json_key().to_string(), format!("0x{v:x}"))).collect();
    serde_json::to_string_pretty(&m).expect("map of strings serialises")
}

/// Durable and never overwrites: temp file, fsync, link into place, fsync dir.
pub fn save_snapshot(path: &Path, snap: &Snapshot) -> io::Result<()> {
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    let r = (|| {
        let mut f = fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        f.write_all((snapshot_to_json(snap) + "\n").as_bytes())?;
        f.sync_all()?;
        fs::hard_link(&tmp, path)?; // fails if path exists
        fs::File::open(path.parent().unwrap_or(Path::new(".")))?.sync_all()
    })();
    let _ = fs::remove_file(&tmp);
    r
}

/// A file holding every setting for `gpu`, e.g. the stock file.
pub fn load_snapshot(path: &Path, gpu: GpuType) -> Result<Snapshot, String> {
    let raw = load_raw(path)?;
    let mut out = Snapshot::new();
    for s in gpu.settings() {
        let v = raw.get(s.json_key()).ok_or_else(|| format!("{}: {} missing", path.display(), s.json_key()))?;
        out.insert(s, parse_hex(s.json_key(), v)?);
    }
    Ok(out)
}

fn parse_hex(key: &str, val: &str) -> Result<u16, String> {
    let hex = val.strip_prefix("0x").or_else(|| val.strip_prefix("0X"))
        .ok_or_else(|| format!("{key}: value {val:?} must be hex like 0x1a"))?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{key}: {val:?} is not plain hex"));
    }
    u16::from_str_radix(hex, 16).map_err(|e| format!("{key}: {val:?}: {e}"))
}

pub fn load_raw(path: &Path) -> Result<RawProfile, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_raw(&text).map_err(|e| format!("{}: not a valid RGT profile: {e}", path.display()))
}

fn parse_raw(text: &str) -> Result<RawProfile, String> {
    let raw: RawProfile = serde_json::from_str(text).map_err(|e| e.to_string())?;
    // JSON lets a key repeat and the last one would silently win.
    match raw.keys().find(|k| text.matches(&format!("\"{k}\"")).count() > 1) {
        Some(k) => Err(format!("{k} appears twice")),
        None => Ok(raw),
    }
}

#[derive(Debug, Default)]
pub struct Plan {
    pub changes: Vec<Change>,
    pub cautions: Vec<Caution>,
    /// Notes about bits outside the setting's field that differ from the card.
    pub notes: Vec<String>,
}

/// Turn a raw profile into validated changes for this board. `live` is a
/// fresh snapshot of the card, used to compare the bits RGT leaves alone.
pub fn plan(raw: &RawProfile, gpu: GpuType, live: &Snapshot, stock: Option<&Snapshot>) -> Result<Plan, String> {
    let mut p = Plan::default();
    for (key, val) in raw {
        let setting = Setting::from_json_key(key).ok_or_else(|| format!("unknown key in profile: {key}"))?;
        if setting.location(gpu).is_none() {
            return Err(format!("{key} is not available on {gpu}"));
        }
        let reg = parse_hex(key, val)?;
        let mask = setting.field_mask();
        let field = reg & mask;
        let user_value: i64 = match setting.kind() {
            Kind::Vid => pmbus::vid_field_to_mv(field) as i64,
            Kind::IGain | Kind::LlGain => field as i64,
        };
        let (field, cautions) = gpu::validate(setting, user_value, stock.and_then(|s| s.get(&setting)).map(|v| v & mask))?;
        p.cautions.extend(cautions);
        // A VID above 9 bits means different voltages to RGT.py and to us.
        if setting.kind() == Kind::Vid && live.get(&setting).is_none_or(|c| c & !mask != reg & !mask) && reg & !mask != 0 {
            return Err(format!("{key}: 0x{reg:04X} is not a valid voltage offset"));
        }
        if let Some(&cur) = live.get(&setting) {
            if (cur & !mask) != (reg & !mask) {
                p.notes.push(format!(
                    "{key}: profile has 0x{reg:04X} but the card's other bits are 0x{:04X}; keeping the card's bits",
                    cur & !mask
                ));
            }
        }
        p.changes.push(Change { setting, field });
    }
    p.changes.sort_by_key(|c| c.setting.apply_order());
    Ok(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::Rail;

    fn live() -> Snapshot {
        let mut s = Snapshot::new();
        s.insert(Setting::new(Rail::Gfx, Kind::IGain), 0x22AB);
        s.insert(Setting::new(Rail::Gfx, Kind::Vid), 0x0000);
        s
    }

    fn stock() -> Snapshot {
        GpuType::Rdna3.settings().into_iter().map(|s| (s, match s.json_key() {
            "GFX_CGO" => 0x22AB, "SoC_CGO" => 0x4201, k if k.ends_with("CGO") => 0x629C, _ => 0,
        })).collect()
    }

    #[test]
    fn reads_rgt_py_backup() {
        // Taylor's ~/RGT_Profiles/STOCK.json
        let raw: RawProfile = serde_json::from_str(
            r#"{"GFX_VID":"0x0","SoC_VID":"0x0","USR_VID":"0x0","VRAM_VID":"0x0","DDCI_VID":"0x0",
                "GFX_CGO":"0x22ab","SoC_CGO":"0x4201","USR_CGO":"0x629c","VRAM_CGO":"0x629c","DDCI_CGO":"0x629c"}"#,
        )
        .unwrap();
        let p = plan(&raw, GpuType::Rdna3, &live(), Some(&stock())).unwrap();
        assert_eq!(p.changes.len(), 10);
        assert!(p.notes.is_empty());
    }

    #[test]
    fn rejects_out_of_range_and_unknown() {
        let mut raw = RawProfile::new();
        raw.insert("GFX_VID".into(), format!("0x{:x}", pmbus::vid_mv_to_field(500)));
        assert!(plan(&raw, GpuType::Rdna3, &live(), Some(&stock())).is_err());
        let mut raw = RawProfile::new();
        raw.insert("GFX_LLGAIN".into(), "0x10".into());
        assert!(plan(&raw, GpuType::Rdna3, &live(), Some(&stock())).is_err(), "LL gain is RDNA4 only");
        let mut raw = RawProfile::new();
        raw.insert("BOGUS".into(), "0x1".into());
        assert!(plan(&raw, GpuType::Rdna3, &live(), Some(&stock())).is_err());
        let mut raw = RawProfile::new();
        raw.insert("GFX_CGO".into(), "22ab".into());
        assert!(plan(&raw, GpuType::Rdna3, &live(), Some(&stock())).is_err(), "hex prefix required");
    }

    #[test]
    fn notes_foreign_upper_bits() {
        // Same field range, different upper bits
        let mut raw = RawProfile::new();
        raw.insert("GFX_CGO".into(), "0x612f".into());
        let p = plan(&raw, GpuType::Rdna3, &live(), Some(&stock())).unwrap();
        assert_eq!(p.changes[0].field, 0x12f);
        assert_eq!(p.notes.len(), 1);
    }

    #[test]
    fn snapshot_json_roundtrip() {
        let j = snapshot_to_json(&live());
        let raw: RawProfile = serde_json::from_str(&j).unwrap();
        assert_eq!(raw["GFX_CGO"], "0x22ab");
    }

    #[test]
    fn malformed_profiles_rejected() {
        for bad in ["", "[]", "{\"GFX_VID\": 5}", "{\"GFX_VID\":\"0x0\",\"GFX_VID\":\"0x5\"}"] {
            assert!(parse_raw(bad).is_err(), "{bad}");
        }
        for bad in ["0x", "0x+5", "0x-5", "0xZZ", "0x12345", "5", "0x210"] {
            let raw: RawProfile = [("GFX_VID".to_string(), bad.to_string())].into();
            assert!(plan(&raw, GpuType::Rdna3, &live(), None).is_err(), "{bad}");
        }
    }
}
