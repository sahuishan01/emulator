//! Original MAXWELL_B color-clear subset, using NVIDIA's public clb197 interface.
//! One selected pitch-linear or block-linear surface slice per operation.
use crate::{ExecutionError, GpuVa};

pub const MAXWELL_B: u32 = 0xb197;
pub const RGBA8_SRGB: u32 = 0xd6;
pub const BGRA8_SRGB: u32 = 0xd0;
pub const RGBA8_UNORM: u32 = 0xd5;
pub const R8_UINT: u32 = 0xf6;
pub const R8_UNORM: u32 = 0xf3;
pub const RGBA32_FLOAT: u32 = 0xc0;
pub const RGB10A2_UNORM: u32 = 0xd1;
pub const RGB11_FLOAT: u32 = 0xe0;
pub const RG16_SNORM: u32 = 0xdb;
pub const RGBA16_FLOAT: u32 = 0xca;
pub const R16_FLOAT: u32 = 0xf2;
pub const RG16_FLOAT: u32 = 0xde;
pub const R32_FLOAT: u32 = 0xe5;
pub const RG32_FLOAT: u32 = 0xcb;
pub const RG8_UNORM: u32 = 0xea;
pub const BGRA8_UNORM: u32 = 0xcf;

/// Backend-neutral validated operation. Color remains in logical RGBA order;
/// format determines byte order in guest backing. Rect bounds are exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ColorClear {
    pub address: GpuVa,
    pub width: u32,
    pub height: u32,
    /// Physical rows per plane before rounding to a block boundary.
    pub storage_height: u32,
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
    pub encode_srgb: bool,
}
impl ColorClear {
    pub(crate) fn pixel_bytes(&self) -> u32 {
        pixel_bytes(self.format)
    }

    fn rgb11(self) -> u32 {
        let [r, g, b, _] = self.color;
        ufloat(r, 6) | (ufloat(g, 6) << 11) | (ufloat(b, 5) << 22)
    }

    fn rgb10a2(self) -> u32 {
        let [r, g, b, a] = self.color.map(|v| f32::from_bits(v).clamp(0.0, 1.0));
        let q = |v: f32, max: f32| (v * max).round_ties_even() as u32;
        q(r, 1023.0) | (q(g, 1023.0) << 10) | (q(b, 1023.0) << 20) | (q(a, 3.0) << 30)
    }

    pub(crate) fn fragment_bytes(self) -> Option<[u8; 16]> {
        let mut out = [0u8; 16];
        if self.format == RGBA32_FLOAT {
            for (dst, bits) in out.chunks_exact_mut(4).zip(self.color) {
                dst.copy_from_slice(&bits.to_le_bytes());
            }
            return Some(out);
        }
        if matches!(self.format, RGBA16_FLOAT | RG32_FLOAT) {
            let [r, g, b, a] = self.color;
            let words = match self.format {
                RG32_FLOAT => [r, g],
                _ => [[r, g], [b, a]].map(|v| half_pair(v)),
            };
            for (dst, word) in out.chunks_exact_mut(4).zip(words) {
                dst.copy_from_slice(&word.to_le_bytes());
            }
            return Some(out);
        }
        out[..4].copy_from_slice(&self.fragment_word()?.to_le_bytes());
        Some(out)
    }

    pub(crate) fn fragment_word(self) -> Option<u32> {
        Some(match self.format {
            R8_UNORM => u32::from(self.rgba8()[0]),
            // An integer result keeps its low bits.
            R8_UINT => self.color[0] & 255,
            R16_FLOAT => u32::from(half(self.color[0])),
            RG16_FLOAT => half_pair([self.color[0], self.color[1]]),
            R32_FLOAT => self.color[0],
            RG8_UNORM => {
                let [r, g, ..] = self.rgba8();
                u32::from_le_bytes([r, g, 0, 0])
            }
            RGB10A2_UNORM => self.rgb10a2(),
            RGB11_FLOAT => self.rgb11(),
            RGBA8_UNORM | BGRA8_UNORM | RGBA8_SRGB | BGRA8_SRGB => {
                u32::from_le_bytes(self.storage_color().0)
            }
            _ => return None,
        })
    }

