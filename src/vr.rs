//! Paged, policy-checked access to the voltage regulators.
//!
//! Rules enforced here for every caller:
//! * Only 0x22/0x24/0x26 and pages 0..=2. The only data registers that can be
//!   written are the ones behind a `Setting`; there is no raw write.
//! * Every page select is read back before use and checked again after the
//!   access, then PAGE is returned to 0 and that is checked too.
//! * 0xFFFF is never accepted as data. Values a write is built from must read
//!   the same twice.
//! * Writes go in small steps, each verified by two reads.
//! * After any failed transfer during a write, or a failed page reset, the
//!   controller state is unknown: no further data is sent and the object
//!   refuses all later use. The only thing tried is PAGE = 0.
//! * A journal line is on disk before each data write.
//!
//! Not covered: the bus has no atomic "page + data" transfer, so another
//! master (the SMU itself, or a program that ignores our lock) could still
//! move PAGE between the last check and the write. The check after the write
//! detects that; it cannot prevent it.

use crate::gpu::{GpuType, Kind, Loc, Setting, VR1, VR2, VR3};
use crate::i2c::{Bus, BusError};
use crate::pmbus::{self, PAGE};
use crate::stop;
use std::fmt;
use std::fs::File;
use std::io::Write as _;
use std::thread::sleep;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SETTLE: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    ReadOnly,
    DryRun,
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Written,
    Unchanged,
    DryRun,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VrError {
    Bus(BusError),
    WriteBlocked,
    NotAllowed(String),
    /// PAGE did not read back as the page asked for.
    Page { addr: u16, want: u8, got: u8 },
    /// All ones, or two reads that disagree.
    BadRead { addr: u16, reg: u8, a: u16, b: u16 },
    /// Register changed between planning the write and doing it.
    Moved { expected: u16, got: u16 },
    /// Write had no effect; the old value is still there.
    NotTaken { wrote: u16 },
    /// Some other value is there. `restored`: the old value was put back.
    Mismatch { wrote: u16, read: u16, restored: bool },
    /// State unknown; nothing more was sent.
    Unknown(String),
    /// An earlier failure closed this connection.
    Poisoned,
    Interrupted,
    Journal(String),
}

impl fmt::Display for VrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use VrError::*;
        match self {
            Bus(e) => write!(f, "{e}"),
            WriteBlocked => write!(f, "write refused: not in live mode"),
            NotAllowed(s) => write!(f, "refused: {s}"),
            Page { addr, want, got } => write!(f, "0x{addr:02X}: PAGE reads {got}, expected {want}"),
            BadRead { addr, reg, a, b } => write!(f, "0x{addr:02X} reg 0x{reg:02X}: unreliable read 0x{a:04X}/0x{b:04X}"),
            Moved { expected, got } => write!(f, "register changed under us: 0x{expected:04X} -> 0x{got:04X}"),
            NotTaken { wrote } => write!(f, "0x{wrote:04X} was not accepted; the old value is still set"),
            Mismatch { wrote, read, restored } => write!(
                f, "wrote 0x{wrote:04X} but read 0x{read:04X}; old value {}",
                if *restored { "restored" } else { "NOT restored" }),
            Unknown(s) => write!(f, "state unknown, stopped without sending more data: {s}. Power the PC off fully"),
            Poisoned => write!(f, "an earlier failure left the controller state unknown; refusing further access"),
            Interrupted => write!(f, "interrupted"),
            Journal(s) => write!(f, "cannot write the journal, so not writing to the card: {s}"),
        }
    }
}

impl std::error::Error for VrError {}

impl From<BusError> for VrError {
    fn from(e: BusError) -> Self {
        VrError::Bus(e)
    }
}

pub struct Vr<B: Bus> {
    bus: B,
    policy: Policy,
    poisoned: bool,
    journal: Option<File>,
    settle: Duration,
}

fn step(kind: Kind) -> i32 {
    match kind {
        Kind::Vid => 5, // 25 mV
        Kind::IGain => 16,
        Kind::LlGain => 4,
    }
}

/// Values to pass through from `old` to `new` (exclusive of old), in field units.
fn ramp(s: Setting, old: u16, new: u16) -> Vec<u16> {
    let signed = |v: u16| if s.kind() == Kind::Vid { pmbus::vid_field_to_mv(v) / pmbus::VID_STEP_MV } else { v as i32 };
    let (mut cur, end, st) = (signed(old), signed(new), step(s.kind()));
    let mut out = Vec::new();
    while cur != end {
        cur += (end - cur).clamp(-st, st);
        out.push(cur as i16 as u16 & s.field_mask());
    }
    out
}

