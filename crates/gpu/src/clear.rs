//! Original MAXWELL_B color-clear subset, using NVIDIA's public clb197 interface.
//! One pitch-linear or block-linear UNORM8 or R16F surface slice; no shader execution.
use crate::{ExecutionError, GpuVa};

pub const MAXWELL_B: u32 = 0xb197;
pub const RGBA8_UNORM: u32 = 0xd5;
pub const R8_UNORM: u32 = 0xf3;
pub const RGB11_FLOAT: u32 = 0xe0;
pub const RG16_SNORM: u32 = 0xdb;
pub const RGBA16_FLOAT: u32 = 0xca;
pub const R16_FLOAT: u32 = 0xf2;
pub const BGRA8_UNORM: u32 = 0xcf;

/// Backend-neutral validated operation. Color remains in logical RGBA order;
/// format determines byte order in guest backing. Rect bounds are exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorClear {
    pub address: GpuVa,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    /// None for pitch-linear, otherwise the height in 8-row GOBs.
    pub block_height: Option<u32>,
    /// GOB slices per block and the selected Z coordinate.
    pub block_depth: u32,
    pub slice: u32,
    pub format: u32,
    pub rect: [u32; 4],
    pub color: [u32; 4],
    pub mask: u32,
}
impl ColorClear {
    pub(crate) fn pixel_bytes(&self) -> u32 {
        pixel_bytes(self.format)
    }

    // Whole-pixel patterns for formats outside the byte-mask RGBA8 path.
    pub(crate) fn pattern(&self) -> Option<Vec<u8>> {
        let [r, g, b, _] = self.color;
        Some(match self.format {
            R8_UNORM => vec![self.rgba8()[0]],
            R16_FLOAT => half(r).to_le_bytes().to_vec(),
            RGBA16_FLOAT => self
                .color
                .into_iter()
                .flat_map(|v| half(v).to_le_bytes())
                .collect(),
            RG16_SNORM => [r, g]
                .into_iter()
                .flat_map(|v| {
                    ((f32::from_bits(v).clamp(-1., 1.) * 32767.).round_ties_even() as i16)
                        .to_le_bytes()
                })
                .collect(),
            RGB11_FLOAT => (ufloat(r, 6) | (ufloat(g, 6) << 11) | (ufloat(b, 5) << 22))
                .to_le_bytes()
                .to_vec(),
            _ => return None,
        })
    }

