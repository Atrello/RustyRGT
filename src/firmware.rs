//! Installs the older SMU/PSP firmware RGT needs, as an override in
//! /usr/lib/firmware/updates. Stock files are never touched. Firmware is
//! loaded at boot; nothing here talks to the GPU.
//!
//! Only offered where it was actually tested. Anything unexpected is refused.

use sha2::{Digest, Sha256};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct FwFile {
    pub name: &'static str,
    pub sha256: &'static str,
    bytes: &'static [u8],
}

pub const FILES: [FwFile; 3] = [
    FwFile {
        name: "smu_13_0_0",
        sha256: "6c53b7e2bfef523a55325f7f0026b5829e46ac638dfef0b08f8e5865b851a5c2",
        bytes: include_bytes!("../firmware/smu_13_0_0.bin.zst"),
    },
    FwFile {
        name: "psp_13_0_0_sos",
        sha256: "e9538fe7d4e5ce258bece0f2525c330bcb667c808cbb370cf24377bff81f2801",
        bytes: include_bytes!("../firmware/psp_13_0_0_sos.bin.zst"),
    },
    FwFile {
        name: "psp_13_0_0_ta",
        sha256: "3979e5ded3f332207c4976710b1ab2d318881ab960f5566f76d8d05f60d77433",
        bytes: include_bytes!("../firmware/psp_13_0_0_ta.bin.zst"),
    },
];

pub const LICENSE: &str = include_str!("../firmware/LICENSE.amdgpu");
pub const WANT_SMU: u32 = 0x004e_8000;
pub const WANT_SOS: u32 = 0x0031_0032;

pub const RISKS: &str = "\
This makes your GPU load SMU and PSP firmware from March 2025 at boot.
- Tested on ONE card: a Sapphire RX 7900 XTX on kernel 7.3.5. No load or long-term testing.
- You lose AMD's newer fixes in those files. A future kernel may not start with them.
- It applies to every kernel you boot, including future ones.
- The GPU may give no picture after the reboot. Have the recovery steps on another device first.
- Nothing is flashed to the card. The override stays until you uninstall it.";

/// Steps for a user with no picture. Uses this binary's own path.
pub fn recovery(exe: &Path) -> String {
    format!(
        "If there is no picture after the reboot:\n\
         1. At the boot menu, edit the entry and add: modprobe.blacklist=amdgpu systemd.unit=multi-user.target\n\
         2. Log in on the text console and run: sudo \"{}\" firmware uninstall --yes\n\
         3. Reboot.",
        exe.display()
    )
}

/// Everything below works under a root directory so tests never touch the system.
pub struct Sys {
    pub root: PathBuf,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum State {
    NotInstalled,
    Installed,
    /// Some of our files are there, but not all.
    Partial,
}

#[derive(Clone)]
pub struct Status {
    pub state: State,
    /// Ok = this system may install. Err = why not.
    pub eligible: Result<(), String>,
    pub loaded_smu: Option<u32>,
    pub loaded_sos: Option<u32>,
}

impl Status {
    pub fn active(&self) -> bool {
        self.loaded_smu == Some(WANT_SMU) && self.loaded_sos == Some(WANT_SOS)
    }
}

fn sha(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

/// Rebuild command. On Limine systems plain mkinitcpio does not update the
/// boot entries, so limine-mkinitcpio must win.
pub fn rebuild_command(root: &Path) -> Option<(PathBuf, Vec<&'static str>)> {
    let limine = Path::new("/usr/bin/limine-mkinitcpio");
    let plain = Path::new("/usr/bin/mkinitcpio");
    let there = |p: &Path| root.join(p.strip_prefix("/").unwrap()).is_file();
    if there(limine) {
        return Some((limine.into(), vec![]));
    }
    let presets = fs::read_dir(root.join("etc/mkinitcpio.d"))
        .map(|d| d.flatten().any(|e| e.path().extension().is_some_and(|x| x == "preset")))
        .unwrap_or(false);
    (there(plain) && presets).then(|| (plain.into(), vec!["-P"]))
}

pub fn run_rebuild() -> Result<(), String> {
    let (cmd, args) = rebuild_command(Path::new("/")).ok_or("no supported initramfs tool")?;
    let st = Command::new(&cmd)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/usr/sbin")
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("{}: {e}", cmd.display()))?;
    if st.success() { Ok(()) } else { Err(format!("{} failed ({st})", cmd.display())) }
}

impl Sys {
    pub fn real() -> Self {
        Sys { root: "/".into() }
    }

