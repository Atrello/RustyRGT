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

    /// Exact ID words seen on the one tested card. Live writes need these.
    pub fn exact_ids(self) -> Option<&'static [(u16, u16)]> {
        match self {
            GpuType::Rdna3 => Some(&[(VR1, 0x5702), (VR2, 0x5602), (VR3, 0x5602)]),
            GpuType::Rdna4 => None, // never tested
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

/// Hard limits. A value outside them is refused, never clamped. Tighter than
/// RGT.py: at most +50 mV, and gains within 10% of this card's stock value.
pub fn vid_limits(rail: Rail) -> (i32, i32) {
    match rail {
        Rail::Gfx => (-80, 50),
        Rail::Mem => (-150, 50),
        Rail::Soc | Rail::Ddci | Rail::Usr => (-100, 50),
    }
}

pub const GAIN_WINDOW_PERCENT: u32 = 10;

/// Allowed window for a gain field, from the stock field.
pub fn gain_window(kind: Kind, stock: u16) -> (u16, u16) {
    let max = if kind == Kind::IGain { pmbus::IGAIN_MASK } else { pmbus::LL_MASK } as u32;
    let (st, d) = (stock as u32, stock as u32 * GAIN_WINDOW_PERCENT / 100);
    ((st - d).max(1) as u16, (st + d).min(max) as u16)
}

/// A value that is legal but deserves an explicit confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caution(pub String);

/// Validate a user value (mV for VID, raw field for gains). `stock` is the
/// stock *field*; gains cannot be validated without it.
pub fn validate(setting: Setting, value: i64, stock: Option<u16>) -> Result<(u16, Vec<Caution>), String> {
    let mut cautions = Vec::new();
    let mut warn = |t: &str| cautions.push(Caution(format!("{}: {t}", setting.label())));
    let field = match setting.kind() {
        Kind::Vid => {
            let (lo, hi) = vid_limits(setting.rail);
            if value < lo as i64 || value > hi as i64 || value % 5 != 0 {
                return Err(format!("{}: {value} mV must be {lo}..{hi} in 5 mV steps", setting.label()));
            }
            if value > 0 {
                warn("raises voltage");
            }
            pmbus::vid_mv_to_field(value as i32)
        }
        kind => {
            let st = stock.ok_or_else(|| format!("{}: no stock value saved for this card", setting.label()))?;
            let (lo, hi) = gain_window(kind, st);
            if value < lo as i64 || value > hi as i64 {
                return Err(format!("{}: {value} must be {lo}..{hi} (stock {st} +/-{GAIN_WINDOW_PERCENT}%)", setting.label()));
            }
            if value < st as i64 {
                warn("below stock, so the card may under-report current");
            } else if value > st as i64 {
                warn("above stock");
            }
            value as u16
        }
    };
    Ok((field, cautions))
}

/// Re-check a field value, whoever produced it.
pub fn check_field(setting: Setting, field: u16, stock: u16) -> Result<(), String> {
    let v = match setting.kind() {
        Kind::Vid => pmbus::vid_field_to_mv(field) as i64,
        _ => field as i64,
    };
    validate(setting, v, Some(stock)).map(|_| ())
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
        for bad in [55, 400, 7, -85] {
            assert!(validate(gfx, bad, None).is_err());
        }
        assert_eq!(validate(gfx, 50, None).unwrap().1.len(), 1);
        let ig = Setting::new(Rail::Gfx, Kind::IGain);
        assert!(validate(ig, 683, None).is_err(), "no stock, no gain change");
        for bad in [0, 1, 614, 752, 2047] {
            assert!(validate(ig, bad, Some(683)).is_err(), "{bad}");
        }
        assert!(validate(ig, 683, Some(683)).unwrap().1.is_empty());
        assert_eq!(validate(ig, 615, Some(683)).unwrap().1.len(), 1);
    }
}
