//! PMBus register encodings used by RGT. Pure functions, no I/O.
//! Behaviour matches RGT.py 1.2.8-alpha unless a comment says otherwise.

pub const PAGE: u8 = 0x00;
pub const VID_OFFSET: u8 = 0x23;
pub const MFR_VR_CONFIG2: u8 = 0x5E;
pub const READ_VOUT: u8 = 0x8B;
pub const READ_IOUT: u8 = 0x8C;
pub const IC_DEVICE_ID: u8 = 0x9A;
pub const CGO1: u8 = 0x08;
pub const CGO2: u8 = 0x18;
pub const LL1: u8 = 0x06;
pub const LL2: u8 = 0x16;

/// Bit 11 of MFR_VR_CONFIG2 set means VOUT is reported in direct mode.
pub const VOUT_MODE_BIT: u16 = 11;

/// VID offset field: 9-bit two's complement in 5 mV steps.
pub const VID_MASK: u16 = 0x1FF;
pub const VID_STEP_MV: i32 = 5;
/// IGain field: low 11 bits of the CGO register.
pub const IGAIN_MASK: u16 = 0x7FF;
/// Load-line gain field: low 8 bits of the LL register.
pub const LL_MASK: u16 = 0xFF;
pub const LL_FACTOR_PERCENT: f64 = 0.390625;

/// PMBus LINEAR11: 5-bit signed exponent, 11-bit signed mantissa.
pub fn decode_linear11(raw: u16) -> f64 {
    if raw == 0 {
        return 0.0;
    }
    let mut exp = ((raw >> 11) & 0x1F) as i32;
    if exp & 0x10 != 0 {
        exp -= 32;
    }
    let mut mant = (raw & 0x7FF) as i32;
    if mant & 0x400 != 0 {
        mant -= 2048;
    }
    mant as f64 * 2f64.powi(exp)
}

/// READ_VOUT to millivolts. Direct mode: 1/256 V per LSB. VID mode: (n+49)*5 mV.
pub fn decode_vout_mv(raw: u16, direct: bool) -> f64 {
    let n = (raw & 0x3FF) as i64;
    if direct {
        ((n * 1000) / 256) as f64
    } else {
        ((n + 49) * 5) as f64
    }
}

/// mV offset to the 9-bit VID field. Caller must have validated the range
/// and the 5 mV step.
pub fn vid_mv_to_field(mv: i32) -> u16 {
    let steps = mv / VID_STEP_MV;
    (steps as i16 as u16) & VID_MASK
}

/// 9-bit VID field to a signed mV offset.
pub fn vid_field_to_mv(raw: u16) -> i32 {
    let f = (raw & VID_MASK) as i32;
    let steps = if f < 256 { f } else { f - 512 };
    steps * VID_STEP_MV
}

pub fn igain(reg: u16) -> u16 {
    reg & IGAIN_MASK
}

pub fn with_igain(reg: u16, igain: u16) -> u16 {
    (reg & !IGAIN_MASK) | (igain & IGAIN_MASK)
}

pub fn ll_int(reg: u16) -> u16 {
    reg & LL_MASK
}

pub fn with_ll_int(reg: u16, ll: u16) -> u16 {
    (reg & !LL_MASK) | (ll & LL_MASK)
}

pub fn with_vid(reg: u16, field: u16) -> u16 {
    (reg & !VID_MASK) | (field & VID_MASK)
}

pub fn ll_percent_to_int(percent: f64) -> i64 {
    (percent / LL_FACTOR_PERCENT).round() as i64
}

pub fn ll_int_to_percent(ll: u16) -> f64 {
    ll as f64 * LL_FACTOR_PERCENT
}

/// The ID byte RGT checks lives in either byte of IC_DEVICE_ID depending on
/// the controller's byte order.
pub fn id_has_byte(word: u16, byte: u8) -> bool {
    (word >> 8) as u8 == byte || (word & 0xFF) as u8 == byte
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vid_roundtrip_matches_python() {
        // RGT.py: to_hex(-5) == 0x1FF, from_hex(0x1FF) == -5
        assert_eq!(vid_mv_to_field(-5), 0x1FF);
        assert_eq!(vid_field_to_mv(0x1FF), -5);
        assert_eq!(vid_mv_to_field(25), 0x005);
        assert_eq!(vid_field_to_mv(0x005), 25);
        assert_eq!(vid_field_to_mv(0x00D), 65);
        for mv in (-150..=400).step_by(5) {
            assert_eq!(vid_field_to_mv(vid_mv_to_field(mv)), mv, "mv={mv}");
        }
    }

    #[test]
    fn linear11() {
        assert_eq!(decode_linear11(0x0001), 1.0);
        assert_eq!(decode_linear11(0x000C), 12.0);
        // exponent -1, mantissa 3 -> 1.5
        assert_eq!(decode_linear11((0x1F << 11) | 3), 1.5);
    }

    #[test]
    fn vout() {
        // From Taylor's Nov 2025 log: 0x00B2 -> 695 mV direct
        assert_eq!(decode_vout_mv(0x00B2, true), 695.0);
        assert_eq!(decode_vout_mv(0x000D, true), 50.0);
    }

    #[test]
    fn field_updates_preserve_upper_bits() {
        assert_eq!(with_igain(0x22AB, 600), 0x2258);
        assert_eq!(igain(0x22AB), 683);
        assert_eq!(with_ll_int(0xAB40, 0x10), 0xAB10);
        assert_eq!(with_vid(0xFE00, 0x1FF), 0xFFFF);
    }

    #[test]
    fn id_bytes() {
        assert!(id_has_byte(0x0057, 0x57));
        assert!(id_has_byte(0x5700, 0x57));
        assert!(!id_has_byte(0x0056, 0x57));
    }
}
