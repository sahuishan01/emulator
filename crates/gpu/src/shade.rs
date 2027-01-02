//! Fragment shading for one triangle: sixteen pixels at a time, and for large
//! triangles in row bands over several threads.
//!
//! Workers only see [`Frozen`] inputs. A pixel that needs anything else stops
//! its band; the calling thread then resolves that input through the launch's
//! ordinary bounded, pinned reads and the band resumes at the same pixel. Any
//! other failure abandons the attempt, and the caller shades sequentially,
//! which reports the exact refusal.
use crate::blend::Blend;
use crate::depth::{DepthTest, FragmentDepth};
use crate::fragment_texture::{FragmentScope, FragmentTarget, Image};
use crate::layered::Weights;
use crate::layered::{note, note_text, FlatLayer, Projection};
use crate::stencil::Outcome;
use crate::ColorClear;
use emulator_shader::batch::{lanes, Batch, BatchEnvironment, Detail, Lanes, Mask, Program, LANES};
use emulator_shader::exec::{Environment, ExecError};
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Deref;
use std::sync::{Arc, Mutex};

/// Instructions one triangle may execute over all of its fragments.
/// A full-screen pass is one triangle, so this allows about 2,000 per pixel.
pub(crate) const STEP_BUDGET: usize = 4_000_000_000;
/// Instructions one pixel may execute. Loops over many samples need far more
/// than the program's length; a program that never exits still stops here.
pub(crate) const PIXEL_STEPS: usize = 65_536;
const ROWS: u32 = 8;
/// Smaller triangles cost less than starting the threads.
const MIN_PIXELS: u64 = 4096;

pub(crate) enum ImageRef<'a> {
    Shared(Arc<Image>),
    Frozen(&'a Image),
}
impl Deref for ImageRef<'_> {
    type Target = Image;
    fn deref(&self) -> &Image {
        match self {
            Self::Shared(image) => image,
            Self::Frozen(image) => image,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Miss {
    Constant(u8, u32),
    Image(u16, Option<u32>),
    /// Identity of an image level whose texels are not loaded yet.
    Level(usize),
    Global(u64, usize),
}
#[derive(Default)]
pub(crate) struct Frozen {
    pub constants: HashMap<(u8, u32), u32>,
    pub images: BTreeMap<(u16, Option<u32>), Arc<Image>>,
    pub globals: HashMap<(u64, usize), [u8; 16]>,
}

/// Pixel results before they are ordered by address.
#[derive(Default)]
pub(crate) struct Out {
    pub samples: Vec<(u64, [u8; 16])>,
    /// For every target after the first in the order of [`Emit::others`].
    pub others: Vec<Vec<(u64, [u8; 16])>>,
    /// Address, values, equation and slot of the target.
    pub blend: Vec<(u64, [u32; 4], Blend, u8)>,
    pub early: usize,
    pub passed: u64,
    /// Depths of the passed pixels if [`Emit::keep_depth`] asks for them.
    pub depths: Vec<([u32; 2], u32)>,
    /// Pixels whose stencil can change, in any order.
    pub stencils: Vec<([u32; 2], Outcome)>,
    /// Surface operations in the order sequential shading performs them.
    pub writes: Vec<Write>,
}
/// One surface operation of a fragment, applied after all of them have run.
#[derive(Clone, Copy)]
pub(crate) enum Write {
    Store(u32, [u32; 3], [u32; 4]),
    Max(u32, [u32; 3], u32),
}
/// Surface operations and the lanes that issued them.
pub(crate) type Log = RefCell<Vec<(usize, Write)>>;
/// Surface operations one triangle may keep.
const WRITES: usize = 1 << 22;
impl Out {
    fn append(&mut self, mut other: Self) {
        self.samples.append(&mut other.samples);
        let count = self.others.len().max(other.others.len());
        self.others.resize_with(count, Vec::new);
        for (all, more) in self.others.iter_mut().zip(&mut other.others) {
            all.append(more);
        }
        self.blend.append(&mut other.blend);
        self.writes.append(&mut other.writes);
        self.depths.append(&mut other.depths);
        self.stencils.append(&mut other.stencils);
        self.early += other.early;
        self.passed += other.passed;
    }
}

/// A color target after the first.
pub(crate) struct Output {
    pub slot: u8,
    pub surface: ColorClear,
    pub blend: Option<Blend>,
    pub results: [usize; 4],
    pub channels: usize,
}
/// How a finished fragment's registers become attachment bytes.
pub(crate) struct Emit {
    pub discard_values: bool,
    /// Depth is written besides color.
    pub keep_depth: bool,
    pub results: [usize; 4],
    pub channels: usize,
    pub depth: Option<FragmentDepth>,
    pub fixed_depth: bool,
    pub others: Vec<Output>,
    pub color: Option<ColorClear>,
    pub blend: Option<Blend>,
}
impl Emit {
    pub fn push(
        &self,
        register: impl Fn(usize) -> u32,
        window_z: impl FnOnce() -> Option<u32>,
        [x, y]: [u32; 2],
        out: &mut Out,
    ) -> Result<(), &'static str> {
        out.passed += 1;
        if self.keep_depth {
            let z = window_z().ok_or("index-z")?;
            if !(0.0..=1.0).contains(&f32::from_bits(z)) {
                return Err("pixel-depth-range");
            }
            out.depths.push(([x, y], z));
            // Only a draw without color attachment has a depth to export.
            return self.color(register, [x, y], out);
        }
        if self.discard_values {
            return Ok(());
        }
        let finite = |v: &[u32]| v.iter().all(|&v| f32::from_bits(v).is_finite());
        let values = self.results.map(&register);
        let floats = self.color.is_none_or(|c| c.takes_floats());
        if floats && !finite(&values[..self.channels]) {
            return Err("pixel-nonfinite");
        }
        if let Some(z) = self.depth {
            let value = if self.fixed_depth {
                window_z().ok_or("index-z")?
            } else {
                values[0]
            };
            if !(0.0..=1.0).contains(&f32::from_bits(value)) {
                return Err("pixel-depth-range");
            }
            let mut bytes = [0u8; 16];
            bytes[..4].copy_from_slice(&value.to_le_bytes());
            out.samples.push((z.address.0 + z.offset(x, y), bytes));
            return Ok(());
        }
        self.color(register, [x, y], out)
    }
    fn color(
        &self,
        register: impl Fn(usize) -> u32,
        [x, y]: [u32; 2],
        out: &mut Out,
    ) -> Result<(), &'static str> {
        if self.discard_values {
            return Ok(());
        }
        let finite = |v: &[u32]| v.iter().all(|&v| f32::from_bits(v).is_finite());
        let values = self.results.map(&register);
        let floats = self.color.is_none_or(|c| c.takes_floats());
        if floats && !finite(&values[..self.channels]) {
            return Err("pixel-nonfinite");
        }
        out.others.resize_with(self.others.len(), Vec::new);
        for (output, samples) in self.others.iter().zip(&mut out.others) {
            let mut surface = output.surface;
            surface.color = output.results.map(&register);
            if surface.takes_floats() && !finite(&surface.color[..output.channels]) {
                return Err("dual-nonfinite");
            }
            let addr = surface
                .address
                .0
                .checked_add(surface.draw_offset(x, y))
                .ok_or("dual-address")?;
            if let Some(plan) = output.blend {
                out.blend.push((addr, surface.color, plan, output.slot));
            } else {
                samples.push((addr, surface.fragment_bytes().ok_or("dual-format")?));
            }
        }
        let mut surface = match self.color {
            Some(surface) => surface,
            None if !self.others.is_empty() => return Ok(()),
            None => return Err("target"),
        };
        surface.color = values;
        let addr = surface
            .address
            .0
            .checked_add(surface.draw_offset(x, y))
            .ok_or("address")?;
        if let Some(plan) = self.blend {
            out.blend.push((addr, values, plan, 0));
        } else {
            out.samples
                .push((addr, surface.fragment_bytes().ok_or("format")?));
        }
        Ok(())
    }
}