    fn dest(&self) -> PathBuf {
        self.root.join("usr/lib/firmware/updates/amdgpu")
    }

    fn file(&self, f: &FwFile) -> PathBuf {
        self.dest().join(format!("{}.bin.zst", f.name))
    }

    fn installed(&self, f: &FwFile) -> bool {
        fs::read(self.file(f)).is_ok_and(|b| sha(&b) == f.sha256)
    }

    pub fn state(&self) -> State {
        match FILES.iter().filter(|f| self.installed(f)).count() {
            0 => State::NotInstalled,
            3 => State::Installed,
            _ => State::Partial,
        }
    }

    /// (AMD display GPUs whose firmware this would change, all must be tested)
    fn gpus(&self) -> Result<Vec<PathBuf>, String> {
        let mut hit = Vec::new();
        let dir = self.root.join("sys/bus/pci/devices");
        for e in fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?.flatten() {
            let p = e.path();
            let get = |n: &str| fs::read_to_string(p.join(n)).unwrap_or_default().trim().to_string();
            if get("vendor") != "0x1002" || !get("class").starts_with("0x03") {
                continue;
            }
            let ip = |b: &str| {
                ["major", "minor", "revision"].map(|n| get(&format!("ip_discovery/die/0/{b}/0/{n}"))).join(".")
            };
            if ip("MP0") != "13.0.0" && ip("MP1") != "13.0.0" {
                continue; // uses other firmware files
            }
            if get("device") != "0x744c" || get("revision") != "0xc8" {
                return Err(format!(
                    "GPU {} (device {}, revision {}) uses these files but has not been tested",
                    p.file_name().unwrap_or_default().to_string_lossy(), get("device"), get("revision")
                ));
            }
            hit.push(p);
        }
        if hit.is_empty() {
            return Err("no tested GPU found. Only the RX 7900 XTX (1002:744c rev c8) is supported so far".into());
        }
        Ok(hit)
    }

    /// Any file that would shadow or be overwritten by ours and is not ours.
    fn foreign(&self) -> Result<(), String> {
        for part in ["usr/lib/firmware/updates", "usr/lib/firmware/updates/amdgpu"] {
            if fs::symlink_metadata(self.root.join(part)).is_ok_and(|m| !m.is_dir()) {
                return Err(format!("/{part} is not a plain directory"));
            }
        }
        for f in &FILES {
            for ext in ["bin", "bin.xz", "bin.zst"] {
                let p = self.dest().join(format!("{}.{ext}", f.name));
                match fs::symlink_metadata(&p) {
                    Err(_) => {}
                    Ok(m) if ext == "bin.zst" && m.is_file() && self.installed(f) => {}
                    Ok(_) => return Err(format!("{} exists and is not RGT's. Remove it yourself first", p.display())),
                }
            }
        }
        Ok(())
    }

    pub fn eligible(&self) -> Result<(), String> {
        self.gpus()?;
        for f in &FILES {
            if !self.root.join(format!("usr/lib/firmware/amdgpu/{}.bin.zst", f.name)).is_file() {
                return Err("this system does not use zstd firmware files, which is all that was tested".into());
            }
        }
        if rebuild_command(&self.root).is_none() {
            return Err("only mkinitcpio systems (Arch family) are supported so far".into());
        }
        self.foreign()
    }