    /// Emit only covered intervals, in physical order. Each sector stores
    /// sixteen adjacent bytes. Inverting sector order avoids sorting or
    /// staging an entire padded surface for a small scissored write.
    pub(crate) fn runs(&self) -> Result<Vec<(u64, usize)>, ExecutionError> {
        let [left, top, right, bottom] = self.rect;
        let left = left * self.pixel_bytes();
        let right = right * self.pixel_bytes();
        let mut out: Vec<(u64, usize)> = Vec::new();
        if left == right || top == bottom {
            return Ok(out);
        }
        let Some(gobs) = self.block_height else {
            for y in top..bottom {
                out.push(((y * self.pitch + left) as u64, (right - left) as usize));
            }
            return Ok(out);
        };
        let rows = 8 * gobs;
        let depth = u64::from(self.block_depth);
        let plane = u64::from(self.height.next_multiple_of(rows)) * u64::from(self.pitch);
        let zoffset = u64::from(self.slice / self.block_depth) * depth * plane
            + u64::from(self.slice % self.block_depth) * u64::from(rows) * 64;
        for by in top / rows..bottom.div_ceil(rows) {
            for bx in left / 64..right.div_ceil(64) {
                let block = zoffset + u64::from(by * rows * self.pitch + bx * rows * 64) * depth;
                for gy in 0..gobs {
                    let origin = by * rows + gy * 8;
                    if origin >= bottom || origin + 8 <= top {
                        continue;
                    }
                    for sector in 0..32 {
                        let y = origin + (sector & 1) + ((sector >> 1) & 6);
                        if y < top || y >= bottom {
                            continue;
                        }
                        let x = bx * 64 + ((sector & 16) << 1) + ((sector & 2) << 3);
                        let start = left.max(x);
                        let end = right.min(x + 16);
                        if start >= end {
                            continue;
                        }
                        let offset = block + u64::from(gy * 512 + sector * 16 + (start - x));
                        let length = (end - start) as usize;
                        if let Some((base, n)) = out.last_mut() {
                            if *base + *n as u64 == offset {
                                *n += length;
                                continue;
                            }
                        }
                        if out.len() >= crate::address_space::MAX_BACKING_SPANS {
                            return Err(ExecutionError::Capacity);
                        }
                        out.push((offset, length));
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn rgba8(self) -> [u8; 4] {
        self.color
            .map(|v| (f32::from_bits(v).clamp(0.0, 1.0) * 255.0).round() as u8)
    }
    pub(crate) fn storage_color(self) -> ([u8; 4], u32) {
        let mut color = self.rgba8();
        let mut mask = self.mask;
        if self.format == BGRA8_UNORM {
            color.swap(0, 2);
            mask = (mask & 10) | ((mask & 1) << 2) | ((mask & 4) >> 2);
        }
        (color, mask)
    }
}

fn pixel_bytes(format: u32) -> u32 {
    match format {
        R8_UNORM => 1,
        R16_FLOAT => 2,
        RGBA16_FLOAT => 8,
        _ => 4,
    }
}
fn half(bits: u32) -> u16 {
    ((bits >> 16) as u16 & 0x8000) | ufloat(bits & 0x7fff_ffff, 10) as u16
}
// Round a finite binary32 directly to five exponent bits and the requested
// mantissa precision. Avoid double rounding packed R11G11B10 via binary16.
fn ufloat(bits: u32, precision: u32) -> u32 {
    if bits >> 31 != 0 {
        return 0;
    }
    let exp = ((bits >> 23) & 255) as i32 - 127;
    if exp < -15 - precision as i32 {
        return 0;
    }
    if exp > 15 {
        return 31 << precision;
    }
    let shift = 23 - precision + (-14 - exp).max(0) as u32;
    let mantissa = (bits & 0x7fffff) | 0x800000;
    let rounded = (mantissa + (1 << (shift - 1)) - 1 + ((mantissa >> shift) & 1)) >> shift;
    (((exp + 14).max(0) as u32) << precision) + rounded
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ColorRegisters {
    targets: [[Option<u32>; 9]; 8],
    color: [Option<u32>; 4],
    clip: [Option<u32>; 2],
    viewport_clip: [Option<u32>; 2],
    clear_rect: [Option<u32>; 2],
    scissor: [Option<u32>; 3],
    control: Option<u32>,
}
fn set(value: Option<u32>) -> Result<u32, ExecutionError> {
    value.ok_or(ExecutionError::UninitializedRegister)
}
fn invalid() -> ExecutionError {
    ExecutionError::UnsupportedColorState
}
impl ColorRegisters {
    pub(crate) fn surface_clear_rect(
        &self,
        width: u32,
        height: u32,
    ) -> Result<[u32; 4], ExecutionError> {
        if set(self.clip[0])? != width << 16 || set(self.clip[1])? != height << 16 {
            return Err(invalid());
        }
        let control = set(self.control)?;
        // Only color and depth clears reach here, so stencil masking has no effect.
        if control & !0x1111 != 0 {
            return Err(invalid());
        }
        let mut rect = [0, 0, width, height];
        let mut intersect = |h: u32, v: u32| -> Result<(), ExecutionError> {
            let r = [h & 65535, v & 65535, h >> 16, v >> 16];
            if r[0] > r[2] || r[1] > r[3] {
                return Err(invalid());
            }
            rect[0] = rect[0].max(r[0]);
            rect[1] = rect[1].max(r[1]);
            rect[2] = rect[2].min(r[2]);
            rect[3] = rect[3].min(r[3]);
            Ok(())
        };
        if control & 0x10 != 0 {
            intersect(set(self.clear_rect[0])?, set(self.clear_rect[1])?)?;
        }
        if control & 0x100 != 0 {
            match set(self.scissor[0])? {
                0 => {}
                1 => intersect(set(self.scissor[1])?, set(self.scissor[2])?)?,
                _ => return Err(invalid()),
            }
        }
        if control & 0x1000 != 0 {
            // Viewport clip uses origin + extent, unlike the min/max scissor.
            for axis in 0..2 {
                let packed = set(self.viewport_clip[axis])?;
                let start = packed & 0xffff;
                rect[axis] = rect[axis].max(start);
                rect[axis + 2] = rect[axis + 2].min(start + (packed >> 16));
            }
        }
        rect[0] = rect[0].min(rect[2]);
        rect[1] = rect[1].min(rect[3]);
        Ok(rect)
    }
    pub(crate) fn write(
        &mut self,
        offset: u32,
        data: u32,
    ) -> Result<Option<ColorClear>, ExecutionError> {
        match offset {
            0x100 => {}
            0x800..=0x9e0 if offset % 64 <= 32 => {
                self.targets[((offset - 0x800) / 64) as usize][(offset % 64 / 4) as usize] =
                    Some(data);
            }
            0xc00 | 0xc04 => self.viewport_clip[((offset - 0xc00) / 4) as usize] = Some(data),
            0xd80..=0xd8c => self.color[((offset - 0xd80) / 4) as usize] = Some(data),
            0xd6c..=0xd70 => self.clear_rect[((offset - 0xd6c) / 4) as usize] = Some(data),
            0xe00..=0xe08 => self.scissor[((offset - 0xe00) / 4) as usize] = Some(data),
            0xff4..=0xff8 => self.clip[((offset - 0xff4) / 4) as usize] = Some(data),
            0x10f8 => self.control = Some(data),
            0x19d0 => return self.plan(data).map(Some),
            _ => {
                return Err(ExecutionError::UnsupportedMethod {
                    subchannel: 0,
                    offset,
                })
            }
        }
        Ok(None)
    }
    pub(crate) fn draw_target(&self) -> Result<ColorClear, ExecutionError> {
        // A tiled clear does not imply support for tiled rasterization.
        if set(self.targets[0][5])? != 0x1000
            || !matches!(set(self.targets[0][4])?, RGBA8_UNORM | BGRA8_UNORM)
        {
            return Err(invalid());
        }
        let mut copy = self.clone();
        copy.color = [Some(0); 4];
        copy.control = Some(0x100);
        copy.plan(0x3c)
    }
    fn plan(&self, flags: u32) -> Result<ColorClear, ExecutionError> {
        let slice = (flags >> 10) & 0xffff;
        if flags & 0x3c == 0 || flags & !0x03ff_fdfc != 0 {
            return Err(invalid());
        }
        let attachment = &self.targets[((flags >> 6) & 7) as usize];
        let mut target = [0; 8];
        for (out, input) in target.iter_mut().zip(attachment) {
            *out = set(*input)?;
        }
        let [upper, lower, pitch, height, format, memory, third, array_pitch] = target;
        let volume = memory & 0x10000 != 0;
        // Array base is not used for volume textures.
        let layer = if volume {
            attachment[8].unwrap_or(0)
        } else {
            set(attachment[8])?
        };
        let block_depth = 1u32 << ((memory >> 8) & 15);
        let bpp = pixel_bytes(format);
        if volume {
            if third > 4096 || slice >= third || block_depth > 32 {
                return Err(invalid());
            }
        } else if third != 1 || slice != 0 || block_depth != 1 {
            return Err(invalid());
        }
        // Pitch layout encodes bytes. Block-linear encodes pixels, with
        // each physical row rounded to a 64-byte GOB boundary.
        let (pitch, block_height) = match memory {
            0x1000 => (pitch, None),
            m if m & !0x10770 == 0 && ((m >> 4) & 7) <= 5 => {
                if lower % 512 != 0 || pitch > 4096 || set(self.clip[0])? >> 16 > pitch {
                    return Err(invalid());
                }
                (
                    (pitch * bpp).next_multiple_of(64),
                    Some(1u32 << ((m >> 4) & 7)),
                )
            }
            _ => return Err(invalid()),
        };
        if upper > 255
            || lower % 4 != 0
            || pitch == 0
            || pitch % 4 != 0
            || height == 0
            || height > 4096
            || pitch > 4096 * bpp
            || match format {
                RGBA8_UNORM | BGRA8_UNORM => false,
                R16_FLOAT | R8_UNORM => flags & 4 == 0,
                RG16_SNORM => flags & 12 != 12,
                RGB11_FLOAT => flags & 28 != 28,
                RGBA16_FLOAT => flags & 60 != 60,
                _ => true,
            }
            || (array_pitch != 0 && block_height.is_none())
            || layer != 0
        {
            return Err(invalid());
        }
        let clip = [set(self.clip[0])?, set(self.clip[1])?];
        let (width, clip_height) = (clip[0] >> 16, clip[1] >> 16);
        // Initial subset requires a zero-origin logical surface inside the pitch.
        if clip[0] & 65535 != 0
            || clip[1] & 65535 != 0
            || width == 0
            || width > 4096
            || width * bpp > pitch
            || clip_height != height
        {
            return Err(invalid());
        }
        let mut color = [0; 4];
        for (out, input) in color.iter_mut().zip(self.color) {
            *out = set(input)?;
            if !f32::from_bits(*out).is_finite() {
                return Err(invalid());
            }
        }
        let rect = self.surface_clear_rect(width, height)?;

        Ok(ColorClear {
            block_height,
            block_depth,
            slice,
            address: GpuVa((u64::from(upper) << 32) | u64::from(lower)),
            width,
            height,
            pitch,
            format,
            rect,
            color,
            mask: (flags >> 2) & 15,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn half_rounding_and_signed_zero() {
        for (f, h) in [
            (0., 0),
            (-0., 0x8000),
            (1., 0x3c00),
            (1. + 1. / 2048., 0x3c00),
            (1. + 3. / 2048., 0x3c02),
            (2f32.powi(-25), 0),
            (2f32.powi(-24), 1),
            (2f32.powi(-14), 0x400),
            (65504., 0x7bff),
            (65520., 0x7c00),
        ] {
            assert_eq!(super::half(f.to_bits()), h);
        }
    }
}