pub(crate) struct Job<'a> {
    pub program: &'a Program,
    pub exports: &'a [crate::layered::Exports; 3],
    pub projection: &'a Projection,
    pub test: Option<&'a DepthTest>,
    /// The triangle uses the stencil test of back faces.
    pub back: bool,
    pub early: bool,
    pub kills: bool,
    /// Keep surface operations in [`Out::writes`] rather than refuse them.
    pub stores: bool,
    /// Shade whole quads, because a texture's level depends on neighbours.
    pub quads: bool,
    pub primitive: u32,
    pub layer: u32,
    pub target: Option<FragmentTarget>,
    pub bounds: [u32; 4],
    pub emit: &'a Emit,
}

struct Band {
    next: [u32; 2],
    end: u32,
    spent: usize,
    out: Out,
}
enum Stop {
    Miss(Miss),
    /// Why these pixels cannot be shaded together.
    Failed(&'static str),
}
/// The form of an instruction, without its registers and handles. Each name is
/// kept for good, and there are few of them.
pub(crate) fn instruction_reason(instr: &emulator_shader::maxwell::Instr) -> &'static str {
    static NAMES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let text = format!("{instr:?}");
    let (name, fields) = text.split_once(" {").unwrap_or((&text, ""));
    let mut reason = format!("shade-instruction-{name}");
    for field in fields.trim_end_matches('}').split(", ") {
        let Some((key, value)) = field.split_once(": ") else {
            continue;
        };
        let form = matches!(
            key.trim(),
            "top" | "tex_type" | "kind" | "mask" | "dc" | "aoffi" | "blod" | "ndv" | "op" | "size"
        );
        if form {
            reason += &format!("-{}-{}", key.trim(), value.trim());
        }
    }
    let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(known) = names.get(reason.as_str()) {
        return known;
    }
    let name: &'static str = Box::leak(reason.into_boxed_str());
    names.insert(name);
    name
}
fn refusal(error: ExecError) -> Stop {
    Stop::Failed(match error {
        ExecError::Unsupported { instr, .. } => instruction_reason(&instr),
        ExecError::Constant { .. } => "shade-constant",
        ExecError::Attribute { .. } => "shade-attribute",
        ExecError::Texture { .. } => "shade-texture",
        ExecError::Condition { .. } => "shade-condition",
        ExecError::StepBudget => "shade-steps",
        ExecError::IndirectTarget { .. } => "shade-branch",
        _ => "shade-program",
    })
}

/// Where running fragments read everything but their interpolants.
pub(crate) struct Inputs<'a, 'i> {
    pub global: &'a dyn Fn(u64, usize) -> Option<[u8; 16]>,
    pub textures: &'a dyn Fn(u16, Option<u32>) -> Option<ImageRef<'i>>,
    pub prepare: &'a dyn Fn(&Image) -> Option<()>,
    pub read: &'a dyn Fn(u8, u32) -> Option<u32>,
    /// Set when an input exists but is not frozen yet.
    pub missed: Option<&'a Cell<Option<Miss>>>,
}