    // Whole-pixel patterns for formats outside the byte-mask RGBA8 path.
    pub(crate) fn pattern(&self) -> Option<Vec<u8>> {
        let [r, g, _, _] = self.color;
        Some(match self.format {
            // Unsigned integer conversion retains the low component bits
            // (Vulkan Clear Values, VkClearColorValue.uint32).
            R8_UINT => vec![self.color[0] as u8],
            R8_UNORM => vec![self.rgba8()[0]],
            R16_FLOAT => half(r).to_le_bytes().to_vec(),
            RG16_FLOAT => half_pair([r, g]).to_le_bytes().to_vec(),
            R32_FLOAT => r.to_le_bytes().to_vec(),
            RG32_FLOAT => [r, g].into_iter().flat_map(u32::to_le_bytes).collect(),
            RG8_UNORM => self.rgba8()[..2].to_vec(),
            RGBA16_FLOAT => self
                .color
                .into_iter()
                .flat_map(|v| half(v).to_le_bytes())
                .collect(),
            RGBA32_FLOAT => self.color.into_iter().flat_map(u32::to_le_bytes).collect(),
            RG16_SNORM => [r, g]
                .into_iter()
                .flat_map(|v| {
                    ((f32::from_bits(v).clamp(-1., 1.) * 32767.).round_ties_even() as i16)
                        .to_le_bytes()
                })
                .collect(),
            RGB10A2_UNORM => self.rgb10a2().to_le_bytes().to_vec(),
            RGB11_FLOAT => self.rgb11().to_le_bytes().to_vec(),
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
        tiled_runs(
            [left, top, right, bottom],
            self.pitch,
            self.storage_height,
            gobs,
            self.block_depth,
            self.slice,
        )
    }

    /// Address a color pixel on a validated single-slice target.
    /// A tiled horizontal span is contiguous only within a 16-byte sector.
    pub(crate) fn draw_offset(&self, x: u32, y: u32) -> u64 {
        let byte = x * self.pixel_bytes();
        match self.block_height {
            None => u64::from(y * self.pitch + byte),
            Some(gobs) => {
                let rows = 8 * gobs;
                // Consecutive XY blocks of a volume interleave block_depth
                // slices. A fixed layer can span more than one depth block.
                let block = u64::from((y / rows * self.pitch + byte / 64 * 64) * rows)
                    * u64::from(self.block_depth);
                let gob = (y % rows) / 8 * 512;
                self.slice_offset(rows)
                    + block
                    + u64::from(gob)
                    + crate::depth::offset((byte % 64 / 4) as usize, (y % 8) as usize) as u64
                    + u64::from(byte % 4)
            }
        }
    }

    /// Storage identity used to match texel reads against this output.
    /// Interleaved volume slices have no equivalent 2D texture view.
    pub(crate) fn fragment_target(&self) -> Option<crate::fragment_texture::FragmentTarget> {
        (self.block_depth == 1 && self.slice == 0).then(|| {
            crate::fragment_texture::FragmentTarget {
                address: self.address.0,
                stride: self.pitch as usize,
                block_height_log2: self.block_height.map(|gobs| gobs.trailing_zeros() as u8),
                bytes: self.pixel_bytes() as usize,
            }
        })
    }

    pub(crate) fn is_depth(&self) -> bool {
        use crate::depth::{S8Z24, Z24S8, ZF32};
        matches!(self.format, ZF32 | Z24S8 | S8Z24)
    }
    /// Results of a program are floats unless the format holds integers.
    pub(crate) fn takes_floats(&self) -> bool {
        self.format != R8_UINT
    }

    fn slice_offset(&self, rows: u32) -> u64 {
        tiled_slice_offset(
            self.pitch,
            self.storage_height,
            rows,
            self.block_depth,
            self.slice,
        )
    }

    pub fn rgba8(self) -> [u8; 4] {
        self.color
            .map(|v| (f32::from_bits(v).clamp(0.0, 1.0) * 255.0).round() as u8)
    }
    pub(crate) fn storage_color(self) -> ([u8; 4], u32) {
        let mut color = self.rgba8();
        let mut mask = self.mask;
        if self.encode_srgb {
            for (channel, bits) in color[..3].iter_mut().zip(self.color) {
                *channel = encode_srgb(f32::from_bits(bits));
            }
        }
        if matches!(self.format, BGRA8_UNORM | BGRA8_SRGB) {
            color.swap(0, 2);
            mask = (mask & 10) | ((mask & 1) << 2) | ((mask & 4) >> 2);
        }
        (color, mask)
    }
}

/// The stored channel for a linear value.
pub(crate) fn encode_srgb(value: f32) -> u8 {
    let v = f64::from(value).clamp(0., 1.);
    let encoded = if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.powf(1. / 2.4) - 0.055
    };
    (encoded * 255.).round() as u8
}
fn pixel_bytes(format: u32) -> u32 {
    match format {
        R8_UNORM | R8_UINT => 1,
        R16_FLOAT | RG8_UNORM => 2,
        RGBA16_FLOAT | RG32_FLOAT => 8,
        RGBA32_FLOAT => 16,
        _ => 4,
    }
}
/// Two channels in one word, the first one in its low half.
pub(crate) fn half_pair([a, b]: [u32; 2]) -> u32 {
    u32::from(half(a)) | u32::from(half(b)) << 16
}
pub(crate) fn half(bits: u32) -> u16 {
    ((bits >> 16) as u16 & 0x8000) | ufloat(bits & 0x7fff_ffff, 10) as u16
}
// Round a finite binary32 directly to five exponent bits and the requested
// mantissa precision. Avoid double rounding packed R11G11B10 via binary16.
// Finite numbers stay finite in the packed floats, which have fewer than ten.
pub(crate) fn ufloat(bits: u32, precision: u32) -> u32 {
    if bits >> 31 != 0 {
        return 0;
    }
    let exp = ((bits >> 23) & 255) as i32 - 127;
    if exp < -15 - precision as i32 {
        return 0;
    }
    let infinite = 31 << precision;
    let largest = infinite - u32::from(precision < 10);
    if exp > 15 {
        return if exp == 128 { infinite } else { largest };
    }
    let shift = 23 - precision + (-14 - exp).max(0) as u32;
    let mantissa = (bits & 0x7fffff) | 0x800000;
    let rounded = (mantissa + (1 << (shift - 1)) - 1 + ((mantissa >> shift) & 1)) >> shift;
    ((((exp + 14).max(0) as u32) << precision) + rounded).min(largest)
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
    srgb_write: Option<bool>,
}
fn set(value: Option<u32>) -> Result<u32, ExecutionError> {
    value.ok_or(ExecutionError::UninitializedRegister)
}
fn invalid() -> ExecutionError {
    ExecutionError::UnsupportedColorState
}
impl ColorRegisters {
    /// The physical depth target may be larger than the shared color clip.
    /// Keep its full extent for tiled addressing, clip only the covered pixels.
    pub(crate) fn profile_rect(&self, width: u32, height: u32) {
        let (Some(c0), Some(c1)) = (self.clip[0], self.clip[1]) else {
            crate::layered::note("rect-clip-none");
            return;
        };
        if c0 & 0xffff != 0 || c1 & 0xffff != 0 {
            crate::layered::note("rect-clip-origin");
        }
        let (w, h) = (c0 >> 16, c1 >> 16);
        if w == 0 || h == 0 {
            crate::layered::note("rect-clip-zero");
        }
        if w > width {
            crate::layered::note("rect-clip-w-over");
        }
        if h > height {
            crate::layered::note("rect-clip-h-over");
        }
        match self.scissor[0] {
            None => crate::layered::note("rect-scissor-none"),
            Some(0) => crate::layered::note("rect-scissor-off"),
            Some(1) => {
                if let (Some(sh), Some(sv)) = (self.scissor[1], self.scissor[2]) {
                    if (sh & 0xffff) > (sh >> 16) || (sv & 0xffff) > (sv >> 16) {
                        crate::layered::note("rect-scissor-inverted");
                    } else {
                        crate::layered::note("rect-scissor-on");
                    }
                } else {
                    crate::layered::note("rect-scissor-missing-bounds");
                }
            }
            Some(_) => crate::layered::note("rect-scissor-invalid"),
        }
        if self.viewport_clip[0].is_none() || self.viewport_clip[1].is_none() {
            crate::layered::note("rect-vp-none");
        }
    }
    pub(crate) fn masked_rect(&self) -> Result<[u32; 4], ExecutionError> {
        let c0 = set(self.clip[0])?;
        let c1 = set(self.clip[1])?;
        let (w, h) = (c0 >> 16, c1 >> 16);
        if c0 & 0xffff != 0 || c1 & 0xffff != 0 || w == 0 || h == 0 {
            return Err(invalid());
        }
        let mut state = self.clone();
        state.control = Some(0x1100);
        state.surface_clear_rect(w, h)
    }
    pub(crate) fn fragment_rect(
        &self,
        width: u32,
        height: u32,
    ) -> Result<[u32; 4], ExecutionError> {
        let mut state = self.clone();
        // Draws follow the scissor and viewport, independent of clear controls.
        state.control = Some(0x1100);
        state.depth_rect(width, height)
    }
    pub(crate) fn depth_rect(&self, width: u32, height: u32) -> Result<[u32; 4], ExecutionError> {
        let w = set(self.clip[0])? >> 16;
        let h = set(self.clip[1])? >> 16;
        if w == 0 || h == 0 || w > width || h > height {
            return Err(invalid());
        }
        self.surface_clear_rect(w, h)
    }
    pub(crate) fn respect_stencil_mask(&self) -> Result<bool, ExecutionError> {
        Ok(set(self.control)? & 1 != 0)
    }
    pub(crate) fn surface_clear_rect(
        &self,
        width: u32,
        height: u32,
    ) -> Result<[u32; 4], ExecutionError> {
        if set(self.clip[0])? != width << 16 || set(self.clip[1])? != height << 16 {
            return Err(invalid());
        }
        let control = set(self.control)?;
        // The depth planner applies the stencil mask separately.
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
            0x15b8 if data <= 1 => self.srgb_write = Some(data != 0),
            0x15b8 => return Err(invalid()),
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
    /// Target zero is a volume and has no such slice.
    pub(crate) fn beyond_volume(&self, slice: u32) -> bool {
        let t = &self.targets[0];
        slice <= 0xffff
            && matches!((t[5], t[6]), (Some(m), Some(n)) if m & 0x10000 != 0 && slice >= n)
    }
    /// Layout fields of target zero that decide which slices exist.
    pub(crate) fn volume_shape(&self) -> String {
        let t = &self.targets[0];
        format!(
            "volume-tile-{:x?}-layers-{:x?}-stride-{:x?}-base-{:x?}-pitch-{:?}-height-{:?}-clip-{:x?}-srgb-{:?}-plan-{:?}",
            t[5],
            t[6],
            t[7],
            t[8],
            t[2],
            t[3],
            self.clip,
            self.srgb_write,
            self.procedural_target(0).err(),
        )
    }
    pub(crate) fn profile_routes(&self, route: u32) {
        for i in 0..(route & 15).min(8) {
            let slot = ((route >> (4 + 3 * i)) & 7) as usize;
            let mut t = self.clone();
            t.targets[0] = self.targets[slot];
            if t.targets[0][4] == Some(0) {
                continue;
            }
            crate::layered::note(
                [
                    "route-0", "route-1", "route-2", "route-3", "route-4", "route-5", "route-6",
                    "route-7",
                ][i as usize],
            );
            crate::layered::note(
                [
                    "slot-0", "slot-1", "slot-2", "slot-3", "slot-4", "slot-5", "slot-6", "slot-7",
                ][slot],
            );
            crate::layered::note(t.draw_format());
            crate::layered::note(if t.procedural_target(0).is_ok() {
                "output-valid"
            } else {
                "output-invalid"
            });
        }
    }
    /// The bound targets after the first, each as target zero of a copy. Only
    /// those whose output has the number of its slot, and none if one of the
    /// outputs shares the first target.
    pub(crate) fn beside_zero(&self, route: u32) -> Vec<(usize, Self)> {
        let slot = |i: u32| ((route >> (4 + 3 * i)) & 7) as usize;
        let count = route & 15;
        if count > 8 || route & 0xf000_0070 != 0 || (1..count).any(|i| slot(i) == 0) {
            return vec![];
        }
        (1..count)
            .filter(|&i| slot(i) == i as usize)
            .filter(|&i| self.targets[i as usize][4].is_some_and(|f| f != 0))
            .map(|i| {
                let mut other = self.clone();
                other.targets[0] = self.targets[i as usize];
                (i as usize, other)
            })
            .collect()
    }
    /// Whether every later output routes to a known slot other than zero.
    /// Such attachments can stay bound while a draw writes none of them.
    pub(crate) fn known_beside_zero(&self, route: u32) -> bool {
        let count = route & 15;
        (1..=8).contains(&count)
            && route & 0xf000_0070 == 0
            && (1..count).all(|i| {
                let slot = ((route >> (4 + 3 * i)) & 7) as usize;
                slot != 0 && self.targets[slot][4].is_some()
            })
    }
    /// Shader outputs, one bit each, whose colors go nowhere: not routed, or
    /// to a slot without a format or with every channel masked.
    pub(crate) fn dead_outputs(&self, route: u32, mask: &dyn Fn(usize) -> Option<u32>) -> u8 {
        let live = (0..(route & 15).min(8)).filter(|i| {
            let slot = ((route >> (4 + 3 * i)) & 7) as usize;
            self.targets[slot][4] != Some(0) && mask(slot) != Some(0)
        });
        !live.fold(0, |all, i| all | 1 << i)
    }
    // CT_SELECT can include disabled attachments. A missing format is
    // unknown, never evidence that a slot was explicitly disabled.
    pub(crate) fn only_target_zero(&self, route: u32) -> bool {
        let count = route & 15;
        if !(1..=8).contains(&count) || route & 0xf000_0070 != 0 {
            return false;
        }
        (1..count).all(|i| {
            let slot = ((route >> (4 + 3 * i)) & 7) as usize;
            slot != 0 && self.targets[slot][4] == Some(0)
        })
    }

    pub(crate) fn profile_target(
        &self,
        route: u32,
        counts: &mut std::collections::BTreeMap<&'static str, usize>,
    ) {
        let slot = ((route >> 4) & 7) as usize;
        counts.insert("route-count", (route & 15) as usize);
        if self.only_target_zero(route) {
            counts.insert("only-target-zero", 1);
        }
        counts.insert("first-route-slot", slot);
        let mut selected = self.clone();
        selected.targets[0] = self.targets[slot];
        counts.insert(selected.draw_format(), 1);
        let t = selected.targets[0];
        for (label, flag) in [
            ("target-layer", t[8].unwrap_or(0) != 0),
            ("target-volume", t[5].unwrap_or(0) & 0x10000 != 0),
            (
                "target-array",
                t[6] != Some(1) && t[5].unwrap_or(0) & 0x10000 == 0,
            ),
            ("target-linear", t[5] == Some(0x1000)),
            (
                "target-clip-origin",
                self.clip.iter().flatten().any(|c| c & 65535 != 0),
            ),
            (
                "target-clip-width",
                self.clip[0].unwrap_or(0) >> 16 > t[2].unwrap_or(0),
            ),
            (
                "target-clip-height",
                self.clip[1].unwrap_or(0) >> 16 > t[3].unwrap_or(0),
            ),
            (
                "target-empty",
                self.clip.iter().flatten().any(|c| c >> 16 == 0),
            ),
            (
                "target-oversize",
                self.clip.iter().flatten().any(|c| c >> 16 > 64),
            ),
            ("target-layout", t[5].unwrap_or(0) & !0x11770 != 0),
        ] {
            if flag {
                counts.insert(label, 1);
            }
        }
        selected.color = [Some(0); 4];
        selected.control = Some(0x100);
        counts.insert(selected.classify(0x3c), 1);
    }
    pub(crate) fn target_format(&self, slot: usize) -> Option<u32> {
        self.targets[slot][4]
    }
    pub(crate) fn draw_format(&self) -> &'static str {
        match self.targets[0][4] {
            Some(RGBA8_UNORM | BGRA8_UNORM) => "rgba8",
            Some(RGBA8_SRGB | BGRA8_SRGB) => "srgb8",
            Some(RGBA16_FLOAT) => "rgba16f",
            Some(RGBA32_FLOAT) => "rgba32f",
            Some(R16_FLOAT) => "r16f",
            Some(RG16_FLOAT) => "rg16f",
            Some(R32_FLOAT) => "r32f",
            Some(RG32_FLOAT) => "rg32f",
            Some(RG8_UNORM) => "rg8",
            Some(RG16_SNORM) => "rg16snorm",
            Some(RGB10A2_UNORM) => "rgb10a2",
            Some(RGB11_FLOAT) => "rgb11f",
            Some(R8_UINT) => "r8ui",
            Some(R8_UNORM) => "r8",
            Some(0) => "disabled",
            _ => "other-format",
        }
    }
    pub(crate) fn later_other_format_detail(&self) -> &'static str {
        match self.targets[0][4] {
            Some(0xde) => "later-fmt-rg16-float",
            Some(0xe5) => "later-fmt-r32-float",
            Some(0xc0) => "later-fmt-rgba32-float",
            Some(0xe4) => "later-fmt-r32-uint",
            Some(0xc6) => "later-fmt-rgba16-unorm",
            Some(0xda) => "later-fmt-rg16-unorm",
            Some(0xee) => "later-fmt-r16-unorm",
            Some(0xd9) => "later-fmt-rgba8-uint",
            Some(0xeb) => "later-fmt-rg8-snorm",
            Some(0xd1) => "later-fmt-rgb10a2-d1",
            Some(0xdf) => "later-fmt-rgb10a2-df",
            Some(0xea) => "later-fmt-rg8",
            Some(0xcb) => "later-fmt-rg32-float",
            Some(0xd2) => "later-fmt-rgb10a2-uint",
            Some(0xc1) => "later-fmt-rgba32-sint",
            Some(0xc2) => "later-fmt-rgba32-uint",
            Some(0xc8) => "later-fmt-rgba16-uint",
            Some(0xc9) => "later-fmt-rgba16-sint",
            Some(0xe6) => "later-fmt-r32-sint",
            Some(0xf1) => "later-fmt-r16-uint",
            Some(0xf0) => "later-fmt-r16-snorm",
            Some(0xf4) => "later-fmt-r8-snorm",
            Some(0xf5) => "later-fmt-r8-sint",
            Some(0xed) => "later-fmt-rg8-uint",
            Some(0xec) => "later-fmt-rg8-sint",
            Some(0xdd) => "later-fmt-rg16-uint",
            Some(0xdc) => "later-fmt-rg16-sint",
            None => "later-fmt-none",
            _ => "later-fmt-unmapped",
        }
    }
    pub(crate) fn draw_target(&self, layer: u32) -> Result<ColorClear, ExecutionError> {
        // Other formats only have a path through the layered rasterizer.
        if !matches!(
            self.targets[0][4],
            None | Some(RGBA8_UNORM | BGRA8_UNORM | R16_FLOAT)
        ) {
            return Err(invalid());
        }
        self.procedural_target(layer)
    }

