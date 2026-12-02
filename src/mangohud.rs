//! MangoHud mode: RustyRGT's readings shown in-game by MangoHud. MangoHud runs
//! each `exec=` line of its config again on every HUD update and shows what it
//! prints, so the values are written to small files that those lines `cat`.
//! RustyRGT writes its own config file, starting from a copy of the user's
//! MangoHud.conf, and games are started with MANGOHUD_CONFIGFILE pointing at
//! it. The user's own MangoHud config is only ever read.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// (file name, label shown in MangoHud).
pub const FIELDS: [(&str, &str); 6] = [
    ("power", "Board power"),
    ("hotspot", "Hotspot"),
    ("core", "Core voltage"),
    ("scaling", "Power scaling"),
    ("memory", "Memory temp"),
    ("clock", "Shader clock"),
];

/// Where the files go: inside RustyRGT's data folder in the home folder.
/// Steam runs Proton games in a container that shares the home folder but
/// not all of /run/user, so the runtime folder is not used.
pub fn dir(data: &Path) -> PathBuf {
    data.join("mangohud")
}

/// The values MangoHud shows, with units, in the order of FIELDS. Board
/// power is corrected with GPM's formula when `correct` is set and the set
/// and stock Core IGain (`igain`) and the driver's highest limit are known.
pub fn values(r: &crate::sensors::Reading, igain: Option<(u16, u16)>, correct: bool) -> [Option<String>; 6] {
    let f = |v: Option<f64>, dec: usize, u: &str| v.filter(|v| v.is_finite()).map(|v| format!("{v:.dec$}{u}"));
    let cor = match (correct, r.power_w, igain, r.cap_max_w) {
        (true, Some(p), Some((set, stock)), Some(max)) => Some(crate::sensors::gpm_correct(p, set, stock, max)),
        _ => None,
    };
    [
        f(cor.map(|c| c.0).or(r.power_w), 0, " W"),
        f(r.hotspot_c, 0, " °C"),
        f(r.core_mv, 0, " mV"),
        f(cor.map(|c| c.2), 2, ""),
        f(r.mem_c, 0, " °C"),
        f(r.sclk_mhz, 0, " MHz"),
    ]
}

/// Writes one value per file. Each file is replaced in one step, so
/// MangoHud never reads half a value. `values` follows FIELDS; None shows "-".
pub fn write(dir: &Path, values: &[Option<String>; 6]) -> Result<(), String> {
    let e = |p: &Path, e: std::io::Error| format!("{}: {e}", p.display());
    fs::create_dir_all(dir).map_err(|x| e(dir, x))?;
    for ((name, _), v) in FIELDS.iter().zip(values) {
        let path = dir.join(name);
        let tmp = dir.join(format!(".{name}.tmp"));
        let mut f = fs::File::create(&tmp).map_err(|x| e(&tmp, x))?;
        f.write_all(v.as_deref().unwrap_or("-").as_bytes()).map_err(|x| e(&tmp, x))?;
        drop(f);
        fs::rename(&tmp, &path).map_err(|x| e(&path, x))?;
    }
    Ok(())
}

const BEGIN: &str = "# --- RustyRGT ---";

/// The positions MangoHud accepts for `position=`.
pub const POSITIONS: [&str; 8] =
    ["top-left", "top-center", "top-right", "middle-left", "middle-right", "bottom-left", "bottom-center", "bottom-right"];

/// How the HUD looks, set in RustyRGT. None keeps what the user's own
/// MangoHud.conf says (or MangoHud's default).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Look {
    /// MangoHud's `font_scale`: 1.0 is normal size. Must be finite and above 0.
    pub scale: Option<f64>,
    /// One of POSITIONS.
    pub position: Option<String>,
    /// Corrected board power goes right under MangoHud's own GPU row, and
    /// MangoHud's uncorrected GPU power is switched off.
    pub power_in_gpu: bool,
}

impl Look {
    /// Rejects what MangoHud cannot use, rather than writing it.
    pub fn check(&self) -> Result<(), String> {
        if let Some(s) = self.scale {
            if !s.is_finite() || s <= 0.0 {
                return Err(format!("MangoHud scale {s} is not a size above 0"));
            }
        }
        if let Some(p) = &self.position {
            if !POSITIONS.contains(&p.as_str()) {
                return Err(format!("\"{p}\" is not a MangoHud position"));
            }
        }
        Ok(())
    }

