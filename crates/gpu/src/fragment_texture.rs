//! Bounded B197 texture reads for the experimental software rasterizer.
//! The caller supplies ordered reads from the current GPU transaction.
use emulator_texture::{storage_size, unpack_2d, StorageLayout, TicHeader, TscHeader};

// A descriptor may cover both the source and destination mip of a
// reduction pass. Keep snapshots pinned, but track shader reads per level.
pub(crate) type Usage = std::rc::Rc<std::cell::Cell<bool>>;
pub(crate) type Textures = std::collections::BTreeMap<(u16, Option<u32>), std::rc::Rc<Image>>;

#[derive(Default)]
pub(crate) struct LaunchImages {
    images: std::cell::RefCell<Textures>,
    levels: std::cell::RefCell<
        std::collections::BTreeMap<(u64, usize, usize, usize), (Usage, std::rc::Rc<[u8]>)>,
    >,
    pub depth: std::cell::OnceCell<Result<crate::depth::DepthTest, &'static str>>,
}
impl LaunchImages {
    // Shader and bindings are immutable within one draw. Share the
    // unpacked data and the per-level read flags across both primitives.
    pub fn get(
        &self,
        handle: (u16, Option<u32>),
        capture: impl FnOnce() -> Result<Image, &'static str>,
    ) -> Result<std::rc::Rc<Image>, &'static str> {
        if let Some(image) = self.images.borrow().get(&handle) {
            return Ok(image.clone());
        }
        if self.images.borrow().len() >= 128 {
            return Err("image-view-limit");
        }
        let image = std::rc::Rc::new(capture()?);
        self.images.borrow_mut().insert(handle, image.clone());
        Ok(image)
    }
}
pub(crate) struct Image {
    used: std::cell::OnceCell<Usage>,
    mips: Vec<Image>,
    clamp: [f32; 2],
    reduction: u32,
    border: [f32; 4],
    data: std::cell::OnceCell<std::rc::Rc<[u8]>>,
    storage: Option<(u64, usize, StorageLayout)>,
    width: usize,
    height: usize,
    components: u32,
    srgb: bool,
    bytes: usize,
    sampler: Option<TscHeader>,
}

pub(crate) enum Snapshot {
    Global,
    Vertex,
    Descriptor,
    Level(Usage),
    Depth,
}
impl Snapshot {
    pub fn used(&self) -> bool {
        match self {
            Self::Level(flag) => flag.get(),
            _ => true,
        }
    }
}
pub(crate) type Read<'a> = dyn Fn(u64, usize, Snapshot) -> Result<Vec<u8>, &'static str> + 'a;

#[cfg(test)]
pub(crate) fn capture(
    pools: [[Option<u32>; 3]; 2],
    binding: Option<u32>,
    handle: u32,
    sample: bool,
    read: &Read<'_>,
) -> Result<Image, &'static str> {
    capture_shared(
        &LaunchImages::default(),
        pools,
        binding,
        handle,
        sample,
        read,
    )
}