/// Up to sixteen covered pixels waiting to run together, in drawing order.
struct Group {
    count: usize,
    pixels: [[u32; 2]; LANES],
    /// Lanes that are pixels of the triangle, not just neighbours of one.
    real: Mask,
    accepted: Mask,
    weights: Weights,
    /// Early rejections counted before the first of these pixels.
    early: usize,
    outcomes: [Outcome; LANES],
    /// Stencil updates collected before the first of these pixels.
    stencils: usize,
}
struct GroupEnvironment<'a, 'i> {
    job: &'a Job<'a>,
    inputs: &'a Inputs<'a, 'i>,
    group: &'a Group,
    lanes: [OnceCell<FlatLayer<'a, 'i>>; LANES],
    log: &'a Log,
}
impl BatchEnvironment for GroupEnvironment<'_, '_> {
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.inputs.read)(bank, offset)
    }
    fn helpers(&self) -> Option<Mask> {
        self.job.quads.then_some(!self.group.real)
    }
    fn lane(&self, lane: usize) -> &dyn Environment {
        let pixel = self.group.pixels[lane];
        FragmentScope::select(self.job.target, pixel);
        self.lanes[lane].get_or_init(|| FlatLayer {
            global: Some(self.inputs.global),
            maximum: None,
            store: None,
            log: self.job.stores.then_some((self.log, lane)),
            textures: Some(self.inputs.textures),
            primitive: Some(self.job.primitive),
            prepare: Some(self.inputs.prepare),
            pixel,
            layer: self.job.layer,
            perspective: Some(
                self.job
                    .projection
                    .perspective(self.job.exports, self.group.weights.map(|w| w[lane])),
            ),
            read: self.inputs.read,
            missed: self.inputs.missed,
        })
    }
    fn interpolation(&self, attr: u16, flat: bool, centroid: bool, mask: Mask) -> Option<Lanes> {
        let out = self.input(attr, flat, centroid, mask);
        if out.is_none() {
            let words = self.job.exports.each_ref().map(|v| v.get(&attr));
            let why = match words {
                [Some(a), Some(b), Some(c)] if flat && (a != b || a != c) => "differs",
                [Some(_), Some(_), Some(_)] => "range",
                [None, None, None] => "absent",
                _ => "partly-absent",
            };
            let kind = if flat { "flat" } else { "smooth" };
            note_text(format!("refused-input-{attr:x}-{kind}-{why}"));
        }
        out
    }
    fn texture_2d(
        &self,
        handle: u16,
        uv: [&Lanes; 2],
        detail: Detail,
        offset: Option<&Lanes>,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        // Every lane uses the same view, so it is only looked up once.
        let image = (self.inputs.textures)(handle, None)?;
        // What a neighbour samples outside the triangle is never seen, except
        // for the step it contributes to a level of detail.
        let real = self.group.real;
        let near = |i: usize| uv.iter().all(|v| f32::from_bits(v[i]).abs() < 256.);
        let active = mask;
        let mask = lanes(mask)
            .filter(|&i| real >> i & 1 != 0 || near(i))
            .fold(0, |m, i| m | 1 << i);
        // Unless neighbours read each other's registers.
        if mask != active && self.job.program.shuffles() {
            note("shade-shuffle-far-neighbour");
            return None;
        }
        let lod = match detail {
            Detail::Level(lod) => lod,
            Detail::Bias(bias) => {
                if lanes(mask).any(|i| !f32::from_bits(bias[i]).is_finite()) {
                    note("shade-bias-nonfinite");
                    return None;
                }
                if image.level(1).is_some() {
                    if !self.job.quads {
                        return None;
                    }
                    if lanes(active).any(|i| active >> (i & !3) & 0xf != 0xf) {
                        note("assumed-partial-quad");
                    }
                    let mut lod = image.quad_levels(uv, mask);
                    for (lod, bias) in lod.iter_mut().zip(bias) {
                        *lod += f32::from_bits(*bias);
                    }
                    let lod = lod.map(f32::to_bits);
                    return image.sample_lanes(uv, offset, &lod, mask, self.inputs.prepare, &|i| {
                        self.select(i)
                    });
                }
                (self.inputs.prepare)(&image)?;
                let out = image.filter_lanes(uv, offset, mask, &|i| self.select(i))?;
                return Some(out.map(|v| v.map(f32::to_bits)));
            }
        };
        image.sample_lanes(uv, offset, lod, mask, self.inputs.prepare, &|i| {
            self.select(i)
        })
    }
    fn texel_2d(&self, handle: u16, xy: [&Lanes; 2], mask: Mask) -> Option<[Lanes; 4]> {
        let image = (self.inputs.textures)(handle, None)?;
        (self.inputs.prepare)(&image)?;
        image.fetch_lanes(xy, mask, &|i| self.select(i))
    }
    fn texture_array_2d(
        &self,
        handle: u16,
        layer: &Lanes,
        uv: [&Lanes; 2],
        detail: Detail,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        if let Detail::Bias(bias) = detail {
            if lanes(mask).any(|i| !f32::from_bits(bias[i]).is_finite()) {
                return None;
            }
            let first = mask.trailing_zeros() as usize;
            let image = (self.inputs.textures)(handle, Some(layer[first]))?;
            if image.level(1).is_some() {
                if !self.job.quads || lanes(mask).any(|i| layer[i] != layer[first]) {
                    return None;
                }
                let real = self.group.real;
                let near = |i: usize| uv.iter().all(|v| f32::from_bits(v[i]).abs() < 256.);
                let active = mask;
                let mask = lanes(mask)
                    .filter(|&i| real >> i & 1 != 0 || near(i))
                    .fold(0, |m, i| m | 1 << i);
                if mask != active && self.job.program.shuffles() {
                    return None;
                }
                let mut lod = image.quad_levels(uv, mask);
                for (lod, b) in lod.iter_mut().zip(bias) {
                    *lod += f32::from_bits(*b);
                }
                let lod = lod.map(f32::to_bits);
                return image.sample_lanes(uv, None, &lod, mask, self.inputs.prepare, &|i| {
                    self.select(i)
                });
            }
        }
        emulator_shader::batch::gather(mask, |i| {
            self.select(i);
            let image = (self.inputs.textures)(handle, Some(layer[i]))?;
            let uv = uv.map(|v| f32::from_bits(v[i]));
            if matches!(detail, Detail::Level(_)) && image.level(1).is_some() {
                return image.sample_with(uv, [0; 2], 0., self.inputs.prepare);
            }
            if image.level(1).is_some() {
                return None;
            }
            image.sample_with(uv, [0; 2], 0., self.inputs.prepare)
        })
    }
    fn texture_3d(
        &self,
        handle: u16,
        uvw: [&Lanes; 3],
        bias: Option<&Lanes>,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        if bias.is_some_and(|b| lanes(mask).any(|i| !f32::from_bits(b[i]).is_finite())) {
            return None;
        }
        let image = (self.inputs.textures)(handle, None)?;
        (self.inputs.prepare)(&image)?;
        image.sample_volume_lanes(uvw, mask, &|i| self.select(i))
    }
    fn texture_cube(
        &self,
        handle: u16,
        direction: [&Lanes; 3],
        lod: &Lanes,
        mask: Mask,
    ) -> Option<[Lanes; 4]> {
        let image = (self.inputs.textures)(handle, None)?;
        image.sample_cube_lanes(direction, lod, mask, self.inputs.prepare, &|i| {
            self.select(i)
        })
    }
}
impl GroupEnvironment<'_, '_> {
    fn input(&self, attr: u16, flat: bool, centroid: bool, mask: Mask) -> Option<Lanes> {
        // A covered center is the only sample, so centroid makes no difference.
        if flat || attr % 4 != 0 || !matches!(attr, 0x78 | 0x7c | 0x80..=0x27c) {
            let mut out = [0; LANES];
            for i in lanes(mask) {
                out[i] = self.lane(i).interpolation(attr, flat, centroid)?;
            }
            return Some(out);
        }
        // Neighbours can lie where the triangle has no finite values.
        let real = mask & self.group.real;
        let values = self.job.interpolate(&self.group.weights, attr, real);
        values.filter(|_| real != 0 || self.job.quads)
    }
    fn select(&self, lane: usize) {
        FragmentScope::select(self.job.target, self.group.pixels[lane]);
    }
}

