//! Whole draws handed to a host graphics device.
//!
//! The reference rasterizer validates every piece of state. While a draw is
//! being collected its triangles are gathered here instead of shaded: either
//! their corners, after it ran the vertex program and culled, or the input of
//! a translated vertex program ([`Stage`]). Either the device then produces the bytes
//! of the whole draw, or the draw is repeated on the reference path. A refusal
//! is therefore never visible to the guest.
use crate::{
    blend::Blend,
    clear::ColorClear,
    fragment_texture::Image,
    resident::{self, HostImage, View},
};
pub use emulator_shader::translate::ImageKind;
use emulator_shader::{
    cfg::Cfg,
    maxwell::{Instr, Listing},
    ranges,
    sph::Header,
    translate::{
        Form, Integers, Interface, TranslateError, Variation, VertexForm, VertexInterface,
        VertexSpecial, GLOBAL_BANK, MARK_WORDS, VERTEX_SPECIALS_BANK, WINDOW_BANK,
    },
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

/// Numbers for the corners of one draw, 64 MiB. Hidden triangles add none.
const MAX_VERTEX_NUMBERS: usize = 16 << 20;
const MAX_LAYERS: u32 = 4;
/// The vertices of fewer triangles take less time here than another pipeline.
pub(crate) const MIN_TRIANGLES: usize = if cfg!(test) { 1 } else { 2 };
/// The same for programs that load from memory. Which addresses they may read
/// has to be found for every draw, which takes longer than a few vertices.
pub(crate) const MIN_TRIANGLES_WITH_LOADS: usize = if cfg!(test) { 1 } else { 8 };
/// Uniform buffers of both stages, and attributes, that every device has.
const MAX_BANKS: usize = 16;
/// Of both programs of a draw.
const MAX_TEXTURES: usize = 32;
const MAX_ATTRIBUTES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostFormat {
    R8,
    Rg8,
    Rgba8,
    Rgba8Srgb,
    Bgra8,
    Rgb10a2,
    Rgb11f,
    R16f,
    Rg16f,
    Rgba16f,
    R32f,
    Rg32f,
    Rgba32f,
    /// Depth in the low 24 bits of a word and stencil in the others.
    Depth24Stencil8,
    /// Depth from zero to one.
    Depth32f,
}
impl HostFormat {
    pub fn is_depth(self) -> bool {
        matches!(self, Self::Depth24Stencil8 | Self::Depth32f)
    }
    pub fn bytes(self) -> usize {
        match self {
            Self::R8 => 1,
            Self::Rg8 | Self::R16f => 2,
            Self::Rgba16f | Self::Rg32f => 8,
            Self::Rgba32f => 16,
            _ => 4,
        }
    }
    pub(crate) fn target(format: u32) -> Option<Self> {
        Some(match format {
            // For integers a program writes fractions of 255.
            crate::R8_UNORM | crate::R8_UINT => Self::R8,
            crate::R16_FLOAT => Self::R16f,
            crate::RG16_FLOAT => Self::Rg16f,
            crate::RGBA16_FLOAT => Self::Rgba16f,
            crate::R32_FLOAT => Self::R32f,
            crate::RG32_FLOAT => Self::Rg32f,
            crate::RG8_UNORM => Self::Rg8,
            crate::RGB11_FLOAT => Self::Rgb11f,
            crate::RGBA8_UNORM => Self::Rgba8,
            crate::RGBA8_SRGB => Self::Rgba8Srgb,
            crate::BGRA8_UNORM => Self::Bgra8,
            crate::RGB10A2_UNORM => Self::Rgb10a2,
            crate::RGBA32_FLOAT => Self::Rgba32f,
            crate::depth::ZF32 => Self::Depth32f,
            crate::depth::Z24S8 | crate::depth::S8Z24 => Self::Depth24Stencil8,
            _ => return None,
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostFactor {
    Zero,
    One,
    SourceAlpha,
    InverseSourceAlpha,
    Source,
    InverseSource,
    TargetAlpha,
    InverseTargetAlpha,
    Target,
    InverseTarget,
}
/// How a draw changes one target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostBlend {
    /// For the colour of the source and of the target, then for their alpha.
    pub factors: [HostFactor; 4],
    /// Channels that keep their value, one bit each from red to alpha.
    pub kept: u8,
}
impl HostBlend {
    /// All of it as a word that is never zero.
    pub fn pack(self) -> u32 {
        let bits = self.factors.into_iter().zip([0, 4, 8, 12]);
        let kept = u32::from(self.kept & 15) << 17;
        bits.fold(0x10000 | kept, |word, (f, at)| word | (f as u32) << at)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostSwizzle {
    Zero,
    One,
    Red,
    Green,
    Blue,
    Alpha,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostWrap {
    Repeat,
    Mirror,
    Clamp,
    /// Beyond the edge every channel reads zero.
    ZeroBorder,
    /// The same, but the last one reads one.
    BlackBorder,
    /// All of them read one.
    WhiteBorder,
}
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HostSampler {
    /// The last one matters only for volumes.
    pub wrap: [HostWrap; 3],
    pub linear: bool,
    pub linear_mips: bool,
    pub lod: [f32; 2],
    /// 0 for weighted average, 1 for minimum, 2 for maximum.
    pub reduction: u8,
}
/// Tightly packed linear texels.
#[derive(Clone, Debug)]
pub struct HostTexture {
    pub format: HostFormat,
    pub size: [u32; 2],
    /// An array stays one whatever the number of layers. A volume has a single
    /// level.
    pub kind: ImageKind,
    /// Or slices of a volume, or the six faces of a cube.
    pub layers: u32,
    pub levels: u32,
    /// Every level of layer zero, then of the next one, or all slices of a
    /// volume at once. Equal pointers mean
    /// equal texels for as long as the receiver keeps them alive.
    pub texels: Vec<Arc<[u8]>>,
    /// The texels are the contents of these images instead, in the same order
    /// and all of this format. Of a larger one it is the upper left part.
    /// Empty if there are texels.
    pub images: Vec<Rc<HostImage>>,
    pub swizzle: [HostSwizzle; 4],
    pub sampler: HostSampler,
}
impl HostTexture {
    /// Something to bind where the program names a texture that it cannot
    /// read with the constants of the draw.
    pub(crate) fn unread(kind: ImageKind) -> Self {
        let layers = if kind == ImageKind::Cube { 6 } else { 1 };
        Self {
            format: HostFormat::Rgba8,
            size: [1, 1],
            kind,
            layers,
            levels: 1,
            // The faces of a cube come in one piece.
            texels: vec![vec![0u8; 4 * layers as usize].into()],
            images: vec![],
            swizzle: [HostSwizzle::Zero; 4],
            sampler: HostSampler {
                wrap: [HostWrap::Clamp; 3],
                linear: false,
                linear_mips: false,
                lod: [0., 0.],
                reduction: 0,
            },
        }
    }
}
/// A translated fragment program and the vertex program that feeds it.
#[derive(Debug)]
pub struct HostProgram {
    /// Never reused within the process.
    pub id: u64,
    /// Empty if the draw only has a depth attachment.
    pub fragment: Vec<u32>,
    /// Passes attribute 0 on as the position, and attribute n + 1 to the
    /// input location in `locations[n]`. All attributes have four floats.
    /// Or a translated program, which takes a [`HostGeometry`].
    pub vertex: Vec<u32>,
    pub locations: Vec<u8>,
    pub(crate) interface: Interface,
    /// The guest's program, to tell which textures a draw can read.
    code: Option<Box<(Listing, Cfg, Header)>>,
    form: Form,
    /// The program this one is a variant of, or itself.
    base: u64,
    /// For textures that need other code.
    variants: RefCell<Vec<Variant>>,
    /// Word that a pixel sets if it reads a marked texture.
    mark: u32,
    /// Some pixel did, so textures of this program and its variants are not
    /// marked again.
    unresolved: Rc<Cell<bool>>,
    /// Words that the levels of its textures depend on.
    level_reads: std::cell::OnceCell<BTreeSet<usize>>,
    /// Components read of every location.
    components: Vec<u8>,
    /// Pixels it covers can stay unchanged, also without blending.
    kills: bool,
    /// Draws so far, and whether one of them came out wrong.
    draws: Cell<u32>,
    rejected: Cell<bool>,
    /// What the guest's vertex program needs, if `vertex` is one.
    /// If its vertices load from addresses of their own.
    windows: Option<Box<Windows>>,
    stage: Option<Box<VertexInterface>>,
    /// This program behind translated vertex programs, by [`Stage::id`].
    pairs: RefCell<BTreeMap<u64, Result<Rc<HostProgram>, String>>>,
}
type Variant = (Variation, Result<Rc<HostProgram>, String>);
/// The depth attachment of a draw.
#[derive(Clone, Copy, Debug)]
pub struct HostDepth<'a> {
    /// At least as large as the draw.
    pub image: &'a HostImage,
    /// From 0 to 7: never, less, equal, less or equal, greater, not equal,
    /// greater or equal, always.
    pub function: u32,
    pub write: bool,
    /// Only with [`HostFormat::Depth24Stencil8`].
    pub stencil: Option<HostStencil>,
}
/// The stencil test of a draw, for triangles of either side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostStencil {
    /// For pixels that fail this test, that only fail the depth test, and that
    /// pass both. From 0 to 7: keep, zero, replace, increment and decrement
    /// with a limit, invert, increment and decrement without one.
    pub operations: [u32; 3],
    /// As for depths, with the reference value on the left. Both values are
    /// masked first.
    pub function: u32,
    pub reference: u32,
    pub compare_mask: u32,
    pub write_mask: u32,
}
#[derive(Debug)]
pub struct HostStorageTarget<'a> {
    /// One resident 2D image per array slice of the storage image.
    pub layers: &'a [&'a HostImage],
    pub size: [u32; 2],
}

/// Input of a translated vertex program.
#[derive(Clone, Copy, Debug)]
pub struct HostGeometry<'a> {
    /// All attributes of the first vertex, then of the next. Each has four
    /// words, which the program gives a type.
    pub words: &'a [u32],
    /// If none, every vertex still has room for one.
    pub attributes: u32,
    /// Three vertices a triangle.
    pub indices: &'a [u32],
    /// 1 leaves out triangles that show their front, 2 their back, 3 all.
    pub cull: u32,
    /// Corners in clockwise order as seen show the front.
    pub clockwise: bool,
    /// Depths outside of zero to one are drawn as the nearest of the two.
    /// Otherwise nothing is drawn there.
    pub clamp: bool,
    /// How many of the last textures of the draw the vertex program reads. The
    /// fragment program reads the others.
    pub textures: u32,
}

pub struct HostDraw<'a> {
    pub program: &'a HostProgram,
    /// Images for the colour outputs, which can have different formats.
    /// Region and `load` apply to all of them. Empty only with a depth
    /// attachment or storage images.
    pub targets: &'a [&'a HostImage],
    /// Storage image arrays written by fragment `SurfaceStore`/`SurfaceMax`.
    pub storage: &'a [HostStorageTarget<'a>],
    /// Of every colour image, and of the area that positions refer to.
    pub size: [u32; 2],
    /// Always keeps what the draw does not cover.
    pub depth: Option<HostDepth<'a>>,
    /// Left, top, right, bottom. No other pixel may change.
    pub region: [u32; 4],
    /// Pixels the draw may change, in the same order.
    pub scissor: [u32; 4],
    /// For each target the colour source and destination, then alpha. The
    /// operation is addition.
    pub blends: &'a [Option<HostBlend>],
    /// Position, then one vector for each location; three vertices a triangle.
    pub vertices: &'a [f32],
    /// What the vertex program reads instead, if it is a translated one.
    pub geometry: Option<HostGeometry<'a>>,
    /// Contents of every constant binding.
    pub banks: &'a [Vec<u8>],
    pub textures: &'a [HostTexture],
    /// The image keeps what the draw does not cover. Otherwise the draw is
    /// known to replace every pixel of the image.
    pub load: bool,
    /// Add the exact number of samples passed to the device's count.
    pub count: bool,
}
/// Executes everything in order. "device-error" means that the contents of
/// every image are lost; any other error that nothing has changed.
pub trait Accelerator {
    /// Replace a region with packed rows.
    fn upload(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        rows: &[u8],
    ) -> Result<(), &'static str>;
    /// Replace every pixel of a region with one, given as in packed rows. Of
    /// packed depths only the bits in `mask`: all, the depth or the stencil.
    fn fill(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        texel: &[u8],
        mask: u32,
    ) -> Result<(), &'static str>;
    /// Replace a region with that of another image of the same format and size.
    fn copy(
        &mut self,
        from: &HostImage,
        to: &HostImage,
        region: [u32; 4],
    ) -> Result<(), &'static str>;
    fn draw(&mut self, draw: &HostDraw<'_>) -> Result<(), &'static str>;
    /// Return and clear the count of samples after everything before.
    fn passed(&mut self) -> Result<u64, &'static str>;
    /// Clear it without waiting for anything.
    fn forget_passed(&mut self) -> Result<(), &'static str>;
    /// Fetch and clear the marks after everything before, which programs with
    /// [`HostProgram::marks`] set.
    fn marks(&mut self, words: &mut [u32; MARK_WORDS as usize]) -> Result<(), &'static str>;
    /// Packed rows of a region after everything before.
    fn read(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        rows: &mut [u8],
    ) -> Result<(), &'static str>;
    /// Whether its pixels can be compared with those of the reference path.
    fn compares(&self) -> bool {
        true
    }
}

static NEXT_PROGRAM: AtomicU64 = AtomicU64::new(1);
impl HostProgram {
    /// A program for draws that only have a depth attachment.
    pub(crate) fn depth_only() -> Rc<Self> {
        thread_local! {
            static SHARED: Rc<HostProgram> = Rc::new(HostProgram::from_code(
                NEXT_PROGRAM.fetch_add(1, Ordering::Relaxed),
                passthrough(&[]),
                vec![],
                vec![],
            ));
        }
        SHARED.with(Rc::clone)
    }
    /// Finished code without a guest program, for tests of a device.
    #[doc(hidden)]
    pub fn from_code(id: u64, vertex: Vec<u32>, fragment: Vec<u32>, locations: Vec<u8>) -> Self {
        Self {
            id,
            fragment,
            vertex,
            components: vec![4; locations.len()],
            locations,
            interface: Interface::default(),
            code: None,
            form: Form::Bound,
            base: id,
            variants: RefCell::default(),
            mark: 0,
            unresolved: Rc::default(),
            level_reads: Default::default(),
            kills: false,
            draws: Cell::default(),
            rejected: Cell::default(),
            stage: None,
            windows: None,
            pairs: RefCell::default(),
        }
    }
    pub(crate) fn new(
        listing: &emulator_shader::maxwell::Listing,
        graph: &emulator_shader::cfg::Cfg,
        header: &emulator_shader::sph::Header,
        // Only the depth it exports has a place to go.
        depth_only: bool,
    ) -> Result<Self, String> {
        Self::new_with_stores(listing, graph, header, depth_only, None)
    }
    /// Without the outputs that are missing in `kept`, one bit each.
    pub(crate) fn with_outputs(
        listing: &Listing,
        graph: &Cfg,
        header: &emulator_shader::sph::Header,
        kept: u8,
    ) -> Result<Self, String> {
        Self::with_form(
            listing,
            graph,
            header,
            Form::Outputs(kept),
            Variation::default(),
        )
    }
    pub(crate) fn new_with_stores(
        listing: &emulator_shader::maxwell::Listing,
        graph: &emulator_shader::cfg::Cfg,
        header: &emulator_shader::sph::Header,
        depth_only: bool,
        storage: Option<(u32, bool)>,
    ) -> Result<Self, String> {
        let form = match (depth_only, storage) {
            (true, _) => Form::Depth,
            (false, Some((r32_mask, clear_colors))) => Form::Storage {
                r32_mask,
                clear_colors,
            },
            (false, None) => Form::Bound,
        };
        Self::with_form(listing, graph, header, form, Variation::default())
    }
    /// Whether its code writes to the buffer for marks.
    pub fn marks(&self) -> bool {
        self.interface.marks
    }
    /// This program for other textures. All else about it is the same.
    fn vary(&self, variation: Variation) -> Result<Rc<Self>, String> {
        let mut variants = self.variants.borrow_mut();
        if let Some((_, known)) = variants.iter().find(|v| v.0 == variation) {
            return known.clone();
        }
        let (listing, graph, header) = &**self.code.as_ref().ok_or("texture-integer")?;
        let built = Self::with_form(listing, graph, header, self.form, variation.clone());
        let built = built.map(|mut p| {
            p.base = self.id;
            p.unresolved = self.unresolved.clone();
            Rc::new(p)
        });
        variants.push((variation, built.clone()));
        built
    }
    fn with_form(
        listing: &Listing,
        graph: &Cfg,
        header: &Header,
        form: Form,
        mut variation: Variation,
    ) -> Result<Self, String> {
        let id = NEXT_PROGRAM.fetch_add(1, Ordering::Relaxed);
        let mark = (id % u64::from(MARK_WORDS)) as u32;
        variation.word = mark;
        let translated = emulator_shader::translate::translate_fragment_variation(
            listing, graph, header, form, &variation,
        );
        let (fragment, mut interface) = translated.map_err(translate_reason)?;
        if interface.indices {
            return Err("indices".into());
        }
        if interface.banks.len() > 12
            || interface.textures.len() > 32
            || interface.varyings.len()
                + usize::from(interface.front.is_some())
                + usize::from(interface.primitive.is_some())
                + usize::from(interface.layer.is_some())
                > 15
        {
            return Err("bindings".into());
        }
        let mut read = BTreeMap::<u8, u8>::new();
        for block in graph.blocks.values() {
            for (_, d) in &listing.instructions[block.instructions.clone()] {
                match d.instr {
                    Instr::Ipa { attr: 0x78, .. } => return Err("window-depth".into()),
                    Instr::Ipa { attr, .. } if (0x80..=0x27c).contains(&attr) => {
                        let lane = (attr - 0x80) / 4;
                        *read.entry((lane / 4) as u8).or_default() |= 1 << (lane % 4);
                    }
                    Instr::Kill if !header.kills_pixels() => {
                        return Err("undeclared-discard".into())
                    }
                    _ => {}
                }
            }
        }
        for loc in [interface.front, interface.primitive, interface.layer]
            .into_iter()
            .flatten()
        {
            interface.varyings.push((loc, true));
            read.insert(loc as u8, 1);
        }
        let locations: Vec<u8> = interface.varyings.iter().map(|v| v.0 as u8).collect();
        Ok(Self {
            id,
            mark,
            unresolved: Rc::default(),
            level_reads: Default::default(),
            form,
            base: id,
            variants: RefCell::default(),
            fragment,
            vertex: passthrough(&locations),
            components: locations
                .iter()
                .map(|l| read.get(l).copied().unwrap_or(0))
                .collect(),
            locations,
            code: (!interface.textures.is_empty()
                || !interface.loads.is_empty()
                || !interface.varyings.is_empty())
            .then(|| Box::new((listing.clone(), graph.clone(), *header))),
            interface,
            kills: header.kills_pixels(),
            draws: Cell::new(0),
            rejected: Cell::new(false),
            stage: None,
            windows: None,
            pairs: RefCell::default(),
        })
    }
}
/// The reason without operands or addresses.
fn translate_reason(e: TranslateError) -> String {
    use TranslateError as E;
    let text = match e {
        E::Unsupported { instr, .. } => {
            let reason = crate::shade::instruction_reason(&instr);
            return reason.trim_start_matches("shade-instruction-").to_owned();
        }
        E::Stores(reason) => reason.to_owned(),
        e => format!("{e:?}"),
    };
    let end = text.find([' ', '(', '{']).unwrap_or(text.len());
    text[..end].to_owned()
}

impl HostProgram {
    /// This program behind a translated vertex program instead of one that
    /// passes on what the reference path exported. It is checked on its own,
    /// so what is wrong with the vertices does not count against the pixels.
    fn behind(&self, stage: &Stage<'_>) -> Result<Rc<Self>, String> {
        if let Some(known) = self.pairs.borrow().get(&stage.id) {
            return known.clone();
        }
        let built = self.pair(stage, false).map(Rc::new);
        self.pairs.borrow_mut().insert(stage.id, built.clone());
        built
    }
    /// From now on its vertices load from addresses of their own.
    fn open_windows(&self, stage: &Stage<'_>) -> Result<Rc<Self>, String> {
        crate::layered::note("vertices-load-windows");
        let built = self.pair(stage, true).map(Rc::new);
        self.pairs.borrow_mut().insert(stage.id, built.clone());
        built
    }
    fn pair(&self, stage: &Stage<'_>, windows: bool) -> Result<Self, String> {
        let pixels = &self.interface;
        if pixels.primitive.is_some() {
            return Err("primitive".into());
        }
        if !pixels.stores.is_empty() || !pixels.storage_handles.is_empty() {
            return Err("stores".into());
        }
        let own = [pixels.front, pixels.layer];
        let mut varyings = BTreeSet::new();
        for &(location, flat) in &pixels.varyings {
            if own.contains(&Some(location)) {
                continue;
            }
            // Which vertex decides is not known.
            if flat {
                return Err("flat".into());
            }
            varyings.insert(location);
        }
        let form = VertexForm {
            varyings,
            front: pixels.front,
            layer: pixels.layer,
            first_binding: pixels.banks.len() as u32,
            windows,
            first_texture: pixels.textures.len() as u32,
        };
        let (listing, graph, header) = stage.program;
        let (vertex, interface) =
            emulator_shader::translate::translate_vertex_bound(listing, graph, header, &form)
                .map_err(translate_reason)?;
        let attributes = interface.inputs.len() + usize::from(interface.vertex_id.is_some());
        if pixels.banks.len() + interface.banks.len() > MAX_BANKS
            || pixels.textures.len() + interface.textures.len() > MAX_TEXTURES
            || attributes > MAX_ATTRIBUTES
        {
            return Err("bindings".into());
        }
        if !form.varyings.is_subset(&interface.written) {
            crate::layered::note("assumed-varying-default");
        }
        Ok(Self {
            id: NEXT_PROGRAM.fetch_add(1, Ordering::Relaxed),
            fragment: self.fragment.clone(),
            vertex,
            locations: self.locations.clone(),
            interface: pixels.clone(),
            code: None,
            form: self.form,
            base: self.base,
            variants: RefCell::default(),
            // The pixels set the same word.
            mark: self.mark,
            unresolved: self.unresolved.clone(),
            level_reads: Default::default(),
            components: self.components.clone(),
            kills: self.kills,
            draws: Cell::new(0),
            rejected: Cell::new(false),
            stage: Some(Box::new(interface)),
            windows: windows.then(|| Box::new(Windows::new(listing, graph))),
            pairs: RefCell::default(),
        })
    }
    /// Attributes it reads that some of these vertices do not have.
    fn absent(&self, exports: &Exports) -> BTreeSet<u16> {
        let interface = &self.interface;
        let own = [interface.front, interface.primitive, interface.layer];
        (interface.varyings.iter().zip(&self.components))
            .filter(|((location, _), _)| !own.contains(&Some(*location)))
            .flat_map(|(&(location, _), &read)| {
                let lanes = (0..4).filter(move |lane| read >> lane & 1 != 0);
                lanes.map(move |lane| 0x80 + 16 * location + 4 * lane)
            })
            .filter(|attr| exports.iter().any(|v| !v.contains_key(attr)))
            .collect()
    }
    /// Surface handles written through storage images.
    pub(crate) fn storage_handles(
        &self,
        constant: &dyn Fn(u8, u32) -> Option<u32>,
    ) -> Option<Vec<u32>> {
        use emulator_shader::pixel_store::StoreHandle;
        self.interface
            .storage_handles
            .iter()
            .map(|h| match *h {
                StoreHandle::Value(v) => Some(v),
                StoreHandle::Constant { bank, offset } => constant(bank, offset),
            })
            .collect()
    }
    /// Image handle and layer for every output that replaces image stores.
    pub(crate) fn stores(
        &self,
        constant: &dyn Fn(u8, u32) -> Option<u32>,
    ) -> Option<Vec<(u32, u32)>> {
        use emulator_shader::pixel_store::StoreHandle;
        let stores = self.interface.stores.iter();
        stores
            .map(|s| {
                let handle = match s.handle {
                    StoreHandle::Value(v) => v,
                    StoreHandle::Constant { bank, offset } => constant(bank, offset)?,
                };
                Some((handle, s.layer))
            })
            .collect()
    }
    /// How stores reach their images. Alpha says whether one happened, so
    /// that the output either replaces a texel or leaves it as it is.
    pub(crate) fn store_blend(&self) -> Option<HostBlend> {
        let over = [HostFactor::One, HostFactor::InverseSourceAlpha];
        (!self.interface.stores.is_empty() && !self.interface.stores_complete).then_some(
            HostBlend {
                factors: [over[0], over[1], over[0], over[1]],
                kept: 0,
            },
        )
    }
}

/// SPIR-V 1.0 vertex program that copies its attributes to its outputs.
fn passthrough(locations: &[u8]) -> Vec<u32> {
    const MAIN: u32 = 1;
    let n = locations.len() as u32;
    // 2..=8 are types; then the function's label and the variables.
    let (void, function, float, v4, input, output, label) = (2, 3, 4, 5, 6, 7, 8);
    let var = |i: u32| 9 + i; // position in, position out, then pairs
    let load = |i: u32| var(2 * (n + 1)) + i;
    let mut out = vec![0x0723_0203, 0x0001_0000, 0, load(n + 1), 0];
    let mut op = |code: u32, args: &[u32]| {
        out.push((args.len() as u32 + 1) << 16 | code);
        out.extend(args);
    };
    op(17, &[1]); // Shader
    op(14, &[0, 1]); // Logical GLSL450
    let mut entry = vec![0, MAIN, u32::from_le_bytes(*b"main"), 0];
    entry.extend((0..2 * (n + 1)).map(var));
    op(15, &entry);
    for i in 0..=n {
        op(71, &[var(2 * i), 30, i]);
        match i {
            0 => op(71, &[var(1), 11, 0]), // Position
            _ => op(
                71,
                &[var(2 * i + 1), 30, u32::from(locations[i as usize - 1])],
            ),
        }
    }
    op(19, &[void]);
    op(33, &[function, void]);
    op(22, &[float, 32]);
    op(23, &[v4, float, 4]);
    op(32, &[input, 1, v4]);
    op(32, &[output, 3, v4]);
    for i in 0..=n {
        op(59, &[input, var(2 * i), 1]);
        op(59, &[output, var(2 * i + 1), 3]);
    }
    op(54, &[void, MAIN, 0, function]);
    op(248, &[label]);
    for i in 0..=n {
        op(61, &[v4, load(i), var(2 * i)]);
        op(62, &[var(2 * i + 1), load(i)]);
    }
    op(253, &[]);
    op(56, &[]);
    out
}

/// A depth attachment of the guest.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Attached {
    pub surface: ColorClear,
    pub function: u32,
    pub write: bool,
    /// For the side that faces the viewer. None if it does nothing.
    pub stencil: Option<crate::stencil::Face>,
}
impl Attached {
    /// Whether the depth of a pixel matters.
    pub fn compares(&self) -> bool {
        self.write || self.function != crate::depth::ALWAYS
    }
    /// Whether the attachment can change.
    pub fn writes(&self) -> bool {
        self.write || self.stencil.is_some_and(|s| s.writes())
    }
}
/// Window depths of a triangle, where something depends on them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowDepth {
    /// Scale of the Z coordinate and bias, polygon offset included.
    pub transform: [f64; 2],
    /// The range that a polygon offset must not leave.
    pub limit: Option<[f64; 2]>,
    /// The device clips the triangle to depths from zero to one.
    pub clip: bool,
    /// Only the part between two depths is drawn, which the device cannot
    /// clip to: their scale and bias before any offset, and the range.
    pub cut: Option<([f64; 2], [f64; 2])>,
    /// Whether depths are of use beyond clipping.
    pub used: bool,
}
/// A corner of what is sent to the device.
#[derive(Clone)]
struct Corner {
    /// The depth that decides what is visible, the one to compare, and W. The
    /// depths are multiplied by W.
    depths: [f64; 3],
    /// Everything as the device reads it.
    values: Vec<f32>,
}
/// The part of a convex polygon where a plane's distance is not negative.
fn cut(polygon: Vec<Corner>, distance: impl Fn(&Corner) -> f64) -> Vec<Corner> {
    let mut out = Vec::with_capacity(polygon.len() + 1);
    for (i, a) in polygon.iter().enumerate() {
        let b = &polygon[(i + 1) % polygon.len()];
        let (from, to) = (distance(a), distance(b));
        if from >= 0. {
            out.push(a.clone());
        }
        if (from < 0.) != (to < 0.) && from != 0. && to != 0. {
            // In an order of their own, so that all neighbours, also those
            // beyond the plane, get the same corner.
            let bits = |c: &Corner| c.values.clone().into_iter().map(f32::to_bits);
            let (a, b, t) = match bits(a).lt(bits(b)) {
                true => (a, b, from / (from - to)),
                false => (b, a, to / (to - from)),
            };
            let mix = |a: f64, b: f64| if a == b { a } else { a + (b - a) * t };
            let mut depths = a.depths;
            for (d, b) in depths.iter_mut().zip(b.depths) {
                *d = mix(*d, b);
            }
            let values = a.values.iter().zip(&b.values);
            out.push(Corner {
                depths,
                values: values
                    .map(|(&a, &b)| mix(a.into(), b.into()) as f32)
                    .collect(),
            });
        }
    }
    out
}
type Exports = [crate::layered::Exports; 3];

