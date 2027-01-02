//! Bounded B197 texture reads for the experimental software rasterizer.
//! The caller supplies ordered reads from the current GPU transaction.
use emulator_shader::batch::{lanes, texel_offset, Lanes, Mask, LANES};
use emulator_texture::{
    decode_bc1_rgba8, decode_bc3_rgba8, decode_bc4_rgba8, decode_bc5_rgba8, decode_bc6h_rgba16f,
    decode_bc7_rgba8, storage_size, unpack_2d, StorageLayout, TicHeader, TscHeader,
};

// A descriptor may cover both the source and destination mip of a
// reduction pass. Keep snapshots pinned, but track shader reads per level.
pub(crate) type Usage = std::sync::Arc<LevelUse>;

/// Color storage written by the running fragment. A level with the same base,
/// row stride, block height and texel size maps equal coordinates to equal bytes.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct FragmentTarget {
    pub address: u64,
    pub stride: usize,
    pub block_height_log2: Option<u8>,
    pub bytes: usize,
}
thread_local! {
    static FRAGMENT: std::cell::Cell<Option<(FragmentTarget, [u32; 2])>> =
        const { std::cell::Cell::new(None) };
}
/// Names the texel owned by the running fragment until dropped.
pub(crate) struct FragmentScope;
impl FragmentScope {
    pub fn enter(target: Option<FragmentTarget>, pixel: [u32; 2]) -> Self {
        Self::select(target, pixel);
        Self
    }
    /// Name another pixel while a scope is open.
    pub fn select(target: Option<FragmentTarget>, pixel: [u32; 2]) {
        FRAGMENT.set(target.map(|t| (t, pixel)));
    }
}
impl Drop for FragmentScope {
    fn drop(&mut self) {
        FRAGMENT.set(None);
    }
}

/// Which texels of one level a launch read, relative to its own output.
#[derive(Default)]
pub(crate) struct LevelUse(std::sync::atomic::AtomicU8);
impl LevelUse {
    const OWN: u8 = 1;
    const NO_TARGET: u8 = 2;
    const OTHER_BASE: u8 = 4;
    const OTHER_LAYOUT: u8 = 8;
    const NEAR: u8 = 16;
    const FAR: u8 = 32;

    fn record(&self, level: Option<FragmentTarget>, xy: [i32; 2]) {
        let bit = match (FRAGMENT.get(), level) {
            (Some((target, pixel)), Some(level)) if target == level => {
                let far = |i: usize| (i64::from(xy[i]) - i64::from(pixel[i])).abs();
                match far(0).max(far(1)) {
                    0 => Self::OWN,
                    1 => Self::NEAR,
                    _ => Self::FAR,
                }
            }
            (Some((target, _)), Some(level)) if target.address == level.address => {
                Self::OTHER_LAYOUT
            }
            (Some(_), _) => Self::OTHER_BASE,
            (None, _) => Self::NO_TARGET,
        };
        // Avoid contended writes: nearly every read repeats a known kind.
        if self.bits() & bit == 0 {
            self.0.fetch_or(bit, std::sync::atomic::Ordering::Relaxed);
        }
    }
    /// Workers have been joined before the flags are examined.
    fn bits(&self) -> u8 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn any(&self) -> bool {
        self.bits() != 0
    }
    /// Every read was the reading fragment's own destination texel.
    fn own_only(&self) -> bool {
        self.bits() == Self::OWN
    }
    fn describe(&self) {
        for (bit, tag) in [
            (Self::OWN, "feedback-own-texel"),
            (Self::NO_TARGET, "feedback-no-target"),
            (Self::OTHER_BASE, "feedback-other-base"),
            (Self::OTHER_LAYOUT, "feedback-other-layout"),
            (Self::NEAR, "feedback-near-texel"),
            (Self::FAR, "feedback-far-texel"),
        ] {
            if self.bits() & bit != 0 {
                crate::layered::note(tag);
            }
        }
    }
}
pub(crate) type Textures = std::collections::BTreeMap<(u16, Option<u32>), std::sync::Arc<Image>>;

#[derive(Default)]
pub(crate) struct LaunchImages {
    images: std::cell::RefCell<Textures>,
    levels: std::cell::RefCell<
        std::collections::BTreeMap<(u64, usize, usize, usize), (Usage, std::sync::Arc<[u8]>)>,
    >,
    pub depth: std::cell::OnceCell<Result<crate::depth::DepthTest, &'static str>>,
    /// First vertex and vertex count an indexed draw spans, if it is dense.
    pub span: std::cell::OnceCell<(u32, u32)>,
    /// Each attribute of that span, read once. `None` if that failed.
    pub blocks: std::cell::RefCell<
        std::collections::BTreeMap<usize, Option<(crate::draw::VertexSource, Vec<u8>)>>,
    >,
    /// Vertex ids of every triangle of a draw, unless one is unreadable.
    pub triangles: std::cell::OnceCell<Option<std::rc::Rc<crate::meshes::Mesh>>>,
    /// Exports of those vertices, once they have been run together.
    pub vertices: std::cell::RefCell<crate::layered::Ran>,
    /// Why nothing is seen of each triangle, once that is known, unless
    /// something may be. Empty if it cannot be told.
    pub hidden: std::cell::OnceCell<Vec<Option<&'static str>>>,
    /// How the first triangle went that was left to a device.
    pub way: std::cell::OnceCell<crate::layered::Way>,
    /// Every triangle of the draw was found to cover nothing.
    pub empty: std::cell::Cell<bool>,
    /// How many following instances to look at if this one covers nothing,
    /// and how many of those directly after it cover nothing either.
    pub ahead: std::cell::Cell<u32>,
    pub empty_ahead: std::cell::Cell<u32>,
    /// An attribute was read that the next instances have another value of.
    pub per_instance: std::cell::Cell<bool>,
    /// The first triangle stood for the whole draw, whose vertices are left
    /// to a device.
    pub whole: std::cell::Cell<bool>,
    /// That did not work out for this draw.
    pub on_cpu: std::cell::Cell<bool>,
}
impl LaunchImages {
    pub fn contains(&self, handle: (u16, Option<u32>)) -> bool {
        self.images.borrow().contains_key(&handle)
    }
    // Shader and bindings are immutable within one draw. Share the
    // unpacked data and the per-level read flags across both primitives.
    pub fn get(
        &self,
        handle: (u16, Option<u32>),
        capture: impl FnOnce() -> Result<Image, &'static str>,
    ) -> Result<std::sync::Arc<Image>, &'static str> {
        if let Some(image) = self.images.borrow().get(&handle) {
            return Ok(image.clone());
        }
        if self.images.borrow().len() >= 128 {
            return Err("image-view-limit");
        }
        let image = std::sync::Arc::new(capture()?);
        self.images.borrow_mut().insert(handle, image.clone());
        Ok(image)
    }
}
pub(crate) struct Image {
    used: std::sync::OnceLock<Usage>,
    mips: Vec<Image>,
    clamp: [f32; 2],
    /// Added to a level that is not named by the program.
    bias: f32,
    reduction: u32,
    border: [f32; 4],
    data: std::sync::OnceLock<std::sync::Arc<[u8]>>,
    storage: Option<(u64, usize, StorageLayout)>,
    width: usize,
    height: usize,
    /// Slice count and log2 GOB depth of a 3D image. None for a 2D view.
    volume: Option<(usize, u8)>,
    /// Bytes between the six faces of a cube. The faces are unpacked together.
    cube: Option<usize>,
    /// Layers of the array this is one of, or one.
    layers: u32,
    components: u32,
    srgb: bool,
    /// Channels are integers of the usual width for the format that stand for
    /// this, and not what the format usually has.
    norm: Option<Norm>,
    bytes: usize,
    /// Bytes per 4x4 block, or zero for an uncompressed level.
    block: usize,
    sampler: Option<TscHeader>,
    null: bool,
}

pub(crate) type Stamp = std::rc::Rc<std::cell::Cell<u64>>;
pub(crate) enum Snapshot {
    Global,
    Vertex,
    /// Vertices or indices, with a stamp as for a level.
    Kept(Stamp),
    Descriptor,
    /// The number is the stamp of the bytes already known, or zero. A reader
    /// that finds them unchanged returns none; otherwise it sets their stamp.
    Level(Usage, Stamp),
    Depth,
}
impl Snapshot {
    /// What the time to read it is reported as.
    pub fn phase(&self) -> &'static str {
        match self {
            Self::Global => "read-global",
            Self::Vertex | Self::Kept(_) => "read-vertices",
            Self::Descriptor => "read-descriptor",
            Self::Level(..) => "read-texels",
            Self::Depth => "read-depth",
        }
    }
    pub fn used(&self) -> bool {
        match self {
            Self::Level(level, _) => level.any(),
            _ => true,
        }
    }
    /// A fragment may read the texel it is about to write, provided the
    /// draw covers that texel once. No other self-read has a defined order.
    pub fn own_texel_only(&self) -> bool {
        matches!(self, Self::Level(level, _) if level.own_only())
    }
    pub fn describe_feedback(&self) {
        crate::layered::note(match self {
            Self::Global => "feedback-global",
            Self::Vertex | Self::Kept(_) => "feedback-vertex",
            Self::Descriptor => "feedback-descriptor",
            Self::Level(..) => "feedback-level",
            Self::Depth => "feedback-depth",
        });
        if let Self::Level(level, _) = self {
            level.describe();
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
    if crate::layered::trial() && sample && handle == 0 && tic.iter().all(|&b| b == 0) {
        crate::layered::note("experimental-null-tic");
        return Ok(Image::null_sample());
    }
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
            let pool = pools[0];
            crate::layered::note(if pool[2] == Some(0) {
                "tic-pool-limit-zero"
            } else {
                "tic-pool-limit-nonzero"
            });
            if pool[0] == Some(0) && pool[1] == Some(0) {
                crate::layered::note("tic-pool-zero-base");
            }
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
    let mut volume = None;
    let mut cube = None;
    // An array sample of a plain 2D view, which holds exactly layer zero. All
    // others are taken to be that one, as samples do with the last of an array.
    let single = sample && h.depth == 1 && matches!((w(4) >> 23) & 15, 1 | 7);
    let layer = if single && layer.is_some() && crate::layered::trial() {
        crate::layered::note("assumed-array-of-one");
        None
    } else {
        layer
    };
    if let Some(slice) = layer {
        if (w(4) >> 23) & 15 != 5 {
            crate::layered::note_text(format!(
                "array-of-{}-{}",
                (w(4) >> 23) & 15,
                if sample { "sampled" } else { "fetched" }
            ));
            return Err("array-dimension");
        }
        if slice >= h.depth {
            return Err("array-layer");
        }
        if w(3) >> 28 != 0 || w(2) >> 21 & 7 != 3 {
            return Err("array-layout");
        }
    } else if sample && (w(4) >> 23) & 15 == 2 {
        // A 3D view. Only the 3D sampling path accepts the resulting image.
        if w(2) >> 21 & 7 != 3 || (w(3) >> 6) & 7 > 5 || !(1..=512).contains(&h.depth) {
            return Err("volume-layout");
        }
        if w(7) & 255 != 0 || w(3) >> 28 != 0 {
            return Err("volume-mips");
        }
        volume = Some((h.depth as usize, ((w(3) >> 6) & 7) as u8));
    } else if sample && (w(4) >> 23) & 15 == 3 {
        // One cube. Only the sampling path for cubes accepts the image.
        if w(2) >> 21 & 7 != 3 || h.depth != 1 || h.width != h.height {
            return Err("cube-layout");
        }
        cube = Some(());
    } else if h.depth != 1 || !matches!((w(4) >> 23) & 15, 1 | 7) {
        crate::layered::note_text(format!(
            "tic-view-{}-{}",
            (w(4) >> 23) & 15,
            if sample { "sampled" } else { "fetched" }
        ));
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
        3 if w(3) & if volume.is_some() { 0x3e07 } else { 0x3fc7 } == 0 => {
            StorageLayout::BlockLinear {
                height_log2: h.block_linear_height_log2,
            }
        }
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
        // Stored as 4x4 blocks and decoded to RGBA8 (RGBA16F for the first two)
        // when the level is read.
        0x10 | 0x11 => (8, 3, 7),
        0x24 | 0x26 | 0x17 => (4, 4, 2),
        0x27 => (4, 1, 2),
        0x28 => (4, 2, 2),
        0x06 | 0x0a | 0x0b | 0x19 | 0x1a => return Err("tic-etc-eac"),
        0x0d | 0x0e => (4, 2, 2),
        0x30 => return Err("tic-float-stencil"),
        0x12..=0x16 | 0x1e => return Err("tic-packed-small"),
        0x20 => return Err("tic-shared-exponent"),
        0x25 => return Err("tic-bc2"),
        0x40..=0x7f => return Err("tic-extended"),
        _ => return Err("tic-format"),
    };
    // Bytes per 4x4 block, or zero for formats stored as single texels.
    let block = match h.format {
        0x24 | 0x27 => 8,
        0x10 | 0x11 | 0x26 | 0x17 | 0x28 => 16,
        _ => 0,
    };
    if block != 0 && (volume.is_some() || layer.is_some()) {
        return Err("tic-bc-layers");
    }
    if srgb && !matches!(h.format, 7 | 8 | 0x18 | 0x1d | 0x24 | 0x26 | 0x17) {
        return Err("tic-srgb-format");
    }
    let packed = matches!(h.format, 0x0d | 0x0e);
    // The first channel in use decides, the others have to agree.
    let mut used = (0..4).map(|lane| (w(0) >> (19 + 3 * lane)) & 7);
    let used = used.find(|src| (2..2 + channels).contains(src));
    let norm = used.and_then(|src| match (h.format, (w(0) >> (7 + 3 * (src - 2))) & 7) {
        (0x03 | 0x0c | 0x1b | 0x08 | 0x18 | 0x1d, 1) => Some(Norm::Signed),
        (0x03 | 0x0c | 0x1b | 0x08 | 0x18 | 0x1d, 4) => Some(Norm::Whole),
        (0x03 | 0x0c | 0x1b, 2) => Some(Norm::Unsigned),
        _ => None,
    });
    if srgb && norm.is_some() {
        return Err("tic-srgb-format");
    }
    let kind = norm.map_or(kind, |norm| match norm {
        Norm::Signed => 1,
        Norm::Unsigned => 2,
        Norm::Whole => 4,
    });
    for lane in 0..4 {
        let src = (w(0) >> (19 + 3 * lane)) & 7;
        if src == 0 || src == 7 {
            continue;
        }
        if (packed || layer.is_some() && h.format == 0x0f) && src == 6 && !sample {
            continue;
        }
        if norm == Some(Norm::Whole) && src == 6 {
            continue;
        }
        // Packed Z24S8 has stencil in R and normalized depth in G.
        if (h.format == 0x29 && src == 2) || !(2..2 + channels).contains(&src) {
            return Err("tic-swizzle");
        }
        let ty = (w(0) >> (7 + 3 * (src - 2))) & 7;
        if layer.is_some() && !sample && h.format == 0x0f && matches!(ty, 3 | 4) {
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
            crate::layered::note_text(format!("tic-type-{:x}-is-{ty}", h.format));
            return Err("tic-type");
        }
    }
    let mut border = [0.; 4];
    let mut reduction = 0;
    let mut clamp = [0., 0.];
    let mut bias = 0.;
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
        // Signed, with eight fractional bits.
        bias = ((filter << 7) as i32 >> 19) as f32 / 256.;
        if last > 0 && bias != 0. {
            crate::layered::note("sampler-lod-bias");
        }
        if last > 0 && (control >> 20) & 7 != 0 {
            crate::layered::note("assumed-isotropic");
        }
        if w(5) >> 31 == 0 || control & (1 << 9) != 0 || reduction == 3 {
            return Err("tsc-conversion");
        }
        if s.mag_filter != s.min_filter || !matches!(s.min_filter, 1 | 2) || s.mip_filter == 0 {
            return Err("tsc-filter");
        }
        // A mix of integers would not be one, and a border has no bits.
        if norm == Some(Norm::Whole)
            && (s.min_filter != 1
                || last > 0 && s.mip_filter == 3
                || reduction != 0
                || [s.wrap_s, s.wrap_t].iter().any(|w| !matches!(w, 0..=2 | 5)))
        {
            return Err("tsc-integer");
        }
        // The third axis addresses only 3D views.
        let wrap_r = if volume.is_some() { s.wrap_r } else { s.wrap_s };
        for wrap in [s.wrap_s, s.wrap_t, wrap_r] {
            match wrap {
                0..=2 | 5 => {}
                3 | 4 | 6 if w(4) >> 29 == 7 => {
                    for (dst, raw) in border.iter_mut().zip(tsc[16..].chunks_exact(4)) {
                        *dst = f32::from_le_bytes(raw.try_into().unwrap());
                    }
                    if !border.iter().all(|v| v.is_finite()) {
                        return Err("tsc-border-nonfinite");
                    }
                }
                3 | 4 | 6 => return Err("tsc-stored-border"),
                _ => return Err("tsc-legacy-mirror-clamp"),
            }
        }
        Some(s)
    } else {
        None
    };
    let mut levels = Vec::new();
    let mut address = h.address;
    let cube = match cube {
        Some(()) => {
            let stored = [bytes, block, usize::from(h.block_linear_height_log2)];
            Some(face_stride(h.width as usize, w(3) >> 28, stored).ok_or("tic-size")?)
        }
        None => None,
    };
    let mut layout = layout;

    for mip in 0..=last {
        let width = (h.width >> mip).max(1) as usize;
        let height = (h.height >> mip).max(1) as usize;
        let (row, rows) = stored_extent(width, height, bytes, block);
        if mip > 0 {
            let StorageLayout::BlockLinear {
                ref mut height_log2,
            } = layout
            else {
                return Err("pitch-mips");
            };
            while *height_log2 > 0 && rows <= (4usize << *height_log2) {
                *height_log2 -= 1;
            }
        }
        let mut n = storage_size(row, rows, layout).map_err(|_| "tic-size")?;
        if let Some((depth, log2)) = volume {
            n = n
                .checked_mul(depth.next_multiple_of(1 << log2))
                .ok_or("tic-size")?;
        }
        if let Some(stride) = cube {
            n = stride
                .checked_mul(5)
                .and_then(|v| v.checked_add(n))
                .ok_or("tic-size")?;
        }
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
                volume,
                cube,
                layers: if layer.is_some() { h.depth } else { 1 },
                data: Default::default(),
                components: w(0),
                srgb,
                norm,
                bytes,
                block,
                sampler,
                clamp,
                bias,
                reduction,
                border,
                mips: vec![],
                null: false,
            });
        }
        let one = n - cube.map_or(0, |stride| 5 * stride);
        address = address.checked_add(one as u64).ok_or("tic-address")?;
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

