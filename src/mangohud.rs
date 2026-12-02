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

/// The RustyRGT part of the config.
pub fn config_lines(dir: &Path) -> String {
    let mut s = format!("{BEGIN}\n# Needs RustyRGT running, connected, with MangoHud mode on.\n");
    for (name, label) in FIELDS {
        let p = dir.join(name).display().to_string().replace('\'', "'\\''");
        // Older than 5 s means RustyRGT stopped or crashed: show "-", never a stale value.
        s.push_str(&format!("custom_text={label}\nexec=f='{p}'; [ $(( $(date +%s) - $(stat -c %Y \"$f\" 2>/dev/null || echo 0) )) -lt 5 ] && cat \"$f\" || echo -\n"));
    }
    s
}

/// The whole config: the user's own lines (if any), then RustyRGT's.
/// `exec` only works with legacy_layout=0, so the user's legacy_layout line
/// is replaced; anything RustyRGT wrote before is dropped.
pub fn config(user: Option<&str>, dir: &Path) -> String {
    let mut s = String::from("# Written by RustyRGT. It is rewritten when MangoHud mode is switched on;\n\
        # edit ~/.config/MangoHud/MangoHud.conf instead and switch MangoHud mode off and on.\n");
    if let Some(u) = user {
        s.push_str("# From your MangoHud.conf:\n");
        for l in u.lines() {
            if l.trim() == BEGIN {
                break;
            }
            if !l.trim_start().starts_with("legacy_layout") {
                s.push_str(l);
                s.push('\n');
            }
        }
    }
    s.push_str("legacy_layout=0\n");
    s.push_str(&config_lines(dir));
    s
}

/// The user's own MangoHud.conf, if there is one.
pub fn user_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()).map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("MangoHud/MangoHud.conf"))
}

/// Writes RustyRGT's config to `path`, replacing it in one step.
pub fn write_config(path: &Path, user: Option<&str>, dir: &Path) -> Result<(), String> {
    let e = |x: std::io::Error| format!("{}: {x}", path.display());
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).map_err(e)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, config(user, dir)).map_err(e)?;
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
        assert_eq!(c.matches("exec=").count(), 6);
        // The user's lines are kept, their layout switched to one exec works with.
        let user = "fps\nframetime\nlegacy_layout=1\nposition=top-right\n";
        let full = config(Some(user), Path::new("/r"));
        assert!(full.contains("fps\nframetime\nposition=top-right\nlegacy_layout=0\n"), "{full}");
        assert!(!full.contains("legacy_layout=1"));
        // Feeding our own output back in never doubles the RustyRGT part.
        assert_eq!(config(Some(&full), Path::new("/r")).matches(BEGIN).count(), 1);
        assert!(config(None, Path::new("/r")).starts_with("# Written by RustyRGT"));
        let cp = d.join("conf/mangohud.conf");
        write_config(&cp, Some(user), Path::new("/r")).unwrap();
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
