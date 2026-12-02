//! One thread owns the bus; the GUI only sends it commands. So polling and
//! writes can never interleave.

use crate::gpu::{GpuType, Rail};
use crate::i2c::Bus;
use crate::profile;
use crate::session::{self, Why};
use crate::stop;
use crate::telemetry::Log;
use crate::tuner::{Change, Snapshot, Telemetry, Tuner, TunerError};
use crate::vr::{Policy, Vr, VrError};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

pub type AnyBus = Box<dyn Bus + Send>;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Poll {
    pub rails: Vec<Rail>,
    pub interval: Duration,
    /// Raw log written at polling speed ("Full (20Hz)").
    pub full_log_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub enum Cmd {
    Refresh,
    /// Validate a profile and send back what it would do. Writes nothing.
    Plan(PathBuf, Why),
    PlanLastBackup,
    Apply(Vec<Change>, Why),
    SaveProfile(PathBuf),
    Poll(Poll),
}

#[derive(Debug)]
pub enum Msg {
    Connected { gpu: GpuType, pages_fixed: Vec<(u16, u8)> },
    Settings(Snapshot),
    Planned { title: String, changes: Vec<Change>, notes: Vec<String>, why: Why },
    Sample { rail: Rail, at: Instant, tel: Telemetry },
    Done(String),
    Error(String),
    /// Connection closed; reconnect needed.
    Fatal(String),
    /// Sent once after every command has been handled (including the first
    /// read on connect), so the GUI knows when the worker is idle.
    Idle,
}

pub fn run(
    open: impl FnOnce() -> Result<AnyBus, String>,
    dir: PathBuf,
    settle: bool,
    rx: Receiver<Cmd>,
    tx: Sender<Msg>,
    wake: impl Fn(),
) {
    let send = |m| {
        let _ = tx.send(m);
        wake();
    };
    let start = || -> Result<Tuner<AnyBus>, String> {
        let journal = session::open_journal(&dir)?;
        let mut vr = Vr::new(open()?, Policy::Live).with_journal(journal);
        if !settle {
            vr = vr.without_delays();
        }
        let mut t = Tuner::connect(vr).map_err(|e| e.to_string())?;
        session::backup(&mut t, &dir, Why::Change)?; // like RGT.py on detect
        Ok(t)
    };
    let mut t = match start() {
        Ok(t) => t,
        Err(e) => return send(Msg::Fatal(e)),
    };
    send(Msg::Connected { gpu: t.gpu, pages_fixed: t.pages_fixed.clone() });
    let began = Instant::now();
    let mut poll = Poll::default();
    let mut log: Option<Log> = None;
    let mut failures = 0;
    let mut next = Instant::now();
    let mut pending = Some(Cmd::Refresh);
    loop {
        if let Some(c) = pending.take() {
            match c {
                Cmd::Refresh => {}
                Cmd::Plan(p, why) => plan(&mut t, p, why, &send),
                Cmd::PlanLastBackup => match session::latest_backup(&dir) {
                    Some(p) => plan(&mut t, p, Why::Restore, &send),
                    None => send(Msg::Error("no backup found".into())),
                },
                Cmd::Apply(ch, why) => match session::apply(&mut t, &dir, &ch, why) {
                    Ok(a) => {
                        let n = a.iter().filter(|a| a.old_reg != a.new_reg).count();
                        send(Msg::Done(format!("{n} setting(s) written and read back.")))
                    }
                    Err(e) => send(Msg::Error(e)),
                },
                Cmd::SaveProfile(p) => match t.snapshot() {
                    Ok(s) => match profile::save_snapshot(&p, &s) {
                        Ok(()) => send(Msg::Done(format!("Profile saved to {}", p.display()))),
                        Err(e) => send(Msg::Error(format!("{}: {e}", p.display()))),
                    },
                    Err(e) => send(Msg::Error(e.to_string())),
                },
                Cmd::Poll(p) => {
                    if p.full_log_dir != poll.full_log_dir {
                        if let Some(l) = log.take() {
                            l.stop();
                        }
                        if let Some(d) = &p.full_log_dir {
                            match Log::start(d) {
                                Ok(l) => log = Some(l),
                                Err(e) => send(Msg::Error(e)),
                            }
                        }
                    }
                    poll = p;
                    failures = 0;
                    next = Instant::now();
                }
            }
            // Always show what is really on the card afterwards.
            if !t.vr.poisoned() && !stop::requested() {
                match t.snapshot() {
                    Ok(s) => send(Msg::Settings(s)),
                    Err(e) => send(Msg::Error(e.to_string())),
                }
            }
            if !t.vr.poisoned() {
                send(Msg::Idle);
            }
        }
        if !poll.rails.is_empty() && Instant::now() >= next {
            next = Instant::now() + poll.interval;
            for r in poll.rails.clone() {
                match t.telemetry(r) {
                    Ok(tel) => {
                        failures = 0;
                        if let Some(Err(e)) = log.as_mut().map(|l| l.line(began.elapsed().as_secs_f64(), r, tel.millivolts, tel.milliamps)) {
                            log = None;
                            send(Msg::Error(format!("log stopped: {e}")));
                        }
                        send(Msg::Sample { rail: r, at: Instant::now(), tel });
                    }
                    Err(TunerError::Vr(VrError::Interrupted)) => break,
                    Err(e) => {
                        failures += 1;
                        // Skip odd bad samples; never hammer a failing bus.
                        if failures >= 3 {
                            poll.rails.clear();
                            send(Msg::Error(format!("{}: {e}. Telemetry stopped.", r.name())));
                        }
                        break;
                    }
                }
            }
        }
        if t.vr.poisoned() {
            if let Some(l) = log.take() {
                l.stop();
            }
            return send(Msg::Fatal("Connection closed: the controller state is unknown. Save your work and power the PC off fully before trying again.".into()));
        }
        let wait = if poll.rails.is_empty() { Duration::from_millis(250) } else { next.saturating_duration_since(Instant::now()) };
        match rx.recv_timeout(wait) {
            Ok(c) => pending = Some(c),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                if let Some(l) = log.take() {
                    l.stop();
                }
                return;
            }
        }
    }
}