    /// The keys this look sets, so the user's lines for them are dropped.
    fn sets(&self, key: &str) -> bool {
        (key == "font_scale" && self.scale.is_some())
            || (key == "position" && self.position.is_some())
            || (key == "gpu_power" && self.power_in_gpu)
    }
}

/// Scale as written to the config: no float noise like 1.2000000000000002.
pub fn scale_text(s: f64) -> String {
    let t = format!("{s:.3}");
    t.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Empty cells that finish a label/value row, so the next item starts on a
/// row of its own. MangoHud lays items out in a table (`table_columns`,
/// default 3) and each custom_text or exec takes one cell.
pub fn fillers(user: Option<&str>) -> usize {
    let mut cols = 3usize;
    let mut horizontal = false;
    for l in user.unwrap_or("").lines() {
        if l.trim() == BEGIN {
            break;
        }
        let (k, v) = l.split_once('=').map(|(k, v)| (k.trim(), v.trim())).unwrap_or((l.trim(), ""));
        match k {
            "table_columns" => {
                if let Ok(n) = v.parse::<usize>() {
                    cols = n.clamp(1, 64);
                }
            }
            "horizontal" => horizontal = v != "0",
            _ => {}
        }
    }
    if horizontal { 0 } else { cols.saturating_sub(2) }
}

/// One label and value row: the value is read from `dir/name`.
fn row(dir: &Path, name: &str, label: &str, fillers: usize) -> String {
    let p = dir.join(name).display().to_string().replace('\'', "'\\''");
    // Older than 5 s means RustyRGT stopped or crashed: show "-", never a stale value.
    let mut s = format!("custom_text={label}\nexec=f='{p}'; [ $(( $(date +%s) - $(stat -c %Y \"$f\" 2>/dev/null || echo 0) )) -lt 5 ] && cat \"$f\" || echo -\n");
    s.push_str(&"exec=:\n".repeat(fillers));
    s
}

/// The RustyRGT part of the config, for MangoHud's default 3 columns.
pub fn config_lines(dir: &Path) -> String {
    block(dir, 1, false)
}

fn block(dir: &Path, fillers: usize, skip_power: bool) -> String {
    let mut s = format!("{BEGIN}\n# Needs RustyRGT running, connected, with MangoHud mode on.\n");
    for (name, label) in FIELDS {
        if !(skip_power && name == "power") {
            s.push_str(&row(dir, name, label, fillers));
        }
    }
    s
}

/// Whether a config line switches MangoHud's GPU row on.
fn gpu_row_on(l: &str) -> bool {
    match l.split_once('=') {
        Some((k, v)) => k.trim() == "gpu_stats" && v.trim() != "0",
        None => l.trim() == "gpu_stats",
    }
}

/// The whole config: the user's own lines (if any), then RustyRGT's.
/// `exec` only works with legacy_layout=0, so the user's legacy_layout line
/// is replaced, as are their font_scale and position lines when `look` sets
/// them; anything RustyRGT wrote before is dropped.
pub fn config(user: Option<&str>, dir: &Path, look: &Look) -> String {
    let mut s = String::from("# Written by RustyRGT. It is rewritten when MangoHud mode is switched on;\n\
        # edit ~/.config/MangoHud/MangoHud.conf instead and switch MangoHud mode off and on.\n");
    let fill = fillers(user);
    // With power_in_gpu, corrected power goes right after the GPU row, or
    // first in RustyRGT's part (with a GPU row) if the user has none.
    let mut power_placed = !look.power_in_gpu;
    if let Some(u) = user {
        s.push_str("# From your MangoHud.conf:\n");
        for l in u.lines() {
            if l.trim() == BEGIN {
                break;
            }
            let key = l.split('=').next().unwrap_or("").trim();
            if key != "legacy_layout" && !look.sets(key) {
                s.push_str(l);
                s.push('\n');
            }
            if !power_placed && gpu_row_on(l) {
                s.push_str(&row(dir, "power", "Board power", fill));
                power_placed = true;
            }
        }
    }
    s.push_str("legacy_layout=0\n");
    if look.power_in_gpu {
        s.push_str("gpu_power=0\n");
        if !power_placed {
            s.push_str("gpu_stats\n");
            s.push_str(&row(dir, "power", "Board power", fill));
        }
    }
    if let Some(v) = look.scale {
        s.push_str(&format!("font_scale={}\n", scale_text(v)));
    }
    if let Some(p) = &look.position {
        s.push_str(&format!("position={p}\n"));
    }
    s.push_str(&block(dir, fill, look.power_in_gpu));
    s
}

/// The user's own MangoHud.conf, if there is one.
pub fn user_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("MangoHud/MangoHud.conf"))
}

