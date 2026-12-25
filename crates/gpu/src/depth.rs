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
    pub clear_depth: bool,
    /// Value and write mask for the packed stencil byte.
    pub stencil: Option<(u8, u8)>,
    pub rect: [u32; 4],
    pub value: u32,
    pub before_draw: u32,
}
impl DepthClear {
    // Return the bits to replace and the value in physical storage order.
    // A full mask never needs a read from the old attachment.
    pub(crate) fn storage_word(&self) -> (u32, u32) {
        let Some(shift) = self.depth_shift else {
            return (u32::MAX, self.value);
        };
        let mut mask = 0;
        let mut bits = 0;
        if self.clear_depth {
            let z = (f64::from(f32::from_bits(self.value)) * 16777215.).round_ties_even() as u32;
            mask = 0xffffffu32 << shift;
            bits = z << shift;
        }
        if let Some((value, enabled)) = self.stencil {
            let stencil_shift = if shift == 0 { 24 } else { 0 };
            mask |= u32::from(enabled) << stencil_shift;
            bits |= u32::from(value) << stencil_shift;
        }
        (mask, bits & mask)
    }
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Registers {
    clear_value: Option<u32>,
    stencil_value: Option<u32>,
    stencil_mask: Option<u32>,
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
            0xda0 if data <= 255 => self.stencil_value = Some(data),
            0x139c => self.stencil_mask = Some(data),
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
        counts.insert(
            match self.target[2] {
                Some(10) => "depth-float",
                Some(0x14 | 0x16) => "depth-packed",
                _ => "depth-other",
            },
            1,
        );
        counts.insert(
            match self.size[2] {
                Some(1) => "depth-single-layer",
                _ => "depth-multiple-or-unknown",
            },
            1,
        );
        if self.layer.unwrap_or(0) != 0 {
            counts.insert("depth-offset-layer", 1);
        }
        if self.read_only.unwrap_or(0) != 0 {
            counts.insert("depth-readonly", 1);
        }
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
    pub(crate) fn color_test(
        &self,
        color: &crate::clear::ColorRegisters,
        read: &crate::fragment_texture::Read<'_>,
    ) -> Result<DepthTest, &'static str> {
        if self.write != Some(0) {
            return Err("depth-write-with-color");
        }
        let function = match self.function {
            Some(f @ 0x200..=0x207) => f - 0x200,
            Some(f @ 1..=8) => f - 1,
            _ => return Err("depth-function"),
        };
        crate::layered::note(
            [
                "z-never",
                "z-less",
                "z-equal",
                "z-lequal",
                "z-greater",
                "z-ne",
                "z-gequal",
                "z-always",
            ][function as usize],
        );
        let width = self.size[0].ok_or("depth-width")?;
        let height = self.size[1].ok_or("depth-height")?;
        let address = self
            .attachment(width, height, true)
            .map_err(|_| "depth-attachment")?;
        let rows = 8 << (self.target[3].ok_or("depth-layout")? >> 4);
        let pitch = (width * 4).next_multiple_of(64);
        let surface = FragmentDepth {
            shift: match self.target[2] {
                Some(0x14) => Some(8),
                Some(0x16) => Some(0),
                _ => None,
            },
            address,
            rect: color
                .fragment_rect(width, height)
                .map_err(|_| "depth-rectangle")?,
            pitch,
            rows,
        };
        let n = (pitch * height.next_multiple_of(rows)) as usize;
        let data = read(address.0, n, crate::fragment_texture::Snapshot::Depth)?;
        if data.len() != n {
            return Err("depth-length");
        }
        Ok(DepthTest {
            surface,
            data,
            state: DepthState {
                address,
                function,
                write: false,
                initial: Vec::new(),
            },
        })
    }
    pub(crate) fn test_only(&self) -> bool {
        self.write == Some(0)
    }
    pub(crate) fn indexed_target(
        &self,
        color: &crate::clear::ColorRegisters,
    ) -> Result<FragmentDepth, E> {
        if !matches!(self.function, Some(7 | 0x206)) || !matches!(self.target[2], Some(0x14 | 0x16))
        {
            return Err(E::UnsupportedDrawState);
        }
        self.write_target(color)
    }
    // Single-layer ALWAYS depth writes. Packed formats retain the stencil byte.
    pub(crate) fn fragment_target(
        &self,
        color: &crate::clear::ColorRegisters,
    ) -> Result<FragmentDepth, E> {
        if !matches!(self.function, Some(8 | 0x207)) {
            return Err(E::UnsupportedDrawState);
        }
        self.write_target(color)
    }
    fn write_target(&self, color: &crate::clear::ColorRegisters) -> Result<FragmentDepth, E> {
        if self.write != Some(1)
            || !matches!(self.target[2], Some(10 | 0x14 | 0x16))
            || self.read_only.unwrap_or(0) != 0
        {
            return Err(E::UnsupportedDrawState);
        }
        let width = required(self.size[0])?;
        let height = required(self.size[1])?;
        let address = self.attachment(width, height, true)?;
        let rect = color.fragment_rect(width, height)?;
        Ok(FragmentDepth {
            shift: match self.target[2] {
                Some(0x14) => Some(8),
                Some(0x16) => Some(0),
                _ => None,
            },
            address,
            rect,
            pitch: (width * 4).next_multiple_of(64),
            rows: 8 << (required(self.target[3])? >> 4),
        })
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
    pub(crate) fn classify(
        &self,
        color: &crate::clear::ColorRegisters,
        flags: u32,
    ) -> &'static str {
        match self.clear(color, flags) {
            Ok(_) => "depth-planned",
            Err(E::UninitializedRegister) => {
                if self.size.contains(&None) || self.target.contains(&None) {
                    "depth-missing"
                } else if self.select.is_none() {
                    "depth-missing-select"
                } else if self.bounds.is_none() {
                    "depth-missing-bounds"
                } else if flags & 2 != 0 && self.stencil_value.is_none() {
                    "stencil-missing-value"
                } else if flags & 2 != 0
                    && self.stencil_mask.is_none()
                    && color.respect_stencil_mask() == Ok(true)
                {
                    "stencil-missing-mask"
                } else if flags & 1 != 0 && self.clear_value.is_none() {
                    "depth-missing-value"
                } else {
                    "depth-missing-clip"
                }
            }
            Err(_) => match self.target[2] {
                Some(0x13) => "depth-z16",
                Some(0x19) => "depth-zf32-stencil",
                Some(10 | 0x14 | 0x16) => {
                    if flags & 2 != 0 && self.target[2] == Some(10) {
                        "stencil-without-plane"
                    } else if self.size[2] != Some(1) {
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
                        if self.bounds != Some(0) {
                            "depth-bounds-enabled"
                        } else if self.sparse.unwrap_or(0) != 0 {
                            "depth-sparse"
                        } else if self.target[1].is_some_and(|lo| lo & 511 != 0) {
                            "depth-base-alignment"
                        } else if self.size[0].is_some_and(|w| w <= 16)
                            && self.size[1].is_some_and(|h| h <= 8)
                        {
                            "depth-small-layout"
                        } else if self.clear_value.is_some_and(|v| {
                            !(0.0..=1.0).contains(&f32::from_bits(v)) || v == 0x80000000
                        }) {
                            "depth-clear-range"
                        } else {
                            "depth-layout-or-control"
                        }
                    }
                }
                _ => "depth-format",
            },
        }
    }
    pub(crate) fn clear(
        &self,
        color: &crate::clear::ColorRegisters,
        flags: u32,
    ) -> Result<DepthClear, E> {
        if !(1..=3).contains(&flags) {
            return Err(E::UnsupportedDrawState);
        }
        let clear_depth = flags & 1 != 0;
        let stencil = if flags & 2 != 0 {
            if !matches!(required(self.target[2])?, 0x14 | 0x16) {
                return Err(E::UnsupportedDrawState);
            }
            let mask = if color.respect_stencil_mask()? {
                u8::try_from(required(self.stencil_mask)?).map_err(|_| E::UnsupportedDrawState)?
            } else {
                u8::MAX
            };
            Some((required(self.stencil_value)? as u8, mask))
        } else {
            None
        };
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
        let value = if clear_depth {
            required(self.clear_value)?
        } else {
            0
        };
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
            clear_depth,
            stencil,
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
            // The first GOB is at offset zero regardless of block height.
            // The probe uses the tiled path even on a sub-GOB clip. The
            // production single-GOB backend still requires its exact layout.
            || (width <= 16 && height <= 8 && (block != 0 || array_pitch != 0)
                && !(clearing && crate::layered::trial()))
            || (!clearing && array_pitch != 0)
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

#[derive(Clone, Copy)]
pub(crate) struct FragmentDepth {
    pub shift: Option<u32>,
    pub address: GpuVa,
    pub rect: [u32; 4],
    pitch: u32,
    rows: u32,
}
impl FragmentDepth {
    pub fn offset(self, x: u32, y: u32) -> u64 {
        let block = (y / self.rows * self.pitch + x / 16 * 64) * self.rows;
        let gob = y % self.rows / 8 * 512;
        u64::from(block + gob) + offset((x % 16) as usize, (y % 8) as usize) as u64
    }
}

/// Immutable pre-launch depth attachment for a color-only draw.
pub(crate) struct DepthTest {
    surface: FragmentDepth,
    data: Vec<u8>,
    state: DepthState,
}
impl DepthTest {
    pub fn surface(&self) -> FragmentDepth {
        self.surface
    }
    pub fn accepts(&self, x: u32, y: u32, value: f32) -> Result<bool, &'static str> {
        let [left, top, right, bottom] = self.surface.rect;
        if x < left || x >= right || y < top || y >= bottom || !(0.0..=1.).contains(&value) {
            return Err("depth-sample");
        }
        let i = self.surface.offset(x, y) as usize;
        let word = u32::from_le_bytes(
            self.data
                .get(i..i + 4)
                .ok_or("depth-range")?
                .try_into()
                .unwrap(),
        );
        let (incoming, stored) = if let Some(shift) = self.surface.shift {
            // Every 24-bit integer is exactly representable by f32.
            (
                (f64::from(value) * 16777215.).round_ties_even() as f32,
                ((word >> shift) & 0xffffff) as f32,
            )
        } else {
            (value, f32::from_bits(word))
        };
        Ok(self.state.passes(incoming, stored))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn color_depth_test_ignores_stencil_and_respects_tiled_bounds() {
        for shift in [Some(0), Some(8), None] {
            let surface = FragmentDepth {
                shift,
                address: GpuVa(0),
                rect: [1, 1, 32, 16],
                pitch: 128,
                rows: 16,
            };
            let mut data = vec![0; 2048];
            let i = surface.offset(29, 14) as usize;
            let raw = match shift {
                Some(0) => 0xf5800000,
                Some(8) => 0x800000bf,
                _ => 0.5f32.to_bits(),
            };
            data[i..i + 4].copy_from_slice(&raw.to_le_bytes());
            let mut test = DepthTest {
                surface,
                data,
                state: DepthState {
                    address: GpuVa(0),
                    function: 0,
                    write: false,
                    initial: vec![],
                },
            };
            for (function, expected) in [
                [false, false, false],
                [true, false, false],
                [false, true, false],
                [true, true, false],
                [false, false, true],
                [true, false, true],
                [false, true, true],
                [true, true, true],
            ]
            .into_iter()
            .enumerate()
            {
                test.state.function = function as u32;
                assert_eq!(
                    [0.25, 0.5, 0.75].map(|z| test.accepts(29, 14, z).unwrap()),
                    expected
                );
            }
            assert!(test.accepts(0, 1, 0.).is_err());
            assert!(test.accepts(32, 1, 0.).is_err());
            assert!(test.accepts(29, 14, f32::NAN).is_err());
            test.data.truncate(i + 3);
            assert_eq!(test.accepts(29, 14, 0.), Err("depth-range"));
        }
    }
    #[test]
    fn fragment_addresses_match_clear_ranges_across_tiles_and_clipped_rows() {
        for rows in [8, 16, 32, 64, 128, 256] {
            let z = FragmentDepth {
                shift: None,
                address: GpuVa(0),
                rect: [3, 5, 36, 259],
                pitch: 192,
                rows,
            };
            let mut addresses: Vec<_> = (5..259)
                .flat_map(|y| (3..36).map(move |x| z.offset(x, y)))
                .collect();
            addresses.sort_unstable();
            let runs =
                crate::clear::tiled_runs([12, 5, 144, 259], 192, 259, rows / 8, 1, 0).unwrap();
            let expected: Vec<_> = runs
                .into_iter()
                .flat_map(|(addr, n)| (addr..addr + n as u64).step_by(4))
                .collect();
            assert_eq!(addresses, expected);
        }
    }
}