/// Both channels of a 24 and 8 bit word, each with its largest value. Red
/// starts at bit zero.
fn packed_pair(word: u32, components: u32) -> [(u32, u32); 2] {
    let red = if components & 127 == 0x0d { 24 } else { 8 };
    [(0, red), (red, 32 - red)].map(|(start, bits)| {
        let max = (1u32 << bits) - 1;
        (word >> start & max, max)
    })
}

/// What integers in the channels of a texture stand for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Norm {
    /// 0 to 1.
    Unsigned,
    /// -1 to 1.
    Signed,
    /// Themselves. Programs get their bits and not floats.
    Whole,
}
/// Whether the channels of a format that can be normalized have 16 bits.
fn wide(components: u32) -> bool {
    matches!(components & 127, 0x03 | 0x0c | 0x1b)
}
/// What integers of 8 or 16 bits stand for. The lowest signed one is -1 like
/// the one after it. Whole ones are given as the same numbers.
fn normals(bytes: &[u8], wide: bool, norm: Norm, mut out: impl FnMut(f32)) {
    if wide {
        for b in bytes.chunks_exact(2).map(|b| [b[0], b[1]]) {
            out(match norm {
                Norm::Signed => (f32::from(i16::from_le_bytes(b)) / 32767.).max(-1.),
                Norm::Unsigned => f32::from(u16::from_le_bytes(b)) / 65535.,
                Norm::Whole => f32::from(u16::from_le_bytes(b)),
            });
        }
    } else {
        for &b in bytes {
            out(match norm {
                Norm::Signed => (f32::from(b as i8) / 127.).max(-1.),
                Norm::Unsigned => f32::from(b) / 255.,
                Norm::Whole => f32::from(b),
            });
        }
    }
}
/// Texels of a format no host has as floats. The last few results are kept, so
/// that equal levels stay recognizable by their pointers.
/// The first word of the view says how: its format and the channels' types.
fn as_floats(
    words: &std::sync::Arc<[u8]>,
    components: u32,
    norm: Option<Norm>,
) -> std::sync::Arc<[u8]> {
    let format = components & 0x1fff | norm.map_or(0, |norm| 1 + norm as u32) << 16;
    type Pair = (u32, [std::sync::Arc<[u8]>; 2]);
    thread_local! {
        static KNOWN: std::cell::RefCell<Vec<Pair>> = const { std::cell::RefCell::new(vec![]) };
    }
    KNOWN.with_borrow_mut(|known| {
        let same = |k: &&Pair| k.0 == format && std::sync::Arc::ptr_eq(&k.1[0], words);
        if let Some((_, [_, floats])) = known.iter().find(same) {
            return floats.clone();
        }
        let word = |w: &[u8]| u32::from_le_bytes([w[0], w[1], w[2], w[3]]);
        let floats: std::sync::Arc<[u8]> = match components & 127 {
            0x03 | 0x0c | 0x1b | 0x08 | 0x18 | 0x1d => {
                let mut floats = Vec::with_capacity(words.len() * 4);
                let norm = norm.unwrap_or(Norm::Unsigned);
                normals(words, wide(components), norm, |v| {
                    floats.extend(v.to_le_bytes())
                });
                floats
            }
            0x3a => words
                .chunks_exact(2)
                .flat_map(|w| (f32::from(u16::from_le_bytes([w[0], w[1]])) / 65535.).to_le_bytes())
                .collect::<Vec<_>>(),
            0x29 => words
                .chunks_exact(4)
                .flat_map(|w| ((word(w) >> 8) as f32 / 16777215.).to_le_bytes())
                .collect(),
            0x0d | 0x0e => words
                .chunks_exact(4)
                .flat_map(|w| {
                    let mut lane = 0;
                    packed_pair(word(w), components).map(|(v, max)| {
                        let integer = components >> (7 + 3 * lane) & 7 == 4;
                        lane += 1;
                        v as f32 / if integer { 1. } else { max as f32 }
                    })
                })
                .flat_map(f32::to_le_bytes)
                .collect(),
            _ => words
                .chunks_exact(4)
                .flat_map(|w| ((word(w) & 0xff_ffff) as f32 / 16777215.).to_le_bytes())
                .collect(),
        }
        .into();
        let size = |k: &Pair| k.1[1].len();
        let mut total = floats.len() + known.iter().map(size).sum::<usize>();
        while !known.is_empty() && (known.len() >= 64 || total > 128 << 20) {
            total -= size(&known.remove(0));
        }
        known.push((format, [words.clone(), floats.clone()]));
        floats
    })
}

/// Address and decoding parameters of a level, see [`Image::materialize`].
type LevelKey = (u64, usize, usize, usize);
/// Levels decoded by earlier draws, most recently used last.
/// The bytes of a level and what they decode to.
struct DecodedLevel {
    bytes: Vec<u8>,
    data: std::sync::Arc<[u8]>,
    /// Names the read that last returned these bytes.
    stamp: u64,
    used: u64,
}
#[derive(Default)]
struct Decoded {
    levels: std::collections::HashMap<LevelKey, DecodedLevel>,
    total: usize,
    clock: u64,
}
impl Decoded {
    // A scene samples hundreds of textures in every frame, each with its mips.
    const LEVELS: usize = if cfg!(test) { 64 } else { 8192 };
    const BYTES: usize = 1 << 30;
}
thread_local! {
    static DECODED: std::cell::RefCell<Decoded> = std::cell::RefCell::default();
}
/// Decode a level unless the last result for it is still good. `read` gets the
/// stamp of that one, or zero, and returns nothing if the bytes are the same.
/// Otherwise it returns them with their stamp.
fn decoded(
    key: LevelKey,
    read: impl FnOnce(u64) -> Result<Option<(Vec<u8>, u64)>, &'static str>,
    decode: impl FnOnce(&[u8]) -> Result<Vec<u8>, &'static str>,
) -> Result<std::sync::Arc<[u8]>, &'static str> {
    // The read may need other textures, so nothing is borrowed meanwhile.
    let known = DECODED.with_borrow(|d| d.levels.get(&key).map(|l| (l.stamp, l.data.clone())));
    let new = read(known.as_ref().map_or(0, |k| k.0))?;
    DECODED.with_borrow_mut(|d| {
        d.clock += 1;
        let used = d.clock;
        let Some((bytes, stamp)) = new else {
            if let Some(level) = d.levels.get_mut(&key) {
                level.used = used;
            }
            return known.map(|k| k.1).ok_or("level-stamp");
        };
        if let Some(level) = d.levels.get_mut(&key) {
            // The guest may have changed the texture since.
            if level.bytes == bytes {
                (level.stamp, level.used) = (stamp, used);
                return Ok(level.data.clone());
            }
        }
        let _timer = crate::layered::phase("texture-decode");
        let data: std::sync::Arc<[u8]> = decode(&bytes)?.into();
        let size = |l: &DecodedLevel| l.bytes.len() + l.data.len();
        let level = DecodedLevel {
            bytes,
            data: data.clone(),
            stamp,
            used,
        };
        d.total += size(&level);
        if let Some(old) = d.levels.insert(key, level) {
            d.total -= size(&old);
        }
        while d.levels.len() > Decoded::LEVELS || d.total > Decoded::BYTES {
            let oldest = d.levels.iter().min_by_key(|l| l.1.used).map(|l| *l.0);
            let Some(old) = oldest.and_then(|k| d.levels.remove(&k)) else {
                break;
            };
            d.total -= size(&old);
        }
        Ok(data)
    })
}

fn stored_extent(width: usize, height: usize, bytes: usize, block: usize) -> (usize, usize) {
    if block == 0 {
        (width * bytes, height)
    } else {
        (width.div_ceil(4) * block, height.div_ceil(4))
    }
}

/// Bytes between the faces of a cube with levels up to `last`, each of which
/// has room for all of its levels. Those get flatter blocks as they shrink.
fn face_stride(size: usize, last: u32, [bytes, block, log2]: [usize; 3]) -> Option<usize> {
    let mut height_log2 = u8::try_from(log2).ok()?;
    let mut total = 0usize;
    for mip in 0..=last {
        let edge = (size >> mip).max(1);
        let (row, rows) = stored_extent(edge, edge, bytes, block);
        while mip > 0 && height_log2 > 0 && rows <= (4usize << height_log2) {
            height_log2 -= 1;
        }
        let level = storage_size(row, rows, StorageLayout::BlockLinear { height_log2 }).ok()?;
        total = total.checked_add(level)?;
    }
    total.checked_next_multiple_of(512 << log2)
}

/// Face of a cube a direction meets, and where on it: two coordinates and the
/// length of the longest axis, by which they are divided. Of equally long axes
/// the last one counts.
fn cube_face<T>([x, y, z]: [T; 3]) -> (usize, [T; 2], T)
where
    T: Copy + PartialOrd + Default + std::ops::Neg<Output = T>,
{
    let zero = T::default();
    let abs = |v: T| if v < zero { -v } else { v };
    let (ax, ay, az) = (abs(x), abs(y), abs(z));
    if az >= ax && az >= ay {
        if z >= zero {
            (4, [x, -y], az)
        } else {
            (5, [-x, -y], az)
        }
    } else if ay >= ax {
        if y >= zero {
            (2, [x, z], ay)
        } else {
            (3, [x, -z], ay)
        }
    } else if x >= zero {
        (0, [-z, -y], ax)
    } else {
        (1, [z, -y], ax)
    }
}
/// The texel of another face that touches one just past the edge of `face`.
/// Not for positions past two edges, which no texel has.
fn cube_neighbour(face: usize, [i, j]: [i32; 2], size: i32) -> (usize, [i32; 2]) {
    // In halves of a texel from the middle of the face.
    let (s, t, m) = (2 * i + 1 - size, 2 * j + 1 - size, size);
    let direction = match face {
        0 => [m, -t, -s],
        1 => [-m, -t, s],
        2 => [s, m, t],
        3 => [s, -m, -t],
        4 => [s, -t, m],
        _ => [-s, -t, -m],
    };
    let (face, at, longest) = cube_face(direction.map(i64::from));
    let size = i64::from(size);
    let texel = |v: i64| ((v + longest) * size / (2 * longest)).min(size - 1) as i32;
    (face, at.map(texel))
}

/// Unpack a block-linear volume into tight slices. Slices of one block are
/// interleaved: each contributes a column of GOBs before the next one starts.
fn unpack_volume(
    bytes: &[u8],
    [row, height, depth]: [usize; 3],
    [height_log2, depth_log2]: [u8; 2],
) -> Option<Vec<u8>> {
    let (rows, deep) = (8usize << height_log2, 1usize << depth_log2);
    let pitch = row.next_multiple_of(64);
    let plane = pitch.checked_mul(height.next_multiple_of(rows))?;
    let mut out = Vec::with_capacity(row.checked_mul(height)?.checked_mul(depth)?);
    for z in 0..depth {
        let slice = z / deep * deep * plane + z % deep * rows * 64;
        for y in 0..height {
            let line = slice + y / rows * rows * pitch * deep + y % rows / 8 * 512;
            for x in (0..row).step_by(16) {
                let sector = (y & 1) | (y & 6) << 1 | (x & 16) >> 3 | (x & 32) >> 1;
                let at = line + x / 64 * rows * 64 * deep + sector * 16;
                out.extend_from_slice(bytes.get(at..at + (row - x).min(16))?);
            }
        }
    }
    Some(out)
}

/// Texel index of one addressed tap. Border modes may leave the image.
fn address(mode: u32, at: i32, size: i32) -> Option<i32> {
    let mirrored = if at < 0 { !at } else { at };
    Some(match mode {
        0 => at.rem_euclid(size),
        1 => {
            let pos = at.rem_euclid(2 * size);
            pos.min(2 * size - 1 - pos)
        }
        2 => at.clamp(0, size - 1),
        // Mode 4 has clamped the position already.
        3 | 4 => at,
        5 => mirrored.min(size - 1),
        6 => mirrored,
        _ => return None,
    })
}

/// A texel position, as it is up to 2^24. Farther out there are only whole
/// texels, so a repeated image looks the same at a position nearer by, and
/// the other modes only need to know the side. Sampling has no error to
/// report, so an infinite position is the last one on its side, and one that
/// is not a number is assumed to be zero.
///
/// Mode 4 clamps a coordinate to the image, not to its texels, so filtering
/// at an edge takes half of the border.
fn position(coord: f32, size: i32, mode: u32, linear: bool) -> f32 {
    const FAR: f32 = 16_777_216.;
    let coord = match mode {
        4 if linear => coord.clamp(-0.5, size as f32 - 0.5),
        4 => coord.clamp(0., (size - 1) as f32),
        _ => coord,
    };
    if coord.abs() <= FAR {
        return coord;
    }
    if !coord.is_finite() {
        crate::layered::note("assumed-nonfinite-coordinate");
    }
    if coord.is_nan() {
        return 0.;
    }
    // Mirrored images repeat after two sizes.
    let period = (2 * size) as f32;
    let whole = (FAR / 2. / period).floor() * period;
    coord.clamp(f32::MIN, f32::MAX) % period + whole.copysign(coord)
}
/// A level of detail for clamping, which only refuses to be no number.
fn detail(lod: f32) -> f32 {
    if lod.is_nan() {
        crate::layered::note("assumed-nonfinite-level");
        return 0.;
    }
    lod
}

