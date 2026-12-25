//! Binary16 conversions for scalar execution of packed operations.
pub(crate) fn expand(h: u16, flush: bool) -> f32 {
    let sign = u32::from(h & 0x8000) << 16;
    let exponent = u32::from(h >> 10) & 31;
    let fraction = u32::from(h & 1023);
    let mag = match exponent {
        0 if flush => 0,
        0 => (fraction as f32 * f32::from_bits(103 << 23)).to_bits(),
        31 => 0x7f800000 | fraction << 13,
        _ => (exponent + 112) << 23 | fraction << 13,
    };
    f32::from_bits(sign | mag)
}
pub(crate) fn narrow(x: f32, flush: bool) -> u32 {
    let b = x.to_bits();
    let sign = b >> 16 & 0x8000;
    let exp = ((b >> 23) & 255) as i32 - 127;
    if x.is_nan() {
        return 0x7fff;
    }
    if exp > 15 {
        return sign | 0x7c00;
    }
    if exp < -25 {
        return sign;
    }
    let shift = 13 + (-14 - exp).max(0) as u32;
    let sig = (b & 0x7fffff) | 0x800000;
    let rounded = (sig + (1 << (shift - 1)) - 1 + ((sig >> shift) & 1)) >> shift;
    let value = (((exp + 14).max(0) as u32) << 10) + rounded;
    sign | if flush && value < 1024 { 0 } else { value }
}
pub(crate) fn lanes(bits: u32, mode: u8, flush: bool) -> [f32; 2] {
    let lo = expand(bits as u16, flush);
    let hi = expand((bits >> 16) as u16, flush);
    match mode {
        0 => [lo, hi],
        1 => [f32::from_bits(bits); 2],
        2 => [lo; 2],
        _ => [hi; 2],
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary16_round_trip_and_ties() {
        for h in 0..=u16::MAX {
            let x = expand(h, false);
            if !x.is_nan() {
                assert_eq!(narrow(x, false), h as u32);
            }
        }
        assert_eq!(narrow(1. + 1. / 2048., false), 0x3c00);
        assert_eq!(narrow(1. + 3. / 2048., false), 0x3c02);
        assert_eq!(narrow(-2f32.powi(-24), true), 0x8000);
        assert_eq!(expand(1, true), 0.);
    }
}
