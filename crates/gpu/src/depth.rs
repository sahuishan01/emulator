//! Original bounded B197 ZF32 attachment state. Public NVIDIA clb197 fields.
use crate::{ColorClear, ExecutionError as E, GpuVa};

#[derive(Clone, Debug)]
pub struct DepthState {
    pub address: GpuVa,
    pub function: u32,
    pub write: bool,
    pub initial: Vec<u32>,
}
#[derive(Clone, Copy, Debug)]
pub struct DepthClear {
    pub address: GpuVa,
    pub width: u32,
    pub height: u32,
    pub block_height: u32,
    /// Packed 24-bit depth starts at this bit. None denotes ZF32.
    pub depth_shift: Option<u32>,
    pub rect: [u32; 4],
    pub value: u32,
    pub before_draw: u32,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Registers {
    clear_value: Option<u32>,
    target: [Option<u32>; 5],
    size: [Option<u32>; 3],
    read_only: Option<u32>,
    sparse: Option<u32>,
    select: Option<u32>,
    layer: Option<u32>,
    write: Option<u32>,
    function: Option<u32>,
    bounds: Option<u32>,
}
fn required(v: Option<u32>) -> Result<u32, E> {
    v.ok_or(E::UninitializedRegister)
}
impl Registers {
    pub(crate) fn write(&mut self, offset: u32, data: u32) -> bool {
        match offset {
            0xd90 => self.clear_value = Some(data),
            0xfe0..=0xff0 => self.target[((offset - 0xfe0) / 4) as usize] = Some(data),
            0x1228..=0x1230 => self.size[((offset - 0x1228) / 4) as usize] = Some(data),
            0x7f8 => self.read_only = Some(data),
            0x1208 => self.sparse = Some(data),
            0x1538 => self.select = Some(data),
            0x179c => self.layer = Some(data),
            0x12e8 => self.write = Some(data),
            0x130c => self.function = Some(data),
            0x19bc => self.bounds = Some(data),
            _ => return false,
        }
        true
    }
    /// ZT_SELECT is a target count independent of DEPTH_TEST and
    /// DEPTH_WRITE. Only an explicit zero can remove the attachment.
    pub(crate) fn no_draw_target(&self) -> bool {
        self.select == Some(0)
            && self.bounds == Some(0)
            && matches!(self.write, Some(0 | 1))
            && matches!(self.function, Some(1..=8 | 0x200..=0x207))
    }

