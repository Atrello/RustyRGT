//! Board-level operations: detection, validation, snapshots, telemetry and
//! transactional apply with rollback.

use crate::gpu::{GpuType, Rail, Setting};
use crate::i2c::Bus;
use crate::pmbus;
use crate::gpu;
use crate::vr::{Outcome, Policy, Vr, VrError};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug)]
pub enum TunerError {
    Vr(VrError),
    UnknownGpu(u16),
    IdMismatch { addr: u16, expected: u8, got: u16 },
    Unsupported(Setting, GpuType),
    Refused(String),
    /// Apply stopped part way. `rolled_back` says whether every earlier write
    /// in the same apply was undone.
    ApplyFailed { setting: Setting, cause: VrError, rolled_back: bool },
}

impl fmt::Display for TunerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TunerError::Vr(e) => write!(f, "{e}"),
            TunerError::UnknownGpu(w) => write!(f, "unrecognised controller ID 0x{w:04X} at 0x22"),
            TunerError::IdMismatch { addr, expected, got } => {
                write!(f, "controller 0x{addr:02X}: expected ID byte 0x{expected:02X}, read 0x{got:04X}")
            }
            TunerError::Refused(s) => write!(f, "refused: {s}"),
            TunerError::Unsupported(s, g) => write!(f, "{} is not available on {g}", s.label()),
            TunerError::ApplyFailed { setting, cause, rolled_back } => write!(
                f,
                "applying {} failed: {cause}. Earlier changes {}",
                setting.label(),
                if *rolled_back { "were rolled back" } else { "could NOT all be rolled back; power the PC off fully" }
            ),
        }
    }
}

impl std::error::Error for TunerError {}

impl From<VrError> for TunerError {
    fn from(e: VrError) -> Self {
        TunerError::Vr(e)
    }
}

/// Raw register values for every setting on the board.
pub type Snapshot = BTreeMap<Setting, u16>;

#[derive(Debug, Clone, Copy)]
pub struct Telemetry {
    pub vout_raw: u16,
    pub iout_raw: u16,
    pub direct: bool,
    pub millivolts: f64,
    pub milliamps: f64,
}

impl Telemetry {
    pub fn watts(&self) -> f64 {
        self.millivolts * self.milliamps / 1_000_000.0
    }
}

/// A requested change: the new *field* value. Other bits are preserved.
#[derive(Debug, Clone, Copy)]
pub struct Change {
    pub setting: Setting,
    pub field: u16,
}

#[derive(Debug, Clone)]
pub struct Applied {
    pub setting: Setting,
    pub old_reg: u16,
    pub new_reg: u16,
    pub outcome: Outcome,
}

pub struct Tuner<B: Bus> {
    pub vr: Vr<B>,
    pub gpu: GpuType,
    /// This card's saved stock values, if any. Used for warnings and restore.
    pub stock: Option<Snapshot>,
    /// Controllers found on a page other than 0 at connect (now reset).
    pub pages_fixed: Vec<(u16, u8)>,
}

impl<B: Bus> Tuner<B> {
    /// Identify every controller with pure reads before anything is written.
    /// Only then is a PAGE left over from a killed run put back to 0.
    pub fn connect(mut vr: Vr<B>) -> Result<Self, TunerError> {
        vr.read_page_reg(gpu::VR1)?;
        let id = vr.read_unpaged(gpu::VR1, pmbus::IC_DEVICE_ID)?;
        let gpu = GpuType::from_vr1_id(id).ok_or(TunerError::UnknownGpu(id))?;
        let mut t = Tuner { vr, gpu, stock: None, pages_fixed: Vec::new() };
        t.validate()?;
        for &(addr, _) in gpu.expected_ids() {
            let page = t.vr.read_page_reg(addr)?;
            if page != 0 {
                t.vr.reset_page(addr)?;
                t.pages_fixed.push((addr, page));
            }
        }
        Ok(t)
    }