pub(crate) fn descriptor(
    pools: [[Option<u32>; 3]; 2],
    read: &Read,
    pool: usize,
    index: u32,
) -> Result<Vec<u8>, &'static str> {
    let [Some(hi), Some(lo), Some(limit)] = pools[pool] else {
        return Err("pool-unbound");
    };
    if hi > 255
        || lo & 255 != 0
        || index > limit
        || limit > if pool == 0 { 0x3fffff } else { 0xfffff }
    {
        return Err("pool-range");
    }
    let bytes = read(
        (u64::from(hi) << 32) + u64::from(lo) + u64::from(index) * 32,
        32,
        Snapshot::Descriptor,
    )?;
    if bytes.len() != 32 {
        return Err("descriptor-length");
    }
    Ok(bytes)
}
#[cfg(test)]
pub(crate) fn capture_shared(
    _launch: &LaunchImages,
    pools: [[Option<u32>; 3]; 2],
    binding: Option<u32>,
    handle: u32,
    sample: bool,
    read: &Read<'_>,
) -> Result<Image, &'static str> {
    capture_view(_launch, pools, binding, handle, sample, None, read)
}
pub(crate) fn capture_view(
    _launch: &LaunchImages,
    pools: [[Option<u32>; 3]; 2],
    binding: Option<u32>,
    handle: u32,
    sample: bool,
    layer: Option<u32>,
    read: &Read<'_>,
) -> Result<Image, &'static str> {
    let index = handle & 0xfffff;
    let tic = descriptor(pools, read, 0, index)?;
    let w = |n: usize| u32::from_le_bytes(tic[n * 4..n * 4 + 4].try_into().unwrap());
    let h = TicHeader::parse(&tic).map_err(|_| {
        if crate::layered::trial() {
            crate::layered::note(if tic.iter().all(|b| *b == 0) {
                "tic-empty"
            } else {
                "tic-populated"
            });
            crate::layered::note(match (w(2) >> 21) & 7 {
                0 => "tic-buffer",
                1 | 4 => "tic-key",
                2 => "tic-pitch-alignment",
                3 if w(1) & 511 != 0 => "tic-block-alignment",
                3 => "tic-block-height",
                _ => "tic-reserved",
            });
            crate::layered::note(if index == 0 {
                "tic-zero-index"
            } else {
                "tic-nonzero-index"
            });
            crate::layered::note(if sample { "tic-sampled" } else { "tic-fetched" });
        }
        "tic-layout"
    })?;
    if h.address >= 1 << 40 {
        return Err("tic-address");
    }
    let sampler_descriptor = if sample {
        let slot = match binding {
            Some(0) => handle >> 20,
            Some(1) => index,
            _ => return Err("sampler-mode"),
        };
        Some(descriptor(pools, read, 1, slot)?)
    } else {
        None
    };
    // Border mode 7 takes the color from the sampler, with no stored
    // border texels. Border sampling requires that explicit mode.
    if !matches!(w(4) >> 29, 0 | 7) {
        return Err("tic-stored-border");
    }
    if let Some(slice) = layer {
        if sample || (w(4) >> 23) & 15 != 5 {
            return Err("array-dimension");
        }
        if slice >= h.depth {
            return Err("array-layer");
        }
        if w(3) >> 28 != 0 || w(2) >> 21 & 7 != 3 {
            return Err("array-layout");
        }
    } else if h.depth != 1 || !matches!((w(4) >> 23) & 15, 1 | 7) {
        return Err("tic-dimension");
    }
    let last = (w(7) >> 4) & 15;
    let first = w(7) & 15;
    if w(7) & 0xf00 != 0
        || first > last
        || last > w(3) >> 28
        || last > h.width.max(h.height).ilog2()
    {
        return Err("tic-mip-or-msaa");
    }
    if w(0) >> 31 != 0 {
        return Err("tic-packed-components");
    }
    let srgb = w(4) & (1 << 22) != 0;
    let layout = match (w(2) >> 21) & 7 {
        2 => StorageLayout::Pitch {
            pitch: (w(3) & 65535) as usize * 32,
        },
        3 if w(3) & 0x3fc7 == 0 => StorageLayout::BlockLinear {
            height_log2: h.block_linear_height_log2,
        },
        _ => return Err("tic-block-layout"),
    };
    let (bytes, channels, kind) = match h.format {
        1 => (16, 4, 7),
        2 => (12, 3, 7),
        4 => (8, 2, 7),
        7 => (4, 3, 2),
        8 => (4, 4, 2),
        9 => (4, 4, 2),
        0x18 => (2, 2, 2),
        0x03 => (8, 4, 7),
        0x0c => (4, 2, 7),
        0x1b => (2, 1, 7),
        0x21 => (4, 3, 7),
        0x1d => (1, 1, 2),
        0x0f | 0x2f => (4, 1, 7),
        0x29 => (4, 2, 2),
        0x2a | 0x2b => (4, 1, 2),
        0x3a => (2, 1, 2),
        0x10 | 0x11 => return Err("tic-bc6"),
        0x17 => return Err("tic-bc7"),
        0x06 | 0x0a | 0x0b | 0x19 | 0x1a => return Err("tic-etc-eac"),
        0x0d | 0x0e => (4, 2, 2),
        0x30 => return Err("tic-float-stencil"),
        0x12..=0x16 | 0x1e => return Err("tic-packed-small"),
        0x20 => return Err("tic-shared-exponent"),
        0x24..=0x28 => return Err("tic-bc"),
        0x40..=0x7f => return Err("tic-extended"),
        _ => return Err("tic-format"),
    };
    if srgb && !matches!(h.format, 7 | 8 | 0x18 | 0x1d) {
        return Err("tic-srgb-format");
    }
    let packed = matches!(h.format, 0x0d | 0x0e);
    for lane in 0..4 {
        let src = (w(0) >> (19 + 3 * lane)) & 7;
        if src == 0 || src == 7 {
            continue;
        }
        if (packed || layer.is_some() && h.format == 0x0f) && src == 6 && !sample {
            continue;
        }
        // Packed Z24S8 has stencil in R and normalized depth in G.
        if (h.format == 0x29 && src == 2) || !(2..2 + channels).contains(&src) {
            return Err("tic-swizzle");
        }
        let ty = (w(0) >> (7 + 3 * (src - 2))) & 7;
        if layer.is_some() && h.format == 0x0f && matches!(ty, 3 | 4) {
            continue;
        }
        if packed && ty == 4 && !sample {
            continue;
        }
        if ty != kind {
            if packed {
                return Err(if ty == 4 {
                    "packed-uint-sample"
                } else {
                    "packed-other-type"
                });
            }
            return Err("tic-type");
        }
    }
    let mut border = [0.; 4];
    let mut reduction = 0;
    let mut clamp = [0., 0.];
    let sampler = if let Some(tsc) = sampler_descriptor {
        let s = TscHeader::parse(&tsc).map_err(|_| "tsc-layout")?;
        let bounds = u32::from_le_bytes(tsc[8..12].try_into().unwrap());
        clamp = [
            (bounds & 4095) as f32 / 256.,
            ((bounds >> 12) & 4095) as f32 / 256.,
        ];
        if clamp[0] > clamp[1] || w(7) & 0xfff000 != 0 {
            return Err("tsc-clamp");
        }
        let control = u32::from_le_bytes(tsc[..4].try_into().unwrap());
        let filter = u32::from_le_bytes(tsc[4..8].try_into().unwrap());
        reduction = (filter >> 10) & 3;
        if w(5) >> 31 == 0 || control & (1 << 9) != 0 || reduction == 3 {
            return Err("tsc-conversion");
        }
        if s.mag_filter != s.min_filter || !matches!(s.min_filter, 1 | 2) || s.mip_filter == 0 {
            return Err("tsc-filter");
        }
        for wrap in [s.wrap_s, s.wrap_t] {
            match wrap {
                0..=2 | 5 => {}
                3 | 6 if w(4) >> 29 == 7 => {
                    for (dst, raw) in border.iter_mut().zip(tsc[16..].chunks_exact(4)) {
                        *dst = f32::from_le_bytes(raw.try_into().unwrap());
                    }
                    if !border.iter().all(|v| v.is_finite()) {
                        return Err("tsc-border-nonfinite");
                    }
                }
                3 | 6 => return Err("tsc-stored-border"),
                _ => return Err("tsc-legacy-clamp"),
            }
        }
        Some(s)
    } else {
        None
    };
    let mut levels = Vec::new();
    let mut address = h.address;
    let mut layout = layout;

    for mip in 0..=last {
        let width = (h.width >> mip).max(1) as usize;
        let height = (h.height >> mip).max(1) as usize;
        if mip > 0 {
            let StorageLayout::BlockLinear {
                ref mut height_log2,
            } = layout
            else {
                return Err("pitch-mips");
            };
            while *height_log2 > 0 && height <= (4usize << *height_log2) {
                *height_log2 -= 1;
            }
        }
        let n = storage_size(width * bytes, height, layout).map_err(|_| "tic-size")?;
        if let Some(slice) = layer {
            address = address
                .checked_add(
                    (n as u64)
                        .checked_mul(u64::from(slice))
                        .ok_or("array-size")?,
                )
                .ok_or("array-size")?;
        }
        if address
            .checked_add(n as u64)
            .is_none_or(|end| end > 1 << 40)
        {
            return Err("tic-address");
        }
        if mip >= first {
            levels.push(Image {
                used: Default::default(),
                storage: Some((address, n, layout)),
                width,
                height,
                data: Default::default(),
                components: w(0),
                srgb,
                bytes,
                sampler,
                clamp,
                reduction,
                border,
                mips: vec![],
            });
        }
        address = address.checked_add(n as u64).ok_or("tic-address")?;
    }
    let mut root = levels.remove(0);
    root.mips = levels;
    #[cfg(test)]
    if !crate::layered::trial() {
        for level in std::iter::once(&root).chain(&root.mips) {
            level.materialize(_launch, read)?;
        }
    }
    Ok(root)
}