    pub(crate) fn single_color_slice(&self) -> bool {
        self.targets[0][6] == Some(1) && self.targets[0][5].is_some_and(|v| v & 0x10000 == 0)
    }
    pub(crate) fn procedural_target(&self, layer: u32) -> Result<ColorClear, ExecutionError> {
        // Reuse the validated slice range and tiled layout from clear planning.
        if layer > u16::MAX as u32 {
            return Err(invalid());
        }
        if self.targets[0][8].unwrap_or(0) != 0
            || !matches!(
                set(self.targets[0][4])?,
                RGBA8_UNORM
                    | BGRA8_UNORM
                    | R16_FLOAT
                    | RG16_FLOAT
                    | RGBA16_FLOAT
                    | R32_FLOAT
                    | RG32_FLOAT
                    | RGBA32_FLOAT
                    | RG8_UNORM
                    | RGB10A2_UNORM
                    | RGB11_FLOAT
                    | R8_UNORM
                    | R8_UINT
                    | RGBA8_SRGB
                    | BGRA8_SRGB
            )
        {
            return Err(invalid());
        }
        let mut copy = self.clone();
        copy.color = [Some(0); 4];
        copy.control = Some(0x100);
        // Colours a draw computes are not known here to need no conversion.
        // Without it the attachment behaves like one of the linear format.
        if let Some(format @ (RGBA8_SRGB | BGRA8_SRGB)) = self.targets[0][4] {
            let convert = match self.srgb_write {
                Some(on) => on,
                // The game never sets it before drawing to such a target.
                // Unverified: that the initial state converts.
                None if crate::layered::trial() => {
                    crate::layered::note("assumed-srgb-write");
                    true
                }
                None => return Err(ExecutionError::UninitializedRegister),
            };
            copy.srgb_write = Some(convert);
            if !convert {
                copy.targets[0][4] = Some(match format {
                    RGBA8_SRGB => RGBA8_UNORM,
                    _ => BGRA8_UNORM,
                });
            }
        }
        copy.plan(0x3c | layer << 10)
    }
    // Classify a rejected batch without pinning, reading or writing memory.
    // A successful plan here says nothing about execution or visible pixels.
    pub(crate) fn classify(&self, flags: u32) -> &'static str {
        if flags & 3 != 0 {
            return "mixed/stencil";
        }
        match self.plan(flags) {
            Ok(_) => "planned",
            Err(ExecutionError::UninitializedRegister) => {
                let target = &self.targets[((flags >> 6) & 7) as usize];
                if target[..8].contains(&None) {
                    "missing-target"
                } else if target[8].is_none() && target[5].is_some_and(|m| m & 0x10000 == 0) {
                    "missing-layer"
                } else {
                    "missing-control"
                }
            }
            Err(_) => {
                let t = &self.targets[((flags >> 6) & 7) as usize];
                if !matches!(
                    t[4],
                    Some(
                        RGBA8_UNORM
                            | BGRA8_UNORM
                            | RGBA8_SRGB
                            | BGRA8_SRGB
                            | R16_FLOAT
                            | RG16_FLOAT
                            | R32_FLOAT
                            | RG32_FLOAT
                            | RG8_UNORM
                            | RGBA16_FLOAT
                            | RGBA32_FLOAT
                            | R8_UINT
                            | R8_UNORM
                            | RG16_SNORM
                            | RGB10A2_UNORM
                            | RGB11_FLOAT
                    )
                ) {
                    match t[4] {
                        Some(0) => "disabled",
                        Some(0xc0) => "rgba32-float",
                        Some(0xe4) => "r32-uint",
                        Some(0xc6) => "rgba16-unorm",
                        Some(0xda) => "rg16-unorm",
                        Some(0xee) => "r16-unorm",
                        Some(0xd9) => "rgba8-uint",
                        Some(0xeb) => "rg8-snorm",
                        Some(0xd1 | 0xdf) => "rgb10a2",
                        _ => "format",
                    }
                } else if flags & 4 == 0 {
                    "no-red"
                } else if t[5].is_some_and(|m| m & !0x11770 != 0) {
                    "memory-layout"
                } else if t[3] != self.clip[1].map(|v| v >> 16) {
                    "height"
                } else if t[5].is_some_and(|m| m & 0x10000 == 0) && t[6] != Some(1) {
                    "array"
                } else {
                    "layout-or-mask"
                }
            }
        }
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
        // A volume has no array base. An ordinary one-slice target has
        // exactly one legal slice. Do not infer a base for a layered array.
        let layer = if volume || (third == 1 && slice == 0) {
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
                RGBA8_UNORM | BGRA8_UNORM | RGBA8_SRGB | BGRA8_SRGB => false,
                R16_FLOAT | R32_FLOAT | R8_UNORM | R8_UINT => flags & 4 == 0,
                RG16_SNORM | RG16_FLOAT | RG32_FLOAT | RG8_UNORM => flags & 12 != 12,
                RGB11_FLOAT => flags & 28 != 28,
                RGB10A2_UNORM | RGBA16_FLOAT | RGBA32_FLOAT => flags & 60 != 60,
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
            || clip_height == 0
            || clip_height > height
            || (block_height.is_none() && clip_height != height)
        {
            return Err(invalid());
        }
        let mut color = [0; 4];
        for (out, input) in color.iter_mut().zip(self.color) {
            *out = set(input)?;
            if format != R8_UINT && !f32::from_bits(*out).is_finite() {
                return Err(invalid());
            }
        }
        // Clamped endpoints are identical with either transfer function.
        // Never guess the write mode for an intermediate enabled RGB value.
        let encode_srgb = if matches!(format, RGBA8_SRGB | BGRA8_SRGB) {
            let needs_mode = color[..3].iter().enumerate().any(|(i, &bits)| {
                let value = f32::from_bits(bits);
                flags & (4 << i) != 0 && value > 0. && value < 1.
            });
            if needs_mode {
                self.srgb_write
                    .ok_or(ExecutionError::UninitializedRegister)?
            } else {
                self.srgb_write.unwrap_or(false)
            }
        } else {
            false
        };
        let rect = self.surface_clear_rect(width, clip_height)?;

        Ok(ColorClear {
            block_height,
            block_depth,
            slice,
            address: GpuVa((u64::from(upper) << 32) | u64::from(lower)),
            width,
            height: clip_height,
            storage_height: height,
            pitch,
            format,
            rect,
            color,
            mask: (flags >> 2) & 15,
            encode_srgb,
        })
    }
}

