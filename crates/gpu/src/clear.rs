//! Original MAXWELL_B color-clear subset, using NVIDIA's public clb197 interface.
//! One pitch-linear or fully tiled single-layer UNORM8 render target; no shader execution.
use crate::{ExecutionError, GpuVa};

pub const MAXWELL_B: u32 = 0xb197;
pub const RGBA8_UNORM: u32 = 0xd5;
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
    pub format: u32,
    pub rect: [u32; 4],
    pub color: [u32; 4],
    pub mask: u32,
}
impl ColorClear {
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

#[derive(Clone, Debug, Default)]
pub(crate) struct ColorRegisters {
    target: [Option<u32>; 9],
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
            0x800..=0x820 => self.target[((offset - 0x800) / 4) as usize] = Some(data),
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
        if set(self.target[5])? != 0x1000 {
            return Err(invalid());
        }
        let mut copy = self.clone();
        copy.color = [Some(0); 4];
        copy.control = Some(0x100);
        copy.plan(0x3c)
    }
    fn plan(&self, flags: u32) -> Result<ColorClear, ExecutionError> {
        // Reject depth/stencil, nonzero MRT/layer, empty masks and reserved bits.
        if flags == 0 || flags & !0x3c != 0 {
            return Err(invalid());
        }
        let mut target = [0; 9];
        for (out, input) in target.iter_mut().zip(self.target) {
            *out = set(input)?;
        }
        let [upper, lower, pitch, height, format, memory, third, array_pitch, layer] = target;
        // SET_COLOR_TARGET_WIDTH is bytes for pitch layout and pixels for
        // block-linear. Support complete blocks only, so no padding is touched.
        let (pitch, block_height) = match memory {
            0x1000 => (pitch, None),
            m if m & !0x70 == 0 && (m >> 4) <= 5 => {
                let gobs = 1u32 << (m >> 4);
                if lower % 512 != 0 || pitch > 4096 || pitch % 16 != 0 || height % (8 * gobs) != 0 {
                    return Err(invalid());
                }
                (pitch * 4, Some(gobs))
            }
            _ => return Err(invalid()),
        };
        if upper > 255
            || lower % 4 != 0
            || pitch == 0
            || pitch % 4 != 0
            || height == 0
            || height > 4096
            || pitch > 16384
            || ![RGBA8_UNORM, BGRA8_UNORM].contains(&format)
            || third != 1
            || array_pitch != 0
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
            || width * 4 > pitch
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
        if block_height.is_some() && (width * 4 != pitch || rect != [0, 0, width, height]) {
            return Err(invalid());
        }
        Ok(ColorClear {
            block_height,
            address: GpuVa((u64::from(upper) << 32) | u64::from(lower)),
            width,
            height,
            pitch,
            format,
            rect,
            color,
            mask: flags >> 2,
        })
    }
}
