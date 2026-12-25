//! Single RGB11F render target blend state for the reference rasterizer.
use crate::{clear::ufloat, fragment_texture::expand};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Factor {
    Zero,
    One,
    Alpha,
    Inverse,
}
impl Factor {
    fn decode(v: Option<u32>) -> Result<Self, &'static str> {
        match v {
            Some(1 | 0x4000) => Ok(Self::Zero),
            Some(2 | 0x4001) => Ok(Self::One),
            Some(5 | 0x4302) => Ok(Self::Alpha),
            Some(6 | 0x4303) => Ok(Self::Inverse),
            _ => Err("blend-factor"),
        }
    }
    fn value(self, a: f32) -> f32 {
        match self {
            Self::Zero => 0.,
            Self::One => 1.,
            Self::Alpha => a,
            Self::Inverse => 1. - a,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Blend {
    src: Factor,
    dst: Factor,
}
impl Blend {
    pub fn decode([_, op, src, dst, _, _, _]: [Option<u32>; 7]) -> Result<Self, &'static str> {
        if !matches!(op, Some(1 | 0x8006)) {
            return Err("blend-equation");
        }
        Ok(Self {
            src: Factor::decode(src)?,
            dst: Factor::decode(dst)?,
        })
    }
    pub fn needs_alpha(self) -> bool {
        [self.src, self.dst]
            .iter()
            .any(|v| matches!(v, Factor::Alpha | Factor::Inverse))
    }
    pub fn apply(self, src: [u32; 4], old: u32) -> Option<u32> {
        let a = f32::from_bits(src[3]);
        let sf = self.src.value(a);
        let df = self.dst.value(a);
        let mut result = 0;
        for (i, shift) in [0, 11, 22].into_iter().enumerate() {
            let fraction = if i == 2 { 5 } else { 6 };
            let dst = expand(old >> shift, fraction);
            let value = f32::from_bits(src[i]) * sf + dst * df;
            if !value.is_finite() {
                return None;
            }
            result |= ufloat(value.to_bits(), fraction) << shift;
        }
        Some(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