/// Multi-layer surface written via storage images in a draw.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StorageGroup {
    pub format: HostFormat,
    pub layers: Vec<ColorClear>,
}

/// Four words of each of these attributes, by their number, for every vertex
/// of a mesh. With `true` another four follow, which start with its number.
/// There are four for each vertex even if nothing is asked for.
pub(crate) type Tables<'a> = dyn Fn(&crate::meshes::Mesh, &[u16], bool) -> Option<Rc<[u32]>> + 'a;

/// A draw whose vertices the device runs itself. Its triangle in [`Triangle`]
/// then only stands for state that all triangles have in common.
pub(crate) struct Stage<'a> {
    /// The same for every use of this vertex program, and for no other.
    pub id: u64,
    pub program: (&'a Listing, &'a Cfg, &'a Header),
    pub mesh: &'a crate::meshes::Mesh,
    pub instance: u32,
    pub table: &'a Tables<'a>,
    pub constant: &'a dyn Fn(u8, u32) -> Option<u32>,
    pub viewport: [f32; 6],
    /// As in [`HostGeometry`].
    pub cull: u32,
    pub clockwise: bool,
    pub clamp: bool,
    /// For the fragment program, if the culling decides.
    pub front: Option<bool>,
    /// Fragment programs that this vertex program cannot run with here, and
    /// what the one of this draw is called there.
    pub refused: &'a RefCell<BTreeSet<u64>>,
    pub key: u64,
    /// Reads any amount of global memory.
    pub memory: &'a dyn Fn(u64, usize) -> Result<Vec<u8>, &'static str>,
    /// As in [`Triangle`], for the handles of the vertex program.
    pub texture: &'a dyn Fn(u16, Option<u32>) -> Option<Arc<Image>>,
    pub prepare: &'a dyn Fn(&Image) -> Option<()>,
}
/// What [`Stage`] becomes for a [`HostGeometry`].
struct DeviceVertices {
    words: Rc<[u32]>,
    attributes: u32,
    indices: Rc<[u32]>,
    cull: u32,
    clockwise: bool,
    clamp: bool,
    constants: BTreeMap<(u8, u32), u32>,
    /// Contents of [`WINDOW_BANK`].
    loaded: Vec<u8>,
    /// How many of the last textures are its own.
    textures: u32,
}
/// What is known about the addresses that the vertices of a program load from.
#[derive(Debug)]
struct Windows {
    plan: ranges::Plan,
    /// Attributes that they depend on, as far as draws have shown.
    inputs: Cell<ranges::Inputs>,
    searches: RefCell<Searches>,
}
/// Bytes of [`WINDOW_BANK`].
const MAX_WINDOWS: u64 = 65536;
/// What a search for ranges asks a draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Question {
    Constant(u8, u32),
    Global(u64, usize),
    Attribute(u16),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Answer {
    Word(Option<u32>),
    Bytes(Option<[u8; 16]>),
    Limits(Option<(u32, u32)>),
}
/// For each load, the addresses it may read.
type Ranges = BTreeMap<usize, (u64, u64)>;
#[derive(Debug)]
enum Step {
    Ask(Question, BTreeMap<Answer, usize>),
    Found(Rc<Ranges>),
}
/// Results of earlier searches by what they asked. A search depends on nothing
/// else, so the same answers lead to the same result.
#[derive(Debug, Default)]
struct Searches {
    steps: Vec<Step>,
    /// How many were looked for, and how many of them were known.
    tried: u32,
    known: u32,
}
impl Searches {
    /// Beyond this, all are forgotten.
    const MAX: usize = 4096;
    /// Draws that always load from new addresses gain nothing from this.
    fn pays(&self) -> bool {
        self.tried < 256 || self.known >= self.tried / 4
    }
    fn find(&mut self, ask: impl FnMut(Question) -> Answer) -> Option<Rc<Ranges>> {
        let found = self.look(ask);
        self.tried += 1;
        self.known += u32::from(found.is_some());
        if !self.pays() {
            self.steps = vec![];
        }
        found
    }
    fn look(&self, mut ask: impl FnMut(Question) -> Answer) -> Option<Rc<Ranges>> {
        let mut at = 0;
        loop {
            match self.steps.get(at)? {
                Step::Found(found) => return Some(found.clone()),
                Step::Ask(question, next) => at = *next.get(&ask(*question))?,
            }
        }
    }
    /// Each question is there once, in the order of the search.
    fn learn(&mut self, asked: &[(Question, Answer)], found: Rc<Ranges>) {
        if self.steps.len() + asked.len() >= Self::MAX {
            self.steps.clear();
        }
        let mut at = 0;
        for &(question, answer) in asked {
            if at == self.steps.len() {
                self.steps.push(Step::Ask(question, BTreeMap::new()));
            }
            let end = self.steps.len();
            match &mut self.steps[at] {
                Step::Ask(known, next) if *known == question => {
                    at = *next.entry(answer).or_insert(end);
                }
                // The search did not repeat itself, so nothing is certain.
                _ => return self.steps.clear(),
            }
        }
        if at == self.steps.len() {
            self.steps.push(Step::Found(found));
        }
    }
}
impl Windows {
    fn new(listing: &Listing, graph: &Cfg) -> Self {
        Self {
            plan: ranges::Plan::new(listing, graph),
            inputs: Cell::new(0),
            searches: RefCell::default(),
        }
    }
    /// The memory that the vertices of a draw can load from, and for each load
    /// where its part of that is, see [`VertexForm::windows`].
    fn fill(
        &self,
        stage: &Stage<'_>,
        interface: &VertexInterface,
        words: &[u32],
        global: &dyn Fn(u64, usize) -> Option<[u8; 16]>,
        constants: &mut BTreeMap<(u8, u32), u32>,
    ) -> Result<Vec<u8>, &'static str> {
        let (listing, graph, _) = stage.program;
        let ids = stage.mesh.ids();
        let stride = words.len() / ids.len().max(1);
        let limits = |attr: u16| match attr {
            0x2f8 => Some((stage.instance, stage.instance)),
            0x2fc => Some((*ids.first()?, *ids.last()?)),
            0x80..=0x27c => {
                let input = (interface.inputs.iter()).position(|l| *l == (attr - 0x80) / 16)?;
                let at = 4 * input + usize::from(attr % 16 / 4);
                let all = words.get(at..)?.iter().step_by(stride.max(1));
                all.fold(None, |found: Option<(u32, u32)>, &v| {
                    Some(found.map_or((v, v), |(a, b)| (a.min(v), b.max(v))))
                })
            }
            _ => None,
        };
        let asked = RefCell::new(vec![]);
        let pays = self.searches.borrow().pays();
        let note = |question, answer| {
            if !pays {
                return;
            }
            let mut asked = asked.borrow_mut();
            if !asked.iter().any(|(q, _)| *q == question) {
                asked.push((question, answer));
            }
        };
        let windows = || {
            asked.borrow_mut().clear();
            let known: BTreeMap<u16, _> = ranges::attributes(self.inputs.get())
                .filter_map(|attr| Some((attr, limits(attr)?)))
                .collect();
            let attribute = |attr: u16| {
                let found = match attr {
                    0x2f8.. => limits(attr),
                    // A search that gets no answer holds for all of them.
                    _ => Some(*known.get(&attr)?),
                };
                note(Question::Attribute(attr), Answer::Limits(found));
                found
            };
            let constant = |bank, offset| {
                let found = (stage.constant)(bank, offset);
                note(Question::Constant(bank, offset), Answer::Word(found));
                found
            };
            let global = |address, size| {
                let found = global(address, size);
                note(Question::Global(address, size), Answer::Bytes(found));
                found
            };
            let sources = ranges::Sources {
                constant: &constant,
                global: &global,
                attribute: &attribute,
            };
            let found = ranges::windows(listing, graph, &self.plan, &sources);
            if found == Err("range-input") {
                let more = ranges::needed(listing, graph, &self.plan, &sources)?;
                let all = self.inputs.get() | more;
                if self.inputs.replace(all) != all {
                    return Ok(None);
                }
            }
            found.map(Some)
        };
        let ask = |question| match question {
            Question::Constant(bank, offset) => Answer::Word((stage.constant)(bank, offset)),
            Question::Global(address, size) => Answer::Bytes(global(address, size)),
            Question::Attribute(attr) => Answer::Limits(limits(attr)),
        };
        let before = pays.then(|| self.searches.borrow_mut().find(ask)).flatten();
        let found = match before {
            Some(found) => {
                crate::layered::note("vertex-windows-known");
                found
            }
            None => {
                // Each time one more attribute is known, at least.
                let mut found = None;
                while found.is_none() {
                    found = windows()?;
                }
                let found = Rc::new(found.unwrap_or_default());
                if pays {
                    (self.searches.borrow_mut()).learn(&asked.borrow(), found.clone());
                }
                found
            }
        };
        // Pieces that overlap are there once.
        let mut pieces: Vec<(u64, u64)> = vec![];
        let mut sorted: Vec<_> = found.values().map(|&(a, b)| (a & !15, b)).collect();
        sorted.sort_unstable();
        for (start, end) in sorted {
            let end = end.checked_next_multiple_of(16).ok_or("range-edge")?;
            match pieces.last_mut().filter(|last| start <= last.1) {
                Some(last) => last.1 = last.1.max(end),
                None => pieces.push((start, end)),
            }
        }
        // In steps, so that no sum can overflow.
        let mut size = 0;
        for (start, end) in &pieces {
            size += end - start;
            if size > MAX_WINDOWS {
                return Err("window-size");
            }
        }
        let mut bytes = Vec::with_capacity(size as usize);
        let mut places = vec![];
        for &(start, end) in &pieces {
            places.push(bytes.len() as u64);
            bytes.extend((stage.memory)(start, (end - start) as usize)?);
        }
        for (at, i) in interface.loads.iter().zip(0..) {
            // Nothing is in reach where no vertex can execute it.
            let mut entry = [0; 3];
            if let Some(&(start, end)) = found.get(at) {
                let load = listing.instructions.iter().find(|(a, _)| a == at);
                let size = load.and_then(|(_, d)| match d.instr {
                    Instr::LoadGlobal { kind, .. } => ranges::load_size(kind),
                    _ => None,
                });
                let piece = pieces.partition_point(|p| p.0 <= start) - 1;
                let place = places[piece] + (start - pieces[piece].0);
                let count = end - start - size.ok_or("load-form")? + 1;
                entry = [start as u32, place as u32, count as u32];
            }
            for (word, lane) in entry.into_iter().zip(0..) {
                constants.insert((GLOBAL_BANK, 16 * i + 4 * lane), word);
            }
        }
        crate::layered::add("vertices-window-bytes".into(), bytes.len());
        Ok(bytes)
    }
}
impl DeviceVertices {
    fn host(&self) -> HostGeometry<'_> {
        HostGeometry {
            words: &self.words,
            attributes: self.attributes,
            indices: &self.indices,
            cull: self.cull,
            clockwise: self.clockwise,
            clamp: self.clamp,
            textures: self.textures,
        }
    }
}
/// Factors for [`VertexSpecial`]s: guest clip coordinates of this viewport to
/// those of one that spans a whole surface, with depths from zero to one.
fn clip_factors(viewport: [f32; 6], size: [u32; 2]) -> [f32; 6] {
    let [sx, sy, sz, ox, oy, oz] = viewport.map(f64::from);
    let [w, h] = size.map(f64::from);
    let all = [2. * sx / w, 2. * ox / w - 1., 2. * sy / h, 2. * oy / h - 1.];
    let [a, b, c, d] = all.map(|v| v as f32);
    [a, b, c, d, sz as f32, oz as f32]
}