/// Two addressed taps along one axis, the weight of the second, and whether
/// all of them are inside the image. None if the mode is refused.
type Taps = ([[i32; LANES]; 2], [f32; LANES], bool);
fn taps(
    at: &Lanes,
    delta: &[i32; LANES],
    mode: u32,
    size: i32,
    linear: bool,
    mask: Mask,
) -> Option<Taps> {
    if mode >= 7 {
        return None;
    }
    let half = if linear { 0.5 } else { 0. };
    let (mut base, mut part, mut bad) = ([0i32; LANES], [0f32; LANES], 0);
    for i in 0..LANES {
        let coord = f32::from_bits(at[i]) * size as f32 - half;
        // Also true for NaN.
        bad |= Mask::from(mode == 4 || !(coord.abs() <= 16_777_216.)) << i;
        let floor = coord.floor();
        base[i] = (floor as i32).wrapping_add(delta[i]);
        part[i] = coord - floor;
    }
    for i in lanes(bad & mask) {
        let coord = position(
            f32::from_bits(at[i]) * size as f32 - half,
            size,
            mode,
            linear,
        );
        base[i] = coord.floor() as i32 + delta[i];
        part[i] = coord - coord.floor();
    }
    let mut out = [[0; LANES]; 2];
    let mut inside = true;
    for (k, out) in out.iter_mut().enumerate() {
        if mode == 2 {
            for i in 0..LANES {
                out[i] = base[i].wrapping_add(k as i32).clamp(0, size - 1);
            }
            continue;
        }
        for i in lanes(mask) {
            let at = base[i] + k as i32;
            // Every mode keeps a texel that is already inside.
            out[i] = if (0..size).contains(&at) {
                at
            } else {
                address(mode, at, size)?
            };
            inside &= (0..size).contains(&out[i]);
        }
    }
    Some((out, part, inside))
}
fn choose(mask: Mask, yes: &[f32; LANES], no: &[f32; LANES]) -> [f32; LANES] {
    std::array::from_fn(|i| if mask >> i & 1 != 0 { yes[i] } else { no[i] })
}
fn scalar_lanes(
    mask: Mask,
    mut sample: impl FnMut(usize) -> Option<[f32; 4]>,
) -> Option<[[f32; LANES]; 4]> {
    let mut out = [[0.; LANES]; 4];
    for i in lanes(mask) {
        for (out, v) in out.iter_mut().zip(sample(i)?) {
            out[i] = v;
        }
    }
    Some(out)
}

// All supported narrow float components have an exponent bias of 15.
// Place the fraction directly in binary32, including the payload of NaNs.
#[inline(always)]
pub(crate) fn expand(value: u32, fraction_bits: u32) -> f32 {
    let exp = (value >> fraction_bits) & 31;
    let f = value & ((1 << fraction_bits) - 1);
    // Both forms are cheap, so sixteen of these can run without branches.
    let small = (f as i32 as f32) * f32::from_bits((113 - fraction_bits) << 23);
    let biased = if exp == 31 { 255 } else { exp + 112 };
    let normal = f32::from_bits((biased << 23) | (f << (23 - fraction_bits)));
    if exp == 0 {
        small
    } else {
        normal
    }
}

