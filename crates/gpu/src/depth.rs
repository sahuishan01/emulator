//! Original bounded B197 ZF32 attachment state. Public NVIDIA clb197 fields.
use crate::stencil::{Face, Outcome};
use crate::{ColorClear, ExecutionError as E, GpuVa};
use std::sync::{
    atomic::{AtomicU32, Ordering},
    OnceLock,
};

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
    /// The same storage in the terms of a color target.
    pub(crate) fn surface(&self) -> ColorClear {
        FragmentDepth {
            function: 0,
            shift: self.depth_shift,
            address: self.address,
            rect: self.rect,
            size: [self.width, self.height],
            pitch: (self.width * 4).next_multiple_of(64),
            rows: 8 * self.block_height,
        }
        .surface()
    }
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
            let stencil_shift = stencil_shift(shift);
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
    /// Whether the attachment has a stencil byte. Without one the stencil test
    /// always passes.
    pub(crate) fn has_stencil(&self) -> Result<bool, &'static str> {
        match (self.select, self.target[2]) {
            (Some(0), _) | (Some(1), Some(10)) => Ok(false),
            (Some(1), Some(0x14 | 0x16)) => Ok(true),
            _ => Err("stencil-format"),
        }
    }
    pub(crate) fn stencil_mask(&self) -> Option<u32> {
        self.stencil_mask
    }
    /// The tests of a draw with color, `depth` telling if the depth test is
    /// on. Without it depths neither matter nor change.
    pub(crate) fn color_test(
        &self,
        color: &crate::clear::ColorRegisters,
        depth: bool,
        stencil: Option<[Face; 2]>,
    ) -> Result<DepthTest, &'static str> {
        let write = match self.write {
            _ if !depth => false,
            Some(0) => false,
            Some(1) if self.read_only.unwrap_or(0) == 0 => true,
            _ => return Err("depth-write"),
        };
        if write {
            crate::layered::note("depth-write-with-color");
        }
        if stencil.is_some_and(|s| s.iter().any(Face::writes)) && self.read_only.unwrap_or(0) != 0 {
            return Err("stencil-readonly");
        }
        let function = match depth {
            true => self.compare().ok_or("depth-function")?,
            false => ALWAYS,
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
            function,
            shift: match self.target[2] {
                Some(0x14) => Some(8),
                Some(0x16) => Some(0),
                _ => None,
            },
            address,
            rect: color
                .fragment_rect(width, height)
                .map_err(|_| "depth-rectangle")?,
            size: [width, height],
            pitch,
            rows,
        };
        Ok(DepthTest {
            ranged: depth,
            stencil,
            ..DepthTest::new(surface, write)
        })
    }
    /// The comparison as 0 (never) to 7 (always), from either encoding.
    fn compare(&self) -> Option<u32> {
        match self.function? {
            f @ 0x200..=0x207 => Some(f - 0x200),
            f @ 1..=8 => Some(f - 1),
            _ => None,
        }
    }
    pub(crate) fn test_only(&self) -> bool {
        self.write == Some(0)
    }
    // Any comparison. It runs in primitive order when the draw is staged.
    pub(crate) fn indexed_target(
        &self,
        color: &crate::clear::ColorRegisters,
    ) -> Result<FragmentDepth, E> {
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
            function: self.compare().ok_or(E::UnsupportedDrawState)?,
            shift: match self.target[2] {
                Some(0x14) => Some(8),
                Some(0x16) => Some(0),
                _ => None,
            },
            address,
            rect,
            size: [width, height],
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
pub(crate) const ALWAYS: u32 = 7;
/// A depth from 0 to 1 as a 24-bit integer.
pub(crate) fn pack(value: f32) -> u32 {
    (f64::from(value) * 16777215.).round_ties_even() as u32
}
pub(crate) fn passes(function: u32, incoming: f32, stored: f32) -> bool {
    match function {
        0 => false,
        1 => incoming < stored,
        2 => incoming == stored,
        3 => incoming <= stored,
        4 => incoming > stored,
        5 => incoming != stored,
        6 => incoming >= stored,
        ALWAYS => true,
        _ => false,
    }
}
impl DepthState {
    pub(crate) fn passes(&self, incoming: f32, stored: f32) -> bool {
        passes(self.function, incoming, stored)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct FragmentDepth {
    /// Comparison for a draw that writes depth: 0 (never) to 7 (always).
    pub function: u32,
    pub shift: Option<u32>,
    pub address: GpuVa,
    pub rect: [u32; 4],
    size: [u32; 2],
    pitch: u32,
    rows: u32,
}
/// Formats of depth attachments, none of which is one of a color target.
pub(crate) const ZF32: u32 = 0x0a;
pub(crate) const Z24S8: u32 = 0x14;
pub(crate) const S8Z24: u32 = 0x16;
/// Where the depth starts in a word that also holds a stencil byte.
pub(crate) fn packed_shift(format: u32) -> Option<u32> {
    match format {
        Z24S8 => Some(8),
        S8Z24 => Some(0),
        _ => None,
    }
}
impl FragmentDepth {
    /// The same storage in the terms of a color target.
    pub fn surface(self) -> ColorClear {
        let [width, height] = self.size;
        ColorClear {
            address: self.address,
            width,
            height,
            format: match self.shift {
                None => ZF32,
                Some(0) => S8Z24,
                Some(_) => Z24S8,
            },
            rect: self.rect,
            block_height: Some(self.rows / 8),
            storage_height: height,
            pitch: self.pitch,
            block_depth: 1,
            slice: 0,
            color: [0; 4],
            mask: 15,
            encode_srgb: false,
        }
    }
    pub fn offset(self, x: u32, y: u32) -> u64 {
        let block = (y / self.rows * self.pitch + x / 16 * 64) * self.rows;
        let gob = y % self.rows / 8 * 512;
        u64::from(block + gob) + offset((x % 16) as usize, (y % 8) as usize) as u64
    }
}

/// The word that an incoming depth leaves in place of `prior`, or `None` if it
/// fails the test. Packed words keep their stencil byte.
pub(crate) fn store(function: u32, shift: Option<u32>, value: f32, prior: u32) -> Option<u32> {
    // Every 24-bit integer is exactly representable by f32.
    let (word, incoming, stored) = match shift {
        Some(shift) => {
            let depth = (f64::from(value) * 16777215.).round_ties_even() as u32;
            let stencil = prior & !(0xffffffu32 << shift);
            let stored = (prior >> shift) & 0xffffff;
            (stencil | (depth << shift), depth as f32, stored as f32)
        }
        None => (value.to_bits(), value, f32::from_bits(prior)),
    };
    passes(function, incoming, stored).then_some(word)
}

/// Change packed rows from what the guest stores to words with the depth in
/// the low bits. Others stay as they are.
pub(crate) fn to_host(format: u32, rows: &mut [u8]) {
    if packed_shift(format) == Some(8) {
        each_word(rows, |w| w.rotate_right(8));
    }
}
/// The reverse of [`to_host`].
pub(crate) fn from_host(format: u32, rows: &mut [u8]) {
    if packed_shift(format) == Some(8) {
        each_word(rows, |w| w.rotate_left(8));
    }
}
fn each_word(rows: &mut [u8], change: impl Fn(u32) -> u32) {
    for word in rows.chunks_exact_mut(4) {
        let value = u32::from_le_bytes([word[0], word[1], word[2], word[3]]);
        word.copy_from_slice(&change(value).to_le_bytes());
    }
}

/// Where the stencil byte starts beside a packed depth.
fn stencil_shift(depth_shift: u32) -> u32 {
    if depth_shift == 0 {
        24
    } else {
        0
    }
}

/// The depth attachment of a draw that also has color. Triangles are tested
/// in order, each against what the ones before it left.
pub(crate) struct DepthTest {
    surface: FragmentDepth,
    write: bool,
    /// Depths outside 0 to 1 are refused, unless the depth test is off.
    ranged: bool,
    /// For triangles that face the viewer and those that do not.
    stencil: Option<[Face; 2]>,
    /// Read when the first triangle is shaded here. A draw on a device never
    /// needs it.
    depths: OnceLock<Depths>,
}
struct Depths {
    before: Vec<u8>,
    /// Atomic only because the pixels of one triangle are shared by threads,
    /// which do not write. Empty if the draw changes nothing.
    current: Vec<AtomicU32>,
}
fn words(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    let words = bytes.chunks_exact(4);
    words.map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]]))
}
impl DepthTest {
    pub fn new(surface: FragmentDepth, write: bool) -> Self {
        Self {
            surface,
            write,
            ranged: true,
            stencil: None,
            depths: OnceLock::new(),
        }
    }
    /// Read the attachment as it is before the draw, unless that was done.
    pub fn load(&self, read: &crate::fragment_texture::Read<'_>) -> Result<(), &'static str> {
        if self.depths.get().is_some() {
            return Ok(());
        }
        let FragmentDepth {
            address,
            size,
            pitch,
            rows,
            ..
        } = self.surface;
        let n = (pitch * size[1].next_multiple_of(rows)) as usize;
        let before = read(address.0, n, crate::fragment_texture::Snapshot::Depth)?;
        if before.len() != n {
            return Err("depth-length");
        }
        self.start(before);
        Ok(())
    }
    fn start(&self, before: Vec<u8>) {
        let stencil = self.stencil.iter().flatten().any(Face::writes);
        let current = match self.write || stencil {
            true => words(&before).map(AtomicU32::new).collect(),
            false => vec![],
        };
        let _ = self.depths.set(Depths { before, current });
    }
    pub fn writes(&self) -> bool {
        self.write
    }
    /// The stencil test for triangles of one side.
    pub fn stencil(&self, back: bool) -> Option<&Face> {
        self.stencil.as_ref().map(|s| &s[usize::from(back)])
    }
    /// Update the stencil for pixels of a complete triangle. It contains each
    /// pixel once.
    pub fn write_stencils(&self, back: bool, pixels: &[([u32; 2], Outcome)]) {
        let (Some(depths), Some(face), Some(shift)) =
            (self.depths.get(), self.stencil(back), self.surface.shift)
        else {
            return;
        };
        let at = stencil_shift(shift);
        for &([x, y], outcome) in pixels {
            let word = &depths.current[self.surface.offset(x, y) as usize / 4];
            let old = word.load(Ordering::Relaxed);
            let new = face.apply(outcome, (old >> at) as u8);
            word.store(
                old & !(0xff << at) | u32::from(new) << at,
                Ordering::Relaxed,
            );
        }
    }
    /// Forget what triangles wrote, because the draw starts again.
    pub fn restart(&self) {
        let Some(depths) = self.depths.get() else {
            return;
        };
        for (word, before) in depths.current.iter().zip(words(&depths.before)) {
            word.store(before, Ordering::Relaxed);
        }
    }
    /// Keep the depths of the passed pixels of a complete triangle.
    pub fn write(&self, pixels: &[([u32; 2], u32)]) {
        let Some(depths) = self.depths.get() else {
            return;
        };
        for &([x, y], value) in pixels {
            let word = &depths.current[self.surface.offset(x, y) as usize / 4];
            let value = match self.surface.shift {
                Some(shift) => {
                    let stencil = word.load(Ordering::Relaxed) & !(0xffffff << shift);
                    stencil | pack(f32::from_bits(value)) << shift
                }
                None => value,
            };
            word.store(value, Ordering::Relaxed);
        }
    }
    /// Addresses and bytes that all triangles together changed.
    pub fn changes(&self) -> Vec<(u64, Vec<u8>)> {
        let mut runs: Vec<(u64, Vec<u8>)> = vec![];
        let mut last = None;
        let Some(depths) = self.depths.get() else {
            return runs;
        };
        let pairs = depths.current.iter().zip(words(&depths.before));
        for (i, (word, before)) in pairs.enumerate() {
            let word = word.load(Ordering::Relaxed);
            if word == before {
                continue;
            }
            match runs.last_mut() {
                Some((_, bytes)) if last == Some(i.wrapping_sub(1)) => {
                    bytes.extend(word.to_le_bytes());
                }
                _ => runs.push((
                    self.surface.address.0 + 4 * i as u64,
                    word.to_le_bytes().to_vec(),
                )),
            }
            last = Some(i);
        }
        runs
    }
    pub fn surface(&self) -> FragmentDepth {
        self.surface
    }
    /// The result of the stencil test and then the depth test.
    pub fn outcome(&self, x: u32, y: u32, value: f32, back: bool) -> Result<Outcome, &'static str> {
        let [left, top, right, bottom] = self.surface.rect;
        if x < left
            || x >= right
            || y < top
            || y >= bottom
            || self.ranged && !(0.0..=1.).contains(&value)
        {
            return Err("depth-sample");
        }
        let i = self.surface.offset(x, y) as usize;
        let depths = self.depths.get().ok_or("depth-unloaded")?;
        let word = if depths.current.is_empty() {
            let word = depths.before.get(i..i + 4).ok_or("depth-range")?;
            u32::from_le_bytes(word.try_into().unwrap())
        } else {
            let word = depths.current.get(i / 4).ok_or("depth-range")?;
            word.load(Ordering::Relaxed)
        };
        if let (Some(face), Some(shift)) = (self.stencil(back), self.surface.shift) {
            if !face.accepts((word >> stencil_shift(shift)) as u8) {
                return Ok(Outcome::StencilFail);
            }
        }
        let (incoming, stored) = if let Some(shift) = self.surface.shift {
            // Every 24-bit integer is exactly representable by f32.
            (pack(value) as f32, ((word >> shift) & 0xffffff) as f32)
        } else {
            (value, f32::from_bits(word))
        };
        Ok(match passes(self.surface.function, incoming, stored) {
            true => Outcome::Pass,
            false => Outcome::DepthFail,
        })
    }
    #[cfg(test)]
    fn accepts(&self, x: u32, y: u32, value: f32) -> Result<bool, &'static str> {
        let outcome = self.outcome(x, y, value, false)?;
        Ok(outcome == Outcome::Pass)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_device_has_the_depth_in_the_low_bits() {
        for (format, stored) in [
            (Z24S8, 0xfedc_baa5u32),
            (S8Z24, 0xa5fe_dcba),
            (ZF32, 0xa5fe_dcba),
        ] {
            let mut rows = stored.to_le_bytes().repeat(3);
            to_host(format, &mut rows);
            assert_eq!(rows, 0xa5fe_dcbau32.to_le_bytes().repeat(3));
            from_host(format, &mut rows);
            assert_eq!(rows, stored.to_le_bytes().repeat(3));
        }
    }
    #[test]
    fn color_depth_test_ignores_stencil_and_respects_tiled_bounds() {
        for shift in [Some(0), Some(8), None] {
            let surface = FragmentDepth {
                function: ALWAYS,
                shift,
                address: GpuVa(0),
                rect: [1, 1, 32, 16],
                size: [32, 16],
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
            let short = data[..i + 3].to_vec();
            let mut test = DepthTest::new(surface, false);
            test.start(data);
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
                test.surface.function = function as u32;
                assert_eq!(
                    [0.25, 0.5, 0.75].map(|z| test.accepts(29, 14, z).unwrap()),
                    expected
                );
            }
            assert!(test.accepts(0, 1, 0.).is_err());
            assert!(test.accepts(32, 1, 0.).is_err());
            assert!(test.accepts(29, 14, f32::NAN).is_err());
            let test = DepthTest::new(test.surface, false);
            assert_eq!(test.accepts(29, 14, 0.), Err("depth-unloaded"));
            test.start(short);
            assert_eq!(test.accepts(29, 14, 0.), Err("depth-range"));
        }
    }
    #[test]
    fn triangles_with_color_see_the_depths_of_the_ones_before() {
        for (shift, before) in [
            (Some(0), 0xf580_0000),
            (Some(8), 0x8000_00bf),
            (None, 0.5f32.to_bits()),
        ] {
            let surface = FragmentDepth {
                function: 1,
                shift,
                address: GpuVa(0x1000),
                rect: [0, 0, 32, 16],
                size: [32, 16],
                pitch: 128,
                rows: 16,
            };
            let data = u32::to_le_bytes(before).repeat(512);
            let test = DepthTest::new(surface, true);
            assert!(test.changes().is_empty());
            test.start(data);
            let z = |v: f32| v.to_bits();
            assert!(test.accepts(5, 9, 0.25).unwrap());
            // Two neighbors in memory and one pixel of another block of rows.
            test.write(&[([4, 9], z(0.25)), ([5, 9], z(0.25)), ([20, 1], z(0.))]);
            assert!(!test.accepts(5, 9, 0.25).unwrap());
            assert!(test.accepts(5, 9, 0.125).unwrap());
            assert!(test.accepts(6, 9, 0.25).unwrap());
            let word = |v: f32| match shift {
                Some(shift) => before & !(0xffffff << shift) | pack(v) << shift,
                None => v.to_bits(),
            };
            let at = |x, y| 0x1000 + surface.offset(x, y);
            let mut expected = vec![
                (at(4, 9), [word(0.25).to_le_bytes(); 2].concat()),
                (at(20, 1), word(0.).to_le_bytes().to_vec()),
            ];
            expected.sort();
            assert_eq!(test.changes(), expected);
            test.restart();
            assert!(test.changes().is_empty());
            assert!(test.accepts(5, 9, 0.25).unwrap());
        }
    }
    #[test]
    fn fragment_addresses_match_clear_ranges_across_tiles_and_clipped_rows() {
        for rows in [8, 16, 32, 64, 128, 256] {
            let z = FragmentDepth {
                function: ALWAYS,
                shift: None,
                address: GpuVa(0),
                rect: [3, 5, 36, 259],
                size: [36, 259],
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