/// Everything a device needs for a draw except bound memory that is read whole.
pub(crate) struct Pending {
    pub program: Rc<HostProgram>,
    /// Colour outputs, all of the same size and rectangle. At least one
    /// without a depth attachment or storage targets.
    pub surfaces: Vec<ColorClear>,
    pub depth: Option<Attached>,
    pub storage: Vec<StorageGroup>,
    pub size: [u32; 2],
    pub scissor: [u32; 4],
    /// Of each surface, or empty if a program stores to them.
    blends: Vec<Option<Blend>>,
    textures: Vec<HostTexture>,
    constants: BTreeMap<(u8, u32), u32>,
    /// Attributes some vertex lacks. Either no pixel can read them or the
    /// program marks it.
    absent: BTreeSet<u16>,
    vertices: Vec<f32>,
    /// Window positions of every triangle.
    corners: Vec<[[f64; 2]; 3]>,
    bounds: [u32; 4],
    /// Instead of `vertices` and `corners`.
    stage: Option<DeviceVertices>,
}
/// Levels from memory among images of the device.
const MAX_LOADED: usize = 64;
const MAX_LOADED_BYTES: usize = 64 << 20;
struct Loaded {
    /// Kept, so that no other texels can have the same address.
    texels: Arc<[u8]>,
    target: u32,
    image: Rc<HostImage>,
}
enum State {
    Idle,
    Collecting {
        images: Vec<View>,
        pending: Option<Box<Pending>>,
    },
    Refused,
}
thread_local! {
    static STATE: RefCell<State> = const { RefCell::new(State::Idle) };
    static SUSPENDED: Cell<bool> = const { Cell::new(false) };
    static CHECKS: Cell<bool> = const { Cell::new(true) };
    /// Whether vertex programs may run on the device. Most tests are about
    /// what the reference path makes of vertices.
    pub(crate) static VERTICES: Cell<bool> =
        Cell::new(cfg!(not(test)) || std::env::var_os("EMU_DRAW_VERTICES").is_some());
    /// The device said that it cannot filter its depths.
    static DEPTHS_UNFILTERED: Cell<bool> = const { Cell::new(false) };
    /// Programs that ran since the marks were last fetched, by their id.
    /// Draws were counted since the last look at the sum.
    static COUNTED: Cell<bool> = const { Cell::new(false) };
    static MARKED: RefCell<BTreeMap<u64, Rc<HostProgram>>> = const { RefCell::new(BTreeMap::new()) };
    static LOADED: RefCell<Vec<Loaded>> = const { RefCell::new(vec![]) };
    static DEVICE: RefCell<Option<Box<dyn Accelerator>>> = RefCell::new(initial_device());
}

#[cfg(not(test))]
fn initial_device() -> Option<Box<dyn Accelerator>> {
    None
}
#[cfg(test)]
fn initial_device() -> Option<Box<dyn Accelerator>> {
    tests::external_device()
}

/// An image with the loaded texels of a level, for a texture whose other
/// levels or layers are images like this one.
fn loaded_image(level: &Image, like: &View, read_mask: u8) -> Option<Rc<HostImage>> {
    let texels = level.loaded()?;
    let (target, format, size) = (like.surface.format, like.image.format, level.size());
    LOADED.with_borrow_mut(|all| {
        let same = |l: &Loaded| {
            Arc::ptr_eq(&l.texels, texels)
                && (l.target, l.image.format, l.image.size) == (target, format, size)
        };
        if let Some(at) = all.iter().position(same) {
            // The last one was used last.
            let found = all.remove(at);
            let image = found.image.clone();
            all.push(found);
            return Some(image);
        }
        let rows = level.rows_for(target, format, read_mask)?;
        let image = Rc::new(HostImage::loaded(format, size));
        upload(&image, [0, 0, size[0], size[1]], &rows).ok()?;
        crate::layered::note("device-loaded-level");
        let bytes = |all: &[Loaded]| all.iter().map(|l| l.texels.len()).sum::<usize>();
        while all.len() >= MAX_LOADED
            || !all.is_empty() && bytes(all) + texels.len() > MAX_LOADED_BYTES
        {
            all.remove(0);
        }
        all.push(Loaded {
            texels: texels.clone(),
            target,
            image: image.clone(),
        });
        Some(image)
    })
}
/// Their contents are gone, or belong to another device.
pub(crate) fn forget_loaded() {
    drop(LOADED.take());
}

/// Use a device for the draws this thread executes from now on.
pub fn set_accelerator(device: Option<Box<dyn Accelerator>>) {
    // Only the old one has the results that memory does not have yet.
    resident::fetch_all();
    forget_loaded();
    DEVICE.set(device);
}
/// Whether some draws of this thread also run on the reference path, and
/// programs the device gets wrong are not used again. On unless turned off.
pub fn set_device_checks(yes: bool) {
    CHECKS.set(yes);
}
pub(crate) fn available() -> bool {
    !SUSPENDED.get() && !resident::lost() && DEVICE.with_borrow(Option::is_some)
}
/// Keep all draws of this thread on the reference path.
pub(crate) fn suspend(yes: bool) {
    SUSPENDED.set(yes);
}
fn with_device<T>(
    run: impl FnOnce(&mut dyn Accelerator) -> Result<T, &'static str>,
) -> Result<T, &'static str> {
    if resident::lost() {
        return Err("device-lost");
    }
    let result = DEVICE.with_borrow_mut(|d| match d {
        Some(d) => run(&mut **d),
        None => Err("device-error"),
    });
    if let Err("device-error") = result {
        crate::layered::note("device-lost");
        resident::lose();
    }
    result
}
pub(crate) fn upload(image: &HostImage, region: [u32; 4], rows: &[u8]) -> Result<(), &'static str> {
    with_device(|d| d.upload(image, region, rows))
}
pub(crate) fn fill(
    image: &HostImage,
    region: [u32; 4],
    texel: &[u8],
    mask: u32,
) -> Result<(), &'static str> {
    with_device(|d| d.fill(image, region, texel, mask))
}
pub(crate) fn copy(from: &HostImage, to: &HostImage, region: [u32; 4]) -> Result<(), &'static str> {
    with_device(|d| d.copy(from, to, region))
}
pub(crate) fn read(
    image: &HostImage,
    region: [u32; 4],
    rows: &mut [u8],
) -> Result<(), &'static str> {
    with_device(|d| d.read(image, region, rows))
}
/// Samples that passed in all counted draws since the last call. Zero if the
/// device is lost, like everything else that is read then.
pub(crate) fn take_passed() -> u64 {
    if !COUNTED.take() {
        return 0;
    }
    let _timer = crate::layered::phase("device-count");
    with_device(|d| d.passed()).unwrap_or_else(|_| {
        // A device that cannot tell is of no use.
        resident::lose();
        0
    })
}
/// Those samples do not matter any more.
pub(crate) fn forget_passed() {
    if COUNTED.take() && with_device(|d| d.forget_passed()).is_err() {
        resident::lose();
    }
}
/// Whether a pixel read a texture that was not really there. Then nothing
/// since the last call has meaning, and has to be done again. The programs
/// will not use such textures any more.
pub(crate) fn unresolved_reads() -> bool {
    let marked = MARKED.take();
    if marked.is_empty() || resident::lost() {
        return false;
    }
    let mut words = [0; MARK_WORDS as usize];
    let unknown = with_device(|d| d.marks(&mut words)).is_err();
    if resident::lost() {
        return false;
    }
    let mut any = false;
    for program in marked.values() {
        if unknown || words[program.mark as usize] != 0 {
            crate::layered::note("unresolved-read");
            program.unresolved.set(true);
            any = true;
        }
    }
    any
}
/// Collect the draw that starts now, which can
/// use these images.
pub(crate) fn begin(images: impl FnOnce() -> Vec<View>) {
    if available() {
        STATE.set(State::Collecting {
            images: images(),
            pending: None,
        });
    }
}
pub(crate) enum Collected {
    /// The results of the triangles are complete.
    Nothing,
    /// Some triangles were withheld. Start again without collecting.
    Repeat,
    Draw(Box<Pending>),
}
pub(crate) fn finish() -> Collected {
    match STATE.replace(State::Idle) {
        State::Idle | State::Collecting { pending: None, .. } => Collected::Nothing,
        State::Refused => Collected::Repeat,
        State::Collecting {
            pending: Some(p), ..
        } => Collected::Draw(p),
    }
}
pub(crate) fn collecting() -> bool {
    STATE.with_borrow(|s| matches!(s, State::Collecting { .. }))
}
/// Whether the draw being collected could leave its vertices to the device.
pub(crate) fn takes_vertices() -> bool {
    VERTICES.get() && STATE.with_borrow(|s| matches!(s, State::Collecting { pending: None, .. }))
}