fn plan(t: &mut Tuner<AnyBus>, p: PathBuf, why: Why, send: &impl Fn(Msg)) {
    let r = profile::load_raw(&p).and_then(|raw| {
        let live = t.snapshot().map_err(|e| e.to_string())?;
        profile::plan(&raw, t.gpu, &live, None)
    });
    match r {
        Ok(pl) => send(Msg::Planned {
            title: p.display().to_string(),
            changes: pl.changes,
            notes: pl.notes.into_iter().chain(pl.cautions.into_iter().map(|c| format!("warning: {}", c.0))).collect(),
            why,
        }),
        Err(e) => send(Msg::Error(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{Kind, Setting};
    use crate::i2c::SimBus;
    use std::sync::mpsc::channel;
    use std::thread;

    struct H {
        tx: Option<Sender<Cmd>>,
        rx: Receiver<Msg>,
        j: Option<thread::JoinHandle<()>>,
        dir: PathBuf,
    }
    fn go(name: &str, bus: SimBus) -> H {
        let dir = std::env::temp_dir().join(format!("rgt-worker-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ((tx, crx), (mtx, rx)) = (channel(), channel());
        let d = dir.clone();
        let j = thread::spawn(move || run(move || Ok(Box::new(bus) as AnyBus), d, false, crx, mtx, || ()));
        H { tx: Some(tx), rx, j: Some(j), dir }
    }
    impl H {
        fn send(&self, c: Cmd) {
            self.tx.as_ref().unwrap().send(c).unwrap();
        }
        fn until<T>(&self, f: impl Fn(&Msg) -> Option<T>) -> T {
            loop {
                let m = self.rx.recv_timeout(Duration::from_secs(5)).expect("message");
                if let Some(t) = f(&m) {
                    return t;
                }
            }
        }
        fn settings(&self) -> Snapshot {
            self.until(|m| if let Msg::Settings(s) = m { Some(s.clone()) } else { None })
        }
        fn done(&self) {
            self.until(|m| match m {
                Msg::Done(_) => Some(()),
                Msg::Error(e) | Msg::Fatal(e) => panic!("{e}"),
                _ => None,
            })
        }
    }
    impl Drop for H {
        fn drop(&mut self) {
            self.tx = None;
            self.j.take().unwrap().join().unwrap();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
    const S: Setting = Setting::new(Rail::Gfx, Kind::IGain);

    #[test]
    fn apply_profile_restore_cycle() {
        let h = go("cycle", SimBus::rdna3());
        let first = h.settings();
        let p = h.dir.join("mine.json");
        h.send(Cmd::SaveProfile(p.clone()));
        h.done();
        assert_eq!(h.settings(), first);
        h.send(Cmd::Apply(vec![Change { setting: S, field: 1 }], Why::Change));
        h.done();
        assert_eq!(h.settings()[&S], 0x2001);
        for cmd in [Cmd::PlanLastBackup, Cmd::PlanLastBackup, Cmd::Plan(p.clone(), Why::Change)] {
            h.send(cmd);
            let (ch, why) = h.until(|m| if let Msg::Planned { changes, why, .. } = m { Some((changes.clone(), *why)) } else { None });
            h.settings();
            h.send(Cmd::Apply(ch, why));
            h.done();
            assert_eq!(h.settings(), first, "restoring twice stays restored");
        }
    }

    #[test]
    fn planning_and_bad_profiles_write_nothing() {
        let h = go("bad", SimBus::rdna3());
        let first = h.settings();
        let p = h.dir.join("bad.json");
        std::fs::write(&p, r#"{"GFX_CGO":"0x0"}"#).unwrap();
        h.send(Cmd::Plan(p, Why::Change));
        h.until(|m| matches!(m, Msg::Error(_)).then_some(()));
        assert_eq!(h.settings(), first);
        assert!(std::fs::read_to_string(h.dir.join("write-journal.log")).unwrap().is_empty());
    }

    #[test]
    fn writes_while_polling_stay_exact() {
        let h = go("poll", SimBus::rdna3());
        h.settings();
        h.send(Cmd::Poll(Poll { rails: GpuType::Rdna3.rails().to_vec(), interval: Duration::ZERO, full_log_dir: Some(h.dir.join("logs")) }));
        for v in [600u16, 1, 2047, 683] {
            h.send(Cmd::Apply(vec![Change { setting: S, field: v }], Why::Change));
            h.done();
            assert_eq!(h.settings()[&S], 0x2000 | v);
        }
        h.until(|m| matches!(m, Msg::Sample { rail: Rail::Ddci, .. }).then_some(()));
    }

    #[test]
    fn unknown_state_closes_the_connection() {
        let mut b = SimBus::rdna3();
        b.die_after_write = true;
        let h = go("dead", b);
        h.settings();
        h.send(Cmd::Apply(vec![Change { setting: S, field: 600 }], Why::Change));
        h.until(|m| matches!(m, Msg::Fatal(_)).then_some(()));
    }

    #[test]
    fn failing_telemetry_stops_itself() {
        // RDNA4 has no USR rail, so polling it always fails.
        let h4 = go("tel4", SimBus::rdna4());
        h4.settings();
        h4.send(Cmd::Poll(Poll { rails: vec![Rail::Usr], interval: Duration::ZERO, full_log_dir: None }));
        h4.until(|m| matches!(m, Msg::Error(e) if e.contains("stopped")).then_some(()));
    }
}
