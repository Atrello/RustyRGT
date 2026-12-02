//! Board-level operations: detection, validation, snapshots, telemetry and
//! transactional apply with rollback.

use crate::gpu::{GpuType, Rail, Setting};
use crate::i2c::Bus;
use crate::pmbus;
use crate::vr::{Outcome, Policy, Vr, VrError};
use std::collections::BTreeMap;
use std::fmt;

#[derive(Debug)]
pub enum TunerError {
    Vr(VrError),
    UnknownGpu(u16),
    IdMismatch { addr: u16, expected: u8, got: u16 },
    Unsupported(Setting, GpuType),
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
            TunerError::Unsupported(s, g) => write!(f, "{} is not available on {g}", s.label()),
            TunerError::ApplyFailed { setting, cause, rolled_back } => write!(
                f,
                "applying {} failed: {cause}. Earlier changes {}",
                setting.label(),
                if *rolled_back { "were rolled back" } else { "could NOT all be rolled back" }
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
}

impl<B: Bus> Tuner<B> {
    /// Detect the board type from VR1's IC_DEVICE_ID and check every
    /// controller's ID. Nothing is written except page selects.
    pub fn connect(mut vr: Vr<B>) -> Result<Self, TunerError> {
        // Probe before poke: a pure read of every controller's PAGE register
        // first, so a dead or refusing bus is found before even a page select.
        for addr in [crate::gpu::VR1, crate::gpu::VR2] {
            vr.read_page_reg(addr)?;
        }
        let id = vr.read(crate::gpu::VR1, 0, pmbus::IC_DEVICE_ID)?;
        let gpu = GpuType::from_vr1_id(id).ok_or(TunerError::UnknownGpu(id))?;
        let mut t = Tuner { vr, gpu };
        t.validate()?;
        Ok(t)
    }

    pub fn validate(&mut self) -> Result<(), TunerError> {
        for &(addr, expected) in self.gpu.expected_ids() {
            let got = self.vr.read(addr, 0, pmbus::IC_DEVICE_ID)?;
            if !pmbus::id_has_byte(got, expected) {
                return Err(TunerError::IdMismatch { addr, expected, got });
            }
        }
        Ok(())
    }