/// One visible triangle of the draw being collected.
pub(crate) struct Triangle<'a> {
    pub program: &'a Result<Rc<HostProgram>, String>,
    pub exports: &'a Exports,
    pub viewport: [f32; 6],
    /// One for each colour output, in the order of their numbers.
    pub surfaces: &'a [ColorClear],
    pub depth: Option<Attached>,
    pub storage: &'a [StorageGroup],
    pub size: [u32; 2],
    pub scissor: [u32; 4],
    pub window: Option<WindowDepth>,
    /// Of each surface, or empty if the program stores to them.
    pub blends: &'a [Option<Blend>],
    /// The part of the scissor it can cover.
    pub bounds: [u32; 4],
    pub constant: &'a dyn Fn(u8, u32) -> Option<u32>,
    pub global: &'a dyn Fn(u64, usize) -> Option<[u8; 16]>,
    pub texture: &'a dyn Fn(u16, Option<u32>) -> Option<Arc<Image>>,
    pub prepare: &'a dyn Fn(&Image) -> Option<()>,
    pub primitive: u32,
    pub layer: u32,
    /// The whole draw, of which `exports` are no part then.
    pub stage: Option<&'a Stage<'a>>,
}
/// What differs between the triangles of a draw.
pub(crate) struct Corners<'a> {
    pub exports: &'a Exports,
    pub viewport: [f32; 6],
    pub window: Option<WindowDepth>,
    pub bounds: [u32; 4],
    pub primitive: u32,
    pub layer: u32,
}
/// Withhold another triangle of a draw that has withheld one, if only its
/// corners differ. The whole of [`offer`] is needed where this is false.
pub(crate) fn again(corners: &Corners<'_>) -> bool {
    let [x0, y0, x1, y1] = corners.bounds;
    STATE.with_borrow_mut(|state| match state {
        State::Collecting {
            pending: Some(pending),
            ..
        } if x0 < x1 && y0 < y1 => pending.add(corners).is_ok(),
        _ => false,
    })
}
pub(crate) enum Offer {
    /// Withheld from the reference path.
    Taken,
    /// To be shaded as usual, with the phase its time is reported under.
    Declined(&'static str),
    /// Earlier triangles were withheld, so the draw has to start again.
    Repeat,
}
/// `triangle` is `Err` for state that only the reference path supports.
pub(crate) fn offer(triangle: Result<Triangle<'_>, &'static str>) -> Offer {
    let State::Collecting {
        images,
        mut pending,
    } = STATE.replace(State::Idle)
    else {
        return Offer::Declined("shade-on-cpu");
    };
    let phase = match triangle {
        Ok(_) => "shade-unsupported",
        Err("depth-test") => "shade-depth-test",
        Err("depth-target") => "shade-depth-target",
        Err("stores") => "shade-stores",
        Err("targets") => "shade-targets",
        Err("masked") => "shade-masked",
        Err(_) => "shade-clipped",
    };
    let result = triangle.map_err(str::to_owned).and_then(|t| {
        let [x0, y0, x1, y1] = t.bounds;
        if x0 >= x1 || y0 >= y1 {
            return Ok(false);
        }
        if pending.is_none() {
            let mut new = Box::new(Pending::new(&t, &images)?);
            if let Some(stage) = t.stage {
                new.attach(stage, t.global, &images)
                    .map_err(|reason| format!("vertices-{reason}"))?;
                pending = Some(new);
                return Ok(true);
            }
            pending = Some(new);
        }
        pending.as_mut().map_or(Ok(false), |p| p.push(&t))
    });
    match result {
        Ok(taken) => {
            STATE.set(State::Collecting { images, pending });
            if taken {
                Offer::Taken
            } else {
                Offer::Declined("shade-nothing")
            }
        }
        Err(reason) => {
            if !reason.is_empty() {
                crate::survey::declined(&reason);
                crate::layered::note_text(format!("accel-declined-{reason}"));
            }
            if pending.is_some() {
                STATE.set(State::Refused);
                Offer::Repeat
            } else {
                Offer::Declined(phase)
            }
        }
    }
}

/// A texture for the device with the channels that the program reads as
/// integers. `only` tells if it is known to read a single level.
fn host_texture(
    texture: &dyn Fn(u16, Option<u32>) -> Option<Arc<Image>>,
    prepare: &dyn Fn(&Image) -> Option<()>,
    images: &[View],
    (handle, kind): (u16, ImageKind),
    read_mask: u8,
    only: impl FnOnce(&Image) -> Option<u32>,
) -> Result<(HostTexture, u16), &'static str> {
    let mut layers =
        vec![texture(handle, (kind == ImageKind::Array).then_some(0)).ok_or("texture")?];
    let integers = layers[0].integer_lanes() & u16::from(read_mask) * 0x1001;
    let count = layers[0].layers();
    if count > MAX_LAYERS {
        return Err("texture-layers");
    }
    for layer in 1..count {
        layers.push(texture(handle, Some(layer)).ok_or("texture")?);
    }
    let only = only(&layers[0]);
    let read = |l: &usize| only.is_none_or(|only| *l == only as usize);
    let levels: Vec<_> = layers
        .iter()
        .flat_map(|l| l.levels().enumerate().filter(|(at, _)| read(at)))
        .map(|(_, level)| level)
        .collect();
    // One image for each level or slice, or none.
    let found: Vec<Option<&View>> = levels
        .iter()
        .flat_map(|level| (0..level.slices()).map(move |slice| (level, slice)))
        .map(|(level, slice)| {
            images
                .iter()
                .filter(|v| {
                    let depths = v.surface.is_depth();
                    !(depths && level.is_filtered() && DEPTHS_UNFILTERED.get())
                })
                .find(|v| level.shows(&v.surface, v.image.format, read_mask, slice))
        })
        .collect();
    // Those that nobody drew come from memory, if there are others.
    let like = found.iter().flatten().next().copied();
    let complete = found.iter().all(Option::is_some);
    let kept: Option<Vec<_>> = match like {
        Some(like) if complete || found.len() == levels.len() => found
            .iter()
            .enumerate()
            .map(|(at, view)| match view {
                Some(view) => Some(view.image.clone()),
                None => {
                    prepare(levels[at])?;
                    loaded_image(levels[at], like, read_mask)
                }
            })
            .collect(),
        _ => None,
    };
    let same = |k: &Vec<Rc<HostImage>>| k.iter().all(|i| i.format == k[0].format);
    let even = || {
        layers
            .iter()
            .all(|l| l.levels().count() == layers[0].levels().count())
    };
    let kept = kept.filter(|k| same(k) && even());
    if let Some(kept) = kept {
        let part = (kept[0].format.is_depth())
            .then(|| levels[0].part_of_depth(read_mask))
            .flatten();
        if kept[0].format.is_depth() {
            crate::layered::note(match part {
                Some((_, true)) => "device-sampled-stencil",
                _ => "device-sampled-depth",
            });
        }
        if !complete {
            crate::layered::note("device-sampled-mixed");
        }
        if count > 1 {
            crate::layered::note("device-sampled-layers");
        }
        if kind == ImageKind::Volume {
            crate::layered::note("device-sampled-slices");
        }
        if levels.len() > count as usize {
            crate::layered::note("device-sampled-levels");
        }
        let integers = part.map_or(integers, |(lanes, _)| lanes);
        return Image::host(&layers, kind, kept, read_mask, only).map(|h| (h, integers));
    }
    for (at, level) in levels.iter().enumerate() {
        let near = |v: &&resident::View| Some(v.surface.address.0) == level.address();
        if let Some(view) = images.iter().find(near) {
            crate::layered::note_text(format!(
                "device-not-sampled-{:x}-{}x{}-{}-{at}-of-{}{}",
                view.surface.format,
                view.surface.width,
                view.surface.height,
                format_args!("{}-mask-{read_mask:x}", level.describe()),
                levels.len(),
                level.differs(&view.surface)
            ));
        }
        prepare(level).ok_or("texture-level")?;
    }
    Image::host(&layers, kind, vec![], read_mask, only).map(|h| (h, integers))
}
impl Pending {
    /// For statistics: what its textures are like and how it reads them.
    pub fn describe_textures(&self) {
        let interface = &self.program.interface;
        let how = |reads: &BTreeSet<usize>| {
            let code = self.program.code.as_ref();
            let at = |at: &usize| {
                let all = &code?.0.instructions;
                let found = all.binary_search_by_key(at, |i| i.0).ok()?;
                let text = format!("{:?}", all[found].1.instr);
                let name: String = text.chars().take_while(|c| c.is_alphanumeric()).collect();
                let detail = ["explicit: ", "blod: ", "kind: "].iter().find_map(|field| {
                    let value = &text[text.find(field)? + field.len()..];
                    value.split([',', ' ']).next()
                });
                Some(format!("{name}{}", detail.unwrap_or_default()))
            };
            let all: BTreeSet<_> = reads.iter().filter_map(at).collect();
            all.into_iter().collect::<Vec<_>>().join("+")
        };
        for (t, reads) in self.textures.iter().zip(&interface.texture_reads) {
            let [w, h] = t.size;
            let [low, high] = t.sampler.lod;
            crate::layered::note_text(format!(
                "feedback-texture-{:?}-{w}x{h}-levels-{}-layers-{}-lod-{low}-{high}-by-{}",
                t.format,
                t.levels,
                t.layers,
                how(reads)
            ));
        }
    }
    /// The outputs or storage images are texels the program stores.
    pub fn has_stores(&self) -> bool {
        !self.program.interface.stores.is_empty() || !self.storage.is_empty()
    }
    fn new(t: &Triangle<'_>, images: &[View]) -> Result<Self, String> {
        let program = t.program.as_ref().map_err(|e| format!("program-{e}"))?;
        if program.rejected.get() {
            return Err("check-failed".into());
        }
        let depth = t.depth.as_ref().map(|d| &d.surface);
        let first = t.surfaces.first().or(depth);
        if first.is_none() && t.storage.is_empty() {
            return Err("targets".into());
        }
        let size = first.map_or(t.size, |s| [s.width, s.height]);
        let scissor = first.map_or(t.scissor, |s| s.rect);
        if size[0] == 0 || size[1] == 0 {
            return Err("targets".into());
        }
        let mut formats = t.surfaces.iter().chain(depth).map(|s| s.format);
        if let Some(f) = formats.find(|f| HostFormat::target(*f).is_none()) {
            return Err(format!("format-{f:x}"));
        }
        if let Some(first) = first {
            if depth.is_some_and(|d| {
                d.width < first.width
                    || d.height < first.height
                    || !resident::contains(d.rect, first.rect)
            }) {
                return Err("depth-smaller".into());
            }
        }
        // The program numbers its outputs without gaps, as they are here.
        let interface = &program.interface;
        let outputs = interface.targets.len().max(interface.stores.len());
        let blends = if interface.stores.is_empty() {
            outputs
        } else {
            0
        };
        if !t.surfaces.is_empty() && (t.surfaces.len(), t.blends.len()) != (outputs, blends) {
            return Err("outputs".into());
        }
        if t.storage.len() != interface.storage_handles.len() {
            return Err("outputs".into());
        }
        let shape = |s: &ColorClear| (s.width, s.height, s.rect);
        for (i, s) in t.surfaces.iter().enumerate() {
            let twice = t.surfaces[..i].iter().any(|o| o.address == s.address);
            if shape(s) != shape(first.unwrap()) || twice {
                return Err("targets".into());
            }
        }
        let mut constants = BTreeMap::new();
        let timer = crate::layered::phase("setup-constants");
        for &(bank, offset) in &program.interface.constants {
            let value = (t.constant)(bank, offset).ok_or("constant")?;
            constants.insert((bank, offset), value);
        }
        drop(timer);
        if !interface.loads.is_empty() {
            let (listing, graph, _) = &**program.code.as_ref().ok_or("load-code")?;
            let timer = crate::layered::phase("reach-loads");
            let found = emulator_shader::reach::loads(listing, graph, t.constant, t.global)?;
            drop(timer);
            for (at, i) in interface.loads.iter().zip(0..) {
                // Zero where no pixel can execute it.
                let words = found.get(at).copied().unwrap_or_default();
                for (word, lane) in words.into_iter().zip(0..) {
                    constants.insert((GLOBAL_BANK, 16 * i + 4 * lane), word);
                }
            }
            crate::layered::note("global-constants");
        }
        let absent = program.absent(t.exports);
        let mut unwritten = BTreeSet::new();
        if !absent.is_empty() {
            let code = program.code.as_ref().ok_or("varying")?;
            let reached = emulator_shader::reach::reachable(&code.0, &code.1, t.constant);
            unwritten = absent.clone();
            unwritten.retain(|&a| {
                let reads = |at: &usize| {
                    let all = &code.0.instructions;
                    all.binary_search_by_key(at, |i| i.0).is_ok_and(
                        |i| matches!(all[i].1.instr, Instr::Ipa { attr, .. } if attr == a),
                    )
                };
                reached.as_ref().is_none_or(|r| r.iter().any(reads))
            });
            if !unwritten.is_empty() {
                // Pixels that read one are often hidden, or decide not to.
                if program.unresolved.get() {
                    return Err("varying".into());
                }
                crate::layered::note("varying-marked");
            }
        }
        let mut flat = BTreeSet::new();
        let timer = crate::layered::phase("setup-textures");
        let levels = std::cell::OnceCell::new();
        // With the channels it reads as integers.
        let mut candidates: Vec<Result<(HostTexture, u16), &'static str>> =
            Vec::with_capacity(program.interface.textures.len());
        for ((&(handle, kind), &read_mask), reads) in program
            .interface
            .textures
            .iter()
            .zip(&program.interface.texture_masks)
            .zip(&program.interface.texture_reads)
        {
            let only = |first: &Image| {
                // A program that makes the levels of a texture one from another
                // has all of them bound, but reads a single one.
                let level = (kind == ImageKind::Plain && first.levels().nth(1).is_some())
                    .then(|| {
                        let levels = levels.get_or_init(|| {
                            let _timer = crate::layered::phase("reach-levels");
                            let code = program.code.as_ref()?;
                            let (listing, graph) = (&code.0, &code.1);
                            let all = program.level_reads.get_or_init(|| {
                                let names = |at: &usize| {
                                    let all = &listing.instructions;
                                    all.binary_search_by_key(at, |i| i.0).is_ok_and(|i| {
                                        emulator_shader::reach::names_level(all[i].1.instr)
                                    })
                                };
                                let reads = program.interface.texture_reads.iter();
                                let reads = reads.filter(|reads| reads.iter().any(names));
                                reads.flatten().copied().collect()
                            });
                            if all.is_empty() {
                                return None;
                            }
                            emulator_shader::reach::levels(listing, graph, t.constant, all)
                        });
                        let named = levels.as_ref()?.of(reads)?;
                        first.only_level(&named)
                    })
                    .flatten();
                if level.is_some() {
                    crate::layered::note("texture-one-level");
                    flat.insert((handle, kind));
                }
                level
            };
            let built = host_texture(
                t.texture,
                t.prepare,
                images,
                (handle, kind),
                read_mask,
                only,
            );
            candidates.push(built);
        }
        drop(timer);
        // A view that does not fit is only harmless if no pixel reads it.
        let mut marked = BTreeSet::new();
        if candidates.iter().any(|c| c.is_err()) {
            let reached = program
                .code
                .as_ref()
                .and_then(|code| emulator_shader::reach::reachable(&code.0, &code.1, t.constant));
            let reads = &program.interface.texture_reads;
            for ((built, reads), &(handle, kind)) in
                (candidates.iter_mut().zip(reads)).zip(&program.interface.textures)
            {
                let unread = reached.as_ref().is_some_and(|r| r.is_disjoint(reads));
                if built.is_err() && unread {
                    crate::layered::note("texture-unreached");
                    *built = Ok((HostTexture::unread(kind), 0));
                }
                // The pixels decide. Most programs that ask before they read
                // do not, and a mark tells if one does.
                let asks = || {
                    program.code.as_ref().is_some_and(|code| {
                        emulator_shader::reach::avoidable(&code.0, &code.1, t.constant, reads)
                    })
                };
                if built.is_err() && !program.unresolved.get() && asks() {
                    crate::layered::note("texture-marked");
                    marked.insert((handle, kind));
                    *built = Ok((HostTexture::unread(kind), 0));
                }
            }
        }
        let (textures, lanes): (Vec<_>, Vec<_>) = candidates
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .unzip();
        let integers: Integers = (interface.textures.iter().copied())
            .zip(lanes)
            .filter(|(_, lanes)| *lanes != 0)
            .collect();
        let whole_outputs = (interface.targets.iter().zip(&t.surfaces[..]))
            .filter(|(_, s)| s.format == crate::R8_UINT)
            .fold(0, |all, (target, _)| all | 1 << target);
        let program = if integers.is_empty()
            && whole_outputs == 0
            && marked.is_empty()
            && unwritten.is_empty()
            && flat.is_empty()
        {
            program.clone()
        } else {
            if !integers.is_empty() {
                crate::layered::note("texture-integers");
            }
            if whole_outputs != 0 {
                crate::layered::note("target-integers");
            }
            let variant = program.vary(Variation {
                integers,
                whole_outputs,
                marked,
                absent: unwritten,
                flat,
                word: 0,
            })?;
            if variant.rejected.get() {
                return Err("check-failed".into());
            }
            variant
        };
        Ok(Self {
            program,
            surfaces: t.surfaces.to_vec(),
            depth: t.depth,
            storage: t.storage.to_vec(),
            size,
            scissor,
            blends: t.blends.to_vec(),
            textures,
            constants,
            absent,
            vertices: vec![],
            corners: vec![],
            bounds: t.bounds,
            stage: None,
        })
    }
    /// Whether the device runs the guest's vertex program.
    pub fn has_stage(&self) -> bool {
        self.stage.is_some()
    }
    /// Leave the vertices of this pair of programs to the reference path,
    /// which can skip draws that cover nothing.
    pub fn refuse_stage(&self) {
        if self.has_stage() {
            self.program.rejected.set(true);
        }
    }
    /// Let the device run the vertices of the whole draw.
    fn attach(
        &mut self,
        stage: &Stage<'_>,
        global: &dyn Fn(u64, usize) -> Option<[u8; 16]>,
        images: &[View],
    ) -> Result<(), String> {
        let _timer = crate::layered::phase("device-vertices");
        let program = self.program.behind(stage).and_then(|p| {
            let failed = p.rejected.get();
            (!failed).then_some(p).ok_or("check-failed".to_owned())
        });
        // These reasons do not go away.
        let mut program = program.inspect_err(|_| {
            stage.refused.borrow_mut().insert(stage.key);
        })?;
        let (listing, graph, _) = stage.program;
        let refuse = |_: &_| _ = stage.refused.borrow_mut().insert(stage.key);
        // What each load finds, if that is the same for all vertices.
        let mut loaded = BTreeMap::new();
        if program.windows.is_none() && program.stage.as_ref().is_some_and(|i| !i.loads.is_empty())
        {
            let timer = crate::layered::phase("reach-loads");
            match emulator_shader::reach::loads(listing, graph, stage.constant, global) {
                Ok(found) => loaded = found,
                Err("load-address") => {
                    drop(timer);
                    program = self.program.open_windows(stage).inspect_err(refuse)?;
                }
                Err(reason) => return Err(reason.into()),
            }
        }
        let interface = program.stage.as_deref().ok_or("interface")?;
        let ids = stage.mesh.ids();
        let attributes = interface.inputs.len() + usize::from(interface.vertex_id.is_some());
        if ids.len().saturating_mul(4 * attributes.max(1)) > MAX_VERTEX_NUMBERS {
            return Err("too-many".into());
        }
        // The number comes after the others.
        debug_assert!((interface.vertex_id).is_none_or(|at| at as usize == interface.inputs.len()));
        let mut textures = vec![];
        for (&view, &mask) in interface.textures.iter().zip(&interface.texture_masks) {
            let _timer = crate::layered::phase("vertex-textures");
            let (texture, integers) =
                host_texture(stage.texture, stage.prepare, images, view, mask, |_| None)?;
            // Only fragment programs come in variants for the contents.
            if integers != 0 {
                refuse(&String::new());
                return Err("texture-integers".into());
            }
            textures.push(texture);
        }
        if !textures.is_empty() {
            crate::layered::note("vertices-read-textures");
        }
        let words = (stage.table)(stage.mesh, &interface.inputs, interface.vertex_id.is_some())
            .ok_or("fetch")?;
        let mut constants = BTreeMap::new();
        for &(bank, offset) in &interface.constants {
            let value = (stage.constant)(bank, offset).ok_or("constant")?;
            constants.insert((bank, offset), value);
        }
        let mut bytes = vec![];
        if let Some(windows) = &program.windows {
            let _timer = crate::layered::phase("vertex-windows");
            bytes = windows
                .fill(stage, interface, &words, global, &mut constants)
                .inspect_err(|reason| {
                    // Such a program will hardly ever do without the processor.
                    if reason.starts_with("range-") {
                        refuse(&String::new());
                    }
                })?;
        } else {
            for (at, i) in interface.loads.iter().zip(0..) {
                // Zero where no vertex can execute it.
                let words = loaded.get(at).copied().unwrap_or_default();
                for (word, lane) in words.into_iter().zip(0..) {
                    constants.insert((GLOBAL_BANK, 16 * i + 4 * lane), word);
                }
            }
        }
        let mut special = |word: VertexSpecial, bits: u32| {
            constants.insert((VERTEX_SPECIALS_BANK, 4 * word as u32), bits);
        };
        let factors = clip_factors(stage.viewport, self.size);
        if !factors.iter().all(|f| f.is_finite()) {
            return Err("position-range".into());
        }
        let scales = [
            VertexSpecial::ScaleX,
            VertexSpecial::OffsetX,
            VertexSpecial::ScaleY,
            VertexSpecial::OffsetY,
            VertexSpecial::ScaleZ,
            VertexSpecial::OffsetZ,
        ];
        for (word, factor) in scales.into_iter().zip(factors) {
            special(word, factor.to_bits());
        }
        special(VertexSpecial::Instance, stage.instance);
        if program.interface.front.is_some() {
            let front = stage.front.ok_or("front")?;
            special(VertexSpecial::Front, f32::from(u8::from(front)).to_bits());
        }
        // A vertex program that selects a layer is not one of these.
        special(VertexSpecial::Layer, 0f32.to_bits());
        crate::layered::note("device-vertices");
        crate::layered::add("device-vertices-run".into(), ids.len());
        self.stage = Some(DeviceVertices {
            words,
            attributes: attributes as u32,
            indices: stage.mesh.indices(),
            cull: stage.cull,
            clockwise: stage.clockwise,
            clamp: stage.clamp,
            constants,
            loaded: bytes,
            textures: textures.len() as u32,
        });
        // After those of the fragment program, as the pair counts them.
        self.textures.append(&mut textures);
        self.program = program;
        Ok(())
    }
    fn push(&mut self, t: &Triangle<'_>) -> Result<bool, String> {
        let program = t.program.as_ref().map_err(|e| format!("program-{e}"))?;
        if program.id != self.program.base
            || (t.surfaces, t.blends, t.depth, t.storage)
                != (&self.surfaces, &self.blends, self.depth, &self.storage)
        {
            return Err("mixed-state".into());
        }
        self.add(&Corners {
            exports: t.exports,
            viewport: t.viewport,
            window: t.window,
            bounds: t.bounds,
            primitive: t.primitive,
            layer: t.layer,
        })
    }
    fn add(&mut self, t: &Corners<'_>) -> Result<bool, String> {
        if self.vertices.len() > MAX_VERTEX_NUMBERS {
            return Err("vertices".into());
        }
        let program = self.program.clone();
        let [sx, sy, _, ox, oy, _] = t.viewport.map(f64::from);
        let size = self.size.map(f64::from);
        let mut corners = [[0.; 2]; 3];
        let mut polygon = Vec::with_capacity(3);
        for (vertex, corner) in t.exports.iter().zip(&mut corners) {
            let float = |a: u16| vertex.get(&a).map(|&b| f32::from_bits(b));
            let [x, y, w] = [0x70, 0x74, 0x7c].map(|a| float(a).map(f64::from));
            let (x, y, w) = (
                x.ok_or("position")?,
                y.ok_or("position")?,
                w.ok_or("position")?,
            );
            // A corner that is cut off has no place in the window.
            *corner = match t.window {
                Some(WindowDepth { clip, cut, .. }) if clip || cut.is_some() => [f64::NAN; 2],
                _ => [ox + sx * x / w, oy + sy * y / w],
            };
            let mut depths = [0.5 * w, 0.5 * w, w];
            if let Some(window) = t.window {
                let z = float(0x78).map(f64::from).ok_or("position")?;
                let depth = |[scale, bias]: [f64; 2]| scale * z + bias * w;
                depths[0] = window.cut.map_or(0., |(before, _)| depth(before));
                if window.used || window.clip {
                    depths[1] = depth(window.transform);
                }
            }
            let mut values = Vec::with_capacity(4 + 4 * program.interface.varyings.len());
            // Clip coordinates of a viewport that spans the whole surface.
            let clip = |scale: f64, bias: f64, v: f64, size: f64| {
                ((scale * v + bias * w) * 2. / size - w) as f32
            };
            let position = [
                clip(sx, ox, x, size[0]),
                clip(sy, oy, y, size[1]),
                0.,
                w as f32,
            ];
            if !position.iter().all(|v| v.is_finite()) {
                return Err("position-range".into());
            }
            values.extend(position);
            let varyings = program.interface.varyings.iter().zip(&program.components);
            for (&(location, flat), read) in varyings {
                if program.interface.front == Some(location) {
                    let front = *vertex.get(&crate::layered::FRONT).ok_or("varying")?;
                    let side = if front != 0 { 1. } else { 0. };
                    values.extend([side, 0., 0., 0.]);
                    continue;
                }
                if program.interface.primitive == Some(location) {
                    values.extend([t.primitive as f32, 0., 0., 0.]);
                    continue;
                }
                if program.interface.layer == Some(location) {
                    values.extend([t.layer as f32, 0., 0., 0.]);
                    continue;
                }
                for lane in 0..4 {
                    let attr = 0x80 + 16 * location + 4 * lane;
                    if read >> lane & 1 == 0 {
                        values.push(0.);
                        continue;
                    }
                    if self.absent.contains(&attr) {
                        values.push(0.);
                        continue;
                    }
                    let value = float(attr).filter(|v| v.is_finite()).ok_or("varying")?;
                    // The provoking vertex is unknown, so they have to agree.
                    let bits = Some(value.to_bits());
                    if flat && t.exports.iter().any(|v| v.get(&attr).copied() != bits) {
                        return Err("flat-varying".into());
                    }
                    values.push(value);
                }
            }
            polygon.push(Corner { depths, values });
        }
        if let Some((_, [near, far])) = t.window.and_then(|w| w.cut) {
            if near.is_finite() {
                polygon = cut(polygon, |c| c.depths[0] - near * c.depths[2]);
            }
            if far.is_finite() {
                polygon = cut(polygon, |c| far * c.depths[2] - c.depths[0]);
            }
        }
        // Pixels beyond the limits get the depth of the limit. That is not
        // linear, except on each side.
        let mut pieces = vec![];
        if let Some(window) = t.window.filter(|w| w.used && !w.clip) {
            let [near, far] = window.limit.unwrap_or([0., 1.]);
            let [near, far] = [near.max(0.), far.min(1.)];
            let within = |c: &Corner| {
                let [_, depth, w] = c.depths;
                ((near - 1e-6) * w..=(far + 1e-6) * w).contains(&depth)
            };
            if !polygon.iter().all(within) {
                corners = [[f64::NAN; 2]; 3];
                polygon = cut(polygon, |c| c.depths[2]);
                let mut below = cut(polygon.clone(), |c| near * c.depths[2] - c.depths[1]);
                let mut above = cut(polygon.clone(), |c| c.depths[1] - far * c.depths[2]);
                polygon = cut(polygon, |c| c.depths[1] - near * c.depths[2]);
                polygon = cut(polygon, |c| far * c.depths[2] - c.depths[1]);
                for (piece, limit) in [(&mut below, near), (&mut above, far)] {
                    for c in piece {
                        c.depths[1] = limit * c.depths[2];
                    }
                }
                // The device may divide with an error, and what was cleared to
                // the farthest depth is compared with exactly that.
                // That is no matter to never, less or equal, and always.
                let exact = |c: &Corner| c.values[3] == 1.;
                let strict = |f: u32| !matches!(f, 0 | 3 | 7);
                if above.len() > 2
                    && !above.iter().all(exact)
                    && self.depth.is_some_and(|d| strict(d.function))
                {
                    return Err("depth-limit".into());
                }
                pieces.extend([below, above]);
            }
            for c in polygon.iter_mut().chain(pieces.iter_mut().flatten()) {
                c.depths[1] = c.depths[1].clamp(0., c.depths[2].max(0.));
            }
        }
        pieces.push(polygon);
        for polygon in &mut pieces {
            for corner in polygon.iter_mut() {
                let [_, depth, w] = corner.depths;
                // The farthest depth has to be exactly that after a division.
                corner.values[2] = match depth == w {
                    true => corner.values[3],
                    false => depth as f32,
                };
                if !corner.values[2].is_finite() {
                    return Err("position-range".into());
                }
            }
            // Nothing may remain, or some triangles that share a corner.
            for i in 2..polygon.len() {
                for corner in [&polygon[0], &polygon[i - 1], &polygon[i]] {
                    self.vertices.extend(&corner.values);
                }
                self.corners.push(corners);
            }
        }
        let ([a, b, c, d], [e, f, g, h]) = (self.bounds, t.bounds);
        self.bounds = [a.min(e), b.min(f), c.max(g), d.max(h)];
        Ok(true)
    }
    /// Every surface and whether the draw writes it, with the depth last.
    pub fn attachments(&self) -> impl Iterator<Item = (&ColorClear, bool)> {
        let depth = self.depth.iter().map(|d| (&d.surface, d.writes()));
        self.surfaces.iter().map(|s| (s, true)).chain(depth)
    }
    /// Pixels to transfer: whole storage tiles, as far as the surface goes.
    pub fn region(&self) -> [u32; 4] {
        let [x0, y0, x1, y1] = self.bounds;
        let bytes = self.attachments().map(|(s, _)| s.pixel_bytes()).min();
        let (w, h) = (64 / bytes.unwrap_or(1), 8);
        [
            x0 / w * w,
            y0 / h * h,
            x1.next_multiple_of(w).min(self.size[0]),
            y1.next_multiple_of(h).min(self.size[1]),
        ]
    }
    /// At most one pixel is drawn. It reads before it writes, so that what it
    /// reads from its own target is known: the color before the draw.
    pub fn is_one_pixel(&self) -> bool {
        let [x0, y0, x1, y1] = self.bounds;
        x1 <= x0 + 1 && y1 <= y0 + 1
    }
    /// Whether the draw certainly replaces every pixel of the region.
    pub fn replaces(&self, region: [u32; 4]) -> bool {
        let blends =
            self.blends.iter().any(Option::is_some) || self.program.store_blend().is_some();
        if self.program.kills
            || blends
            || self.depth.is_some()
            || self.surfaces.is_empty()
            || !self.storage.is_empty()
            || self.stage.is_some()
            || self.scissored(region)
        {
            return false;
        }
        let [x0, y0, x1, y1] = region.map(f64::from);
        match self.corners[..] {
            [t] => {
                let centers = [x0 + 0.5, x1 - 0.5]
                    .into_iter()
                    .flat_map(|x| [[x, y0 + 0.5], [x, y1 - 0.5]]);
                let side = |a: [f64; 2], b: [f64; 2], p: [f64; 2]| {
                    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
                };
                let area = side(t[0], t[1], t[2]);
                centers.into_iter().all(|p| {
                    (0..3).all(|i| {
                        side(t[i], t[(i + 1) % 3], p) * area.signum() > 1e-3 * area.abs().sqrt()
                    })
                })
            }
            [t, u] => {
                // Two halves of an axis-aligned rectangle around the region.
                let all = || t.iter().chain(&u);
                let edge = |axis: usize, f: fn(f64, f64) -> f64| {
                    all().map(|p| p[axis]).reduce(f).unwrap_or(f64::NAN)
                };
                let [l, r] = [edge(0, f64::min), edge(0, f64::max)];
                let [top, bottom] = [edge(1, f64::min), edge(1, f64::max)];
                // Bit n is corner n; opposite corners add up to three.
                let set = |t: &[[f64; 2]; 3]| {
                    t.iter().try_fold(0u8, |m, &[x, y]| {
                        let x = (x == l || x == r).then_some(u8::from(x == r))?;
                        let y = (y == top || y == bottom).then_some(u8::from(y == bottom))?;
                        Some(m | 1 << (x + 2 * y))
                    })
                };
                let missing = [&t, &u].map(|t| {
                    set(t)
                        .filter(|m| m.count_ones() == 3)
                        .map(|m| (15 - m).trailing_zeros())
                });
                let halves = matches!(missing, [Some(a), Some(b)] if a + b == 3);
                halves && l <= x0 && r >= x1 && top <= y0 && bottom >= y1
            }
            _ => false,
        }
    }
    fn scissored(&self, [x0, y0, x1, y1]: [u32; 4]) -> bool {
        let [l, t, r, b] = self
            .surfaces
            .first()
            .or(self.depth.as_ref().map(|d| &d.surface))
            .map_or(self.scissor, |s| s.rect);
        l > x0 || t > y0 || r < x1 || b < y1
    }
    /// Contents of every constant binding. `whole` reads a complete bank of
    /// one of the guest's stages.
    pub fn banks(
        &self,
        mut whole: impl FnMut(u8, u8) -> Result<Vec<u8>, &'static str>,
    ) -> Result<Vec<Vec<u8>>, &'static str> {
        const VERTEX: u8 = 0;
        const FRAGMENT: u8 = 4;
        let interface = &self.program.interface;
        let mut stages = vec![(
            FRAGMENT,
            &interface.banks,
            &interface.dynamic_banks,
            &self.constants,
        )];
        if let (Some(i), Some(s)) = (self.program.stage.as_deref(), &self.stage) {
            stages.push((VERTEX, &i.banks, &i.dynamic_banks, &s.constants));
        }
        let mut contents = vec![];
        for (stage, banks, dynamic, constants) in stages {
            for &bank in banks {
                if let (WINDOW_BANK, VERTEX, Some(s)) = (bank, stage, &self.stage) {
                    contents.push(s.loaded.clone());
                    continue;
                }
                if dynamic.contains(&bank) {
                    contents.push(whole(stage, bank)?);
                    continue;
                }
                let mut bytes = vec![];
                for (&(_, offset), value) in constants.range((bank, 0)..=(bank, u32::MAX)) {
                    bytes.resize(offset as usize, 0);
                    bytes.extend(value.to_le_bytes());
                }
                contents.push(bytes);
            }
        }
        Ok(contents)
    }
    /// Images of earlier draws that this one samples.
    pub fn images(&self) -> impl Iterator<Item = &Rc<HostImage>> {
        let all = self.textures.iter().flat_map(|t| &t.images);
        all.filter(|i| !i.is_loaded())
    }
    /// Run the draw on the device.
    pub fn run(
        &self,
        targets: &[Rc<HostImage>],
        depth: Option<&HostImage>,
        storage: &[Vec<Rc<HostImage>>],
        region: [u32; 4],
        banks: &[Vec<u8>],
        load: bool,
        count: bool,
    ) -> Result<(), &'static str> {
        let targets: Vec<&HostImage> = targets.iter().map(|i| &**i).collect();
        let storage_layers: Vec<Vec<&HostImage>> = storage
            .iter()
            .map(|g| g.iter().map(|i| &**i).collect())
            .collect();
        let storage_targets: Vec<HostStorageTarget<'_>> = storage_layers
            .iter()
            .zip(&self.storage)
            .map(|(layers, g)| HostStorageTarget {
                layers,
                size: [g.layers[0].width, g.layers[0].height],
            })
            .collect();
        let blends: Vec<_> = match !self.program.interface.stores.is_empty() {
            true => vec![self.program.store_blend(); targets.len()],
            false => self.blends.iter().map(|b| b.map(Blend::host)).collect(),
        };
        let draw = HostDraw {
            program: &self.program,
            targets: &targets,
            storage: &storage_targets,
            size: self.size,
            depth: self.depth.zip(depth).map(|(d, image)| HostDepth {
                image,
                function: d.function,
                write: d.write,
                stencil: d.stencil.map(|s| s.host()),
            }),
            region,
            scissor: self.scissor,
            blends: &blends,
            vertices: &self.vertices,
            geometry: self.stage.as_ref().map(DeviceVertices::host),
            banks,
            textures: &self.textures,
            load,
            count,
        };
        let before = crate::survey::before(&draw);
        let result = with_device(|d| d.draw(&draw));
        crate::survey::after(&draw, before, result.err());
        if count && result.is_ok() {
            COUNTED.set(true);
        }
        if let Err("device-program") = result {
            self.program.rejected.set(true);
        }
        if let Err("device-depth-filter") = result {
            // From now on such views get their depths as floats.
            DEPTHS_UNFILTERED.set(true);
        }
        if result.is_ok() && self.program.marks() {
            MARKED.with_borrow_mut(|m| {
                m.insert(self.program.id, self.program.clone());
            });
        }
        result
    }
}