    /// Check every controller's ID with pure reads. Live mode needs the exact
    /// words seen on the tested card.
    pub fn validate(&mut self) -> Result<(), TunerError> {
        for &(addr, expected) in self.gpu.expected_ids() {
            let got = self.vr.read_unpaged(addr, pmbus::IC_DEVICE_ID)?;
            if !pmbus::id_has_byte(got, expected) {
                return Err(TunerError::IdMismatch { addr, expected, got });
            }
            if self.vr.policy() == Policy::Live
                && !self.gpu.exact_ids().is_some_and(|ids| ids.contains(&(addr, got)))
            {
                return Err(TunerError::Refused(format!("writing to controller 0x{addr:02X} ID 0x{got:04X} is untested")));
            }
        }
        Ok(())
    }

    pub fn read_setting(&mut self, s: Setting) -> Result<u16, TunerError> {
        let l = s.location(self.gpu).ok_or(TunerError::Unsupported(s, self.gpu))?;
        Ok(self.vr.read_stable(l)?)
    }

    pub fn snapshot(&mut self) -> Result<Snapshot, TunerError> {
        let mut out = Snapshot::new();
        for s in self.gpu.settings() {
            out.insert(s, self.read_setting(s)?);
        }
        Ok(out)
    }

    pub fn telemetry(&mut self, rail: Rail) -> Result<Telemetry, TunerError> {
        let (addr, page) = rail.telemetry(self.gpu).ok_or(TunerError::Unsupported(
            Setting::new(rail, crate::gpu::Kind::Vid),
            self.gpu,
        ))?;
        let vout_raw = self.vr.read(addr, page, pmbus::READ_VOUT)?;
        let iout_raw = self.vr.read(addr, page, pmbus::READ_IOUT)?;
        // RGT.py assumes direct mode if the config read fails.
        let direct = self
            .vr
            .read(addr, page, pmbus::MFR_VR_CONFIG2)
            .map(|c| c & (1 << pmbus::VOUT_MODE_BIT) != 0)
            .unwrap_or(true);
        Ok(Telemetry {
            vout_raw,
            iout_raw,
            direct,
            millivolts: pmbus::decode_vout_mv(vout_raw, direct),
            milliamps: pmbus::decode_linear11(iout_raw) * 1000.0,
        })
    }

    /// Apply changes as one transaction: revalidate the board and every value,
    /// write each once and verify, undo in reverse order on failure. If the
    /// connection was closed by an unknown state, nothing more is sent.
    pub fn apply(&mut self, changes: &[Change]) -> Result<Vec<Applied>, TunerError> {
        self.validate()?;
        for (i, c) in changes.iter().enumerate() {
            if c.setting.location(self.gpu).is_none() {
                return Err(TunerError::Unsupported(c.setting, self.gpu));
            }
            if changes[..i].iter().any(|d| d.setting == c.setting) {
                return Err(TunerError::Refused(format!("{} given twice", c.setting.label())));
            }
            let mask = c.setting.field_mask();
            if c.field & !mask != 0 {
                return Err(TunerError::Refused(format!("{}: 0x{:04X} does not fit the field", c.setting.label(), c.field)));
            }
            gpu::check_field(c.setting, c.field).map_err(TunerError::Refused)?;
        }
        let mut done: Vec<Applied> = Vec::new();
        for c in changes {
            match self.vr.write_setting(self.gpu, c.setting, c.field, false) {
                Ok((old_reg, new_reg, outcome)) => done.push(Applied { setting: c.setting, old_reg, new_reg, outcome }),
                Err(cause) => {
                    let rolled_back = self.rollback(&done);
                    return Err(TunerError::ApplyFailed { setting: c.setting, cause, rolled_back });
                }
            }
        }
        Ok(done)
    }

    fn rollback(&mut self, done: &[Applied]) -> bool {
        let mut all_ok = true;
        for a in done.iter().rev().filter(|a| a.outcome == Outcome::Written) {
            // Once poisoned this fails without touching the bus.
            all_ok &= self.vr.write_setting(self.gpu, a.setting, a.old_reg & a.setting.field_mask(), true).is_ok();
        }
        all_ok
    }

    pub fn policy(&self) -> Policy {
        self.vr.policy()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::Kind;
    use crate::i2c::{SimBus, EIO};
    use crate::stop;
    use std::sync::Mutex;

    // The stop flag is global, so tests that use it must not overlap others.
    static SERIAL: Mutex<()> = Mutex::new(());
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        stop::set_for_test(false);
        g
    }

