//! The card's power limit as the amdgpu driver reports it (hwmon "PPT"
//! power1_cap). Plain sysfs reads: nothing here touches the I2C bus.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct PowerCap {
    /// The limit the card runs at now, in watts.
    pub watts: f64,
    pub default: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    /// The hwmon directory it was read from.
    pub source: PathBuf,
}

/// Microwatts as written by the driver, to watts. Anything but a positive
/// whole number is refused.
fn read_watts(p: &Path) -> Result<f64, String> {
    let t = fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let t = t.trim();
    if t.is_empty() || !t.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{}: {t:?} is not a number", p.display()));
    }
    let uw: u64 = t.parse().map_err(|_| format!("{}: {t:?} is too large", p.display()))?;
    if uw == 0 {
        return Err(format!("{}: power limit is 0", p.display()));
    }
    Ok(uw as f64 / 1e6)
}

/// Power limit of the GPU at `pci_slot` (like "0000:03:00.0"), found under
/// `root` (normally "/"). Using the slot of the SMU I2C adapter makes sure an
/// integrated GPU is never picked.
pub fn read_cap_in(root: &Path, pci_slot: &str) -> Result<PowerCap, String> {
    if pci_slot.is_empty() || pci_slot.contains('/') || pci_slot.starts_with('.') {
        return Err(format!("{pci_slot:?} is not a PCI slot"));
    }
    let base = root.join("sys/bus/pci/devices").join(pci_slot).join("hwmon");
    let mut dirs: Vec<PathBuf> = fs::read_dir(&base)
        .map_err(|e| format!("{}: {e}", base.display()))?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("power1_cap").exists())
        .collect();
    dirs.sort();
    let dir = match dirs.len() {
        1 => dirs.remove(0),
        0 => return Err(format!("no power limit under {}", base.display())),
        _ => return Err(format!("several power limits under {}", base.display())),
    };
    let opt = |f: &str| read_watts(&dir.join(f)).ok();
    Ok(PowerCap {
        watts: read_watts(&dir.join("power1_cap"))?,
        default: opt("power1_cap_default"),
        min: opt("power1_cap_min"),
        max: opt("power1_cap_max"),
        source: dir,
    })
}

pub fn read_cap(pci_slot: &str) -> Result<PowerCap, String> {
    read_cap_in(Path::new("/"), pci_slot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rgt-power-{}-{name}", std::process::id()));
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

    /// Values read from Taylor's RX 7900 XTX on 2026-12-02.
    #[test]
    fn reads_the_xtx_limits() {
        let r = tree("xtx");
        hwmon(&r, "0000:03:00.0", 2, &[("power1_cap", "303000000\n"), ("power1_cap_default", "303000000\n"),
            ("power1_cap_min", "272000000\n"), ("power1_cap_max", "402000000\n"), ("power1_label", "PPT\n")]);
        // The iGPU has no cap and lives elsewhere; it must never be used.
        hwmon(&r, "0000:0f:00.0", 3, &[("power1_label", "PPT\n")]);
        let c = read_cap_in(&r, "0000:03:00.0").unwrap();
        assert_eq!((c.watts, c.default, c.min, c.max), (303.0, Some(303.0), Some(272.0), Some(402.0)));
        assert!(read_cap_in(&r, "0000:0f:00.0").is_err());
        fs::remove_dir_all(r).unwrap();
    }

    #[test]
    fn refuses_bad_values_and_paths() {
        let r = tree("bad");
        for (i, bad) in ["", "0", "-5", "3.5e8", "abc", "99999999999999999999999"].iter().enumerate() {
            let slot = format!("0000:0{i}:00.0");
            hwmon(&r, &slot, 0, &[("power1_cap", bad)]);
            assert!(read_cap_in(&r, &slot).is_err(), "{bad:?}");
        }
        for slot in ["", "../x", ".", "a/b"] {
            assert!(read_cap_in(&r, slot).is_err(), "{slot:?}");
        }
        assert!(read_cap_in(&r, "0000:99:00.0").is_err(), "missing device");
        fs::remove_dir_all(r).unwrap();
    }
}
