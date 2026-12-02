//! Register maps for RDNA3 and RDNA4 boards, and the limits RGT enforces.
//! Addresses, pages and registers come from RGT.py 1.2.8-alpha.

use crate::pmbus::{self, CGO1, CGO2, LL1, LL2, VID_OFFSET};
use std::fmt;

pub const VR1: u16 = 0x22;
pub const VR2: u16 = 0x24;
pub const VR3: u16 = 0x26;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuType {
    Rdna3,
    Rdna4,
}

impl fmt::Display for GpuType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            GpuType::Rdna3 => "RDNA3",
            GpuType::Rdna4 => "RDNA4",
        })
    }
}

impl GpuType {
    /// ID byte expected in IC_DEVICE_ID (0x9A) of VR1, used for detection.
    pub fn from_vr1_id(word: u16) -> Option<GpuType> {
        if pmbus::id_has_byte(word, 0x57) {
            Some(GpuType::Rdna3)
        } else if pmbus::id_has_byte(word, 0x68) {
            Some(GpuType::Rdna4)
        } else {
            None
        }
    }

    /// (address, expected ID byte) for every controller on the board.
    pub fn expected_ids(self) -> &'static [(u16, u8)] {
        match self {
            GpuType::Rdna3 => &[(VR1, 0x57), (VR2, 0x56), (VR3, 0x56)],
            GpuType::Rdna4 => &[(VR1, 0x68), (VR2, 0x68)],
        }
    }

    pub fn settings(self) -> Vec<Setting> {
        Setting::ALL.iter().copied().filter(|s| s.location(self).is_some()).collect()
    }

    pub fn rails(self) -> &'static [Rail] {
        match self {
            GpuType::Rdna3 => &[Rail::Gfx, Rail::Soc, Rail::Usr, Rail::Mem, Rail::Ddci],
            GpuType::Rdna4 => &[Rail::Gfx, Rail::Soc, Rail::Mem, Rail::Ddci],
        }
    }
}

/// A physical register: controller address, PMBus page, register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Loc {
    pub addr: u16,
    pub page: u8,
    pub reg: u8,
}

