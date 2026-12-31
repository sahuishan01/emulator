//! Binary16 conversions for scalar execution of packed operations.
///
/// Both conversions compute every case and choose at the end, so that the
/// compiler can run many of them side by side.
#[inline(always)]
pub fn expand(h: u16, flush: bool) -> f32 {
    let h = u32::from(h);
    let sign = (h & 0x8000) << 16;
    let exponent = h >> 10 & 31;
    let fraction = h & 1023;
    let small = (fraction as i32 as f32 * f32::from_bits(103 << 23)).to_bits();
    let small = if flush { 0 } else { small };
    let biased = if exponent == 31 { 255 } else { exponent + 112 };
    let normal = biased << 23 | fraction << 13;
    f32::from_bits(sign | if exponent == 0 { small } else { normal })
}
#[inline(always)]
pub(crate) fn narrow(x: f32, flush: bool) -> u32 {
    let sign = x.to_bits() >> 16 & 0x8000;
    let mag = x.to_bits() & 0x7fff_ffff;
    // Rebias, then round to nearest even. A carry moves to the next exponent.
    let v = mag.wrapping_sub(112 << 23);
    let normal = v.wrapping_add(0xfff + (v >> 13 & 1)) >> 13;
    // One unit in the last place of 0.5 is the smallest binary16 step, so
    // this addition rounds a small magnitude to a whole number of them.
    let small = (f32::from_bits(mag) + 0.5)
        .to_bits()
        .wrapping_sub(0.5f32.to_bits());
    let value = if mag < 113 << 23 { small } else { normal };
    let value = if mag >= 143 << 23 { 0x7c00 } else { value };
    let value = if flush && value < 1024 { 0 } else { value };
    if mag > 0x7f80_0000 {
        0x7fff
    } else {
        sign | value
    }
}
/// `p + c` rounded to odd, for a `p` that is exact.
#[inline(always)]
pub(crate) fn add_odd(p: f32, c: f32) -> f32 {
    let near = p + c;
    // The exact error of that addition.
    let t = near - p;
    let gap = (p - (near - t)) + (c - t);
    let away = (gap > 0.) == (near > 0.);
    let bits = near.to_bits();
    let odd = if away {
        bits.wrapping_add(1)
    } else {
        bits.wrapping_sub(1)
    };
    // An infinite sum has a NaN gap and stays as it is.
    let keep = !(gap < 0. || gap > 0.) || bits & 1 == 1 || !near.is_finite();
    f32::from_bits(if keep { bits } else { odd })
}
/// `a * b + c`, ready for `narrow`. The exact sum is rounded to odd so that
/// the later rounding to binary16 is the only one that counts.
pub(crate) fn mul_add_odd(a: f32, b: f32, c: f32) -> f32 {
    // Two binary32 factors have an exact binary64 product.
    let (p, c) = (f64::from(a) * f64::from(b), f64::from(c));
    let sum = p + c;
    let near = sum as f32;
    if !sum.is_finite() || !near.is_finite() || sum == 0. {
        return near;
    }
    // Error of the binary64 sum, then the direction of the binary32 one.
    let t = sum - p;
    let lost = (p - (sum - t)) + (c - t);
    let gap = (sum - f64::from(near)) + lost;
    if gap == 0. || near.to_bits() & 1 == 1 {
        return near;
    }
    let away = (gap > 0.) == (near > 0.) || near == 0.;
    f32::from_bits(if away {
        near.to_bits() + 1
    } else {
        near.to_bits() - 1
    })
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
    /// The definitions, one case at a time.
    fn expand_cases(h: u16, flush: bool) -> u32 {
        let sign = u32::from(h & 0x8000) << 16;
        let exponent = u32::from(h >> 10) & 31;
        let fraction = u32::from(h & 1023);
        let mag = match exponent {
            0 if flush => 0,
            0 => (fraction as f32 * f32::from_bits(103 << 23)).to_bits(),
            31 => 0x7f800000 | fraction << 13,
            _ => (exponent + 112) << 23 | fraction << 13,
        };
        sign | mag
    }
    fn narrow_cases(x: f32, flush: bool) -> u32 {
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
    #[test]
    fn conversions_match_their_definitions() {
        for flush in [false, true] {
            for h in 0..=u16::MAX {
                assert_eq!(expand(h, flush).to_bits(), expand_cases(h, flush), "{h:#x}");
                // Values at and around every binary16 number and every tie.
                for tie in [0u32, 1 << 12] {
                    let near = expand_cases(h, false).wrapping_add(tie);
                    for bits in [near.wrapping_sub(1), near, near.wrapping_add(1)] {
                        let x = f32::from_bits(bits);
                        assert_eq!(narrow(x, flush), narrow_cases(x, flush), "{bits:#x}");
                    }
                }
            }
            for i in 0..4_000_000u32 {
                let x = f32::from_bits(i.wrapping_mul(0x9e37_79b9));
                assert_eq!(narrow(x, flush), narrow_cases(x, flush), "{x:e}");
            }
        }
    }
    #[test]
    fn sums_of_exact_products_round_to_odd() {
        let mut v = 1u32;
        let mut next = || {
            v = v.wrapping_mul(0x9e37_79b9).wrapping_add(0x7f4a_7c15);
            v ^ v >> 15
        };
        for i in 0..2_000_000 {
            let [a, b] = [0; 2].map(|_| expand(next() as u16, false));
            let c = match i % 4 {
                0 => f32::from_bits(next()),
                // Cancelling and nearly cancelling sums.
                1 => -(a * b),
                2 => f32::from_bits((a * b).to_bits() ^ 1 << 31 ^ next() & 7),
                _ => expand(next() as u16, false),
            };
            let (fast, slow) = (add_odd(a * b, c), mul_add_odd(a, b, c));
            assert!(
                fast.to_bits() == slow.to_bits() || fast.is_nan() && slow.is_nan(),
                "{a:e} {b:e} {c:e}: {fast:e} {slow:e}"
            );
        }
    }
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
        // 1 + 2^-11 is a tie that rounds down. Any extra amount must round
        // up, even one that plain binary32 arithmetic would lose.
        let tie = 1. + 2f32.powi(-11);
        let tiny = 2f32.powi(-12);
        assert_eq!(narrow(tie.mul_add(1., tiny * tiny * 0.5), false), 0x3c00);
        for (c, up, down) in [(tie, 0x3c01, 0x3c00), (-tie, 0xbc00, 0xbc01)] {
            assert_eq!(narrow(mul_add_odd(tiny * tiny, 0.5, c), false), up);
            assert_eq!(narrow(mul_add_odd(tiny * tiny, -0.5, c), false), down);
            assert_eq!(mul_add_odd(0., 1., c), c);
        }
    }
}