/// How far the device is from the reference on one draw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Difference {
    /// Pixels changed by either of them.
    changed: u64,
    /// Pixels further apart than rounding and filtering explain.
    wrong: u64,
    /// Pixels that only agree as [`packed_pair`].
    packed: u64,
    largest: f32,
}
impl Difference {
    /// The two may disagree about pixels along edges.
    fn acceptable(self) -> bool {
        self.wrong <= 16 + self.changed / 50
    }
}
impl Pending {
    /// Whether this draw should also run on the reference path. The first
    /// draws of a program are often blank, so some later ones are included.
    pub fn check_due(&self) -> bool {
        let n = self.program.draws.get();
        self.program.draws.set(n.saturating_add(1));
        #[cfg(test)]
        return tests::MODE.get() == tests::Mode::Checked;
        #[cfg(not(test))]
        return CHECKS.get()
            && matches!(n, 0 | 4 | 40 | 400)
            && DEVICE.with_borrow(|d| d.as_ref().is_some_and(|d| d.compares()));
    }
    /// Compare the device's rows of the surface `index` with the reference
    /// result. `parts` holds bytes of every surface from before the draw, each
    /// with their offset. A program that fails is not used again.
    pub fn check(
        &self,
        index: usize,
        region: [u32; 4],
        parts: &[(usize, &[u8])],
        reference: &crate::layered::Raster,
        rows: &[u8],
    ) -> Result<bool, &'static str> {
        let surface = self.surfaces.get(index).ok_or("check-range")?;
        let &(base, before) = parts.get(index).ok_or("check-range")?;
        let after = self.expected(index, parts, reference)?;
        self.judge(surface, region, base, [before, &after], rows)
    }
    /// How the device's rows of a part of the surface `index` compare with the
    /// reference, for a survey. It has no consequences.
    pub fn compare(
        &self,
        index: usize,
        part: [u32; 4],
        parts: &[(usize, &[u8])],
        reference: &crate::layered::Raster,
        rows: &[u8],
    ) -> Result<String, &'static str> {
        let surface = self.surfaces.get(index).ok_or("check-range")?;
        let &(base, before) = parts.get(index).ok_or("check-range")?;
        let format = HostFormat::target(surface.format).ok_or("format")?;
        let after = self.expected(index, parts, reference)?;
        let mut old = vec![0; rows.len()];
        let mut expected = vec![0; rows.len()];
        untile(surface, part, base, before, &mut old);
        untile(surface, part, base, &after, &mut expected);
        let found = difference(format, &old, &expected, rows);
        Ok(format!(
            "wrong={} of={} largest={:.3} {}",
            found.wrong,
            found.changed,
            found.largest,
            crate::survey::sides(format, &old, &expected, rows)
        ))
    }
    /// Stored bytes of the surface `index` after the reference's draw.
    fn expected(
        &self,
        index: usize,
        parts: &[(usize, &[u8])],
        reference: &crate::layered::Raster,
    ) -> Result<Vec<u8>, &'static str> {
        let surface = self.surfaces.get(index).ok_or("check-range")?;
        let &(base, before) = parts.get(index).ok_or("check-range")?;
        // Where the bytes of each surface start and end.
        let places = self.surfaces.iter().zip(parts).map(|(s, (base, bytes))| {
            let start = s.address.0 + *base as u64;
            (start, start + bytes.len() as u64)
        });
        let mut after = before.to_vec();
        let start = surface.address.0 + base as u64;
        let at = |address: u64, length: usize| {
            let at = usize::try_from(address.checked_sub(start)?).ok()?;
            at.checked_add(length)
                .filter(|e| *e <= before.len())
                .map(|e| at..e)
        };
        // Layers may follow each other directly, so a run can cross them.
        let end = start + before.len() as u64;
        for (address, bytes) in &reference.runs {
            let (from, to) = (*address, address + bytes.len() as u64);
            let inside = |(start, end): (u64, u64)| to.min(end).saturating_sub(from.max(start));
            if places.clone().map(inside).sum::<u64>() != to - from {
                return Err("check-range");
            }
            let (a, b) = (from.max(start), to.min(end));
            if a < b {
                let part = (a - from) as usize..(b - from) as usize;
                after[(a - start) as usize..(b - start) as usize].copy_from_slice(&bytes[part]);
            }
        }
        for (address, values, plan) in &reference.blended {
            let stride = plan.pixel_bytes();
            let length = values.len() / 16 * stride;
            let Some(range) = at(*address, length) else {
                // It has to be all in another one then.
                let to = address + length as u64;
                match places
                    .clone()
                    .any(|(start, end)| start <= *address && to <= end)
                {
                    true => continue,
                    false => return Err("check-range"),
                }
            };
            for (dst, src) in after[range]
                .chunks_exact_mut(stride)
                .zip(values.chunks_exact(16))
            {
                let word =
                    |i: usize| u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]]);
                let value = plan.apply_bytes([word(0), word(4), word(8), word(12)], dst);
                dst.copy_from_slice(&value.ok_or("check-blend")?[..stride]);
            }
        }
        Ok(after)
    }
    /// Whether a survey wants to compare this draw with the reference, if it
    /// turns out to be interesting.
    pub fn surveyed(&self, first: &HostImage, region: [u32; 4]) -> bool {
        let geometry = self.stage.as_ref().map(DeviceVertices::host);
        let triangles = geometry.map(|g| g.indices.len() / 3);
        let object = triangles.is_some() && self.depth.is_some_and(|d| d.write);
        crate::survey::wants(&self.program, first, region, self.size, triangles, object)
    }
    /// [`Self::check`] for the depth attachment.
    pub fn check_depth(
        &self,
        region: [u32; 4],
        base: usize,
        before: &[u8],
        reference: &crate::layered::Raster,
        rows: &[u8],
    ) -> Result<bool, &'static str> {
        let Attached {
            surface, function, ..
        } = self.depth.ok_or("check-range")?;
        let start = surface.address.0 + base as u64;
        let shift = crate::depth::packed_shift(surface.format);
        let mut after = before.to_vec();
        // The results of a draw to depth alone are still to be tested.
        let untested = reference.depth;
        let runs = if untested {
            &reference.runs
        } else {
            &reference.depth_runs
        };
        for (address, bytes) in runs {
            let at = address.checked_sub(start).ok_or("check-range")? as usize;
            let stored = after.get_mut(at..at + bytes.len()).ok_or("check-range")?;
            if !untested {
                stored.copy_from_slice(bytes);
                continue;
            }
            for (old, new) in stored.chunks_exact_mut(4).zip(bytes.chunks_exact(4)) {
                let prior = u32::from_le_bytes([old[0], old[1], old[2], old[3]]);
                let value = f32::from_le_bytes([new[0], new[1], new[2], new[3]]);
                let word = crate::depth::store(function, shift, value, prior);
                old.copy_from_slice(&word.unwrap_or(prior).to_le_bytes());
            }
        }
        self.judge(&surface, region, base, [before, &after], rows)
    }
    /// Compare rows of a storage target layer with stored runs and maxima.
    pub fn check_storage(
        &self,
        group: usize,
        layer: usize,
        base: usize,
        before: &[u8],
        reference: &crate::layered::Raster,
        rows: &[u8],
    ) -> Result<bool, &'static str> {
        let g = self.storage.get(group).ok_or("check-range")?;
        let surface = g.layers.get(layer).ok_or("check-range")?;
        let start = surface.address.0 + base as u64;
        let end = start + before.len() as u64;
        let mut after = before.to_vec();
        for (address, bytes) in &reference.runs {
            let (from, to) = (*address, address + bytes.len() as u64);
            let (a, b) = (from.max(start), to.min(end));
            if a < b {
                let part = (a - from) as usize..(b - from) as usize;
                after[(a - start) as usize..(b - start) as usize].copy_from_slice(&bytes[part]);
            }
        }
        for (addr, value) in reference.maxima.entries() {
            if addr >= start && addr + 4 <= end {
                let at = (addr - start) as usize;
                let old = u32::from_le_bytes(after[at..at + 4].try_into().unwrap());
                after[at..at + 4].copy_from_slice(&old.max(value).to_le_bytes());
            }
        }
        let region = surface.rect;
        if g.format == HostFormat::R32f {
            let mut old = vec![0; rows.len()];
            let mut expected = vec![0; rows.len()];
            untile(surface, region, base, before, &mut old);
            untile(surface, region, base, &after, &mut expected);
            let mut changed = 0u64;
            let mut wrong = 0u64;
            for ((o, e), f) in old
                .chunks_exact(4)
                .zip(expected.chunks_exact(4))
                .zip(rows.chunks_exact(4))
            {
                if o != e || o != f {
                    changed += 1;
                    wrong += u64::from(e != f);
                }
            }
            let found = Difference {
                changed,
                wrong,
                packed: 0,
                largest: if wrong > 0 { 1. } else { 0. },
            };
            let good = found.acceptable();
            #[cfg(test)]
            assert!(good, "{found:?} R32f storage {region:?}");
            return Ok(good);
        }
        self.judge_with(g.format, surface, region, base, [before, &after], rows)
    }
    /// Compare rows of the device with stored bytes.
    fn judge(
        &self,
        surface: &ColorClear,
        region: [u32; 4],
        base: usize,
        sides: [&[u8]; 2],
        rows: &[u8],
    ) -> Result<bool, &'static str> {
        let format = HostFormat::target(surface.format).ok_or("format")?;
        self.judge_with(format, surface, region, base, sides, rows)
    }
    fn judge_with(
        &self,
        format: HostFormat,
        surface: &ColorClear,
        region: [u32; 4],
        base: usize,
        [before, after]: [&[u8]; 2],
        rows: &[u8],
    ) -> Result<bool, &'static str> {
        let mut old = vec![0; rows.len()];
        let mut expected = vec![0; rows.len()];
        untile(surface, region, base, before, &mut old);
        untile(surface, region, base, after, &mut expected);
        let mut found = rows.to_vec();
        for rows in [&mut old, &mut expected, &mut found] {
            crate::depth::to_host(surface.format, rows);
        }
        let rows_of_device = found;
        let found = difference(format, &old, &expected, &rows_of_device);
        let good = found.acceptable();
        #[cfg(test)]
        assert!(good, "{found:?} {format:?} {region:?}");
        crate::layered::note_text(format!(
            "accel-check-{}-p{}-{format:?}{}-{}-of-{}-max-{:.3}{}",
            if good { "good" } else { "bad" },
            self.program.id,
            if self.blends.iter().any(Option::is_some) {
                "-blend"
            } else {
                ""
            },
            found.wrong,
            found.changed,
            found.largest,
            match found.packed {
                0 => String::new(),
                n => format!("-packed-{n}"),
            },
        ));
        if !good {
            self.program.rejected.set(true);
            self.describe_wrong(format, [&old, &expected, &rows_of_device]);
        }
        Ok(good)
    }
    /// What a program that came out wrong is made of, and one of its pixels,
    /// for the report. The cause can only be found on the device that has it.
    fn describe_wrong(&self, format: HostFormat, rows: [&[u8]; 3]) {
        let id = self.program.id;
        let (core, extended) = operations(&self.program.fragment);
        let list = |all: BTreeSet<u32>| {
            let all: Vec<_> = all.iter().map(u32::to_string).collect();
            all.join(".")
        };
        // Pieces, as a statistic has a limited length.
        for (kind, all) in [("core", list(core)), ("math", list(extended))] {
            for (i, part) in all.as_bytes().chunks(120).enumerate() {
                let part = String::from_utf8_lossy(part);
                crate::layered::note_text(format!("accel-wrong-p{id}-{kind}{i}-{part}"));
            }
        }
        let interface = &self.program.interface;
        for (kind, _) in interface.textures.iter().map(|t| (t.1, t.0)) {
            crate::layered::note_text(format!("accel-wrong-p{id}-texture-{kind:?}"));
        }
        crate::layered::note_text(format!(
            "accel-wrong-p{id}-loads-{}-varyings-{}-kills-{}-depth-{}-stencil-{}-blends-{}",
            interface.loads.len(),
            self.program.locations.len(),
            self.program.kills,
            self.depth.is_some(),
            self.depth.is_some_and(|d| d.stencil.is_some()),
            self.blends.iter().flatten().count(),
        ));
        let n = format.bytes();
        let [old, expected, found] = rows.map(|r| r.chunks_exact(n));
        let pixels = old.zip(expected).zip(found);
        // Pixels the check objects to, from the middle, away from edges.
        let wrong: Vec<_> = pixels
            .filter(|((old, a), b)| difference(format, old, a, b).wrong != 0)
            .collect();
        for part in [2, 3, 5] {
            let Some(((old, a), b)) = wrong.get(wrong.len() / part) else {
                break;
            };
            let hex = |v: &[u8]| v.iter().map(|b| format!("{b:02x}")).collect::<String>();
            let (old, a, b) = (hex(old), hex(a), hex(b));
            crate::layered::note_text(format!("accel-wrong-p{id}-was-{old}-want-{a}-got-{b}"));
        }
    }
}
/// The numbers of the instructions a SPIR-V module uses, and of those it uses
/// from the extended set.
fn operations(module: &[u32]) -> (BTreeSet<u32>, BTreeSet<u32>) {
    const EXTENDED: u32 = 12;
    let (mut core, mut extended) = (BTreeSet::new(), BTreeSet::new());
    let mut rest = module.get(5..).unwrap_or_default();
    while let Some(&first) = rest.first() {
        let length = (first >> 16) as usize;
        let Some(words) = rest.get(..length.max(1)) else {
            break;
        };
        core.insert(first & 0xffff);
        if first & 0xffff == EXTENDED {
            extended.extend(words.get(4));
        }
        rest = &rest[words.len()..];
    }
    (core, extended)
}
fn difference(format: HostFormat, old: &[u8], expected: &[u8], found: &[u8]) -> Difference {
    let n = format.bytes();
    let mut out = Difference {
        changed: 0,
        wrong: 0,
        packed: 0,
        largest: 0.,
    };
    // Depths of whole objects are often closer to each other than this.
    let limit = match format {
        _ if format.is_depth() => 1e-3,
        // One step of the five bits that blue has.
        HostFormat::Rgb11f => 1. / 32.,
        _ => 0.02,
    };
    let pixels = old.chunks_exact(n).zip(expected.chunks_exact(n));
    for ((old, a), b) in pixels.zip(found.chunks_exact(n)) {
        if old == a && old == b {
            continue;
        }
        out.changed += 1;
        let far = channels(format, a)
            .into_iter()
            .zip(channels(format, b))
            .map(|(a, b)| {
                if a.to_bits() == b.to_bits() || a.is_nan() && b.is_nan() {
                    0.
                } else {
                    // Relative beyond one, where only floats can be.
                    let d = (a - b).abs() / a.abs().max(b.abs()).max(1.);
                    if d.is_nan() {
                        1.
                    } else {
                        d
                    }
                }
            })
            .fold(0f32, f32::max);
        if far > limit && format == HostFormat::Rgba8 && same_packed_pair(a, b) {
            out.packed += 1;
            continue;
        }
        out.largest = out.largest.max(far);
        out.wrong += u64::from(far > limit);
    }
    out
}
/// Two 12-bit numbers that a program spread over three bytes: eight bits of the
/// first, its other four with four of the second, and eight of the second.
fn packed_pair(pixel: &[u8]) -> [i32; 2] {
    let [a, b, c] = [0, 1, 2].map(|i| pixel.get(i).copied().map_or(0, i32::from));
    [a << 4 | b >> 4, (b & 15) << 8 | c]
}
/// How far apart such numbers may be, of 4096. The chip of a phone got up to
/// five from the same arithmetic.
const PACKED_STEPS: u32 = 16;
/// Whether both numbers are only a few steps apart. A carry between the bytes
/// makes such neighbours look far apart, although only the rounding differs.
fn same_packed_pair(a: &[u8], b: &[u8]) -> bool {
    let [x, y] = [packed_pair(a), packed_pair(b)];
    (0..2).all(|i| x[i].abs_diff(y[i]) <= PACKED_STEPS) && a.get(3) == b.get(3)
}
/// Stored channels as numbers, in storage order.
fn channels(format: HostFormat, pixel: &[u8]) -> [f32; 4] {
    use crate::fragment_texture::expand;
    let word = |i: usize| {
        pixel
            .get(4 * i..4 * i + 4)
            .map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    };
    let half = |i: usize| {
        let bits = pixel
            .get(2 * i..2 * i + 2)
            .map_or(0, |b| u32::from(u16::from_le_bytes([b[0], b[1]])));
        let value = expand(bits & 0x7fff, 10);
        if bits & 0x8000 != 0 {
            -value
        } else {
            value
        }
    };
    match format {
        HostFormat::Depth24Stencil8 => {
            let [depth, stencil] = [word(0) & 0xff_ffff, word(0) >> 24];
            [depth as f32 / 16_777_215., stencil as f32 / 255., 0., 0.]
        }
        HostFormat::R32f | HostFormat::Rg32f | HostFormat::Rgba32f | HostFormat::Depth32f => {
            std::array::from_fn(|i| f32::from_bits(word(i)))
        }
        HostFormat::R16f | HostFormat::Rg16f | HostFormat::Rgba16f => std::array::from_fn(half),
        HostFormat::Rgb11f => {
            let w = word(0);
            [
                expand(w & 0x7ff, 6),
                expand(w >> 11 & 0x7ff, 6),
                expand(w >> 22, 5),
                0.,
            ]
        }
        HostFormat::Rgb10a2 => {
            let w = word(0);
            std::array::from_fn(|i| match i {
                3 => (w >> 30) as f32 / 3.,
                _ => (w >> (10 * i) & 1023) as f32 / 1023.,
            })
        }
        _ => std::array::from_fn(|i| f32::from(pixel.get(i).copied().unwrap_or(0)) / 255.),
    }
}