fn tiled_slice_offset(pitch: u32, height: u32, rows: u32, depth: u32, slice: u32) -> u64 {
    let plane = u64::from(height.next_multiple_of(rows)) * u64::from(pitch);
    u64::from(slice / depth) * u64::from(depth) * plane
        + u64::from(slice % depth) * u64::from(rows) * 64
}

/// Covered physical intervals, with horizontal coordinates in bytes.
pub(crate) fn tiled_runs(
    [left, top, right, bottom]: [u32; 4],
    pitch: u32,
    storage_height: u32,
    gobs: u32,
    block_depth: u32,
    slice: u32,
) -> Result<Vec<(u64, usize)>, ExecutionError> {
    let mut out: Vec<(u64, usize)> = Vec::new();
    let mut push = |offset: u64, length: usize| {
        if let Some((base, n)) = out.last_mut() {
            if *base + *n as u64 == offset {
                *n += length;
                return Ok(());
            }
        }
        if out.len() >= crate::methods::preparation_span_limit() {
            return Err(crate::methods::capacity("tiled-run-limit"));
        }
        out.push((offset, length));
        Ok(())
    };
    let rows = 8 * gobs;
    let depth = u64::from(block_depth);
    let zoffset = tiled_slice_offset(pitch, storage_height, rows, block_depth, slice);
    for by in top / rows..bottom.div_ceil(rows) {
        for bx in left / 64..right.div_ceil(64) {
            let block = zoffset + u64::from(by * rows * pitch + bx * rows * 64) * depth;
            for gy in 0..gobs {
                let origin = by * rows + gy * 8;
                if origin >= bottom || origin + 8 <= top {
                    continue;
                }
                // Every sector of most blocks is covered.
                let inside = left <= bx * 64 && (bx + 1) * 64 <= right;
                if inside && top <= origin && origin + 8 <= bottom {
                    push(block + u64::from(gy * 512), 512)?;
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
                    push(offset, (end - start) as usize)?;
                }
            }
        }
    }
    Ok(out)
}

