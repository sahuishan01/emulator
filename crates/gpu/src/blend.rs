//! Render target blend state for the reference rasterizer.
use crate::{
    clear::{encode_srgb, half, ufloat},
    fragment_texture::{expand, linear_channel},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Rgb11f,
    R16f,
    Rg16f,
    Rgba16f,
    R32f,
    Rg32f,
    Rgba32f,
    R8,
    Rg8,
    Rgb10a2,
    Rgba8,
    Bgra8,
    Rgba8Srgb,
    Bgra8Srgb,
}
impl Format {
    pub fn pixel_bytes(self) -> usize {
        match self {
            Self::R8 => 1,
            Self::R16f | Self::Rg8 => 2,
            Self::Rgba16f | Self::Rg32f => 8,
            Self::Rgba32f => 16,
            _ => 4,
        }
    }
    fn channels(self) -> u32 {
        match self {
            Self::R8 | Self::R16f | Self::R32f => 1,
            Self::Rg8 | Self::Rg16f | Self::Rg32f => 2,
            Self::Rgb11f => 3,
            _ => 4,
        }
    }
    /// Takes values outside of zero to one.
    fn is_float(self) -> bool {
        use Format::*;
        matches!(
            self,
            Rgb11f | R16f | Rg16f | Rgba16f | R32f | Rg32f | Rgba32f
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Factor {
    Zero,
    One,
    Alpha,
    Inverse,
    Color,
    InverseColor,
    OldAlpha,
    InverseOldAlpha,
    OldColor,
    InverseOldColor,
}
impl Factor {
    /// SET_BLEND_*_COEFF, as Direct3D and as OpenGL count them. Constant and
    /// second source colours stay refused.

    fn decode(v: Option<u32>) -> Result<Self, &'static str> {
        match v {
            Some(1 | 0x4000) => Ok(Self::Zero),
            Some(2 | 0x4001) => Ok(Self::One),
            Some(5 | 0x4302) => Ok(Self::Alpha),
            Some(6 | 0x4303) => Ok(Self::Inverse),
            Some(3 | 0x4300) => Ok(Self::Color),
            Some(4 | 0x4301) => Ok(Self::InverseColor),
            Some(7 | 0x4304) => Ok(Self::OldAlpha),
            Some(8 | 0x4305) => Ok(Self::InverseOldAlpha),
            Some(9 | 0x4306) => Ok(Self::OldColor),
            Some(10 | 0x4307) => Ok(Self::InverseOldColor),
            _ => Err("blend-factor"),
        }
    }
    /// For channel `i` of the source and of what the target holds.
    fn value(self, i: usize, new: [f32; 4], old: [f32; 4]) -> f32 {
        match self {
            Self::Zero => 0.,
            Self::One => 1.,
            Self::Alpha => new[3],
            Self::Inverse => 1. - new[3],
            Self::Color => new[i],
            Self::InverseColor => 1. - new[i],
            Self::OldAlpha => old[3],
            Self::InverseOldAlpha => 1. - old[3],
            Self::OldColor => old[i],
            Self::InverseOldColor => 1. - old[i],
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Blend {
    format: Format,
    src: Factor,
    dst: Factor,
    alpha_src: Factor,
    alpha_dst: Factor,
    /// Channels the write mask keeps, one bit each from red to alpha.
    kept: u8,
}
impl Blend {
    /// What a draw does to a target of which `mask` names the written
    /// channels, one bit in each four. None if it just replaces all of them.
    pub fn masked(format: Format, blend: Option<Self>, mask: u32) -> Option<Self> {
        let kept = (0..format.channels()).filter(|i| mask >> (4 * i) & 1 == 0);
        let kept = kept.fold(0, |all, i| all | 1 << i);
        if kept == 0 {
            return blend;
        }
        let replace = Self {
            format,
            src: Factor::One,
            dst: Factor::Zero,
            alpha_src: Factor::One,
            alpha_dst: Factor::Zero,
            kept: 0,
        };
        Some(Self {
            kept,
            ..blend.unwrap_or(replace)
        })
    }
    /// Bits of a pixel in memory that `kept` leaves alone.
    fn kept_bits(self) -> u128 {
        let evenly = |bits: u32| {
            let lane = (1u128 << bits) - 1;
            std::array::from_fn(|i| lane << (bits * i as u32))
        };
        let lanes: [u128; 4] = match self.format {
            Format::R32f | Format::Rg32f | Format::Rgba32f => evenly(32),
            Format::R16f | Format::Rg16f | Format::Rgba16f => evenly(16),
            Format::Rgb11f => [0x7ff, 0x7ff << 11, 0x3ff << 22, 0],
            Format::Rgb10a2 => [0x3ff, 0x3ff << 10, 0x3ff << 20, 3 << 30],
            Format::R8 | Format::Rg8 | Format::Rgba8 | Format::Rgba8Srgb => evenly(8),
            Format::Bgra8 | Format::Bgra8Srgb => [0xff << 16, 0xff << 8, 0xff, 0xff << 24],
        };
        let kept = (0..4).filter(|i| self.kept >> i & 1 != 0);
        kept.fold(0, |all, i| all | lanes[i])
    }
    #[cfg(test)]
    fn decode(regs: [Option<u32>; 7]) -> Result<Self, &'static str> {
        Self::decode_for(Format::Rgb11f, regs)
    }
    pub fn decode_for(format: Format, regs: [Option<u32>; 7]) -> Result<Self, &'static str> {
        let [sep, op, src, dst, aop, asrc, adst] = regs;
        if !matches!(op, Some(1 | 0x8006)) {
            return Err("blend-equation");
        }
        let src = Factor::decode(src)?;
        let dst = Factor::decode(dst)?;
        let (alpha_src, alpha_dst) = if format.channels() < 4 {
            (src, dst)
        } else {
            match sep {
                Some(0) => (src, dst),
                Some(1) => {
                    if !matches!(aop, Some(1 | 0x8006)) {
                        return Err("blend-alpha-equation");
                    }
                    (Factor::decode(asrc)?, Factor::decode(adst)?)
                }
                None if matches!(aop, Some(1 | 0x8006))
                    && Factor::decode(asrc).ok() == Some(src)
                    && Factor::decode(adst).ok() == Some(dst) =>
                {
                    (src, dst)
                }
                _ => return Err("blend-separate"),
            }
        };
        Ok(Self {
            format,
            src,
            dst,
            alpha_src,
            alpha_dst,
            kept: 0,
        })
    }
    pub fn pixel_bytes(self) -> usize {
        self.format.pixel_bytes()
    }
    /// The same for a host device.
    pub fn host(self) -> crate::accel::HostBlend {
        use crate::accel::HostFactor;
        let factors = [self.src, self.dst, self.alpha_src, self.alpha_dst].map(|f| match f {
            Factor::Zero => HostFactor::Zero,
            Factor::One => HostFactor::One,
            Factor::Alpha => HostFactor::SourceAlpha,
            Factor::Inverse => HostFactor::InverseSourceAlpha,
            Factor::Color => HostFactor::Source,
            Factor::InverseColor => HostFactor::InverseSource,
            Factor::OldAlpha => HostFactor::TargetAlpha,
            Factor::InverseOldAlpha => HostFactor::InverseTargetAlpha,
            Factor::OldColor => HostFactor::Target,
            Factor::InverseOldColor => HostFactor::InverseTarget,
        });
        crate::accel::HostBlend {
            factors,
            kept: self.kept,
        }
    }
    pub fn needs_alpha(self) -> bool {
        self.format.channels() == 4
            || [self.src, self.dst]
                .iter()
                .any(|v| matches!(v, Factor::Alpha | Factor::Inverse))
    }
    #[cfg(test)]
    pub fn apply(self, src: [u32; 4], old: u32) -> Option<u32> {
        let out = self.apply_bytes(src, &old.to_le_bytes())?;
        Some(u32::from_le_bytes(out[..4].try_into().unwrap()))
    }
    pub fn apply_bytes(self, src: [u32; 4], old: &[u8]) -> Option<[u8; 16]> {
        let mut new = src.map(f32::from_bits);
        if !self.format.is_float() {
            // Normalized targets clamp what goes into the equation, too.
            new = new.map(|v| v.clamp(0., 1.));
        }
        let blend = |old: [f32; 4]| -> Option<[f32; 4]> {
            let mut out = [0.; 4];
            for (i, out) in out.iter_mut().enumerate() {
                let (s, d) = match i {
                    3 => (self.alpha_src, self.alpha_dst),
                    _ => (self.src, self.dst),
                };
                // Nothing of a target that does not count, even if infinite.
                let old_part = match d {
                    Factor::Zero => 0.,
                    _ => old[i] * d.value(i, new, old),
                };
                *out = new[i] * s.value(i, new, old) + old_part;
                let written = self.kept >> i & 1 == 0 && i < self.format.channels() as usize;
                if written && !out.is_finite() {
                    return None;
                }
            }
            Some(out)
        };
        let mut out = [0u8; 16];
        let before = old;
        match self.format {
            Format::Rgb11f => {
                const PARTS: [(u32, u32); 3] = [(0, 6), (11, 6), (22, 5)];
                let word = u32::from_le_bytes(old.try_into().ok()?);
                let [r, g, b] = PARTS.map(|(shift, fraction)| expand(word >> shift, fraction));
                let value = blend([r, g, b, 1.])?;
                let mut result = 0;
                for (value, (shift, fraction)) in value.into_iter().zip(PARTS) {
                    result |= ufloat(value.to_bits(), fraction) << shift;
                }
                out[..4].copy_from_slice(&result.to_le_bytes());
            }
            // Channels that a target lacks read as zero, and alpha as one.
            Format::R32f | Format::Rg32f | Format::Rgba32f => {
                let mut held = [0., 0., 0., 1.];
                for (held, bytes) in held.iter_mut().zip(old.chunks_exact(4)) {
                    *held = f32::from_le_bytes(bytes.try_into().ok()?);
                }
                let parts = out.chunks_exact_mut(4).zip(blend(held)?);
                for (out, value) in parts.take(old.len() / 4) {
                    out.copy_from_slice(&value.to_le_bytes());
                }
            }
            Format::R16f | Format::Rg16f | Format::Rgba16f => {
                let mut held = [0., 0., 0., 1.];
                for (held, bytes) in held.iter_mut().zip(old.chunks_exact(2)) {
                    let bits = u32::from(u16::from_le_bytes(bytes.try_into().ok()?));
                    let size = expand(bits & 0x7fff, 10).to_bits();
                    *held = f32::from_bits(size | (bits & 0x8000) << 16);
                }
                let parts = out.chunks_exact_mut(2).zip(blend(held)?);
                for (out, value) in parts.take(old.len() / 2) {
                    out.copy_from_slice(&half(value.to_bits()).to_le_bytes());
                }
            }
            Format::R8 | Format::Rg8 => {
                let mut held = [0., 0., 0., 1.];
                for (held, byte) in held.iter_mut().zip(old) {
                    *held = f32::from(*byte) / 255.;
                }
                let parts = out.iter_mut().zip(blend(held)?);
                for (out, value) in parts.take(old.len()) {
                    *out = (value.clamp(0., 1.) * 255.).round_ties_even() as u8;
                }
            }
            Format::Rgb10a2 => {
                const PARTS: [(u32, u32); 4] = [(0, 1023), (10, 1023), (20, 1023), (30, 3)];
                let word = u32::from_le_bytes(old.try_into().ok()?);
                let old = PARTS.map(|(shift, max)| (word >> shift & max) as f32 / max as f32);
                let mut result = 0u32;
                for (value, (shift, max)) in blend(old)?.into_iter().zip(PARTS) {
                    let value = value.clamp(0., 1.) * max as f32;
                    result |= (value.round_ties_even() as u32) << shift;
                }
                out[..4].copy_from_slice(&result.to_le_bytes());
            }
            Format::Rgba8 | Format::Bgra8 | Format::Rgba8Srgb | Format::Bgra8Srgb => {
                let bytes: [u8; 4] = old.try_into().ok()?;
                let lanes = match self.format {
                    Format::Bgra8 | Format::Bgra8Srgb => [2, 1, 0, 3],
                    _ => [0, 1, 2, 3],
                };
                // Colours are blended in linear light.
                let srgb = matches!(self.format, Format::Rgba8Srgb | Format::Bgra8Srgb);
                let mut old = [0.; 4];
                for (i, lane) in lanes.into_iter().enumerate() {
                    old[i] = match srgb && i != 3 {
                        true => linear_channel(bytes[lane]),
                        false => f32::from(bytes[lane]) / 255.,
                    };
                }
                for (i, value) in blend(old)?.into_iter().enumerate() {
                    out[lanes[i]] = match srgb && i != 3 {
                        true => encode_srgb(value),
                        false => (value.clamp(0., 1.) * 255.).round_ties_even() as u8,
                    };
                }
            }
        }
        if self.kept != 0 {
            let keep = self.kept_bits().to_le_bytes();
            for ((out, old), keep) in out.iter_mut().zip(before).zip(keep) {
                *out = *out & !keep | old & keep;
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factors_use_either_colour_or_either_alpha() {
        let new = [0.5, 1., 0.25, 0.5f32];
        // 51/255 is 0.2, 102 is 0.4, 204 is 0.8.
        let old = [255u8, 102, 204, 51];
        let run = |format, d3d: u32, new: [f32; 4]| {
            let gl = [
                0x4000, 0x4001, 0x4300, 0x4301, 0x4302, 0x4303, 0x4304, 0x4305,
            ];
            let gl = gl.into_iter().chain([0x4306, 0x4307]).nth(d3d as usize - 1);
            let [out, same] = [Some(d3d), gl].map(|src| {
                let regs = [Some(0), Some(1), src, Some(1), None, None, None];
                let blend = Blend::decode_for(format, regs).unwrap();
                blend.apply_bytes(new.map(f32::to_bits), &old).unwrap()
            });
            assert_eq!(out, same);
            <[u8; 4]>::try_from(&out[..4]).unwrap()
        };
        let byte = |v: f32| (v * 255.).round_ties_even() as u8;
        for (d3d, factor) in [
            (1, [0.; 4]),
            (2, [1.; 4]),
            (3, new),
            (4, new.map(|v| 1. - v)),
            (5, [0.5; 4]),
            (6, [0.5; 4]),
            (7, [0.2; 4]),
            (8, [0.8; 4]),
            (9, [1., 0.4, 0.8, 0.2]),
            (10, [0., 0.6, 0.2, 0.8]),
        ] {
            let want: [u8; 4] = std::array::from_fn(|i| byte(new[i] * factor[i]));
            let got = run(Format::Rgba8, d3d, new);
            assert!(
                got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 1),
                "{d3d} {got:?}"
            );
        }
        // The source is clamped before the factor applies, not only after.
        assert_eq!(run(Format::Rgba8, 7, [4.; 4]), [51; 4]);
        // Swapped channels meet their own factor.
        assert_eq!(run(Format::Bgra8, 9, [1.; 4]), old);
        // Constant and second source colours, and unknown values.
        for bad in [0, 11, 14, 16, 0x4308, 0xc001, 0xc900] {
            let regs = [Some(0), Some(1), Some(bad), Some(1), None, None, None];
            let error = Blend::decode_for(Format::Rgba8, regs);
            assert_eq!(error, Err("blend-factor"), "{bad:x}");
        }
    }
    #[test]
    fn masked_channels_keep_every_bit() {
        const FORMATS: [Format; 14] = [
            Format::R16f,
            Format::Rg16f,
            Format::Rgba16f,
            Format::R32f,
            Format::Rg32f,
            Format::R8,
            Format::Rg8,
            Format::Rgb11f,
            Format::Rgba32f,
            Format::Rgb10a2,
            Format::Rgba8,
            Format::Bgra8,
            Format::Rgba8Srgb,
            Format::Bgra8Srgb,
        ];
        let new = [1f32, 0.5, 0.25, 0.75].map(f32::to_bits);
        for format in FORMATS {
            let size = format.pixel_bytes();
            let regs = [Some(0), Some(1), Some(2), Some(2), None, None, None];
            let add = Blend::decode_for(format, regs).unwrap();
            // The second one keeps numbers that are not finite.
            for old in [[0x35u8; 16], [0xff; 16]] {
                let old = &old[..size];
                for blend in [None, Some(add)] {
                    let packed = format == Format::Rgb11f;
                    if blend.is_some() && old[0] == 0xff && format.is_float() && !packed {
                        continue; // Nothing can be added to those.
                    }
                    let every = 0x1111 & ((1 << (4 * format.channels())) - 1);
                    assert_eq!(Blend::masked(format, blend, every), blend);
                    let all = Blend::masked(format, blend, 0).unwrap();
                    assert_eq!(&all.apply_bytes(new, old).unwrap()[..size], old);
                    // One channel at a time makes the whole.
                    let mut found = old.to_vec();
                    for i in 0..4 {
                        // It may be all the channels there are.
                        let one = Blend::masked(format, blend, 1 << (4 * i));
                        let one = one.unwrap_or(Blend { kept: 0, ..all });
                        let Some(out) = one.apply_bytes(new, &found) else {
                            assert_eq!((format, old[0]), (Format::Rgb11f, 0xff));
                            break;
                        };
                        found.copy_from_slice(&out[..size]);
                    }
                    let whole = blend.unwrap_or(Blend { kept: 0, ..all });
                    if let Some(whole) = whole.apply_bytes(new, old) {
                        assert_eq!(found, whole[..size], "{format:?}");
                    }
                }
            }
        }
        // Channels that a format lacks change nothing.
        assert_eq!(Blend::masked(Format::R16f, None, 1), None);
        assert_eq!(Blend::masked(Format::Rg8, None, 0x11), None);
        let green = Blend::masked(Format::Rg8, None, 0x10).unwrap();
        assert_eq!(green.host().kept, 1);
        // Alpha is no channel of these.
        assert_eq!(Blend::masked(Format::Rgb11f, None, 0x111), None);
        let red = Blend::masked(Format::Rgb11f, None, 1).unwrap();
        assert_eq!(red.host().kept, 0b110);
    }
    #[test]
    fn targets_without_alpha_blend_with_that_of_the_source() {
        // Alpha registers of such a target mean nothing, even unknown ones.
        let over = |format| {
            let regs = [None, Some(1), Some(5), Some(6), Some(99), None, None];
            Blend::decode_for(format, regs).unwrap()
        };
        let new = [3f32, -2., 8., 0.25].map(f32::to_bits);
        let halves = [1f32, 4., 2., 1.].map(|v| half(v.to_bits()).to_le_bytes());
        let halves = halves.concat();
        let plan = over(Format::R16f);
        assert!(plan.needs_alpha());
        let out = plan.apply_bytes(new, &halves[..2]).unwrap();
        assert_eq!(out[..2], half(1.5f32.to_bits()).to_le_bytes());
        assert_eq!(out[2..], [0; 14]);
        // Negative results keep their sign.
        let out = over(Format::Rg16f).apply_bytes(new, &halves[..4]).unwrap();
        assert_eq!(out[2..4], half(2.5f32.to_bits()).to_le_bytes());
        let old = [0x00u8, 0x3c, 0x00, 0x80]; // 1 and -0
        let out = over(Format::Rg16f).apply_bytes(new, &old).unwrap();
        assert_eq!(out[2..4], half((-0.5f32).to_bits()).to_le_bytes());
        let old = [1f32, 4.].map(f32::to_le_bytes).concat();
        let out = over(Format::Rg32f).apply_bytes(new, &old).unwrap();
        assert_eq!(out[..8], [1.5f32, 2.5].map(f32::to_le_bytes).concat());
        // What goes into a normalized one is clamped first.
        let out = over(Format::Rg8).apply_bytes(new, &[0, 255]).unwrap();
        assert_eq!(out[..3], [64, 191, 0]);
        // With alpha the registers count again.
        let regs = [None, Some(1), Some(5), Some(6), Some(99), None, None];
        assert!(Blend::decode_for(Format::Rgba16f, regs).is_err());
        let regs = [Some(0), Some(1), Some(2), Some(2), None, None, None];
        let add = Blend::decode_for(Format::Rgba16f, regs).unwrap();
        let out = add.apply_bytes(new, &halves).unwrap();
        let want = [4f32, 2., 10., 1.25].map(|v| half(v.to_bits()).to_le_bytes());
        assert_eq!(out[..8], want.concat());
        // The alpha that is not there is one, as of other packed floats.
        let regs = [Some(0), Some(1), Some(7), Some(1), None, None, None];
        let shown = Blend::decode_for(Format::R32f, regs).unwrap();
        let out = shown.apply_bytes(new, &[0; 4]).unwrap();
        assert_eq!(out[..4], 3f32.to_le_bytes());
        // Infinite results are refused, also of halves that are too small.
        let huge = [f32::MAX.to_bits(); 4];
        let add = Blend::decode_for(Format::R32f, regs.map(|r| r.map(|_| 2)));
        assert!(add.is_err());
        let regs = [Some(0), Some(1), Some(2), Some(2), None, None, None];
        let add = Blend::decode_for(Format::R32f, regs).unwrap();
        assert_eq!(add.apply_bytes(huge, &f32::MAX.to_le_bytes()), None);
    }
    #[test]
    fn packed_blending_rounds_once_after_both_terms() {
        let plan =
            |src, dst| Blend::decode([None, Some(0x8006), Some(src), Some(dst), None, None, None]);
        let add = plan(2, 2).unwrap();
        assert!(!add.needs_alpha());
        let half = plan(0x4302, 0x4303).unwrap();
        assert!(half.needs_alpha());
        let one = 0x3c0 | 0x3c0 << 11 | 0x1e0 << 22;
        let two = 0x400 | 0x400 << 11 | 0x200 << 22;
        assert_eq!(add.apply([1f32.to_bits(); 4], one), Some(two));
        assert_eq!(
            half.apply([2., 2., 2., 0.5f32].map(f32::to_bits), 0),
            Some(one)
        );
        assert_eq!(
            half.apply([0., 0., 0., 0.5f32].map(f32::to_bits), two),
            Some(one)
        );
        let over = plan(0x4001, 0x4303).unwrap();
        assert_eq!(
            over.apply([1., 1., 1., 0.5f32].map(f32::to_bits), two),
            Some(two)
        );
        assert_eq!(
            over.apply([0., 0., 0., 1f32].map(f32::to_bits), two),
            Some(0)
        );
        assert!(plan(0, 2).is_err());
        assert_eq!(add.apply([f32::NAN.to_bits(); 4], 0), None);
    }

    #[test]
    fn rgba32f_rgb10a2_and_rgba8_blend_with_separate_alpha() {
        let f32_plan = Blend::decode_for(
            Format::Rgba32f,
            [
                Some(1),
                Some(0x8006),
                Some(0x4302),
                Some(0x4303),
                Some(0x8006),
                Some(0x4001),
                Some(0x4303),
            ],
        )
        .unwrap();
        assert_eq!(f32_plan.pixel_bytes(), 16);
        assert!(f32_plan.needs_alpha());
        let old_f32: Vec<u8> = [4.0f32, 0.0, -2.0, 0.5]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect();
        let got_f32 = f32_plan
            .apply_bytes([2.0f32, 6.0, 2.0, 0.5].map(f32::to_bits), &old_f32)
            .unwrap();
        let vals: [f32; 4] = std::array::from_fn(|i| {
            f32::from_le_bytes(got_f32[i * 4..i * 4 + 4].try_into().unwrap())
        });
        assert_eq!(vals, [3.0, 3.0, 0.0, 0.75]);
        assert!(Blend::decode_for(
            Format::Rgba32f,
            [None, Some(0x8006), Some(2), Some(2), None, None, None],
        )
        .is_err());
        assert!(Blend::decode_for(
            Format::Rgba32f,
            [
                None,
                Some(0x8006),
                Some(2),
                Some(2),
                Some(0x8006),
                Some(2),
                Some(2)
            ],
        )
        .is_ok());
        assert!(Blend::decode_for(
            Format::Rgba32f,
            [
                None,
                Some(0x8006),
                Some(2),
                Some(2),
                Some(0x8006),
                Some(1),
                Some(2)
            ],
        )
        .is_err());

        let p10 = Blend::decode_for(
            Format::Rgb10a2,
            [
                Some(0),
                Some(0x8006),
                Some(0x4001),
                Some(0x4000),
                None,
                None,
                None,
            ],
        )
        .unwrap();
        assert_eq!(
            p10.apply([1.0f32, 0.5, 0.0, 1.0].map(f32::to_bits), 0),
            Some(1023 | (512 << 10) | (3 << 30))
        );

        let bgra = Blend::decode_for(
            Format::Bgra8,
            [
                Some(0),
                Some(0x8006),
                Some(0x4001),
                Some(0x4001),
                None,
                None,
                None,
            ],
        )
        .unwrap();
        let res = bgra
            .apply_bytes(
                [1.0f32, 0.0, 0.0, 0.5].map(f32::to_bits),
                &[128, 64, 0, 127],
            )
            .unwrap();
        assert_eq!(&res[..4], &[128, 64, 255, 254]);
    }

    #[test]
    fn srgb_targets_blend_in_linear_light() {
        let over = [
            Some(0),
            Some(0x8006),
            Some(0x4302),
            Some(0x4303),
            None,
            None,
            None,
        ];
        let half = [1f32, 0., 0.25, 0.5].map(f32::to_bits);
        let blend = |format, old: [u8; 4]| {
            let plan = Blend::decode_for(format, over).unwrap();
            <[u8; 4]>::try_from(&plan.apply_bytes(half, &old).unwrap()[..4]).unwrap()
        };
        // Half of white and half of black is 188, not 128. Alpha is linear.
        assert_eq!(blend(Format::Rgba8Srgb, [0, 255, 0, 0]), [188, 188, 99, 64]);
        assert_eq!(blend(Format::Bgra8Srgb, [0, 255, 0, 0]), [99, 188, 188, 64]);
        assert_eq!(blend(Format::Rgba8, [0, 255, 0, 0]), [128, 128, 32, 64]);
        // Every encoded value survives a draw that adds nothing.
        let add = [Some(0), Some(1), Some(2), Some(2), None, None, None];
        let add = Blend::decode_for(Format::Rgba8Srgb, add).unwrap();
        for v in 0..=255 {
            assert_eq!(add.apply_bytes([0; 4], &[v; 4]).unwrap()[..4], [v; 4]);
        }
    }
}
