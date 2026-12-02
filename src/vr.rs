//! Paged, policy-checked access to the voltage regulators.
//!
//! Safety rules enforced here, for every caller:
//! * The only write a read is allowed to make is a PAGE select (0, 1 or 2),
//!   and the page is put back to 0 afterwards, as RGT.py does.
//! * Data writes are refused unless the policy is `Live`. `DryRun` records
//!   what would be written and touches nothing.
//! * Every live write is read back. On a mismatch the old value is written
//!   back and checked, and the error says whether that worked.
//! * Writes are never retried blindly. A failed write is followed by a read
//!   to learn whether it landed before anything else happens.
//! * Every write attempt is recorded in the journal.

use crate::i2c::{Bus, BusError};
use crate::pmbus::PAGE;
use std::fmt;
use std::thread::sleep;
use std::time::Duration;

const SETTLE: Duration = Duration::from_millis(10);
const MAX_PAGE: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    /// No data writes at all (page selects for reading still happen).
    ReadOnly,
    /// Validate and log, but do not write.
    DryRun,
    /// Write, verify, and restore on mismatch.
    Live,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Written,
    Unchanged,
    DryRun,
    Failed(String),
    RolledBack,
}

#[derive(Debug, Clone)]
pub struct JournalEntry {
    pub addr: u16,
    pub page: u8,
    pub reg: u8,
    pub old: u16,
    pub new: u16,
    pub outcome: Outcome,
}

impl fmt::Display for JournalEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "0x{:02X} page {} reg 0x{:02X}: 0x{:04X} -> 0x{:04X} {:?}",
            self.addr, self.page, self.reg, self.old, self.new, self.outcome
        )
    }
}

#[derive(Debug)]
pub enum VrError {
    Bus(BusError),
    WriteBlocked,
    BadPage(u8),
    /// The value read back differs from what was written.
    VerifyFailed { wrote: u16, read: u16, restored: bool },
    /// The write call failed; `landed` says what a follow-up read found.
    WriteFailed { err: BusError, landed: Option<bool>, restored: bool },
}

impl fmt::Display for VrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            VrError::Bus(e) => write!(f, "{e}"),
            VrError::WriteBlocked => write!(f, "write refused: read-only mode"),
            VrError::BadPage(p) => write!(f, "refusing to select PMBus page {p}"),
            VrError::VerifyFailed { wrote, read, restored } => write!(
                f,
                "verify failed: wrote 0x{wrote:04X}, read back 0x{read:04X}; old value {}",
                if *restored { "restored" } else { "COULD NOT BE RESTORED" }
            ),
            VrError::WriteFailed { err, landed, restored } => write!(
                f,
                "write failed ({err}); value {}; old value {}",
                match landed {
                    Some(true) => "landed anyway",
                    Some(false) => "did not land",
                    None => "state unknown",
                },
                if *restored { "restored" } else { "not restored" }
            ),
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
    pub journal: Vec<JournalEntry>,
    settle: Duration,
}