    pub(crate) fn profile_draw(
        &self,
        counts: &mut std::collections::BTreeMap<&'static str, usize>,
    ) {
        counts.insert(
            match self.select {
                Some(0) => "no-depth-target",
                Some(1) => "depth-target-selected",
                _ => "depth-target-unknown",
            },
            1,
        );
        if self.write == Some(1) {
            counts.insert("depth-write", 1);
        }
        if self.bounds == Some(1) {
            counts.insert("depth-bounds", 1);
        }
        if matches!(self.function, Some(8 | 0x207)) {
            counts.insert("depth-always", 1);
        }
    }
    pub(crate) fn plan(&self, color: ColorClear) -> Result<DepthState, E> {
        let address = self.attachment(color.width, color.height, false)?;
        let write = required(self.write)?;
        let raw_function = required(self.function)?;
        let function = match raw_function {
            0x200..=0x207 => raw_function - 0x200,
            1..=8 => raw_function - 1,
            _ => return Err(E::UnsupportedDrawState),
        };
        if write > 1 || required(self.read_only)? != 1 - write {
            return Err(E::UnsupportedDrawState);
        }
        Ok(DepthState {
            address,
            function,
            write: write != 0,
            initial: Vec::new(),
        })
    }
    pub(crate) fn classify(&self, color: &crate::clear::ColorRegisters) -> &'static str {
        match self.clear(color) {
            Ok(_) => "depth-planned",
            Err(E::UninitializedRegister) => {
                if self.size.contains(&None) || self.target.contains(&None) {
                    "depth-missing"
                } else if self.select.is_none() {
                    "depth-missing-select"
                } else if self.bounds.is_none() {
                    "depth-missing-bounds"
                } else if self.clear_value.is_none() {
                    "depth-missing-value"
                } else {
                    "depth-missing-clip"
                }
            }
            Err(_) => match self.target[2] {
                Some(0x13) => "depth-z16",
                Some(0x19) => "depth-zf32-stencil",
                Some(10 | 0x14 | 0x16) => {
                    if self.size[2] != Some(1) {
                        "depth-array"
                    } else if self.target[3].is_some_and(|b| b & !0x70 != 0 || b > 0x50) {
                        "depth-block"
                    } else if self.select == Some(0) {
                        "depth-disabled"
                    } else if self.read_only == Some(1) {
                        "depth-readonly"
                    } else if self.layer.is_some_and(|v| v != 0) {
                        "depth-layer"
                    } else if self.size[0]
                        .zip(self.size[1])
                        .is_some_and(|(w, h)| color.depth_rect(w, h).is_err())
                    {
                        "depth-clip"
                    } else {
                        "depth-layout-or-control"
                    }
                }
                _ => "depth-format",
            },
        }
    }
    pub(crate) fn clear(&self, color: &crate::clear::ColorRegisters) -> Result<DepthClear, E> {
        let width = required(self.size[0])?;
        let height = required(self.size[1])?;
        let address = self.attachment(width, height, true)?;
        // Tegra single-layer clear initialization can omit these controls.
        // Model reset as writable, dense and layer zero only for clears.
        // An explicit read-only or sparse setting still rejects the operation,
        // and all touched bytes must be backed and writable at preparation.
        if self.read_only.unwrap_or(0) != 0 {
            return Err(E::UnsupportedDrawState);
        }
        let value = required(self.clear_value)?;
        if !f32::from_bits(value).is_finite()
            || !(0.0..=1.0).contains(&f32::from_bits(value))
            || value == 0x80000000
        {
            return Err(E::UnsupportedDrawState);
        }
        Ok(DepthClear {
            address,
            width,
            height,
            depth_shift: match required(self.target[2])? {
                0x14 => Some(8), // Z24S8
                0x16 => Some(0), // S8Z24
                _ => None,
            },
            block_height: 1 << (required(self.target[3])? >> 4),
            rect: color.depth_rect(width, height)?,
            value,
            before_draw: 0,
        })
    }
    fn attachment(&self, width: u32, height: u32, clearing: bool) -> Result<GpuVa, E> {
        let mut target = [0; 5];
        for (a, b) in target.iter_mut().zip(self.target) {
            *a = required(b)?;
        }
        let mut size = [0; 3];
        for (a, b) in size.iter_mut().zip(self.size) {
            *a = required(b)?;
        }
        let [upper, lower, format, block, array_pitch] = target;
        let control = |value: Option<u32>| {
            if clearing {
                Ok(value.unwrap_or(0))
            } else {
                required(value)
            }
        };
        if upper > 255
            || lower & 511 != 0
            || (format != 0xa && !(clearing && matches!(format, 0x14 | 0x16)))
            || block & !0x70 != 0
            || block > 0x50
            || (!clearing && (block != 0 || width > 16 || height > 8))
            // Keep small surfaces in the original single-GOB layout.
            || (width <= 16 && height <= 8 && block != 0)
            // A single layer at index zero never advances by the array pitch.
            || (array_pitch != 0 && (!clearing || (width <= 16 && height <= 8)))
            || size != [width, height, 1]
            || width == 0
            || height == 0
            || width > 4096
            || height > 4096
            || control(self.sparse)? != 0
            || required(self.select)? != 1
            || control(self.layer)? != 0
            || required(self.bounds)? != 0
        {
            return Err(E::UnsupportedDrawState);
        }
        Ok(GpuVa((u64::from(upper) << 32) | u64::from(lower)))
    }
}
/// One generic 16Bx2 64-byte x 8-row GOB, bounded by attachment validation.
pub(crate) fn offset(x: usize, y: usize) -> usize {
    (x & 3) * 4 + (y & 1) * 16 + ((x >> 2) & 1) * 32 + ((y >> 1) & 3) * 64 + ((x >> 3) & 1) * 256
}
impl DepthState {
    pub(crate) fn passes(&self, incoming: f32, stored: f32) -> bool {
        match self.function {
            0 => false,
            1 => incoming < stored,
            2 => incoming == stored,
            3 => incoming <= stored,
            4 => incoming > stored,
            5 => incoming != stored,
            6 => incoming >= stored,
            7 => true,
            _ => false,
        }
    }
}