const fn loc(addr: u16, page: u8, reg: u8) -> Loc {
    Loc { addr, page, reg }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Rail {
    Gfx,
    Soc,
    Usr,
    Mem,
    Ddci,
}

impl Rail {
    pub fn name(self) -> &'static str {
        match self {
            Rail::Gfx => "Core",
            Rail::Soc => "SoC",
            Rail::Usr => "USR",
            Rail::Mem => "Mem",
            Rail::Ddci => "DDCI",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Rail::Gfx => "gfx",
            Rail::Soc => "soc",
            Rail::Usr => "usr",
            Rail::Mem => "vram",
            Rail::Ddci => "ddci",
        }
    }

    pub fn parse(s: &str) -> Option<Rail> {
        match s.to_ascii_lowercase().as_str() {
            "gfx" | "core" => Some(Rail::Gfx),
            "soc" => Some(Rail::Soc),
            "usr" => Some(Rail::Usr),
            "mem" | "vram" => Some(Rail::Mem),
            "ddci" => Some(Rail::Ddci),
            _ => None,
        }
    }

    /// (address, page) whose READ_VOUT/READ_IOUT report this rail.
    pub fn telemetry(self, gpu: GpuType) -> Option<(u16, u8)> {
        use GpuType::*;
        use Rail::*;
        match (gpu, self) {
            (_, Gfx) => Some((VR1, 0)),
            (_, Soc) => Some((VR2, 0)),
            (Rdna3, Usr) => Some((VR2, 1)),
            (Rdna3, Mem) => Some((VR3, 0)),
            (Rdna3, Ddci) => Some((VR3, 1)),
            (Rdna4, Mem) => Some((VR2, 1)),
            (Rdna4, Ddci) => Some((VR1, 1)),
            (Rdna4, Usr) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Voltage offset in mV (9-bit field, 5 mV steps).
    Vid,
    /// Current gain (11-bit field of the CGO register).
    IGain,
    /// Load-line gain (8-bit field), RDNA4 only.
    LlGain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Setting {
    pub rail: Rail,
    pub kind_id: u8,
}

impl Setting {
    pub const fn new(rail: Rail, kind: Kind) -> Self {
        let kind_id = match kind {
            Kind::Vid => 0,
            Kind::IGain => 1,
            Kind::LlGain => 2,
        };
        Setting { rail, kind_id }
    }

    pub fn kind(self) -> Kind {
        match self.kind_id {
            0 => Kind::Vid,
            1 => Kind::IGain,
            _ => Kind::LlGain,
        }
    }

    pub const ALL: [Setting; 14] = [
        Setting::new(Rail::Gfx, Kind::Vid),
        Setting::new(Rail::Soc, Kind::Vid),
        Setting::new(Rail::Usr, Kind::Vid),
        Setting::new(Rail::Mem, Kind::Vid),
        Setting::new(Rail::Ddci, Kind::Vid),
        Setting::new(Rail::Gfx, Kind::IGain),
        Setting::new(Rail::Soc, Kind::IGain),
        Setting::new(Rail::Usr, Kind::IGain),
        Setting::new(Rail::Mem, Kind::IGain),
        Setting::new(Rail::Ddci, Kind::IGain),
        Setting::new(Rail::Gfx, Kind::LlGain),
        Setting::new(Rail::Soc, Kind::LlGain),
        Setting::new(Rail::Mem, Kind::LlGain),
        Setting::new(Rail::Ddci, Kind::LlGain),
    ];

    /// The key RGT.py uses in profile and backup JSON files.
    pub fn json_key(self) -> &'static str {
        use Kind::*;
        use Rail::*;
        match (self.rail, self.kind()) {
            (Gfx, Vid) => "GFX_VID",
            (Soc, Vid) => "SoC_VID",
            (Usr, Vid) => "USR_VID",
            (Mem, Vid) => "VRAM_VID",
            (Ddci, Vid) => "DDCI_VID",
            (Gfx, IGain) => "GFX_CGO",
            (Soc, IGain) => "SoC_CGO",
            (Usr, IGain) => "USR_CGO",
            (Mem, IGain) => "VRAM_CGO",
            (Ddci, IGain) => "DDCI_CGO",
            (Gfx, LlGain) => "GFX_LLGAIN",
            (Soc, LlGain) => "SoC_LLGAIN",
            (Mem, LlGain) => "VRAM_LLGAIN",
            (Ddci, LlGain) => "DDCI_LLGAIN",
            (Usr, LlGain) => "USR_LLGAIN",
        }
    }

    pub fn from_json_key(k: &str) -> Option<Setting> {
        Setting::ALL.iter().copied().find(|s| s.json_key() == k)
    }

    /// Where this setting lives on the given board, or None if unsupported.
    pub fn location(self, gpu: GpuType) -> Option<Loc> {
        use GpuType::*;
        use Kind::*;
        use Rail::*;
        Some(match (gpu, self.rail, self.kind()) {
            (_, Gfx, Vid) => loc(VR1, 0, VID_OFFSET),
            (_, Soc, Vid) => loc(VR2, 0, VID_OFFSET),
            (_, Gfx, IGain) => loc(VR1, 2, CGO1),
            (_, Soc, IGain) => loc(VR2, 2, CGO1),

            (Rdna3, Usr, Vid) => loc(VR2, 1, VID_OFFSET),
            (Rdna3, Mem, Vid) => loc(VR3, 0, VID_OFFSET),
            (Rdna3, Ddci, Vid) => loc(VR3, 1, VID_OFFSET),
            (Rdna3, Usr, IGain) => loc(VR2, 2, CGO2),
            (Rdna3, Mem, IGain) => loc(VR3, 2, CGO1),
            (Rdna3, Ddci, IGain) => loc(VR3, 2, CGO2),
            (Rdna3, _, LlGain) => return None,

            (Rdna4, Mem, Vid) => loc(VR2, 1, VID_OFFSET),
            (Rdna4, Ddci, Vid) => loc(VR1, 1, VID_OFFSET),
            (Rdna4, Mem, IGain) => loc(VR2, 2, CGO2),
            (Rdna4, Ddci, IGain) => loc(VR1, 2, CGO2),
            (Rdna4, Gfx, LlGain) => loc(VR1, 2, LL1),
            (Rdna4, Soc, LlGain) => loc(VR2, 2, LL1),
            (Rdna4, Mem, LlGain) => loc(VR2, 2, LL2),
            (Rdna4, Ddci, LlGain) => loc(VR1, 2, LL2),
            (Rdna4, Usr, _) => return None,
        })
    }

    /// Mask of the bits RGT is allowed to change in this register. Every
    /// other bit is preserved from the live register value.
    pub fn field_mask(self) -> u16 {
        match self.kind() {
            Kind::Vid => pmbus::VID_MASK,
            Kind::IGain => pmbus::IGAIN_MASK,
            Kind::LlGain => pmbus::LL_MASK,
        }
    }

    pub fn label(self) -> String {
        let k = match self.kind() {
            Kind::Vid => "voltage offset",
            Kind::IGain => "IGain",
            Kind::LlGain => "load-line gain",
        };
        format!("{} {}", self.rail.name(), k)
    }

    /// Human readable value of a field.
    pub fn describe(self, field: u16) -> String {
        match self.kind() {
            Kind::Vid => format!("{:+} mV", pmbus::vid_field_to_mv(field)),
            Kind::IGain => format!("{}", field & pmbus::IGAIN_MASK),
            Kind::LlGain => format!("{:.3}% ({})", pmbus::ll_int_to_percent(field), field & pmbus::LL_MASK),
        }
    }
}

/// Hard limits. A value outside them is refused, never clamped.
pub fn vid_limits(rail: Rail) -> (i32, i32) {
    match rail {
        Rail::Gfx => (-80, 400),
        Rail::Mem => (-150, 145),
        Rail::Soc | Rail::Ddci | Rail::Usr => (-100, 100),
    }
}

pub const IGAIN_MIN: u16 = 1;
pub const IGAIN_MAX: u16 = 2047;
pub const LL_MIN: u16 = 0;
pub const LL_MAX: u16 = 255;

/// A value that is legal but deserves an explicit confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caution(pub String);

/// Validate a user value (mV for VID, raw field for gains) and return the
/// register field plus any cautions the user must accept.
pub fn validate(setting: Setting, value: i64) -> Result<(u16, Vec<Caution>), String> {
    let mut cautions = Vec::new();
    match setting.kind() {
        Kind::Vid => {
            let (lo, hi) = vid_limits(setting.rail);
            if value < lo as i64 || value > hi as i64 {
                return Err(format!("{}: {value} mV is outside {lo}..{hi} mV", setting.label()));
            }
            if value % 5 != 0 {
                return Err(format!("{}: {value} mV is not a multiple of 5 mV", setting.label()));
            }
            if value > 0 {
                cautions.push(Caution(format!(
                    "{} raises voltage by {value} mV. Make sure cooling is adequate.",
                    setting.label()
                )));
            }
            Ok((pmbus::vid_mv_to_field(value as i32), cautions))
        }
        Kind::IGain => {
            if value < IGAIN_MIN as i64 || value > IGAIN_MAX as i64 {
                return Err(format!("{}: {value} is outside {IGAIN_MIN}..{IGAIN_MAX}", setting.label()));
            }
            Ok((value as u16, cautions))
        }
        Kind::LlGain => {
            if value < LL_MIN as i64 || value > LL_MAX as i64 {
                return Err(format!("{}: {value} is outside {LL_MIN}..{LL_MAX}", setting.label()));
            }
            if value == 0 {
                cautions.push(Caution(format!(
                    "{} = 0 may disable load-line adjustment.",
                    setting.label()
                )));
            }
            if value > 128 {
                cautions.push(Caution(format!(
                    "{} above 128 may increase droop under load.",
                    setting.label()
                )));
            }
            Ok((value as u16, cautions))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_keys_roundtrip() {
        for s in Setting::ALL {
            assert_eq!(Setting::from_json_key(s.json_key()), Some(s));
        }
    }

    #[test]
    fn maps_match_rgt_py() {
        let s = |r, k| Setting::new(r, k);
        assert_eq!(s(Rail::Usr, Kind::Vid).location(GpuType::Rdna3), Some(loc(0x24, 1, 0x23)));
        assert_eq!(s(Rail::Mem, Kind::Vid).location(GpuType::Rdna4), Some(loc(0x24, 1, 0x23)));
        assert_eq!(s(Rail::Ddci, Kind::IGain).location(GpuType::Rdna3), Some(loc(0x26, 2, 0x18)));
        assert_eq!(s(Rail::Ddci, Kind::LlGain).location(GpuType::Rdna4), Some(loc(0x22, 2, 0x16)));
        assert_eq!(s(Rail::Gfx, Kind::LlGain).location(GpuType::Rdna3), None);
        assert_eq!(GpuType::Rdna3.settings().len(), 10);
        assert_eq!(GpuType::Rdna4.settings().len(), 12);
    }

    #[test]
    fn limits() {
        let gfx = Setting::new(Rail::Gfx, Kind::Vid);
        assert!(validate(gfx, 405).is_err());
        assert!(validate(gfx, 7).is_err());
        assert!(validate(gfx, -85).is_err());
        assert_eq!(validate(gfx, -80).unwrap().0, pmbus::vid_mv_to_field(-80));
        assert!(validate(Setting::new(Rail::Gfx, Kind::IGain), 0).is_err());
        assert!(validate(Setting::new(Rail::Gfx, Kind::IGain), 2048).is_err());
        assert_eq!(validate(Setting::new(Rail::Gfx, Kind::LlGain), 200).unwrap().1.len(), 1);
    }
}