    pub fn status(&self) -> Status {
        let ver = |n: &str| {
            let g = self.gpus().ok()?;
            let s = fs::read_to_string(g.first()?.join("fw_version").join(n)).ok()?;
            u32::from_str_radix(s.trim().trim_start_matches("0x"), 16).ok()
        };
        Status {
            state: self.state(),
            eligible: self.eligible(),
            loaded_smu: ver("smc_fw_version"),
            loaded_sos: ver("sos_fw_version"),
        }
    }

    fn put(&self, f: &FwFile) -> Result<(), String> {
        let (p, tmp) = (self.file(f), self.dest().join(format!(".{}.rgt-tmp", f.name)));
        let e = |e: std::io::Error| format!("{}: {e}", p.display());
        let _ = fs::remove_file(&tmp);
        let mut o = fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&tmp).map_err(e)?;
        o.write_all(f.bytes).and_then(|_| o.sync_all()).map_err(e)?;
        o.set_permissions(fs::Permissions::from_mode(0o644)).map_err(e)?;
        fs::rename(&tmp, &p).map_err(e)?;
        if self.installed(f) { Ok(()) } else { Err(format!("{}: hash wrong after writing", p.display())) }
    }

    fn remove_ours(&self) -> Result<usize, String> {
        let mut n = 0;
        for f in FILES.iter().filter(|f| self.installed(f)) {
            fs::remove_file(self.file(f)).map_err(|e| format!("{}: {e}", self.file(f).display()))?;
            n += 1;
        }
        // Only succeed when empty; other people's overrides stay.
        let _ = fs::remove_dir(self.dest());
        let _ = fs::remove_dir(self.root.join("usr/lib/firmware/updates"));
        Ok(n)
    }

    pub fn install(&self, rebuild: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
        for f in &FILES {
            if sha(f.bytes) != f.sha256 {
                return Err(format!("bundled {} does not match its pinned hash", f.name));
            }
        }
        self.eligible()?;
        let before: Vec<bool> = FILES.iter().map(|f| self.installed(f)).collect();
        let r = fs::DirBuilder::new()
            .recursive(true)
            .create(self.dest())
            .map_err(|e| e.to_string())
            .and_then(|_| FILES.iter().try_for_each(|f| self.put(f)))
            .and_then(|_| rebuild());
        let Err(cause) = r else { return Ok(()) };
        // Undo only what this call added, then rebuild so the boot image matches.
        let mut undo: Vec<String> = Vec::new();
        for (f, was) in FILES.iter().zip(before) {
            if !was && self.file(f).exists() {
                if let Err(e) = fs::remove_file(self.file(f)) {
                    undo.push(e.to_string());
                }
            }
        }
        if let Err(e) = rebuild() {
            undo.push(format!("rebuild: {e}"));
        }
        Err(if undo.is_empty() {
            format!("{cause}. The change was undone")
        } else {
            format!("{cause}. UNDO ALSO FAILED ({}). Do not reboot until this is fixed", undo.join("; "))
        })
    }

