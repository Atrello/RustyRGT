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

    /// The order RGT.py applies a profile in.
    pub fn apply_order(self) -> usize {
        const ORDER: [&str; 14] = ["GFX_VID", "SoC_VID", "GFX_CGO", "SoC_CGO", "USR_VID", "VRAM_VID", "DDCI_VID",
            "USR_CGO", "VRAM_CGO", "DDCI_CGO", "GFX_LLGAIN", "SoC_LLGAIN", "VRAM_LLGAIN", "DDCI_LLGAIN"];
        ORDER.iter().position(|k| *k == self.json_key()).unwrap_or(ORDER.len())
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

/// RGT.py's ranges, unchanged. Risky values are the user's choice; these only
/// stop values the fields cannot hold or RGT never offered.
pub fn vid_limits(rail: Rail) -> (i32, i32) {
    match rail {
        Rail::Gfx => (-80, 400),
        Rail::Mem => (-150, 145),
        Rail::Soc | Rail::Ddci | Rail::Usr => (-100, 100),
    }
}

pub const IGAIN_RANGE: (u16, u16) = (1, 2047);
pub const LL_RANGE: (u16, u16) = (0, 255);

/// Shown to the user. Never blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caution(pub String);

/// Validate a user value (mV for VID, raw field for gains). `stock` is the
/// stock *field*, only used to word warnings.
pub fn validate(setting: Setting, value: i64, stock: Option<u16>) -> Result<(u16, Vec<Caution>), String> {
    let mut cautions = Vec::new();
    let mut warn = |t: &str| cautions.push(Caution(format!("{}: {t}", setting.label())));
    let range = |(lo, hi): (u16, u16)| (lo as i64, hi as i64);
    let (lo, hi) = match setting.kind() {
        Kind::Vid => {
            let (l, h) = vid_limits(setting.rail);
            (l as i64, h as i64)
        }
        Kind::IGain => range(IGAIN_RANGE),
        Kind::LlGain => range(LL_RANGE),
    };
    if value < lo || value > hi {
        return Err(format!("{}: {value} is outside {lo}..{hi}", setting.label()));
    }
    let field = match setting.kind() {
        Kind::Vid => {
            if value % 5 != 0 {
                return Err(format!("{}: {value} mV is not a multiple of 5 mV", setting.label()));
            }
            if value > 0 {
                warn("raises voltage");
            }
            pmbus::vid_mv_to_field(value as i32)
        }
        Kind::IGain => {
            if stock.is_some_and(|s| value < s as i64) {
                warn("below stock, so the card may under-report current and weaken its protection");
            }
            value as u16
        }
        Kind::LlGain => {
            if value == 0 {
                warn("0 may disable load-line adjustment");
            } else if value > 128 {
                warn("above 128 may increase droop under load");
            }
            value as u16
        }
    };
    Ok((field, cautions))
}

/// A whole decimal number with at most one sign. Nothing else.
pub fn parse_value(text: &str) -> Result<i64, String> {
    let d = text.strip_prefix(['+', '-']).unwrap_or(text);
    if d.is_empty() || !d.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("{text:?} is not a whole number"));
    }
    text.parse().map_err(|_| format!("{text:?} is too large"))
}

/// Re-check a field value, whoever produced it.
pub fn check_field(setting: Setting, field: u16) -> Result<(), String> {
    let v = match setting.kind() {
        Kind::Vid => pmbus::vid_field_to_mv(field) as i64,
        _ => field as i64,
    };
    validate(setting, v, None).map(|_| ())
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
    fn ranges_are_rgt_py_and_warnings_do_not_block() {
        let ok = |r, k, v| validate(Setting::new(r, k), v, Some(683)).is_ok();
        for (r, lo, hi) in [(Rail::Gfx, -80, 400), (Rail::Mem, -150, 145), (Rail::Soc, -100, 100)] {
            assert!(ok(r, Kind::Vid, lo) && ok(r, Kind::Vid, hi));
            assert!(!ok(r, Kind::Vid, lo - 5) && !ok(r, Kind::Vid, hi + 5) && !ok(r, Kind::Vid, 7));
        }
        for k in [(Kind::IGain, 1, 2047), (Kind::LlGain, 0, 255)] {
            assert!(ok(Rail::Gfx, k.0, k.1) && ok(Rail::Gfx, k.0, k.2));
            assert!(!ok(Rail::Gfx, k.0, k.1 - 1) && !ok(Rail::Gfx, k.0, k.2 + 1));
        }
        assert_eq!(validate(Setting::new(Rail::Gfx, Kind::IGain), 1, Some(683)).unwrap().1.len(), 1);
    }

    /// The complete map, typed out from RGT.py's backup_current().
    #[test]
    fn full_map_matches_rgt_py() {
        let r3 = [("GFX_VID", 0x22, 0, 0x23), ("SoC_VID", 0x24, 0, 0x23), ("USR_VID", 0x24, 1, 0x23),
            ("VRAM_VID", 0x26, 0, 0x23), ("DDCI_VID", 0x26, 1, 0x23), ("GFX_CGO", 0x22, 2, 0x08),
            ("SoC_CGO", 0x24, 2, 0x08), ("USR_CGO", 0x24, 2, 0x18), ("VRAM_CGO", 0x26, 2, 0x08), ("DDCI_CGO", 0x26, 2, 0x18)];
        let r4 = [("GFX_VID", 0x22, 0, 0x23), ("SoC_VID", 0x24, 0, 0x23), ("VRAM_VID", 0x24, 1, 0x23),
            ("DDCI_VID", 0x22, 1, 0x23), ("GFX_CGO", 0x22, 2, 0x08), ("SoC_CGO", 0x24, 2, 0x08),
            ("VRAM_CGO", 0x24, 2, 0x18), ("DDCI_CGO", 0x22, 2, 0x18), ("GFX_LLGAIN", 0x22, 2, 0x06),
            ("SoC_LLGAIN", 0x24, 2, 0x06), ("VRAM_LLGAIN", 0x24, 2, 0x16), ("DDCI_LLGAIN", 0x22, 2, 0x16)];
        for (gpu, map) in [(GpuType::Rdna3, &r3[..]), (GpuType::Rdna4, &r4[..])] {
            assert_eq!(gpu.settings().len(), map.len());
            for &(k, a, p, r) in map {
                assert_eq!(Setting::from_json_key(k).unwrap().location(gpu), Some(loc(a, p, r)), "{gpu} {k}");
            }
        }
    }

    #[test]
    fn malformed_numbers_rejected() {
        for bad in ["", "+", "++5", "+-5", "5.0", "0x10", "1e3", " 5", "5 ", "99999999999999999999"] {
            assert!(parse_value(bad).is_err(), "{bad:?}");
        }
        assert_eq!((parse_value("-50"), parse_value("+50")), (Ok(-50), Ok(50)));
    }
}