impl<B: Bus> Vr<B> {
    pub fn new(bus: B, policy: Policy) -> Self {
        Self { bus, policy, poisoned: false, journal: None, settle: SETTLE }
    }

    pub fn with_journal(mut self, f: File) -> Self {
        self.journal = Some(f);
        self
    }

    /// For tests: no sleeps.
    pub fn without_delays(mut self) -> Self {
        self.settle = Duration::ZERO;
        self
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    pub fn bus(&self) -> &B {
        &self.bus
    }

    pub fn bus_mut(&mut self) -> &mut B {
        &mut self.bus
    }

    pub fn poisoned(&self) -> bool {
        self.poisoned
    }

    fn pause(&self) {
        if !self.settle.is_zero() {
            sleep(self.settle);
        }
    }

    fn gate(&self, addr: u16, page: u8) -> Result<(), VrError> {
        if self.poisoned {
            return Err(VrError::Poisoned);
        }
        if ![VR1, VR2, VR3].contains(&addr) || page > 2 {
            return Err(VrError::NotAllowed(format!("address 0x{addr:02X} page {page}")));
        }
        Ok(())
    }

    /// Pure reads: no page select.
    pub fn read_page_reg(&mut self, addr: u16) -> Result<u8, VrError> {
        self.gate(addr, 0)?;
        Ok(self.bus.read_byte_data(addr, PAGE)?)
    }

    pub fn read_unpaged(&mut self, addr: u16, reg: u8) -> Result<u16, VrError> {
        self.gate(addr, 0)?;
        let v = self.bus.read_word_data(addr, reg)?;
        if v == 0xFFFF {
            return Err(VrError::BadRead { addr, reg, a: v, b: v });
        }
        Ok(v)
    }

    fn check_page(&mut self, addr: u16, want: u8) -> Result<(), VrError> {
        let got = self.bus.read_byte_data(addr, PAGE)?;
        if got == want { Ok(()) } else { Err(VrError::Page { addr, want, got }) }
    }

    fn select(&mut self, addr: u16, page: u8) -> Result<(), VrError> {
        self.bus.write_byte_data(addr, PAGE, page)?;
        self.pause();
        self.check_page(addr, page)
    }

    /// Put PAGE back to 0 and check. Failure poisons the connection.
    pub fn reset_page(&mut self, addr: u16) -> Result<(), VrError> {
        let r = self.select(addr, 0);
        if r.is_err() {
            self.poisoned = true;
        }
        r
    }

    /// Run `f` with a verified page. PAGE is checked again afterwards and
    /// always returned to 0. A reset failure outranks f's result.
    fn paged<T>(&mut self, addr: u16, page: u8, f: impl FnOnce(&mut Self) -> Result<T, VrError>) -> Result<T, VrError> {
        self.gate(addr, page)?;
        let r = self.select(addr, page).and_then(|_| f(self)).and_then(|v| self.check_page(addr, page).map(|_| v));
        let reset = self.reset_page(addr);
        match (r, reset) {
            (r, Ok(())) => r,
            (Ok(_), Err(e)) => Err(VrError::Unknown(format!("PAGE reset failed: {e}"))),
            (Err(a), Err(e)) => Err(VrError::Unknown(format!("{a}; PAGE reset failed: {e}"))),
        }
    }

    fn word(&mut self, addr: u16, reg: u8) -> Result<u16, VrError> {
        let v = self.bus.read_word_data(addr, reg)?;
        if v == 0xFFFF { Err(VrError::BadRead { addr, reg, a: v, b: v }) } else { Ok(v) }
    }

    fn word_twice(&mut self, addr: u16, reg: u8) -> Result<u16, VrError> {
        let (a, b) = (self.word(addr, reg)?, self.word(addr, reg)?);
        if a == b { Ok(a) } else { Err(VrError::BadRead { addr, reg, a, b }) }
    }

    fn retry<T>(&mut self, mut f: impl FnMut(&mut Self) -> Result<T, VrError>) -> Result<T, VrError> {
        if stop::requested() {
            return Err(VrError::Interrupted);
        }
        match f(self) {
            Err(VrError::Bus(e)) if e.is_transient() && !self.poisoned => f(self),
            r => r,
        }
    }

    /// One paged read (telemetry).
    pub fn read(&mut self, addr: u16, page: u8, reg: u8) -> Result<u16, VrError> {
        self.retry(|s| s.paged(addr, page, |s| s.word(addr, reg)))
    }

    /// Paged read that must agree twice (settings).
    pub fn read_stable(&mut self, l: Loc) -> Result<u16, VrError> {
        self.retry(|s| s.paged(l.addr, l.page, |s| s.word_twice(l.addr, l.reg)))
    }

    fn log(&mut self, text: &str) -> Result<(), VrError> {
        let Some(f) = &mut self.journal else {
            return if cfg!(test) { Ok(()) } else { Err(VrError::Journal("no journal open".into())) };
        };
        let t = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        writeln!(f, "{t} {text}").and_then(|_| f.sync_data()).map_err(|e| VrError::Journal(e.to_string()))
    }

    /// Change one setting's field. `undo` is for rollback: it ignores Ctrl-C.
    pub(crate) fn write_setting(&mut self, gpu: GpuType, s: Setting, field: u16, undo: bool) -> Result<(u16, u16, Outcome), VrError> {
        if self.policy == Policy::ReadOnly {
            return Err(VrError::WriteBlocked);
        }
        let l = s.location(gpu).ok_or_else(|| VrError::NotAllowed(format!("{} on {gpu}", s.label())))?;
        if !undo && stop::requested() {
            return Err(VrError::Interrupted);
        }
        // Not read_stable(): that stops on Ctrl-C, and an undo must not.
        let old = self.paged(l.addr, l.page, |v| v.word_twice(l.addr, l.reg))?;
        let mask = s.field_mask();
        let new = (old & !mask) | (field & mask);
        if old == new {
            return Ok((old, new, Outcome::Unchanged));
        }
        if self.policy == Policy::DryRun {
            return Ok((old, new, Outcome::DryRun));
        }
        let mut cur = old;
        for f in ramp(s, old & mask, field & mask) {
            let next = (old & !mask) | f;
            let r = if !undo && stop::requested() { Err(VrError::Interrupted) } else { self.one_write(l, cur, next) };
            if let Err(e) = r {
                // Walk back the steps that did land, if the bus is healthy.
                if cur != old && !self.poisoned {
                    if let Err(e2) = self.walk_back(l, s, cur, old) {
                        self.poisoned = true;
                        return Err(VrError::Unknown(format!("{e}; undoing earlier steps failed: {e2}")));
                    }
                }
                return Err(e);
            }
            cur = next;
        }
        Ok((old, new, Outcome::Written))
    }

    fn walk_back(&mut self, l: Loc, s: Setting, from: u16, to: u16) -> Result<(), VrError> {
        let mask = s.field_mask();
        let mut cur = from;
        for f in ramp(s, from & mask, to & mask) {
            let next = (to & !mask) | f;
            self.one_write(l, cur, next)?;
            cur = next;
        }
        Ok(())
    }

    /// One verified register write. `l` always comes from a Setting.
    fn one_write(&mut self, l: Loc, old: u16, new: u16) -> Result<(), VrError> {
        if self.policy != Policy::Live {
            return Err(VrError::WriteBlocked);
        }
        let what = format!("0x{:02X} page {} reg 0x{:02X} 0x{old:04X} -> 0x{new:04X}", l.addr, l.page, l.reg);
        self.log(&format!("INTENT {what}"))?;
        // Set once data may have been sent: from then on any failure other
        // than a clean, page-checked mismatch means "unknown".
        let mut sent = false;
        let r = self.paged(l.addr, l.page, |v| {
            let now = v.word_twice(l.addr, l.reg)?;
            if now != old {
                return Err(VrError::Moved { expected: old, got: now });
            }
            v.check_page(l.addr, l.page)?;
            sent = true;
            v.bus.write_word_data(l.addr, l.reg, new)?;
            v.pause();
            v.check_page(l.addr, l.page)?;
            let got = v.word_twice(l.addr, l.reg)?;
            v.check_page(l.addr, l.page)?;
            if got == new || got == old {
                return Ok(got);
            }
            // A third value, read cleanly on the right page: put back once.
            v.bus.write_word_data(l.addr, l.reg, old)?;
            v.pause();
            v.check_page(l.addr, l.page)?;
            let back = v.word_twice(l.addr, l.reg)?;
            Err(VrError::Mismatch { wrote: new, read: got, restored: back == old })
        });
        let r = match r {
            Ok(got) if got == new => Ok(()),
            Ok(_) => Err(VrError::NotTaken { wrote: new }),
            Err(e @ VrError::Mismatch { .. }) => {
                self.poisoned |= !matches!(e, VrError::Mismatch { restored: true, .. });
                Err(e)
            }
            Err(e) if sent => {
                self.poisoned = true;
                Err(match e {
                    u @ VrError::Unknown(_) => u,
                    e => VrError::Unknown(e.to_string()),
                })
            }
            Err(e) => Err(e),
        };
        let _ = self.log(&match &r {
            Ok(()) => format!("OK {what}"),
            Err(e) => format!("FAILED {what}: {e}"),
        });
        r
    }
}