    fn open(bus: SimBus, policy: Policy) -> Result<Tuner<SimBus>, TunerError> {
        Tuner::connect(Vr::new(bus, policy).without_delays())
    }
    fn live() -> Tuner<SimBus> {
        let mut t = open(SimBus::rdna3(), Policy::Live).unwrap();
        t.stock = Some(t.snapshot().unwrap());
        t
    }
    fn ch(r: Rail, k: Kind, field: u16) -> Change {
        Change { setting: Setting::new(r, k), field }
    }
    fn data(t: &Tuner<SimBus>) -> Vec<(u16, u8, u16)> {
        t.vr.bus().writes.iter().copied().filter(|w| w.1 != 0).collect()
    }
    const ALLOWED: [u8; 5] = [0x23, 0x08, 0x18, 0x06, 0x16];
    fn pages_zero(t: &Tuner<SimBus>) -> bool {
        t.vr.bus().page.values().all(|&p| p == 0)
    }
    fn unknown(e: &TunerError) -> bool {
        matches!(e, TunerError::ApplyFailed { cause: VrError::Unknown(_), .. })
    }

    #[test]
    fn detection_and_refusals() {
        let _g = serial();
        assert_eq!(open(SimBus::rdna3(), Policy::ReadOnly).unwrap().gpu, GpuType::Rdna3);
        assert_eq!(open(SimBus::rdna4(), Policy::ReadOnly).unwrap().gpu, GpuType::Rdna4);
        assert!(matches!(open(SimBus::rdna4(), Policy::Live), Err(TunerError::Refused(_))));
        let mut b = SimBus::rdna3();
        b.regs.insert((0x26, 0, 0x9A), 0x5603);
        assert!(open(b.clone(), Policy::ReadOnly).is_ok());
        assert!(matches!(open(b, Policy::Live), Err(TunerError::Refused(_))), "exact ID for writing");
        let mut b = SimBus::rdna3();
        b.regs.insert((0x22, 0, 0x9A), 0x1234);
        assert!(matches!(open(b, Policy::ReadOnly), Err(TunerError::UnknownGpu(0x1234))));
    }

    #[test]
    fn nothing_written_before_identification() {
        let _g = serial();
        assert!(open(SimBus::rdna3(), Policy::ReadOnly).unwrap().vr.bus().writes.is_empty());
    }

    #[test]
    fn leftover_page_is_found_and_reset() {
        let _g = serial();
        let mut b = SimBus::rdna3();
        b.page.insert(0x24, 2);
        let t = open(b, Policy::ReadOnly).unwrap();
        assert_eq!(t.pages_fixed, vec![(0x24, 2)]);
        assert!(pages_zero(&t));
    }

    #[test]
    fn read_only_and_dry_run_send_no_data() {
        let _g = serial();
        for p in [Policy::ReadOnly, Policy::DryRun] {
            let mut t = open(SimBus::rdna3(), p).unwrap();
            t.snapshot().unwrap();
            t.telemetry(Rail::Gfx).unwrap();
            let _ = t.apply(&[ch(Rail::Gfx, Kind::Vid, pmbus::vid_mv_to_field(-50))]);
            assert!(data(&t).is_empty());
            assert!(pages_zero(&t));
        }
    }

    #[test]
    fn values_that_do_not_fit_are_refused_not_masked() {
        let _g = serial();
        let mut t = live();
        for bad in [ch(Rail::Gfx, Kind::IGain, 0xF800 | 600), ch(Rail::Gfx, Kind::IGain, 0), ch(Rail::Gfx, Kind::Vid, 0x400),
            ch(Rail::Gfx, Kind::Vid, pmbus::vid_mv_to_field(405))] {
            assert!(matches!(t.apply(&[bad]), Err(TunerError::Refused(_))));
        }
        assert!(matches!(t.apply(&[ch(Rail::Gfx, Kind::LlGain, 10)]), Err(TunerError::Unsupported(..))));
        assert!(data(&t).is_empty());
    }