impl Job<'_> {
    /// None unless every lane in `mask` is finite.
    fn interpolate(&self, weights: &Weights, attr: u16, mask: Mask) -> Option<Lanes> {
        let corners = Projection::corners(self.exports, attr)?;
        let out = self.projection.interpolate_lanes(corners, weights, attr);
        lanes(mask)
            .all(|i| f32::from_bits(out[i]).is_finite())
            .then_some(out)
    }

    /// Run the waiting pixels. On a miss the band is left as if none had run.
    fn finish(
        &self,
        inputs: &Inputs,
        band: &mut Band,
        batch: &mut Batch,
        group: &mut Group,
    ) -> Result<(), Stop> {
        let count = std::mem::take(&mut group.count);
        if count == 0 {
            return Ok(());
        }
        let log = Log::default();
        let env = GroupEnvironment {
            log: &log,
            job: self,
            inputs,
            group,
            lanes: [const { OnceCell::new() }; LANES],
        };
        let all = Mask::MAX >> (LANES - count);
        let _own = FragmentScope::enter(self.target, group.pixels[0]);
        let mut left = STEP_BUDGET.saturating_sub(band.spent);
        let result = batch.run(self.program, &env, all, PIXEL_STEPS, &mut left);
        if let Some(m) = inputs.missed.and_then(Cell::take) {
            // These pixels run again in full.
            band.next = group.pixels[0];
            band.out.early = group.early;
            band.out.stencils.truncate(group.stencils);
            return Err(Stop::Miss(m));
        }
        let discarded = result.map_err(refusal)? & group.real;
        if discarded != 0 && !self.kills {
            return Err(Stop::Failed("undeclared-discard"));
        }
        band.spent = STEP_BUDGET - left;
        // A lane keeps its own order, and earlier pixels come first. Discarding
        // does not undo what a fragment stored before.
        let mut log = log.take();
        log.sort_by_key(|w| w.0);
        if band.out.writes.len() + log.len() > WRITES {
            return Err(Stop::Failed("shade-writes"));
        }
        band.out.writes.extend(log.into_iter().map(|w| w.1));
        if let Some(face) = self.test.and_then(|t| t.stencil(self.back)) {
            let kept = lanes(group.real & !discarded).map(|i| (group.pixels[i], group.outcomes[i]));
            let changed = kept.filter(|&(_, outcome)| face.changes(outcome));
            band.out.stencils.extend(changed);
        }
        for i in lanes(group.accepted & !discarded) {
            let z = || {
                let z = self.interpolate(&group.weights, 0x78, 1 << i)?[i];
                Some(self.projection.stored_depth(z))
            };
            self.emit
                .push(
                    |r| batch.register(r as u8)[i],
                    z,
                    group.pixels[i],
                    &mut band.out,
                )
                .map_err(Stop::Failed)?;
        }
        Ok(())
    }

    fn shade(&self, inputs: &Inputs, band: &mut Band, batch: &mut Batch) -> Result<(), Stop> {
        let [x0, _, x1, _] = self.bounds;
        let mut group = Group {
            count: 0,
            pixels: [[0; 2]; LANES],
            real: 0,
            accepted: 0,
            weights: [[0.; LANES]; 3],
            early: 0,
            outcomes: [Outcome::Pass; LANES],
            stencils: 0,
        };
        if self.quads {
            return self.shade_quads(inputs, band, batch, group);
        }
        let mut row: Weights = [[0.; LANES]; 3];
        while band.next[1] < band.end {
            let y = band.next[1];
            let mut x = band.next[0];
            while x < x1 {
                let mut covered = self.projection.sample_row(x, y, &mut row);
                if x1 - x < LANES as u32 {
                    covered &= (1 << (x1 - x)) - 1;
                }
                let (accepted, outcomes) = self.test_row(&row, [x, y], covered)?;
                for i in lanes(covered) {
                    let pass = accepted >> i & 1;
                    if self.early && pass == 0 {
                        self.reject([x + i as u32, y], outcomes[i], &mut band.out);
                        continue;
                    }
                    let n = group.count;
                    if n == 0 {
                        (group.real, group.accepted) = (0, 0);
                        group.early = band.out.early;
                        group.stencils = band.out.stencils.len();
                    }
                    group.pixels[n] = [x + i as u32, y];
                    group.real |= 1 << n;
                    group.accepted |= pass << n;
                    group.outcomes[n] = outcomes[i];
                    for (to, from) in group.weights.iter_mut().zip(&row) {
                        to[n] = from[i];
                    }
                    group.count += 1;
                    if group.count == LANES {
                        self.finish(inputs, band, batch, &mut group)?;
                    }
                }
                x += LANES as u32;
            }
            band.next = [x0, y + 1];
        }
        self.finish(inputs, band, batch, &mut group)
    }

    /// Which covered pixels of a row pass the depth and stencil tests.
    fn test_row(
        &self,
        row: &Weights,
        [x, y]: [u32; 2],
        covered: Mask,
    ) -> Result<(Mask, [Outcome; LANES]), Stop> {
        let mut accepted = covered;
        let mut outcomes = [Outcome::Pass; LANES];
        if let Some(test) = self.test.filter(|_| covered != 0) {
            let z = self.interpolate(row, 0x78, covered);
            let z = z.ok_or(Stop::Failed("depth-interpolation"))?;
            for i in lanes(covered) {
                let z = self.projection.stored_depth(z[i]);
                outcomes[i] = test
                    .outcome(x + i as u32, y, f32::from_bits(z), self.back)
                    .map_err(Stop::Failed)?;
                accepted &= !(Mask::from(outcomes[i] != Outcome::Pass) << i);
            }
        }
        Ok((accepted, outcomes))
    }
    /// Count a pixel that is rejected before it is shaded.
    fn reject(&self, pixel: [u32; 2], outcome: Outcome, out: &mut Out) {
        out.early += 1;
        let face = self.test.and_then(|t| t.stencil(self.back));
        if face.is_some_and(|f| f.changes(outcome)) {
            out.stencils.push((pixel, outcome));
        }
    }
    /// [`Self::shade`] in aligned groups of two by two pixels. Those that are
    /// not shaded for themselves run along for their neighbours.
    fn shade_quads(
        &self,
        inputs: &Inputs,
        band: &mut Band,
        batch: &mut Batch,
        mut group: Group,
    ) -> Result<(), Stop> {
        // Neighbours must not store anything.
        if self.stores {
            return Err(Stop::Failed("shade-quad-stores"));
        }
        let [x0, y0, x1, y1] = self.bounds;
        while band.next[1] < band.end {
            let y = band.next[1];
            let mut x = band.next[0];
            while x < x1 {
                let mut rows: [Weights; 2] = [[[0.; LANES]; 3]; 2];
                let mut covered = [0; 2];
                let mut accepted = [0; 2];
                let mut outcomes = [[Outcome::Pass; LANES]; 2];
                for (i, row) in rows.iter_mut().enumerate() {
                    let y = y + i as u32;
                    let inside = (0..LANES)
                        .filter(|&i| (x0..x1).contains(&(x + i as u32)) && (y0..y1).contains(&y))
                        .fold(0, |m: Mask, i| m | 1 << i);
                    covered[i] = self.projection.sample_row(x, y, row) & inside;
                    (accepted[i], outcomes[i]) = self.test_row(row, [x, y], covered[i])?;
                }
                for left in (0..LANES).step_by(2) {
                    if (covered[0] | covered[1]) >> left & 3 == 0 {
                        continue;
                    }
                    let n = group.count;
                    if n == 0 {
                        (group.real, group.accepted) = (0, 0);
                        group.early = band.out.early;
                        group.stencils = band.out.stencils.len();
                    }
                    let mut real = 0;
                    for lane in 0..4 {
                        let (row, i) = (lane / 2, left + lane % 2);
                        let pixel = [x + i as u32, y + row as u32];
                        let to = n + lane;
                        group.pixels[to] = pixel;
                        group.outcomes[to] = outcomes[row][i];
                        for (to_weights, from) in group.weights.iter_mut().zip(&rows[row]) {
                            to_weights[to] = from[i];
                        }
                        if covered[row] >> i & 1 == 0 {
                            continue;
                        }
                        let pass = accepted[row] >> i & 1;
                        if self.early && pass == 0 {
                            self.reject(pixel, outcomes[row][i], &mut band.out);
                            continue;
                        }
                        real |= 1 << to;
                        group.accepted |= pass << to;
                    }
                    // A quad without a pixel to shade gives up its lanes.
                    if real == 0 {
                        continue;
                    }
                    group.real |= real;
                    group.count += 4;
                    if group.count == LANES {
                        self.finish(inputs, band, batch, &mut group)?;
                    }
                }
                x += LANES as u32;
            }
            band.next = [x0 & !1, y + 2];
        }
        self.finish(inputs, band, batch, &mut group)
    }

    /// [`Self::shade`] with inputs that are all known beforehand.
    fn shade_frozen(
        &self,
        frozen: &Frozen,
        band: &mut Band,
        batch: &mut Batch,
    ) -> Result<(), Stop> {
        let missed = Cell::new(None);
        let miss = |m| missed.set(Some(m));
        // A direct-mapped front for the constant table.
        let recent = [const { Cell::new((u64::MAX, 0u32)) }; 256];
        let read = |bank: u8, offset: u32| {
            let key = u64::from(bank) << 32 | u64::from(offset);
            let slot = &recent[(offset / 4 + u32::from(bank) * 67) as usize % 256];
            if slot.get().0 != key {
                let Some(&value) = frozen.constants.get(&(bank, offset)) else {
                    miss(Miss::Constant(bank, offset));
                    return None;
                };
                slot.set((key, value));
            }
            Some(slot.get().1)
        };
        let global = |address: u64, size: usize| {
            let found = frozen.globals.get(&(address, size)).copied();
            if found.is_none() {
                miss(Miss::Global(address, size));
            }
            found
        };
        let textures = |handle: u16, layer: Option<u32>| {
            let found = frozen.images.get(&(handle, layer));
            if found.is_none() {
                miss(Miss::Image(handle, layer));
            }
            found.map(|image| ImageRef::Frozen(image))
        };
        let prepare = |level: &Image| {
            if !level.is_loaded() {
                miss(Miss::Level(std::ptr::from_ref(level) as usize));
                return None;
            }
            Some(())
        };
        let inputs = Inputs {
            global: &global,
            textures: &textures,
            prepare: &prepare,
            read: &read,
            missed: Some(&missed),
        };
        self.shade(&inputs, band, batch)
    }

    /// Shade every covered pixel, or say why they cannot be shaded together.
    /// `direct` serves triangles too small to share between threads.
    pub fn run(
        &self,
        direct: &Inputs,
        resolve: &dyn Fn(Miss, &mut Frozen) -> Option<()>,
    ) -> Result<Out, &'static str> {
        let [mut x0, mut y0, x1, y1] = self.bounds;
        if self.quads {
            (x0, y0) = (x0 & !1, y0 & !1);
        }
        let mut batch = Batch::default();
        let threads = match WORKERS.get() {
            0 if u64::from(x1 - x0) * u64::from(y1 - y0) < MIN_PIXELS => {
                let mut band = Band {
                    next: [x0, y0],
                    end: y1,
                    spent: 0,
                    out: Out::default(),
                };
                return match self.shade(direct, &mut band, &mut batch) {
                    Ok(()) => Ok(band.out),
                    Err(Stop::Miss(_)) => Err("shade-input"),
                    Err(Stop::Failed(reason)) => Err(reason),
                };
            }
            _ => thread_count(),
        };
        if threads < 2 {
            return Err("shade-threads");
        }
        let mut frozen = Frozen::default();
        let mut queue: Vec<Band> = (y0..y1)
            .step_by(ROWS as usize)
            .map(|y| Band {
                next: [x0, y],
                end: (y + ROWS).min(y1),
                spent: 0,
                out: Out::default(),
            })
            .collect();
        let mut done = Vec::with_capacity(queue.len());
        // Most inputs are common to all pixels, so find them on one thread.
        let middle = queue.len() / 2;
        if middle < queue.len() {
            let mut band = queue.swap_remove(middle);
            loop {
                match self.shade_frozen(&frozen, &mut band, &mut batch) {
                    Ok(()) => break,
                    Err(Stop::Miss(m)) => resolve(m, &mut frozen).ok_or("shade-input")?,
                    Err(Stop::Failed(reason)) => return Err(reason),
                }
            }
            done.push(band);
        }
        let policy = crate::layered::Policy::current();
        while !queue.is_empty() {
            let waiting = Mutex::new(std::mem::take(&mut queue));
            let workers: Vec<_> = std::thread::scope(|scope| {
                let spawned: Vec<_> = (0..threads)
                    .map(|_| {
                        let (waiting, frozen, policy) = (&waiting, &frozen, &policy);
                        scope.spawn(move || {
                            policy.enter();
                            let (mut done, mut stalled) = (vec![], vec![]);
                            let mut failed = None;
                            let mut batch = Batch::default();
                            loop {
                                let next = waiting.lock().ok().and_then(|mut w| w.pop());
                                let Some(mut band) = next else { break };
                                match self.shade_frozen(frozen, &mut band, &mut batch) {
                                    Ok(()) => done.push(band),
                                    Err(Stop::Miss(m)) => stalled.push((m, band)),
                                    Err(Stop::Failed(reason)) => {
                                        failed = Some(reason);
                                        if let Ok(mut rest) = waiting.lock() {
                                            rest.clear();
                                        }
                                    }
                                }
                            }
                            (done, stalled, failed, crate::layered::layered_stats())
                        })
                    })
                    .collect();
                spawned.into_iter().map(|w| w.join()).collect()
            });
            let mut misses = BTreeSet::new();
            let mut notes = vec![];
            for worker in workers {
                let (finished, stalled, failed, stats) = worker.map_err(|_| "shade-panic")?;
                if let Some(reason) = failed {
                    crate::layered::merge_stats(stats);
                    return Err(reason);
                }
                done.extend(finished);
                for (m, band) in stalled {
                    misses.insert(m);
                    queue.push(band);
                }
                notes.push(stats);
            }
            for m in misses {
                resolve(m, &mut frozen).ok_or("shade-input")?;
            }
            notes.into_iter().for_each(crate::layered::merge_stats);
        }
        if done.iter().map(|b| b.spent).sum::<usize>() > STEP_BUDGET {
            return Err("shade-steps");
        }
        done.sort_by_key(|b| b.end);
        let mut out = Out::default();
        done.into_iter().for_each(|b| out.append(b.out));
        Ok(out)
    }
}