/// Visit every contiguous piece of a region: offset in the surface, offset in
/// the packed rows, and length.
fn pieces(surface: &ColorClear, region: [u32; 4], mut visit: impl FnMut(usize, usize, usize)) {
    let [x0, y0, x1, y1] = region;
    let bytes = surface.pixel_bytes();
    let (left, right) = ((x0 * bytes) as usize, (x1 * bytes) as usize);
    let row = right - left;
    for (i, y) in (y0..y1).enumerate() {
        let packed = i * row;
        let Some(gobs) = surface.block_height else {
            visit(surface.draw_offset(x0, y) as usize, packed, row);
            continue;
        };
        // Along a row only the block column and the sector change.
        let start = surface.draw_offset(0, y) as usize;
        let column = (64 * 8 * gobs * surface.block_depth) as usize;
        let line = (y % 8) as usize;
        let sector = |s: usize| crate::depth::offset(4 * s, line) - crate::depth::offset(0, line);
        let sectors = [0, 1, 2, 3].map(sector);
        let mut at = left;
        while at < right {
            let end = (at / 16 * 16 + 16).min(right);
            let offset = start + at / 64 * column + sectors[at % 64 / 16] + at % 16;
            visit(offset, packed + at - left, end - at);
            at = end;
        }
    }
}
/// Packed rows of a region from surface bytes that start at `base`.
pub(crate) fn untile(
    surface: &ColorClear,
    region: [u32; 4],
    base: usize,
    stored: &[u8],
    out: &mut [u8],
) {
    pieces(surface, region, |s, p, n| {
        out[p..p + n].copy_from_slice(&stored[s - base..s - base + n]);
    });
}
pub(crate) fn tile(
    surface: &ColorClear,
    region: [u32; 4],
    base: usize,
    rows: &[u8],
    out: &mut [u8],
) {
    pieces(surface, region, |s, p, n| {
        out[s - base..s - base + n].copy_from_slice(&rows[p..p + n]);
    });
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum Mode {
        /// Compare every draw with the reference path.
        Checked,
        /// As outside of tests, with results that stay on the device.
        Lazy,
        /// Fetch every result at once and keep no image.
        Eager,
    }
    thread_local! {
        pub(crate) static MODE: Cell<Mode> =
            Cell::new(match std::env::var_os("EMU_DRAW_LAZY") {
                Some(_) => Mode::Lazy,
                None => Mode::Checked,
            });
    }
    #[test]
    fn searches_are_known_by_every_answer() {
        use {Answer::*, Question::*};
        let ranges = |n: u64| Rc::new(Ranges::from([(8, (n, n + 16))]));
        let mut all = Searches::default();
        let asked = |a: u32, b: u32| {
            [
                (Constant(2, 0), Word(Some(a))),
                (Attribute(0x2fc), Limits(Some((0, b)))),
            ]
        };
        for (a, b) in [(1, 5), (1, 6), (2, 5)] {
            all.learn(&asked(a, b), ranges((10 * a + b).into()));
        }
        let find = |all: &Searches, a, b| {
            all.look(|question| match question {
                Constant(2, 0) => Word(a),
                Attribute(0x2fc) => Limits(Some((0, b))),
                _ => panic!("{question:?}"),
            })
        };
        for (a, b) in [(1, 5), (1, 6), (2, 5)] {
            assert_eq!(find(&all, Some(a), b), Some(ranges((10 * a + b).into())));
        }
        for (a, b) in [(Some(2), 6), (Some(3), 5), (None, 5)] {
            assert_eq!(find(&all, a, b), None);
        }
        // The same answers cannot lead to another question.
        all.learn(&[(Constant(2, 4), Word(None))], ranges(0));
        assert_eq!(find(&all, Some(1), 5), None);
        // What is known has an end, and what comes after it is kept.
        for a in 0..2 * Searches::MAX as u32 {
            all.learn(&asked(a, 1), ranges(a.into()));
            assert!(all.steps.len() <= Searches::MAX);
            assert_eq!(find(&all, Some(a), 1), Some(ranges(a.into())));
        }
        // Without a question there is one answer.
        let mut fixed = Searches::default();
        fixed.learn(&[], ranges(3));
        assert_eq!(fixed.find(|_| panic!()), Some(ranges(3)));
        // It goes on where that helps, and ends where it does not.
        for _ in 0..1000 {
            assert!(fixed.find(|_| panic!()).is_some() && fixed.pays());
        }
        let mut new = Searches::default();
        let mut tries = 0;
        while new.pays() {
            assert!(new.find(|_| Word(Some(tries))).is_none());
            new.learn(&[(Constant(2, 0), Word(Some(tries + 1000)))], ranges(0));
            tries += 1;
        }
        assert_eq!(tries, 256);
    }
    #[test]
    fn vertices_go_along_once_and_in_order() {
        let compact = |triangles: &[[u32; 3]]| {
            let mesh = crate::meshes::Mesh::new(triangles.to_vec());
            (mesh.ids().to_vec(), mesh.indices().to_vec())
        };
        let (ids, indices) = compact(&[[7, 5, 6], [6, 5, 8]]);
        assert_eq!(ids, [5, 6, 7, 8]);
        assert_eq!(indices, [2, 0, 1, 1, 0, 3]);
        // With gaps, up to the highest number there is.
        let (ids, indices) = compact(&[[u32::MAX, 2, 40], [40, 2, 2]]);
        assert_eq!(ids, [2, 40, u32::MAX]);
        assert_eq!(indices, [2, 0, 1, 1, 0, 0]);
        assert_eq!(compact(&[]), (vec![], vec![]));
    }
    #[test]
    fn clip_factors_keep_the_place_in_the_window() {
        // A viewport of the whole surface changes nothing but the depth.
        let whole = clip_factors([640., 360., 0.5, 640., 360., 0.5], [1280, 720]);
        assert_eq!(whole, [1., 0., 1., 0., 0.5, 0.5]);
        // Part of it, with y upwards.
        let viewport = [100f32, -50., 1., 300., 200., 0.];
        let [a, b, c, d, ..] = clip_factors(viewport, [800, 400]);
        for [x, y] in [[-1f32, -1.], [0., 0.5], [1., 1.]] {
            let window = [x * 100. + 300., y * -50. + 200.];
            let host = [(x * a + b + 1.) * 400., (y * c + d + 1.) * 200.];
            for (p, q) in window.into_iter().zip(host) {
                assert!((p - q).abs() < 1e-3, "{window:?} {host:?}");
            }
        }
    }
    /// Draws through `EMU_DRAW_RUN`, a build of tools/draw-run, so that every
    /// layered draw test is also a comparison with a Vulkan device.
    struct External {
        tool: std::ffi::OsString,
        child: Option<std::process::Child>,
        next: u64,
        /// Texture keys of the last draw, which are not used again.
        old: Vec<u64>,
    }
    pub(crate) fn external_device() -> Option<Box<dyn Accelerator>> {
        let tool = std::env::var_os("EMU_DRAW_RUN")?;
        Some(Box::new(External {
            tool,
            child: None,
            next: 1,
            old: vec![],
        }))
    }
    impl Drop for External {
        fn drop(&mut self) {
            if let Some(mut child) = self.child.take() {
                drop(child.stdin.take());
                let _ = child.wait();
            }
        }
    }
    fn word(out: &mut Vec<u8>, v: u32) {
        out.extend(v.to_le_bytes());
    }
    impl External {
        fn start(&mut self, operation: u32, image: &HostImage, region: [u32; 4]) -> Vec<u8> {
            let mut retired = std::mem::take(&mut self.old);
            retired.extend(resident::retired_images());
            let mut out = vec![];
            word(&mut out, operation);
            word(&mut out, retired.len() as u32);
            for id in retired.into_iter().chain([image.id]) {
                out.extend(id.to_le_bytes());
            }
            word(&mut out, image.format as u32);
            image
                .size
                .into_iter()
                .chain(region)
                .for_each(|v| word(&mut out, v));
            out
        }
        fn send(&mut self, request: &[u8], rows: &mut [u8]) -> Result<u64, &'static str> {
            use std::{
                io::{Read, Write},
                process::{Command, Stdio},
            };
            let tool = &self.tool;
            let child = self.child.get_or_insert_with(|| {
                Command::new(tool)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap()
            });
            child.stdin.as_mut().unwrap().write_all(request).unwrap();
            let from = child.stdout.as_mut().unwrap();
            let mut head = [0; 12];
            from.read_exact(&mut head).unwrap();
            from.read_exact(rows).unwrap();
            let [a, b, c, d, passed @ ..] = head;
            match u32::from_le_bytes([a, b, c, d]) & 0xff {
                0 => Ok(u64::from_le_bytes(passed)),
                2 => Err("device-limit"),
                3 => Err("device-format"),
                5 => Err("device-depth-filter"),
                code => panic!("device code {code}"),
            }
        }
    }
    impl Accelerator for External {
        fn upload(
            &mut self,
            image: &HostImage,
            region: [u32; 4],
            rows: &[u8],
        ) -> Result<(), &'static str> {
            let mut out = self.start(1, image, region);
            word(&mut out, rows.len() as u32);
            out.extend(rows);
            self.send(&out, &mut []).map(|_| ())
        }
        fn fill(
            &mut self,
            image: &HostImage,
            region: [u32; 4],
            texel: &[u8],
            mask: u32,
        ) -> Result<(), &'static str> {
            let mut out = self.start(5, image, region);
            word(&mut out, texel.len() as u32);
            out.extend(texel);
            word(&mut out, mask);
            self.send(&out, &mut []).map(|_| ())
        }
        fn copy(
            &mut self,
            from: &HostImage,
            to: &HostImage,
            region: [u32; 4],
        ) -> Result<(), &'static str> {
            let mut out = self.start(8, to, region);
            out.extend(from.id.to_le_bytes());
            self.send(&out, &mut []).map(|_| ())
        }
        fn read(
            &mut self,
            image: &HostImage,
            region: [u32; 4],
            rows: &mut [u8],
        ) -> Result<(), &'static str> {
            let mut out = self.start(2, image, region);
            word(&mut out, rows.len() as u32);
            self.send(&out, rows).map(|_| ())
        }
        fn marks(&mut self, words: &mut [u32; 256]) -> Result<(), &'static str> {
            let mut out = self.start(4, &HostImage::size_only([1, 1]), [0, 0, 1, 1]);
            word(&mut out, 1024);
            let mut bytes = [0; 1024];
            self.send(&out, &mut bytes)?;
            for (word, b) in words.iter_mut().zip(bytes.chunks_exact(4)) {
                *word = u32::from_le_bytes(b.try_into().unwrap());
            }
            Ok(())
        }
        fn passed(&mut self) -> Result<u64, &'static str> {
            let mut out = self.start(6, &HostImage::size_only([1, 1]), [0, 0, 1, 1]);
            word(&mut out, 0);
            self.send(&out, &mut [])
        }
        fn forget_passed(&mut self) -> Result<(), &'static str> {
            let mut out = self.start(7, &HostImage::size_only([1, 1]), [0, 0, 1, 1]);
            word(&mut out, 0);
            self.send(&out, &mut []).map(|_| ())
        }
        fn draw(&mut self, d: &HostDraw<'_>) -> Result<(), &'static str> {
            // The header has the images of the draw in its place.
            let size = HostImage::size_only(d.size);
            let mut out = self.start(0, &size, d.region);
            out.extend(d.program.id.to_le_bytes());
            let mut words = vec![];
            for part in [&d.program.vertex, &d.program.fragment] {
                words.push(part.len() as u32);
                words.extend(part);
            }
            let outputs = d.program.locations.len() as u32;
            if let Some(g) = &d.geometry {
                assert!(d.vertices.is_empty());
                words.push(g.attributes.max(1) - 1);
                words.push(g.words.len() as u32);
                words.extend(g.words);
                words.extend([outputs + 1, g.cull, g.clockwise.into(), g.clamp.into()]);
                words.push(g.textures);
                words.push(g.indices.len() as u32);
                words.extend(g.indices);
            } else {
                words.push(outputs);
                words.push(d.vertices.len() as u32);
                words.extend(d.vertices.iter().map(|v| v.to_bits()));
                words.extend([0; 6]);
            }
            let named = |i: &HostImage| {
                let [w, h] = i.size;
                [i.id as u32, (i.id >> 32) as u32, i.format as u32, w, h]
            };
            words.push(d.targets.len() as u32);
            words.extend(d.targets.iter().flat_map(|i| named(i)));
            words.push(d.depth.is_some().into());
            if let Some(z) = d.depth {
                words.extend(named(z.image));
                words.extend([z.function, z.write.into(), z.stencil.is_some().into()]);
                words.extend(z.stencil.map_or([0; 7], |s| {
                    let [a, b, c] = s.operations;
                    let masks = [s.compare_mask, s.write_mask];
                    [a, b, c, s.function, s.reference, masks[0], masks[1]]
                }));
            }
            words.extend(d.scissor);
            assert_eq!(d.blends.len(), d.targets.len());
            let blends = d.blends.iter().map(|b| b.map_or(0, HostBlend::pack));
            words.extend(blends.chain([0; 4]).take(4));
            words.extend([d.load, d.count, d.program.marks()].map(u32::from));
            words.extend([
                d.banks.len() as u32,
                d.textures.len() as u32,
                d.storage.len() as u32,
            ]);
            words.into_iter().for_each(|v| word(&mut out, v));
            for bank in d.banks {
                word(&mut out, bank.len() as u32);
                out.extend(bank);
            }
            for t in d.textures {
                let key = t.images.first().map_or(self.next, |i| i.id);
                if t.images.is_empty() {
                    self.next += 1;
                    self.old.push(key);
                }
                out.extend(key.to_le_bytes());
                [
                    t.format as u32,
                    t.size[0],
                    t.size[1],
                    t.layers,
                    t.levels,
                    t.kind as u32,
                ]
                .into_iter()
                .chain(t.swizzle.map(|s| s as u32))
                .chain(t.sampler.wrap.map(|w| w as u32))
                .chain([t.sampler.linear.into(), t.sampler.linear_mips.into()])
                .chain(t.sampler.lod.map(f32::to_bits))
                .chain([(!t.images.is_empty()).into(), t.sampler.reduction.into()])
                .for_each(|v| word(&mut out, v));
                for image in &t.images {
                    out.extend(image.id.to_le_bytes());
                }
                for level in &t.texels {
                    word(&mut out, level.len() as u32);
                    out.extend(&**level);
                }
            }
            for s in d.storage {
                word(&mut out, s.layers.len() as u32);
                word(&mut out, s.size[0]);
                word(&mut out, s.size[1]);
                for layer in s.layers {
                    out.extend(layer.id.to_le_bytes());
                }
            }
            let result = self.send(&out, &mut []).map(|_| ());
            println!(
                "device draw {:?}x{} depth {:?} stencil {:?} {:?} images {}",
                d.targets.iter().map(|t| t.format).collect::<Vec<_>>(),
                d.targets.len(),
                d.depth.map(|z| (z.image.format, z.function, z.write)),
                d.depth.and_then(|z| z.stencil),
                d.region,
                d.textures.iter().map(|t| t.images.len()).sum::<usize>()
            );
            result
        }
    }
    #[test]
    fn differences_are_counted_only_where_something_changed() {
        let f = |old: &[u8], a: &[u8], b: &[u8]| difference(HostFormat::Rgba8, old, a, b);
        let old = [9; 8];
        assert_eq!(f(&old, &old, &old).changed, 0);
        let near = f(
            &old,
            &[9, 9, 9, 9, 100, 0, 0, 0],
            &[9, 9, 9, 9, 101, 0, 0, 0],
        );
        assert_eq!((near.changed, near.wrong), (1, 0));
        // A pixel only one of them covers.
        assert_eq!(f(&old, &old, &[200; 8]).wrong, 2);
        let nan = f32::NAN.to_le_bytes();
        let one = 1f32.to_le_bytes();
        let d = |a, b| difference(HostFormat::R32f, &[0; 4], a, b).wrong;
        assert_eq!((d(&nan, &nan), d(&nan, &one), d(&one, &one)), (0, 1, 0));
        assert_eq!(channels(HostFormat::R16f, &0xc000u16.to_le_bytes())[0], -2.);
        assert_eq!(
            channels(HostFormat::Rgb11f, &(15u32 << 27).to_le_bytes())[2],
            1.
        );
        assert!(!Difference {
            changed: 1000,
            wrong: 37,
            largest: 1.,
            packed: 0,
        }
        .acceptable());
    }
    #[test]
    fn neighbours_among_packed_pairs_agree() {
        let f = |format, a: u32, b: u32| {
            let found = difference(format, &[1; 4], &a.to_be_bytes(), &b.to_be_bytes());
            (found.wrong, found.packed)
        };
        let rgba = HostFormat::Rgba8;
        // One step of the second number carries into the byte in the middle,
        // and one of the first is sixteen steps of that byte.
        assert_eq!(f(rgba, 0x1234ffff, 0x123500ff), (0, 1));
        assert_eq!(f(rgba, 0x120fffff, 0x120effff), (0, 0));
        assert_eq!(f(rgba, 0x1234_80ff, 0x1244_80ff), (0, 1));
        assert_eq!(f(rgba, 0x12f4_80ff, 0x1304_80ff), (0, 1));
        assert_eq!(f(rgba, 0x1234_80ff, 0x1244_81ff), (0, 1));
        // As far as they may be, too far, another alpha, and the same bytes in another format.
        assert_eq!(f(rgba, 0x1234_80ff, 0x12b4_80ff), (0, 1));
        assert_eq!(f(rgba, 0x1234_80ff, 0x13b4_80ff), (1, 0));
        assert_eq!(f(rgba, 0x1234_80ff, 0x1244_80fe), (1, 0));
        assert_eq!(f(HostFormat::Bgra8, 0x1234_80ff, 0x1244_80ff), (1, 0));
    }
    pub(crate) fn surface(format: u32, block_height: Option<u32>) -> ColorClear {
        let bytes = HostFormat::target(format).unwrap().bytes() as u32;
        ColorClear {
            address: crate::GpuVa(0),
            width: 150,
            height: 70,
            format,
            rect: [0, 0, 150, 70],
            block_height,
            storage_height: 70,
            pitch: (150 * bytes).next_multiple_of(64),
            block_depth: 1,
            slice: 0,
            color: [0; 4],
            mask: 15,
            encode_srgb: false,
        }
    }
    fn pending(surface: ColorClear, corners: Vec<[[f64; 2]; 3]>, kills: bool) -> Pending {
        Pending {
            program: Rc::new(HostProgram {
                id: 1,
                fragment: vec![],
                vertex: vec![],
                locations: vec![],
                interface: Interface::default(),
                code: None,
                form: Form::Bound,
                base: 1,
                variants: RefCell::default(),
                mark: 0,
                unresolved: Rc::default(),
                level_reads: Default::default(),
                components: vec![],
                kills,
                draws: Cell::new(0),
                rejected: Cell::new(false),
                stage: None,
                windows: None,
                pairs: RefCell::default(),
            }),
            surfaces: vec![surface],
            depth: None,
            storage: vec![],
            size: [surface.width, surface.height],
            scissor: surface.rect,
            blends: vec![None],
            textures: vec![],
            constants: BTreeMap::new(),
            absent: BTreeSet::new(),
            vertices: vec![],
            corners,
            bounds: [3, 5, 140, 61],
            stage: None,
        }
    }
    #[test]
    fn a_region_moves_every_pixel_between_tiles_and_rows() {
        for format in [crate::RGBA8_UNORM, crate::R8_UNORM, crate::RGBA32_FLOAT] {
            for block_height in [Some(1), Some(4)] {
                let s = surface(format, block_height);
                let region = pending(s, vec![], false).region();
                let bytes = s.pixel_bytes() as usize;
                let whole = ColorClear { rect: region, ..s };
                let runs = whole.runs().unwrap();
                let base = runs.iter().map(|r| r.0).min().unwrap() as usize;
                let end = runs.iter().map(|r| r.0 as usize + r.1).max().unwrap();
                let stored: Vec<u8> = (base..end).map(|i| (i * 7 + i / 253) as u8).collect();
                let [x0, y0, x1, y1] = region;
                let row = (x1 - x0) as usize * bytes;
                let mut rows = vec![0; row * (y1 - y0) as usize];
                untile(&s, region, base, &stored, &mut rows);
                let mut written = vec![false; stored.len()];
                for y in y0..y1 {
                    for x in x0..x1 {
                        let from = s.draw_offset(x, y) as usize - base;
                        let to = (y - y0) as usize * row + (x - x0) as usize * bytes;
                        assert_eq!(stored[from..from + bytes], rows[to..to + bytes], "{x} {y}");
                        written[from..from + bytes].fill(true);
                    }
                }
                let mut back = vec![0; stored.len()];
                tile(&s, region, base, &rows, &mut back);
                for (i, written) in written.into_iter().enumerate() {
                    assert_eq!(back[i], if written { stored[i] } else { 0 });
                }
            }
        }
    }
    /// Devices refuse any other number or size of pieces.
    #[test]
    fn textures_nothing_reads_have_all_their_texels() {
        for (kind, layers, pieces) in [
            (ImageKind::Plain, 1, 1),
            (ImageKind::Array, 1, 1),
            (ImageKind::Volume, 1, 1),
            (ImageKind::Cube, 6, 1),
        ] {
            let t = HostTexture::unread(kind);
            assert_eq!((t.kind, t.layers, t.levels), (kind, layers, 1));
            assert_eq!(t.texels.len(), pieces);
            assert!(t.texels.iter().all(|p| p.len() == 4 * layers as usize));
        }
    }
    #[test]
    fn only_certain_full_coverage_skips_the_old_pixels() {
        let s = surface(crate::RGBA8_UNORM, Some(1));
        let (w, h) = (150., 70.);
        let quad = vec![[[0., 0.], [w, 0.], [0., h]], [[w, 0.], [w, h], [0., h]]];
        let covers = |corners: &[[[f64; 2]; 3]], kills| {
            pending(s, corners.to_vec(), kills).replaces([0, 0, 150, 70])
        };
        assert!(covers(&quad, false));
        assert!(!covers(&quad, true));
        assert!(!covers(&quad[..1], false));
        // Twice the same half, or halves along different diagonals.
        assert!(!covers(&[quad[0], quad[0]], false));
        assert!(!covers(&[quad[0], [[0., 0.], [w, 0.], [w, h]]], false));
        let short = quad
            .iter()
            .map(|t| t.map(|[x, y]| [x, y.min(h - 1.)]))
            .collect::<Vec<_>>();
        assert!(!covers(&short, false));
        for order in [[0, 1, 2], [2, 1, 0]] {
            let big = [[0., 0.], [2. * w, 0.], [0., 2. * h]];
            assert!(covers(&[order.map(|i| big[i])], false));
        }
        let mut cut = pending(s, quad, false);
        cut.surfaces[0].rect = [0, 0, 149, 70];
        assert!(!cut.replaces([0, 0, 150, 70]));
    }
    #[test]
    fn the_vertex_program_is_valid() {
        let Some(tool) = std::env::var_os("PATH").and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("spirv-val"))
                .find(|f| f.exists())
        }) else {
            return;
        };
        for locations in [&[][..], &[0], &[3, 7, 1]] {
            let bytes: Vec<u8> = passthrough(locations)
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect();
            let path = std::env::temp_dir().join(format!(
                "accel-{}-{}.spv",
                std::process::id(),
                locations.len()
            ));
            std::fs::write(&path, bytes).unwrap();
            let out = std::process::Command::new(&tool)
                .args(["--target-env", "vulkan1.0"])
                .arg(&path)
                .output()
                .unwrap();
            std::fs::remove_file(&path).unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
}