    /// Works on any system, so a user can always back out.
    pub fn uninstall(&self, rebuild: &mut dyn FnMut() -> Result<(), String>) -> Result<(), String> {
        let n = self.remove_ours()?;
        // Rebuild even if nothing was left, in case an earlier rebuild failed.
        rebuild().map_err(|e| {
            format!("removed {n} file(s), but the boot image was not rebuilt: {e}. Run uninstall again before rebooting")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(Sys);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0.root);
        }
    }
    fn w(p: PathBuf, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }
    fn sys(name: &str, device: &str, rev: &str) -> Tmp {
        let root = std::env::temp_dir().join(format!("rgt-fw-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let g = root.join("sys/bus/pci/devices/0000:03:00.0");
        for (k, v) in [("vendor", "0x1002"), ("class", "0x030000"), ("device", device), ("revision", rev),
            ("fw_version/smc_fw_version", "0x004e8700"), ("fw_version/sos_fw_version", "0x00310035")] {
            w(g.join(k), v);
        }
        for b in ["MP0", "MP1"] {
            for (k, v) in [("major", "13"), ("minor", "0"), ("revision", "0")] {
                w(g.join(format!("ip_discovery/die/0/{b}/0/{k}")), v);
            }
        }
        for f in &FILES {
            w(root.join(format!("usr/lib/firmware/amdgpu/{}.bin.zst", f.name)), "stock");
        }
        w(root.join("usr/bin/mkinitcpio"), "");
        w(root.join("etc/mkinitcpio.d/linux.preset"), "");
        Tmp(Sys { root })
    }

    #[test]
    fn bundled_files_match_pins() {
        assert!(FILES.iter().all(|f| sha(f.bytes) == f.sha256));
    }

    #[test]
    fn install_then_uninstall_leaves_no_trace() {
        let t = sys("ok", "0x744c", "0xc8");
        let mut n = 0;
        t.0.install(&mut || { n += 1; Ok(()) }).unwrap();
        assert_eq!((t.0.state(), n), (State::Installed, 1));
        assert!(!t.0.status().active(), "not active until reboot");
        assert_eq!(fs::read_to_string(t.0.root.join("usr/lib/firmware/amdgpu/smu_13_0_0.bin.zst")).unwrap(), "stock");
        t.0.uninstall(&mut || Ok(())).unwrap();
        assert!(!t.0.root.join("usr/lib/firmware/updates").exists());
    }

    #[test]
    fn untested_gpus_refused() {
        for (n, d, r) in [("xt", "0x744c", "0xcc"), ("gre", "0x744c", "0xce"), ("pro", "0x7448", "0x00")] {
            let t = sys(n, d, r);
            assert!(t.0.install(&mut || panic!("must not rebuild")).is_err());
            assert_eq!(t.0.state(), State::NotInstalled);
        }
    }

    #[test]
    fn failed_rebuild_is_undone() {
        let t = sys("fail", "0x744c", "0xc8");
        let mut n = 0;
        let e = t.0.install(&mut || { n += 1; if n == 1 { Err("boom".into()) } else { Ok(()) } }).unwrap_err();
        assert!(e.contains("undone"), "{e}");
        assert_eq!((t.0.state(), n), (State::NotInstalled, 2));
        let e = t.0.install(&mut || Err("boom".into())).unwrap_err();
        assert!(e.contains("Do not reboot"), "{e}");
    }

    #[test]
    fn foreign_files_kept() {
        for ext in ["bin", "bin.xz", "bin.zst"] {
            let t = sys(&format!("foreign{ext}"), "0x744c", "0xc8");
            let p = t.0.dest().join(format!("smu_13_0_0.{ext}"));
            w(p.clone(), "someone else's");
            assert!(t.0.install(&mut || panic!()).is_err());
            t.0.uninstall(&mut || Ok(())).unwrap();
            assert!(p.exists());
        }
    }

    #[test]
    fn symlinked_destination_refused() {
        let t = sys("link", "0x744c", "0xc8");
        fs::create_dir_all(t.0.root.join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(t.0.root.join("elsewhere"), t.0.root.join("usr/lib/firmware/updates")).unwrap();
        assert!(t.0.install(&mut || panic!()).is_err());
    }

    #[test]
    fn limine_wins_and_others_refused() {
        let t = sys("tool", "0x744c", "0xc8");
        assert_eq!(rebuild_command(&t.0.root).unwrap().0, Path::new("/usr/bin/mkinitcpio"));
        w(t.0.root.join("usr/bin/limine-mkinitcpio"), "");
        assert_eq!(rebuild_command(&t.0.root).unwrap().0, Path::new("/usr/bin/limine-mkinitcpio"));
        fs::remove_dir_all(t.0.root.join("usr/bin")).unwrap();
        assert!(t.0.install(&mut || panic!()).is_err());
    }
}