    pub fn read_setting(&mut self, s: Setting) -> Result<u16, TunerError> {
        let l = s.location(self.gpu).ok_or(TunerError::Unsupported(s, self.gpu))?;
        Ok(self.vr.read(l.addr, l.page, l.reg)?)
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

    /// Apply changes as one transaction. The board is re-validated first.
    /// Each register is read live, only the setting's field bits change, and
    /// the write is verified. If any step fails, every write already made in
    /// this call is undone in reverse order.
    pub fn apply(&mut self, changes: &[Change]) -> Result<Vec<Applied>, TunerError> {
        self.validate()?;
        for c in changes {
            if c.setting.location(self.gpu).is_none() {
                return Err(TunerError::Unsupported(c.setting, self.gpu));
            }
        }
        let mut done: Vec<Applied> = Vec::new();
        for c in changes {
            let l = c.setting.location(self.gpu).expect("checked above");
            let step = (|| -> Result<Applied, VrError> {
                let old_reg = self.vr.read(l.addr, l.page, l.reg)?;
                let mask = c.setting.field_mask();
                let new_reg = (old_reg & !mask) | (c.field & mask);
                let outcome = self.vr.write(l.addr, l.page, l.reg, new_reg)?;
                Ok(Applied { setting: c.setting, old_reg, new_reg, outcome })
            })();
            match step {
                Ok(a) => done.push(a),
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
        for a in done.iter().rev() {
            if a.outcome != Outcome::Written {
                continue;
            }
            let l = a.setting.location(self.gpu).expect("applied earlier");
            all_ok &= self.vr.rollback(l.addr, l.page, l.reg, a.old_reg, a.new_reg);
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
    use crate::i2c::SimBus;

    fn tuner(bus: SimBus, policy: Policy) -> Tuner<SimBus> {
        Tuner::connect(Vr::new(bus, policy).without_delays()).unwrap()
    }

    #[test]
    fn detects_rdna3_and_rdna4() {
        assert_eq!(tuner(SimBus::rdna3(), Policy::ReadOnly).gpu, GpuType::Rdna3);
        let mut b4 = SimBus::rdna4();
        for p in 0..3 {
            b4.regs.insert((0x22, p, 0x9A), 0x0068);
            b4.regs.insert((0x24, p, 0x9A), 0x0068);
        }
        assert_eq!(tuner(b4, Policy::ReadOnly).gpu, GpuType::Rdna4);
    }

    #[test]
    fn refuses_unknown_board() {
        let mut b = SimBus::rdna3();
        b.regs.insert((0x22, 0, 0x9A), 0x1234);
        assert!(matches!(
            Tuner::connect(Vr::new(b, Policy::ReadOnly).without_delays()),
            Err(TunerError::UnknownGpu(0x1234))
        ));
    }

    #[test]
    fn refuses_id_mismatch() {
        let mut b = SimBus::rdna3();
        b.regs.insert((0x26, 0, 0x9A), 0x0099);
        assert!(matches!(
            Tuner::connect(Vr::new(b, Policy::ReadOnly).without_delays()),
            Err(TunerError::IdMismatch { addr: 0x26, .. })
        ));
    }

    #[test]
    fn snapshot_and_telemetry() {
        let mut t = tuner(SimBus::rdna3(), Policy::ReadOnly);
        let snap = t.snapshot().unwrap();
        assert_eq!(snap.len(), 10);
        assert_eq!(snap[&Setting::new(Rail::Gfx, Kind::IGain)], 0x22AB);
        let tel = t.telemetry(Rail::Gfx).unwrap();
        assert_eq!(tel.millivolts, 695.0);
        assert_eq!(tel.milliamps, 1000.0);
    }

    #[test]
    fn apply_preserves_upper_bits() {
        let mut t = tuner(SimBus::rdna3(), Policy::Live);
        let s = Setting::new(Rail::Gfx, Kind::IGain);
        // Field value with junk upper bits must not leak into the register.
        let r = t.apply(&[Change { setting: s, field: 0xF800 | 600 }]).unwrap();
        assert_eq!(r[0].new_reg, 0x2258);
        assert_eq!(t.read_setting(s).unwrap(), 0x2258);
    }

    #[test]
    fn apply_rolls_back_on_failure() {
        let mut bus = SimBus::rdna3();
        bus.stuck.push((0x24, 2, 0x08)); // SoC IGain refuses to change
        let mut t = tuner(bus, Policy::Live);
        let gfx = Setting::new(Rail::Gfx, Kind::IGain);
        let soc = Setting::new(Rail::Soc, Kind::IGain);
        let err = t
            .apply(&[Change { setting: gfx, field: 600 }, Change { setting: soc, field: 400 }])
            .unwrap_err();
        assert!(matches!(err, TunerError::ApplyFailed { rolled_back: true, .. }), "{err}");
        assert_eq!(t.read_setting(gfx).unwrap(), 0x22AB, "GFX change rolled back");
        assert_eq!(t.read_setting(soc).unwrap(), 0x4201);
    }

    #[test]
    fn dry_run_changes_nothing() {
        let mut t = tuner(SimBus::rdna3(), Policy::DryRun);
        let before = t.snapshot().unwrap();
        let r = t
            .apply(&[Change { setting: Setting::new(Rail::Gfx, Kind::Vid), field: pmbus::vid_mv_to_field(-50) }])
            .unwrap();
        assert_eq!(r[0].outcome, Outcome::DryRun);
        assert_eq!(t.snapshot().unwrap(), before);
    }

    #[test]
    fn unsupported_setting_rejected_before_any_write() {
        let mut t = tuner(SimBus::rdna3(), Policy::Live);
        let ll = Setting::new(Rail::Gfx, Kind::LlGain);
        assert!(matches!(t.apply(&[Change { setting: ll, field: 10 }]), Err(TunerError::Unsupported(..))));
        assert!(t.vr.bus().writes.iter().all(|&(_, reg, _)| reg == 0));
    }
}