// Decode before swizzle and filtering. Alpha is always linear.
pub(crate) fn linear_channel(v: u8) -> f32 {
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

thread_local! {
    static SLICES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
pub(crate) fn skip_slice_notes() {
    SLICES.set(u64::MAX);
}
/// Tag the first position a 3D sample takes in each distinct slice.
fn note_volume_slice(at: f32, wrap: u32) {
    let base = (at.floor() as i32).clamp(-8, 55);
    let bit = 1 << (base + 8);
    if SLICES.get() & bit == 0 {
        SLICES.set(SLICES.get() | bit);
        crate::layered::note_text(format!("volume-slice-{base:02}-at-{at:.4}-wrap-{wrap}"));
    }
}

impl Image {
    fn null_sample() -> Self {
        Self {
            used: Default::default(),
            mips: Vec::new(),
            clamp: [0., 0.],
            bias: 0.,
            reduction: 0,
            border: [0.; 4],
            data: Default::default(),
            storage: None,
            width: 0,
            height: 0,
            volume: None,
            cube: None,
            layers: 1,
            components: 0,
            srgb: false,
            norm: None,
            bytes: 0,
            block: 0,
            sampler: None,
            null: true,
        }
    }
    pub fn layers(&self) -> u32 {
        self.layers
    }
    /// Integers of a single byte, which a host holds as if they were fractions.
    fn is_whole_byte(&self) -> bool {
        self.norm == Some(Norm::Whole) && self.components & 127 == 0x1d
    }
    /// Host format, and the only guest channel that exists if there is one.
    fn host_format(&self) -> Result<(crate::accel::HostFormat, Option<u32>), &'static str> {
        use crate::accel::HostFormat;
        if self.is_whole_byte() {
            // As fractions of 255, see `integer_lanes`.
            return Ok((HostFormat::R8, None));
        }
        if self.norm.is_some() {
            // Not every host has these, so it gets floats.
            return Ok((
                match self.components & 127 {
                    0x1b | 0x1d => HostFormat::R32f,
                    0x0c | 0x18 => HostFormat::Rg32f,
                    _ => HostFormat::Rgba32f,
                },
                None,
            ));
        }
        // The last component is where the only host channel comes from.
        Ok(match (self.components & 127, self.srgb) {
            (0x01, false) => (HostFormat::Rgba32f, None),
            (0x03 | 0x10 | 0x11, false) => (HostFormat::Rgba16f, None),
            (0x04 | 0x0d | 0x0e, false) => (HostFormat::Rg32f, None),
            (0x08 | 0x24 | 0x26 | 0x17, false) | (0x27 | 0x28, false) => (HostFormat::Rgba8, None),
            (0x08 | 0x24 | 0x26 | 0x17, true) => (HostFormat::Rgba8Srgb, None),
            (0x09, false) => (HostFormat::Rgb10a2, None),
            (0x0c, false) => (HostFormat::Rg16f, None),
            (0x0f | 0x2f, false) => (HostFormat::R32f, None),
            (0x18, false) => (HostFormat::Rg8, None),
            (0x1b, false) => (HostFormat::R16f, None),
            (0x1d, false) => (HostFormat::R8, None),
            (0x21, false) => (HostFormat::Rgb11f, None),
            // The fourth byte is never selected.
            (0x07, false) => (HostFormat::Rgba8, None),
            (0x07, true) => (HostFormat::Rgba8Srgb, None),
            // Depth is the second component of a packed word.
            (0x29, false) => (HostFormat::R32f, Some(3)),
            (0x2a | 0x2b | 0x3a, false) => (HostFormat::R32f, Some(2)),
            (format, srgb) => {
                crate::layered::note_text(format!("texture-format-{format:#04x}-srgb-{srgb}"));
                return Err("texture-format");
            }
        })
    }
    /// Channels of a view for which the images from [`Self::host`] hold the
    /// number that a fetch returns as an integer, always below 2^24. Integers of
    /// 32 bits are not among them: there the host has the very same bits. With
    /// the bit twelve above, the image has that number as a fraction of 255.
    pub fn integer_lanes(&self) -> u16 {
        if self.null {
            return 0;
        }
        let packed = matches!(self.components & 127, 0x0d | 0x0e);
        (0..4u32)
            .filter(|lane| match self.components >> (19 + 3 * lane) & 7 {
                6 => true,
                source @ (2 | 3) if packed => self.components >> (1 + 3 * source) & 7 == 4,
                2..=5 => self.norm == Some(Norm::Whole),
                _ => false,
            })
            .fold(0, |all, lane| {
                let source = self.components >> (19 + 3 * lane) & 7;
                let fraction = self.is_whole_byte() && source != 6;
                all | (1 | u16::from(fraction) << 12) << lane
            })
    }
    /// The same for a view of packed words of which only the depth or only the
    /// stencil is read, with an image of those as fractions in place of the
    /// words. Such lanes also have the bit four or eight above. True for the
    /// stencil.
    pub fn part_of_depth(&self, read_mask: u8) -> Option<(u16, bool)> {
        let depth = match self.components & 127 {
            0x0d => 2,
            0x0e => 3,
            _ => return None,
        };
        let lanes_of = |part: u32, fraction: u16| {
            let kind = self.components >> (1 + 3 * part) & 7;
            (0..4u32)
                .filter(|lane| read_mask >> lane & 1 != 0)
                .try_fold(0, |all, lane| {
                    match (self.components >> (19 + 3 * lane) & 7, kind) {
                        (0 | 7, _) => Some(all),
                        (6, _) => Some(all | 1 << lane),
                        (source, 2) if source == part => Some(all),
                        (source, 4) if source == part => Some(all | (1 | fraction) << lane),
                        _ => None,
                    }
                })
        };
        let of_depth = lanes_of(depth, 0x10).map(|lanes| (lanes, false));
        of_depth.or_else(|| Some((lanes_of(5 - depth, 0x100)?, true)))
    }
    /// Whether an image of a colour target has exactly the texels of this
    /// view, or of this one of its layers or levels. It may have more of them
    /// to the right and below.
    pub fn shows(
        &self,
        surface: &crate::ColorClear,
        format: crate::accel::HostFormat,
        read_mask: u8,
        slice: u32,
    ) -> bool {
        if self.null || self.cube.is_some() || self.norm.is_some() && !self.is_whole_byte() {
            return false;
        }
        let same_place = match self.volume {
            Some((_, log2)) => self.has_slice(surface, log2, slice),
            None => {
                let target = surface.fragment_target();
                target.is_some() && self.as_target() == target
            }
        };
        if !same_place || self.size()[0] > surface.width || self.size()[1] > surface.height {
            return false;
        }
        let same = self.has_texels_of(surface.format, format, read_mask);
        if !same {
            crate::layered::note("resident-other-format");
            let kind = self.components & 127;
            crate::layered::note_text(format!("resident-{:x}-read-as-{kind:02x}", surface.format));
        }
        same
    }
    /// Whether an image of this format for a target of that one has the texels
    /// as this view reads them.
    fn has_texels_of(&self, target: u32, format: crate::accel::HostFormat, read_mask: u8) -> bool {
        use crate::accel::HostFormat;
        let depths = format.is_depth();
        match self.host_format() {
            Ok((HostFormat::Rgba8, None)) => {
                matches!(format, HostFormat::Rgba8 | HostFormat::Bgra8)
            }
            // The same numbers, which the device makes of its own depths.
            Ok((HostFormat::R32f, None)) if target == crate::depth::ZF32 => true,
            Ok((HostFormat::R32f, Some(_))) => matches!(
                (self.components & 127, target),
                (0x29, crate::depth::Z24S8) | (0x2a | 0x2b, crate::depth::S8Z24)
            ),
            Ok((HostFormat::Rg32f, None)) if depths => {
                matches!(
                    (self.components & 127, target),
                    (0x0e, crate::depth::Z24S8) | (0x0d, crate::depth::S8Z24)
                ) && self.part_of_depth(read_mask).is_some()
            }
            Ok((f, None)) => f == format,
            _ => false,
        }
    }
    /// The loaded texels of this view as an image for a target of the given
    /// format would have them.
    pub fn rows_for(
        &self,
        target: u32,
        format: crate::accel::HostFormat,
        read_mask: u8,
    ) -> Option<Vec<u8>> {
        let flat = !(self.null || self.is_solid() || self.norm.is_some() && !self.is_whole_byte());
        if !flat || !self.has_texels_of(target, format, read_mask) {
            return None;
        }
        let data = self.data.get()?;
        if data.len() != self.width * self.height * self.bytes {
            return None;
        }
        // Devices only take depths that a draw could have left.
        let fits = |t: &[u8]| {
            let depth = f32::from_le_bytes([t[0], t[1], t[2], t[3]]);
            (0. ..=1.).contains(&depth)
        };
        if target == crate::depth::ZF32 && !data.chunks_exact(4).all(fits) {
            return None;
        }
        let mut rows = data.to_vec();
        crate::depth::to_host(target, &mut rows);
        Some(rows)
    }
    /// Names the loaded texels for as long as it is kept.
    pub fn loaded(&self) -> Option<&std::sync::Arc<[u8]>> {
        self.data.get()
    }
    /// Slices of a volume, which are images of their own if they were drawn.
    pub fn slices(&self) -> u32 {
        self.volume.map_or(1, |(depth, _)| depth as u32)
    }
    /// Whether a slice of this volume is exactly where the surface is.
    fn has_slice(&self, surface: &crate::ColorClear, block_depth_log2: u8, slice: u32) -> bool {
        let Some((address, _, StorageLayout::BlockLinear { height_log2 })) = self.storage else {
            return false;
        };
        let (gobs, row) = (1u32 << height_log2, self.width * self.bytes);
        let blocks = |height: u32| height.div_ceil(8 * gobs);
        surface.address.0 == address
            && surface.slice == slice
            && surface.block_depth == 1 << block_depth_log2
            && surface.block_height == Some(gobs)
            && surface.pitch as usize == row.next_multiple_of(64)
            && surface.pixel_bytes() as usize == self.bytes
            && blocks(surface.storage_height) == blocks(self.height as u32)
    }
    /// Whether a device mixes its texels.
    pub fn is_filtered(&self) -> bool {
        self.reduction != 0
            || (self.sampler).is_some_and(|s| s.min_filter == 2 || s.mip_filter == 3)
    }
    /// Loaded layers of one view for a host device, or images of one format
    /// that `shows` them, for each level of each layer. With `only`, this level alone. Errors name anything the device could sample differently from this
    /// module.
    pub fn host(
        layers: &[std::sync::Arc<Image>],
        kind: crate::accel::ImageKind,
        residents: Vec<std::rc::Rc<crate::resident::HostImage>>,
        read_mask: u8,
        only: Option<u32>,
    ) -> Result<crate::accel::HostTexture, &'static str> {
        use crate::accel::{
            HostFormat, HostSampler, HostSwizzle, HostTexture, HostWrap, ImageKind,
        };
        let first = layers.first().ok_or("texture-empty")?;
        let first = first.level(only.unwrap_or(0)).ok_or("texture-level")?;
        if first.null {
            // Every read is zero, which the unread one is as well.
            crate::layered::note("texture-null");
            return Ok(HostTexture::unread(kind));
        }
        if first.volume.is_some() != (kind == ImageKind::Volume) {
            return Err("texture-volume");
        }
        if first.cube.is_some() != (kind == ImageKind::Cube) {
            return Err("texture-cube");
        }
        let cube = first.cube.map(|_| 6);
        let depth = first.volume.map(|(depth, _)| depth).or(cube);
        let (format, single) = first.host_format()?;
        // The image knows which stored byte is red, and the view does not.
        let stored = residents.first().map_or(format, |i| i.format);
        let swapped = stored == HostFormat::Bgra8;
        let packed = matches!(first.components & 127, 0x0d | 0x0e);
        // Where an image of depths has the only channel of a packed word.
        let stencil = stored.is_depth()
            && (first.part_of_depth(read_mask)).is_some_and(|(_, stencil)| stencil);
        let single = match first.components & 127 {
            0x0d if stored.is_depth() => Some(2 + u32::from(stencil)),
            0x0e if stored.is_depth() => Some(3 - u32::from(stencil)),
            _ => single,
        };
        // Devices take the stencils of such an image as bytes.
        let stored = if stencil { HostFormat::R8 } else { stored };
        let mut swizzle = [HostSwizzle::Zero; 4];
        for (lane, out) in swizzle.iter_mut().enumerate() {
            let source = (first.components >> (19 + 3 * lane)) & 7;
            // The host's channels hold numbers, not the bits of integers. The
            // program makes integers of those in `integer_lanes`.
            let kind = |source: u32| first.components >> (1 + 3 * source) & 7;
            if packed && matches!(source, 2 | 3) && !matches!(kind(source), 2 | 4) {
                if read_mask >> lane & 1 != 0 {
                    return Err("texture-integer");
                }
                continue;
            }
            *out = match (source, single) {
                (0, _) => HostSwizzle::Zero,
                (7, _) => HostSwizzle::One,
                // Only views to fetch from have it.
                (6, _) => HostSwizzle::One,
                (s, Some(only)) if s == only => HostSwizzle::Red,
                // The other part is not in the image.
                (2 | 3, Some(_)) if packed && read_mask >> lane & 1 == 0 => HostSwizzle::Zero,
                (2, None) if swapped => HostSwizzle::Blue,
                (4, None) if swapped => HostSwizzle::Red,
                (2, None) => HostSwizzle::Red,
                (3, None) => HostSwizzle::Green,
                (4, None) => HostSwizzle::Blue,
                (5, None) => HostSwizzle::Alpha,
                _ => return Err("texture-swizzle"),
            };
        }
        let count = |image: &Image| only.map_or_else(|| image.levels().count(), |_| 1);
        let levels = count(first);
        let sampler =
            match first.sampler {
                // Only fetched, which no sampler state affects.
                None => HostSampler {
                    wrap: [HostWrap::Clamp; 3],
                    linear: false,
                    linear_mips: false,
                    lod: [0., 0.],
                    reduction: 0,
                },
                Some(s) => {
                    if levels > 1 && first.bias != 0. {
                        return Err("texture-lod-bias");
                    }
                    // This border is given after the swizzle. Devices apply
                    // theirs before it, so every read channel has to match.
                    let kept = swizzle.iter().zip(first.border).enumerate().all(
                        |(lane, (from, value))| {
                            read_mask >> lane & 1 == 0
                                || value
                                    == match from {
                                        HostSwizzle::Zero => 0.,
                                        HostSwizzle::One => 1.,
                                        HostSwizzle::Red => first.border[0],
                                        HostSwizzle::Green => first.border[1],
                                        HostSwizzle::Blue => first.border[2],
                                        HostSwizzle::Alpha => first.border[3],
                                    }
                        },
                    );
                    let border = match first.border {
                        [0., 0., 0., 0.] if kept => Some(HostWrap::ZeroBorder),
                        [0., 0., 0., 1.] if kept => Some(HostWrap::BlackBorder),
                        [1., 1., 1., 1.] if kept => Some(HostWrap::WhiteBorder),
                        _ => None,
                    };
                    if border.is_none() && [s.wrap_s, s.wrap_t].contains(&3) {
                        crate::layered::note_text(format!("border-{:?}-{swizzle:?}", first.border));
                    }
                    let wrap = |mode| match mode {
                        0 => Ok(HostWrap::Repeat),
                        1 => Ok(HostWrap::Mirror),
                        2 => Ok(HostWrap::Clamp),
                        3 => border.ok_or("texture-border"),
                        // Without filtering that is the last texel.
                        4 if s.min_filter == 1 => Ok(HostWrap::Clamp),
                        _ => Err("texture-wrap"),
                    };
                    let last = (levels - 1) as f32;
                    HostSampler {
                        wrap: if cube.is_some() {
                            // Hosts always filter across the edges.
                            if s.min_filter == 2 && !s.across_faces() {
                                return Err("texture-cube-edges");
                            }
                            [HostWrap::Clamp; 3]
                        } else {
                            [
                                wrap(s.wrap_s)?,
                                wrap(s.wrap_t)?,
                                depth.map_or(Ok(HostWrap::Clamp), |_| wrap(s.wrap_r))?,
                            ]
                        },
                        linear: s.min_filter == 2,
                        linear_mips: s.mip_filter == 3,
                        lod: match s.mip_filter {
                            1 => [0., 0.],
                            _ => first.clamp.map(|v| v.min(last)),
                        },
                        reduction: first.reduction as u8,
                    }
                }
            };
        let mut texels = vec![];
        for layer in layers.iter().filter(|_| residents.is_empty()) {
            let layer = layer.level(only.unwrap_or(0)).ok_or("texture-level")?;
            if count(layer) != levels
                || (layer.width, layer.height, layer.components, layer.norm)
                    != (first.width, first.height, first.components, first.norm)
            {
                return Err("texture-layers");
            }
            for level in layer.levels().take(levels) {
                let data = level.data.get().ok_or("texture-level")?;
                if data.len() != level.width * level.height * depth.unwrap_or(1) * level.bytes {
                    return Err("texture-size");
                }
                texels.push(
                    if single.is_some() || packed || first.norm.is_some() && !first.is_whole_byte()
                    {
                        as_floats(data, first.components, first.norm)
                    } else {
                        data.clone()
                    },
                );
            }
        }
        Ok(HostTexture {
            format: stored,
            size: first.size(),
            kind,
            layers: depth.unwrap_or(layers.len()) as u32,
            levels: levels as u32,
            texels,
            images: residents,
            swizzle,
            sampler,
        })
    }
    pub fn materialize(&self, launch: &LaunchImages, read: &Read<'_>) -> Result<(), &'static str> {
        if self.null {
            return Ok(());
        }
        if self.data.get().is_some() {
            return Ok(());
        }
        let (address, n, layout) = self.storage.ok_or("missing-level")?;
        let max_level = (64 * 1024 * 1024)
            * self
                .cube
                .map_or(1, |_| 6)
                .max(if self.volume.is_some() { 4 } else { 1 });
        if n > max_level {
            return Err("single-level-budget");
        }
        let (row, _) = stored_extent(self.width, self.height, self.bytes, self.block);
        let stride = match layout {
            StorageLayout::Pitch { pitch } => pitch,
            StorageLayout::BlockLinear { height_log2 } => usize::from(height_log2) + 1,
        };
        // Keep volume keys apart from 2D views of the same storage.
        let stride = match self.volume {
            Some((depth, log2)) => stride | (usize::from(log2) + 1) << 8 | depth << 16,
            // Decoded blocks also depend on the format and the cropped width.
            None if self.block != 0 => {
                stride | self.width << 24 | ((self.components & 127) as usize) << 48
            }
            None => stride,
        };
        // Faces are a whole number of sectors apart.
        let row = row | self.cube.unwrap_or(0) << 20;
        let key = (address, row, self.height, stride);
        let cached = launch.levels.borrow().get(&key).cloned();
        let (used, data) = if let Some(pair) = cached {
            if crate::layered::trial() {
                crate::layered::note("shared-level");
            }
            pair
        } else {
            let used = Usage::default();
            let bytes = |known| {
                let stamp = Stamp::new(std::cell::Cell::new(known));
                let bytes = read(address, n, Snapshot::Level(used.clone(), stamp.clone()))?;
                let same = bytes.is_empty() && known != 0 && stamp.get() == known;
                Ok((!same).then(|| (bytes, stamp.get())))
            };
            let data = decoded(key, bytes, |bytes| self.decode_level(bytes, layout))?;
            launch
                .levels
                .borrow_mut()
                .insert(key, (used.clone(), std::sync::Arc::clone(&data)));
            (used, data)
        };
        self.used.set(used).map_err(|_| "usage-initialized")?;
        self.data.set(data).map_err(|_| "level-initialized")
    }
    /// Linear texels of one stored level, with the faces of a cube in order.
    fn decode_level(&self, bytes: &[u8], layout: StorageLayout) -> Result<Vec<u8>, &'static str> {
        let Some(stride) = self.cube else {
            return self.decode_face(bytes, layout);
        };
        let one = bytes.len().checked_sub(5 * stride).ok_or("tic-unpack")?;
        let mut out = vec![];
        for face in 0..6 {
            out.extend(self.decode_face(&bytes[face * stride..][..one], layout)?);
        }
        Ok(out)
    }
    fn decode_face(&self, bytes: &[u8], layout: StorageLayout) -> Result<Vec<u8>, &'static str> {
        let (row, rows) = stored_extent(self.width, self.height, self.bytes, self.block);
        Ok(match (self.volume, layout) {
            (None, _) if self.block != 0 => {
                let blocks = unpack_2d(bytes, row, rows, layout).map_err(|_| "tic-unpack")?;
                let half = |signed| move |b: &[u8], w, h| decode_bc6h_rgba16f(b, w, h, signed);
                let decode: &dyn Fn(&[u8], u32, u32) -> _ = match self.components & 127 {
                    0x10 => &half(true),
                    0x11 => &half(false),
                    0x24 => &decode_bc1_rgba8,
                    0x26 => &decode_bc3_rgba8,
                    0x17 => &decode_bc7_rgba8,
                    0x27 => &decode_bc4_rgba8,
                    0x28 => &decode_bc5_rgba8,
                    _ => return Err("tic-bc"),
                };
                decode(&blocks, self.width as u32, self.height as u32)
                    .map_err(|_| "tic-bc-decode")?
            }
            (None, _) => unpack_2d(bytes, row, self.height, layout).map_err(|_| "tic-unpack")?,
            (Some((depth, log2)), StorageLayout::BlockLinear { height_log2 }) => {
                unpack_volume(bytes, [row, self.height, depth], [height_log2, log2])
                    .ok_or("tic-unpack")?
            }
            _ => return Err("volume-layout"),
        })
    }
    /// Neither one nor several flat images.
    fn is_solid(&self) -> bool {
        self.volume.is_some() || self.cube.is_some()
    }
    /// Whether texels can be read without loading anything.
    pub fn is_loaded(&self) -> bool {
        self.null || self.data.get().is_some()
    }
    pub fn address(&self) -> Option<u64> {
        self.storage.map(|s| s.0)
    }
    /// For statistics: what kind of view it is, and not of what.
    pub fn describe(&self) -> String {
        format!(
            "as-{:02x}-{:o}-{}x{}-levels-{}{}",
            self.components & 127,
            // Kinds of the components, and where the channels come from.
            self.components >> 7 & 0xff_ffff,
            self.width,
            self.height,
            self.mips.len() + 1,
            if self.is_solid() { "-solid" } else { "" }
        )
    }
    /// For statistics: whether the texels are where the surface has them.
    pub fn differs(&self, surface: &crate::ColorClear) -> String {
        let (own, target) = (self.as_target(), surface.fragment_target());
        match (own, target) {
            _ if own == target => "-same-place".into(),
            (Some(own), Some(target)) => format!(
                "-stride-{}-{}-height-{:?}-{:?}",
                own.stride, target.stride, own.block_height_log2, target.block_height_log2
            ),
            _ => format!("-slice-{}-of-blocks-{}", surface.slice, surface.block_depth),
        }
    }
    pub fn levels(&self) -> impl Iterator<Item = &Self> {
        std::iter::once(self).chain(&self.mips)
    }
    /// The one level that all of these reads take, if it is exactly one.
    pub fn only_level(&self, reads: &[emulator_shader::reach::Level]) -> Option<u32> {
        use emulator_shader::reach::Level;
        let last = self.mips.len() as u32;
        let level = |read: &Level| match *read {
            Level::Fetched(level) => Some(level),
            Level::Sampled(lod) => {
                if self.bias != 0. || !lod.is_finite() {
                    return None;
                }
                let [low, high] = match self.sampler?.mip_filter {
                    1 => [0.; 2],
                    _ => self.clamp.map(|v| v.min(last as f32)),
                };
                let lod = lod.max(low).min(high);
                (lod.fract() == 0.).then_some(lod as u32)
            }
        };
        let first = level(reads.first()?)?;
        let same = reads.iter().all(|read| level(read) == Some(first));
        (same && first <= last).then_some(first)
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
        if self.null {
            return Some([0.; 4]);
        }
        self.across_levels(lod, |level| {
            prepare(level)?;
            level.sample(uv, offset)
        })
    }
    /// What `tap` finds at the one or two levels the sampler selects.
    fn across_levels(
        &self,
        lod: f32,
        tap: impl Fn(&Image) -> Option<[f32; 4]>,
    ) -> Option<[f32; 4]> {
        let s = self.sampler?;
        let l = detail(lod)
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
    fn as_target(&self) -> Option<FragmentTarget> {
        // A compressed level never shares texels with a color target.
        if self.block != 0 {
            return None;
        }
        let (address, _, layout) = self.storage?;
        let row = self.width * self.bytes;
        let (stride, block_height_log2) = match layout {
            StorageLayout::Pitch { pitch } => (pitch, None),
            StorageLayout::BlockLinear { height_log2 } => {
                (row.next_multiple_of(64), Some(height_log2 as u8))
            }
        };
        Some(FragmentTarget {
            address,
            stride,
            block_height_log2,
            bytes: self.bytes,
        })
    }
    /// Kind of view, for diagnostics.
    pub fn shape(&self) -> String {
        let kind = match (self.null, self.volume) {
            (true, _) => "null",
            (_, Some(_)) => "volume",
            _ if self.cube.is_some() => "cube",
            _ => "flat",
        };
        let sampler = if self.sampler.is_some() { "s" } else { "n" };
        format!("{kind}-{sampler}-levels-{}", self.levels().count())
    }
    pub fn size(&self) -> [u32; 2] {
        [self.width as u32, self.height as u32]
    }
    pub fn fetch(&self, xy: [i32; 2]) -> Option<[f32; 4]> {
        if self.is_solid() {
            return None;
        }
        self.texel(xy, 0)
    }
    /// Sample a 3D view, which has one level, so no level selection applies.
    pub fn sample_volume(&self, uvw: [f32; 3]) -> Option<[f32; 4]> {
        let (depth, _) = self.volume?;
        let s = self.sampler?;
        let linear = s.min_filter == 2;
        let size = [self.width, self.height, depth];
        let wrap = [s.wrap_s, s.wrap_t, s.wrap_r];
        let mut taps = [[0; 2]; 3];
        let mut frac = [0.; 3];
        for i in 0..3 {
            let half = if linear { 0.5 } else { 0. };
            let coord = position(
                uvw[i] * size[i] as f32 - half,
                size[i] as i32,
                wrap[i],
                linear,
            );
            let base = coord.floor();
            frac[i] = coord - base;
            for k in 0..2 {
                taps[i][k] = address(wrap[i], base as i32 + k as i32, size[i] as i32)?;
            }
            if i == 2 && crate::layered::trial() {
                note_volume_slice(coord, wrap[2]);
            }
        }
        let tap = |x: usize, y: usize, z: usize| {
            let at = [taps[0][x], taps[1][y], taps[2][z]];
            if at.iter().zip(size).any(|(&v, n)| v as usize >= n) {
                Some(self.border)
            } else {
                self.texel([at[0], at[1]], at[2] as usize)
            }
        };
        if !linear {
            return tap(0, 0, 0);
        }
        let plane = |z| {
            let top = self.mix(tap(0, 0, z)?, tap(1, 0, z)?, frac[0]);
            let bottom = self.mix(tap(0, 1, z)?, tap(1, 1, z)?, frac[0]);
            Some(self.mix(top, bottom, frac[1]))
        };
        Some(self.mix(plane(0)?, plane(1)?, frac[2]))
    }
    /// Sample a cube in some direction.
    pub fn sample_cube(
        &self,
        direction: [f32; 3],
        lod: f32,
        prepare: &dyn Fn(&Image) -> Option<()>,
    ) -> Option<[f32; 4]> {
        self.cube?;
        if self.null {
            return Some([0.; 4]);
        }
        self.across_levels(lod, |level| {
            prepare(level)?;
            level.sample_faces(direction)
        })
    }
    /// Sample this level of a cube.
    fn sample_faces(&self, direction: [f32; 3]) -> Option<[f32; 4]> {
        let s = self.sampler?;
        let (face, at, longest) = cube_face(direction);
        // Nowhere in particular is not a direction.
        if longest == 0. || !direction.iter().all(|v| v.is_finite()) {
            return None;
        }
        let size = self.width as i32;
        let linear = s.min_filter == 2;
        let position = at.map(|v| (0.5 * (v / longest) + 0.5) * size as f32);
        if !linear {
            let [x, y] = position.map(|v| (v.floor() as i32).min(size - 1));
            return self.texel([x, y], face);
        }
        let base = position.map(|v| (v - 0.5).floor());
        let [u, v] = [0, 1].map(|i| position[i] - 0.5 - base[i]);
        let [x, y] = base.map(|v| v as i32);
        let inside = |v: i32| (0..size).contains(&v);
        // None if there is no such texel.
        let tap = |x: i32, y: i32| -> Option<Option<[f32; 4]>> {
            Some(Some(if inside(x) && inside(y) {
                self.texel([x, y], face)?
            } else if s.across_faces() {
                if !inside(x) && !inside(y) {
                    return Some(None);
                }
                let (face, at) = cube_neighbour(face, [x, y], size);
                self.texel(at, face)?
            } else {
                // Mode one is clamped whatever the sampler's own modes are.
                let clamped = s.cube_filter == 1;
                let [s, t] = [s.wrap_s, s.wrap_t].map(|w| if clamped { 2 } else { w });
                let (x, y) = (address(s, x, size)?, address(t, y, size)?);
                if inside(x) && inside(y) {
                    self.texel([x, y], face)?
                } else {
                    self.border
                }
            }))
        };
        let mut taps = [
            tap(x, y)?,
            tap(x + 1, y)?,
            tap(x, y + 1)?,
            tap(x + 1, y + 1)?,
        ];
        // Three faces meet in a corner: the middle of their texels.
        if let Some(missing) = taps.iter().position(Option::is_none) {
            let mut sum = [0.; 4];
            for t in taps.iter().flatten() {
                for (sum, v) in sum.iter_mut().zip(t) {
                    *sum += v / 3.;
                }
            }
            if self.reduction != 0 {
                return None;
            }
            taps[missing] = Some(sum);
        }
        let [a, b, c, d] = taps;
        Some(self.mix(self.mix(a?, b?, u), self.mix(c?, d?, u), v))
    }
    /// [`Self::sample_cube`] for every lane in `mask`.
    pub fn sample_cube_lanes(
        &self,
        direction: [&Lanes; 3],
        lod: &Lanes,
        mask: Mask,
        prepare: &dyn Fn(&Image) -> Option<()>,
        select: &dyn Fn(usize),
    ) -> Option<[Lanes; 4]> {
        let out = scalar_lanes(mask, |i| {
            select(i);
            let direction = direction.map(|v| f32::from_bits(v[i]));
            self.sample_cube(direction, f32::from_bits(lod[i]), prepare)
        })?;
        Some(out.map(|v| v.map(f32::to_bits)))
    }
    fn texel(&self, [x, y]: [i32; 2], z: usize) -> Option<[f32; 4]> {
        if x as usize >= self.width || y as usize >= self.height {
            return None;
        }
        if let Some(used) = self.used.get() {
            // A volume never counts as the fragment's own destination.
            let level = self.as_target().filter(|_| !self.is_solid());
            used.record(level, [x, y]);
        }
        self.decode(((z * self.height + y as usize) * self.width + x as usize) * self.bytes)
    }
    /// The swizzled texel stored at one byte offset of the unpacked level.
    fn decode(&self, i: usize) -> Option<[f32; 4]> {
        let p = self.data.get()?.get(i..i + self.bytes)?;
        let word = || u32::from_le_bytes(p.try_into().unwrap());
        let mut pixel = [0f32; 4];
        if let Some(norm) = self.norm {
            let mut lanes = pixel.iter_mut();
            normals(p, wide(self.components), norm, |v| {
                if let Some(lane) = lanes.next() {
                    *lane = match norm {
                        Norm::Whole => f32::from_bits(v as u32),
                        _ => v,
                    };
                }
            });
            return Some(self.swizzle(pixel));
        }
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
            7 | 8 | 0x18 | 0x1d | 0x24 | 0x26 | 0x17 | 0x27 | 0x28 => {
                for (i, (out, &v)) in pixel.iter_mut().zip(p).enumerate() {
                    *out = if self.srgb && i < 3 {
                        linear_channel(v)
                    } else {
                        f32::from(v) / 255.
                    };
                }
            }
            0x03 | 0x0c | 0x1b | 0x10 | 0x11 => {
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
                // Integer fetches preserve register bits, whereas UNORM
                // channels yield floating-point values.
                let pair = packed_pair(word(), self.components);
                for (lane, (v, max)) in pair.into_iter().enumerate() {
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
    /// [`Self::sample_with`] for every lane in `mask`. `select` names the pixel
    /// of a lane, as [`FragmentScope::select`] does.
    pub fn sample_lanes(
        &self,
        uv: [&Lanes; 2],
        offset: Option<&Lanes>,
        lod: &Lanes,
        mask: Mask,
        prepare: &dyn Fn(&Image) -> Option<()>,
        select: &dyn Fn(usize),
    ) -> Option<[Lanes; 4]> {
        if self.null {
            return Some([[0; LANES]; 4]);
        }
        let s = self.sampler?;
        // Lanes that use the same level are sampled together.
        let levels = |mut left: Mask, level_of: &dyn Fn(usize) -> f32| {
            let mut out = [[0f32; LANES]; 4];
            while left != 0 {
                let first = level_of(left.trailing_zeros() as usize);
                let same = lanes(left)
                    .filter(|&i| level_of(i) == first)
                    .fold(0, |m, i| m | 1 << i);
                left &= !same;
                let level = self.level(first as u32)?;
                prepare(level)?;
                let part = level.filter_lanes(uv, offset, same, select)?;
                for (out, part) in out.iter_mut().zip(part) {
                    *out = choose(same, &part, out);
                }
            }
            Some(out)
        };
        let mut at = [0f32; LANES];
        for i in lanes(mask) {
            at[i] = detail(f32::from_bits(lod[i]))
                .clamp(self.clamp[0], self.clamp[1])
                .min(self.mips.len() as f32);
        }
        let out = match s.mip_filter {
            1 => levels(mask, &|_| 0.)?,
            2 => levels(mask, &|i| at[i].round())?,
            3 => {
                let a = levels(mask, &|i| at[i].floor())?;
                let part = at.map(f32::fract);
                let between = lanes(mask)
                    .filter(|&i| part[i] != 0.)
                    .fold(0, |m, i| m | 1 << i);
                if between == 0 {
                    a
                } else {
                    let b = levels(between, &|i| at[i].ceil())?;
                    self.mix_lanes(&a, &b, &part)
                }
            }
            _ => return None,
        };
        Some(out.map(|v| v.map(f32::to_bits)))
    }
    /// Implicit levels of detail of quads, before a program's own bias. The
    /// longer of the horizontal and the vertical step decides.
    pub fn quad_levels(&self, uv: [&Lanes; 2], mask: Mask) -> [f32; LANES] {
        let size = [self.width, self.height].map(|v| v as f32);
        let mut out = [0.; LANES];
        for quad in (0..LANES).step_by(4).filter(|q| mask >> q & 0xf != 0) {
            let at = |lane: usize| [0, 1].map(|i| f32::from_bits(uv[i][quad + lane]) * size[i]);
            let origin = at(0);
            let step = |lane| {
                let [x, y] = at(lane);
                (x - origin[0]).hypot(y - origin[1])
            };
            let (across, down) = (step(1), step(2));
            let finite = across.is_finite() && down.is_finite();
            if !finite {
                crate::layered::note("assumed-nonfinite-level");
            }
            // Without any step the level is as low as it can be. A step that
            // is not a number leaves the other one.
            let level = across.max(down).max(0.).log2().max(-1000.) + self.bias;
            out[quad..quad + 4].fill(level);
        }
        out
    }
    /// [`Self::fetch`] for every lane in `mask`.
    pub fn fetch_lanes(
        &self,
        xy: [&Lanes; 2],
        mask: Mask,
        select: &dyn Fn(usize),
    ) -> Option<[Lanes; 4]> {
        // A negative coordinate is a huge unsigned one.
        let inside =
            |i: usize| (xy[0][i] as usize) < self.width && (xy[1][i] as usize) < self.height;
        if self.is_solid() || !lanes(mask).all(inside) {
            return None;
        }
        self.record_lanes(
            &[xy[0].map(|v| v as i32)],
            &[xy[1].map(|v| v as i32)],
            mask,
            select,
        );
        let mut index = [0; LANES];
        for i in lanes(mask) {
            index[i] = xy[1][i] as usize * self.width + xy[0][i] as usize;
        }
        Some(
            self.decode_lanes(&index, mask)?
                .map(|v| v.map(f32::to_bits)),
        )
    }
    /// [`Self::sample`] for every lane in `mask`.
    pub fn filter_lanes(
        &self,
        uv: [&Lanes; 2],
        offset: Option<&Lanes>,
        mask: Mask,
        select: &dyn Fn(usize),
    ) -> Option<[[f32; LANES]; 4]> {
        if self.null {
            return Some([[0.; LANES]; 4]);
        }
        let s = self.sampler?;
        let linear = s.min_filter == 2;
        let deltas = offset.map_or([[0; LANES]; 2], |v| {
            let v = v.map(texel_offset);
            [v.map(|d| d[0]), v.map(|d| d[1])]
        });
        let wrap = [s.wrap_s, s.wrap_t];
        let axis = |i: usize| {
            let size = self.size()[i] as i32;
            taps(uv[i], &deltas[i], wrap[i], size, linear, mask)
        };
        let ((x, tx, inside), (y, ty, inside_y)) = (axis(0)?, axis(1)?);
        if self.is_solid() || !(inside && inside_y) {
            // Border texels and refusals are the scalar path's business.
            return scalar_lanes(mask, |i| {
                select(i);
                let delta = [deltas[0][i], deltas[1][i]];
                self.sample(uv.map(|v| f32::from_bits(v[i])), delta)
            });
        }
        let count = if linear { 2 } else { 1 };
        self.record_lanes(&x[..count], &y[..count], mask, select);
        let fetch = |i: usize, k: usize| {
            let mut index = [0; LANES];
            for l in 0..LANES {
                index[l] = y[k][l] as usize * self.width + x[i][l] as usize;
            }
            self.decode_lanes(&index, mask)
        };
        let a = fetch(0, 0)?;
        if !linear {
            return Some(a);
        }
        let top = self.mix_lanes(&a, &fetch(1, 0)?, &tx);
        let bottom = self.mix_lanes(&fetch(0, 1)?, &fetch(1, 1)?, &tx);
        Some(self.mix_lanes(&top, &bottom, &ty))
    }
    /// [`Self::sample_volume`] for every lane in `mask`.
    pub fn sample_volume_lanes(
        &self,
        uvw: [&Lanes; 3],
        mask: Mask,
        select: &dyn Fn(usize),
    ) -> Option<[Lanes; 4]> {
        let (depth, _) = self.volume?;
        let s = self.sampler?;
        let linear = s.min_filter == 2;
        let size = [self.width, self.height, depth];
        let wrap = [s.wrap_s, s.wrap_t, s.wrap_r];
        let axis = |i: usize| {
            let size = size[i] as i32;
            taps(uvw[i], &[0; LANES], wrap[i], size, linear, mask)
        };
        let axes = [axis(0)?, axis(1)?, axis(2)?];
        if !axes.iter().all(|a| a.2) {
            let out = scalar_lanes(mask, |i| {
                select(i);
                self.sample_volume(uvw.map(|v| f32::from_bits(v[i])))
            })?;
            return Some(out.map(|v| v.map(f32::to_bits)));
        }
        if crate::layered::trial() {
            for i in lanes(mask) {
                let half = if linear { 0.5 } else { 0. };
                note_volume_slice(f32::from_bits(uvw[2][i]) * depth as f32 - half, wrap[2]);
            }
        }
        let [(x, tx, _), (y, ty, _), (z, tz, _)] = &axes;
        // A volume is never the fragment's own destination, so one record
        // describes every tap.
        if let Some(used) = self.used.get() {
            select(mask.trailing_zeros() as usize);
            used.record(None, [0; 2]);
        }
        let fetch = |i: usize, j: usize, k: usize| {
            let mut index = [0; LANES];
            for l in 0..LANES {
                let row = z[k][l] as usize * self.height + y[j][l] as usize;
                index[l] = row * self.width + x[i][l] as usize;
            }
            self.decode_lanes(&index, mask)
        };
        let out = if linear {
            let plane = |k| {
                let top = self.mix_lanes(&fetch(0, 0, k)?, &fetch(1, 0, k)?, tx);
                let bottom = self.mix_lanes(&fetch(0, 1, k)?, &fetch(1, 1, k)?, tx);
                Some(self.mix_lanes(&top, &bottom, ty))
            };
            self.mix_lanes(&plane(0)?, &plane(1)?, tz)
        } else {
            fetch(0, 0, 0)?
        };
        Some(out.map(|v| v.map(f32::to_bits)))
    }
    /// Note the reads of every tap in `mask`, as [`Self::texel`] does.
    fn record_lanes(
        &self,
        x: &[[i32; LANES]],
        y: &[[i32; LANES]],
        mask: Mask,
        select: &dyn Fn(usize),
    ) {
        let Some(used) = self.used.get() else {
            return;
        };
        let level = self.as_target();
        select(mask.trailing_zeros() as usize);
        let own = matches!((FRAGMENT.get(), level), (Some((t, _)), Some(l)) if t == l);
        for i in lanes(mask) {
            select(i);
            for x in x {
                for y in y {
                    used.record(level, [x[i], y[i]]);
                }
            }
            if !own {
                // The kind of read does not depend on the coordinates.
                break;
            }
        }
    }
    /// Swizzled texels at in-range indices. Lanes outside `mask` have index
    /// zero and hold anything.
    fn decode_lanes(&self, index: &[usize; LANES], mask: Mask) -> Option<[[f32; LANES]; 4]> {
        let data = self.data.get()?;
        let mut raw = [[0f32; LANES]; 4];
        let words = |out: &mut Lanes| {
            for (out, &i) in out.iter_mut().zip(index) {
                let p = data.get(i * 4..i * 4 + 4)?;
                *out = u32::from_le_bytes(p.try_into().unwrap());
            }
            Some(())
        };
        match (self.components & 127, self.bytes) {
            _ if self.norm.is_some() => {
                return scalar_lanes(mask, |i| self.decode(index[i] * self.bytes));
            }
            (0x21, 4) => {
                let mut word = [0; LANES];
                words(&mut word)?;
                for i in 0..LANES {
                    raw[0][i] = expand(word[i], 6);
                    raw[1][i] = expand(word[i] >> 11, 6);
                    raw[2][i] = expand(word[i] >> 22, 5);
                }
            }
            (0x08 | 0x24 | 0x26 | 0x17, 4) => {
                let mut word = [0; LANES];
                words(&mut word)?;
                for (c, raw) in raw.iter_mut().enumerate() {
                    if self.srgb && c < 3 {
                        *raw = word.map(|w| linear_channel((w >> (8 * c)) as u8));
                    } else {
                        for i in 0..LANES {
                            raw[i] = (word[i] >> (8 * c) & 255) as f32 / 255.;
                        }
                    }
                }
            }
            // One or two UNORM8 channels, as in the planes of a video.
            (0x1d, 1) if !self.srgb => {
                for (raw, &i) in raw[0].iter_mut().zip(index) {
                    *raw = f32::from(*data.get(i)?) / 255.;
                }
            }
            (0x18, 2) if !self.srgb => {
                let [red, green, ..] = &mut raw;
                for ((red, green), &i) in red.iter_mut().zip(green).zip(index) {
                    let p = data.get(i * 2..i * 2 + 2)?;
                    *red = f32::from(p[0]) / 255.;
                    *green = f32::from(p[1]) / 255.;
                }
            }
            (0x1b, 2) => {
                for (raw, &i) in raw[0].iter_mut().zip(index) {
                    let p = data.get(i * 2..i * 2 + 2)?;
                    let bits = u32::from(u16::from_le_bytes([p[0], p[1]]));
                    *raw = f32::from_bits(expand(bits, 10).to_bits() | (bits & 0x8000) << 16);
                }
            }
            (0x0f | 0x2f, 4) => {
                let mut word = [0; LANES];
                words(&mut word)?;
                raw[0] = word.map(f32::from_bits);
            }
            (0x29, 4) => {
                let mut word = [0; LANES];
                words(&mut word)?;
                raw[1] = word.map(|w| (w >> 8) as f32 / 16777215.);
            }
            (0x03 | 0x10 | 0x11, 8) => {
                let mut half = [[0u32; LANES]; 4];
                for (l, &i) in index.iter().enumerate() {
                    let p: [u8; 8] = data.get(i * 8..i * 8 + 8)?.try_into().unwrap();
                    for c in 0..4 {
                        half[c][l] = u32::from(u16::from_le_bytes([p[2 * c], p[2 * c + 1]]));
                    }
                }
                for (raw, half) in raw.iter_mut().zip(&half) {
                    for i in 0..LANES {
                        let sign = (half[i] & 0x8000) << 16;
                        raw[i] = f32::from_bits(expand(half[i], 10).to_bits() | sign);
                    }
                }
            }
            _ => {
                return scalar_lanes(mask, |i| self.decode(index[i] * self.bytes));
            }
        }
        Some(std::array::from_fn(|i| {
            match (self.components >> (19 + i * 3)) & 7 {
                0 => [0.; LANES],
                6 => [f32::from_bits(1); LANES],
                7 => [1.; LANES],
                src => raw[src as usize - 2],
            }
        }))
    }
    #[inline]
    fn mix_lanes(
        &self,
        a: &[[f32; LANES]; 4],
        b: &[[f32; LANES]; 4],
        t: &[f32; LANES],
    ) -> [[f32; LANES]; 4] {
        let each = |f: fn(f32, f32, f32) -> f32| {
            let mut out = [[0.; LANES]; 4];
            for ((out, a), b) in out.iter_mut().zip(a).zip(b) {
                for i in 0..LANES {
                    let v = f(a[i], b[i], t[i]);
                    out[i] = if t[i] == 0. { a[i] } else { v };
                }
            }
            out
        };
        match self.reduction {
            1 => each(|a, b, _| a.min(b)),
            2 => each(|a, b, _| a.max(b)),
            _ => {
                let mut out = [[0.; LANES]; 4];
                for ((out, a), b) in out.iter_mut().zip(a).zip(b) {
                    for i in 0..LANES {
                        let v = a[i] * (1. - t[i]) + b[i] * t[i];
                        out[i] = if t[i] == 0. { a[i] } else { v };
                    }
                }
                out
            }
        }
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
    /// Addressed texel columns and rows around a coordinate, with weights.
    fn footprint(
        &self,
        uv: [f32; 2],
        delta: [i32; 2],
        linear: bool,
    ) -> Option<([[i32; 2]; 2], [f32; 2])> {
        let s = self.sampler?;
        let mut pairs = [[0; 2]; 2];
        let mut frac = [0.; 2];
        for i in 0..2 {
            let size = self.size()[i] as i32;
            let half = if linear { 0.5 } else { 0. };
            let coord = position(
                uv[i] * size as f32 - half,
                size,
                [s.wrap_s, s.wrap_t][i],
                linear,
            );
            let base = (coord.floor() as i32).checked_add(delta[i])?;
            frac[i] = coord - coord.floor();
            for k in 0..2 {
                let at = base.checked_add(k as i32)?;
                pairs[i][k] = address([s.wrap_s, s.wrap_t][i], at, size)?;
            }
        }
        Some((pairs, frac))
    }
    // Address each tap independently, including bilinear footprints
    // that straddle one or two borders. Integer TLDS never uses this.
    fn addressed(&self, x: i32, y: i32) -> Option<[f32; 4]> {
        if x as usize >= self.width || y as usize >= self.height {
            Some(self.border)
        } else {
            self.fetch([x, y])
        }
    }
    /// One component of the 2x2 footprint, whatever the filter mode. A gather
    /// reads the base level, so a sampler that excludes it is refused.
    pub fn gather(
        &self,
        uv: [f32; 2],
        component: u8,
        prepare: &dyn Fn(&Image) -> Option<()>,
    ) -> Option<[f32; 4]> {
        if self.null {
            return Some([0.; 4]);
        }
        if self.is_solid() || self.clamp[0] != 0. {
            return None;
        }
        let ([[x, x1], [y, y1]], _) = self.footprint(uv, [0; 2], true)?;
        prepare(self)?;
        let mut out = [0.; 4];
        for (v, (x, y)) in out.iter_mut().zip([(x, y1), (x1, y1), (x1, y), (x, y)]) {
            *v = self.addressed(x, y)?[usize::from(component)];
        }
        Some(out)
    }
    pub fn sample(&self, uv: [f32; 2], delta: [i32; 2]) -> Option<[f32; 4]> {
        if self.null {
            return Some([0.; 4]);
        }
        if self.is_solid() {
            return None;
        }
        let s = self.sampler?;
        let linear = s.min_filter == 2;
        let ([[x, x1], [y, y1]], frac) = self.footprint(uv, delta, linear)?;
        let tap = |x, y| self.addressed(x, y);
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
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::Ordering::Relaxed;
    #[test]
    fn compressed_views_decode_blocks_before_filtering() {
        // 6x5 texels: 2x2 blocks, cropped. Every block is one solid color.
        let bc1 = |c: u16| [c.to_le_bytes(), [0; 2], [0; 2], [0; 2]].concat();
        let solid = [0xf800u16, 0x07e0, 0x001f, 0xffff].map(bc1);
        let alpha = |a: u8, i: usize| [vec![a, a, 0, 0, 0, 0, 0, 0], solid[i].clone()].concat();
        let open = |format: u32, srgb: u32, depth: u32| {
            let words = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect::<Vec<_>>();
            let blocks: Vec<Vec<u8>> = match format {
                0x24 => solid.to_vec(),
                0x27 => (0..4).map(|i| vec![i * 51, 0, 0, 0, 0, 0, 0, 0]).collect(),
                // Mode 3 with both red endpoints at their largest value.
                0x10 | 0x11 => (0..4u32)
                    .map(|i| {
                        let red = if i == 1 { 0x3ffu128 } else { 0 };
                        (3 | red << 5 | red << 35).to_le_bytes().to_vec()
                    })
                    .collect(),
                _ => (0..4).map(|i| alpha(51, i)).collect(),
            };
            capture(
                [
                    [Some(0), Some(0x100), Some(0)],
                    [Some(0), Some(0x200), Some(0)],
                ],
                Some(0),
                0,
                true,
                &|addr, n, _| match addr {
                    0x100 => Ok(words([
                        format
                            | (0..4).fold(0, |w, i| {
                                // BC4 replicates red; the others map lanes directly.
                                let (src, kind) = match format {
                                    0x27 => (2, 2),
                                    0x10 | 0x11 => ([2, 3, 4, 7][i], 7),
                                    _ => (2 + i as u32, 2),
                                };
                                w | kind << (7 + 3 * i) | src << (19 + 3 * i)
                            }),
                        0x400,
                        3 << 21,
                        0,
                        7 << 29 | 1 << 23 | srgb << 22 | 5,
                        1 << 31 | depth << 16 | 4,
                        0,
                        0,
                    ])),
                    0x200 => Ok(words([
                        2 | 2 << 3 | 2 << 6,
                        1 | 1 << 4 | 1 << 6,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                    ])),
                    0x400 => {
                        // One GOB; row y of blocks starts at byte 16 * y, and
                        // the second 16-byte column sits 32 bytes further on.
                        assert_eq!(n, 512);
                        let mut raw = vec![0; n];
                        for (i, b) in blocks.iter().enumerate() {
                            let x = i % 2 * b.len();
                            let at = i / 2 * 16 + x / 16 * 32 + x % 16;
                            raw[at..at + b.len()].copy_from_slice(b);
                        }
                        Ok(raw)
                    }
                    _ => Err("unmapped"),
                },
            )
        };
        for (format, a) in [(0x24, 1.), (0x26, 0.2)] {
            let im = open(format, 0, 0).unwrap();
            assert_eq!(im.size(), [6, 5]);
            for (xy, rgb) in [
                ([0, 0], [1., 0., 0.]),
                ([3, 3], [1., 0., 0.]),
                ([4, 0], [0., 1., 0.]),
                ([3, 4], [0., 0., 1.]),
                ([5, 4], [1., 1., 1.]),
            ] {
                assert_eq!(im.fetch(xy), Some([rgb[0], rgb[1], rgb[2], a]), "{xy:?}");
            }
            assert_eq!(im.fetch([6, 0]), None);
            assert!(im.as_target().is_none());
            assert!(open(format, 1, 0).is_ok());
            assert!(open(format, 0, 1).is_err());
        }
        assert_eq!(open(0x25, 0, 0).err(), Some("tic-bc2"));
        let red = open(0x27, 0, 0).unwrap();
        for (xy, v) in [([3, 3], 0.), ([4, 0], 0.2), ([0, 4], 0.4), ([5, 4], 0.6)] {
            assert_eq!(red.fetch(xy), Some([v; 4]), "{xy:?}");
        }
        assert_eq!(open(0x27, 1, 0).err(), Some("tic-srgb-format"));
        // The largest unsigned value; as a signed one it is just below zero.
        let low = -93. / 16777216.;
        for (format, top) in [(0x11, 65504.), (0x10, low)] {
            let hdr = open(format, 0, 0).unwrap();
            for (xy, v) in [([3, 3], 0.), ([4, 0], top), ([0, 4], 0.)] {
                assert_eq!(hdr.fetch(xy), Some([v, 0., 0., 1.]), "{format:#x} {xy:?}");
                let at = [xy[1] as usize * 6 + xy[0] as usize; LANES];
                let lanes = hdr.decode_lanes(&at, !0).unwrap();
                assert_eq!(lanes.map(|c| c[5]), [v, 0., 0., 1.], "{format:#x} {xy:?}");
            }
        }
        // BC5 has no blue or alpha for this swizzle to select.
        assert_eq!(open(0x28, 0, 0).err(), Some("tic-swizzle"));
    }
    /// Levels of `2^(count - 1)` texels a side and less, filled with a fifth of
    /// their number and mixed linearly.
    pub(crate) fn levels(count: u32) -> Image {
        let level = |i: u32| {
            let side = 1usize << (count - 1 - i);
            Image {
                used: Default::default(),
                mips: vec![],
                clamp: [0., 15.],
                bias: 0.,
                reduction: 0,
                border: [0.; 4],
                data: std::sync::OnceLock::from(std::sync::Arc::from(vec![
                    51 * i as u8;
                    side * side
                ])),
                storage: None,
                width: side,
                height: side,
                volume: None,
                cube: None,
                layers: 1,
                components: 0x1d | 2 << 7 | 2 << 19 | 7 << 28,
                srgb: false,
                norm: None,
                bytes: 1,
                block: 0,
                sampler: Some(TscHeader {
                    wrap_s: 0,
                    wrap_t: 0,
                    wrap_r: 0,
                    min_filter: 2,
                    mag_filter: 2,
                    mip_filter: 3,
                    cube_filter: 0,
                }),
                null: false,
            }
        };
        let mips = (1..count).map(level).collect();
        Image { mips, ..level(0) }
    }
    pub(crate) fn fixture(filter: u32, layout: u32, mode: u32) -> Result<Image, &'static str> {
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
    /// Red, green and blue are the place, the last in steps of 85.
    pub(crate) fn volume(dim: u32, wrap: u32, mips: u32) -> Result<Image, &'static str> {
        // 20x9x3 RGBA8, two-GOB-high and two-slice-deep blocks. Bytes come
        // from the independent render-target addressing.
        let (w, h, d) = (20u32, 9u32, 3u32);
        let mut raw = vec![0u8; 128 * 16 * 4];
        for z in 0..d {
            for y in 0..h {
                for x in 0..w {
                    let runs =
                        crate::clear::tiled_runs([x * 4, y, x * 4 + 4, y + 1], 128, h, 2, 2, z)
                            .unwrap();
                    assert_eq!((runs.len(), runs[0].1), (1, 4));
                    let at = runs[0].0 as usize;
                    raw[at..at + 4].copy_from_slice(&[x as u8, y as u8, z as u8 * 85, 255]);
                }
            }
        }
        let bytes = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect();
        capture(
            [
                [Some(0), Some(0x100), Some(0)],
                [Some(0), Some(0x200), Some(0)],
            ],
            Some(0),
            0,
            true,
            &|addr, n, _| match addr {
                0x100 => Ok(bytes([
                    8 | (0o2222 << 7) | (0o5432 << 19),
                    0x400,
                    3 << 21,
                    (1 << 3) | (1 << 6),
                    (dim << 23) | (w - 1),
                    (1 << 31) | ((d - 1) << 16) | (h - 1),
                    0,
                    mips << 4,
                ])),
                0x200 => Ok(bytes([
                    2 | (2 << 3) | (wrap << 6),
                    2 | (2 << 4) | (1 << 6),
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ])),
                0x400 => {
                    assert_eq!(n, raw.len());
                    Ok(raw.clone())
                }
                _ => Err("unmapped"),
            },
        )
    }
    #[test]
    fn volumes_unpack_interleaved_slices_and_filter_the_third_axis() {
        let open = volume;
        let im = open(2, 2, 0).unwrap();
        let at = |im: &Image, x: f32, y: f32, z: f32| {
            im.sample_volume([(x + 0.5) / 20., (y + 0.5) / 9., (z + 0.5) / 3.])
                .unwrap()
                .map(|v| (v * 255.).round() as u32)
        };
        for (x, y, z) in [(0, 0, 0), (19, 8, 2), (17, 7, 1), (5, 8, 0), (15, 3, 2)] {
            assert_eq!(at(&im, x as f32, y as f32, z as f32), [x, y, z * 85, 255]);
        }
        assert_eq!(at(&im, 4., 4., 0.4)[2], 34);
        // Past the last slice: clamp repeats it, wrap returns to the first.
        assert_eq!(at(&im, 4., 4., 3.)[2], 170);
        assert_eq!(at(&open(2, 0, 0).unwrap(), 4., 4., 3.)[2], 0);
        // 2D operations must not read a volume, nor 3D ones a 2D view.
        assert!(im.sample([0.5, 0.5], [0, 0]).is_none());
        assert!(im.fetch([0, 0]).is_none());
        assert!(fixture(0x51, 3, 0)
            .unwrap()
            .sample_volume([0.; 3])
            .is_none());
        assert_eq!(open(2, 2, 1).err(), Some("volume-mips"));
        assert!(open(1, 2, 0).is_err());
    }
    /// Where the middle of a texel is, in halves of a texel from the middle of
    /// the cube, straight from the table in the Vulkan specification.
    fn on_cube(face: usize, [i, j]: [i32; 2], size: i32) -> [i32; 3] {
        let (s, t) = (2 * i + 1 - size, 2 * j + 1 - size);
        // Axes of the face, of S and of T, with their signs.
        let (major, along, down) = [
            ((0, 1), (2, -1), (1, -1)),
            ((0, -1), (2, 1), (1, -1)),
            ((1, 1), (0, 1), (2, 1)),
            ((1, -1), (0, 1), (2, -1)),
            ((2, 1), (0, 1), (1, -1)),
            ((2, -1), (0, -1), (1, -1)),
        ][face];
        let mut at = [0; 3];
        at[major.0] = major.1 * size;
        at[along.0] = along.1 * s;
        at[down.0] = down.1 * t;
        at
    }
    #[test]
    fn faces_of_a_cube_meet_at_their_edges() {
        for size in [1, 2, 5, 16] {
            for face in 0..6 {
                for (i, j) in (0..size).flat_map(|j| (0..size).map(move |i| (i, j))) {
                    let direction = on_cube(face, [i, j], size).map(|v| v as f32);
                    let (found, at, longest) = cube_face(direction);
                    let at = at.map(|v| ((v / longest * 0.5 + 0.5) * size as f32) as i32);
                    assert_eq!((found, at), (face, [i, j]));
                }
                for k in 0..size {
                    for (inside, outside) in [
                        ([0, k], [-1, k]),
                        ([size - 1, k], [size, k]),
                        ([k, 0], [k, -1]),
                        ([k, size - 1], [k, size]),
                    ] {
                        let (other, at) = cube_neighbour(face, outside, size);
                        assert_ne!(other, face);
                        assert!(at.iter().all(|v| (0..size).contains(v)));
                        // Both are half a texel from the edge they share.
                        let (a, b) = (on_cube(face, inside, size), on_cube(other, at, size));
                        let apart: i32 = (0..3).map(|n| (a[n] - b[n]).pow(2)).sum();
                        assert_eq!(apart, 2, "{face} {outside:?} of {size}");
                    }
                }
            }
        }
    }
    /// Faces of eight texels a side with four levels, each filled with one value.
    fn cube(
        filter: u32,
        mips: u32,
        edges: u32,
        change: &dyn Fn(&mut [u32; 8]),
    ) -> Result<Image, &'static str> {
        let mut tic = [
            0x1d | 2 << 7 | 2 << 19 | 7 << 28,
            0x400,
            3 << 21,
            3 << 28,
            7 << 29 | 3 << 23 | 7,
            1 << 31 | 7,
            0,
            3 << 4,
        ];
        change(&mut tic);
        let tsc = [
            0,
            filter | filter << 4 | mips << 6 | edges << 8,
            15 << 20,
            0,
            0,
            0,
            0,
            0,
        ];
        let bytes = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect();
        capture(
            [
                [Some(0), Some(0x100), Some(3)],
                [Some(0), Some(0x200), Some(4)],
            ],
            Some(0),
            0,
            true,
            &|addr, n, _| match addr {
                0x100 => Ok(bytes(tic)),
                0x200 => Ok(bytes(tsc)),
                0x400 | 0x600 | 0x800 | 0xa00 => {
                    // One GOB for each of the four levels of a face.
                    assert_eq!(n, 5 * 2048 + 512);
                    let face = |at: usize| match (at / 2048, at % 2048 / 512) {
                        (face, 0) => 51 * face,
                        (face, level) => 10 * level + face,
                    };
                    let from = addr as usize - 0x400;
                    Ok((from..from + n).map(|at| face(at) as u8).collect())
                }
                _ => Err("unmapped"),
            },
        )
    }
    #[test]
    fn cubes_sample_faces_edges_and_corners() {
        let same = |_: &mut [u32; 8]| {};
        let red =
            |im: &Image, direction| im.sample_cube(direction, 0., &|_| Some(())).map(|v| v[0]);
        let near = |found: Option<f32>, expected: f32| {
            let found = found.unwrap();
            assert!((found - expected).abs() < 1e-6, "{found} {expected}");
        };
        let faces = [
            [2., 0.1, 0.2],
            [-3., 0.1, 0.2],
            [0.1, 0.5, 0.2],
            [0.1, -0.5, 0.2],
            [0.1, 0.2, 9.],
            [0.1, 0.2, -9.],
        ];
        for (filter, edges) in [(1, 0), (1, 3), (2, 0), (2, 1), (2, 2), (2, 3)] {
            let im = cube(filter, 1, edges, &same).unwrap();
            for (face, direction) in faces.into_iter().enumerate() {
                near(red(&im, direction), face as f32 / 5.);
            }
            for bad in [[0.; 3], [f32::NAN, 1., 0.], [1., f32::INFINITY, 0.]] {
                assert_eq!(red(&im, bad), None);
            }
            // Between the first face and the third, just on the first.
            let edge = red(&im, [1., 0.999_999_9, 0.]);
            let corner = red(&im, [1., 0.999_999_9, 0.999_999_9]);
            if filter == 2 && edges >= 2 {
                near(edge, 0.2);
                // All of zero, two and four fifths count the same.
                near(corner, 0.4);
            } else {
                near(edge, 0.);
                near(corner, 0.);
            }
            // It is no image of two dimensions, and that is no cube.
            assert_eq!(im.sample_lod([0.5; 2], [0; 2], 0.), None);
            assert_eq!(im.sample_volume([0.5; 3]), None);
            assert_eq!(im.fetch([0, 0]), None);
        }
        assert_eq!(
            fixture(0x12, 2, 0)
                .ok()
                .and_then(|im| im.sample_cube([1.; 3], 0., &|_| Some(()))),
            None
        );
        for change in [
            (&|tic: &mut [u32; 8]| tic[5] ^= 1) as &dyn Fn(&mut [u32; 8]),
            &|tic| tic[5] |= 1 << 16,
            &|tic| tic[2] = 2 << 21,
        ] {
            assert_eq!(cube(2, 1, 3, change).err(), Some("cube-layout"));
        }
    }
    #[test]
    fn cubes_sample_the_level_a_program_names() {
        let at = |im: &Image, lod| {
            im.sample_cube([0., 0., -9.], lod, &|_| Some(()))
                .map(|v| v[0])
        };
        for (mips, lod, expected) in [
            (1, 3., 255.),
            (2, 0.4, 255.),
            (2, 0.6, 15.),
            (2, 2.2, 25.),
            (3, 1.5, 20.),
            (3, 3., 35.),
            (3, 9., 35.),
            (3, -1., 255.),
        ] {
            let im = cube(2, mips, 3, &|_| ()).unwrap();
            let found = at(&im, lod).unwrap() * 255.;
            assert!(
                (found - expected).abs() < 1e-3,
                "{mips} {lod}: {found} {expected}"
            );
            assert_eq!(at(&im, f32::NAN), at(&im, 0.));
            assert_eq!(at(&im, f32::INFINITY), at(&im, 99.));
        }
        // From the second level on, which is then level zero.
        let im = cube(1, 2, 3, &|tic| tic[7] |= 1).unwrap();
        assert!((at(&im, 1.).unwrap() * 255. - 25.).abs() < 1e-3);
    }
    #[test]
    fn sixteen_lanes_sample_exactly_like_one() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed >> 20) as u32
        };
        let same = |a: Option<[f32; 4]>, b: Option<[Lanes; 4]>, i: usize| {
            let (a, b) = (a.unwrap(), b.unwrap());
            for (a, b) in a.iter().zip(b) {
                let b = f32::from_bits(b[i]);
                assert!(a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan()));
            }
        };
        let (mut sampled, mut refused) = (0, 0);
        let mut fetched = 0;
        for round in 0..6000 {
            let (format, bytes) = [
                (0x21, 4),
                (0x08, 4),
                (0x29, 4),
                (0x03, 8),
                (0x0f, 4),
                (0x1b, 2),
                (0x1d, 1),
                (0x2a, 4),
                (0x18, 2),
            ][round % 9];
            let volume = next() % 4 == 0;
            let (w, h) = (1 + next() as usize % 9, 1 + next() as usize % 9);
            let depth = if volume { 1 + next() as usize % 4 } else { 1 };
            // Only channels that the format has.
            let channels = [3, 4, 4, 4, 1, 1, 1, 1, 2][round % 9];
            let swizzle = (0..4).fold(0, |s, i| {
                let v = [0, 6, 7, 2 + next() % channels, 2 + next() % channels];
                s | v[next() as usize % 5] << (19 + 3 * i)
            });
            let wraps = [0, 1, 2, 4, 3, 5, 6, 7];
            let mut wrap = || wraps[next() as usize % if round % 10 == 0 { 8 } else { 7 }];
            let sampler = TscHeader {
                wrap_s: wrap(),
                wrap_t: wrap(),
                wrap_r: wrap(),
                min_filter: 1 + next() % 2,
                mag_filter: 1,
                mip_filter: 1 + next() % 3,
                cube_filter: 0,
            };
            let mut level = |w: usize, h: usize| {
                let data: Vec<u8> = (0..w * h * depth * bytes).map(|_| next() as u8).collect();
                Image {
                    border: [0.25, 0.5, 0.75, 1.],
                    data: std::sync::Arc::<[u8]>::from(data).into(),
                    used: Usage::default().into(),
                    storage: Some((4096, 0, StorageLayout::Pitch { pitch: w * bytes })),
                    width: w,
                    height: h,
                    volume: volume.then_some((depth, 0)),
                    components: format | swizzle,
                    srgb: format == 8 && round % 16 > 8,
                    norm: (wide(format) && round % 20 > 9).then_some(if round % 40 > 19 {
                        Norm::Signed
                    } else {
                        Norm::Unsigned
                    }),
                    bytes,
                    sampler: Some(sampler),
                    null: false,
                    ..Image::null_sample()
                }
            };
            let mut image = level(w, h);
            if round % 100 == 1 {
                image = Image::null_sample();
            } else if !volume && round % 3 == 0 {
                image.mips = vec![level(w.div_ceil(2), h.div_ceil(2)), level(1, 1)];
            }
            image.clamp = [0., 2.];
            image.reduction = next() % 3;
            let mut lane = |range: f32| -> Lanes {
                std::array::from_fn(|_| {
                    let v = next() as f32 / u32::MAX as f32 * range - range / 4.;
                    // Texel centres and edges, where weights become zero.
                    (if next() % 4 == 0 {
                        (v * 4.).round() / 4.
                    } else {
                        v
                    })
                    .to_bits()
                })
            };
            let (mut u, v, z, mut lod) = (lane(2.), lane(2.), lane(2.), lane(3.));
            let packed = std::array::from_fn(|_| next());
            let offset = (round % 5 == 0).then_some(&packed);
            let mask = if next() % 2 == 0 {
                Mask::MAX
            } else {
                (next() as Mask).max(1)
            };
            if round % 25 == 0 {
                let far = [f32::NAN, f32::INFINITY, -1e30, 3e7, -f32::INFINITY];
                let at = mask.trailing_zeros() as usize;
                u[at] = far[next() as usize % 5].to_bits();
                lod[at] = far[next() as usize % 5].to_bits();
            }
            // One pixel per lane; a third of the images are the target itself.
            let own = image.as_target().map(|mut t| {
                t.address += round as u64 % 3 * 64;
                t
            });
            let select = |i: usize| FragmentScope::select(own, [i as u32 % 4, i as u32 / 4]);
            let kinds = |image: &Image| {
                let read = |l: &Image| l.used.get().map(|u| u.0.swap(0, Relaxed));
                let all = image.levels().map(read);
                all.collect::<Vec<_>>()
            };
            let f = |v: &Lanes, i: usize| f32::from_bits(v[i]);
            let ready = |_: &Image| Some(());
            // Integer fetches: inside the image, except in some rounds.
            let beyond = u32::from(round % 10 == 0);
            let x: Lanes = packed.map(|v: u32| v % (w as u32 + beyond));
            let y: Lanes = packed.map(|v: u32| (v >> 16) % (h as u32 + beyond));
            let texels: Vec<_> = (0..LANES)
                .map(|i| {
                    let on = mask >> i & 1 != 0;
                    on.then(|| select(i))?;
                    image.fetch([x[i] as i32, y[i] as i32])
                })
                .collect();
            let reads = kinds(&image);
            let got = image.fetch_lanes([&x, &y], mask, &select);
            if lanes(mask).any(|i| texels[i].is_none()) {
                assert!(got.is_none());
                kinds(&image);
            } else {
                assert_eq!(kinds(&image), reads, "{round}");
                lanes(mask).for_each(|i| same(texels[i], got, i));
                fetched += 1;
            }
            let one = |i: usize| {
                select(i);
                if volume {
                    return image.sample_volume([f(&u, i), f(&v, i), f(&z, i)]);
                }
                let delta = offset.map_or([0; 2], |o| texel_offset(o[i]));
                image.sample_with([f(&u, i), f(&v, i)], delta, f(&lod, i), &ready)
            };
            let expected: Vec<_> = (0..LANES)
                .map(|i| if mask >> i & 1 != 0 { one(i) } else { None })
                .collect();
            let reads = kinds(&image);
            let got = if volume {
                image.sample_volume_lanes([&u, &v, &z], mask, &select)
            } else {
                image.sample_lanes([&u, &v], offset, &lod, mask, &ready, &select)
            };
            if lanes(mask).any(|i| expected[i].is_none()) {
                assert!(got.is_none());
                refused += 1;
                continue;
            }
            assert_eq!(kinds(&image), reads, "{round}");
            lanes(mask).for_each(|i| same(expected[i], got, i));
            sampled += 1;
        }
        FragmentScope::select(None, [0; 2]);
        assert!(sampled > 4000 && refused > 100, "{sampled} {refused}");
        assert!(fetched > 2000, "{fetched}");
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
            assert!(addressed(0x51, layout, 0, 4, 0).is_err());
            assert!(addressed(0x51, layout, 0, 7, 7).is_err());
            // Clamped to the image: at most half of a sample is border.
            for x in [-0.01, -3., -1e30] {
                assert_eq!(at(4, x, 0.25), at(2, x, 0.25));
                assert_eq!(at(4, 1. - x, 0.25), at(2, 1. - x, 0.25));
            }
            let linear = |mode, x| {
                let im = addressed(0x62, layout, 0, mode, 7).unwrap();
                im.sample([x, 0.25], [0; 2]).unwrap()[0]
            };
            for x in [-0.01, -3., f32::NEG_INFINITY] {
                assert_eq!(linear(4, x), linear(3, 0.));
                assert_eq!(linear(4, 1. - x), linear(3, 1.));
            }
            assert_eq!(linear(4, 0.4), linear(3, 0.4));
        }
    }

    #[test]
    fn far_positions_keep_their_side_and_their_place_in_a_pattern() {
        let far = [1e8, 3.3e7, 5e9, 1.7e20, f32::MAX, f32::INFINITY];
        for size in [1, 2, 3, 7, 1000, 16384] {
            for at in far.into_iter().flat_map(|v| [v, -v]) {
                let near = position(at, size, 0, false);
                assert!(near.abs() <= 16_777_216. && near.fract() == 0.);
                assert_eq!(near.is_sign_negative(), at.is_sign_negative());
                for mode in [2, 3, 5, 6] {
                    let texel = address(mode, near as i32, size).unwrap();
                    let edge = match (mode, at < 0.) {
                        (2, true) => 0,
                        (3, true) => i32::MIN,
                        (3 | 6, _) => i32::MAX,
                        _ => size - 1,
                    };
                    let outside = |v: i32| if v < 0 { i32::MIN } else { i32::MAX };
                    let texel = match (0..size).contains(&texel) {
                        true => texel,
                        false => outside(texel),
                    };
                    assert_eq!(texel, edge, "{mode} {size} {at}");
                }
                if at.abs() < 1e10 {
                    // Exact there: both patterns go on as before.
                    let place = (at as i64).rem_euclid(2 * i64::from(size));
                    let near = (near as i64).rem_euclid(2 * i64::from(size));
                    assert_eq!(near, place, "{size} {at}");
                }
            }
        }
        assert_eq!(position(f32::NAN, 8, 0, true), 0.);
        assert_eq!(position(-16_777_216., 8, 0, true), -16_777_216.);
        // Whole samples: the edge, the border, and always some texel.
        for layout in [2, 3] {
            let at = |mode, x| {
                let im = addressed(0x51, layout, 0, mode, 7).unwrap();
                im.sample([x, 0.25], [0; 2]).unwrap()[0]
            };
            for x in [1e9, 1e30, f32::INFINITY] {
                assert_eq!([at(2, -x), at(2, x)], [at(2, -1.), at(2, 2.)]);
                assert_eq!([at(3, -x), at(3, x)], [0.25; 2]);
                assert!([0., 1.].contains(&at(0, x)));
            }
        }
    }

    #[test]
    fn gathers_read_the_unfiltered_footprint_in_order() {
        for (filter, layout) in [(0x51, 2), (0x51, 3), (0x62, 2), (0x62, 3)] {
            let im = addressed(filter, layout, 0, 3, 7).unwrap();
            let at = |x, y, c| im.gather([x, y], c, &|_| Some(())).unwrap();
            // Red is set at (1, 0) and (0, 1); the border is a quarter.
            assert_eq!(at(0.5, 0.5, 0), [1., 0., 1., 0.]);
            assert_eq!(at(0., 0.5, 0), [0.25, 1., 0., 0.25]);
            assert_eq!(at(0.5, 0., 0), [0., 1., 0.25, 0.25]);
            assert_eq!(at(0.5, 0.5, 3), [1.; 4]);
            assert_eq!(at(f32::NAN, 0.5, 3), [1.; 4]);
            assert_eq!(at(f32::INFINITY, 0.5, 0), [0.25; 4]);
            assert!(im.gather([0.5; 2], 0, &|_| None).is_none());
        }
    }

    #[test]
    fn paired_primitives_share_read_flags_only_within_a_launch() {
        let launch = LaunchImages::default();
        assert!(launch.get((3, None), || Err("missing")).is_err());
        let a = launch.get((3, None), || fixture(0x51, 3, 0)).unwrap();
        assert!(!a.used.get().unwrap().any());
        let b = launch.get((3, None), || unreachable!()).unwrap();
        b.fetch([0, 0]).unwrap();
        assert!(a.used.get().unwrap().any());
        let next = LaunchImages::default();
        let c = next.get((3, None), || fixture(0x51, 3, 0)).unwrap();
        assert!(!c.used.get().unwrap().any());
    }
    #[test]
    fn a_device_reads_zeros_where_there_is_no_texture() {
        use crate::accel::{HostSwizzle, ImageKind};
        let image = std::sync::Arc::new(Image::null_sample());
        assert_eq!(image.integer_lanes(), 0);
        for kind in [ImageKind::Plain, ImageKind::Cube, ImageKind::Volume] {
            let view = Image::host(&[image.clone()], kind, vec![], 15, None).unwrap();
            assert_eq!((view.kind, view.size), (kind, [1, 1]));
            assert!(view.swizzle.iter().all(|s| *s == HostSwizzle::Zero));
        }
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
        volume: None,
        cube: None,
        layers: 1,
        bytes: 4,
        block: 0,
        srgb: false,
        norm: None,
        components: 0x21 | (2 << 19) | (3 << 22) | (4 << 25) | (7 << 28),
        storage: None,
        data: std::sync::OnceLock::from(std::sync::Arc::from(
            ((15u32 << 6) | (16 << 17) | (14 << 27))
                .to_le_bytes()
                .to_vec(),
        )),
        sampler: None,
        reduction: 0,
        border: [0.; 4],
        clamp: [0.; 2],
        bias: 0.,
        mips: vec![],
        null: false,
    };
    assert_eq!(image.fetch([0, 0]), Some([1., 2., 0.5, 1.]));
    let half = Image {
        components: 0xc | (2 << 19) | (3 << 22) | (7 << 28),
        data: std::sync::OnceLock::from(std::sync::Arc::from(vec![0, 0xbc, 0, 0x80])),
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
fn whole_numbers_keep_their_bits_and_take_no_filter() {
    use crate::accel::{HostFormat, ImageKind};
    // R8 and RG8, one or two of four channels and a one as an integer.
    for (format, second) in [(0x1du32, 0u32), (0x18, 3)] {
        let desc = format | 0b100_100_100_100 << 7 | 2 << 19 | second << 22 | 6 << 28;
        let image = pitch_fixture(desc, &[200, 3]).unwrap();
        let g = if second == 3 { 3 } else { 0 };
        let read = image.fetch([0, 0]).unwrap().map(f32::to_bits);
        assert_eq!(read, [200, g, 0, 1]);
        // Single bytes are fractions of 255, but the one is not.
        let lanes = if second == 3 {
            0b1011
        } else {
            0b1001 | 1 << 12
        };
        assert_eq!(image.integer_lanes(), lanes);
        let host = Image::host(&[image.into()], ImageKind::Plain, vec![], 15, None).unwrap();
        if second == 0 {
            assert_eq!(host.format, HostFormat::R8);
            assert_eq!(host.texels[0][0], 200);
            continue;
        }
        assert_eq!(host.format, HostFormat::Rg32f);
        let texel: Vec<_> = host.texels[0]
            .chunks_exact(4)
            .take(2)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(texel, [200., 3.]);
    }
    // All used channels have to agree, and signed ones are not known.
    let mixed = 0x18 | 4 << 7 | 2 << 10 | 2 << 19 | 3 << 22;
    assert_eq!(pitch_fixture(mixed, &[1, 2]).err(), Some("tic-type"));
    let signed = 0x1d | 3 << 7 | 2 << 19;
    assert_eq!(pitch_fixture(signed, &[1]).err(), Some("tic-type"));
    // Sampled: single texels only, at every edge but those with a border.
    let sampled = |tsc0: u32, tsc1: u32, border: u32| {
        let pools = [
            [Some(0), Some(0x100), Some(0)],
            [Some(0), Some(0x200), Some(0)],
        ];
        let words = |w: [u32; 8]| -> Vec<u8> { w.into_iter().flat_map(u32::to_le_bytes).collect() };
        let tic = [
            0x1d | 4 << 7 | 2 << 19 | 6 << 28,
            0x400,
            2 << 21,
            32,
            border << 29 | 1 << 23 | 1,
            1 << 31,
            0,
            0,
        ];
        let tsc = [tsc0, tsc1, 0, 0, 0, 0, 0, 0];
        capture(
            pools,
            Some(0),
            0,
            true,
            &|address, size, _| match (address, size) {
                (0x100, 32) => Ok(words(tic)),
                (0x200, 32) => Ok(words(tsc)),
                (0x400, 1024) => Ok((0..1024).map(|i| [7, 9][i % 2]).collect()),
                _ => Err("unexpected-read"),
            },
        )
    };
    let clamped = 2 | 2 << 3 | 2 << 6;
    let image = sampled(clamped, 1 | 1 << 4 | 1 << 6, 0).unwrap();
    for (x, expected) in [(0.2, 7), (0.8, 9), (3., 9)] {
        let read = image.sample([x, 0.5], [0, 0]).unwrap();
        assert_eq!(read.map(f32::to_bits), [expected, 0, 0, 1]);
    }
    for (wrap, filter, border) in [
        (clamped, 2 | 2 << 4 | 1 << 6, 0),
        (clamped, 1 | 1 << 4 | 1 << 6 | 1 << 10, 0),
        (3 | 3 << 3 | 3 << 6, 1 | 1 << 4 | 1 << 6, 7),
    ] {
        let refused = sampled(wrap, filter, border);
        assert_eq!(refused.err(), Some("tsc-integer"));
    }
}

#[test]
fn packed_channels_become_the_numbers_the_reference_reads() {
    use crate::accel::{HostFormat, HostSwizzle, ImageKind};
    for (format, word) in [(0x0d, 0xab654321u32), (0x0e, 0x654321ab)] {
        let host = |components: u32, mask| {
            let image = pitch_fixture(format | components, &word.to_le_bytes()).unwrap();
            let read = image.fetch([0, 0]).unwrap();
            let host = Image::host(&[image.into()], ImageKind::Plain, vec![], mask, None);
            host.map(|h| (read, h))
        };
        // Both normalized, swapped by the view.
        let (read, host_view) = host(2 << 7 | 2 << 10 | 3 << 19 | 2 << 22, 3).unwrap();
        assert_eq!(host_view.format, HostFormat::Rg32f);
        assert_eq!(
            host_view.swizzle[..2],
            [HostSwizzle::Green, HostSwizzle::Red]
        );
        let texel: Vec<_> = host_view.texels[0]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!([texel[1], texel[0]], read[..2]);
        // Integers are the same numbers, for the program to convert.
        let mixed = 2 << 7 | 4 << 10 | 2 << 19 | 3 << 22 | 6 << 25;
        let image = pitch_fixture(format | mixed, &word.to_le_bytes()).unwrap();
        assert_eq!(image.integer_lanes(), 0b0110);
        let (read, host_view) = host(mixed, 0b1111).unwrap();
        let texel: Vec<_> = host_view.texels[0]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(texel[0], read[0]);
        assert_eq!(texel[1] as u32, read[1].to_bits());
        assert_eq!(host_view.swizzle[2], HostSwizzle::One);
        assert_eq!(read[2].to_bits(), 1);
    }
}

#[test]
fn host_sampler_accepts_reduction_and_masked_border_swizzle() {
    use crate::accel::{HostWrap, ImageKind};
    let pools = [
        [Some(0), Some(0x100), Some(0)],
        [Some(0), Some(0x200), Some(0)],
    ];
    let words = |w: [u32; 8]| {
        w.into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<u8>>()
    };
    // R8_UNORM with [Red, Zero, Zero, One] swizzle, WhiteBorder [1,1,1,1], MIN reduction.
    let tic = words([
        0x1d | (2 << 7) | (2 << 19) | (7 << 28),
        0x400,
        2 << 21,
        32,
        (7 << 29) | (1 << 23),
        1 << 31,
        0,
        0,
    ]);
    let tsc = words([
        3 | (3 << 3) | (3 << 6),
        1 | (1 << 4) | (1 << 6) | (1 << 10),
        0,
        0,
        1.0f32.to_bits(),
        1.0f32.to_bits(),
        1.0f32.to_bits(),
        1.0f32.to_bits(),
    ]);
    let image = std::sync::Arc::new(
        capture(pools, Some(0), 0, true, &|addr, n, _| match (addr, n) {
            (0x100, 32) => Ok(tic.clone()),
            (0x200, 32) => Ok(tsc.clone()),
            (0x400, 1024) => Ok(vec![0x80; 1024]),
            _ => Err("unexpected-read"),
        })
        .unwrap(),
    );
    assert_eq!(
        Image::host(&[image.clone()], ImageKind::Plain, vec![], 0b1111, None).unwrap_err(),
        "texture-border"
    );
    let host = Image::host(&[image], ImageKind::Plain, vec![], 0b1001, None).unwrap();
    assert_eq!(host.sampler.reduction, 1);
    assert_eq!(
        host.sampler.wrap,
        [
            HostWrap::WhiteBorder,
            HostWrap::WhiteBorder,
            HostWrap::Clamp
        ]
    );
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
    // The same channels as integers for -1 to 1 or for 0 to 1.
    let wide = [0x7fffu16, 0x8000, 0xffff, 0x4000].map(u16::to_le_bytes);
    let wide = wide.as_flattened();
    let signed = [1., -1., -1. / 32767., 16384. / 32767.];
    let unsigned = [32767. / 65535., 32768. / 65535., 1., 16384. / 65535.];
    let bytes = [127u8, 128, 129, 64];
    let small = [1., -1., -1., 64. / 127.];
    for (format, n, kind, raw, all) in [
        (0x03, 4, 1, wide, signed),
        (0x0c, 2, 1, wide, signed),
        (0x1b, 1, 1, wide, signed),
        (0x03, 4, 2, wide, unsigned),
        (0x0c, 2, 2, wide, unsigned),
        (0x1b, 1, 2, wide, unsigned),
        (0x08, 4, 1, &bytes[..], small),
        (0x18, 2, 1, &bytes[..], small),
        (0x1d, 1, 1, &bytes[..], small),
    ] {
        let image = load(format, kind, n, raw).unwrap();
        let expected: [f32; 4] = std::array::from_fn(|i| match i < n as usize {
            true => all[i],
            false => 1.,
        });
        assert_eq!(image.fetch([0, 0]), Some(expected), "{format:x} {kind}");
        // A host gets the same numbers.
        let layers = [std::sync::Arc::new(image)];
        let host = Image::host(&layers, crate::accel::ImageKind::Plain, vec![], 15, None).unwrap();
        let floats: Vec<_> = host.texels[0]
            .chunks_exact(4)
            .map(|b| f32::from_le_bytes(b.try_into().unwrap()))
            .collect();
        assert_eq!(floats, all[..n as usize], "{format:x} {kind}");
        assert_eq!(host.format.bytes(), 4 * n as usize);
        // All channels in use have to agree.
        if n > 1 {
            let mut mixed = format | 7 << 28 | 7 << 25 | 3 << 22 | 2 << 19;
            mixed |= kind << 7 | 7 << 10;
            assert_eq!(pitch_fixture(mixed, raw).err(), Some("tic-type"));
        }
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
    assert!(std::sync::Arc::ptr_eq(
        a.data.get().unwrap(),
        b.data.get().unwrap()
    ));
    assert!(!a.used.get().unwrap().any());
    assert_eq!(b.fetch([0, 0]), Some([0., 1., 0., 0.]));
    assert!(a.used.get().unwrap().any());
    assert_eq!(a.fetch([0, 0]), Some([1., 0., 0., 0.]));
    assert!(!load(&launch, 2).used.get().unwrap().any());
    assert!(!load(&LaunchImages::default(), 0).used.get().unwrap().any());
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
    assert!(std::sync::Arc::ptr_eq(&second, &layer(1).unwrap()));
    assert!(matches!(layer(2), Err("array-layer")));
    let texel = second.fetch([0, 0]).unwrap();
    assert_eq!(texel.map(f32::to_bits), [0xa00, 0, 0, 1]);
    assert!(!first.used.get().unwrap().any());
    assert_eq!(first.fetch([0, 0]).unwrap()[0].to_bits(), 0x800);
    assert!(second.fetch([-1, 0]).is_none());
    assert_eq!(
        second.array_border([-1, 0]).unwrap().map(f32::to_bits),
        [0, 0, 0, 1]
    );
    assert!(second.array_border([0, 0]).is_none());
    assert!(second.fetch([-1, 0]).is_none());
}

#[test]
fn array_samples_need_a_matching_slice() {
    // 2x2 R8 slices of 512 bytes: slice zero is black, slice one is red.
    let open = |ty: u32, depth: u32, layer| {
        let read = move |address: u64, n: usize, _| {
            let words = match address {
                0x100 => [
                    0x1du32 | 2 << 7 | 2 << 19 | 7 << 28,
                    0x800,
                    3 << 21,
                    0,
                    7 << 29 | ty << 23 | 1,
                    1 << 31 | (depth - 1) << 16 | 1,
                    0,
                    0,
                ],
                0x200 => [2 | 2 << 3, 0x51, 0, 0, 0, 0, 0, 0],
                0x800 => return Ok(vec![0; n]),
                0xa00 => return Ok(vec![255; n]),
                _ => return Err("unexpected-read"),
            };
            Ok(words.into_iter().flat_map(u32::to_le_bytes).collect())
        };
        let launch = LaunchImages::default();
        let image = capture_view(
            &launch,
            [
                [Some(0), Some(0x100), Some(0)],
                [Some(0), Some(0x200), Some(0)],
            ],
            Some(0),
            0,
            true,
            Some(layer),
            &read,
        )?;
        let load = |level: &Image| level.materialize(&launch, &read).ok();
        let texel = image.sample_with([0.25, 0.25], [0, 0], 0., &load);
        Ok(texel.unwrap()[0])
    };
    assert_eq!(open(5, 2, 0), Ok(0.));
    assert_eq!(open(5, 2, 1), Ok(1.));
    assert_eq!(open(5, 2, 2), Err("array-layer"));
    // A float used as a layer number is far outside any array.
    assert_eq!(open(5, 2, 1f32.to_bits()), Err("array-layer"));
    // A plain 2D view only counts as an array of one inside a trial.
    assert_eq!(open(1, 1, 0), Err("array-dimension"));
    crate::layered::experimental_layered(|| {
        assert_eq!(open(1, 1, 0), Ok(0.));
        // Sampling clamps the layer to the only one.
        assert_eq!(open(1, 1, 1), Ok(0.));
        assert_eq!(open(2, 1, 0), Err("array-dimension"));
    });
}

#[test]
fn a_decoded_level_is_reused_only_for_identical_bytes() {
    let runs = std::cell::Cell::new(0);
    let get = |address, bytes: &[u8]| {
        decoded(
            (address, 4, 1, 1),
            |_| Ok(Some((bytes.to_vec(), 0))),
            |b| {
                runs.set(runs.get() + 1);
                Ok(b.iter().map(|v| v + 1).collect())
            },
        )
        .unwrap()
    };
    assert_eq!(*get(0, &[1, 2]), [2, 3]);
    assert_eq!(*get(0, &[1, 2]), [2, 3]);
    assert_eq!(runs.get(), 1);
    // Changed contents, then another address.
    assert_eq!(*get(0, &[1, 3]), [2, 4]);
    assert_eq!(*get(0, &[1, 2]), [2, 3]);
    assert_eq!(*get(9, &[1, 2]), [2, 3]);
    assert_eq!(runs.get(), 4);
    // The least recently used level leaves first.
    for address in 100..100 + Decoded::LEVELS as u64 - 1 {
        get(address, &[0]);
    }
    let before = runs.get();
    get(9, &[1, 2]);
    assert_eq!(runs.get(), before);
    get(0, &[1, 2]);
    assert_eq!(runs.get(), before + 1);
    assert!(decoded((0, 0, 0, 0), |_| Ok(Some((vec![], 0))), |_| Err("bad")).is_err());
    DECODED.with_borrow(|d| {
        assert!(d.levels.len() <= Decoded::LEVELS);
        let sizes = d.levels.values().map(|l| l.bytes.len() + l.data.len());
        assert_eq!(d.total, sizes.sum::<usize>());
    });
    // A reader is told what is known, and can confirm it without the bytes.
    let known = |stamp, reply: Option<(Vec<u8>, u64)>| {
        let read = |known| {
            assert_eq!(known, stamp);
            Ok(reply)
        };
        decoded((7, 4, 1, 1), read, |b| Ok(b.to_vec()))
    };
    assert_eq!(known(0, None), Err("level-stamp"));
    assert_eq!(*known(0, Some((vec![5], 3))).unwrap(), [5]);
    assert_eq!(*known(3, None).unwrap(), [5]);
    assert_eq!(*known(3, Some((vec![5], 4))).unwrap(), [5]);
    assert_eq!(*known(4, Some((vec![6], 5))).unwrap(), [6]);
    assert_eq!(*known(5, None).unwrap(), [6]);
}