/// Writes RustyRGT's config to `path`, replacing it in one step. A running
/// MangoHud sees the replacement and reloads it, so changes show in-game.
pub fn write_config(path: &Path, user: Option<&str>, dir: &Path, look: &Look) -> Result<(), String> {
    look.check()?;
    let e = |x: std::io::Error| format!("{}: {x}", path.display());
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(e)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, config(user, dir, look)).map_err(e)?;
    fs::rename(&tmp, path).map_err(e)
}

/// Steam launch option that starts a game with RustyRGT's config.
pub fn launch_option(path: &Path) -> String {
    format!("MANGOHUD_CONFIGFILE='{}' mangohud %command%", path.display().to_string().replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_describes() {
        let d = std::env::temp_dir().join(format!("rgt-mh-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        let v = [Some("287 W".to_string()), Some("83 °C".into()), None, Some("1.35".into()), Some("70 °C".into()), Some("2650 MHz".into())];
        write(&d, &v).unwrap();
        assert_eq!(fs::read_to_string(d.join("power")).unwrap(), "287 W");
        assert_eq!(fs::read_to_string(d.join("core")).unwrap(), "-");
        write(&d, &Default::default()).unwrap();
        assert_eq!(fs::read_to_string(d.join("power")).unwrap(), "-");
        assert!(!d.join(".power.tmp").exists());
        let c = config_lines(Path::new("/run/user/1000/it's"));
        assert!(c.contains("custom_text=Board power\nexec=f='/run/user/1000/it'\\''s/power'; "), "{c}");
        assert_eq!((c.matches("exec=f=").count(), c.matches("exec=:\n").count()), (6, 6), "one filler per row at 3 columns");
        // The user's lines are kept, their layout switched to one exec works with.
        let user = "fps\nframetime\nlegacy_layout=1\nposition=top-right\n";
        let full = config(Some(user), Path::new("/r"), &Look::default());
        assert!(full.contains("fps\nframetime\nposition=top-right\nlegacy_layout=0\n"), "{full}");
        assert!(!full.contains("legacy_layout=1"));
        // Feeding our own output back in never doubles the RustyRGT part.
        assert_eq!(config(Some(&full), Path::new("/r"), &Look::default()).matches(BEGIN).count(), 1);
        assert!(config(None, Path::new("/r"), &Look::default()).starts_with("# Written by RustyRGT"));
        let cp = d.join("conf/mangohud.conf");
        write_config(&cp, Some(user), Path::new("/r"), &Look::default()).unwrap();
        assert!(fs::read_to_string(&cp).unwrap().contains("exec=f='/r/clock'; "));
        // The exec line itself, run by a shell: fresh file shows, old file shows "-".
        let line = config_lines(&d);
        let cmd = line.lines().find(|l| l.contains("/power'")).unwrap().trim_start_matches("exec=").to_string();
        write(&d, &v).unwrap();
        let run = || String::from_utf8(std::process::Command::new("bash").arg("-c").arg(&cmd).output().unwrap().stdout).unwrap();
        assert_eq!(run(), "287 W");
        std::process::Command::new("touch").args(["-d", "10 seconds ago"]).arg(d.join("power")).status().unwrap();
        assert_eq!(run(), "-\n");
        assert_eq!(launch_option(Path::new("/h/.config/rgt/mangohud.conf")), "MANGOHUD_CONFIGFILE='/h/.config/rgt/mangohud.conf' mangohud %command%");
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn look_replaces_the_users_scale_and_position() {
        let user = "font_scale=0.8\nposition = top-left\nfps\n";
        let keep = config(Some(user), Path::new("/r"), &Look::default());
        assert!(keep.contains("font_scale=0.8\nposition = top-left\nfps\n"), "unset: theirs stays");
        let look = Look { scale: Some(1.2000000000000002), position: Some("bottom-right".into()), ..Default::default() };
        let c = config(Some(user), Path::new("/r"), &look);
        assert!(!c.contains("0.8") && !c.contains("top-left"), "{c}");
        assert!(c.contains("fps\nlegacy_layout=0\nfont_scale=1.2\nposition=bottom-right\n"), "{c}");
        assert_eq!(c.matches("font_scale").count(), 1);
        let only = config(Some(user), Path::new("/r"), &Look { scale: Some(2.0), ..Default::default() });
        assert!(only.contains("position = top-left") && only.contains("font_scale=2\n"), "{only}");
        // Invalid looks are refused and nothing is written.
        let d = std::env::temp_dir().join(format!("rgt-mh-look-{}", std::process::id()));
        for bad in [Look { scale: Some(0.0), ..Default::default() }, Look { scale: Some(f64::NAN), ..Default::default() },
            Look { scale: Some(-1.0), ..Default::default() }, Look { position: Some("left".into()), ..Default::default() }] {
            assert!(write_config(&d.join("m.conf"), None, Path::new("/r"), &bad).is_err(), "{bad:?}");
        }
        assert!(!d.join("m.conf").exists());
        assert_eq!((scale_text(1.0), scale_text(0.75), scale_text(1.25)), ("1".into(), "0.75".into(), "1.25".into()));
    }

    #[test]
    fn power_goes_under_the_gpu_row_and_rows_are_filled() {
        let on = Look { power_in_gpu: true, ..Default::default() };
        let user = "fps\ngpu_stats\ngpu_temp\ngpu_power\ngpu_power_limit\ncpu_stats\n";
        let c = config(Some(user), Path::new("/r"), &on);
        // Right after the GPU row, its row finished with one empty cell (3 columns).
        assert!(c.contains("gpu_stats\ncustom_text=Board power\nexec=f='/r/power'; "), "{c}");
        assert!(c.contains("|| echo -\nexec=:\ngpu_temp"), "{c}");
        // MangoHud's uncorrected power is off, and power is not shown twice.
        assert!(!c.lines().any(|l| l == "gpu_power") && c.contains("legacy_layout=0\ngpu_power=0\n"), "{c}");
        assert_eq!(c.matches("custom_text=Board power").count(), 1);
        assert!(c.contains("custom_text=Hotspot"));
        // No GPU row in the user's config (or gpu_stats=0): one is added, with power under it.
        for u in [None, Some("fps\ngpu_stats=0\n")] {
            let c = config(u, Path::new("/r"), &on);
            assert!(c.contains("gpu_power=0\ngpu_stats\ncustom_text=Board power\n"), "{c}");
            assert_eq!(c.matches("custom_text=Board power").count(), 1);
        }
        // Off: power stays with RustyRGT's lines and MangoHud's power is left alone.
        let off = config(Some(user), Path::new("/r"), &Look::default());
        assert!(off.contains("gpu_stats\ngpu_temp\ngpu_power\n") && !off.contains("gpu_power=0"), "{off}");
        // Filler cells follow the user's table_columns; none when horizontal.
        assert_eq!(fillers(None), 1);
        assert_eq!(fillers(Some("table_columns=5\n")), 3);
        assert_eq!(fillers(Some("table_columns = 2\n")), 0);
        assert_eq!(fillers(Some("table_columns=1\n")), 0);
        assert_eq!(fillers(Some("table_columns=x\n")), 1);
        assert_eq!(fillers(Some("table_columns=4\nhorizontal\n")), 0);
        let c5 = config(Some("table_columns=5\n"), Path::new("/r"), &Look::default());
        assert_eq!(c5.matches("exec=:\n").count(), 6 * 3);
    }

    #[test]
    fn values_match_the_monitor() {
        let r = crate::sensors::Reading { power_w: Some(203.5), hotspot_c: Some(83.4), core_mv: Some(1012.0), mem_c: Some(70.0),
            sclk_mhz: Some(2650.0), cap_max_w: Some(402.0), ..Default::default() };
        let v = values(&r, Some((400, 683)), true);
        assert_eq!(v[0].as_deref(), Some("275 W"));
        assert_eq!(v[3].as_deref(), Some("1.35"));
        assert_eq!((v[1].as_deref(), v[2].as_deref(), v[5].as_deref()), (Some("83 °C"), Some("1012 mV"), Some("2650 MHz")));
        assert_eq!(values(&r, Some((400, 683)), false)[0].as_deref(), Some("204 W"), "off: as reported");
        assert_eq!(values(&r, None, true)[3], None);
        assert_eq!(dir(Path::new("/home/t/.local/share/rgt")), Path::new("/home/t/.local/share/rgt/mangohud"));
    }
}