thread_local! {
    static WORKERS: Cell<usize> = const { Cell::new(0) };
}
/// Threads for work that can be shared.
pub(crate) fn thread_count() -> usize {
    match WORKERS.get() {
        0 => std::thread::available_parallelism().map_or(1, |n| n.get().min(8)),
        n => n,
    }
}
/// Shade with exactly `count` threads inside `run`, whatever the triangle size.
/// One means sequential. Results must not depend on it; tests compare them.
pub fn with_shading_threads<T>(count: usize, run: impl FnOnce() -> T) -> T {
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            WORKERS.set(self.0);
        }
    }
    let _restore = Restore(WORKERS.replace(count));
    run()
}

/// Pixels as contiguous address ranges. A pixel covers `step` addresses and
/// contributes the first `kept` bytes of its value.
///
/// Ranges with the first value of every address come first, in ascending order,
/// then those with the second values, and so on. So the values of an address
/// keep their order, while a draw that covers pixels again still has few ranges.
/// A range lies within one of the values before it, so sorting the ranges by
/// their start without reordering equal ones keeps that order as well.
pub(crate) fn runs(
    mut pixels: Vec<(u64, [u8; 16])>,
    step: usize,
    kept: usize,
) -> Vec<(u64, Vec<u8>)> {
    if let Some(runs) = dense_runs(&pixels, step, kept) {
        return runs;
    }
    pixels.sort_by_key(|p| p.0);
    let mut runs: Vec<(u64, Vec<u8>)> = vec![];
    while !pixels.is_empty() {
        let mut last = None;
        let first = runs.len();
        // Keeps the pixels whose address this pass already has.
        pixels.retain(|(address, value)| {
            if last.replace(*address) == Some(*address) {
                return true;
            }
            match runs[first..].last_mut() {
                Some((a, b)) if *a + (b.len() / kept * step) as u64 == *address => {
                    b.extend_from_slice(&value[..kept]);
                }
                _ => runs.push((*address, value[..kept].to_vec())),
            }
            false
        });
    }
    runs
}
/// [`runs`] without sorting, when the pixels fill most of their address range
/// and no address repeats.
fn dense_runs(pixels: &[(u64, [u8; 16])], step: usize, kept: usize) -> Option<Vec<(u64, Vec<u8>)>> {
    let (low, high) = pixels
        .iter()
        .fold((u64::MAX, 0), |(l, h), p| (l.min(p.0), h.max(p.0)));
    let slots = usize::try_from(high.checked_sub(low)?).ok()? / step + 1;
    if slots / 4 > pixels.len() {
        return None;
    }
    let mut bytes = vec![0; slots * kept];
    let mut filled = vec![false; slots];
    for (address, value) in pixels {
        let offset = (address - low) as usize;
        let slot = offset / step;
        if offset % step != 0 || std::mem::replace(&mut filled[slot], true) {
            return None;
        }
        bytes[slot * kept..][..kept].copy_from_slice(&value[..kept]);
    }
    let mut runs = vec![];
    let mut at = 0;
    for part in filled.chunk_by(|a, b| a == b) {
        let end = at + part.len();
        if part[0] {
            let run = bytes[at * kept..end * kept].to_vec();
            runs.push((low + (at * step) as u64, run));
        }
        at = end;
    }
    Some(runs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clear::RGBA32_FLOAT;

    #[test]
    fn pixels_covered_again_stay_in_order_and_in_few_ranges() {
        let value = |v: u8| [v; 16];
        // Two passes over 64 pixels, a third over some, and one pixel apart.
        let mut pixels: Vec<_> = (0..64).map(|i| (4096 + 4 * i, value(1))).collect();
        pixels.extend((0..64).rev().map(|i| (4096 + 4 * i, value(2))));
        pixels.extend((10..20).map(|i| (4096 + 4 * i, value(3))));
        pixels.push((8192, value(4)));
        let found = runs(pixels.clone(), 4, 4);
        assert_eq!(
            found,
            [
                (4096, vec![1; 256]),
                (8192, vec![4; 4]),
                (4096, vec![2; 256]),
                (4136, vec![3; 40]),
            ]
        );
        let apply = |runs: &[(u64, Vec<u8>)]| {
            let mut memory = vec![0; 4100];
            for (a, b) in runs {
                memory[*a as usize - 4096..][..b.len()].copy_from_slice(b);
            }
            memory
        };
        let single: Vec<_> = pixels.iter().map(|(a, v)| (*a, v[..4].to_vec())).collect();
        assert_eq!(apply(&found), apply(&single));
        let mut sorted = found.clone();
        sorted.sort_by_key(|run| run.0);
        assert_eq!(apply(&sorted), apply(&single));
        // Wide values of narrow pixels.
        let found = runs(vec![(8, value(1)), (8, value(2)), (12, value(3))], 4, 16);
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].0, found[0].1.len()), (8, 32));
        assert_eq!(found[1], (8, vec![2; 16]));
    }

    #[test]
    fn threads_resolve_each_input_once_and_keep_every_pixel() {
        const PT: u64 = 7 << 16;
        let imm = |d: u64, v: f32| 0x010 << 52 | u64::from(v.to_bits()) << 20 | 0xf << 12 | PT | d;
        let position = |attr: u64, d: u64| {
            0xe000 << 48 | 0xff << 39 | 7 << 47 | attr << 28 | 0xff << 20 | PT | 0xff << 8 | d
        };
        // R = pixel x, G = memory selected by pixel y, B = constant, A = texel.
        let code: Vec<u8> = [
            0,
            position(0x70, 0),
            position(0x74, 4),
            0x010 << 52 | 1 << 20 | 0xf << 12 | PT | 5,
            0,
            0xeed4 << 48 | 1 << 45 | PT | 4 << 8 | 1,
            0x4c98 << 48 | 0xf << 39 | 1 << 34 | 1 << 20 | PT | 2,
            imm(6, 0.25),
            0,
            0xd8 << 56 | 1 << 53 | 8 << 36 | 0xff << 28 | 6 << 20 | PT | 6 << 8 | 3,
            0xe300_0000_0007_000f,
            0,
        ]
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect();
        let listing = emulator_shader::maxwell::list(&code);
        let graph = emulator_shader::cfg::build(&listing).unwrap();
        let vertex = |x: f32, y: f32| {
            let v = [(0x70, x), (0x74, y), (0x78, 0.), (0x7c, 1.)];
            crate::layered::Exports::from(v.map(|(a, v)| (a, v.to_bits())))
        };
        let exports = [vertex(-1., -1.), vertex(1., -1.), vertex(-1., 1.)];
        let projection = Projection::new(&exports, [32., 32., 1., 32., 32., 0.]).unwrap();
        let image = Arc::new(crate::fragment_texture::tests::fixture(0x51, 3, 0).unwrap());
        let texel = image.sample_lod([0.25; 2], [0; 2], 0.).unwrap()[0];
        let emit = Emit {
            discard_values: false,
            keep_depth: false,
            results: [0, 1, 2, 3],
            channels: 4,
            depth: None,
            fixed_depth: false,
            others: vec![],
            color: Some(ColorClear {
                address: crate::GpuVa(0x1000),
                width: 64,
                height: 64,
                storage_height: 64,
                pitch: 1024,
                block_height: None,
                block_depth: 1,
                slice: 0,
                format: RGBA32_FLOAT,
                rect: [0, 0, 64, 64],
                color: [0; 4],
                mask: 15,
                encode_srgb: false,
            }),
            blend: None,
        };
        let program = Program::new(&listing, &graph).unwrap();
        let job = Job {
            program: &program,
            exports: &exports,
            projection: &projection,
            test: None,
            back: false,
            early: false,
            kills: false,
            stores: false,
            quads: false,
            primitive: 0,
            layer: 0,
            target: None,
            bounds: [0, 0, 64, 64],
            emit: &emit,
        };
        // Memory for pixel row y holds y * 3.
        let row = |address: u64| f32::from_bits(address as u32) * 3.;
        let seen = RefCell::new(vec![]);
        let resolve = |miss: Miss, frozen: &mut Frozen| {
            seen.borrow_mut().push(miss);
            match miss {
                Miss::Constant(1, 4) => drop(frozen.constants.insert((1, 4), 2f32.to_bits())),
                Miss::Global(address, 4) if address >> 32 == 1 => {
                    let mut bytes = [0; 16];
                    bytes[..4].copy_from_slice(&row(address).to_le_bytes());
                    frozen.globals.insert((address, 4), bytes);
                }
                Miss::Image(8, None) => drop(frozen.images.insert((8, None), image.clone())),
                other => panic!("{other:?}"),
            }
            Some(())
        };
        let global = |address: u64, _| {
            let mut bytes = [0; 16];
            bytes[..4].copy_from_slice(&row(address).to_le_bytes());
            Some(bytes)
        };
        let direct = Inputs {
            global: &global,
            textures: &|h, _| (h == 8).then(|| ImageRef::Shared(image.clone())),
            prepare: &|_| Some(()),
            read: &|bank, at| ((bank, at) == (1, 4)).then(|| 2f32.to_bits()),
            missed: None,
        };
        let mut expected = vec![];
        for y in 0..64u32 {
            for x in 0..64u32 {
                if projection.sample(&exports, [x, y], true).is_none() {
                    continue;
                }
                let mut bytes = [0; 16];
                let value = [x as f32 + 0.5, (y as f32 + 0.5) * 3., 2., texel];
                for (b, v) in bytes.chunks_exact_mut(4).zip(value) {
                    b.copy_from_slice(&v.to_le_bytes());
                }
                expected.push((0x1000 + u64::from(y * 1024 + x * 16), bytes));
            }
        }
        assert!(expected.len() > 1900);
        assert!(with_shading_threads(1, || job.run(&direct, &resolve)).is_err());
        // Below the threshold one thread runs the same batches.
        let small = Job {
            bounds: [0, 0, 64, 40],
            ..job
        };
        let out = small.run(&direct, &|_, _| None).unwrap();
        let rows = expected.iter().filter(|(a, _)| *a < 0x1000 + 40 * 1024);
        assert!(out.samples.iter().eq(rows));
        for threads in [2, 3, 8] {
            seen.borrow_mut().clear();
            let out = with_shading_threads(threads, || job.run(&direct, &resolve)).unwrap();
            assert_eq!(out.samples, expected);
            assert_eq!(out.passed as usize, expected.len());
            let seen = seen.borrow();
            let distinct: BTreeSet<_> = seen.iter().copied().collect();
            assert_eq!(distinct.len(), seen.len());
            assert!(seen.len() > 60, "one address per covered row");
            // An input that cannot be resolved abandons the attempt.
            let refuse = |miss: Miss, frozen: &mut Frozen| match miss {
                Miss::Global(a, _) if row(a) == 4.5 => None,
                _ => resolve(miss, frozen),
            };
            drop(seen);
            assert!(with_shading_threads(threads, || job.run(&direct, &refuse)).is_err());
        }

        // Two stores per pixel, then every pixel is discarded: all stores
        // remain, ordered by pixel first and by instruction second.
        let store = |handle: u64| 0xeb20 << 48 | handle << 39 | 4 << 33 | 15 << 20 | PT | 4 << 8;
        let code: Vec<u8> = [
            0,
            position(0x70, 0),
            position(0x74, 4),
            0x010 << 52 | 16 << 20 | 0xf << 12 | PT | 8,
            0,
            0x010 << 52 | 17 << 20 | 0xf << 12 | PT | 9,
            store(8),
            store(9),
            0,
            0xe330_0000_0007_000f,
            0xe300_0000_0007_000f,
            0,
        ]
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect();
        let listing = emulator_shader::maxwell::list(&code);
        let graph = emulator_shader::cfg::build(&listing).unwrap();
        let program = Program::new(&listing, &graph).unwrap();
        let stores = Job {
            program: &program,
            stores: true,
            kills: true,
            ..job
        };
        let mut expected = vec![];
        for y in 0..64u32 {
            for x in 0..64u32 {
                if projection.sample(&exports, [x, y], true).is_some() {
                    let [x, y] = [x, y].map(|v| (v as f32 + 0.5).to_bits());
                    expected.extend([16, 17].map(|h| (h, [y, 0, 0], [x, 0, 0, 0])));
                }
            }
        }
        for threads in [2, 3, 8] {
            let out = with_shading_threads(threads, || stores.run(&direct, &resolve)).unwrap();
            assert!(out.samples.is_empty());
            let writes = out.writes.iter().map(|w| match *w {
                Write::Store(h, c, v) => (h, c, v),
                Write::Max(..) => unreachable!(),
            });
            assert!(writes.eq(expected.iter().copied()));
        }
        // A draw that may not store refuses instead of losing the stores.
        let refused = Job {
            stores: false,
            ..stores
        };
        assert!(with_shading_threads(2, || refused.run(&direct, &resolve)).is_err());
    }

    #[test]
    fn quads_choose_the_level_a_pixels_neighbours_imply() {
        // R0 = x / scale, R1 = y / 64, coloured by the texture's level.
        const PT: u64 = 7 << 16;
        let position = |attr: u64, d: u64| {
            0xe000 << 48 | 0xff << 39 | 7 << 47 | attr << 28 | 0xff << 20 | PT | 0xff << 8 | d
        };
        let times = |v: f32, r: u64| 0x1e << 56 | u64::from(v.to_bits()) << 20 | PT | r << 8 | r;
        let texs = 0xd8 << 56 | 1 << 53 | 4 << 50 | 8 << 36 | 2 << 28 | 1 << 20 | PT;
        let vertex = |x: f32, y: f32| {
            let v = [(0x70, x), (0x74, y), (0x78, 0.), (0x7c, 1.)];
            crate::layered::Exports::from(v.map(|(a, v)| (a, v.to_bits())))
        };
        let exports = [vertex(-0.9, -0.8), vertex(0.93, -1.), vertex(-1., 0.7)];
        let projection = Projection::new(&exports, [32., 32., 1., 32., 32., 0.]).unwrap();
        let image = Arc::new(crate::fragment_texture::tests::levels(6));
        let emit = Emit {
            discard_values: false,
            keep_depth: false,
            results: [0, 1, 2, 3],
            channels: 4,
            depth: None,
            fixed_depth: false,
            others: vec![],
            color: Some(ColorClear {
                address: crate::GpuVa(0x1000),
                width: 64,
                height: 64,
                storage_height: 64,
                pitch: 1024,
                block_height: None,
                block_depth: 1,
                slice: 0,
                format: RGBA32_FLOAT,
                rect: [0, 0, 64, 64],
                color: [0; 4],
                mask: 15,
                encode_srgb: false,
            }),
            blend: None,
        };
        let global = |_: u64, _: usize| None;
        let direct = Inputs {
            global: &global,
            textures: &|h, _| (h == 8).then(|| ImageRef::Shared(image.clone())),
            prepare: &|_| Some(()),
            read: &|_, _| None,
            missed: None,
        };
        let resolve = |miss: Miss, frozen: &mut Frozen| {
            assert_eq!(miss, Miss::Image(8, None));
            frozen.images.insert((8, None), image.clone());
            Some(())
        };
        // The base level has 32 texels a side.
        for (step, level) in [([1. / 32., 1. / 64.], 0f32), ([0.01, 0.2], 6.4f32.log2())] {
            let code: Vec<u8> = [
                0,
                position(0x70, 0),
                position(0x74, 1),
                times(step[0], 0),
                0,
                times(step[1], 1),
                texs,
                0xe300_0000_0007_000f,
            ]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect();
            let listing = emulator_shader::maxwell::list(&code);
            let graph = emulator_shader::cfg::build(&listing).unwrap();
            let program = Program::new(&listing, &graph).unwrap();
            assert_eq!(program.implicit(), [8]);
            let job = Job {
                program: &program,
                exports: &exports,
                projection: &projection,
                test: None,
                back: false,
                early: false,
                kills: false,
                stores: false,
                quads: true,
                primitive: 0,
                layer: 0,
                target: None,
                bounds: [3, 5, 61, 63],
                emit: &emit,
            };
            let mut expected = BTreeSet::new();
            for y in 5..63u32 {
                for x in 3..61u32 {
                    if projection.sample(&exports, [x, y], true).is_some() {
                        expected.insert(0x1000 + u64::from(y * 1024 + x * 16));
                    }
                }
            }
            for threads in [0, 2, 3, 8] {
                let out = with_shading_threads(threads, || job.run(&direct, &resolve)).unwrap();
                assert_eq!(out.samples.len(), expected.len());
                assert_eq!(out.passed as usize, expected.len());
                let addresses: BTreeSet<_> = out.samples.iter().map(|s| s.0).collect();
                assert_eq!(addresses, expected);
                for (_, value) in &out.samples {
                    let red = f32::from_le_bytes(value[..4].try_into().unwrap());
                    assert!((red * 5. - level).abs() < 0.01, "{red} {level}");
                }
            }
            // Without quads a level cannot be known, and neighbours of a
            // pixel must not store.
            let alone = Job {
                quads: false,
                ..job
            };
            assert!(with_shading_threads(2, || alone.run(&direct, &resolve)).is_err());
            let stores = Job {
                stores: true,
                ..job
            };
            assert!(with_shading_threads(2, || stores.run(&direct, &resolve)).is_err());
        }
    }

    #[test]
    fn direct_placement_gives_the_same_runs_as_sorting() {
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(11);
            (seed >> 33) % n
        };
        let (mut direct, mut refused) = (0, 0);
        for round in 0..400 {
            let (step, kept) = [(4, 4), (8, 8), (2, 16), (1, 1), (4, 16)][round % 5];
            let range = [20, 60, 1000][round % 3];
            let mut pixels = vec![];
            let mut seen = BTreeSet::new();
            for _ in 0..50 {
                let mut address = 0x7000 + next(range) * step as u64;
                if round % 7 == 0 {
                    address += next(2);
                }
                // Repeats keep their order.
                if seen.insert(address) || round % 11 == 0 {
                    pixels.push((address, std::array::from_fn(|_| next(256) as u8)));
                }
            }
            let mut sorted = pixels.clone();
            sorted.sort_by_key(|p| p.0);
            let mut expected: Vec<(u64, Vec<u8>)> = vec![];
            for (address, value) in sorted {
                if expected
                    .last()
                    .is_none_or(|(a, b)| *a + (b.len() / kept * step) as u64 != address)
                {
                    expected.push((address, vec![]));
                }
                expected.last_mut().unwrap().1.extend(&value[..kept]);
            }
            match dense_runs(&pixels, step, kept) {
                Some(runs) => {
                    direct += 1;
                    assert_eq!(runs, expected);
                }
                None => refused += 1,
            }
            let found = super::runs(pixels.clone(), step, kept);
            if seen.len() == pixels.len() {
                assert_eq!(found, expected);
            }
            // Every address gets its values in the order they came in.
            let mut values = std::collections::BTreeMap::<u64, Vec<&[u8]>>::new();
            for (address, value) in &pixels {
                values.entry(*address).or_default().push(&value[..kept]);
            }
            let mut stored = std::collections::BTreeMap::<u64, Vec<&[u8]>>::new();
            for (start, bytes) in &found {
                for (i, value) in bytes.chunks_exact(kept).enumerate() {
                    let address = start + (i * step) as u64;
                    stored.entry(address).or_default().push(value);
                }
            }
            assert_eq!(stored, values);
        }
        assert!(direct > 100 && refused > 100);
        assert!(super::runs(vec![], 4, 4).is_empty());
    }
}
#[cfg(test)]
mod reason_tests {
    #[test]
    fn a_refusal_names_the_form_of_the_instruction_only() {
        let instr = emulator_shader::maxwell::Instr::TexOther { top: 0xdeb8 };
        let name = super::instruction_reason(&instr);
        assert_eq!(name, "shade-instruction-TexOther-top-57016");
        assert!(std::ptr::eq(name, super::instruction_reason(&instr)));
        let load = emulator_shader::maxwell::Instr::LoadGlobal {
            d: 1,
            a: 2,
            displacement: 48,
            kind: 7,
        };
        let name = super::instruction_reason(&load);
        assert_eq!(name, "shade-instruction-LoadGlobal-kind-7");
    }
}