// All supported narrow float components have an exponent bias of 15.
// Place the fraction directly in binary32, including the payload of NaNs.
pub(crate) fn expand(value: u32, fraction_bits: u32) -> f32 {
    let exp = (value >> fraction_bits) & 31;
    let f = value & ((1 << fraction_bits) - 1);
    if exp == 0 {
        return (f as f32) * f32::from_bits((113 - fraction_bits) << 23);
    }
    let biased = if exp == 31 { 255 } else { exp + 112 };
    f32::from_bits((biased << 23) | (f << (23 - fraction_bits)))
}

// Decode before swizzle and filtering. Alpha is always linear.
fn linear_channel(v: u8) -> f32 {
    static TABLE: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|i| {
            let x = i as f64 / 255.;
            (if x <= 0.04045 {
                x / 12.92
            } else {
                ((x + 0.055) / 1.055).powf(2.4)
            }) as f32
        })
    })[v as usize]
}

impl Image {
    pub fn materialize(&self, launch: &LaunchImages, read: &Read<'_>) -> Result<(), &'static str> {
        if self.data.get().is_some() {
            return Ok(());
        }
        let (address, n, layout) = self.storage.ok_or("missing-level")?;
        if n > 16 * 1024 * 1024 {
            return Err("single-level-budget");
        }
        let row = self.width * self.bytes;
        let stride = match layout {
            StorageLayout::Pitch { pitch } => pitch,
            StorageLayout::BlockLinear { height_log2 } => usize::from(height_log2) + 1,
        };
        let key = (address, row, self.height, stride);
        let cached = launch.levels.borrow().get(&key).cloned();
        let (used, data) = if let Some(pair) = cached {
            if crate::layered::trial() {
                crate::layered::note("shared-level");
            }
            pair
        } else {
            let used = Usage::default();
            let bytes = read(address, n, Snapshot::Level(used.clone()))?;
            let data = std::rc::Rc::from(
                unpack_2d(&bytes, row, self.height, layout).map_err(|_| "tic-unpack")?,
            );
            launch
                .levels
                .borrow_mut()
                .insert(key, (used.clone(), std::rc::Rc::clone(&data)));
            (used, data)
        };
        self.used.set(used).map_err(|_| "usage-initialized")?;
        self.data.set(data).map_err(|_| "level-initialized")
    }
    pub fn level(&self, lod: u32) -> Option<&Self> {
        if lod == 0 {
            Some(self)
        } else {
            self.mips.get(lod as usize - 1)
        }
    }
    #[cfg(test)]
    pub fn sample_lod(&self, uv: [f32; 2], offset: [i32; 2], lod: f32) -> Option<[f32; 4]> {
        self.sample_with(uv, offset, lod, &|_| Some(()))
    }
    pub fn sample_with(
        &self,
        uv: [f32; 2],
        offset: [i32; 2],
        lod: f32,
        prepare: &dyn Fn(&Image) -> Option<()>,
    ) -> Option<[f32; 4]> {
        let tap = |level: &Image| {
            prepare(level)?;
            level.sample(uv, offset)
        };
        if !lod.is_finite() {
            return None;
        }
        let s = self.sampler?;
        let l = lod
            .clamp(self.clamp[0], self.clamp[1])
            .min(self.mips.len() as f32);
        match s.mip_filter {
            1 => tap(self),
            2 => tap(self.level(l.round() as u32)?),
            3 => {
                let a = tap(self.level(l.floor() as u32)?)?;
                if l.fract() == 0. {
                    return Some(a);
                }
                let b = tap(self.level(l.ceil() as u32)?)?;
                Some(self.mix(a, b, l.fract()))
            }
            _ => None,
        }
    }
    // Only taps with nonzero weight participate in reduction.
    fn mix(&self, a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
        if t == 0. {
            return a;
        }
        std::array::from_fn(|i| match self.reduction {
            1 => a[i].min(b[i]),
            2 => a[i].max(b[i]),
            _ => a[i] * (1. - t) + b[i] * t,
        })
    }
    pub fn size(&self) -> [u32; 2] {
        [self.width as u32, self.height as u32]
    }
    pub fn fetch(&self, [x, y]: [i32; 2]) -> Option<[f32; 4]> {
        if x as usize >= self.width || y as usize >= self.height {
            return None;
        }
        if let Some(used) = self.used.get() {
            used.set(true);
        }
        let i = (y as usize * self.width + x as usize) * self.bytes;
        let p = self.data.get()?.get(i..i + self.bytes)?;
        let word = || u32::from_le_bytes(p.try_into().unwrap());
        let mut pixel = [0f32; 4];
        match self.components & 127 {
            1 | 2 | 4 => {
                for (out, lane) in pixel.iter_mut().zip(p.chunks_exact(4)) {
                    *out = f32::from_le_bytes(lane.try_into().unwrap());
                }
            }
            9 => {
                let bits = word();
                for (i, out) in pixel[..3].iter_mut().enumerate() {
                    *out = ((bits >> (10 * i)) & 1023) as f32 / 1023.;
                }
                pixel[3] = (bits >> 30) as f32 / 3.;
            }
            7 | 8 | 0x18 | 0x1d => {
                for (i, (out, &v)) in pixel.iter_mut().zip(p).enumerate() {
                    *out = if self.srgb && i < 3 {
                        linear_channel(v)
                    } else {
                        f32::from(v) / 255.
                    };
                }
            }
            0x03 | 0x0c | 0x1b => {
                for (out, raw) in pixel.iter_mut().zip(p.chunks_exact(2)) {
                    let bits = u32::from(u16::from_le_bytes(raw.try_into().unwrap()));
                    *out = f32::from_bits(expand(bits, 10).to_bits() | ((bits & 0x8000) << 16));
                }
            }
            0x21 => {
                let rgb = word();
                pixel = [
                    expand(rgb, 6),
                    expand(rgb >> 11, 6),
                    expand(rgb >> 22, 5),
                    0.,
                ];
            }
            0x0f | 0x2f => pixel[0] = f32::from_bits(word()),
            0x0d | 0x0e => {
                // R starts at bit zero. Integer fetches preserve register
                // bits, whereas UNORM channels yield floating-point values.
                let red = if self.components & 127 == 0x0d { 24 } else { 8 };
                for (lane, (start, bits)) in [(0, red), (red, 32 - red)].into_iter().enumerate() {
                    let max = (1u32 << bits) - 1;
                    let v = (word() >> start) & max;
                    pixel[lane] = match (self.components >> (7 + 3 * lane)) & 7 {
                        2 => v as f32 / max as f32,
                        4 => f32::from_bits(v),
                        _ => continue, // Unselected lanes are not validated.
                    };
                }
            }
            0x29 => pixel[1] = (word() >> 8) as f32 / 16777215.,
            0x3a => pixel[0] = f32::from(u16::from_le_bytes(p.try_into().unwrap())) / 65535.,
            0x2a | 0x2b => pixel[0] = (word() & 0xffffff) as f32 / 16777215.,
            _ => return None,
        }
        Some(self.swizzle(pixel))
    }
    fn swizzle(&self, pixel: [f32; 4]) -> [f32; 4] {
        std::array::from_fn(|i| match (self.components >> (19 + i * 3)) & 7 {
            0 => 0.,
            6 => f32::from_bits(1),
            7 => 1.,
            src => pixel[src as usize - 2],
        })
    }
    // Experimental robust array fetch. Never substitute for unmaterialized
    // images, invalid formats, or a failed in-bounds fetch.
    pub fn array_border(&self, xy: [i32; 2]) -> Option<[f32; 4]> {
        self.data.get()?;
        if xy[0] as usize >= self.width || xy[1] as usize >= self.height {
            return Some(self.swizzle([0.; 4]));
        }
        None
    }
    pub fn sample(&self, uv: [f32; 2], delta: [i32; 2]) -> Option<[f32; 4]> {
        let s = self.sampler?;
        let linear = s.min_filter == 2;
        let mut pairs = [[0; 2]; 2];
        let mut frac = [0.; 2];
        for i in 0..2 {
            let size = self.size()[i] as i32;
            let coord = uv[i] * size as f32 - if linear { 0.5 } else { 0. };
            if !coord.is_finite() || coord.abs() > 16_777_216. {
                return None;
            }
            let base = (coord.floor() as i32).checked_add(delta[i])?;
            frac[i] = coord - coord.floor();
            for k in 0..2 {
                let at = base.checked_add(k as i32)?;
                pairs[i][k] = match [s.wrap_s, s.wrap_t][i] {
                    0 => at.rem_euclid(size),
                    1 => {
                        let pos = at.rem_euclid(2 * size);
                        pos.min(2 * size - 1 - pos)
                    }
                    2 => at.clamp(0, size - 1),
                    3 => at,
                    5 => (if at < 0 { !at } else { at }).min(size - 1),
                    6 => {
                        if at < 0 {
                            !at
                        } else {
                            at
                        }
                    }
                    _ => return None,
                };
            }
        }
        let [[x, x1], [y, y1]] = pairs;
        // Address each tap independently, including bilinear footprints
        // that straddle one or two borders. Integer TLDS never uses this.
        let tap = |x: i32, y: i32| {
            if x as usize >= self.width || y as usize >= self.height {
                Some(self.border)
            } else {
                self.fetch([x, y])
            }
        };
        let a = tap(x, y)?;
        if !linear {
            return Some(a);
        }
        let b = tap(x1, y)?;
        let c = tap(x, y1)?;
        let d = tap(x1, y1)?;
        Some(self.mix(self.mix(a, b, frac[0]), self.mix(c, d, frac[0]), frac[1]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(filter: u32, layout: u32, mode: u32) -> Result<Image, &'static str> {
        addressed(filter, layout, mode, 2, 7)
    }
    fn addressed(
        filter: u32,
        layout: u32,
        mode: u32,
        wrap: u32,
        border: u32,
    ) -> Result<Image, &'static str> {
        let pools = [
            [Some(0), Some(0x100), Some(3)],
            [Some(0), Some(0x200), Some(4)],
        ];
        let bytes = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect();
        capture(
            pools,
            Some(mode),
            3 | (4 << 20),
            true,
            &|addr, n, _| match (addr, n) {
                (0x160, 32) => Ok(bytes([
                    0x1d | (2 << 7) | (2 << 19) | (7 << 28),
                    0x400,
                    layout << 21,
                    if layout == 2 { 1 } else { 0 },
                    (border << 29) | (1 << 23) | 1,
                    (1 << 31) | 1,
                    0,
                    0,
                ])),
                (0x280, 32) | (0x260, 32) => Ok(bytes([
                    if addr == 0x280 { wrap | (wrap << 3) } else { 0 },
                    filter,
                    0,
                    0,
                    0.25f32.to_bits(),
                    0,
                    0,
                    0,
                ])),
                (0x400, 64) | (0x400, 512) => {
                    let mut data = vec![0; n];
                    let row = if layout == 2 { 32 } else { 16 };
                    data[1] = 255;
                    data[row] = 255;
                    Ok(data)
                }
                _ => Err("unmapped"),
            },
        )
    }
    #[test]
    fn mirrored_and_border_sampling_apply_per_tap() {
        for layout in [2, 3] {
            let at = |mode, x, y| {
                addressed(0x51, layout, 0, mode, 7)
                    .unwrap()
                    .sample([x, y], [0; 2])
                    .unwrap()[0]
            };
            assert_eq!(at(1, -0.25, 0.25), 0.);
            assert_eq!(at(1, -0.75, 0.25), 1.);
            assert_eq!(at(1, 1.75, 0.25), 0.);
            assert_eq!(at(5, 1.75, 0.25), 1.);
            assert_eq!(at(5, -1.75, 0.25), 1.);
            assert_eq!(at(6, -0.75, 0.25), 1.);
            assert_eq!(at(6, -1.75, 0.25), 0.25);
            assert_eq!(at(3, -0.25, 0.25), 0.25);
            let linear = addressed(0x62, layout, 0, 3, 7).unwrap();
            assert_eq!(linear.sample([0., 0.25], [0; 2]).unwrap()[0], 0.125);
            assert_eq!(linear.sample([0., 0.], [0; 2]).unwrap()[0], 0.1875);
            assert!(linear.fetch([-1, 0]).is_none());
            assert!(addressed(0x51, layout, 0, 3, 0).is_err());
            assert!(addressed(0x51, layout, 0, 4, 7).is_err());
        }
    }

    #[test]
    fn paired_primitives_share_read_flags_only_within_a_launch() {
        let launch = LaunchImages::default();
        assert!(launch.get((3, None), || Err("missing")).is_err());
        let a = launch.get((3, None), || fixture(0x51, 3, 0)).unwrap();
        assert!(!a.used.get().unwrap().get());
        let b = launch.get((3, None), || unreachable!()).unwrap();
        b.fetch([0, 0]).unwrap();
        assert!(a.used.get().unwrap().get());
        let next = LaunchImages::default();
        let c = next.get((3, None), || fixture(0x51, 3, 0)).unwrap();
        assert!(!c.used.get().unwrap().get());
    }
    #[test]
    fn normalized_sampling_and_integer_loads_obey_layout_and_sampler_selection() {
        for layout in [2, 3] {
            let image = fixture(0x51, layout, 0).unwrap();
            assert_eq!(image.fetch([1, 0]), Some([1., 0., 0., 1.]));
            assert_eq!(image.fetch([0, 1]), Some([1., 0., 0., 1.]));
            assert!(image.fetch([-1, 0]).is_none());
            assert!(image.fetch([0, 2]).is_none());
            assert_eq!(image.sample([-0.25, 0.25], [0, 0]).unwrap()[0], 0.);
            assert_eq!(image.sample([0.25, 0.25], [1, 0]).unwrap()[0], 1.);
            assert_eq!(
                fixture(0x51, layout, 1)
                    .unwrap()
                    .sample([-0.25, 0.25], [0, 0])
                    .unwrap()[0],
                1.
            );
            assert_eq!(
                fixture(0x62, layout, 0)
                    .unwrap()
                    .sample([0.5, 0.5], [0, 0])
                    .unwrap()[0],
                0.5
            );
            for (filter, expected) in [(0x462, 0.), (0x862, 1.)] {
                let im = fixture(filter, layout, 0).unwrap();
                assert_eq!(im.sample([0.5; 2], [0; 2]).unwrap()[0], expected);
                assert_eq!(im.sample([0.25; 2], [0; 2]).unwrap()[0], 0.);
                assert_eq!(im.sample([0.75, 0.25], [0; 2]).unwrap()[0], 1.);
            }
            assert!(fixture(0xc62, layout, 0).is_err());
            assert!(fixture(0x61, layout, 0).is_err());
            assert!(fixture(0x51, layout, 2).is_err());
        }
        assert!(fixture(0x51, 0, 0).is_err());
        let pools = [[Some(0); 3]; 2];
        assert!(matches!(
            capture(pools, None, 0, false, &|_, _, _| Ok(vec![0; 31])),
            Err("descriptor-length")
        ));
        assert!(matches!(
            capture(pools, None, 1, false, &|_, _, _| unreachable!()),
            Err("pool-range")
        ));
    }
}

#[test]
fn tiled_depth_mips_shrink_blocks_and_preserve_view_origin() {
    let pools = [
        [Some(0), Some(0x100), Some(0)],
        [Some(0), Some(0x200), Some(0)],
    ];
    let words = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect();
    for (view, border) in [(0, 0), (0, 7), (1, 7), (0, 3)] {
        let image = capture(pools, Some(0), 0, true, &|addr, n, _| match (addr, n) {
            (0x100, 32) => Ok(words([
                0x29 | (4 << 7) | (2 << 10) | (3 << 19) | (7 << 28),
                0x400,
                3 << 21,
                (1 << 28) | 8,
                (border << 29) | (1 << 23) | 15,
                (1 << 31) | 15,
                0,
                0x10 | view,
            ])),
            (0x200, 32) => Ok(words([0x92, 0xd1, 256 << 12, 0, 0, 0, 0, 0])),
            (0x400, 1024) if view == 0 => Ok([0x55, 0, 0, 0].repeat(256)),
            (0x800, 512) => Ok([0, 255, 255, 255].repeat(128)),
            _ => Err("unexpected-read"),
        });
        if border == 3 {
            assert!(matches!(image, Err("tic-stored-border")));
            continue;
        }
        let mut image = image.unwrap();
        if view == 0 {
            for (mode, value) in [(0, 0.5), (1, 0.), (2, 1.)] {
                image.reduction = mode;
                assert_eq!(image.sample_lod([0.5; 2], [0, 0], 0.5).unwrap()[0], value);
                assert_eq!(image.sample_lod([0.5; 2], [0, 0], 0.).unwrap()[0], 0.);
                assert_eq!(image.sample_lod([0.5; 2], [0, 0], 1.).unwrap()[0], 1.);
            }
        }
        let mip = image.level(1 - view).unwrap();
        assert_eq!(mip.size(), [8, 8]);
        assert_eq!(mip.fetch([7, 7]).unwrap()[0], 1.);
        assert!(mip.fetch([8, 7]).is_none());
        assert!(image.level(2 - view).is_none());
    }
}

#[test]
fn narrow_float_textures_match_render_storage() {
    for bits in 0..=0x7bff {
        assert_eq!(crate::clear::half(expand(bits, 10).to_bits()) as u32, bits);
    }
    assert!(expand(0x7c00, 10).is_infinite());
    assert!(expand(0x7c01, 10).is_nan());
    let image = Image {
        used: Default::default(),
        width: 1,
        height: 1,
        bytes: 4,
        srgb: false,
        components: 0x21 | (2 << 19) | (3 << 22) | (4 << 25) | (7 << 28),
        storage: None,
        data: std::cell::OnceCell::from(std::rc::Rc::from(
            ((15u32 << 6) | (16 << 17) | (14 << 27))
                .to_le_bytes()
                .to_vec(),
        )),
        sampler: None,
        reduction: 0,
        border: [0.; 4],
        clamp: [0.; 2],
        mips: vec![],
    };
    assert_eq!(image.fetch([0, 0]), Some([1., 2., 0.5, 1.]));
    let half = Image {
        components: 0xc | (2 << 19) | (3 << 22) | (7 << 28),
        data: std::cell::OnceCell::from(std::rc::Rc::from(vec![0, 0xbc, 0, 0x80])),
        ..image
    };
    assert_eq!(
        half.fetch([0, 0]).unwrap().map(f32::to_bits),
        [-1f32, -0., 0., 1.].map(f32::to_bits)
    );
}

#[cfg(test)]
fn pitch_fixture(desc: u32, raw: &[u8]) -> Result<Image, &'static str> {
    pitch_conversion(desc, raw, 0)
}
#[cfg(test)]
fn pitch_conversion(desc: u32, raw: &[u8], flags: u32) -> Result<Image, &'static str> {
    capture(
        [[Some(0), Some(0x100), Some(0)], [None; 3]],
        None,
        0,
        false,
        &|address, len, _| match (address, len) {
            (0x100, 32) => Ok([desc, 0x400, 2 << 21, 1, (1 << 23) | flags, 1 << 31, 0, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect()),
            (0x400, 32) => {
                let mut out = vec![0; 32];
                out[..raw.len()].copy_from_slice(raw);
                Ok(out)
            }
            _ => Err("unmapped"),
        },
    )
}

#[test]
fn packed_texture_swaps_widths_and_preserves_integer_bits() {
    for (format, word, r, g) in [
        (0x0d, 0xab654321u32, 0x654321u32, 0xabu32),
        (0x0e, 0x654321ab, 0xab, 0x654321),
    ] {
        let raw = word.to_le_bytes();
        let desc = format | (4 << 7) | (4 << 10) | (3 << 19) | (2 << 22) | (6 << 25);
        let image = pitch_fixture(desc, &raw).unwrap();
        assert_eq!(image.fetch([0, 0]).unwrap().map(f32::to_bits), [g, r, 1, 0]);
        let mixed = format | (2 << 7) | (4 << 10) | (2 << 19) | (3 << 22);
        let px = pitch_fixture(mixed, &raw).unwrap().fetch([0, 0]).unwrap();
        assert_eq!(
            px[0],
            r as f32 / if format == 0x0d { 16777215. } else { 255. }
        );
        assert_eq!(px[1].to_bits(), g);
        assert_eq!(
            pitch_fixture(format | (3 << 7) | (2 << 19), &raw).err(),
            Some("packed-other-type")
        );
        assert_eq!(
            pitch_fixture(format | (4 << 19), &raw).err(),
            Some("tic-swizzle")
        );
    }
}

#[test]
fn descriptor_formats_validate_types_swizzles_and_unpack() {
    let load = |format: u32, kind: u32, channels: u32, raw: &[u8]| {
        let mut desc = format;
        for i in 0..4 {
            desc |= kind << (7 + 3 * i);
            desc |= if i < channels { 2 + i } else { 7 } << (19 + 3 * i);
        }
        pitch_fixture(desc, raw)
    };
    let floats: Vec<_> = [-1.0f32, 2., 0.5, 0.]
        .into_iter()
        .flat_map(f32::to_le_bytes)
        .collect();
    for (format, n, expected) in [
        (1, 4, [-1., 2., 0.5, 0.]),
        (2, 3, [-1., 2., 0.5, 1.]),
        (4, 2, [-1., 2., 1., 1.]),
    ] {
        let image = load(format, 7, n, &floats).unwrap();
        assert_eq!(image.fetch([0, 0]), Some(expected));
        assert_eq!(image.fetch([1, 0]), None);
        assert_eq!(load(format, 2, n, &floats).err(), Some("tic-type"));
    }
    for (format, n) in [(7, 3), (0x18, 2)] {
        assert_eq!(
            load(format, 2, n, &[0, 255, 255, 0]).unwrap().fetch([0, 0]),
            Some([0., 1., 1., 1.])
        );
        assert_eq!(load(format, 2, n + 1, &[]).err(), Some("tic-swizzle"));
    }
    for (format, raw, depth) in [
        (0x3a, 0xffff8000u32, 32768. / 65535.),
        (0x2a, 0x9a800000, 8388608. / 16777215.),
        (0x2b, 0x56800000, 8388608. / 16777215.),
    ] {
        assert_eq!(
            load(format, 2, 1, &raw.to_le_bytes())
                .unwrap()
                .fetch([0, 0]),
            Some([depth, 1., 1., 1.])
        );
        assert_eq!(load(format, 7, 1, &[]).err(), Some("tic-type"));
    }
    let rgba = (1023u32 | (512 << 20) | (1 << 30)).to_le_bytes();
    assert_eq!(
        load(9, 2, 4, &rgba).unwrap().fetch([0, 0]),
        Some([1., 0., 512. / 1023., 1. / 3.])
    );
}

#[test]
fn different_bindings_share_only_identical_storage_within_a_launch() {
    let reads = std::cell::Cell::new(0);
    let load = |cache: &LaunchImages, slot: u32| {
        capture_shared(
            cache,
            [[Some(0), Some(0x100), Some(2)], [None; 3]],
            None,
            slot,
            false,
            &|addr, n, _| {
                if addr == 0x400 {
                    reads.set(reads.get() + 1);
                    return Ok(vec![255; n]);
                }
                let desc = 0x1du32 | (2 << 7) | (2 << if slot == 1 { 22 } else { 19 });
                Ok([
                    desc,
                    0x400,
                    2 << 21,
                    if slot == 2 { 2 } else { 1 },
                    1 << 23,
                    1 << 31,
                    0,
                    0,
                ]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect())
            },
        )
        .unwrap()
    };
    let launch = LaunchImages::default();
    let a = load(&launch, 0);
    let b = load(&launch, 1);
    assert_eq!(reads.get(), 1);
    assert!(std::rc::Rc::ptr_eq(
        a.data.get().unwrap(),
        b.data.get().unwrap()
    ));
    assert!(!a.used.get().unwrap().get());
    assert_eq!(b.fetch([0, 0]), Some([0., 1., 0., 0.]));
    assert!(a.used.get().unwrap().get());
    assert_eq!(a.fetch([0, 0]), Some([1., 0., 0., 0.]));
    assert!(!load(&launch, 2).used.get().unwrap().get());
    assert!(!load(&LaunchImages::default(), 0).used.get().unwrap().get());
    assert_eq!(reads.get(), 3);
}

#[test]
fn srgb_color_conversion_precedes_swizzle_and_keeps_alpha_linear() {
    let desc = 8
        | (2 << 7)
        | (2 << 10)
        | (2 << 13)
        | (2 << 16)
        | (5 << 19)
        | (3 << 22)
        | (4 << 25)
        | (2 << 28);
    let image = pitch_conversion(desc, &[128, 10, 255, 128], 1 << 22).unwrap();
    let [a, g, b, r] = image.fetch([0, 0]).unwrap();
    assert_eq!(a, 128. / 255.);
    assert_eq!(b, 1.);
    assert!((g - 0.00303527).abs() < 1e-7);
    assert!((r - 0.2158605).abs() < 1e-7);
    assert_eq!(linear_channel(0), 0.);
    assert!((1..=255).all(|i| linear_channel(i) > linear_channel(i - 1)));
    assert_eq!(
        pitch_conversion(desc | (1 << 31), &[], 1 << 22).err(),
        Some("tic-packed-components")
    );
    assert_eq!(
        pitch_conversion(0x3a, &[], 1 << 22).err(),
        Some("tic-srgb-format")
    );
}

#[test]
fn deferred_mips_read_only_the_requested_level_and_retry_errors() {
    crate::experimental_layered(|| {
        let launch = LaunchImages::default();
        let image = capture_shared(
            &launch,
            [[Some(0), Some(0x100), Some(0)], [None; 3]],
            None,
            0,
            false,
            &|a, n, _| {
                assert_eq!((a, n), (0x100, 32));
                Ok([
                    0x1du32 | (2 << 7) | (2 << 19),
                    0x400,
                    3 << 21,
                    1 << 28,
                    (1 << 23) | 15,
                    (1 << 31) | 15,
                    0,
                    0x10,
                ]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect())
            },
        )
        .unwrap();
        let level = image.level(1).unwrap();
        assert_eq!(level.size(), [8, 8]);
        assert_eq!(
            level.materialize(&launch, &|_, _, _| Err("missing")),
            Err("missing")
        );
        assert!(launch.levels.borrow().is_empty());
        level
            .materialize(&launch, &|a, n, _| {
                assert_eq!((a, n), (0x800, 512));
                Ok(vec![255; n])
            })
            .unwrap();
        level
            .materialize(&launch, &|_, _, _| unreachable!())
            .unwrap();
        assert_eq!(level.fetch([1, 1]).unwrap()[0], 1.);
        assert!(image.data.get().is_none());
    })
}

#[test]
fn array_views_pin_only_the_selected_slice_and_keep_independent_usage() {
    let cache = LaunchImages::default();
    let read = |address, n, _| match address {
        0x100 => Ok([
            0x0fu32 | 4 << 7 | 2 << 19 | 6 << 28,
            0x800,
            3 << 21,
            0,
            5 << 23,
            1 << 16,
            0,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()),
        0x800 | 0xa00 => {
            assert_eq!(n, 512);
            let mut bytes = vec![0; n];
            bytes[..4].copy_from_slice(&(address as u32).to_le_bytes());
            Ok(bytes)
        }
        _ => Err("unexpected-read"),
    };
    let layer = |i| {
        cache.get((1, Some(i)), || {
            capture_view(
                &cache,
                [[Some(0), Some(0x100), Some(0)], [None; 3]],
                None,
                0,
                false,
                Some(i),
                &read,
            )
        })
    };
    let first = layer(0).unwrap();
    let second = layer(1).unwrap();
    assert!(std::rc::Rc::ptr_eq(&second, &layer(1).unwrap()));
    assert!(matches!(layer(2), Err("array-layer")));
    let texel = second.fetch([0, 0]).unwrap();
    assert_eq!(texel.map(f32::to_bits), [0xa00, 0, 0, 1]);
    assert!(!first.used.get().unwrap().get());
    assert_eq!(first.fetch([0, 0]).unwrap()[0].to_bits(), 0x800);
    assert!(second.fetch([-1, 0]).is_none());
    assert_eq!(
        second.array_border([-1, 0]).unwrap().map(f32::to_bits),
        [0, 0, 0, 1]
    );
    assert!(second.array_border([0, 0]).is_none());
    assert!(second.fetch([-1, 0]).is_none());
}