impl<B: Bus> Vr<B> {
    pub fn new(bus: B, policy: Policy) -> Self {
        Self { bus, policy, journal: Vec::new(), settle: SETTLE }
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

    fn pause(&self) {
        if !self.settle.is_zero() {
            sleep(self.settle);
        }
    }

    fn select_page(&mut self, addr: u16, page: u8) -> Result<(), VrError> {
        if page > MAX_PAGE {
            return Err(VrError::BadPage(page));
        }
        self.bus.write_byte_data(addr, PAGE, page)?;
        self.pause();
        Ok(())
    }

    fn reset_page(&mut self, addr: u16) {
        // Best effort, like RGT.py. A failure here is reported by the next op.
        let _ = self.bus.write_byte_data(addr, PAGE, 0);
        self.pause();
    }

    /// Read a word without touching PAGE. Only for unpaged registers.
    pub fn read_unpaged(&mut self, addr: u16, reg: u8) -> Result<u16, VrError> {
        Ok(self.bus.read_word_data(addr, reg)?)
    }

    /// Read the PAGE register itself. Pure read.
    pub fn read_page_reg(&mut self, addr: u16) -> Result<u8, VrError> {
        Ok(self.bus.read_byte_data(addr, PAGE)?)
    }

    /// Paged word read with one retry on a transient error.
    pub fn read(&mut self, addr: u16, page: u8, reg: u8) -> Result<u16, VrError> {
        let mut last = None;
        for _attempt in 0..2 {
            let r = self.read_once(addr, page, reg);
            match r {
                Ok(v) => return Ok(v),
                Err(VrError::Bus(e)) if e.is_transient() => {
                    last = Some(e);
                    self.pause();
                }
                Err(e) => return Err(e),
            }
        }
        Err(VrError::Bus(last.expect("loop ran")))
    }

    fn read_once(&mut self, addr: u16, page: u8, reg: u8) -> Result<u16, VrError> {
        self.select_page(addr, page)?;
        let r = self.bus.read_word_data(addr, reg);
        self.reset_page(addr);
        Ok(r?)
    }

    /// Write `new` to a paged register under the current policy.
    pub fn write(&mut self, addr: u16, page: u8, reg: u8, new: u16) -> Result<Outcome, VrError> {
        if reg == PAGE {
            return Err(VrError::BadPage(page));
        }
        if self.policy == Policy::ReadOnly {
            return Err(VrError::WriteBlocked);
        }
        let old = self.read(addr, page, reg)?;
        let mut entry = JournalEntry { addr, page, reg, old, new, outcome: Outcome::Unchanged };

        if old == new {
            self.journal.push(entry);
            return Ok(Outcome::Unchanged);
        }
        if self.policy == Policy::DryRun {
            entry.outcome = Outcome::DryRun;
            self.journal.push(entry);
            return Ok(Outcome::DryRun);
        }

        let result = self.live_write(addr, page, reg, old, new);
        entry.outcome = match &result {
            Ok(_) => Outcome::Written,
            Err(e) => Outcome::Failed(e.to_string()),
        };
        self.journal.push(entry);
        result.map(|_| Outcome::Written)
    }

    fn raw_write_verify(&mut self, addr: u16, page: u8, reg: u8, value: u16) -> Result<Result<(), u16>, BusError> {
        // Returns Ok(Ok) if verified, Ok(Err(read)) on mismatch, Err on bus error.
        self.select_page(addr, page).map_err(|e| match e {
            VrError::Bus(b) => b,
            other => BusError::new(crate::i2c::EINVAL, other.to_string()),
        })?;
        let w = self.bus.write_word_data(addr, reg, value);
        self.pause();
        let rb = self.bus.read_word_data(addr, reg);
        self.reset_page(addr);
        w?;
        let rb = rb?;
        Ok(if rb == value { Ok(()) } else { Err(rb) })
    }

    fn restore(&mut self, addr: u16, page: u8, reg: u8, old: u16) -> bool {
        matches!(self.raw_write_verify(addr, page, reg, old), Ok(Ok(())))
    }

    fn live_write(&mut self, addr: u16, page: u8, reg: u8, old: u16, new: u16) -> Result<(), VrError> {
        match self.raw_write_verify(addr, page, reg, new) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(read)) => {
                let restored = self.restore(addr, page, reg, old);
                Err(VrError::VerifyFailed { wrote: new, read, restored })
            }
            Err(err) => {
                // Find out what actually happened before doing anything else.
                let landed = self.read(addr, page, reg).ok().map(|v| v == new);
                let current_is_old = self.read(addr, page, reg).ok() == Some(old);
                let restored = if current_is_old { true } else { self.restore(addr, page, reg, old) };
                Err(VrError::WriteFailed { err, landed, restored })
            }
        }
    }

    /// Undo a write that succeeded earlier (used for transaction rollback).
    pub fn rollback(&mut self, addr: u16, page: u8, reg: u8, old: u16, new: u16) -> bool {
        if self.policy != Policy::Live {
            return true;
        }
        let ok = self.restore(addr, page, reg, old);
        self.journal.push(JournalEntry {
            addr,
            page,
            reg,
            old: new,
            new: old,
            outcome: if ok { Outcome::RolledBack } else { Outcome::Failed("rollback failed".into()) },
        });
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i2c::{SimBus, EIO};

    fn vr(policy: Policy) -> Vr<SimBus> {
        Vr::new(SimBus::rdna3(), policy).without_delays()
    }

    #[test]
    fn read_restores_page_zero() {
        let mut v = vr(Policy::ReadOnly);
        assert_eq!(v.read(0x22, 2, 0x08).unwrap(), 0x22AB);
        assert_eq!(v.read_page_reg(0x22).unwrap(), 0);
        // Only page selects were written.
        assert!(v.bus().writes.iter().all(|&(_, reg, _)| reg == PAGE));
    }

    #[test]
    fn read_only_blocks_writes() {
        let mut v = vr(Policy::ReadOnly);
        assert!(matches!(v.write(0x22, 2, 0x08, 0x2258), Err(VrError::WriteBlocked)));
        assert!(v.bus().writes.iter().all(|&(_, reg, _)| reg == PAGE));
    }

    #[test]
    fn dry_run_does_not_write_data() {
        let mut v = vr(Policy::DryRun);
        assert_eq!(v.write(0x22, 2, 0x08, 0x2258).unwrap(), Outcome::DryRun);
        assert_eq!(v.read(0x22, 2, 0x08).unwrap(), 0x22AB);
        assert!(v.bus().writes.iter().all(|&(_, reg, _)| reg == PAGE));
    }

    #[test]
    fn bad_page_refused() {
        let mut v = vr(Policy::Live);
        assert!(matches!(v.read(0x22, 3, 0x08), Err(VrError::BadPage(3))));
        assert!(matches!(v.write(0x22, 0, PAGE, 1), Err(VrError::BadPage(_))));
    }

    #[test]
    fn live_write_verifies() {
        let mut v = vr(Policy::Live);
        assert_eq!(v.write(0x22, 2, 0x08, 0x2258).unwrap(), Outcome::Written);
        assert_eq!(v.read(0x22, 2, 0x08).unwrap(), 0x2258);
    }

    #[test]
    fn unchanged_value_is_not_written() {
        let mut v = vr(Policy::Live);
        assert_eq!(v.write(0x22, 2, 0x08, 0x22AB).unwrap(), Outcome::Unchanged);
        assert!(v.bus().writes.iter().all(|&(_, reg, _)| reg == PAGE));
    }

    #[test]
    fn stuck_register_reports_verify_failure() {
        let mut v = vr(Policy::Live);
        v.bus_mut().stuck.push((0x22, 2, 0x08));
        match v.write(0x22, 2, 0x08, 0x2258) {
            Err(VrError::VerifyFailed { read, restored, .. }) => {
                assert_eq!(read, 0x22AB);
                assert!(restored);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn rejected_write_is_checked_not_retried() {
        let mut v = vr(Policy::Live);
        v.bus_mut().reject_writes.push((0x22, 2, 0x08));
        match v.write(0x22, 2, 0x08, 0x2258) {
            Err(VrError::WriteFailed { landed, restored, .. }) => {
                assert_eq!(landed, Some(false));
                assert!(restored);
            }
            other => panic!("{other:?}"),
        }
        let data_writes = v.bus().writes.iter().filter(|&&(_, reg, _)| reg != PAGE).count();
        assert_eq!(data_writes, 0);
    }

    #[test]
    fn transient_read_retried_once() {
        let mut v = vr(Policy::ReadOnly);
        v.bus_mut().fail_next = Some((1, EIO));
        assert_eq!(v.read(0x22, 2, 0x08).unwrap(), 0x22AB);
        v.bus_mut().fail_next = Some((4, EIO));
        assert!(v.read(0x22, 2, 0x08).is_err());
    }
}