/// Repeat a pixel over a buffer, which holds a whole number of them.
pub(crate) fn fill_pixels(buffer: &mut [u8], pixel: &[u8]) {
    if pixel.iter().all(|b| *b == pixel[0]) {
        return buffer.fill(pixel[0]);
    }
    let mut done = pixel.len().min(buffer.len());
    buffer[..done].copy_from_slice(&pixel[..done]);
    while done < buffer.len() {
        let more = done.min(buffer.len() - done);
        buffer.copy_within(..more, done);
        done += more;
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_pixel_fills_a_buffer_of_any_length() {
        for pixel in [
            &[7u8][..],
            &[1, 2],
            &[1, 2, 3, 4],
            &[5; 4],
            &[1, 2, 3, 4, 5, 6, 7, 8],
        ] {
            for n in 0..9 {
                let mut buffer = vec![0; n * pixel.len()];
                super::fill_pixels(&mut buffer, pixel);
                assert_eq!(buffer, pixel.repeat(n));
            }
        }
    }
    #[test]
    fn tiled_runs_cover_each_byte_of_a_region_once_and_in_order() {
        let (pitch, height) = (320u32, 70u32);
        for (gobs, depth, slice) in [(1, 1, 0), (2, 1, 0), (4, 2, 1), (2, 2, 3)] {
            for rect in [
                [0, 0, 320, 70],
                [0, 0, 300, 70],
                [64, 16, 256, 48],
                [60, 15, 260, 49],
                [4, 0, 320, 8],
                [128, 8, 192, 16],
                [20, 33, 24, 34],
            ] {
                let [left, top, right, bottom] = rect;
                // One pixel column of four bytes at a time covers no block.
                let mut bytes = vec![];
                for y in top..bottom {
                    for x in (left..right).step_by(4) {
                        let one = [x, y, x + 4, y + 1];
                        let one = super::tiled_runs(one, pitch, height, gobs, depth, slice);
                        let one = one.unwrap();
                        assert_eq!((one.len(), one[0].1), (1, 4));
                        bytes.push(one[0].0);
                    }
                }
                bytes.sort_unstable();
                let mut joined: Vec<(u64, usize)> = vec![];
                for at in bytes {
                    match joined.last_mut() {
                        Some((base, n)) if *base + *n as u64 == at => *n += 4,
                        _ => joined.push((at, 4)),
                    }
                }
                let runs = super::tiled_runs(rect, pitch, height, gobs, depth, slice).unwrap();
                assert_eq!(runs, joined, "{rect:?} {gobs} {depth} {slice}");
            }
        }
    }
    #[test]
    fn dual_routing_requires_distinct_slots_and_explicitly_disabled_tail() {
        use super::{ColorRegisters, RGB11_FLOAT};
        let mut c = ColorRegisters::default();
        let pair = 2 | (1 << 7);
        let beside = |c: &ColorRegisters, route| -> Vec<_> {
            let all = c.beside_zero(route).into_iter();
            all.map(|(slot, c)| (slot, c.draw_format())).collect()
        };
        assert_eq!(beside(&c, pair), []);
        c.write(0x850, RGB11_FLOAT).unwrap();
        assert_eq!(beside(&c, pair), [(1, "rgb11f")]);
        assert!(!c.only_target_zero(pair));
        let triple = pair | 1 | (2 << 10);
        assert_eq!(beside(&c, triple).len(), 1);
        c.write(0x890, 0).unwrap();
        assert_eq!(beside(&c, triple).len(), 1);
        // The third output shares a target, which leaves it without one.
        assert_eq!(beside(&c, pair | 1 | (1 << 10)).len(), 1);
        for invalid in [pair | 16, pair | 1 | (1 << 10), pair | 1, pair | 1 << 28] {
            assert!(beside(&c, invalid).len() == usize::from(invalid == pair | 1 | (1 << 10)));
            let beside = c.known_beside_zero(invalid);
            assert_eq!(beside, invalid & 0xf000_0070 == 0 && invalid != pair | 1);
        }
        // Colors for a slot without a format, without channels, or without a
        // route go nowhere. An unknown mask or format may take them.
        let masks = |slot: usize| [Some(0x1111), Some(0), None][slot.min(2)];
        let mut routed = c.clone();
        routed.targets[0][4] = Some(0);
        routed.targets[2][4] = None;
        assert_eq!(routed.dead_outputs(triple, &masks), !0b100);
        routed.targets[0][4] = Some(RGB11_FLOAT);
        assert_eq!(routed.dead_outputs(triple, &masks), !0b101);
        assert_eq!(routed.dead_outputs(triple, &|_| Some(1)), !0b111);
        // Any number may stay bound beside a draw that writes none of them.
        c.write(0x890, RGB11_FLOAT).unwrap();
        assert_eq!(beside(&c, triple), [(1, "rgb11f"), (2, "rgb11f")]);
        assert!(c.known_beside_zero(triple));
        assert!(!c.known_beside_zero(4 | (1 << 7) | (2 << 10) | (3 << 13)));
    }

    #[test]
    fn volume_draw_addresses_match_sector_runs_and_skip_other_slices() {
        let mut r = super::ColorRegisters::default();
        r.targets[0] = [0, 0, 64, 16, super::R16_FLOAT, 0x10200, 4, 0, 0].map(Some);
        r.clip = [Some(64 << 16), Some(16 << 16)];
        r.scissor[0] = Some(0);
        let target = r.draw_target(0).unwrap();
        assert_eq!(target.draw_offset(32, 0), 2048);
        assert_eq!(target.draw_offset(0, 8), 4096);
        for y in 0..16 {
            for x in 0..64 {
                let offset = target.draw_offset(x, y);
                assert!(offset % 2048 < 512);
                let mut pixel = target;
                pixel.rect = [x, y, x + 1, y + 1];
                assert_eq!(pixel.runs().unwrap(), vec![(offset, 2)]);
            }
        }
        let mut draw = crate::draw::Registers::default();
        draw.write(0x121c, 1).unwrap();
        assert!(!draw.valid_shader_slice(&r, 3));
        draw.write(0x15cc, 0x10000).unwrap();
        assert!(draw.valid_shader_slice(&r, 3));
        assert!(!draw.valid_shader_slice(&r, 4));
        draw.write(0x2100, 0x41).unwrap();
        assert!(!draw.valid_shader_slice(&r, 3));
        draw.write(0x2100, 0).unwrap();
        draw.write(0x121c, 0x82).unwrap();
        assert!(!draw.valid_shader_slice(&r, 3));
        assert_eq!(r.draw_target(3).unwrap().draw_offset(0, 0), 1536);
        assert!(r.draw_target(4).is_err());
        r.targets[0][6] = Some(6);
        assert_eq!(r.draw_target(5).unwrap().draw_offset(0, 0), 8704);
        assert!(r.draw_target(65536).is_err());
        r.targets[0][8] = Some(1);
        assert!(r.draw_target(0).is_err());
        r.targets[0][8] = None;
        r.targets[0][6] = Some(0);
        assert!(r.draw_target(0).is_err());
    }
    #[test]
    fn rgba32f_and_masked_rect_preserve_raw_floats_and_scissor_bounds() {
        let mut r = super::ColorRegisters::default();
        r.targets[0] = [0, 0, 64, 4, super::RGBA32_FLOAT, 0x1000, 1, 0, 0].map(Some);
        r.clip = [Some(4 << 16), Some(4 << 16)];
        r.control = Some(0x100);
        r.scissor[0] = Some(0);
        assert!(r.draw_target(0).is_err());
        let mut target = r.procedural_target(0).unwrap();
        assert_eq!(target.pixel_bytes(), 16);
        let values = [-2.5f32, 0.0, 42.25, 1024.0];
        target.color = values.map(f32::to_bits);
        let expected: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        assert_eq!(&target.fragment_bytes().unwrap()[..], expected.as_slice());
        r.color = target.color.map(Some);
        assert_eq!(r.plan(0x3c).unwrap().pattern().unwrap(), expected);
        // Oversized surface clip still intersects down to the scissor box.
        r.clip = [Some(16384 << 16), Some(16384 << 16)];
        r.scissor = [Some(1), Some(4 | (20 << 16)), Some(8 | (16 << 16))];
        r.viewport_clip = [Some(0 | (16384 << 16)), Some(0 | (16384 << 16))];
        assert_eq!(r.masked_rect().unwrap(), [4, 8, 20, 16]);
        r.clip[0] = Some(1 | (16384 << 16));
        assert!(r.masked_rect().is_err());
    }
    #[test]
    fn rgb10a2_packs_and_clamps_channels_with_even_ties() {
        let mut r = super::ColorRegisters::default();
        r.targets[0] = [0, 0, 4, 4, super::RGB10A2_UNORM, 0x1000, 1, 0, 0].map(Some);
        r.targets[0][2] = Some(16);
        r.clip = [Some(4 << 16), Some(4 << 16)];
        r.control = Some(0x100);
        r.scissor[0] = Some(0);
        assert!(r.draw_target(0).is_err());
        let mut target = r.procedural_target(0).unwrap();
        target.color = [-1.0f32, 0.5, 2.0, 2.0 / 3.0].map(f32::to_bits);
        assert_eq!(
            target.fragment_word(),
            Some(0 | (512 << 10) | (1023 << 20) | (2 << 30))
        );
        target.color = [1.0f32, 0.0, 0.5 / 1023.0, 0.5 / 3.0].map(f32::to_bits);
        // 0.5 ties to even (0) in both 10-bit and 2-bit channels.
        assert_eq!(target.fragment_word(), Some(1023));
        assert_eq!(target.pattern().unwrap(), 1023u32.to_le_bytes().to_vec());
        r.color = [1.0f32, 0.0, 0.0, 1.0].map(f32::to_bits).map(Some);
        assert!(r.plan(0x1c).is_err());
        let clear = r.plan(0x3c).unwrap();
        assert_eq!(
            clear.pattern().unwrap(),
            (1023u32 | (3 << 30)).to_le_bytes().to_vec()
        );
    }
    #[test]
    fn packed_floats_overflow_to_their_largest_number() {
        for (f, eleven, ten) in [
            (0., 0, 0),
            (-1., 0, 0),
            (1., 0x3c0, 0x1e0),
            (64512., 0x7be, 0x3df),
            (65024., 0x7bf, 0x3df),
            (65500., 0x7bf, 0x3df),
            (65536., 0x7bf, 0x3df),
            (1e30, 0x7bf, 0x3df),
            (f32::INFINITY, 0x7c0, 0x3e0),
        ] {
            let got = [6, 5].map(|n| super::ufloat(f.to_bits(), n));
            assert_eq!(got, [eleven, ten], "{f}");
        }
    }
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