    #[test]
    fn every_legal_value_is_written_exactly_once_and_exactly() {
        let _g = serial();
        for s in GpuType::Rdna3.settings() {
            let l = s.location(GpuType::Rdna3).unwrap();
            for field in 0..=s.field_mask() {
                if gpu::check_field(s, field).is_err() {
                    continue;
                }
                let mut b = SimBus::rdna3();
                // Other bits set on purpose: they must survive.
                let before = (b.regs[&(l.addr, l.page, l.reg)] & s.field_mask()) | (0x5555 & !s.field_mask());
                b.regs.insert((l.addr, l.page, l.reg), before);
                let want = (before & !s.field_mask()) | field;
                let regs = b.regs.clone();
                let mut t = open(b, Policy::Live).unwrap();
                t.apply(&[Change { setting: s, field }]).unwrap();
                let expect = if want == before { vec![] } else { vec![(l.addr, l.reg, want)] };
                assert_eq!(data(&t), expect, "{} {field}", s.label());
                let mut after = regs;
                after.insert((l.addr, l.page, l.reg), want);
                assert_eq!(t.vr.bus().regs, after, "nothing else changed");
                assert!(pages_zero(&t) && ALLOWED.contains(&l.reg));
            }
        }
    }

    #[test]
    fn dry_run_reports_and_sends_nothing() {
        let _g = serial();
        let mut t = open(SimBus::rdna3(), Policy::DryRun).unwrap();
        let r = t.apply(&[ch(Rail::Gfx, Kind::IGain, 1)]).unwrap();
        assert_eq!((r[0].outcome, r[0].new_reg), (Outcome::DryRun, 0x2001));
        assert!(data(&t).is_empty());
    }

    #[test]
    fn stuck_page_never_writes_data() {
        let _g = serial();
        let mut t = live();
        t.vr.bus_mut().stuck_page = true;
        assert!(t.apply(&[ch(Rail::Ddci, Kind::IGain, 620)]).is_err());
        assert!(data(&t).is_empty());
    }

    #[test]
    fn page_race_at_every_point_never_reports_success() {
        let _g = serial();
        let (mut hit, mut wrong) = (0, 0);
        for n in 0..60 {
            let mut t = live();
            t.vr.bus_mut().race = Some(n);
            let r = t.apply(&[ch(Rail::Gfx, Kind::IGain, 680)]); // one step
            let raced = t.vr.bus().race.is_none();
            let landed = t.vr.bus().regs[&(0x22, 2, 0x08)] == 0x2000 | 680;
            if r.is_ok() {
                assert!(landed, "n={n}: success without the write landing");
            }
            if raced {
                hit += 1;
            }
            if t.vr.bus().regs.contains_key(&(0x22, 0, 0x08)) {
                wrong += 1;
                assert!(unknown(&r.unwrap_err()), "n={n}");
                assert!(t.vr.poisoned());
            }
            assert!(pages_zero(&t));
        }
        assert!(hit > 5, "race never exercised");
        // Exactly the gap documented in vr.rs: between last check and write.
        assert_eq!(wrong, 1);
    }

    #[test]
    fn unreliable_reads_never_lead_to_a_write() {
        let _g = serial();
        for f in [|b: &mut SimBus| b.all_ones = true, |b: &mut SimBus| b.noisy = true] {
            let mut t = live();
            f(t.vr.bus_mut());
            assert!(t.apply(&[ch(Rail::Gfx, Kind::IGain, 680)]).is_err());
            assert!(data(&t).is_empty());
        }
    }

    #[test]
    fn dying_bus_gets_no_blind_restore() {
        let _g = serial();
        let mut t = live();
        t.vr.bus_mut().die_after_write = true;
        let e = t.apply(&[ch(Rail::Gfx, Kind::IGain, 680)]).unwrap_err();
        assert!(unknown(&e), "{e}");
        assert_eq!(data(&t).len(), 1, "only the original write");
        let n = t.vr.bus().writes.len();
        assert!(matches!(t.vr.read(0x22, 0, 0x8B), Err(VrError::Poisoned)));
        assert!(t.apply(&[ch(Rail::Gfx, Kind::IGain, 683)]).is_err());
        assert_eq!(t.vr.bus().writes.len(), n, "poisoned means silent");
    }

