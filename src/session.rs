//! What the CLI and GUI share: where files live, and backup-then-apply.

use crate::i2c::Bus;
use crate::profile;
use crate::tuner::{Applied, Change, Tuner};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

fn xdg(var: &str, home: &str) -> PathBuf {
    std::env::var_os(var)
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(home)))
        .unwrap_or_else(|| ".".into())
        .join("rgt")
}

pub fn data_dir() -> PathBuf {
    xdg("XDG_DATA_HOME", ".local/share")
}

pub fn config_dir() -> PathBuf {
    xdg("XDG_CONFIG_HOME", ".config")
}

fn nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

pub fn open_journal(dir: &Path) -> Result<fs::File, String> {
    fs::create_dir_all(dir)
        .and_then(|_| fs::OpenOptions::new().create(true).append(true).open(dir.join("write-journal.log")))
        .map_err(|e| format!("cannot open the write journal in {}: {e}", dir.display()))
}

/// Newest backup taken before an ordinary change. Backups taken before a
/// restore have another name, so restoring twice does not flip back.
pub fn latest_backup(dir: &Path) -> Option<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(dir.join("backups")).ok()?.flatten().map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|n| {
            let n = n.to_string_lossy();
            n.starts_with("backup-") && n.ends_with(".json")
        }))
        .collect();
    v.sort();
    v.pop()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Change,
    Restore,
}

pub fn backup<B: Bus>(t: &mut Tuner<B>, dir: &Path, why: Why) -> Result<PathBuf, String> {
    let d = dir.join("backups");
    fs::create_dir_all(&d).map_err(|e| format!("{}: {e}", d.display()))?;
    let name = if why == Why::Change { "backup" } else { "before-restore" };
    let p = d.join(format!("{name}-{:024}.json", nanos()));
    let snap = t.snapshot().map_err(|e| e.to_string())?;
    profile::save_snapshot(&p, &snap).map_err(|e| format!("{}: {e}", p.display()))?;
    Ok(p)
}

/// Back up, then apply. No backup, no write.
pub fn apply<B: Bus>(t: &mut Tuner<B>, dir: &Path, changes: &[Change], why: Why) -> Result<Vec<Applied>, String> {
    backup(t, dir, why).map_err(|e| format!("backup failed, so nothing was written: {e}"))?;
    t.apply(changes).map_err(|e| e.to_string())
}