    #[test]
    fn transfer_failure_at_every_point_is_contained() {
        let _g = serial();
        for n in 0..80 {
            let mut t = live();
            // Let n transfers pass, then fail one.
            t.vr.bus_mut().fail_after = Some((n, EIO));
            let r = t.apply(&[ch(Rail::Gfx, Kind::IGain, 680)]);
            let v = t.vr.bus().regs[&(0x22, 2, 0x08)];
            if r.is_ok() {
                assert_eq!(v, 0x2000 | 680, "n={n}");
            }
            assert!(v == 0x22AB || v == 0x2000 | 680, "n={n}: 0x{v:04X}");
            assert!(data(&t).len() <= 1, "n={n}");
        }
    }

    #[test]
    fn corrupted_write_restored_once() {
        let _g = serial();
        let mut t = live();
        t.vr.bus_mut().corrupt = Some((1, 0x1111));
        let e = t.apply(&[ch(Rail::Gfx, Kind::IGain, 680)]).unwrap_err();
        assert!(matches!(e, TunerError::ApplyFailed { cause: VrError::Mismatch { restored: true, .. }, .. }), "{e}");
        assert_eq!(t.vr.bus().regs[&(0x22, 2, 0x08)], 0x22AB);
        let mut t = live();
        t.vr.bus_mut().corrupt = Some((9, 0x1111));
        t.apply(&[ch(Rail::Gfx, Kind::IGain, 680)]).unwrap_err();
        assert!(t.vr.poisoned());
        assert_eq!(data(&t).len(), 2);
    }

    #[test]
    fn rejected_setting_rolls_back_earlier_ones() {
        let _g = serial();
        let mut t = live();
        t.vr.bus_mut().stuck.push((0x24, 2, 0x08));
        let e = t.apply(&[ch(Rail::Gfx, Kind::IGain, 620), ch(Rail::Soc, Kind::IGain, 500)]).unwrap_err();
        assert!(matches!(e, TunerError::ApplyFailed { rolled_back: true, cause: VrError::NotTaken { .. }, .. }), "{e}");
        assert_eq!(t.vr.bus().regs[&(0x22, 2, 0x08)], 0x22AB);
        assert!(pages_zero(&t));
    }

    #[test]
    fn ctrl_c_mid_apply_undoes_everything() {
        let _g = serial();
        for n in 1..3 {
            let mut t = live();
            t.vr.bus_mut().stop_after = Some(n);
            let r = t.apply(&[ch(Rail::Gfx, Kind::IGain, 620), ch(Rail::Gfx, Kind::Vid, pmbus::vid_mv_to_field(-80))]);
            stop::set_for_test(false);
            assert!(pages_zero(&t), "n={n}");
            // After write 1 the second is refused and undone; after write 2 all is done.
            assert_eq!(r.is_err(), n == 1);
            if r.is_err() {
                assert_eq!(t.vr.bus().regs[&(0x22, 2, 0x08)], 0x22AB, "n={n}");
                assert_eq!(t.vr.bus().regs[&(0x22, 0, 0x23)], 0, "n={n}");
            }
        }
    }

    #[test]
    fn journal_failure_blocks_the_write() {
        let _g = serial();
        let f = std::fs::OpenOptions::new().write(true).open("/dev/full").unwrap();
        let mut t = live();
        let vr = Vr::new(t.vr.bus().clone(), Policy::Live).without_delays().with_journal(f);
        let stock = t.stock.take();
        let mut t = Tuner::connect(vr).unwrap();
        t.stock = stock;
        assert!(t.apply(&[ch(Rail::Gfx, Kind::IGain, 680)]).is_err());
        assert!(data(&t).is_empty());
    }

    #[test]
    fn bad_pages_and_addresses_refused() {
        let _g = serial();
        let mut t = live();
        assert!(t.vr.read(0x22, 3, 0x8B).is_err());
        assert!(t.vr.read(0x50, 0, 0x8B).is_err());
    }
}
