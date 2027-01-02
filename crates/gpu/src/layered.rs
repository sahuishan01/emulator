//! Bounded procedural triangles with shader-selected render target slices.
use crate::stencil::Outcome;
use crate::words::Words;
use crate::{ColorClear, ExecutionError as E, GpuAddressSpace, GpuMemoryRange, GpuVa};
use emulator_shader::{
    batch::{lanes, Lanes, Mask, LANES},
    cfg::{build, Cfg},
    maxwell::{list, Listing},
    sph::Header,
};
use std::collections::BTreeMap;

/// Where the array inputs of vertices come from.
pub(crate) trait Attributes {
    /// One component of a vertex.
    fn one(&self, id: u32, attr: u16) -> Option<u32>;
    /// The same component of the vertices of the lanes in `mask`.
    fn many(&self, ids: &Lanes, attr: u16, mask: Mask) -> Option<Lanes> {
        let mut out = [0; LANES];
        for i in lanes(mask) {
            out[i] = self.one(ids[i], attr)?;
        }
        Some(out)
    }
    /// What was read so far, for other threads. They must do without the rest.
    fn shared(&self) -> Option<Box<dyn Attributes + Send + Sync>> {
        None
    }
}
impl<F: Fn(u32, u16) -> Option<u32>> Attributes for F {
    fn one(&self, id: u32, attr: u16) -> Option<u32> {
        self(id, attr)
    }
}

/// Procedural vertices have no array input.
struct VertexIds<'a> {
    input: Option<&'a dyn Attributes>,
    read: &'a dyn Fn(u8, u32) -> Option<u32>,
    textures: Option<
        &'a dyn Fn(u16, Option<u32>) -> Option<std::sync::Arc<crate::fragment_texture::Image>>,
    >,
    prepare: Option<&'a dyn Fn(&crate::fragment_texture::Image) -> Option<()>>,
    global: Option<&'a dyn Fn(u64, usize) -> Option<[u8; 16]>>,
    /// Is told every answer about textures.
    looks: Option<&'a dyn Fn(u16, Look, Option<[u32; 4]>)>,
    vertex: u32,
    instance: u32,
}
/// A question about a texture. Floats are bits, so that they have an order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Look {
    Layer(u32, [i32; 2]),
    Texel([i32; 2], u32),
    Size(u32),
    Sample([u32; 3], [i32; 2]),
    Biased([u32; 3], [i32; 2]),
    SampleLayer(u32, [u32; 2]),
    Volume([u32; 3]),
    Cube([u32; 4]),
}
impl VertexIds<'_> {
    fn look(&self, h: u16, look: Look) -> Option<[f32; 4]> {
        Some(self.ask(h, look)?.map(f32::from_bits))
    }
    fn ask(&self, h: u16, look: Look) -> Option<[u32; 4]> {
        let answer = self.answer(h, look);
        if let Some(tell) = self.looks {
            tell(h, look, answer);
        }
        answer
    }
    /// The bits of a texel, or a size.
    fn answer(&self, h: u16, look: Look) -> Option<[u32; 4]> {
        let textures = self.textures?;
        if let Look::Size(lod) = look {
            // The layers of an array all have one size.
            let view = textures(h, None).or_else(|| textures(h, Some(0)))?;
            let [w, h] = view.level(lod)?.size();
            return Some([w, h, 0, 0]);
        }
        let prepare = self.prepare?;
        let layer = match look {
            Look::Layer(layer, _) | Look::SampleLayer(layer, _) => Some(layer),
            _ => None,
        };
        let image = textures(h, layer)?;
        let float = f32::from_bits;
        let texel = match look {
            Look::Size(_) => None,
            Look::Layer(_, xy) => {
                prepare(&image)?;
                image.fetch(xy)
            }
            Look::Texel(xy, lod) => {
                let level = image.level(lod)?;
                prepare(level)?;
                level.fetch(xy)
            }
            Look::Sample([x, y, lod], offset) => {
                image.sample_with([x, y].map(float), offset, float(lod), prepare)
            }
            Look::Biased([x, y, bias], offset) => {
                // Without neighbours an implicit level is the first. What a
                // bias does to it is not known.
                let bias = float(bias);
                if bias != 0. && (!bias.is_finite() || image.level(1).is_some()) {
                    return None;
                }
                image.sample_with([x, y].map(float), offset, 0., prepare)
            }
            Look::SampleLayer(_, uv) => image.sample_with(uv.map(float), [0; 2], 0., prepare),
            Look::Volume(uvw) => {
                prepare(&image)?;
                image.sample_volume(uvw.map(float))
            }
            Look::Cube([x, y, z, lod]) => {
                image.sample_cube([x, y, z].map(float), float(lod), prepare)
            }
        };
        Some(texel?.map(f32::to_bits))
    }
}
impl emulator_shader::exec::Environment for VertexIds<'_> {
    /// Draws accept no other window origin than the upper left.
    fn y_direction(&self) -> Option<f32> {
        Some(1.)
    }
    fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
        (self.global?)(address, size)
    }
    fn texel_array_2d(&self, h: u16, layer: u32, xy: [i32; 2]) -> Option<[f32; 4]> {
        self.look(h, Look::Layer(layer, xy))
    }
    fn texel_2d(&self, h: u16, xy: [i32; 2]) -> Option<[f32; 4]> {
        self.look(h, Look::Texel(xy, 0))
    }
    fn texel_lod_2d(&self, h: u16, xy: [i32; 2], lod: u32) -> Option<[f32; 4]> {
        self.look(h, Look::Texel(xy, lod))
    }
    fn texture_size_2d(&self, h: u16, lod: u32) -> Option<[u32; 2]> {
        let [w, h, ..] = self.ask(h, Look::Size(lod))?;
        Some([w, h])
    }
    fn texture_2d(&self, h: u16, x: f32, y: f32, lod: f32, offset: [i32; 2]) -> Option<[f32; 4]> {
        self.look(h, Look::Sample([x, y, lod].map(f32::to_bits), offset))
    }
    fn texture_2d_bias(
        &self,
        h: u16,
        x: f32,
        y: f32,
        bias: f32,
        offset: [i32; 2],
    ) -> Option<[f32; 4]> {
        self.look(h, Look::Biased([x, y, bias].map(f32::to_bits), offset))
    }
    fn texture_array_2d(
        &self,
        h: u16,
        layer: u32,
        uv: [f32; 2],
        _implicit: bool,
    ) -> Option<[f32; 4]> {
        self.look(h, Look::SampleLayer(layer, uv.map(f32::to_bits)))
    }
    fn texture_3d(&self, h: u16, uvw: [f32; 3], bias: Option<f32>) -> Option<[f32; 4]> {
        if bias.is_some_and(|b| !b.is_finite()) {
            return None;
        }
        self.look(h, Look::Volume(uvw.map(f32::to_bits)))
    }
    fn texture_cube(&self, h: u16, direction: [f32; 3], lod: f32) -> Option<[f32; 4]> {
        let [x, y, z] = direction;
        self.look(h, Look::Cube([x, y, z, lod].map(f32::to_bits)))
    }
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.read)(bank, offset)
    }
    fn attribute(&self, attr: u16) -> Option<u32> {
        match attr {
            0x2f8 => Some(self.instance),
            0x2fc => Some(self.vertex),
            0x80..=0x27c => self.input?.one(self.vertex, attr),
            _ => None,
        }
    }
}

/// What one vertex exports, by attribute address.
///
/// Neighbouring triangles share it, so it is cheap to clone.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Exports(std::sync::Arc<[(u16, u32)]>);
impl Default for Exports {
    fn default() -> Self {
        Self(std::sync::Arc::new([]))
    }
}
impl FromIterator<(u16, u32)> for Exports {
    /// Of equal addresses the last one counts.
    fn from_iter<T: IntoIterator<Item = (u16, u32)>>(all: T) -> Self {
        let mut all: Vec<_> = all.into_iter().collect();
        all.reverse();
        all.sort_by_key(|e| e.0);
        all.dedup_by_key(|e| e.0);
        Self(all.into())
    }
}
impl<const N: usize> From<[(u16, u32); N]> for Exports {
    fn from(all: [(u16, u32); N]) -> Self {
        all.into_iter().collect()
    }
}
impl Exports {
    /// Bytes it takes.
    pub fn size(&self) -> usize {
        size_of::<Self>() + 2 * size_of::<usize>() + size_of_val(&*self.0)
    }
    pub fn get(&self, address: &u16) -> Option<&u32> {
        let at = self.0.binary_search_by_key(address, |e| e.0).ok()?;
        Some(&self.0[at].1)
    }
    /// As [`Self::get`], looking first where another vertex of the same
    /// program had it, and leaving the place for the next one.
    pub fn get_near(&self, address: u16, place: &mut usize) -> Option<u32> {
        match self.0.get(*place) {
            Some(&(found, value)) if found == address => Some(value),
            _ => {
                *place = self.0.binary_search_by_key(&address, |e| e.0).ok()?;
                Some(self.0[*place].1)
            }
        }
    }
    pub fn contains_key(&self, address: &u16) -> bool {
        self.get(address).is_some()
    }
    pub fn keys(&self) -> impl Iterator<Item = &u16> {
        self.0.iter().map(|e| &e.0)
    }
    pub fn insert(&mut self, address: u16, value: u32) {
        *self = self.0.iter().copied().chain([(address, value)]).collect();
    }
    /// Gives the generic components in `read` (sorted) that this vertex does
    /// not export their default, (0, 0, 0, 1). Says whether there were any.
    pub fn complete(&mut self, read: &[u16]) -> bool {
        if read.iter().all(|a| self.contains_key(a)) {
            return false;
        }
        let missing = read.iter().filter(|a| !self.contains_key(a));
        let default = |a: u16| if a % 16 == 12 { 1f32 } else { 0. };
        let missing = missing.map(|&a| (a, default(a).to_bits()));
        *self = self.0.iter().copied().chain(missing).collect();
        true
    }
    /// Leaves out a layer that is not declared, and gives a position or layer
    /// that this vertex left unwritten its default, (0, 0, 0, 1) and 0.
    fn settle(&mut self, facts: &VertexOutputs, layered: bool) {
        if !facts.undeclared && facts.missing == 0 {
            return;
        }
        let lanes = (0..4).filter(|lane| facts.missing >> lane & 1 != 0);
        let mut wanted: Vec<u16> = lanes.map(|lane| 0x70 + 4 * lane).collect();
        if facts.missing & 16 != 0 {
            wanted.push(0x64);
        }
        if !layered && self.contains_key(&0x64) {
            *self = self.0.iter().copied().filter(|e| e.0 != 0x64).collect();
        }
        self.complete(&wanted);
    }
    #[cfg(test)]
    pub fn remove(&mut self, address: &u16) {
        let kept = self.0.iter().copied().filter(|e| e.0 != *address);
        *self = kept.collect();
    }
}

/// Up to `LANES` vertices of one draw as lanes of a batch.
struct Vertices<'a>(&'a [VertexIds<'a>], &'a Words);
impl emulator_shader::batch::BatchEnvironment for Vertices<'_> {
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        self.1.read(bank, offset, self.0[0].read)
    }
    fn constants(&self, bank: u8, offsets: &Lanes, mask: Mask) -> Option<Lanes> {
        self.1.many(bank, offsets, mask, self.0[0].read)
    }
    fn attribute(&self, attr: u16, mask: Mask) -> Option<Lanes> {
        let all = |of: fn(&VertexIds) -> u32| {
            let mut out = [0; LANES];
            for (out, lane) in out.iter_mut().zip(self.0) {
                *out = of(lane);
            }
            out
        };
        match attr {
            0x2f8 => Some(all(|v| v.instance)),
            0x2fc => Some(all(|v| v.vertex)),
            0x80..=0x27c => (self.0[0].input?).many(&all(|v| v.vertex), attr, mask),
            _ => None,
        }
    }
    fn lane(&self, lane: usize) -> &dyn emulator_shader::exec::Environment {
        &self.0[lane]
    }
}
impl Vertices<'_> {
    /// Exports of every vertex, or None if any of them fails.
    fn run(&self, program: &emulator_shader::batch::Program) -> Option<Vec<Exports>> {
        self.outputs(program).ok()
    }
    /// As [`Self::run`], or the fixed name of what failed.
    fn outputs(&self, program: &emulator_shader::batch::Program) -> Result<Vec<Exports>, String> {
        thread_local! {
            static BATCH: std::cell::RefCell<emulator_shader::batch::Batch> = Default::default();
        }
        BATCH.with_borrow_mut(|batch| {
            let count = self.0.len();
            let all = Mask::MAX >> (LANES - count);
            let discarded = batch.run(program, self, all, 4096, &mut usize::MAX.clone());
            match discarded {
                Ok(0) => {
                    batch.sort_outputs();
                    let mut one = vec![];
                    let exports = |i| {
                        one.clear();
                        one.extend(batch.outputs(i));
                        Exports(one.as_slice().into())
                    };
                    Ok((0..count).map(exports).collect())
                }
                Ok(_) => Err("discard".into()),
                Err(error) => Err(exec_error_kind(&error)),
            }
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TriangleIds {
    pub first: u32,
    pub instance: u32,
}

/// Different loads from global memory in one draw. All vertices of a draw run
/// together, and some programs fetch every attribute themselves.
const GLOBAL_LOADS: usize = 1 << 18;

/// Exact ranges of global memory that a draw has read, each fetched once.
#[derive(Default)]
struct GlobalLoads(std::cell::RefCell<BTreeMap<(u64, usize), [u8; 16]>>);

impl GlobalLoads {
    fn get(
        &self,
        address: u64,
        size: usize,
        memory: &crate::fragment_texture::Read<'_>,
    ) -> Option<[u8; 16]> {
        let mut cache = self.0.borrow_mut();
        if let Some(known) = cache.get(&(address, size)) {
            return Some(*known);
        }
        if cache.len() >= GLOBAL_LOADS {
            note("global-budget");
            return None;
        }
        let data = memory(address, size, crate::fragment_texture::Snapshot::Global)
            .map_err(note)
            .ok()?;
        let mut result = [0; 16];
        result.get_mut(..size)?.copy_from_slice(&data);
        cache.insert((address, size), result);
        note("global-load");
        Some(result)
    }
}

/// Vertices that one thread takes at a time.
const SHARED_VERTICES: u32 = 8 * LANES as u32;

/// Exports of the vertices from `from` to `end`, run on several threads.
///
/// The threads work with a copy of the banks and attributes read so far. Every
/// word that they used is then read and recorded as if the vertices had run
/// here, in an order in which one thread asked for it. If one differs, or a
/// thread needs anything else, there is no result and the caller runs them.
fn share_vertices(
    batch: &emulator_shader::batch::Program,
    inputs: &crate::captures::Inputs<'_>,
    input: &dyn Attributes,
    from: u32,
    end: u32,
) -> Option<Vec<Exports>> {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
    let pieces = (end - from).div_ceil(SHARED_VERTICES);
    let threads = crate::shade::thread_count().min(pieces as usize / 2);
    if threads < 2 {
        return None;
    }
    let (banks, input) = (inputs.banks()?, input.shared()?);
    let instance = inputs.ids.instance;
    let (next, failed) = (AtomicU32::new(0), AtomicBool::new(false));
    let policy = Policy::current();
    let work = || {
        policy.enter();
        let used = std::cell::RefCell::new(vec![]);
        let read = |bank: u8, offset: u32| {
            let at = offset as usize;
            let word = banks.get(&bank)?.get(at..at.checked_add(4)?)?;
            let word = u32::from_le_bytes(word.try_into().ok()?);
            used.borrow_mut().push((bank, offset, word));
            (offset % 4 == 0).then_some(word)
        };
        let words = Words::default();
        let mut done = vec![];
        while !failed.load(Relaxed) {
            let piece = next.fetch_add(1, Relaxed);
            if piece >= pieces {
                break;
            }
            let start = from + piece * SHARED_VERTICES;
            let stop = end.min(start + SHARED_VERTICES);
            let mut all = Vec::with_capacity((stop - start) as usize);
            for at in (start..stop).step_by(LANES) {
                let lanes: Vec<_> = (at..stop.min(at + LANES as u32))
                    .map(|vertex| VertexIds {
                        looks: None,
                        read: &read,
                        textures: None,
                        prepare: None,
                        global: None,
                        input: Some(&*input),
                        vertex,
                        instance,
                    })
                    .collect();
                let Some(part) = Vertices(&lanes, &words).run(batch) else {
                    failed.store(true, Relaxed);
                    return None;
                };
                count("captured-together", part.len());
                all.extend(part);
            }
            done.push((piece, all));
        }
        Some((done, used.into_inner(), layered_stats()))
    };
    let workers: Vec<_> = std::thread::scope(|scope| {
        let spawned: Vec<_> = (0..threads).map(|_| scope.spawn(work)).collect();
        spawned.into_iter().map(|w| w.join()).collect()
    });
    let workers: Option<Vec<_>> = workers.into_iter().map(|w| w.ok().flatten()).collect();
    let Some(workers) = workers else {
        note("captured-shared-failed");
        return None;
    };
    let mut done = vec![];
    for (pieces, used, stats) in workers {
        for (bank, offset, word) in used {
            if inputs.constant(bank, offset) != Some(word) {
                note("captured-shared-differs");
                return None;
            }
        }
        done.push((pieces, stats));
    }
    let mut all = vec![];
    for (pieces, stats) in done {
        all.extend(pieces);
        merge_stats(stats);
    }
    note("captured-shared");
    all.sort_unstable_by_key(|(piece, _)| *piece);
    Some(all.into_iter().flat_map(|(_, part)| part).collect())
}

/// Exports of consecutive vertices and the pinned program.
pub(crate) fn vertex_exports(
    space: &GpuAddressSpace,
    address: u64,
    inputs: &crate::captures::Inputs<'_>,
    input: &dyn Attributes,
) -> Result<(std::rc::Rc<[Exports]>, Vec<GpuMemoryRange>), &'static str> {
    use emulator_shader::exec::{run, State};
    thread_local! {
        static KNOWN: std::cell::RefCell<crate::captures::Captures<Decoded>> = Default::default();
    }
    let (ids, count) = (inputs.ids, inputs.count);
    let read = &|bank, offset| inputs.constant(bank, offset);
    let mut pins = vec![];
    let program = program(space, address, &mut pins)?;
    if !program.header.is_vertex_program() {
        return Err("vertex-interface");
    }
    // Reads the jump tables, in no fixed order. They are part of the program
    // that it returns, and so are not recorded.
    let program = inputs.unrecorded(|read| resolved(program, read));
    if let Some(known) = KNOWN.with_borrow_mut(|all| all.find(&program, inputs)) {
        return Ok((known, pins));
    }
    let _timer = phase("capture-vertices");
    let globals = GlobalLoads::default();
    let memory = |address, size, kind| inputs.bytes(address, size, kind).map(|d| d.to_vec());
    let global = |address: u64, size: usize| globals.get(address, size, &memory);
    let vertex = |vertex| VertexIds {
        looks: None,
        read,
        textures: None,
        prepare: None,
        global: Some(&global),
        input: Some(input),
        vertex,
        instance: ids.instance,
    };
    let words = Words::default();
    let end = ids.first.checked_add(count).ok_or("vertex-range")?;
    let mut outputs = Vec::with_capacity(count as usize);
    let mut at = ids.first;
    while at < end {
        // A batch that fails runs again one vertex at a time.
        let part = (end - at).min(LANES as u32);
        if part > 1 {
            if let Some(batch) = &program.vertex().batch {
                let lanes: Vec<_> = (at..at + part).map(vertex).collect();
                if let Some(done) = Vertices(&lanes, &words).run(batch) {
                    outputs.extend(done);
                    at += part;
                    self::count("captured-together", part as usize);
                    // The first batch has found what most of them read.
                    if at - part == ids.first && globals.0.borrow().is_empty() {
                        if let Some(rest) = share_vertices(batch, inputs, input, at, end) {
                            outputs.extend(rest);
                            break;
                        }
                    }
                    continue;
                }
                note("captured-batch-failed");
            } else {
                note("captured-no-batch");
            }
        }
        self::count("captured-alone", part as usize);
        for id in at..at + part {
            let state = run(
                &program.listing,
                &program.graph,
                &vertex(id),
                State::default(),
                4096,
            )
            .map_err(|error| {
                note_text(format!("vertex-exports-{}", exec_error_kind(&error)));
                "vertex-exports-failed"
            })?;
            outputs.push(state.vertex_outputs.into_iter().collect());
        }
        at += part;
    }
    let outputs: std::rc::Rc<[_]> = outputs.into();
    KNOWN.with_borrow_mut(|all| all.keep(program, inputs, outputs.clone()));
    Ok((outputs, pins))
}
/// What failed, without operands or addresses.
fn exec_error_kind(error: &emulator_shader::exec::ExecError) -> String {
    use emulator_shader::exec::ExecError;
    let kind = match error {
        ExecError::Unsupported { instr, .. } => format!("{instr:?}"),
        other => format!("{other:?}"),
    };
    let word = kind.chars().take_while(|c| c.is_alphanumeric());
    word.collect::<String>().to_lowercase()
}

pub(crate) fn probe_ids(
    exports: &mut [Exports; 3],
    launch: TriangleIds,
    valid_layer: &dyn Fn(u32) -> bool,
    listing: &emulator_shader::maxwell::Listing,
    graph: &emulator_shader::cfg::Cfg,
    read: &dyn Fn(u8, u32) -> Option<u32>,
) -> Result<u32, &'static str> {
    procedural_vertices(
        exports,
        launch,
        None,
        Some(valid_layer),
        listing,
        graph,
        None,
        None,
        None,
        read,
        None,
        None,
        None,
    )
}

/// Exports of the vertices of a draw by their number.
#[derive(Default)]
pub(crate) struct Ran {
    /// In order, each once.
    ids: Vec<u32>,
    exports: Vec<Exports>,
}
impl Ran {
    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }
    pub fn get(&self, id: &u32) -> Option<&Exports> {
        // Mostly there are no gaps.
        let guess = id.checked_sub(*self.ids.first()?)? as usize;
        let at = match self.ids.get(guess) {
            Some(found) if found == id => guess,
            _ => self.ids.binary_search(id).ok()?,
        };
        self.exports.get(at)
    }
}
impl FromIterator<(u32, Exports)> for Ran {
    /// The numbers have to be in order.
    fn from_iter<T: IntoIterator<Item = (u32, Exports)>>(all: T) -> Self {
        let (ids, exports): (Vec<_>, _) = all.into_iter().unzip();
        debug_assert!(ids.windows(2).all(|w| w[0] < w[1]));
        Self { ids, exports }
    }
}

/// Runs every different vertex of a draw, or none if any of them fails. The
/// caller then runs them triangle by triangle, which also names the failure.
fn run_together<'a>(
    program: Option<&emulator_shader::batch::Program>,
    mesh: &crate::meshes::Mesh,
    vertex: &dyn Fn(u32) -> VertexIds<'a>,
) -> Option<Ran> {
    let _timer = phase("vertices-together");
    let Some(program) = program else {
        note("vertices-alone-program");
        return None;
    };
    let ids = mesh.ids();
    add("vertices-run-here".into(), ids.len());
    let notes = Undo::start();
    let words = Words::default();
    let mut exports = Vec::with_capacity(ids.len());
    for ids in ids.chunks(LANES) {
        let lanes: Vec<_> = ids.iter().map(|&id| vertex(id)).collect();
        let done = match Vertices(&lanes, &words).outputs(program) {
            Ok(done) => done,
            Err(kind) => {
                notes.undo();
                note_text(format!("vertices-alone-{kind}"));
                return None;
            }
        };
        exports.extend(done);
    }
    Some(Ran {
        ids: ids.to_vec(),
        exports,
    })
}

/// How many of the first `wanted` instances after `instance` cover nothing.
/// Looks no further than the first one that does or cannot be run.
fn empty_instances<'a>(
    program: &emulator_shader::batch::Program,
    triangles: &[[u32; 3]],
    vertex: &dyn Fn(u32, u32) -> VertexIds<'a>,
    valid_layer: Option<&dyn Fn(u32) -> bool>,
    instance: u32,
    wanted: u32,
) -> u32 {
    let mut ids = triangles.concat();
    ids.sort_unstable();
    ids.dedup();
    let instances = (1..=wanted).map_while(|n| instance.checked_add(n));
    let all: Vec<_> = instances
        .flat_map(|instance| ids.iter().map(move |&id| (instance, id)))
        .collect();
    let words = Words::default();
    let mut done = Vec::new();
    let mut empty = 0;
    for part in all.chunks(LANES) {
        let lanes: Vec<_> = part.iter().map(|&(i, id)| vertex(i, id)).collect();
        // Nothing seen here belongs to a draw that is made.
        let notes = Undo::start();
        let results = Vertices(&lanes, &words).run(program);
        notes.undo();
        let Some(results) = results else {
            break;
        };
        done.extend(results);
        while done.len() >= ids.len() {
            let one = ids.iter().copied().zip(done.drain(..ids.len())).collect();
            if !covers_nothing(triangles, &one, valid_layer) {
                return empty;
            }
            empty += 1;
        }
    }
    empty
}

/// Everything one look at the following instances depended on, and its answer.
///
/// Games launch the same thousands of empty instances in every picture. Reading
/// what they read again is far cheaper than running them again.
struct KnownEmpty {
    /// Also keeps the program alive, so its address names it.
    program: Program,
    triangles: Vec<[u32; 3]>,
    instance: u32,
    wanted: u32,
    seen: Seen,
    empty: u32,
}
/// Values by where they were read. A failed read is an answer as well.
#[derive(Default)]
struct Seen {
    constants: BTreeMap<(u8, u32), Option<u32>>,
    globals: BTreeMap<(u64, usize), Option<[u8; 16]>>,
    inputs: BTreeMap<(u32, u16), Option<u32>>,
    layers: BTreeMap<u32, bool>,
    looks: BTreeMap<(u16, Look), Option<[u32; 4]>>,
    /// Too much was read.
    untold: bool,
}
impl Seen {
    /// More than all words of a constant bank, which instances often index.
    const MAX: usize = 1 << 17;
    fn is_full(&self) -> bool {
        self.constants.len() + self.globals.len() + self.inputs.len() + self.looks.len()
            >= Self::MAX
    }
}
/// Looks remembered at a time. The oldest goes first.
const KNOWN_EMPTY: usize = 64;
thread_local! {
    static EMPTY: std::cell::RefCell<std::collections::VecDeque<KnownEmpty>> = Default::default();
}

/// As [`empty_instances`], but answers from memory if nothing it read changed.
/// All reads go through the callbacks of this draw either way.
fn empty_instances_again(
    program: &Program,
    triangles: &[[u32; 3]],
    reads: VertexIds<'_>,
    valid_layer: Option<&dyn Fn(u32) -> bool>,
    wanted: u32,
) -> u32 {
    let Some(batch) = program.vertex().batch.as_ref() else {
        return 0;
    };
    let instance = reads.instance;
    let global = |address, size| reads.global.and_then(|read| read(address, size));
    let input = |vertex, attr| reads.input.and_then(|all| all.one(vertex, attr));
    let valid = |layer| valid_layer.is_some_and(|valid| valid(layer));
    let known = EMPTY.with_borrow_mut(|all| {
        let at = all.iter().position(|k| {
            std::rc::Rc::ptr_eq(&k.program, program)
                && (k.instance, k.wanted) == (instance, wanted)
                && k.triangles == triangles
        });
        let Some(at) = at else {
            note("empty-unmatched");
            return None;
        };
        let Seen {
            constants,
            globals,
            inputs,
            layers,
            looks,
            ..
        } = &all[at].seen;
        let changed = if constants
            .iter()
            .any(|(&(b, o), &v)| (reads.read)(b, o) != v)
        {
            "empty-changed-constant"
        } else if globals.iter().any(|(&(a, s), &v)| global(a, s) != v) {
            "empty-changed-global"
        } else if inputs.iter().any(|(&(i, a), &v)| input(i, a) != v) {
            "empty-changed-input"
        } else if layers.iter().any(|(&layer, &v)| valid(layer) != v) {
            "empty-changed-layer"
        } else if looks
            .iter()
            .any(|(&(h, look), &v)| reads.answer(h, look) != v)
        {
            "empty-changed-texture"
        } else {
            note("empty-known");
            return Some(all[at].empty);
        };
        note(changed);
        all.remove(at);
        None
    });
    if let Some(known) = known {
        return known;
    }
    let seen = std::cell::RefCell::new(Seen::default());
    macro_rules! told {
        ($kind:ident, $key:expr, $value:expr) => {{
            let value = $value;
            let mut seen = seen.borrow_mut();
            if seen.is_full() {
                seen.untold = true;
            } else {
                seen.$kind.insert($key, value);
            }
            value
        }};
    }
    let read = |b, o| told!(constants, (b, o), (reads.read)(b, o));
    let global = |a, s| told!(globals, (a, s), global(a, s));
    let input = |i, a| told!(inputs, (i, a), input(i, a));
    let valid = |layer| told!(layers, layer, valid(layer));
    let looks = |handle, look, answer| {
        told!(looks, (handle, look), answer);
    };
    let empty = empty_instances(
        batch,
        triangles,
        &|instance, vertex| VertexIds {
            read: &read,
            textures: reads.textures,
            prepare: reads.prepare,
            looks: Some(&looks),
            global: reads.global.is_some().then_some(&global as _),
            input: reads.input.is_some().then_some(&input as _),
            vertex,
            instance,
        },
        valid_layer.is_some().then_some(&valid as _),
        instance,
        wanted,
    );
    let seen = seen.into_inner();
    if seen.untold {
        note("empty-untold-full");
    } else {
        EMPTY.with_borrow_mut(|all| {
            if all.len() >= KNOWN_EMPTY {
                all.pop_front();
            }
            all.push_back(KnownEmpty {
                program: program.clone(),
                triangles: triangles.to_vec(),
                instance,
                wanted,
                seen,
                empty,
            });
        });
    }
    empty
}

/// What decides early whether a triangle of a draw is seen.
struct Sight {
    viewport: [f32; 6],
    range: Result<DepthRange, &'static str>,
    /// The winding of front faces, and which side is not drawn.
    cull: Option<(u32, u32)>,
    /// Only if the triangle covers just the pixels whose centers it covers.
    rect: Option<[u32; 4]>,
    /// All triangles have to be on this layer, if the program chooses one.
    layer: Option<u32>,
}
impl Sight {
    /// Why nothing is seen of a triangle, by the name `raster` counts it
    /// under. None if something may be, or if `raster` has to look.
    fn hides(&self, corners: &[Exports; 3]) -> Option<&'static str> {
        let number = |v: &Exports, at| {
            let value = f32::from_bits(*v.get(&at)?);
            value.is_finite().then_some(f64::from(value))
        };
        let mut xy = [[0.; 2]; 3];
        for (xy, v) in xy.iter_mut().zip(corners) {
            *xy = [number(v, 0x70)?, number(v, 0x74)?];
            if v.get(&0x64).copied() != self.layer {
                return None;
            }
        }
        if degenerate(xy) {
            return Some("degenerate-skipped");
        }
        let [sx, sy, sz, ox, oy, oz] = self.viewport.map(f64::from);
        let clip = depth_clip(corners, [sz, oz], || self.range).ok()?;
        let area = homogeneous_area(corners)?;
        if area == 0. {
            return Some("zero-area");
        }
        if clip == DepthClip::Nothing {
            return Some("depth-clipped");
        }
        if let Some((front, mode)) = self.cull {
            let area = area * sx * sy;
            if !area.is_normal() {
                return None;
            }
            let facing = match front {
                0x900 => area > 0.,
                0x901 => area < 0.,
                _ => return None,
            };
            if match mode {
                0x404 => facing,
                0x405 => !facing,
                0x408 => true,
                _ => return None,
            } {
                return Some("culled");
            }
        }
        let [x0, y0, x1, y1] = self.rect?.map(f64::from);
        // A device moves corners to a grid of at most a 256th of a pixel.
        const NEAR: f64 = 1. / 64.;
        let mut w = [0.; 3];
        for (w, v) in w.iter_mut().zip(corners) {
            *w = number(v, 0x7c)?;
        }
        if clip != DepthClip::Whole && w.iter().any(|&w| w <= 0.) {
            // How far a point is beyond a side, times its W, is linear. If it
            // is positive at all corners, it is where a pixel is seen too.
            let beyond = |scale: f64, origin: f64, axis: usize, limit: f64, sign: f64| {
                xy.iter()
                    .zip(w)
                    .all(|(p, w)| sign * (scale * p[axis] + (origin - limit) * w) > 0.)
            };
            return (beyond(sx, ox, 0, x0 - NEAR, -1.)
                || beyond(sx, ox, 0, x1 + NEAR, 1.)
                || beyond(sy, oy, 1, y0 - NEAR, -1.)
                || beyond(sy, oy, 1, y1 + NEAR, 1.))
            .then_some("off-screen");
        }
        let mut window = [[0.; 2]; 3];
        for ((out, w), [x, y]) in window.iter_mut().zip(w).zip(xy) {
            *out = [ox + sx * x / w, oy + sy * y / w];
        }
        let misses = |axis: usize, low: f64, high: f64| {
            let v = window.map(|p| p[axis]);
            let first = (v[0].min(v[1]).min(v[2]) - NEAR - 0.5).ceil().max(low);
            let last = (v[0].max(v[1]).max(v[2]) + NEAR - 0.5).floor();
            first > last.min(high - 1.)
        };
        let finite = window.iter().flatten().all(|v| v.is_finite());
        (finite && (misses(0, x0, x1) || misses(1, y0, y1))).then_some("between-pixels")
    }
}
/// What a triangle that was left to a device has in common with others of its
/// draw, which can follow it without all the checks.
pub(crate) struct Way {
    viewport: [f32; 6],
    range: Result<DepthRange, &'static str>,
    window: Option<crate::accel::WindowDepth>,
    rect: [u32; 4],
    exports_layer: bool,
    layer: u32,
    /// The sign of the area, where the side that is seen matters.
    clockwise: Option<bool>,
    /// The value of [`FRONT`] if the program reads it.
    front: Option<u32>,
    fragment: Program,
}
/// Whether triangle `n` was left to a device like one before it.
pub(crate) fn goes_along(launch: &crate::fragment_texture::LaunchImages, n: u32) -> bool {
    let Some(way) = launch.way.get() else {
        return false;
    };
    let corners = || {
        let ids = launch.triangles.get()?.as_ref()?.get(n as usize)?;
        let vertices = launch.vertices.borrow();
        let [a, b, c] = ids.each_ref().map(|id| vertices.get(id).cloned());
        Some([a?, b?, c?])
    };
    let Some(mut exports) = corners() else {
        return false;
    };
    let layer = way.exports_layer.then_some(way.layer);
    if exports.iter().any(|v| v.get(&0x64).copied() != layer) {
        return false;
    }
    let depths = [way.viewport[2], way.viewport[5]].map(f64::from);
    if depth_clip(&exports, depths, || way.range) != Ok(DepthClip::Whole) {
        return false;
    }
    let area = homogeneous_area(&exports).unwrap_or(0.)
        * f64::from(way.viewport[0])
        * f64::from(way.viewport[1]);
    if !area.is_normal() || way.clockwise.is_some_and(|c| c != (area > 0.)) {
        return false;
    }
    let Some(projection) = Projection::new(&exports, way.viewport) else {
        return false;
    };
    for v in &mut exports {
        if let Some(front) = way.front {
            v.insert(FRONT, front);
        }
        v.complete(&way.fragment.fragment().varyings);
    }
    let taken = crate::accel::again(&crate::accel::Corners {
        exports: &exports,
        viewport: way.viewport,
        window: way.window,
        bounds: projection.bounds(way.rect),
        primitive: n,
        layer: way.layer,
    });
    if taken {
        note("alike-triangle");
    }
    taken
}
/// Whether every triangle would be skipped as degenerate and none refused.
fn covers_nothing(
    triangles: &[[u32; 3]],
    vertices: &Ran,
    valid_layer: Option<&dyn Fn(u32) -> bool>,
) -> bool {
    let point = |id: &u32| {
        let v = vertices.get(id)?;
        let [x, y] = [0x70, 0x74].map(|at| v.get(&at).map(|&b| f64::from(f32::from_bits(b))));
        Some([x.filter(|x| x.is_finite())?, y.filter(|y| y.is_finite())?])
    };
    let layers = |ids: &[u32; 3]| {
        let [a, b, c] = ids.map(|id| vertices.get(&id).and_then(|v| v.get(&0x64)));
        a == b
            && b == c
            && match (valid_layer, a) {
                (None, None) => true,
                (Some(valid), Some(&layer)) => valid(layer),
                _ => false,
            }
    };
    triangles.iter().all(|ids| {
        let [Some(a), Some(b), Some(c)] = ids.each_ref().map(point) else {
            return false;
        };
        degenerate([a, b, c]) && layers(ids)
    })
}

fn degenerate([a, b, c]: [[f64; 2]; 3]) -> bool {
    (b[0] - a[0]) * (c[1] - a[1]) == (b[1] - a[1]) * (c[0] - a[0])
}

fn procedural_vertices(
    exports: &mut [Exports; 3],
    launch: TriangleIds,
    indexed: Option<([u32; 3], &dyn Attributes)>,
    valid_layer: Option<&dyn Fn(u32) -> bool>,
    listing: &Listing,
    graph: &Cfg,
    batch: Option<&emulator_shader::batch::Program>,
    settle: Option<&VertexOutputs>,
    known: Option<Vec<Exports>>,
    read: &dyn Fn(u8, u32) -> Option<u32>,
    textures: Option<
        &dyn Fn(u16, Option<u32>) -> Option<std::sync::Arc<crate::fragment_texture::Image>>,
    >,
    prepare: Option<&dyn Fn(&crate::fragment_texture::Image) -> Option<()>>,
    global: Option<&dyn Fn(u64, usize) -> Option<[u8; 16]>>,
) -> Result<u32, &'static str> {
    use emulator_shader::exec::{run, ExecError, State};
    let mut xy = [[0f64; 2]; 3];
    let mut layer = None;
    let vertices = [0, 1, 2].map(|vertex| VertexIds {
        looks: None,
        read,
        textures,
        prepare,
        global,
        input: indexed.map(|(_, f)| f),
        vertex: indexed.map_or_else(
            || launch.first + vertex as u32,
            |(indices, _)| indices[vertex],
        ),
        instance: launch.instance,
    });
    // A failure is reported by running the vertices one after another.
    let mut together = known.or_else(|| {
        let notes = Undo::start();
        let outputs = Vertices(&vertices, &Words::default()).run(batch?);
        if outputs.is_none() {
            notes.undo();
        }
        outputs
    });
    for (vertex, point) in xy.iter_mut().enumerate() {
        let ids = &vertices[vertex];
        let done = together.as_mut().map(|t| std::mem::take(&mut t[vertex]));
        let run = || match done {
            Some(outputs) => Ok(outputs),
            None => run(listing, graph, ids, State::default(), 4096)
                .map(|s| s.vertex_outputs.into_iter().collect()),
        };
        let mut outputs: Exports = match run() {
            Ok(outputs) => outputs,
            Err(ExecError::Constant { .. }) => return Err("id-probe-needs-constant"),
            Err(ExecError::Attribute { .. }) => return Err("id-probe-needs-attribute"),
            Err(ExecError::StepBudget) => return Err("id-probe-budget"),
            Err(ExecError::IndirectTarget { .. }) => return Err("id-probe-indirect-target"),
            Err(ExecError::Texture { at, handle }) => {
                note(if handle == 0 {
                    "vtx-tex-handle-zero"
                } else {
                    "vtx-tex-handle-nonzero"
                });
                if let Some((_, decoded)) = listing.instructions.iter().find(|(o, _)| *o == at) {
                    note(match decoded.instr {
                        emulator_shader::maxwell::Instr::Texs { kind: 1, .. } => "vtx-tex-texs-1",
                        emulator_shader::maxwell::Instr::Texs { kind: 2, .. } => "vtx-tex-texs-2",
                        emulator_shader::maxwell::Instr::Texs { kind: 3, .. } => "vtx-tex-texs-3",
                        emulator_shader::maxwell::Instr::Tex { blod: 1, .. } => "vtx-tex-lz",
                        emulator_shader::maxwell::Instr::Tex { blod: 2, .. } => "vtx-tex-lb",
                        emulator_shader::maxwell::Instr::TldsArray { .. } => "vtx-tex-tlds-array",
                        emulator_shader::maxwell::Instr::Tlds2d { .. } => "vtx-tex-tlds-2d",
                        emulator_shader::maxwell::Instr::TextureSize { .. } => "vtx-tex-txq",
                        _ => "vtx-tex-other",
                    });
                }
                return Err("id-probe-texture");
            }
            Err(ExecError::BadCompare { .. }) => return Err("id-probe-bad-compare"),
            Err(ExecError::BadBoolOp { .. }) => return Err("id-probe-bad-bool-op"),
            Err(ExecError::BadScale { .. }) => return Err("id-probe-bad-scale"),
            Err(ExecError::Unsupported { instr, .. }) => {
                use emulator_shader::maxwell::Instr;
                note(match instr {
                    Instr::Csetp { test, .. } => {
                        note(match test {
                            0 => "vtx-csetp-0",
                            1 => "vtx-csetp-1",
                            2 => "vtx-csetp-2",
                            3 => "vtx-csetp-3",
                            4 => "vtx-csetp-4",
                            5 => "vtx-csetp-5",
                            6 => "vtx-csetp-6",
                            7 => "vtx-csetp-7",
                            8 => "vtx-csetp-8",
                            9 => "vtx-csetp-9",
                            10 => "vtx-csetp-10",
                            11 => "vtx-csetp-11",
                            12 => "vtx-csetp-12",
                            13 => "vtx-csetp-13",
                            14 => "vtx-csetp-14",
                            15 => "vtx-csetp-15",
                            _ => "vtx-csetp-hi",
                        });
                        "vtx-csetp"
                    }
                    Instr::Extend { .. } => "vtx-extend",
                    Instr::I2f { .. } => "vtx-i2f",
                    Instr::Iset { .. } => "vtx-iset",
                    Instr::Iadd { .. } => "vtx-iadd",
                    Instr::Shift { .. } => "vtx-shift",
                    Instr::Xmad { .. } => "vtx-xmad",
                    Instr::LoadConstant { .. } => "vtx-ldc",
                    Instr::LoadGlobal { .. } => "vtx-ldg",
                    Instr::Mufu { .. } => "vtx-mufu",
                    Instr::TexOther { top } => {
                        emulator_shader::census::identify((top as u64) << 48)
                            .unwrap_or("vtx-tex-other")
                    }
                    _ => "vtx-other-unsupported",
                });
                return Err("id-probe-blocked");
            }
            Err(_) => return Err("id-probe-blocked"),
        };
        if let Some(facts) = settle {
            outputs.settle(facts, valid_layer.is_some());
        }
        let slice = match (valid_layer, outputs.get(&0x64)) {
            (None, None) => 0,
            (None, Some(_)) => return Err("unexpected-layer"),
            (Some(_), None) => return Err("id-probe-no-layer"),
            (Some(check), Some(&slice)) if check(slice) => slice,
            _ => {
                note_layer_steps(listing, graph, ids);
                return Err("id-probe-invalid-layer");
            }
        };
        if vertex == 0 && valid_layer.is_some() && slice > launch.instance {
            note_text(format!(
                "layer-above-instance-{}",
                i64::from(slice) - i64::from(launch.instance)
            ));
        }
        if layer.replace(slice).is_some_and(|old| old != slice) {
            return Err("id-probe-mixed-layer");
        }
        for (lane, address) in point.iter_mut().zip([0x70, 0x74]) {
            let Some(&value) = outputs.get(&address) else {
                return Err("id-probe-no-xy");
            };
            *lane = f64::from(f32::from_bits(value));
            if !lane.is_finite() {
                return Err("id-probe-nonfinite");
            }
        }
        exports[vertex] = outputs;
    }
    let [a, b, c] = xy;
    if degenerate(xy) {
        note(if a == [0., 0.] && b == [0., 0.] && c == [0., 0.] {
            "degenerate-zero"
        } else if a == b && b == c {
            "degenerate-point"
        } else if a == b || b == c || a == c {
            "degenerate-edge"
        } else {
            "degenerate-collinear"
        });
        Err("id-probe-degenerate")
    } else {
        layer.ok_or("id-probe-no-layer")
    }
}

/// Screen barycentrics for one sample, divided by the three explicit
/// vertex W values. IPA.MUL applies its own multiplier in the executor.
pub(crate) struct Perspective<'a> {
    exports: &'a [Exports; 3],
    weights: [f64; 3],
    depth_transform: [f64; 2],
}
// Compute the projection once per triangle. A failed projection must
// remain distinguishable from a pixel outside a valid primitive.
pub(crate) struct Projection {
    /// Window positions, unless a corner has no projection.
    xy: Option<[[f64; 2]; 3]>,
    /// A point on the edge opposite each corner, and the edge's direction.
    edges: [[[f64; 2]; 2]; 3],
    divisor: [f64; 3],
    inclusive: [bool; 3],
    depth_transform: [f64; 2],
    /// Clip-space Z of the corners, when some pixels are outside the range.
    clip: Option<([f64; 3], DepthRange)>,
    /// What polygon offset added to `depth_transform`, after clipping, and the
    /// range that the result is limited to.
    offset: Option<(f64, DepthRange)>,
    /// Conservative rasterization, when it is on.
    reach: Option<Reach>,
}
/// How far a pixel's square extends past its center (NV_conservative_raster):
/// every pixel that the triangle touches is drawn, edges and corners included.
struct Reach {
    /// The largest change of each weight from the center to a corner.
    weights: [f64; 3],
    /// Centers of the pixels whose squares touch the triangle's bounding box.
    centers: [[f64; 2]; 2],
    /// Depths are extrapolated where the center is outside the triangle.
    range: DepthRange,
    /// The largest change of depth from the center to a corner, if the depth
    /// planes cut the triangle before it is rasterized.
    depth: f64,
}
/// A pixel that a triangle only touches can have its center beyond the plane
/// of the viewer, where 1/W is not positive. Attributes still follow their
/// planes there. That the chip does just this is an assumption.
fn extrapolated_w() -> Result<(), &'static str> {
    if !trial() {
        return Err("conservative-extrapolated-w");
    }
    note("assumed-extrapolated-w");
    Ok(())
}
/// The pixel attribute with all bits set where a triangle is seen from the
/// front, and none from behind.
pub(crate) const FRONT: u16 = 0x3fc;
/// How filled triangles become pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Fill {
    pub bias: Option<DepthBias>,
    pub conservative: bool,
    /// The winding of front faces, if it is known.
    pub front: Option<u32>,
    /// The stencil test of triangles seen from behind, if it is separate.
    pub back_stencil: Option<crate::stencil::FaceRegisters>,
    /// The clip distances that are on, one bit each, if it is known.
    pub clip: Option<u32>,
}
/// Polygon offset of filled triangles (SET_POLY_OFFSET_FILL): slope times the
/// steepest change per pixel, plus units times the least step of the format.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DepthBias {
    pub slope: f32,
    pub units: f32,
    /// Bound on the magnitude in the direction of its sign, or zero for none.
    pub clamp: f32,
}
impl DepthBias {
    /// `steepest` is the larger change of depth along one pixel in X or Y. A
    /// float target has the step of `largest`, the largest depth of the
    /// triangle, and a 24-bit integer one the same step everywhere.
    fn offset(self, steepest: f64, largest: Option<f64>) -> Option<f64> {
        let [slope, units, clamp] = [self.slope, self.units, self.clamp].map(f64::from);
        let step = largest.map_or(-24, |z| {
            ((z as f32).to_bits() >> 23 & 255).max(1) as i32 - 127 - 23
        });
        let step = 2f64.powi(step);
        let offset = slope * steepest + units * step;
        let offset = if clamp > 0. {
            offset.min(clamp)
        } else if clamp < 0. {
            offset.max(clamp)
        } else {
            offset
        };
        offset.is_finite().then_some(offset)
    }
}
/// What happens to window depths outside the viewport's depth range.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DepthRange {
    /// Only these depths are drawn. Infinite on a side that is not clipped.
    pub visible: [f64; 2],
    /// Triangles that lie wholly beyond one of these are not drawn at all.
    pub culled: [f64; 2],
    /// The range that drawn depths are clamped to before the depth test.
    pub clamp: [f64; 2],
}
impl DepthRange {
    /// Every depth is drawn, and those beyond zero and one as the nearer one.
    fn clamps_all(self) -> bool {
        let open = [f64::NEG_INFINITY, f64::INFINITY];
        self.visible == open && self.culled == open && self.clamp == [0., 1.]
    }
    /// Whether the device can treat whole triangles like this by itself.
    fn on_device(self) -> bool {
        self.visible == [0., 1.] || self.clamps_all()
    }
}
/// Twice the signed clip-space area. Its sign is the winding of the visible
/// part for any signs of W, and zero means that no pixel can be covered.
fn homogeneous_area(exports: &[Exports; 3]) -> Option<f64> {
    let v = exports.each_ref().map(|v| {
        [0x70, 0x74, 0x7c].map(|a| {
            v.get(&a)
                .map_or(f64::NAN, |&u| f64::from(f32::from_bits(u)))
        })
    });
    let c = cross(v[1], v[2]);
    let sum = v[0][0] * c[0] + v[0][1] * c[1] + v[0][2] * c[2];
    sum.is_finite().then_some(sum)
}
/// A triangle that covers a rectangle of the window whatever the viewport, at
/// a visible depth and from the side that is not culled.
fn stand_in(rect: [u32; 4], viewport: [f32; 6], cull: Option<(u32, u32)>) -> [Exports; 3] {
    let [x0, y0, x1, y1] = rect.map(|v| v as f32);
    let [sx, sy, _, ox, oy, _] = viewport;
    let mut corners = [
        [x0, y0],
        [x0 + 2. * (x1 - x0), y0],
        [x0, y0 + 2. * (y1 - y0)],
    ];
    // These are in clockwise order as seen.
    if cull.is_some_and(|(front, mode)| (front == 0x900) != (mode == 0x405)) {
        corners.swap(1, 2);
    }
    corners.map(|[x, y]| {
        let position = [(x - ox) / sx, (y - oy) / sy, 0.5, 1.];
        [0x70, 0x74, 0x78, 0x7c]
            .into_iter()
            .zip(position.map(f32::to_bits))
            .collect()
    })
}
fn cross(a: [f64; 3], b: [f64; 3]) -> [f64; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
/// What the depth planes leave of a triangle.
#[derive(Debug, PartialEq)]
enum DepthClip {
    Whole,
    Nothing,
    /// Pixels need a depth test, and maybe some corner is behind the viewer.
    Partial,
}
/// `range` is asked for only when it matters.
fn depth_clip(
    exports: &[Exports; 3],
    [scale, bias]: [f64; 2],
    range: impl FnOnce() -> Result<DepthRange, &'static str>,
) -> Result<DepthClip, &'static str> {
    let mut zw = [[0f32; 2]; 3];
    for (out, v) in zw.iter_mut().zip(exports) {
        *out = [
            f32::from_bits(*v.get(&0x78).ok_or("missing-z")?),
            f32::from_bits(*v.get(&0x7c).ok_or("missing-w")?),
        ];
    }
    if zw
        .iter()
        .all(|&[z, w]| w.is_normal() && w > 0. && (0.0..=w).contains(&z))
    {
        return Ok(DepthClip::Whole);
    }
    if zw.iter().flatten().any(|v| !v.is_finite()) {
        return Err("clip-nonfinite");
    }
    // No point between corners that all have W <= 0 is in front of the viewer.
    if zw.iter().all(|&[_, w]| w <= 0.) {
        return Ok(DepthClip::Nothing);
    }
    let [near, far] = range()?.culled;
    // Window depth is (scale * z + bias * w) / w, so for the visible W > 0 a
    // plane is linear in clip space: all corners outside means all is outside.
    let depth = zw.map(|v| {
        let [z, w] = v.map(f64::from);
        (scale * z + bias * w, w)
    });
    if depth.iter().all(|&(d, w)| d < near * w) || depth.iter().all(|&(d, w)| d > far * w) {
        return Ok(DepthClip::Nothing);
    }
    Ok(DepthClip::Partial)
}
fn edge(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}
/// [`edge`] with the direction already known.
#[inline]
fn side([a, d]: [[f64; 2]; 2], p: [f64; 2]) -> f64 {
    d[0] * (p[1] - a[1]) - d[1] * (p[0] - a[0])
}
impl Projection {
    pub(crate) fn new(exports: &[Exports; 3], viewport: [f32; 6]) -> Option<Self> {
        if !viewport.iter().all(|v| v.is_finite()) {
            return None;
        }
        let [sx, sy, sz, ox, oy, oz] = viewport.map(f64::from);
        let mut xy = [[0.; 2]; 3];
        let mut w = [0.; 3];
        for (i, v) in exports.iter().enumerate() {
            let coord = |a| v.get(&a).map(|&u| f64::from(f32::from_bits(u)));
            w[i] = coord(0x7c)?;
            if w[i] <= 0. || !(w[i] as f32).is_normal() || !(1.0 / w[i] as f32).is_normal() {
                return None;
            }
            xy[i] = [ox + sx * coord(0x70)? / w[i], oy + sy * coord(0x74)? / w[i]];
        }
        let direction = |u: [f64; 2], v: [f64; 2]| [u, [v[0] - u[0], v[1] - u[1]]];
        let [a, b, c] = xy;
        let area = edge(a, b, c);
        let divisor = w.map(|v| area * v);
        if !area.is_normal() || divisor.iter().any(|v| !v.is_normal()) {
            return None;
        }
        let inclusive = [(b, c), (c, a), (a, b)].map(|(u, v)| {
            let (u, v) = if area > 0. { (u, v) } else { (v, u) };
            v[1] < u[1] || (v[1] == u[1] && v[0] > u[0])
        });
        Some(Self {
            xy: Some(xy),
            edges: [direction(b, c), direction(c, a), direction(a, b)],
            divisor,
            inclusive,
            depth_transform: [sz, oz],
            clip: None,
            offset: None,
            reach: None,
        })
    }
    /// A triangle that crosses a depth plane or the plane of the viewer. Only
    /// pixels in front of the viewer and at a visible window depth remain.
    pub(crate) fn clipped(
        exports: &[Exports; 3],
        viewport: [f32; 6],
        range: DepthRange,
    ) -> Option<Self> {
        let coord = |v: &Exports, a| {
            let value = f64::from(f32::from_bits(*v.get(&a)?));
            value.is_finite().then_some(value)
        };
        let mut z = [0.; 3];
        for (z, v) in z.iter_mut().zip(exports) {
            *z = coord(v, 0x78)?;
        }
        // The ordinary projection also decides shared edges of its neighbours.
        if let Some(plain) = Self::new(exports, viewport) {
            return Some(Self {
                clip: Some((z, range)),
                ..plain
            });
        }
        if !viewport.iter().all(|v| v.is_finite()) {
            return None;
        }
        let [sx, sy, sz, ox, oy, oz] = viewport.map(f64::from);
        // Window positions times W. The weights c solve
        // sum(c * corner) = (x, y, 1), as after an ordinary projection, and
        // non-negative weights imply 1/W = sum(c) > 0.
        let mut v = [[0.; 3]; 3];
        for (v, e) in v.iter_mut().zip(exports) {
            let w = coord(e, 0x7c)?;
            *v = [
                sx * coord(e, 0x70)? + ox * w,
                sy * coord(e, 0x74)? + oy * w,
                w,
            ];
        }
        let mut edges = [[[0.; 2]; 2]; 3];
        let mut inclusive = [false; 3];
        let lines = [cross(v[1], v[2]), cross(v[2], v[0]), cross(v[0], v[1])];
        let area = v[0][0] * lines[0][0] + v[0][1] * lines[0][1] + v[0][2] * lines[0][2];
        if !area.is_normal() {
            return None;
        }
        for (i, [a, b, c]) in lines.into_iter().enumerate() {
            let square = a * a + b * b;
            // An edge at infinity has no direction on the screen.
            if !square.is_normal() || !c.is_finite() {
                return None;
            }
            edges[i] = [[-c * a / square, -c * b / square], [b, -a]];
            let [a, b] = [a, b].map(|v| v * area.signum());
            inclusive[i] = a > 0. || (a == 0. && b > 0.);
        }
        Some(Self {
            xy: None,
            edges,
            divisor: [area; 3],
            inclusive,
            depth_transform: [sz, oz],
            clip: Some((z, range)),
            offset: None,
            reach: None,
        })
    }
    /// The same triangle with its depths moved by a polygon offset. Which
    /// pixels are visible still depends on the depths before the move.
    pub(crate) fn biased(
        mut self,
        exports: &[Exports; 3],
        bias: DepthBias,
        range: DepthRange,
        float: bool,
    ) -> Option<Self> {
        let z = Self::corners(exports, 0x78)?;
        let w = Self::corners_w(exports)?;
        let [scale, base] = self.depth_transform;
        // Depth is linear on the screen, as the weights are.
        let slope = |axis: usize| {
            let part = |i: usize| self.edges[i][1][axis] * z[i] / self.divisor[i];
            (scale * (part(0) + part(1) + part(2))).abs()
        };
        let [near, far] = range.clamp;
        let mut largest = 0f64;
        for (z, w) in z.into_iter().zip(w) {
            // A corner behind the viewer: the visible part may reach any depth.
            let depth = if w > 0. { scale * z / w + base } else { far };
            largest = largest.max(depth.clamp(near, far));
        }
        let offset = bias.offset(slope(0).max(slope(1)), float.then_some(largest))?;
        self.depth_transform[1] += offset;
        self.offset = Some((offset, range));
        Some(self)
    }
    /// The same triangle drawing every pixel that it touches. Attributes are
    /// still taken at pixel centers, which the extension permits.
    pub(crate) fn conservative(
        mut self,
        exports: &[Exports; 3],
        viewport: [f32; 6],
        range: DepthRange,
    ) -> Result<Self, &'static str> {
        let mut weights = [0.; 3];
        for (i, out) in weights.iter_mut().enumerate() {
            let [_, [dx, dy]] = self.edges[i];
            *out = 0.5 * (dx.abs() + dy.abs()) / self.divisor[i].abs();
        }
        let Some(xy) = self.xy else {
            return self.conservative_cut(exports, viewport, range, weights);
        };
        let span = |axis: usize| {
            let v = xy.map(|p| p[axis]);
            [
                v[0].min(v[1]).min(v[2]) - 0.5,
                v[0].max(v[1]).max(v[2]) + 0.5,
            ]
        };
        let centers = [span(0), span(1)];
        // 1/W is linear on the screen and must stay positive where it is used.
        let w = Self::corners_w(exports).ok_or("missing-w")?;
        if w.iter().any(|&v| v != w[0]) {
            for x in centers[0] {
                for y in centers[1] {
                    let inverse: f64 = (0..3)
                        .map(|i| side(self.edges[i], [x, y]) / self.divisor[i])
                        .sum();
                    if inverse.is_nan() || inverse <= 0. {
                        extrapolated_w()?;
                    }
                }
            }
        }
        self.reach = Some(Reach {
            weights,
            centers,
            range,
            depth: 0.,
        });
        Ok(self)
    }
    /// [`Self::conservative`] for a triangle with a corner behind the viewer.
    /// The depth planes cut it first, and every pixel that touches what they
    /// leave is drawn.
    fn conservative_cut(
        mut self,
        exports: &[Exports; 3],
        viewport: [f32; 6],
        range: DepthRange,
        weights: [f64; 3],
    ) -> Result<Self, &'static str> {
        let [sx, sy, sz, ox, oy, oz] = viewport.map(f64::from);
        let mut corners = vec![];
        for v in exports {
            let coord = |a| v.get(&a).map(|&u| f64::from(f32::from_bits(u)));
            let all = || Some([coord(0x70)?, coord(0x74)?, coord(0x78)?, coord(0x7c)?]);
            let [x, y, z, w] = all().ok_or("missing-position")?;
            // Window positions and depth, all times W.
            corners.push([sx * x + ox * w, sy * y + oy * w, sz * z + oz * w, w]);
        }
        // Without a near plane the rest has no end. What is this close to the
        // viewer's own plane is far outside of every target.
        let least = corners.iter().fold(0f64, |m, v| m.max(v[3])) * 2f64.powi(-20);
        let [near, far] = range.visible;
        let mut planes = vec![[0., 0., 0., 1., -least]];
        if near.is_finite() {
            planes.push([0., 0., 1., -near, 0.]);
        }
        if far.is_finite() {
            planes.push([0., 0., -1., far, 0.]);
        }
        for plane in planes {
            let distance = |v: &[f64; 4]| (0..4).map(|i| plane[i] * v[i]).sum::<f64>() + plane[4];
            let mut rest = vec![];
            for (i, a) in corners.iter().enumerate() {
                let b = &corners[(i + 1) % corners.len()];
                let [da, db] = [distance(a), distance(b)];
                if da >= 0. {
                    rest.push(*a);
                }
                if (da > 0. && db < 0.) || (da < 0. && db > 0.) {
                    let f = da / (da - db);
                    rest.push(std::array::from_fn(|i| a[i] + f * (b[i] - a[i])));
                }
            }
            corners = rest;
        }
        // Nothing may be left, which then is near no pixel.
        let mut centers = [[f64::INFINITY, f64::NEG_INFINITY]; 2];
        for [x, y, _, w] in &corners {
            for (span, v) in centers.iter_mut().zip([x / w, y / w]) {
                *span = [span[0].min(v - 0.5), span[1].max(v + 0.5)];
            }
        }
        // 1/W is linear on the screen, so it is smallest at a corner, and must
        // stay positive half a pixel further on.
        let slope = |values: [f64; 3], axis: usize| -> f64 {
            // An edge in direction (x, y) weighs a step by (-y, x).
            let part = |i: usize| self.edges[i][1][axis] * values[i] / self.divisor[i];
            (part(0) + part(1) + part(2)).abs()
        };
        // Both axes count alike, so it does not matter which is which.
        let change = |values| 0.5 * (slope(values, 0) + slope(values, 1));
        let inverse = change([1.; 3]);
        if corners.iter().any(|v| !(1. / v[3] > inverse)) {
            extrapolated_w()?;
        }
        let z = Self::corners(exports, 0x78).ok_or("missing-z")?;
        self.reach = Some(Reach {
            weights,
            centers,
            range,
            depth: change(z.map(|z| sz * z)),
        });
        Ok(self)
    }
    /// Whether the edge opposite corner `i` keeps a pixel with this weight.
    #[inline]
    fn inside(&self, i: usize, w: f64, top_left: bool) -> bool {
        match &self.reach {
            Some(reach) => w.is_finite() & (w >= -reach.weights[i]),
            None => w.is_finite() & (w >= 0.) & (!top_left || w != 0. || self.inclusive[i]),
        }
    }
    /// The bounding box separates pixels beyond a sharp corner, which no
    /// single edge does.
    #[inline]
    fn near(&self, p: [f64; 2]) -> bool {
        self.reach.as_ref().is_none_or(|reach| {
            (0..2).all(|n| (reach.centers[n][0]..=reach.centers[n][1]).contains(&p[n]))
        })
    }
    fn corners_w(exports: &[Exports; 3]) -> Option<[f64; 3]> {
        let mut w = [0.; 3];
        for (w, v) in w.iter_mut().zip(exports) {
            *w = f64::from(f32::from_bits(*v.get(&0x7c)?));
        }
        Some(w)
    }
    fn visible(&self, weights: [f64; 3]) -> bool {
        let Some((z, range)) = self.clip else {
            return true;
        };
        let [scale, bias] = self.depth_transform;
        let bias = bias - self.offset.map_or(0., |(offset, _)| offset);
        let sum: f64 = weights.iter().zip(z).map(|(w, z)| w * z).sum();
        let [near, far] = range.visible;
        let slack = self.reach.as_ref().map_or(0., |reach| reach.depth);
        (near - slack..=far + slack).contains(&(scale * sum + bias))
    }
    /// The depth the depth buffer sees for an interpolated window depth.
    pub(crate) fn stored_depth(&self, bits: u32) -> u32 {
        let range = self.offset.map(|(_, range)| range);
        let reach = self.reach.as_ref().map(|reach| reach.range);
        match range.or(self.clip.map(|(_, range)| range)).or(reach) {
            Some(DepthRange { clamp, .. }) => {
                let [near, far] = clamp.map(|v| v as f32);
                f32::from_bits(bits).clamp(near, far).to_bits()
            }
            None => bits,
        }
    }
    /// Part of `rect` whose pixel centers can be covered. One extra pixel on
    /// each side absorbs rounding, so `sample` still decides every candidate.
    fn bounds(&self, [x0, y0, x1, y1]: [u32; 4]) -> [u32; 4] {
        let ends = match (self.xy, &self.reach) {
            (Some(xy), _) => [0, 1].map(|axis| {
                let v = xy.map(|p| p[axis]);
                [v[0].min(v[1]).min(v[2]), v[0].max(v[1]).max(v[2])]
            }),
            (None, Some(reach)) => reach.centers,
            (None, None) => return [x0, y0, x1, y1],
        };
        let span = |axis: usize, lo: u32, hi: u32| {
            let min = ends[axis][0].floor() - 1.;
            let max = ends[axis][1].ceil() + 1.;
            // Float-to-integer casts saturate, so huge coordinates are safe.
            let start = (min as u32).clamp(lo, hi);
            (start, (max as u32).clamp(start, hi))
        };
        let (x0, x1) = span(0, x0, x1);
        let (y0, y1) = span(1, y0, y1);
        [x0, y0, x1, y1]
    }
    pub(crate) fn sample<'a>(
        &self,
        exports: &'a [Exports; 3],
        pixel: [u32; 2],
        top_left: bool,
    ) -> Option<Perspective<'a>> {
        let p = pixel.map(|v| f64::from(v) + 0.5);
        let mut weights = self.edges.map(|e| side(e, p));
        for (i, w) in weights.iter_mut().enumerate() {
            *w /= self.divisor[i];
            if !self.inside(i, *w, top_left) {
                return None;
            }
        }
        if !self.near(p) || !self.visible(weights) {
            return None;
        }
        Some(Perspective {
            exports,
            weights,
            depth_transform: self.depth_transform,
        })
    }
}
/// Barycentric weights of up to sixteen pixel centers, by corner.
pub(crate) type Weights = [[f64; LANES]; 3];
impl Projection {
    /// [`Self::sample`] with the top-left rule for sixteen pixels from `x` on
    /// one row. Weights are only meaningful for the covered lanes returned.
    pub(crate) fn sample_row(&self, x: u32, y: u32, out: &mut Weights) -> Mask {
        let py = f64::from(y) + 0.5;
        let mut covered = [true; LANES];
        for (i, e) in self.edges.into_iter().enumerate() {
            let row = &mut out[i];
            for (lane, w) in row.iter_mut().enumerate() {
                let px = f64::from(x + lane as u32) + 0.5;
                *w = side(e, [px, py]) / self.divisor[i];
            }
            for (ok, &w) in covered.iter_mut().zip(row.iter()) {
                *ok &= self.inside(i, w, true);
            }
        }
        if self.reach.is_some() {
            for (lane, ok) in covered.iter_mut().enumerate() {
                *ok = *ok && self.near([f64::from(x + lane as u32) + 0.5, py]);
            }
        }
        if self.clip.is_some() {
            for (lane, ok) in covered.iter_mut().enumerate() {
                *ok = *ok && self.visible([out[0][lane], out[1][lane], out[2][lane]]);
            }
        }
        (0..LANES).fold(0, |m, i| m | Mask::from(covered[i]) << i)
    }
    /// One attribute at the three corners, as [`Perspective::interpolate`] uses it.
    pub(crate) fn corners(exports: &[Exports; 3], attr: u16) -> Option<[f64; 3]> {
        let mut out = [1.; 3];
        for (out, vertex) in out.iter_mut().zip(exports) {
            if attr != 0x7c {
                *out = f64::from(f32::from_bits(*vertex.get(&attr)?));
            }
        }
        Some(out)
    }
    /// [`Perspective::interpolate`] for every lane, without its finite check.
    #[inline]
    pub(crate) fn interpolate_lanes(
        &self,
        corners: [f64; 3],
        weights: &Weights,
        attr: u16,
    ) -> Lanes {
        let [scale, bias] = self.depth_transform;
        let mut out = [0; LANES];
        for (i, out) in out.iter_mut().enumerate() {
            let mut sum = 0.;
            for (w, v) in weights.iter().zip(corners) {
                sum += w[i] * v;
            }
            if attr == 0x78 {
                sum = scale * sum + bias;
            }
            *out = (sum as f32).to_bits();
        }
        out
    }
    pub(crate) fn perspective<'a>(
        &self,
        exports: &'a [Exports; 3],
        weights: [f64; 3],
    ) -> Perspective<'a> {
        Perspective {
            exports,
            weights,
            depth_transform: self.depth_transform,
        }
    }
}
impl<'a> Perspective<'a> {
    pub(crate) fn at_pixel(
        exports: &'a [Exports; 3],
        viewport: [f32; 6],
        pixel: [u32; 2],
    ) -> Option<Self> {
        Projection::new(exports, viewport)?.sample(exports, pixel, false)
    }
    pub(crate) fn interpolate(&self, attr: u16) -> Option<u32> {
        let mut sum = 0.;
        for (vertex, weight) in self.exports.iter().zip(self.weights) {
            sum += if attr == 0x7c {
                weight
            } else {
                weight * f64::from(f32::from_bits(*vertex.get(&attr)?))
            };
        }
        // Window Z is screen-linear in z_clip / w_clip. Unlike a
        // smooth varying it is never divided by the interpolated 1/W.
        if attr == 0x78 {
            let [scale, bias] = self.depth_transform;
            sum = scale * sum + bias;
        }
        let f = sum as f32;
        f.is_finite().then_some(f.to_bits())
    }
}

/// Interpolants for a single pixel center.
pub(crate) struct FlatLayer<'a, 'i> {
    pub(crate) global: Option<&'a dyn Fn(u64, usize) -> Option<[u8; 16]>>,
    pub(crate) maximum: Option<&'a dyn Fn(u32, [u32; 3], u32) -> bool>,
    pub(crate) store: Option<&'a dyn Fn(u32, [u32; 3], [u32; 4]) -> bool>,
    /// Where one lane of a batch keeps its surface operations for later.
    pub(crate) log: Option<(&'a crate::shade::Log, usize)>,
    pub(crate) prepare: Option<&'a dyn Fn(&crate::fragment_texture::Image) -> Option<()>>,
    pub(crate) textures: Option<&'a dyn Fn(u16, Option<u32>) -> Option<crate::shade::ImageRef<'i>>>,
    /// Set while a worker waits for an input, so its absence is not diagnosed.
    pub(crate) missed: Option<&'a std::cell::Cell<Option<crate::shade::Miss>>>,
    pub(crate) perspective: Option<Perspective<'a>>,
    pub(crate) pixel: [u32; 2],
    pub(crate) layer: u32,
    pub(crate) primitive: Option<u32>,
    pub(crate) read: &'a dyn Fn(u8, u32) -> Option<u32>,
}
impl emulator_shader::exec::Environment for FlatLayer<'_, '_> {
    fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
        (self.global?)(address, size)
    }
    fn max_array_2d(&self, h: u32, c: [u32; 3], v: u32) -> bool {
        if let Some((log, lane)) = self.log {
            let write = crate::shade::Write::Max(h, c, v);
            log.borrow_mut().push((lane, write));
            return true;
        }
        self.maximum.is_some_and(|f| f(h, c, v))
    }
    fn store_array_2d(&self, h: u32, c: [u32; 3], v: [u32; 4]) -> bool {
        if let Some((log, lane)) = self.log {
            let write = crate::shade::Write::Store(h, c, v);
            log.borrow_mut().push((lane, write));
            return true;
        }
        self.store.is_some_and(|f| f(h, c, v))
    }
    fn texel_array_2d(&self, h: u16, layer: u32, xy: [i32; 2]) -> Option<[f32; 4]> {
        let im = (self.textures?)(h, Some(layer))?;
        (self.prepare?)(&im)?;
        im.fetch(xy).or_else(|| {
            if ROBUST_ARRAY.get() && trial() {
                if let Some(border) = im.array_border(xy) {
                    note("experimental-array-border");
                    return Some(border);
                }
            }
            note("array-coordinate");
            if self.pixel == [0, 0] {
                note("array-origin");
            }
            if xy.iter().any(|&v| v < 0) {
                note("array-negative");
            }
            if xy.iter().any(|&v| v == -1) {
                note("array-before");
            }
            if xy.iter().zip(im.size()).any(|(&v, n)| v as u32 == n) {
                note("array-after");
            }
            None
        })
    }
    fn texel_2d(&self, h: u16, xy: [i32; 2]) -> Option<[f32; 4]> {
        let im = (self.textures?)(h, None)?;
        (self.prepare?)(&im)?;
        im.fetch(xy)
    }
    fn texel_lod_2d(&self, h: u16, xy: [i32; 2], lod: u32) -> Option<[f32; 4]> {
        let image = (self.textures?)(h, None)?;
        let level = image.level(lod).or_else(|| {
            if trial() {
                note("fetch-mip");
            }
            None
        })?;
        (self.prepare?)(level)?;
        level.fetch(xy).or_else(|| {
            if trial() {
                note(if xy.iter().any(|&v| v < 0) {
                    "fetch-negative"
                } else {
                    "fetch-size"
                });
            }
            None
        })
    }
    fn texture_size_2d(&self, h: u16, lod: u32) -> Option<[u32; 2]> {
        // The layers of an array all have one size.
        let textures = self.textures?;
        let view = textures(h, None).or_else(|| textures(h, Some(0)))?;
        Some(view.level(lod)?.size())
    }
    fn texture_2d(&self, h: u16, x: f32, y: f32, lod: f32, offset: [i32; 2]) -> Option<[f32; 4]> {
        (self.textures?)(h, None)?
            .sample_with([x, y], offset, lod, self.prepare?)
            .or_else(|| {
                let waiting = self.missed.is_some_and(|m| m.get().is_some());
                if trial() && !waiting {
                    note(if lod.is_finite() {
                        "sample-coordinate"
                    } else {
                        "sample-lod"
                    });
                }
                None
            })
    }
    fn texture_2d_bias(
        &self,
        h: u16,
        x: f32,
        y: f32,
        bias: f32,
        offset: [i32; 2],
    ) -> Option<[f32; 4]> {
        if !bias.is_finite() || (self.textures?)(h, None)?.level(1).is_some() {
            return None;
        }
        let im = (self.textures?)(h, None)?;
        (self.prepare?)(&im)?;
        im.sample([x, y], offset)
    }
    fn gather_2d(&self, h: u16, uv: [f32; 2], component: u8) -> Option<[f32; 4]> {
        (self.textures?)(h, None)?.gather(uv, component, self.prepare?)
    }
    fn texture_array_2d(
        &self,
        h: u16,
        layer: u32,
        uv: [f32; 2],
        implicit: bool,
    ) -> Option<[f32; 4]> {
        let im = (self.textures?)(h, Some(layer))?;
        if implicit && im.level(1).is_some() {
            return None;
        }
        im.sample_with(uv, [0; 2], 0., self.prepare?)
    }
    fn texture_array_2d_bias(
        &self,
        h: u16,
        layer: u32,
        uv: [f32; 2],
        bias: f32,
    ) -> Option<[f32; 4]> {
        if !bias.is_finite() {
            return None;
        }
        let im = (self.textures?)(h, Some(layer))?;
        if im.level(1).is_some() {
            return None;
        }
        im.sample_with(uv, [0; 2], 0., self.prepare?)
    }
    // Captured volumes have a single level, so a bias cannot select another.
    fn texture_3d(&self, h: u16, uvw: [f32; 3], bias: Option<f32>) -> Option<[f32; 4]> {
        if bias.is_some_and(|b| !b.is_finite()) {
            return None;
        }
        let im = (self.textures?)(h, None)?;
        (self.prepare?)(&im)?;
        im.sample_volume(uvw)
    }
    fn texture_cube(&self, h: u16, direction: [f32; 3], lod: f32) -> Option<[f32; 4]> {
        let im = (self.textures?)(h, None)?;
        im.sample_cube(direction, lod, self.prepare?)
    }
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.read)(bank, offset)
    }
    fn attribute(&self, _: u16) -> Option<u32> {
        None
    }
    /// Draws accept no other window origin than the upper left.
    fn y_direction(&self) -> Option<f32> {
        Some(1.)
    }
    fn quad_place(&self) -> Option<[u32; 2]> {
        Some(self.pixel.map(|v| v & 1))
    }
    fn interpolation(&self, attr: u16, flat: bool, centroid: bool) -> Option<u32> {
        // In this single-sample raster path a covered center is the
        // only sample available for centroid interpolation.
        let centroid = centroid && self.primitive.is_none();
        match (attr, flat, centroid) {
            (0x60, true, false) => self.primitive,
            (FRONT | 0x80..=0x27c, true, false) if attr % 4 == 0 => {
                // Independent of provoking vertex only if all lanes agree.
                let values = self
                    .perspective
                    .as_ref()?
                    .exports
                    .each_ref()
                    .map(|v| v.get(&attr).copied());
                (values[0] == values[1] && values[0] == values[2])
                    .then_some(values[0])
                    .flatten()
            }
            (0x64, true, false) => Some(self.layer),
            (0x78 | 0x7c | 0x80..=0x27c, false, false) if attr % 4 == 0 => {
                self.perspective.as_ref()?.interpolate(attr)
            }
            (0x70 | 0x74, false, false) => {
                let index = usize::from((attr - 0x70) / 4);
                Some((self.pixel[index] as f32 + 0.5).to_bits())
            }
            _ => None,
        }
    }
}

thread_local! {
    static ROBUST_ARRAY:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
    static TIMES: std::cell::RefCell<BTreeMap<&'static str, (std::time::Duration, u64)>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
    static TRIAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STATS: std::cell::RefCell<BTreeMap<&'static str,usize>> = const { std::cell::RefCell::new(BTreeMap::new()) };
    /// What was added to the statistics while anything may take it back.
    static ADDED: std::cell::RefCell<Vec<(&'static str, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static UNDOS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// More kinds of refused draws are counted, but not named.
const REFUSALS: usize = 16;
type LastNames = ([&'static str; 12], usize);
#[derive(Default)]
struct Refusals {
    /// Why the draw being prepared is refused.
    current: Option<String>,
    /// Draws skipped by the preparation that is going on.
    skipped: Vec<String>,
    /// Of finished preparations.
    kinds: Vec<(String, u64)>,
    total_skipped: u64,
}
thread_local! {
    static LAST_NAMES: std::cell::Cell<LastNames> = const { std::cell::Cell::new(([""; 12], 0)) };
    static REFUSED: std::cell::RefCell<Refusals> = Default::default();
    static SKIP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Leave out the draws and clears that cannot be done yet, and list them in
/// [`refused_draws`]. Without it one of them refuses the whole submission.
pub fn skip_refused_draws<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            SKIP.set(self.0);
        }
    }
    let _restore = Restore(SKIP.replace(true));
    run()
}
/// Whether refused draws are left out, which is never so outside of the
/// experimental policy.
pub fn skips_draws() -> bool {
    SKIP.get() && trial()
}
pub(crate) fn forget_names() {
    LAST_NAMES.set(([""; 12], 0));
}
/// A preparation starts, and what an earlier one skipped does not count.
pub(crate) fn forget_refusals() {
    REFUSED.with_borrow_mut(|r| (r.current, r.skipped) = Default::default());
}
/// Remembers why the draw being prepared is refused, by the fixed names of the
/// statistics. The first reason counts.
pub(crate) fn refused(reason: &'static str) {
    let (names, next) = LAST_NAMES.get();
    let mut all = vec![reason];
    for i in 1..=names.len() {
        let name = names[(next + names.len() - i) % names.len()];
        if !name.is_empty() && !name.starts_with("assumed-") && !all.contains(&name) {
            all.push(name);
        }
    }
    all.truncate(4);
    let text = || all.join(" ").chars().take(160).collect();
    REFUSED.with_borrow_mut(|r| {
        r.current.get_or_insert_with(text);
    });
}
pub(crate) fn take_refusal() -> String {
    refused("other");
    REFUSED.with_borrow_mut(|r| r.current.take().unwrap_or_default())
}
/// The draw being prepared is left out if the preparation succeeds.
pub(crate) fn skip_draw() {
    let name = take_refusal();
    REFUSED.with_borrow_mut(|r| r.skipped.push(name));
}
/// The same for another method, by its number and the kind of its error.
pub(crate) fn skip_method(write: &crate::MethodWrite, error: &crate::ExecutionError) {
    use crate::ExecutionError as E;
    let offset = write.method_byte_offset();
    let why = match error {
        // What is drawn until the end, and which instance it is.
        _ if offset == 0x1618 => format!("topology-{:08x}", write.data),
        E::SemaphoreOperation(mode) => format!("mode-{mode:08x}"),
        E::Semaphore(reason) => reason.replace(' ', "-"),
        // What follows can hold addresses.
        E::Compute(reason) => {
            let reason = reason.split(['{', '(']).next().unwrap_or_default();
            format!("compute-{}", reason.trim())
        }
        E::UnsupportedMethod { .. } => "unsupported".into(),
        _ => "refused".into(),
    };
    let name = format!("method-{offset:x}-{why}")
        .chars()
        .take(160)
        .collect();
    REFUSED.with_borrow_mut(|r| r.skipped.push(name));
}
/// Nothing of a submission could be prepared except its signals.
pub(crate) fn skip_submission(error: &crate::ExecutionError) {
    let kind: String = format!("{error:?}")
        .chars()
        .take_while(|c| c.is_alphanumeric())
        .collect();
    note("submission-only-signals");
    publish_refusal(format!("whole-submission-{kind}"), true);
}
pub(crate) fn publish_refusal(name: String, skipped: bool) {
    if skipped {
        note("skipped-draw");
    }
    REFUSED.with_borrow_mut(|r| {
        r.total_skipped += u64::from(skipped);
        if let Some((_, n)) = r.kinds.iter_mut().find(|(t, _)| *t == name) {
            *n += 1;
        } else if r.kinds.len() < REFUSALS {
            r.kinds.push((name, 1));
        }
    });
}
pub(crate) fn publish_skips() {
    let all = REFUSED.with_borrow_mut(|r| std::mem::take(&mut r.skipped));
    for name in all {
        publish_refusal(name, true);
    }
}
/// The refused draws of this thread since [`layered_policy`] began by reason,
/// the most frequent first, whether they were skipped or stopped a submission.
pub fn refused_draws() -> Vec<(String, u64)> {
    let mut all = REFUSED.with_borrow(|r| r.kinds.clone());
    all.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    all
}
/// How many draws and clears [`skip_refused_draws`] left out since then.
pub fn skipped_draws() -> u64 {
    REFUSED.with_borrow(|r| r.total_skipped)
}
fn count(name: &'static str, n: usize) {
    let (mut names, next) = LAST_NAMES.get();
    names[next] = name;
    LAST_NAMES.set((names, (next + 1) % names.len()));
    if UNDOS.get() > 0 {
        ADDED.with_borrow_mut(|a| a.push((name, n)));
    }
    STATS.with_borrow_mut(|s| *s.entry(name).or_default() += n);
}
/// Takes back the notes since its start, if asked to. There are thousands of
/// names, so a copy of all counts would take longer than most draws.
pub(crate) struct Undo(usize);
impl Undo {
    pub(crate) fn start() -> Self {
        UNDOS.set(UNDOS.get() + 1);
        Self(ADDED.with_borrow(Vec::len))
    }
    pub(crate) fn undo(self) {
        let added = ADDED.with_borrow_mut(|a| a.split_off(self.0));
        STATS.with_borrow_mut(|s| {
            for (name, n) in added {
                if let Some(count) = s.get_mut(name) {
                    *count = count.saturating_sub(n);
                    if *count == 0 {
                        s.remove(name);
                    }
                }
            }
        });
    }
}
impl Drop for Undo {
    fn drop(&mut self) {
        UNDOS.set(UNDOS.get() - 1);
        if UNDOS.get() == 0 {
            ADDED.with_borrow_mut(Vec::clear);
        }
    }
}

/// Only for explicitly requested experiments: headless runs, and packages the
/// Android app starts with its labelled experimental rendering setting.
pub fn experimental_layered<T>(run: impl FnOnce() -> T) -> T {
    layered_policy(false, run)
}
pub fn layered_policy<T>(robust: bool, run: impl FnOnce() -> T) -> T {
    STATS.with_borrow_mut(|s| s.clear());
    REFUSED.with_borrow_mut(|r| *r = Default::default());
    TIMES.with_borrow_mut(|t| t.clear());
    layered_resume(robust, run)
}
/// [`layered_policy`] for a run made of several slices: the statistics of the
/// earlier slices are kept.
pub fn layered_resume<T>(robust: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(bool, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            TRIAL.set(self.0);
            ROBUST_ARRAY.set(self.1);
        }
    }
    let _restore = Restore(TRIAL.replace(true), ROBUST_ARRAY.replace(robust));
    run()
}
/// The calling thread's experimental settings, for its shading workers.
pub(crate) struct Policy {
    trial: bool,
    robust: bool,
}
impl Policy {
    pub fn current() -> Self {
        Self {
            trial: trial(),
            robust: ROBUST_ARRAY.get(),
        }
    }
    /// Start a new worker thread.
    pub fn enter(&self) {
        TRIAL.set(self.trial);
        ROBUST_ARRAY.set(self.robust);
        crate::fragment_texture::skip_slice_notes();
    }
}
pub(crate) fn merge_stats(other: BTreeMap<&'static str, usize>) {
    for (name, n) in other.into_iter().filter(|&(_, n)| n != 0) {
        count(name, n);
    }
}
pub fn layered_stats() -> BTreeMap<&'static str, usize> {
    STATS.with_borrow(Clone::clone)
}
/// Diagnose a rejected fragment: replay it and describe the first register
/// that became NaN, and the first that became infinite, in float arithmetic.
/// Tags carry operation names, operand kinds and classes, never guest values.
/// Replay a vertex whose layer was refused. Tags hold the instruction kind and
/// its results only where they are small whole or half numbers.
fn note_layer_steps(listing: &Listing, graph: &Cfg, env: &dyn emulator_shader::exec::Environment) {
    use emulator_shader::exec::{Observed, State};
    if !trial() {
        return;
    }
    let mut before = [0u32; 255];
    let mut step = 0;
    let _ = emulator_shader::exec::run_observed(
        listing,
        graph,
        env,
        State::default(),
        4096,
        &mut 4096,
        &mut |instr: emulator_shader::maxwell::Instr, when, state: &State| {
            if when == Observed::Before {
                before = state.registers;
                return;
            }
            step += 1;
            let kind = format!("{instr:?}");
            let kind = kind.split([' ', '(', '{']).next().unwrap_or("");
            for (r, old) in before.iter().enumerate() {
                let bits = state.registers[r];
                if bits == *old || step > 60 {
                    continue;
                }
                let v = f32::from_bits(bits);
                let value = if bits <= 64 {
                    format!("int-{bits}")
                } else if v.abs() <= 64. && (v * 2.).fract() == 0. {
                    format!("float-{v}")
                } else {
                    "other".into()
                };
                note_text(format!("layer-step-{step:02}-{kind}-r{r}-{value}"));
            }
        },
    );
}

fn note_nonfinite_origin(
    listing: &emulator_shader::maxwell::Listing,
    graph: &emulator_shader::cfg::Cfg,
    env: &dyn emulator_shader::exec::Environment,
) {
    use emulator_shader::exec::{Observed, State};
    use emulator_shader::maxwell::{Instr, Source};
    fn class(bits: u32) -> &'static str {
        let v = f32::from_bits(bits);
        match bits {
            0x7fff_ffff => "all-ones-positive",
            0xffff_ffff => "all-ones",
            _ if v.is_nan() => "nan",
            _ if v.is_infinite() => "infinite",
            _ if v == 0. => "zero",
            _ if v < 0. => "negative",
            _ => "positive",
        }
    }
    // Diagnostic names are few, and built only once per rejected submission.
    let tag = |text: String| note(Box::leak(text.into_boxed_str()));
    let name = |instr: Instr| {
        let text = format!("{instr:?}");
        text.split([' ', '{', '(']).next().unwrap_or("").to_string()
    };
    let mut before = State::default();
    let mut writers = [None::<Instr>; 256];
    let (mut infinity, mut nan) = (false, false);
    let mut budget = 4096;
    let _ = emulator_shader::exec::run_observed(
        listing,
        graph,
        env,
        Default::default(),
        4096,
        &mut budget,
        |instr, when, state| {
            if when == Observed::Before {
                before.registers = state.registers;
                return;
            }
            let sources: Vec<(&str, Source)> = match instr {
                Instr::Fmul { a, b, .. } | Instr::Fadd { a, b, .. } | Instr::Fmnmx { a, b, .. } => {
                    vec![("a", Source::Reg(a)), ("b", b)]
                }
                Instr::Ffma { a, b, c, .. } => vec![("a", Source::Reg(a)), ("b", b), ("c", c)],
                Instr::Fmul32i { a, .. } | Instr::Fadd32i { a, .. } | Instr::Mufu { a, .. } => {
                    vec![("a", Source::Reg(a))]
                }
                Instr::Rro { b, .. } => vec![("b", b)],
                _ => vec![],
            };
            let changed: Vec<usize> = (0..state.registers.len())
                .filter(|&r| state.registers[r] != before.registers[r])
                .collect();
            for &r in changed.iter().filter(|_| !sources.is_empty()) {
                let v = f32::from_bits(state.registers[r]);
                let (kind, seen) = if v.is_nan() {
                    ("first-nan", &mut nan)
                } else if v.is_infinite() {
                    ("first-infinity", &mut infinity)
                } else {
                    continue;
                };
                if std::mem::replace(seen, true) {
                    continue;
                }
                tag(format!("{kind}-{}", name(instr)));
                for &(slot, source) in &sources {
                    match source {
                        Source::Reg(r) => {
                            let r = usize::from(r);
                            let bits = before.registers.get(r).copied().unwrap_or(0);
                            let writer = writers[r].map_or("unwritten".into(), name);
                            tag(format!("{kind}-{slot}-{}-from-{writer}", class(bits)));
                        }
                        Source::Cbuf { bank, offset } => {
                            let kind_of = env.constant(bank, offset).map_or("unbound", class);
                            tag(format!("{kind}-{slot}-{kind_of}-from-bank-{bank}"));
                            // A bad constant and its neighbours, by class.
                            for step in 0..17 {
                                let Some(at) = (offset + step * 4).checked_sub(32) else {
                                    continue;
                                };
                                let Some(bits) = env.constant(bank, at) else {
                                    continue;
                                };
                                tag(if f32::from_bits(bits).is_nan() {
                                    format!("constant-{at:#05x}-nan-{:#x}", bits)
                                } else {
                                    format!("constant-{at:#05x}-{}", class(bits))
                                });
                            }
                        }
                        Source::Imm20(_) => tag(format!("{kind}-{slot}-immediate")),
                    }
                }
            }
            for r in changed {
                writers[r] = Some(instr);
            }
        },
    );
    if !infinity && !nan {
        note("origin-other");
    }
}

/// Preserve live counters while the headless CLI measures discarded trials.
#[cfg(feature = "replay-submit")]
pub(crate) fn isolated_measurement<T>(run: impl FnOnce() -> T) -> T {
    struct Restore {
        times: BTreeMap<&'static str, (std::time::Duration, u64)>,
        stats: BTreeMap<&'static str, usize>,
        refused: Refusals,
        names: LastNames,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            TIMES.set(std::mem::take(&mut self.times));
            STATS.set(std::mem::take(&mut self.stats));
            REFUSED.set(std::mem::take(&mut self.refused));
            LAST_NAMES.set(self.names);
        }
    }
    let _restore = Restore {
        times: TIMES.take(),
        stats: STATS.take(),
        refused: REFUSED.take(),
        names: LAST_NAMES.get(),
    };
    crate::methods::isolated_profiles(run)
}

/// Host time spent per rendering phase, for performance reports. Phases nest,
/// so their times overlap. Never read by the emulation itself.
pub fn render_times() -> BTreeMap<&'static str, (std::time::Duration, u64)> {
    TIMES.with_borrow(Clone::clone)
}
/// Does something else that belongs in the same report.
pub fn timed<T>(name: &'static str, work: impl FnOnce() -> T) -> T {
    let _timer = phase(name);
    work()
}
pub(crate) struct Phase(&'static str, std::time::Instant);
pub(crate) fn phase(name: &'static str) -> Phase {
    Phase(name, std::time::Instant::now())
}
impl Drop for Phase {
    fn drop(&mut self) {
        let spent = self.1.elapsed();
        TIMES.with_borrow_mut(|t| {
            let total = t.entry(self.0).or_default();
            total.0 += spent;
            total.1 += 1;
        });
    }
}

pub(crate) fn note(key: &'static str) {
    count(key, 1);
}
/// The one lasting copy of a name, for all threads.
fn lasting(key: String) -> &'static str {
    static NAMES: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let known = STATS.with_borrow(|s| s.get_key_value(key.as_str()).map(|(known, _)| *known));
    known.unwrap_or_else(|| {
        let mut names = NAMES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(known) = names.get(key.as_str()) {
            return known;
        }
        let new: &'static str = Box::leak(key.into_boxed_str());
        names.insert(new);
        new
    })
}
/// Accumulate a measured amount under a key, rather than one occurrence.
pub(crate) fn add(key: String, amount: usize) {
    count(lasting(key), amount);
}
/// Counts a submission that writes so many separate places.
pub fn note_write_ranges(places: usize) {
    note("many-write-ranges");
    add("write-ranges".into(), places);
}
/// Diagnostic tag built at run time. Leaks, so only for one-off refusals and
/// small fixed sets of values.
pub(crate) fn note_text(key: String) {
    note(lasting(key));
}
pub(crate) fn trial() -> bool {
    TRIAL.get()
}

pub(crate) struct Raster {
    /// Comparison for depth writes, see `depth::passes`.
    pub compare: u32,
    pub blended: Vec<(u64, Vec<u8>, crate::blend::Blend)>,
    pub maxima: crate::surface::Maxima,
    pub surface_writes: bool,
    /// The slot each of `runs` and `blended` belongs to if a draw has more
    /// than one target.
    pub owners: [Vec<u8>; 2],
    pub passed: u64,
    pub depth: bool,
    pub pixel_bytes: usize,
    pub packed_shift: Option<u32>,
    pub runs: Vec<(u64, Vec<u8>)>,
    pub pins: Vec<GpuMemoryRange>,
    /// Depth words that the whole draw changed besides its color.
    pub depth_runs: Vec<(u64, Vec<u8>)>,
}

/// Why a stage of a refused draw cannot run yet, plus the generic inputs a
/// vertex stage reads (four bits per attribute slot).
pub(crate) fn probe_program(space: &GpuAddressSpace, address: u64) -> Result<u128, &'static str> {
    let decoded = program(space, address, &mut vec![])?;
    let header = &decoded.header;
    Ok((0..4).fold(0, |all, i| {
        all | u128::from(header.words[6 + i]) << (32 * i)
    }))
}
type Program = std::rc::Rc<Decoded>;
/// A program and the facts that depend on nothing but its bytes. A frame runs
/// the same few programs for thousands of triangles.
struct Decoded {
    header: Header,
    listing: Listing,
    graph: Cfg,
    vertex: std::cell::OnceCell<VertexFacts>,
    fragment: std::cell::OnceCell<FragmentFacts>,
    /// The same program once its jump tables are known, for each content of
    /// them: bank, offset and value of the words.
    resolved: std::cell::RefCell<Vec<(Vec<(u8, u32, u32)>, Program)>>,
}
use emulator_shader::translate::VertexExports as VertexOutputs;
/// Whether a draw can be made although its vertex program does more than write
/// a position and a layer, and what is assumed then. `enabled` are the clip
/// distances the draw turns on, if that is known.
fn accept_outputs(found: &VertexOutputs, enabled: Option<u32>) -> Result<(), &'static str> {
    // One that is turned off has no effect.
    let clips = u32::from(found.clip) & enabled.unwrap_or(u32::MAX) != 0;
    for (is, refused, assumed) in [
        (clips, "vertex-clip-distances", "assumed-unclipped"),
        (
            found.missing & 15 != 0,
            "vertex-position-unwritten",
            "assumed-position-default",
        ),
        (
            found.missing & 16 != 0,
            "vertex-layer-unwritten",
            "assumed-layer-default",
        ),
        (
            found.undeclared,
            "vertex-output-undeclared",
            "assumed-undeclared-dropped",
        ),
    ] {
        if is && !trial() {
            return Err(refused);
        }
        if is {
            note(assumed);
        }
    }
    if clips {
        let on = enabled.map_or("unknown".into(), |on| format!("{on:02x}"));
        note_text(format!("clip-distances-{:02x}-enabled-{on}", found.clip));
    }
    Ok(())
}
struct VertexFacts {
    /// Never reused within the process.
    id: u64,
    /// Addresses of fragment programs behind which a device cannot run it.
    refused: std::cell::RefCell<std::collections::BTreeSet<u64>>,
    /// It reads global memory.
    loads: bool,
    /// Its position, layer and clip distances, or why they are refused.
    exports: Result<VertexOutputs, &'static str>,
    /// Texture handles, and whether each one is sampled rather than fetched.
    handles: BTreeMap<u16, bool>,
    /// For running the vertices together, unless control flow is indirect.
    batch: Option<emulator_shader::batch::Program>,
}
struct FragmentFacts {
    /// The listing without provably unused attribute reads.
    listing: Listing,
    layout: Option<emulator_shader::sph::FragmentOutputs>,
    handles: BTreeMap<u16, bool>,
    /// What reachable but unimplemented operations are called.
    unknown: Vec<&'static str>,
    /// Statistics recorded for each triangle that gets to texture binding.
    notes: Vec<&'static str>,
    stores: bool,
    /// It asks which side of the triangle is seen.
    sides: bool,
    /// The generic vertex exports it may read, in order.
    varyings: Vec<u16>,
    overwritten: usize,
    /// No operation forbids testing depth before the program runs.
    early: bool,
    /// For running many pixels together, unless control flow is indirect.
    batch: Option<emulator_shader::batch::Program>,
    /// For a host graphics device, or why it cannot run there.
    host: std::cell::OnceCell<Result<std::rc::Rc<crate::accel::HostProgram>, String>>,
    /// The same for draws that only take the depths it exports.
    /// By the outputs that are left, one bit each.
    host_kept:
        std::cell::RefCell<BTreeMap<u8, Result<std::rc::Rc<crate::accel::HostProgram>, String>>>,
    host_depth: std::cell::OnceCell<Result<std::rc::Rc<crate::accel::HostProgram>, String>>,
    /// Storage-image lowerings keyed by `r32_mask`.
    host_storage: std::cell::RefCell<
        std::collections::BTreeMap<
            (u32, bool),
            Result<std::rc::Rc<crate::accel::HostProgram>, String>,
        >,
    >,
}
impl Decoded {
    fn new((header, listing, graph): (Header, Listing, Cfg)) -> Self {
        Self {
            header,
            listing,
            graph,
            vertex: Default::default(),
            fragment: Default::default(),
            resolved: Default::default(),
        }
    }
    fn reachable(&self) -> impl Iterator<Item = emulator_shader::maxwell::Instr> + '_ {
        self.graph
            .blocks
            .values()
            .flat_map(|b| &self.listing.instructions[b.instructions.clone()])
            .map(|(_, d)| d.instr)
    }
    fn vertex(&self) -> &VertexFacts {
        self.vertex.get_or_init(|| {
            use emulator_shader::maxwell::Instr;
            let mut handles = BTreeMap::new();
            let mut loads = false;
            for instr in self.reachable() {
                match instr {
                    Instr::LoadGlobal { .. } => loads = true,
                    Instr::Texs {
                        handle,
                        kind: 1..=3 | 7 | 8 | 10 | 11 | 13,
                        ..
                    }
                    | Instr::Tex { handle, .. } => {
                        handles.insert(handle, true);
                    }
                    Instr::TldsArray { handle, .. }
                    | Instr::Tlds2d { handle, .. }
                    | Instr::TextureSize { handle, .. } => {
                        handles.entry(handle).or_insert(false);
                    }
                    _ => {}
                }
            }
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
            VertexFacts {
                id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                refused: Default::default(),
                loads,
                exports: emulator_shader::translate::vertex_exports(
                    &self.listing,
                    &self.graph,
                    &self.header,
                ),
                handles,
                batch: emulator_shader::batch::Program::new(&self.listing, &self.graph),
            }
        })
    }
    fn fragment(&self) -> &FragmentFacts {
        self.fragment.get_or_init(|| {
            use emulator_shader::{census::identify, liveness, maxwell::Instr};
            let (mut handles, mut unknown, mut notes) = (BTreeMap::new(), vec![], vec![]);
            let (mut stores, mut early) = (false, true);
            for instr in self.reachable() {
                match instr {
                    Instr::Texs { handle, .. }
                    | Instr::Tex { handle, .. }
                    | Instr::Tld4 { handle, .. }
                    | Instr::Tld4s { handle, .. } => {
                        handles.insert(handle, true);
                    }
                    Instr::TldsArray { handle, .. }
                    | Instr::Tlds2d { handle, .. }
                    | Instr::TextureSize { handle, .. } => {
                        handles.entry(handle).or_insert(false);
                    }
                    Instr::SurfaceStore { .. } | Instr::SurfaceMax { .. } => {
                        stores = true;
                        early = false;
                    }
                    Instr::VertexAttribute { store: true, .. } => early = false,
                    Instr::TexOther { top } => {
                        let family = identify((top as u64) << 48);
                        unknown.push(family.unwrap_or("store-unknown"));
                        notes.push(family.unwrap_or("other-family"));
                        if top & 0xf600 == 0xd200 {
                            notes.push(if top & 0x800 == 0 {
                                "half-load"
                            } else {
                                "full-load"
                            });
                            notes.push(match (top >> 5) & 15 {
                                4 => "load-offset",
                                12 => "load-level-offset",
                                2 | 5 => "load-2d",
                                0 | 1 => "load-1d",
                                6 => "load-ms",
                                7 => "load-3d",
                                8 => "load-array",
                                _ => "load-reserved",
                            });
                        }
                        early &= matches!(top & 0xfff0, 0xe250 | 0xe2a0 | 0xe340)
                            || top & 0xff40 == 0xdf00
                            || top & 0xf600 == 0xd200;
                    }
                    _ => {}
                }
            }
            let mut listing = self.listing.clone();
            let layout = self.header.fragment_outputs();
            let remove = |dead: &std::collections::BTreeSet<usize>, listing: &mut Listing| {
                let mut count = 0;
                for (at, d) in &mut listing.instructions {
                    if dead.contains(at) {
                        d.instr = Instr::Nop;
                        count += 1;
                    }
                }
                count
            };
            let unused = liveness::overwritten_inputs(&listing, &self.graph);
            let overwritten = remove(&unused, &mut listing);
            if let Some(dead) = layout
                .as_ref()
                .and_then(|l| liveness::dead_interpolants(&listing, &self.graph, l))
            {
                remove(&dead, &mut listing);
            }
            let sides = (self.graph.blocks.values())
                .flat_map(|b| &listing.instructions[b.instructions.clone()])
                .any(|(_, d)| matches!(d.instr, Instr::Ipa { attr: FRONT, .. }));
            let varyings: std::collections::BTreeSet<u16> = (self.graph.blocks.values())
                .flat_map(|b| &listing.instructions[b.instructions.clone()])
                .filter_map(|(_, d)| match d.instr {
                    Instr::Ipa { attr, .. } if (0x80..0x280).contains(&attr) => Some(attr),
                    _ => None,
                })
                .collect();
            FragmentFacts {
                sides,
                varyings: varyings.into_iter().collect(),
                batch: emulator_shader::batch::Program::new(&listing, &self.graph),
                listing,
                layout,
                handles,
                unknown,
                notes,
                stores,
                overwritten,
                early,
                host: Default::default(),
                host_depth: Default::default(),
                host_kept: Default::default(),
                host_storage: Default::default(),
            }
        })
    }
}
thread_local! {
    /// Decoded programs with the exact bytes they came from. Decoding depends
    /// only on those bytes and the trial flag; every use compares the bytes.
    static PROGRAMS: std::cell::RefCell<BTreeMap<(u64, bool), (Vec<u8>, Program)>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}
fn program(
    space: &GpuAddressSpace,
    address: u64,
    pins: &mut Vec<GpuMemoryRange>,
) -> Result<Program, &'static str> {
    let key = (address, trial());
    let known = PROGRAMS.with_borrow(|all| {
        let (bytes, decoded) = all.get(&key)?;
        let pin = space
            .pin(GpuVa(address), bytes.len(), emulator_memory::Access::Read)
            .ok()?;
        let mut current = vec![0; bytes.len()];
        pin.read(&mut current).ok()?;
        (current == *bytes).then(|| (pin, decoded.clone()))
    });
    if let Some((pin, decoded)) = known {
        pins.push(pin);
        return Ok(decoded);
    }
    let decoded: Program = Decoded::new(decode_program(space, address, pins)?).into();
    if let Some(pin) = pins.last() {
        let mut bytes = vec![0; pin.len()];
        if pin.read(&mut bytes).is_ok() {
            PROGRAMS.with_borrow_mut(|all| {
                if all.len() >= 256 {
                    all.clear();
                }
                all.insert(key, (bytes, decoded.clone()));
            });
        }
    }
    Ok(decoded)
}
/// The program with all targets of its indirect branches, or as it is if they
/// only show while it runs.
fn resolved(program: Program, read: &dyn Fn(u8, u32) -> Option<u32>) -> Program {
    if !program.graph.branches_indirectly() {
        return program;
    }
    let mut known = program.resolved.borrow_mut();
    let same = |words: &[(u8, u32, u32)]| words.iter().all(|&(b, o, v)| read(b, o) == Some(v));
    if let Some((_, resolved)) = known.iter().find(|(words, _)| same(words)) {
        return resolved.clone();
    }
    let mut words = vec![];
    let graph = program
        .graph
        .resolved(&program.listing, &mut |bank, offset| {
            let value = read(bank, offset)?;
            words.push((bank, offset, value));
            Some(value)
        });
    let graph = match graph {
        Ok(graph) => graph,
        Err(reason) => {
            note("jump-table-unknown");
            note_text(format!("jump-table-{reason}"));
            return program.clone();
        }
    };
    note("jump-table");
    words.sort_unstable();
    words.dedup();
    let parts = (program.header.clone(), program.listing.clone(), graph);
    let resolved: Program = Decoded::new(parts).into();
    if known.len() >= 16 {
        known.clear();
    }
    known.push((words, resolved.clone()));
    resolved
}
fn decode_program(
    space: &GpuAddressSpace,
    address: u64,
    pins: &mut Vec<GpuMemoryRange>,
) -> Result<(Header, Listing, Cfg), &'static str> {
    let capture = |addr, len| {
        let pin = space
            .pin(GpuVa(addr), len, emulator_memory::Access::Read)
            .map_err(|_| "shader-map")?;
        let mut bytes = vec![0; len];
        pin.read(&mut bytes).map_err(|_| "shader-read")?;
        Ok::<_, &'static str>(bytes)
    };
    let h = Header::parse(&capture(address, 80)?).ok_or("header")?;
    let mut code = Vec::new();
    for i in 0..2048 {
        let bundle = capture(address + 80 + i * 32, 32)?;
        code.extend_from_slice(&bundle);
        if bundle[8..].chunks_exact(8).any(|w| {
            w == emulator_shader::census::SELF_BRANCH.to_le_bytes()
                || w == 0xe30000000007000fu64.to_le_bytes()
        }) {
            let listing = list(&code);
            let result = build(&listing);
            if let Ok(graph) = result {
                // Retain one exact read pin over the validated program
                // instead of charging a separate span for every bundle.
                // The synchronous executor cannot remap during decoding.
                let program = space
                    .pin(
                        GpuVa(address),
                        80 + code.len(),
                        emulator_memory::Access::Read,
                    )
                    .map_err(|_| "shader-map")?;
                pins.push(program);
                return Ok((h, listing, graph));
            }
            if bundle[8..]
                .chunks_exact(8)
                .any(|w| w == emulator_shader::census::SELF_BRANCH.to_le_bytes())
            {
                use emulator_shader::cfg::CfgError::*;
                note(if h.kills_pixels() {
                    "declares-kill"
                } else {
                    "no-declared-kill"
                });
                note(
                    if code.chunks_exact(32).any(|bundle| bundle[7] & 128 != 0) {
                        "reserved-control-bit"
                    } else {
                        "control-ok"
                    },
                );
                note(if listing.zero_words > 0 {
                    "zero-slots"
                } else {
                    "full-slots"
                });
                if let Err(Undecoded { offset, .. } | BadTarget { target: offset, .. }) = &result {
                    note(
                        if listing.instructions.iter().any(|(at, d)| {
                            at < offset
                                && d.guard.is_always()
                                && matches!(
                                    d.instr,
                                    emulator_shader::maxwell::Instr::Exit { cc: 15 }
                                )
                        }) {
                            "after-exit"
                        } else {
                            "before-exit"
                        },
                    );
                }
                for &(_, word) in &listing.undecoded_examples {
                    let family =
                        emulator_shader::census::identify(word).unwrap_or("unknown-family");
                    note(family);
                    // The opcode bits only, never operands.
                    note_text(format!("undecoded-op-{:04x}", word >> 48));
                    if family == "I2F" {
                        note(
                            ["to-invalid", "to-half", "to-f32", "to-f64"]
                                [((word >> 8) & 3) as usize],
                        );
                        note(["nearest", "down", "up", "zero-round"][((word >> 39) & 3) as usize]);
                    }
                    if matches!(family, "I2I" | "F2I" | "I2F") {
                        note(
                            [
                                "dst-u8", "dst-u16", "dst-u32", "dst-u64", "dst-s8", "dst-s16",
                                "dst-s32", "dst-s64",
                            ][(((word >> 8) & 3) | ((word >> 10) & 4)) as usize],
                        );
                        note(["src-8", "src-16", "src-32", "src-64"][((word >> 10) & 3) as usize]);
                        for (bit, label) in [
                            (47, "conv-cc"),
                            (50, "conv-sat"),
                            (45, "conv-neg"),
                            (49, "conv-abs"),
                            (13, "conv-signed"),
                        ] {
                            if word & (1u64 << bit) != 0 {
                                note(label);
                            }
                        }
                    }
                    if matches!(family, "R2P" | "P2R") {
                        // Modifier bits only: register file, byte, flags.
                        note_text(format!("{family}-form-{:x}", word >> 39 & 0x1ff));
                    }
                    if family == "FSWZADD" {
                        // What each pixel of a quad does, and modifiers.
                        let same = word >> 8 & 0xff == word >> 20 & 0xff;
                        note_text(format!(
                            "FSWZADD-form-{:02x}-{:x}{}",
                            word >> 28 & 0xff,
                            word >> 36 & 0xfff,
                            if same { "-same" } else { "" }
                        ));
                    }
                    if family == "IADD32I" {
                        for (bit, label) in [
                            (52, "add-cc"),
                            (53, "add-carry"),
                            (54, "add-sat"),
                            (55, "add-po"),
                            (56, "add-neg"),
                        ] {
                            if word & (1 << bit) != 0 {
                                note(label);
                            }
                        }
                    }
                    if family == "LOP3" {
                        note(if word >> 60 == 3 {
                            "lut-immediate"
                        } else {
                            "lut-reg"
                        });
                        if word >> 47 & 1 != 0 {
                            note("lut-cc");
                        }
                    }
                    if family == "CSETP" {
                        note(match (word >> 45) & 3 {
                            0 => "csetp-bop-and",
                            1 => "csetp-bop-or",
                            2 => "csetp-bop-xor",
                            _ => "csetp-bop-3",
                        });
                        note(if ((word >> 16) & 7) == 7 {
                            "csetp-guard-pt"
                        } else {
                            "csetp-guard-pred"
                        });
                        note(if ((word >> 39) & 7) == 7 {
                            "csetp-c-pt"
                        } else {
                            "csetp-c-pred"
                        });
                        note(match (word >> 23) & 0x1f {
                            0 => "csetp-t23-0",
                            1 => "csetp-t23-1",
                            2 => "csetp-t23-2",
                            3 => "csetp-t23-3",
                            4 => "csetp-t23-4",
                            5 => "csetp-t23-5",
                            6 => "csetp-t23-6",
                            7 => "csetp-t23-7",
                            8 => "csetp-t23-8",
                            9 => "csetp-t23-9",
                            10 => "csetp-t23-10",
                            11 => "csetp-t23-11",
                            12 => "csetp-t23-12",
                            13 => "csetp-t23-13",
                            14 => "csetp-t23-14",
                            15 => "csetp-t23-15",
                            _ => "csetp-t23-hi",
                        });
                        note(match (word >> 8) & 0x1f {
                            0 => "csetp-t8-0",
                            1..=15 => "csetp-t8-low",
                            _ => "csetp-t8-hi",
                        });
                        note(match (word >> 28) & 0x7ff {
                            0 => "csetp-mid-zero",
                            _ => "csetp-mid-nonzero",
                        });
                        note(if ((word >> 20) & 7) != 0 {
                            "csetp-b20-nonzero"
                        } else {
                            "csetp-b20-zero"
                        });
                        note(if ((word >> 43) & 3) != 0 {
                            "csetp-b43-nonzero"
                        } else {
                            "csetp-b43-zero"
                        });
                        note(if ((word >> 47) & 1) != 0 {
                            "csetp-b47-set"
                        } else {
                            "csetp-b47-clear"
                        });
                        note(if ((word >> 48) & 7) != 0 {
                            "csetp-top-low-nonzero"
                        } else {
                            "csetp-top-low-zero"
                        });
                    }
                }
                note(
                    if listing.instructions.iter().any(|(_, d)| {
                        matches!(d.instr, emulator_shader::maxwell::Instr::Exit { .. })
                    }) {
                        "has-exit"
                    } else {
                        "no-exit"
                    },
                );
                if let Err(SyncWithoutSsy { at } | BreakWithoutPbk { at }) = &result {
                    use emulator_shader::maxwell::Instr;
                    let mut dropped = false;
                    for (offset, d) in &listing.instructions {
                        note(match d.instr {
                            Instr::Ssy { .. } => "stack-ssy",
                            Instr::Pbk { .. } => "stack-pbk",
                            Instr::Sync { .. } if offset == at => "stack-empty-sync",
                            Instr::Brk { .. } if offset == at => "stack-empty-brk",
                            Instr::Sync { .. } => "stack-sync",
                            Instr::Brk { .. } => "stack-brk",
                            Instr::TexOther { top } if top >> 8 == 0xe2 => {
                                let word = code
                                    .get(*offset..offset + 8)
                                    .map_or(0, |b| u64::from_le_bytes(b.try_into().unwrap()));
                                note(if d.guard.is_always() {
                                    "push-always"
                                } else {
                                    "push-guarded"
                                });
                                note(if word & 0x20 != 0 {
                                    "push-constant"
                                } else {
                                    "push-immediate"
                                });
                                emulator_shader::census::identify(word).unwrap_or("push-unknown")
                            }
                            Instr::TexOther { top } if top >> 8 == 0xe3 => {
                                emulator_shader::census::identify((top as u64) << 48)
                                    .unwrap_or("transfer-unknown")
                            }
                            _ => continue,
                        });
                        dropped |= offset < at && matches!(d.instr, Instr::Pbk { .. });
                    }
                    note(if dropped {
                        "pbk-before"
                    } else {
                        "pbk-not-before"
                    });
                }
                return Err(match result.unwrap_err() {
                    Undecoded { offset, .. } | BadTarget { target: offset, .. } => {
                        if let Some(bytes) = code.get(offset..).and_then(|b| b.get(..8)) {
                            let word = u64::from_le_bytes(bytes.try_into().unwrap());
                            note(
                                emulator_shader::census::identify(word).unwrap_or("unknown-family"),
                            );
                            if let Some("AST" | "ALD") = emulator_shader::census::identify(word) {
                                let form = emulator_shader::maxwell::attribute_form(word);
                                form.into_iter().flatten().for_each(&mut note);
                            }
                            match emulator_shader::census::identify(word) {
                                Some("LOP3") => "blocked-lop3",
                                Some("I2I") => "blocked-i2i",
                                Some("F2I") => "blocked-f2i",
                                Some("BFE") => "blocked-bfe",
                                Some("IMNMX") => "blocked-imnmx",
                                Some("XMAD") => "blocked-xmad",
                                Some("ST") => "blocked-store",
                                Some("IADD3") if word >> 47 & 1 != 0 => "iadd3-flags",
                                Some("IADD3") if word >> 48 & 1 != 0 => "iadd3-carry",
                                Some("IADD3") => "iadd3-other",
                                _ => "shader-undecoded",
                            }
                        } else {
                            "shader-target"
                        }
                    }
                    ConditionCode { .. } => "shader-cc",
                    StackMismatch { .. } => "shader-join",
                    SyncWithoutSsy { .. } | BreakWithoutPbk { .. } => "shader-sync",
                    SsyTooDeep { .. } => "shader-stack",
                    EmptyProgram => "shader-empty",
                    FallsOffEnd { .. } => "shader-fallthrough",
                });
            }
        }
    }
    Err("shader-budget")
}

/// Shader color components a render target consumes. Blending against a
/// format without alpha still needs the source alpha export.
fn export_channels(format: u32, blend: Option<crate::blend::Blend>) -> Option<usize> {
    Some(match format {
        // Integers do not blend.
        crate::R8_UINT if blend.is_none() => 1,
        crate::R16_FLOAT
        | crate::R32_FLOAT
        | crate::R8_UNORM
        | crate::RG16_FLOAT
        | crate::RG32_FLOAT
        | crate::RG8_UNORM
        | crate::RGB11_FLOAT
            if blend.is_some_and(|b| b.needs_alpha()) =>
        {
            4
        }
        crate::R16_FLOAT | crate::R32_FLOAT | crate::R8_UNORM => 1,
        crate::RG16_FLOAT | crate::RG32_FLOAT | crate::RG8_UNORM => 2,
        crate::RGB11_FLOAT => 3,
        crate::RGBA8_UNORM
        | crate::BGRA8_UNORM
        | crate::RGBA8_SRGB
        | crate::BGRA8_SRGB
        | crate::RGB10A2_UNORM
        | crate::RGBA16_FLOAT
        | crate::RGBA32_FLOAT => 4,
        _ => return None,
    })
}

pub(crate) fn raster(
    space: &GpuAddressSpace,
    addresses: [u64; 2],
    ids: TriangleIds,
    indexed: Option<([u32; 3], &dyn Attributes, &crate::accel::Tables<'_>)>,
    viewport: [f32; 6],
    depth_range: Result<DepthRange, &'static str>,
    fill: Fill,
    cull: Option<(u32, u32)>,
    blend: Option<crate::blend::Blend>,
    depth: Option<crate::depth::FragmentDepth>,
    test: Option<&crate::depth::DepthTest>,
    single_slice: bool,
    // Every color target after the first, by the number of its output.
    others: Vec<(
        u8,
        Result<(ColorClear, Option<crate::blend::Blend>), &'static str>,
    )>,
    // Shader outputs known to write nothing, one bit each.
    dead: u8,
    masked_rect: Option<[u32; 4]>,
    primitive: u32,
    pools: [[Option<u32>; 3]; 2],
    memory: &crate::fragment_texture::Read<'_>,
    prepare: &dyn Fn(&crate::fragment_texture::Image) -> Option<()>,
    capture: &dyn Fn(
        u8,
        u16,
        bool,
        Option<u32>,
    ) -> Result<std::sync::Arc<crate::fragment_texture::Image>, &'static str>,
    launch: &crate::fragment_texture::LaunchImages,
    target: impl Fn(u32) -> Result<ColorClear, E>,
    read: &dyn Fn(u8, u8, u32) -> Option<u32>,
) -> Result<Raster, &'static str> {
    let mut pins = vec![];
    let whole = phase("triangle-setup");
    let vertex = program(space, addresses[0], &mut pins)?;
    let plain = vertex.vertex().exports;
    // With all targets of its jumps known, vertices can run together.
    let vertex = resolved(vertex, &|bank, offset| read(0, bank, offset));
    let (vh, vs, vg) = (&vertex.header, &vertex.listing, &vertex.graph);
    let outputs = (vertex.vertex().exports).or_else(|why| plain.map_err(|_| why))?;
    accept_outputs(&outputs, fill.clip)?;
    let mask = outputs.position;
    if vh.words[13] & (1 << 10) != 0 {
        return Err("layer-interface");
    }
    let vtx_handles = &vertex.vertex().handles;
    if vtx_handles.len() > 64 {
        return Err("vtx-texture-count");
    }
    let vtx_textures = |handle: u16, layer| {
        let sample = *vtx_handles.get(&handle)?;
        capture(0, handle, sample, layer).map_err(note).ok()
    };
    let mut exports = Default::default();
    let valid = |s| {
        if depth.is_some() {
            s == 0
        } else {
            target(s).is_ok()
        }
    };
    // Cache exact ranges only. The projected read callback pins the
    // backing and includes every load in launch feedback checks.
    // Both stages see the same pre-launch bytes.
    let globals = GlobalLoads::default();
    let global = |address: u64, size: usize| globals.get(address, size, memory);
    drop(whole);
    // Then no vertex runs here, and one triangle that covers everything
    // stands for the whole draw.
    let possible =
        primitive == 0 && crate::accel::takes_vertices() && trial() && !launch.on_cpu.get();
    let enough = match vertex.vertex().loads {
        true => crate::accel::MIN_TRIANGLES_WITH_LOADS,
        false => crate::accel::MIN_TRIANGLES,
    };
    let few = matches!(launch.triangles.get(), Some(Some(all)) if all.len() < enough);
    if possible && few {
        note("vertices-here-few");
    }
    let wanted = possible && !few && matches!(launch.triangles.get(), Some(Some(_)));
    let stands_in = wanted && {
        let obstacle = [
            ("instances", launch.ahead.get() != 0),
            ("position", mask != 15),
            ("layer", vh.exports_layer()),
            ("not-indexed", indexed.is_none()),
            ("fill", fill.bias.is_some() || fill.conservative),
            ("depth-range-unknown", depth_range.is_err()),
            (
                "viewport",
                !viewport.iter().all(|v| v.is_finite())
                    || !viewport[..2].iter().all(|v| v.is_normal()),
            ),
            (
                "cull-mode",
                !matches!(cull, None | Some((0x900 | 0x901, 0x404 | 0x405))),
            ),
            (
                "refused-before",
                vertex.vertex().refused.borrow().contains(&addresses[1]),
            ),
        ]
        .into_iter()
        .find_map(|(name, is)| is.then_some(name));
        if let Some(name) = obstacle {
            note_text(format!("vertices-here-{name}"));
        }
        // Most likely the same few ranges in the whole game.
        let range = depth_range.ok().filter(|r| !r.on_device());
        if let (None, Some(r)) = (obstacle, range) {
            let [v, c, k] = [r.visible, r.culled, r.clamp].map(|[a, b]| format!("{a}~{b}"));
            note_text(format!("vertices-here-depths-{v}-culled-{c}-clamp-{k}"));
        }
        obstacle.is_none() && range.is_none()
    };
    let timer = phase("triangle-vertices");
    if primitive == 0 && !stands_in && launch.vertices.borrow().is_empty() {
        let read = |b, o| read(0, b, o);
        let vertex_ids = |vertex| VertexIds {
            looks: None,
            read: &read,
            textures: Some(&vtx_textures),
            prepare: Some(prepare),
            global: Some(&global),
            input: indexed.map(|(_, f, _)| f),
            vertex,
            instance: ids.instance,
        };
        let layered = vh.exports_layer();
        if let Some(Some(triangles)) = launch.triangles.get() {
            let all = run_together(vertex.vertex().batch.as_ref(), triangles, &vertex_ids);
            if let Some(mut all) = all {
                (all.exports.iter_mut()).for_each(|v| v.settle(&outputs, layered));
                launch.empty.set(
                    trial() && covers_nothing(triangles, &all, layered.then_some(&valid as _)),
                );
                let alike = launch.empty.get() && !launch.per_instance.get();
                if let (true, 1..) = (alike, launch.ahead.get()) {
                    let _timer = phase("empty-instances");
                    launch.empty_ahead.set(empty_instances_again(
                        &vertex,
                        triangles,
                        vertex_ids(0),
                        layered.then_some(&valid as _),
                        launch.ahead.get(),
                    ));
                }
                launch.vertices.replace(all);
            }
        }
    }
    let result = if stands_in {
        launch.whole.set(true);
        Ok(0)
    } else if launch.empty.get() {
        note("degenerate-draw");
        Err("id-probe-degenerate")
    } else {
        let known = launch.triangles.get().and_then(|all| {
            let all = all.as_ref()?.get(primitive as usize)?;
            let vertices = launch.vertices.borrow();
            all.iter().map(|id| vertices.get(id).cloned()).collect()
        });
        procedural_vertices(
            &mut exports,
            ids,
            indexed.map(|(ids, f, _)| (ids, f)),
            if vh.exports_layer() {
                Some(&valid)
            } else {
                None
            },
            vs,
            vg,
            vertex.vertex().batch.as_ref(),
            Some(&outputs),
            known,
            &|b, o| read(0, b, o),
            Some(&vtx_textures),
            Some(prepare),
            Some(&global),
        )
    };
    drop(timer);
    let layer = match result {
        Ok(layer) => layer,
        Err("id-probe-degenerate") if trial() => {
            note("degenerate-skipped");
            let pixel_bytes = if depth.is_some() || masked_rect.is_some() {
                4
            } else {
                target(0).map_or(4, |s| s.pixel_bytes() as usize)
            };
            return Ok(Raster {
                compare: depth.map_or(crate::depth::ALWAYS, |z| z.function),
                blended: Vec::new(),
                maxima: Default::default(),
                surface_writes: false,
                owners: Default::default(),
                passed: 0,
                depth: depth.is_some(),
                pixel_bytes,
                packed_shift: depth.and_then(|z| z.shift),
                runs: Vec::new(),
                pins,
                depth_runs: Vec::new(),
            });
        }
        Err(reason) => return Err(reason),
    };
    let timer = phase("fragment-setup");
    let before = phase("setup-raster");
    let masked = masked_rect.is_some();
    let color = if depth.is_none() && !masked {
        let surface = target(layer).map_err(|_| "target")?;
        // A shader with no layer export can only select a single
        // non-volume attachment. Multi-slice layouts need a real export.
        if !vh.exports_layer() && !single_slice {
            return Err("missing-layer");
        }
        Some(surface)
    } else {
        None
    };
    // Experimental: after a redirect to layer 0 a fragment still reads the
    // layer the vertex shader exported. Unverified for Maxwell.
    if color.is_some_and(|s| s.slice != layer) {
        note("assumed-layer-readback");
    }
    let pixel_bytes = color.map_or(4, |s| s.pixel_bytes() as usize);
    let rect = match (depth, color) {
        (None, None) => masked_rect.ok_or("target")?,
        (Some(z), None) => z.rect,
        (None, Some(s)) => s.rect,
        _ => return Err("target"),
    };
    let [x0, y0, x1, y1] = rect;
    if (x1 - x0) * (y1 - y0) > 2_097_152 {
        return Err("coverage-budget");
    }
    if stands_in {
        exports = stand_in(rect, viewport, cull);
    }
    if mask == 3 && trial() {
        note("assumed-z0-w1");
        for v in &mut exports {
            v.insert(0x78, 0f32.to_bits());
            v.insert(0x7c, 1f32.to_bits());
        }
    } else if mask != 15 {
        return Err("partial-position");
    }
    // Most triangles of a detailed model are turned away or tiny.
    let stencil = test.is_some_and(|t| t.stencil(false).is_some());
    if mask == 15 && trial() && !stands_in && launch.hidden.get().is_none() {
        let sides_known = matches!(fill.front, Some(0x900 | 0x901));
        let layers = vh.exports_layer();
        let sight = Sight {
            viewport,
            range: depth_range,
            cull,
            rect: (!fill.conservative).then_some(rect),
            layer: layers.then_some(layer),
        };
        let vertices = launch.vertices.borrow();
        let hidden = match launch.triangles.get() {
            Some(Some(all)) if !vertices.is_empty() && (sides_known || !stencil) => all
                .iter()
                .map(|ids| {
                    let [a, b, c] = ids.each_ref().map(|id| vertices.get(id).cloned());
                    sight.hides(&[a?, b?, c?])
                })
                .collect(),
            _ => vec![],
        };
        let _ = launch.hidden.set(hidden);
    }
    let clip = depth_clip(&exports, [viewport[2], viewport[5]].map(f64::from), || {
        depth_range
    })?;
    let flat = homogeneous_area(&exports) == Some(0.);
    if stands_in && (clip != DepthClip::Whole || flat) {
        // This says nothing about the triangles it stands for.
        return Err("vertices-need-cpu");
    }
    if clip == DepthClip::Nothing || flat {
        note(if flat { "zero-area" } else { "depth-clipped" });
        return Ok(Raster {
            compare: depth.map_or(crate::depth::ALWAYS, |z| z.function),
            blended: Vec::new(),
            maxima: Default::default(),
            surface_writes: false,
            owners: Default::default(),
            passed: 0,
            depth: depth.is_some(),
            pixel_bytes,
            packed_shift: depth.and_then(|z| z.shift),
            runs: Vec::new(),
            pins,
            depth_runs: Vec::new(),
        });
    }
    let facing = |front| {
        // Dividing by every W keeps the sign for corners in front of the viewer.
        let area = homogeneous_area(&exports).ok_or("orientation")?
            * f64::from(viewport[0])
            * f64::from(viewport[1]);
        if !area.is_normal() {
            return Err("orientation");
        }
        // Upper-left window origin. Positive signed area is clockwise.
        match front {
            0x900 => Ok(area > 0.),
            0x901 => Ok(area < 0.),
            _ => Err("front-face"),
        }
    };
    let back = stencil && fill.back_stencil.is_some() && !facing(fill.front.ok_or("front-face")?)?;
    if let Some((front, mode)) = cull {
        let facing = facing(front)?;
        if match mode {
            0x404 => facing,
            0x405 => !facing,
            0x408 => true,
            _ => return Err("cull-mode"),
        } {
            if stands_in {
                return Err("vertices-need-cpu");
            }
            note("culled");
            return Ok(Raster {
                compare: depth.map_or(crate::depth::ALWAYS, |z| z.function),
                blended: Vec::new(),
                maxima: Default::default(),
                surface_writes: false,
                owners: Default::default(),
                passed: 0,
                depth: depth.is_some(),
                pixel_bytes,
                packed_shift: depth.and_then(|z| z.shift),
                runs: Vec::new(),
                pins,
                depth_runs: Vec::new(),
            });
        }
    }
    let fragment = program(space, addresses[1], &mut pins)?;
    let fragment = resolved(fragment, &|bank, offset| read(4, bank, offset));
    let facts = fragment.fragment();
    let (fh, fs, fg) = (&fragment.header, &facts.listing, &fragment.graph);
    if facts.sides {
        let front = facing(fill.front.ok_or("front-face")?)?;
        for v in &mut exports {
            v.insert(FRONT, if front { u32::MAX } else { 0 });
        }
    }
    if stands_in {
        // The device knows what the vertices really export.
        for v in &mut exports {
            let read = facts.varyings.iter().map(|&a| (a, 0));
            *v = v.0.iter().copied().chain(read).collect();
        }
    }
    // Experimental: hardware is reported to give what a vertex leaves
    // unwritten a default. Without the trial policy reading it is refused.
    if trial() {
        let filled = (exports.iter_mut()).fold(false, |any, v| v.complete(&facts.varyings) | any);
        if filled {
            note("assumed-varying-default");
        }
    }
    let has_store = masked && fh.words[0] & (1 << 16) != 0;
    if has_store && !facts.stores {
        facts.unknown.iter().for_each(|name| note(name));
        return Err("masked-store");
    }
    let stores = std::cell::RefCell::new(crate::surface::Stores::default());
    let maximum = |handle, coords, value| match stores
        .borrow_mut()
        .maximum(pools, memory, handle, coords, value)
    {
        Ok(()) => true,
        Err(reason) => {
            note(reason);
            false
        }
    };
    let store = |handle, coords, value| match stores
        .borrow_mut()
        .stage(pools, memory, handle, coords, value)
    {
        Ok(()) => true,
        Err(reason) => {
            note(reason);
            false
        }
    };
    let handles = &facts.handles;
    facts.notes.iter().for_each(|name| note(name));
    if handles.len() > 64 {
        return Err("texture-count");
    }
    // Only executed operations can read a descriptor. The launch cache
    // keeps one immutable snapshot per handle across both triangles.
    let loaded_any_texture = std::cell::Cell::new(false);
    let shared_texture = |handle: u16, layer| {
        let sample = *handles.get(&handle)?;
        capture(4, handle, sample, layer)
            .inspect(|_| loaded_any_texture.set(true))
            .map_err(note)
            .ok()
    };
    let textures =
        |handle: u16, layer| shared_texture(handle, layer).map(crate::shade::ImageRef::Shared);
    let layout = facts.layout.as_ref().ok_or("pixel-header")?;
    if layout.sample_mask.is_some() {
        return Err("pixel-sample-mask");
    }
    let test_only = indexed.is_some() && test.is_some() && depth.is_some();
    if test_only && layout.depth.is_some() {
        return Err("index-depth-export");
    }
    let fixed_depth = indexed.is_some() && depth.is_some() && layout.depth.is_none();
    let written = layout.colors.iter().fold(0u8, |all, c| all | 1 << c.target);
    if fixed_depth && (fh.words[0] & (1 << 16) != 0 || written & !dead != 0) {
        return Err("indexed-exports");
    }
    if !fixed_depth && layout.depth.is_some() != depth.is_some() {
        return Err("pixel-depth-layout");
    }
    let bound = others.iter().fold(1, |all, (slot, _)| all | 1u8 << slot);
    if written & !dead & !bound != 0 {
        return Err("pixel-mrt");
    }
    let mut outputs = vec![];
    for (slot, target) in others {
        if written >> slot & 1 == 0 {
            continue;
        }
        let (surface, blend) = target?;
        if surface.rect != color.map_or(surface.rect, |c| c.rect)
            || !crate::resident::contains(rect, surface.rect)
            || layer != 0
        {
            return Err("dual-rect");
        }
        let channels = export_channels(surface.format, blend).ok_or("dual-format")?;
        let mut results = [0usize; 4];
        for (lane, out) in results[..channels].iter_mut().enumerate() {
            let mut colors = layout.colors.iter();
            *out = colors
                .find(|c| c.target == slot && c.component as usize == lane)
                .ok_or("dual-channel")?
                .register as usize;
        }
        note("dual-output");
        outputs.push(crate::shade::Output {
            slot,
            surface,
            blend,
            results,
            channels,
        });
    }
    let others = outputs;
    // Without the first target the others decide which pixels there are.
    let rect = match (color, others.first()) {
        (None, Some(first)) => first.surface.rect,
        _ => rect,
    };
    if others.iter().any(|o| o.surface.rect != rect) {
        return Err("dual-rect");
    }
    if !others.is_empty() && has_store {
        return Err("dual-stores");
    }
    let masked = masked && others.is_empty();
    // Draw planning requires every routed color attachment to be disabled
    // for this depth-only path. Color exports still consume registers before
    // the depth result, but cannot write any color bytes.
    if depth.is_some() && !layout.colors.is_empty() {
        note("unbound-color-exports");
    }
    let channels = if masked || fixed_depth {
        0
    } else {
        match color {
            None if !others.is_empty() => 0,
            None => 1,
            Some(s) => export_channels(s.format, blend).ok_or("format")?,
        }
    };
    let mut results = [0usize; 4];
    if let Some(reg) = layout.depth {
        results[0] = reg as usize;
    } else {
        for (lane, out) in results[..channels].iter_mut().enumerate() {
            *out = layout
                .colors
                .iter()
                .find(|c| c.target == 0 && c.component as usize == lane)
                .ok_or("missing-channel")?
                .register as usize;
        }
    }
    (0..facts.overwritten).for_each(|_| note("overwritten-ipa"));
    // Stage samples in linear order, then sort physical offsets
    // before coalescing. Nothing is published until the whole batch passes.
    let projection = if clip == DepthClip::Partial {
        note("depth-clip-pixels");
        Projection::clipped(&exports, viewport, depth_range?).ok_or("clip-projection")?
    } else {
        Projection::new(&exports, viewport).ok_or("projection")?
    };
    let projection = match fill.bias {
        // Without a depth buffer there is no depth to move.
        Some(bias) if depth.is_some() || test.is_some() => {
            let target = depth.or(test.map(|t| t.surface()));
            let float = target.is_none_or(|z| z.shift.is_none());
            projection
                .biased(&exports, bias, depth_range?, float)
                .ok_or("depth-bias")?
        }
        _ => projection,
    };
    let projection = if fill.conservative {
        // Real chips first snap corners to their fixed-point grid.
        note("conservative-unsnapped");
        projection.conservative(&exports, viewport, depth_range?)?
    } else {
        projection
    };
    // A rejected pixel can change the stencil, but not if it is discarded.
    let rejects = test
        .and_then(|t| t.stencil(back))
        .is_some_and(|s| s.writes());
    let early = test.is_some()
        && fh.permits_depth_rejection()
        && facts.early
        && !(rejects && fh.kills_pixels());
    if test.is_some() {
        note(if early {
            "early-depth-eligible"
        } else {
            "late-depth-required"
        });
    }
    let mut remaining = crate::shade::STEP_BUDGET;
    // Constants cannot change within a launch. Remember successful reads only;
    // the first read of each word still records its pin.
    let constants = [const { std::cell::Cell::new((u64::MAX, 0u32)) }; 256];
    let constant = |bank: u8, offset: u32| {
        let key = u64::from(bank) << 32 | u64::from(offset);
        let slot = &constants[(offset / 4 + u32::from(bank) * 67) as usize % 256];
        if slot.get().0 == key {
            return Some(slot.get().1);
        }
        let value = read(4, bank, offset)?;
        slot.set((key, value));
        Some(value)
    };
    let mut runs: Vec<(u64, Vec<u8>)> = vec![];
    let emit = crate::shade::Emit {
        discard_values: masked || test_only,
        keep_depth: depth.is_none() && test.is_some_and(|t| t.writes()),
        results,
        channels,
        depth,
        fixed_depth,
        others,
        color,
        blend,
    };
    let bounds = match stands_in {
        true => rect,
        false => projection.bounds(rect),
    };
    let mut why = "shade-on-cpu";
    drop(before);
    if crate::accel::collecting() {
        // Only the depth attachment can change, whatever the program does.
        let depth_only = fixed_depth && !fh.kills_pixels()
            || masked && test.is_some() && !has_store && !fh.kills_pixels() && depth.is_none();
        // Or the depths are results of the program.
        let exported = depth.is_some() && layout.depth.is_some() && test.is_none();
        let attached = test
            .map(|t| (t.surface(), t.writes()))
            .or(depth.map(|z| (z, true)))
            .map(|(z, write)| crate::accel::Attached {
                surface: match depth_only || exported {
                    true => ColorClear {
                        rect,
                        ..z.surface()
                    },
                    false => z.surface(),
                },
                function: z.function,
                write,
                stencil: test
                    .and_then(|t| t.stencil(back))
                    .copied()
                    .filter(|s| !s.inert()),
            })
            .filter(|a| depth_only || exported || a.compares() || a.stencil.is_some());
        // The range that the device clips to, and keeps depths in.
        let native = projection.offset.is_none()
            && depth_range.is_ok_and(|r| {
                let [near, far] = r.clamp;
                (r.visible == [0., 1.] || stands_in && r.clamps_all())
                    && (attached.is_none_or(|a| !a.compares()) || near <= 0. && far >= 1.)
            });
        let clips = clip == DepthClip::Partial;
        // A program that only decides which depths are written runs here.
        let plain = (depth.is_none() || depth_only || exported)
            && (test.is_none() || !has_store)
            && (masked == has_store || depth_only)
            && !fill.conservative
            && (!clips || depth_range.is_ok());
        let compares = attached.is_some_and(|a| a.compares());
        // The position's own depth is of no use to a program that exports one.
        let window = (compares && !exported || clips).then(|| crate::accel::WindowDepth {
            transform: projection.depth_transform,
            limit: (projection.offset.map(|(_, range)| range.clamp))
                .or_else(|| depth_range.ok().filter(|_| clips).map(|r| r.clamp)),
            clip: clips && native,
            cut: depth_range
                .ok()
                .filter(|_| clips && !native)
                .map(|r| ([viewport[2], viewport[5]].map(f64::from), r.visible)),
            used: compares && !exported,
        });
        let without_fragments = depth_only.then(|| Ok(crate::accel::HostProgram::depth_only()));
        let word = |bank, offset| read(4, bank, offset);
        // The device only has the outputs with a target.
        let kept = (emit.others.iter()).fold(u8::from(color.is_some()), |all, o| all | 1 << o.slot);
        let without_fragments = without_fragments.or_else(|| {
            (kept != 0 && kept != written && !has_store).then(|| {
                let mut cache = facts.host_kept.borrow_mut();
                let build = || crate::accel::HostProgram::with_outputs(fs, fg, fh, kept);
                let built = cache.entry(kept);
                built
                    .or_insert_with(|| build().map(std::rc::Rc::new))
                    .clone()
            })
        });
        let program = || match &without_fragments {
            Some(program) => program,
            None => {
                let cell = if exported {
                    &facts.host_depth
                } else {
                    &facts.host
                };
                cell.get_or_init(|| {
                    crate::accel::HostProgram::new(fs, fg, fh, exported).map(std::rc::Rc::new)
                })
            }
        };
        let clear_colors = color.is_none();
        let storage_program =
            |r32_mask: u32| -> Result<std::rc::Rc<crate::accel::HostProgram>, String> {
                let mut cache = facts.host_storage.borrow_mut();
                let key = (r32_mask, clear_colors);
                if let Some(res) = cache.get(&key) {
                    return res.clone();
                }
                let built = crate::accel::HostProgram::new_with_stores(
                    fs,
                    fg,
                    fh,
                    false,
                    Some((r32_mask, clear_colors)),
                )
                .map(std::rc::Rc::new);
                cache.insert(key, built.clone());
                built
            };
        let mut storage_groups: Vec<crate::accel::StorageGroup> = Vec::new();
        let mut storage_override: Option<Result<std::rc::Rc<crate::accel::HostProgram>, String>> =
            None;
        // Programs that store write either to pixel-aligned colour outputs or
        // directly to storage arrays.
        let stored: Option<Result<Vec<ColorClear>, &'static str>> =
            (plain && has_store).then(|| {
                let host = program().as_ref().map_err(|_| "store-program")?;
                if !host.interface.stores.is_empty() {
                    let stores = host.stores(&word).ok_or("store-handle")?;
                    let target = |&(handle, layer): &(u32, u32)| {
                        crate::surface::color_target(pools, memory, handle, layer, rect)
                    };
                    match stores.iter().map(target).collect::<Result<Vec<_>, _>>() {
                        Ok(surfaces) => return Ok(surfaces),
                        Err("store-format") => {
                            // Fall through to storage-image lowering (e.g. R32 targets).
                        }
                        Err(e) => return Err(e),
                    }
                }
                let other = if host.interface.storage_handles.is_empty() {
                    Some(storage_program(0).map_err(|e| {
                        note_text(format!("store-program: {e:.200}"));
                        "store-program"
                    })?)
                } else {
                    None
                };
                let interface = &other.as_ref().unwrap_or(host).interface;
                if interface.storage_handles.is_empty() {
                    return Err("store-none");
                }
                let handles = other
                    .as_ref()
                    .unwrap_or(host)
                    .storage_handles(&word)
                    .ok_or("store-constant")?;
                let max_mask = interface.storage_max_mask;
                let mut groups = Vec::with_capacity(handles.len());
                let mut r32_mask = 0u32;
                for (i, handle) in handles.into_iter().enumerate() {
                    let st = crate::surface::storage_target(pools, memory, handle)?;
                    if (max_mask >> i) & 1 != 0 && !st.integer {
                        return Err("surface-max-type");
                    }
                    if st.format == crate::accel::HostFormat::R32f {
                        r32_mask |= 1 << i;
                    }
                    groups.push(crate::accel::StorageGroup {
                        format: st.format,
                        layers: st.layers,
                    });
                }
                let need_recompile = host.interface.storage_handles.is_empty()
                    || (r32_mask != 0 && host.interface.storage_has_store)
                    || (clear_colors && !host.interface.targets.is_empty());
                if need_recompile {
                    storage_override = Some(storage_program(r32_mask));
                }
                storage_groups = groups;
                Ok(Vec::new())
            });
        let sided = facts.sides || stencil && fill.back_stencil.is_some();
        if stands_in && (!native || clips || !plain || has_store || sided && cull.is_none()) {
            if has_store {
                // This one always stores.
                vertex.vertex().refused.borrow_mut().insert(addresses[1]);
            }
            return Err("vertices-need-cpu");
        }
        let vertex_word = |bank, offset| read(0, bank, offset);
        let vertex_memory =
            |address, size| memory(address, size, crate::fragment_texture::Snapshot::Global);
        let stage = match (stands_in, indexed, launch.triangles.get()) {
            (true, Some((_, _, table)), Some(Some(mesh))) => Some(crate::accel::Stage {
                id: vertex.vertex().id,
                program: (vs, vg, vh),
                mesh,
                instance: ids.instance,
                table,
                constant: &vertex_word,
                viewport,
                cull: match cull {
                    None => 0,
                    Some((_, 0x404)) => 1,
                    Some(_) => 2,
                },
                clockwise: cull.is_none_or(|(front, _)| front == 0x900),
                clamp: depth_range.is_ok_and(DepthRange::clamps_all),
                front: cull.map(|(_, mode)| mode == 0x405),
                refused: &vertex.vertex().refused,
                key: addresses[1],
                memory: &vertex_memory,
                texture: &vtx_textures,
                prepare,
            }),
            _ => None,
        };
        let triangle = |surfaces, blends, storage, bounds| crate::accel::Triangle {
            program: storage_override.as_ref().unwrap_or_else(program),
            exports: &exports,
            viewport,
            surfaces,
            depth: attached,
            storage,
            size: [rect[2], rect[3]],
            scissor: rect,
            window,
            blends,
            bounds,
            constant: &word,
            global: &global,
            texture: &shared_texture,
            prepare,
            primitive,
            layer,
            stage: stage.as_ref(),
        };
        // The outputs of a program in the order of their numbers.
        let outputs: (Vec<_>, Vec<_>) = color
            .map(|c| (c, blend))
            .into_iter()
            .chain(emit.others.iter().map(|o| (o.surface, o.blend)))
            .unzip();
        let triangle = match (&color, &stored) {
            (_, None) if plain && !outputs.0.is_empty() => {
                Ok(triangle(&outputs.0, &outputs.1, &[], bounds))
            }
            (Some(_), Some(Ok(_))) if !storage_groups.is_empty() => {
                Ok(triangle(&outputs.0, &outputs.1, &storage_groups, bounds))
            }
            (None, None) if plain && (depth_only || exported) => {
                Ok(triangle(&[], &[], &[], bounds))
            }
            (None, Some(Ok(surfaces))) if !surfaces.is_empty() => {
                let [x0, y0, x1, y1] = bounds;
                let [.., right, bottom] = surfaces[0].rect;
                let bounds = [x0, y0, x1.min(right), y1.min(bottom)];
                Ok(triangle(surfaces, &[], &[], bounds))
            }
            (None, Some(Ok(_))) if !storage_groups.is_empty() => {
                Ok(triangle(&[], &[], &storage_groups, bounds))
            }
            // The reason a program cannot run is named like that of others.
            (None, Some(Err("store-program"))) => match program() {
                Err(reason) => {
                    note_text(format!("accel-declined-program-{reason}"));
                    Err("stores")
                }
                Ok(_) => Err("stores"),
            },
            (None, Some(Err(reason))) => {
                note(*reason);
                Err("stores")
            }
            _ if test.is_some() => Err("depth-test"),
            _ if depth.is_some() => Err("depth-target"),
            _ if has_store => Err("stores"),
            _ if !emit.others.is_empty() => Err("targets"),
            _ if masked => Err("masked"),
            _ if fill.conservative => Err("conservative"),
            _ => Err("clipped"),
        };
        let offered = {
            let _timer = phase("setup-offer");
            crate::accel::offer(triangle)
        };
        match offered {
            crate::accel::Offer::Declined(_) if stands_in => return Err("vertices-need-cpu"),
            crate::accel::Offer::Declined(phase) => why = phase,
            crate::accel::Offer::Repeat => return Err("accel-repeat"),
            crate::accel::Offer::Taken => {
                let alike = !stands_in
                    && mask == 15
                    && trial()
                    && clip == DepthClip::Whole
                    && projection.offset.is_none()
                    && !fill.conservative
                    // The bounds of stores end where their images do.
                    && !has_store;
                if alike && launch.way.get().is_none() {
                    let area = homogeneous_area(&exports).unwrap_or(0.)
                        * f64::from(viewport[0])
                        * f64::from(viewport[1]);
                    let _ = launch.way.set(Way {
                        viewport,
                        range: depth_range,
                        window,
                        rect,
                        exports_layer: vh.exports_layer(),
                        layer,
                        clockwise: (cull.is_some() || stencil || facts.sides).then_some(area > 0.),
                        front: facts
                            .sides
                            .then(|| exports[0].get(&FRONT).copied())
                            .flatten(),
                        fragment: fragment.clone(),
                    });
                }
                return Ok(Raster {
                    compare: depth.map_or(crate::depth::ALWAYS, |z| z.function),
                    blended: Vec::new(),
                    maxima: Default::default(),
                    surface_writes: false,
                    owners: Default::default(),
                    passed: 0,
                    depth: depth.is_some(),
                    pixel_bytes,
                    packed_shift: depth.and_then(|z| z.shift),
                    runs: Vec::new(),
                    pins,
                    depth_runs: Vec::new(),
                });
            }
        }
    }
    drop(timer);
    // A survey only looks at a part.
    let bounds = crate::survey::narrowed(bounds);
    // Reading it makes it an input, which a later triangle on a device could
    // not write.
    if let Some(test) = test.filter(|_| bounds[0] < bounds[2] && bounds[1] < bounds[3]) {
        test.load(memory)?;
    }
    let timer = (phase("shade-parallel"), phase(why));
    let fragment_target = color.and_then(|s| s.fragment_target());
    let mut quads = false;
    let mut refused = None;
    let parallel = facts.batch.as_ref().and_then(|batch| {
        let notes = Undo::start();
        quads = batch.implicit().iter().any(|&handle| {
            shared_texture(handle, None).is_some_and(|image| image.level(1).is_some())
        });
        if batch.shuffles() {
            note("shaded-with-shuffles");
            quads = true;
        }
        if quads {
            note("shaded-in-quads");
        }
        let job = crate::shade::Job {
            quads,
            program: batch,
            exports: &exports,
            projection: &projection,
            test,
            back,
            early,
            kills: fh.kills_pixels(),
            stores: has_store,
            primitive,
            layer,
            target: fragment_target,
            bounds,
            emit: &emit,
        };
        use crate::shade::Miss;
        let direct = crate::shade::Inputs {
            global: &global,
            textures: &textures,
            prepare,
            read: &constant,
            missed: None,
        };
        let shaded = job.run(&direct, &|miss, frozen| {
            match miss {
                Miss::Constant(bank, offset) => {
                    let value = read(4, bank, offset)?;
                    frozen.constants.insert((bank, offset), value);
                }
                Miss::Global(address, size) => {
                    let value = global(address, size)?;
                    frozen.globals.insert((address, size), value);
                }
                Miss::Image(handle, layer) => {
                    let image = shared_texture(handle, layer)?;
                    frozen.images.insert((handle, layer), image);
                }
                Miss::Level(id) => {
                    let mut levels = frozen.images.values().flat_map(|i| i.levels());
                    prepare(levels.find(|l| std::ptr::from_ref(*l) as usize == id)?)?;
                }
            }
            Some(())
        });
        // Fragments cannot read what the draw stores, so storing after all
        // of them ran, in their order, has the same effect.
        use crate::shade::Write;
        let shaded = shaded.map_err(|reason| refused = Some(reason)).ok();
        let shaded = shaded.filter(|out| {
            out.writes.iter().all(|w| match *w {
                Write::Store(h, c, v) => store(h, c, v),
                Write::Max(h, c, v) => maximum(h, c, v),
            })
        });
        if shaded.is_none() && !quads {
            // The sequential pass repeats every pixel and its notes.
            notes.undo();
            stores.take();
        }
        shaded
    });
    drop(timer);
    // One pixel by itself has no neighbours to take a level of detail from.
    if quads && parallel.is_none() {
        return Err(refused.unwrap_or("shade-stores"));
    }
    if crate::survey::follows() {
        let registers: Vec<u8> = match emit.others.first() {
            Some(other) if color.is_none() => other.results[..other.channels].to_vec(),
            _ => results[..channels].to_vec(),
        }
        .into_iter()
        .map(|r| r as u8)
        .collect();
        let [x0, y0, x1, _] = bounds;
        let passes = |pixel: [u32; 2]| {
            let sample = projection.sample(&exports, pixel, true)?;
            let Some(test) = test else {
                return Some(sample);
            };
            let z = f32::from_bits(projection.stored_depth(sample.interpolate(0x78)?));
            let outcome = test.outcome(pixel[0], pixel[1], z, back).ok()?;
            (outcome == Outcome::Pass).then_some(sample)
        };
        let width = x1.saturating_sub(x0);
        for part in [2, 1, 3].map(|n| x0 + width * n / 4) {
            let found =
                (part..(part + width / 4).min(x1)).find_map(|x| Some(([x, y0], passes([x, y0])?)));
            let Some((pixel, sample)) = found.filter(|_| y0 < bounds[3]) else {
                continue;
            };
            let env = FlatLayer {
                global: Some(&global),
                log: None,
                maximum: None,
                store: None,
                textures: Some(&textures),
                primitive: Some(primitive),
                prepare: Some(prepare),
                pixel,
                layer,
                perspective: Some(sample),
                read: &constant,
                missed: None,
            };
            let _own = crate::fragment_texture::FragmentScope::enter(fragment_target, pixel);
            let steps = crate::shade::PIXEL_STEPS;
            let why = emulator_shader::why::explain(&fs, &fg, &env, &registers, steps);
            crate::survey::followed(pixel, why.map_err(|e| format!("{e:?}")));
        }
    }
    let timer = phase("shade-sequential");
    let [x0, y0, x1, mut y1] = bounds;
    if parallel.is_some() {
        y1 = y0;
    }
    let mut out = parallel.unwrap_or_default();
    for y in y0..y1 {
        for x in x0..x1 {
            let pixel = [x, y];
            let Some(sample) = projection.sample(&exports, pixel, true) else {
                continue;
            };
            let outcome = if let Some(test) = test {
                let z = sample.interpolate(0x78).ok_or("depth-interpolation")?;
                test.outcome(x, y, f32::from_bits(projection.stored_depth(z)), back)?
            } else {
                Outcome::Pass
            };
            let accepted = outcome == Outcome::Pass;
            let stencil = test.and_then(|t| t.stencil(back));
            let stencil = stencil.filter(|face| face.changes(outcome));
            let stencil = stencil.map(|_| (pixel, outcome));
            if early && !accepted {
                out.early += 1;
                out.stencils.extend(stencil);
                continue;
            }
            let env = FlatLayer {
                global: Some(&global),
                log: None,
                maximum: if has_store { Some(&maximum) } else { None },
                store: if has_store { Some(&store) } else { None },
                textures: Some(&textures),
                primitive: Some(primitive),
                prepare: Some(prepare),
                pixel,
                layer,
                perspective: Some(sample),
                read: &constant,
                missed: None,
            };
            let _own = crate::fragment_texture::FragmentScope::enter(fragment_target, pixel);
            let state = emulator_shader::exec::run_metered(
                &fs,
                &fg,
                &env,
                Default::default(),
                crate::shade::PIXEL_STEPS,
                &mut remaining,
            );
            if matches!(state, Err(emulator_shader::exec::ExecError::Discarded)) {
                if !fh.kills_pixels() {
                    return Err("undeclared-discard");
                }
                continue;
            }
            let state = state.map_err(|e| match e {
                emulator_shader::exec::ExecError::Texture { at, .. } => {
                    note(if handles.len() > 1 {
                        "tex-multi-handle"
                    } else {
                        "tex-single-handle"
                    });
                    note(match handles.len() {
                        0 | 1 => "tex-handles-1",
                        2..=3 => "tex-handles-2-3",
                        _ => "tex-handles-4plus",
                    });
                    note(if loaded_any_texture.get() {
                        "tex-sibling-loaded"
                    } else {
                        "tex-no-sibling-loaded"
                    });
                    note(if !globals.0.borrow().is_empty() {
                        "tex-after-global-load"
                    } else {
                        "tex-before-global-load"
                    });
                    note(if pixel == [0, 0] {
                        "tex-origin"
                    } else {
                        "tex-later-pixel"
                    });
                    let in_entry = fg.blocks.get(&fg.entry()).is_some_and(|b| {
                        fs.instructions[b.instructions.clone()]
                            .iter()
                            .any(|(o, _)| *o == at)
                    });
                    note(if in_entry {
                        "tex-in-entry"
                    } else {
                        "tex-in-branch"
                    });
                    if let Some((&bid, _)) = fg.blocks.iter().find(|(_, b)| {
                        fs.instructions[b.instructions.clone()]
                            .iter()
                            .any(|(o, _)| *o == at)
                    }) {
                        let preds: Vec<_> = fg
                            .blocks
                            .values()
                            .filter(|b| match b.terminator {
                                emulator_shader::cfg::Terminator::Fallthrough(t)
                                | emulator_shader::cfg::Terminator::Jump(t) => t == bid,
                                emulator_shader::cfg::Terminator::Branch {
                                    taken,
                                    not_taken,
                                    ..
                                } => taken == bid || not_taken == bid,
                                emulator_shader::cfg::Terminator::ExitIf { not_taken, .. } => {
                                    not_taken == bid
                                }
                                emulator_shader::cfg::Terminator::Exit
                                | emulator_shader::cfg::Terminator::Indirect { .. } => false,
                            })
                            .collect();
                        note(match preds.len() {
                            0 => "tex-preds-0",
                            1 => "tex-preds-1",
                            _ => "tex-preds-2plus",
                        });
                        for p in preds {
                            if let emulator_shader::cfg::Terminator::Branch { guard, .. }
                            | emulator_shader::cfg::Terminator::ExitIf { guard, .. } =
                                p.terminator
                            {
                                let pred_idx = guard.index;
                                let writer = fs.instructions[p.instructions.clone()]
                                    .iter()
                                    .rev()
                                    .find_map(|(_, d)| match d.instr {
                                        emulator_shader::maxwell::Instr::Isetp { p, q, .. }
                                            if p == pred_idx || q == pred_idx =>
                                        {
                                            Some("tex-guard-isetp")
                                        }
                                        emulator_shader::maxwell::Instr::Fsetp { p, q, .. }
                                            if p == pred_idx || q == pred_idx =>
                                        {
                                            Some("tex-guard-fsetp")
                                        }
                                        emulator_shader::maxwell::Instr::Psetp { p, q, .. }
                                            if p == pred_idx || q == pred_idx =>
                                        {
                                            Some("tex-guard-psetp")
                                        }
                                        emulator_shader::maxwell::Instr::HalfPair {
                                            op: emulator_shader::maxwell::HalfOp::Compare { .. },
                                            ..
                                        } => Some("tex-guard-hsetp2"),
                                        _ => None,
                                    })
                                    .unwrap_or("tex-guard-earlier");
                                note(writer);
                            }
                        }
                    }
                    if let Some((_, decoded)) = fs.instructions.iter().find(|(o, _)| *o == at) {
                        note(if decoded.guard.index == emulator_shader::maxwell::PT {
                            "tex-unpredicated"
                        } else {
                            "tex-predicated"
                        });
                        if let emulator_shader::maxwell::Instr::Tex {
                            aoffi, nodep, ndv, ..
                        } = decoded.instr
                        {
                            note(if aoffi { "tex-aoffi" } else { "tex-no-aoffi" });
                            note(if nodep { "tex-nodep" } else { "tex-dep" });
                            note(if ndv { "tex-ndv" } else { "tex-no-ndv" });
                        }
                        note(match decoded.instr {
                            emulator_shader::maxwell::Instr::Texs { kind: 1, .. } => {
                                "tex-op-texs-1"
                            }
                            emulator_shader::maxwell::Instr::Texs { kind: 2, .. } => {
                                "tex-op-texs-2"
                            }
                            emulator_shader::maxwell::Instr::Texs { kind: 3, .. } => {
                                "tex-op-texs-3"
                            }
                            emulator_shader::maxwell::Instr::Texs { .. } => "tex-op-texs-other",
                            emulator_shader::maxwell::Instr::Tex { blod: 1, .. } => "tex-op-tex-lz",
                            emulator_shader::maxwell::Instr::Tex { blod: 2, .. } => "tex-op-tex-lb",
                            emulator_shader::maxwell::Instr::Tex { .. } => "tex-op-tex-other",
                            emulator_shader::maxwell::Instr::TldsArray { .. } => {
                                "tex-op-tlds-array"
                            }
                            emulator_shader::maxwell::Instr::Tlds2d { .. } => "tex-op-tlds-2d",
                            emulator_shader::maxwell::Instr::TextureSize { .. } => "tex-op-txq",
                            _ => "tex-op-other",
                        });
                    }
                    "pixel-texture"
                }
                emulator_shader::exec::ExecError::Constant { .. } => "pixel-constant",
                emulator_shader::exec::ExecError::Attribute { attr, at } => match attr {
                    0x60 => "pixel-primitive",
                    0x64 => "pixel-layer",
                    0x70..=0x7c => "pixel-coordinate",
                    0x80..=0x27c => {
                        note(
                            match exports.iter().filter(|v| v.contains_key(&attr)).count() {
                                0 => "varying-absent",
                                3 => "varying-present",
                                _ => "varying-incomplete",
                            },
                        );
                        note(if accepted {
                            "depth-accepted"
                        } else {
                            "depth-rejected"
                        });
                        let lane = usize::from((attr - 0x80) / 4);
                        let imap = 192 + 2 * lane;
                        note(
                            [
                                "pixel-undeclared",
                                "pixel-flat",
                                "pixel-perspective",
                                "pixel-linear",
                            ][((fh.words[imap / 32] >> (imap % 32)) & 3) as usize],
                        );
                        let bit = 432 + lane;
                        note(if vh.words[bit / 32] & (1 << (bit % 32)) != 0 {
                            "vertex-declared"
                        } else {
                            "vertex-undeclared"
                        });
                        note(
                            if exports
                                .iter()
                                .all(|v| v.keys().any(|&a| a >= 0x80 && a <= 0x27c))
                            {
                                "other-exports"
                            } else {
                                "no-other-exports"
                            },
                        );
                        note(
                            if exports
                                .iter()
                                .all(|v| v.keys().any(|&a| a / 16 == attr / 16))
                            {
                                "same-vector"
                            } else {
                                "missing-vector"
                            },
                        );
                        if let Some((_, d)) = fs.instructions.iter().find(|(o, _)| *o == at) {
                            if let emulator_shader::maxwell::Instr::Ipa { mode, d: dst, .. } =
                                d.instr
                            {
                                note(["ipa-pass", "ipa-mul", "ipa-flat", "ipa-sc"][mode as usize]);
                                if dst == 255 {
                                    note("ipa-rz");
                                }
                            }
                        }
                        "pixel-varying"
                    }
                    0x3fc => "pixel-front-face",
                    _ => "pixel-system-input",
                },
                emulator_shader::exec::ExecError::Condition { .. } => "pixel-condition",
                emulator_shader::exec::ExecError::StepBudget => {
                    note_text(format!(
                        "pixel-budget-{}-code-{}-blocks-{}-size-{}x{}",
                        if remaining == 0 { "pass" } else { "pixel" },
                        fs.instructions.len(),
                        fg.blocks.len(),
                        x1 - x0,
                        bounds[3] - y0,
                    ));
                    "pixel-budget"
                }
                emulator_shader::exec::ExecError::Unsupported { at, instr } => match instr {
                    emulator_shader::maxwell::Instr::Xmad { cc: true, .. } => "pixel-xmad-cc",
                    emulator_shader::maxwell::Instr::Xmad { x: true, .. } => "pixel-xmad-carry",
                    emulator_shader::maxwell::Instr::Xmad { .. } => "pixel-xmad-csfu",
                    emulator_shader::maxwell::Instr::LoadGlobal { .. } => "pixel-global",
                    emulator_shader::maxwell::Instr::TexOther { top } => {
                        note("pixel-live-other");
                        emulator_shader::census::identify((top as u64) << 48)
                            .unwrap_or("pixel-texture-other")
                    }
                    emulator_shader::maxwell::Instr::Texs { .. } => {
                        // Operand shapes of every scalar sample in the program,
                        // plus whether each one's image opens. No contents.
                        for block in fg.blocks.values() {
                            for (o, d) in &fs.instructions[block.instructions.clone()] {
                                let emulator_shader::maxwell::Instr::Texs {
                                    d0,
                                    d1,
                                    a,
                                    b,
                                    handle,
                                    kind,
                                    mask,
                                } = d.instr
                                else {
                                    continue;
                                };
                                let image = shared_texture(handle, None);
                                note_text(format!(
                                    "texs-{}-kind-{kind}-mask-{mask}-rz-{}{}{}{}-{}",
                                    if *o == at { "stop" } else { "other" },
                                    u8::from(d0 == 255),
                                    u8::from(d1 == 255),
                                    u8::from(a == 255),
                                    u8::from(b == 255),
                                    image.map_or("refused".into(), |i| i.shape()),
                                ));
                            }
                        }
                        "pixel-texs"
                    }
                    emulator_shader::maxwell::Instr::Tex {
                        blod,
                        tex_type,
                        aoffi,
                        ..
                    } => {
                        note_text(format!("tex-type-{tex_type}-offset-{aoffi}"));
                        [
                            "tex-implicit",
                            "tex-zero",
                            "tex-bias",
                            "tex-level",
                            "tex-reserved",
                            "tex-reserved",
                            "tex-lba",
                            "tex-lla",
                        ][blod as usize]
                    }
                    emulator_shader::maxwell::Instr::Tld4s {
                        aoffi, dc, half, ..
                    } => {
                        note_text(format!("tld4s-offset-{aoffi}-dc-{dc}-half-{half}"));
                        "pixel-tld4"
                    }
                    emulator_shader::maxwell::Instr::Tld4 {
                        tex_type,
                        mask,
                        form,
                        dc,
                        ndv,
                        ..
                    } => {
                        note_text(format!(
                            "tld4-type-{tex_type}-mask-{mask}-form-{form}-dc-{dc}-ndv-{ndv}"
                        ));
                        "pixel-tld4"
                    }
                    emulator_shader::maxwell::Instr::Iadd { x: true, .. } => "pixel-iadd-carry",
                    emulator_shader::maxwell::Instr::Iadd { .. } => "pixel-iadd",
                    emulator_shader::maxwell::Instr::Mufu { .. } => "pixel-mufu",
                    emulator_shader::maxwell::Instr::SurfaceStore { .. } => "pixel-store",
                    emulator_shader::maxwell::Instr::SurfaceMax { .. } => "pixel-max",
                    emulator_shader::maxwell::Instr::Ipa { .. } => "pixel-ipa",
                    emulator_shader::maxwell::Instr::TldsArray { .. } => "pixel-tlds-array",
                    emulator_shader::maxwell::Instr::Tlds2d { .. } => "pixel-tlds",
                    emulator_shader::maxwell::Instr::DoubleToFloat { .. } => "pixel-double-nan",
                    emulator_shader::maxwell::Instr::LoadConstant { .. } => "pixel-ldc",
                    emulator_shader::maxwell::Instr::Lop { .. } => "pixel-lop",
                    _ => "pixel-unsupported",
                },
                _ => "pixel-execution",
            })?;
            out.stencils.extend(stencil);
            if !accepted {
                continue;
            }
            let window_z = || {
                let z = env.perspective.as_ref()?.interpolate(0x78)?;
                Some(projection.stored_depth(z))
            };
            if let Err(reason) = emit.push(|r| state.registers[r], window_z, pixel, &mut out) {
                if reason == "pixel-nonfinite" {
                    note_nonfinite_origin(&fs, &fg, &env);
                    for (channel, &r) in results[..channels].iter().enumerate() {
                        let v = f32::from_bits(state.registers[r]);
                        if !v.is_finite() {
                            note(
                                ["nonfinite-r", "nonfinite-g", "nonfinite-b", "nonfinite-a"]
                                    [channel],
                            );
                            note(if v.is_nan() {
                                "nonfinite-nan"
                            } else if v > 0. {
                                "nonfinite-positive"
                            } else {
                                "nonfinite-negative"
                            });
                        }
                    }
                }
                return Err(reason);
            }
        }
    }
    let crate::shade::Out {
        samples,
        others: other_samples,
        blend: mut blend_samples,
        early: early_count,
        passed,
        writes: _,
        depths,
        stencils,
    } = out;
    if early_count != 0 && blend.is_none() {
        note(if samples.is_empty() {
            "depth-rejection-no-writes"
        } else {
            "depth-rejection-with-writes"
        });
    }
    drop(timer);
    let _timer = phase("collect-pixels");
    let mut stores = stores.into_inner();
    let maxima = std::mem::take(&mut stores.maxima);
    if has_store {
        runs = stores.finish()?;
        note(if runs.is_empty() && maxima.is_empty() {
            "surface-no-writes"
        } else {
            "surface-staged"
        });
    }
    // Keep FP32 exports and per-attachment state through the ordered read.
    let mut blended: Vec<(u64, Vec<u8>, crate::blend::Blend, u8)> = Vec::new();
    // Two attachments may blend differently, so each plan has its own runs.
    while let Some(&(_, _, plan, slot)) = blend_samples.first() {
        let mut pixels = Vec::with_capacity(blend_samples.len());
        blend_samples.retain(|(address, values, p, s)| {
            let own = (*p, *s) == (plan, slot);
            if own {
                let mut bytes = [0; 16];
                for (b, v) in bytes.chunks_exact_mut(4).zip(values) {
                    b.copy_from_slice(&v.to_le_bytes());
                }
                pixels.push((*address, bytes));
            }
            !own
        });
        let found = crate::shade::runs(pixels, plan.pixel_bytes(), 16);
        if blended.len() + found.len() > crate::methods::preparation_span_limit() {
            return Err("blend-run-limit");
        }
        blended.extend(found.into_iter().map(|(a, b)| (a, b, plan, slot)));
    }
    blended.sort_by_key(|run| run.0);
    let several = !emit.others.is_empty();
    let mut owners = [vec![], vec![]];
    if several {
        owners[1].extend(blended.iter().map(|run| run.3));
    }
    let blended = blended.into_iter().map(|(a, b, plan, _)| (a, b, plan));
    let blended = blended.collect();
    let sizes = (emit.others.iter()).map(|o| (o.surface.pixel_bytes() as usize, o.slot));
    for (samples, (pixel_bytes, slot)) in
        std::iter::once((samples, (pixel_bytes, 0))).chain(other_samples.into_iter().zip(sizes))
    {
        if samples.is_empty() {
            continue;
        }
        // A run never continues into the next attachment.
        let own = runs.len();
        for (address, bytes) in crate::shade::runs(samples, pixel_bytes, pixel_bytes) {
            let count = runs.len();
            match runs.last_mut() {
                Some((a, b)) if count > own && *a + b.len() as u64 == address => b.extend(bytes),
                _ if count >= crate::methods::preparation_span_limit() => {
                    return Err("raster-run-limit");
                }
                _ => runs.push((address, bytes)),
            }
        }
        if several {
            owners[0].resize(runs.len(), slot);
        }
    }
    if let Some(test) = test {
        test.write(&depths);
        test.write_stencils(back, &stencils);
    }
    Ok(Raster {
        compare: depth.map_or(crate::depth::ALWAYS, |z| z.function),
        blended,
        maxima,
        surface_writes: has_store,
        owners,
        passed,
        depth: depth.is_some(),
        pixel_bytes,
        packed_shift: depth.and_then(|z| z.shift),
        runs,
        pins,
        depth_runs: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A vertex has no neighbours, so it reads the first level.
    #[test]
    fn vertices_read_volumes_but_only_as_such() {
        use emulator_shader::exec::Environment;
        let volume = std::sync::Arc::new(crate::fragment_texture::tests::volume(2, 2, 0).unwrap());
        let flat = std::sync::Arc::new(crate::fragment_texture::tests::levels(1));
        let textures = |h, layer: Option<u32>| match (h, layer) {
            (3, None) => Some(volume.clone()),
            (4, None) => Some(flat.clone()),
            _ => None,
        };
        let vertex = VertexIds {
            looks: None,
            read: &|_, _| None,
            textures: Some(&textures),
            prepare: Some(&|_| Some(())),
            global: None,
            input: None,
            vertex: 0,
            instance: 0,
        };
        let at = [(19. + 0.5) / 20., (8. + 0.5) / 9., (2. + 0.5) / 3.];
        let found = vertex.texture_3d(3, at, None).unwrap();
        let found = found.map(|v| (v * 255.).round() as u32);
        assert_eq!(found, [19, 8, 170, 255]);
        assert_eq!(vertex.texture_3d(3, at, Some(f32::NAN)), None);
        assert_eq!(vertex.texture_3d(4, at, None), None);
        assert_eq!(vertex.texture_cube(3, at, 0.), None);
        assert_eq!(vertex.texture_array_2d(3, 1, [0.; 2], true), None);
        // An array tells the size of its layers, but not any other view.
        let textures = |h, layer: Option<u32>| (h == 5 && layer == Some(0)).then(|| flat.clone());
        let vertex = VertexIds {
            looks: None,
            textures: Some(&textures),
            ..vertex
        };
        let size = flat.size();
        assert_eq!(vertex.texture_size_2d(5, 0), Some(size));
        assert_eq!(vertex.texture_size_2d(5, 1), None);
        assert_eq!(vertex.texture_size_2d(6, 0), None);
        // The first of several levels, whose texels are all zero.
        let several = std::sync::Arc::new(crate::fragment_texture::tests::levels(3));
        let textures = |_, _: Option<u32>| Some(several.clone());
        let vertex = VertexIds {
            looks: None,
            textures: Some(&textures),
            ..vertex
        };
        let look = |bias| vertex.texture_2d_bias(5, 0.5, 0.5, bias, [0; 2]);
        assert_eq!(look(0.), Some([0., 0., 0., 1.]));
        assert_eq!([look(1.), look(f32::NAN)], [None; 2]);
        let second = vertex.texture_2d(5, 0.5, 0.5, 1., [0; 2]).unwrap();
        assert_eq!(second[0], 51. / 255.);
    }
    #[test]
    fn vertices_that_ran_are_found_by_number() {
        let one = |n: u32| Exports::from([(0x70, n), (0x80, n + 1)]);
        let dense: Ran = (5..9).map(|n| (n, one(n))).collect();
        let gaps: Ran = [5, 6, 9, u32::MAX - 1]
            .into_iter()
            .map(|n| (n, one(n)))
            .collect();
        for (ran, known) in [
            (dense, vec![5, 6, 7, 8]),
            (gaps, vec![5, 6, 9, u32::MAX - 1]),
        ] {
            for id in (0..12).chain([u32::MAX - 1, u32::MAX]) {
                let expected = known.contains(&id).then(|| one(id));
                assert_eq!(ran.get(&id), expected.as_ref(), "{id}");
            }
        }
        assert!(Ran::default().get(&0).is_none() && Ran::default().is_empty());
        // A place that another vertex left is only a hint.
        let other = Exports::from([(0x74, 1), (0x78, 2), (0x80, 3)]);
        for place in 0..5 {
            let mut place = place;
            assert_eq!(other.get_near(0x80, &mut place), Some(3));
            assert_eq!(place, 2);
            assert_eq!(other.get_near(0x70, &mut place), None);
        }
    }
    /// Palette skinning: per vertex four bones of three rows, four weights.
    #[test]
    fn skinned_vertices_run_together_as_they_do_alone() {
        use emulator_shader::{
            exec::{run, State},
            maxwell::{Decoded, Instr, Pred, Source},
        };
        let mut code = vec![];
        let mut push = |instr| {
            let guard = Pred {
                index: 7,
                negate: false,
            };
            code.push((8 * code.len(), Decoded { guard, instr }));
        };
        let fetch = |first, attr| Instr::VertexAttribute {
            store: false,
            first,
            attr,
            count: 4,
        };
        push(fetch(0, 0x80));
        push(fetch(4, 0x90)); // weights
        push(fetch(8, 0xa0)); // byte offsets of bones
        for row in 0..3u8 {
            push(Instr::Mov32i {
                d: 20 + row,
                imm: 0,
                lanes: 15,
            });
            for bone in 0..4u8 {
                for pair in 0..2u8 {
                    push(Instr::LoadConstant {
                        d: 12 + 2 * pair,
                        a: 8 + bone,
                        bank: 3,
                        offset: i16::from(16 * row + 8 * pair),
                        size: 5,
                    });
                }
                let mad = |d, a, b, c| Instr::Ffma {
                    cc: false,
                    d,
                    a,
                    b: Source::Reg(b),
                    c: Source::Reg(c),
                    neg_b: false,
                    neg_c: false,
                    sat: false,
                    fmz: false,
                };
                push(mad(16, 12, 0, 15));
                push(mad(16, 13, 1, 16));
                push(mad(16, 14, 2, 16));
                push(mad(20 + row, 16, 4 + bone, 20 + row));
            }
        }
        push(Instr::Mov32i {
            d: 23,
            imm: 1f32.to_bits(),
            lanes: 15,
        });
        for attr in [0x70, 0x90, 0x80] {
            push(Instr::VertexAttribute {
                store: true,
                first: 20,
                attr,
                count: 4,
            });
        }
        push(Instr::Exit { cc: 15 });

        let listing = Listing {
            instructions: code,
            ..Default::default()
        };
        let graph = build(&listing).unwrap();
        let program = emulator_shader::batch::Program::new(&listing, &graph).unwrap();
        let reads = std::cell::Cell::new(0);
        let bound = std::cell::Cell::new(0x1_0000);
        let read = |bank: u8, offset: u32| {
            reads.set(reads.get() + 1);
            (bank == 3 && offset < bound.get()).then(|| (offset as f32 * 0.37 - 90.).to_bits())
        };
        let input = |id: u32, attr: u16| {
            Some(match attr {
                0xa0..=0xac => (id * 7 + u32::from(attr)) % 60 * 48,
                _ => (id as f32 * 0.1 + f32::from(attr)).to_bits(),
            })
        };
        let vertex = |vertex| VertexIds {
            looks: None,
            read: &read,
            textures: None,
            prepare: None,
            global: None,
            input: Some(&input),
            vertex,
            instance: 0,
        };
        let count = 420;
        let alone: Vec<Exports> = (0..count)
            .map(|id| {
                let state = run(&listing, &graph, &vertex(id), State::default(), 4096).unwrap();
                state.vertex_outputs.into_iter().collect()
            })
            .collect();
        assert_eq!(alone[0].keys().count(), 12);
        reads.set(0);
        let ids: Vec<u32> = (0..count).collect();
        let words = Words::default();
        for (ids, alone) in ids.chunks(LANES).zip(alone.chunks(LANES)) {
            let lanes: Vec<_> = ids.iter().map(|&id| vertex(id)).collect();
            assert_eq!(Vertices(&lanes, &words).run(&program).unwrap(), alone);
        }
        // No word of the palette was asked for twice.
        assert_eq!(reads.get(), 60 * 12);
        bound.set(48);
        let lanes: Vec<_> = (0..16).map(vertex).collect();
        let words = Words::default();
        let failed = Vertices(&lanes, &words).outputs(&program);
        assert_eq!(failed.unwrap_err(), "constant");

        // Several threads find the same, and what they guessed is confirmed
        // with one read of each word here.
        struct Sharing<F>(F);
        impl<F> Attributes for Sharing<F>
        where
            F: Fn(u32, u16) -> Option<u32> + Copy + Send + Sync + 'static,
        {
            fn one(&self, id: u32, attr: u16) -> Option<u32> {
                self.0(id, attr)
            }
            fn shared(&self) -> Option<Box<dyn Attributes + Send + Sync>> {
                Some(Box::new(self.0))
            }
        }
        let sharing = Sharing(input);
        let bank = |change: Option<u32>| {
            let words = (0..0x1_0000 / 4).map(|i| {
                let bits = (i as f32 * 4. * 0.37 - 90.).to_bits();
                bits ^ u32::from(change == Some(i))
            });
            words.flat_map(u32::to_le_bytes).collect::<Vec<u8>>()
        };
        let source = |_| Err("no-source");
        let memory = |_, _, _: crate::fragment_texture::Snapshot| Err("no-memory");
        let share = |threads, peek: &dyn Fn(u8) -> Option<Vec<u8>>, input: &dyn Attributes| {
            bound.set(0x1_0000);
            reads.set(0);
            let ids = TriangleIds {
                first: 0,
                instance: 0,
            };
            let inputs = crate::captures::Inputs::new(ids, count, &source, &memory, &read);
            let inputs = inputs.with_banks(peek);
            let read = |bank, offset| inputs.constant(bank, offset);
            let first = |id| VertexIds {
                read: &read,
                ..vertex(id)
            };
            let lanes: Vec<_> = (0..LANES as u32).map(first).collect();
            Vertices(&lanes, &Words::default()).run(&program).unwrap();
            crate::shade::with_shading_threads(threads, || {
                share_vertices(&program, &inputs, input, LANES as u32, count)
            })
        };
        for threads in [2, 3, 7] {
            let rest = share(threads, &|_| Some(bank(None)), &sharing);
            assert!(rest.unwrap() == alone[LANES..], "{threads}");
            assert_eq!(reads.get(), 60 * 12);
        }
        // One thread, no copy to work with, and a copy or attributes that
        // are not enough, leave it to the caller. So does a wrong guess.
        let good = |_| Some(bank(None));
        assert!(share(1, &good, &sharing).is_none());
        assert!(share(2, &|_| None, &sharing).is_none());
        assert!(share(2, &|_| Some(vec![0; 64]), &sharing).is_none());
        assert!(share(2, &good, &input).is_none());
        assert!(share(2, &|_| Some(bank(Some(59 * 12 + 2))), &sharing).is_none());
    }
    #[test]
    fn only_a_draw_without_any_visible_triangle_covers_nothing() {
        let vertex = |x: f32, y: f32, layer: Option<u32>| {
            let position = [(0x70, x.to_bits()), (0x74, y.to_bits())];
            Exports::from_iter(position.into_iter().chain(layer.map(|l| (0x64, l))))
        };
        let all = |corners: [[f32; 2]; 4], layer| -> Ran {
            let ids = 0..;
            ids.zip(corners.map(|[x, y]| vertex(x, y, layer))).collect()
        };
        let quad = [[0, 1, 2], [2, 1, 3]];
        let point = all([[0.5, 0.5]; 4], None);
        assert!(covers_nothing(&quad, &point, None));
        // Only the second triangle has an area.
        let half = all([[0., 0.], [0., 0.], [1., 0.], [0., 1.]], None);
        assert!(!covers_nothing(&quad, &half, None));
        // These would be refused, which must not be skipped.
        let bad = all([[f32::NAN, 0.]; 4], None);
        assert!(!covers_nothing(&quad, &bad, None));
        assert!(!covers_nothing(&quad, &point, Some(&|_| true)));
        assert!(!covers_nothing(&[[0, 1, 9]], &point, None));
        let layered = all([[0.; 2]; 4], Some(3));
        assert!(!covers_nothing(&quad, &layered, None));
        assert!(!covers_nothing(&quad, &layered, Some(&|l| l < 3)));
        assert!(covers_nothing(&quad, &layered, Some(&|l| l == 3)));
        let mut mixed = layered;
        mixed.exports[3] = vertex(0., 0., Some(2));
        assert!(!covers_nothing(&quad, &mixed, Some(&|_| true)));
    }
    #[test]
    fn nested_trials_restore_strict_execution_on_unwind() {
        assert!(!trial());
        let result = std::panic::catch_unwind(|| {
            layered_policy(true, || {
                assert!(ROBUST_ARRAY.get());
                experimental_layered(|| {
                    assert!(trial());
                    assert!(!ROBUST_ARRAY.get());
                });
                assert!(ROBUST_ARRAY.get());
                assert!(trial());
                panic!("abort trial");
            })
        });
        assert!(result.is_err());
        assert!(!ROBUST_ARRAY.get());
        assert!(!trial());
    }

    #[test]
    fn projection_bounds_never_drop_a_covered_pixel() {
        let mut seed = 1u32;
        let mut next = |range: f32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 8) as f32 / 16_777_216. - 0.5) * range
        };
        let rect = [3, 2, 40, 29];
        let (mut covered, mut skipped) = (0, 0);
        for i in 0..2000 {
            let range = [0.2, 1., 4., 1000.][i % 4];
            let (cx, cy) = (next(2.5), next(2.5));
            let exports = std::array::from_fn(|_| {
                let w = 1.5 + next(2.);
                Exports::from([
                    (0x70, ((cx + next(range)) * w).to_bits()),
                    (0x74, ((cy + next(range)) * w).to_bits()),
                    (0x7c, w.to_bits()),
                ])
            });
            let Some(p) = Projection::new(&exports, [22., -16., 1., 22., 16., 0.]) else {
                continue;
            };
            let [x0, y0, x1, y1] = p.bounds(rect);
            assert!(x0 >= 3 && y0 >= 2 && x1 <= 40 && y1 <= 29);
            for y in rect[1]..rect[3] {
                for x in rect[0]..rect[2] {
                    let inside = (x0..x1).contains(&x) && (y0..y1).contains(&y);
                    skipped += usize::from(!inside);
                    if p.sample(&exports, [x, y], true).is_some() {
                        covered += 1;
                        assert!(inside, "{i}: {x},{y}");
                    }
                }
            }
        }
        assert!(covered > 1000 && skipped > 1000);
    }

    const UNIT: DepthRange = DepthRange {
        visible: [0., 1.],
        culled: [0., 1.],
        clamp: [0., 1.],
    };
    const CLAMPED: DepthRange = DepthRange {
        visible: [f64::NEG_INFINITY, f64::INFINITY],
        culled: [f64::NEG_INFINITY, f64::INFINITY],
        clamp: [0., 1.],
    };

    #[test]
    fn polygon_offset_follows_slope_step_and_clamp() {
        let bias = |slope, units, clamp| DepthBias {
            slope,
            units,
            clamp,
        };
        let step = 2f64.powi(-24);
        // Steps are those of the largest depth: 0.5 to 1 has 2^-24, 1 has 2^-23.
        assert_eq!(bias(0., 3., 0.).offset(9., Some(0.75)), Some(3. * step));
        assert_eq!(bias(0., 3., 0.).offset(9., Some(1.)), Some(6. * step));
        assert_eq!(bias(0., 3., 0.).offset(9., None), Some(3. * step));
        assert_eq!(bias(2., 0., 0.).offset(0.25, Some(0.75)), Some(0.5));
        assert_eq!(bias(-2., 0., 0.).offset(0.25, Some(0.75)), Some(-0.5));
        assert_eq!(bias(2., 0., 0.125).offset(0.25, Some(0.75)), Some(0.125));
        assert_eq!(bias(-2., 0., 0.125).offset(0.25, Some(0.75)), Some(-0.5));
        assert_eq!(bias(-2., 0., -0.125).offset(0.25, Some(0.75)), Some(-0.125));
        assert_eq!(bias(f32::MAX, 0., 0.).offset(f64::MAX, Some(0.75)), None);

        // Depth rises by 1/64 per pixel in X and 1/128 in Y, also when the
        // corners have different W.
        let viewport = [16., 16., 1., 16., 16., 0.];
        let corner = |[x, y, z]: [f32; 3], w: f32| {
            let v = [x * w, y * w, z * w, w].map(f32::to_bits);
            Exports::from_iter([0x70, 0x74, 0x78, 0x7c].into_iter().zip(v))
        };
        let v = [
            corner([-1., -1., 0.], 1.),
            corner([1., -1., 0.5], 2.),
            corner([-1., 1., 0.25], 4.),
        ];
        let depth = |p: &Projection, pixel| {
            let sample = p.sample(&v, pixel, true)?.interpolate(0x78)?;
            Some(f32::from_bits(p.stored_depth(sample)))
        };
        for clipped in [false, true] {
            let projection = || match clipped {
                false => Projection::new(&v, viewport).unwrap(),
                true => Projection::clipped(&v, viewport, UNIT).unwrap(),
            };
            let plain = projection();
            let before = depth(&plain, [4, 6]).unwrap();
            for (bias, change) in [
                (bias(4., 0., 0.), 1. / 16.),
                (bias(4., 0., 0.03125), 1. / 32.),
                (bias(0., 1024., 0.), 1024. * 2f32.powi(-24)),
                // Stored depths stay in the viewport's range.
                (bias(-1000., 0., 0.), -before),
                (bias(1000., 0., 0.), 1. - before),
            ] {
                let moved = projection().biased(&v, bias, UNIT, true).unwrap();
                let after = depth(&moved, [4, 6]).unwrap();
                assert!((after - before - change).abs() < 1e-6, "{bias:?} {after}");
                // The offset decides no coverage.
                for pixel in (0..32).flat_map(|y| (0..32).map(move |x| [x, y])) {
                    let covers = |p: &Projection| p.sample(&v, pixel, true).is_some();
                    assert_eq!(covers(&moved), covers(&plain), "{pixel:?}");
                }
            }
        }
    }

    #[test]
    fn clamped_depths_keep_their_pixels() {
        let v = [[-1., -1., -1., 1.], [3., -1., 3., 1.], [-1., 3., -1., 1.]].map(corner);
        let viewport = [8., 8., 1., 8., 8., 0.];
        let cut = Projection::clipped(&v, viewport, UNIT).unwrap();
        let kept = Projection::clipped(&v, viewport, CLAMPED).unwrap();
        let mut depths = std::collections::BTreeSet::new();
        for x in 0..16 {
            // Window depth runs from -1 to 1 across the sixteen columns.
            let expected = (x as f32 + 0.5) / 8. - 1.;
            let sample = kept.sample(&v, [x, 3], true).unwrap();
            let z = sample.interpolate(0x78).unwrap();
            assert_eq!(f32::from_bits(z), expected);
            assert_eq!(f32::from_bits(kept.stored_depth(z)), expected.max(0.));
            assert_eq!(cut.sample(&v, [x, 3], true).is_some(), expected >= 0.);
            depths.insert(kept.stored_depth(z));
        }
        assert_eq!(depths.len(), 9);
        let all = [-3., -2., -1.].map(|z| corner([0., 0., z, 1.]));
        let clip = |r| depth_clip(&all, [1., 0.], || Ok(r));
        assert_eq!(clip(UNIT), Ok(DepthClip::Nothing));
        assert_eq!(clip(CLAMPED), Ok(DepthClip::Partial));
        // Kept when it crosses the volume, but not when wholly outside.
        let culled = DepthRange {
            culled: [0., 1.],
            ..CLAMPED
        };
        assert_eq!(clip(culled), Ok(DepthClip::Nothing));
        assert_eq!(kept.stored_depth(2f32.to_bits()), 1f32.to_bits());
        let plain = Projection::new(&v, viewport).unwrap();
        assert_eq!(plain.stored_depth(7), 7);
    }

    fn corner([x, y, z, w]: [f32; 4]) -> Exports {
        [
            (0x70, x),
            (0x74, y),
            (0x78, z),
            (0x7c, w),
            (0x80, x + 2. * y - z),
        ]
        .map(|(a, v)| (a, v.to_bits()))
        .into()
    }

    /// Splitting at the near plane by hand and drawing the ordinary pieces must
    /// cover the same pixels with the same depth and attributes.
    #[test]
    fn clipped_projection_matches_triangles_split_at_the_planes() {
        let mut seed = 7u32;
        let mut next = |low: f32, high: f32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            low + (seed >> 8) as f32 / 16_777_216. * (high - low)
        };
        let viewport = [16., -16., 1., 16., 16., 0.];
        let (mut covered, mut behind, mut removed) = (0, 0, 0);
        for i in 0..1500 {
            let v: [[f32; 4]; 3] = std::array::from_fn(|_| {
                let w = if i % 3 == 0 {
                    next(0.5, 2.)
                } else {
                    next(-1., 2.)
                };
                [next(-2., 2.), next(-2., 2.), next(-0.5, 1.5), w]
            });
            if v.iter().all(|v| v[3] <= 0.) {
                continue;
            }
            // Clip against z >= 0 and z <= w, which leaves only w >= 0.
            let mut polygon: Vec<[f64; 4]> = v.map(|v| v.map(f64::from)).to_vec();
            for plane in [|v: &[f64; 4]| v[2], |v: &[f64; 4]| v[3] - v[2]] {
                let old = std::mem::take(&mut polygon);
                for (k, a) in old.iter().enumerate() {
                    let b = &old[(k + 1) % old.len()];
                    let (da, db) = (plane(a), plane(b));
                    if da >= 0. {
                        polygon.push(*a);
                    }
                    if (da >= 0.) != (db >= 0.) {
                        let t = da / (da - db);
                        polygon.push(std::array::from_fn(|n| a[n] + t * (b[n] - a[n])));
                    }
                }
            }
            let window: Vec<[f64; 2]> = polygon
                .iter()
                .map(|v| [16. + 16. * v[0] / v[3], 16. - 16. * v[1] / v[3]])
                .collect();
            // Corners next to W = 0 leave this reference no precision.
            if window.iter().flatten().any(|v| v.is_nan() || v.abs() > 1e6) {
                continue;
            }
            let exports = v.map(corner);
            let p = Projection::clipped(&exports, viewport, UNIT).unwrap();
            assert_eq!(p.xy.is_none(), v.iter().any(|v| v[3] <= 0.), "{i}");
            behind += usize::from(p.xy.is_none());
            let bounds = p.bounds([0, 0, 32, 32]);
            for y in 0..32 {
                let mut rows = [[[0.; LANES]; 3]; 2];
                let mask = [0, 1].map(|n| p.sample_row(16 * n, y, &mut rows[n as usize]));
                for x in 0..32 {
                    let center = [f64::from(x) + 0.5, f64::from(y) + 0.5];
                    // Distance to the convex outline, by the smallest side.
                    let mut sides = window.iter().enumerate().filter_map(|(k, &a)| {
                        let b = window[(k + 1) % window.len()];
                        let length = (b[0] - a[0]).hypot(b[1] - a[1]);
                        (length > 1e-9).then(|| edge(a, b, center) / length)
                    });
                    let first = sides.next();
                    let (min, max) = sides
                        .fold((first.unwrap_or(0.), first.unwrap_or(0.)), |(l, h), v| {
                            (l.min(v), h.max(v))
                        });
                    let sample = p.sample(&exports, [x, y], true);
                    let lane = mask[(x / 16) as usize] >> (x % 16) & 1 == 1;
                    assert_eq!(sample.is_some(), lane, "{i}: {x},{y}");
                    if polygon.len() >= 3 && min.abs().min(max.abs()) < 1e-5 {
                        continue;
                    }
                    let inside = polygon.len() >= 3 && (min > 0. || max < 0.);
                    assert_eq!(sample.is_some(), inside, "{i}: {x},{y} {min} {max}");
                    let Some(sample) = sample else {
                        removed += 1;
                        continue;
                    };
                    covered += 1;
                    assert!(bounds[0] <= x && x < bounds[2] && bounds[1] <= y && y < bounds[3]);
                    let get = |a| f64::from(f32::from_bits(sample.interpolate(a).unwrap()));
                    let inverse = get(0x7c);
                    assert!(inverse > 0. && (0.0..=1.).contains(&get(0x78)));
                    // Attribute 0x80 is x + 2y - z in clip space. Dividing by W
                    // gives the same sum of the window coordinates.
                    let ndc = [(center[0] - 16.) / 16., (16. - center[1]) / 16.];
                    let expected = ndc[0] + 2. * ndc[1] - get(0x78);
                    let error = (get(0x80) - expected).abs();
                    assert!(error < 1e-3 * inverse.max(1.), "{i}: {error}");
                }
            }
        }
        assert!(covered > 10_000 && removed > 10_000 && behind > 300);
    }

    #[test]
    fn conservative_triangles_draw_every_pixel_they_touch() {
        // Clips the triangle to the closed square: anything left is a touch.
        let touches = |t: [[f64; 2]; 3], [x, y]: [u32; 2]| {
            let mut poly = t.to_vec();
            let [x, y] = [x, y].map(f64::from);
            for (axis, sign, limit) in
                [(0, 1., x), (0, -1., -x - 1.), (1, 1., y), (1, -1., -y - 1.)]
            {
                let mut next = vec![];
                for (i, &a) in poly.iter().enumerate() {
                    let b = poly[(i + 1) % poly.len()];
                    let [da, db] = [a, b].map(|p| sign * p[axis] - limit);
                    if da >= 0. {
                        next.push(a);
                    }
                    if (da > 0. && db < 0.) || (da < 0. && db > 0.) {
                        let f = da / (da - db);
                        next.push([a[0] + f * (b[0] - a[0]), a[1] + f * (b[1] - a[1])]);
                    }
                }
                poly = next;
            }
            !poly.is_empty()
        };
        let viewport = [16., 16., 1., 16., 16., 0.];
        let mut seed = 7u32;
        let mut random = |n: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) % n
        };
        let [mut extra, mut drawn, mut sharp] = [0; 3];
        for round in 0..400 {
            // Quarter pixels are exact, so touching corners are decided too.
            let size = if round % 2 == 0 { 128 } else { 12 };
            let t = [(); 3].map(|_| {
                [(); 2].map(|_| f64::from(random(size) + 40 * (128 / size - 1) / 10) / 4.)
            });
            let [a, b, c] = t;
            if edge(a, b, c) == 0. {
                continue;
            }
            let v = t.map(|[x, y]| corner([(x / 16. - 1.) as f32, (y / 16. - 1.) as f32, 0.5, 1.]));
            let plain = Projection::new(&v, viewport).unwrap();
            let wide = Projection::new(&v, viewport)
                .unwrap()
                .conservative(&v, viewport, UNIT)
                .unwrap();
            let [x0, y0, x1, y1] = wide.bounds([0, 0, 32, 32]);
            for y in 0..32 {
                let mut row = [[0.; LANES]; 3];
                let mask = [0, 16].map(|x| wide.sample_row(x, y, &mut row));
                for x in 0..32 {
                    let expected = touches(t, [x, y]);
                    assert_eq!(
                        wide.sample(&v, [x, y], true).is_some(),
                        expected,
                        "{t:?} {x},{y}"
                    );
                    assert_eq!(mask[x as usize / 16] >> (x % 16) & 1 != 0, expected);
                    let listed = (x0..x1).contains(&x) && (y0..y1).contains(&y);
                    assert!(listed || !expected);
                    let center = plain.sample(&v, [x, y], true).is_some();
                    assert!(expected || !center);
                    drawn += usize::from(expected);
                    extra += usize::from(expected && !center);
                    sharp += usize::from(
                        !expected
                            && (0..3).all(|i| {
                                let p = [f64::from(x) + 0.5, f64::from(y) + 0.5];
                                wide.inside(i, side(wide.edges[i], p) / wide.divisor[i], true)
                            }),
                    );
                }
            }
        }
        assert!(
            drawn > 10_000 && extra > 5_000 && sharp > 50,
            "{drawn} {extra} {sharp}"
        );
    }

    #[test]
    fn conservative_depths_are_extrapolated_then_limited() {
        let viewport = [4., 4., 1., 4., 4., 0.];
        // Depth rises from 0 at x = 1.75 to 1 at x = 5.75, y does not matter.
        let v = [[1.75, 0., 0.], [5.75, 0., 1.], [1.75, 8., 0.]]
            .map(|[x, y, z]: [f32; 3]| corner([x / 4. - 1., y / 4. - 1., z, 1.]));
        let wide = Projection::new(&v, viewport)
            .unwrap()
            .conservative(&v, viewport, UNIT)
            .unwrap();
        for (x, z, stored) in [(1, -0.0625, 0.), (2, 0.1875, 0.1875), (5, 0.9375, 0.9375)] {
            let bits = wide
                .sample(&v, [x, 0], true)
                .unwrap()
                .interpolate(0x78)
                .unwrap();
            assert_eq!(f32::from_bits(bits), z);
            assert_eq!(f32::from_bits(wide.stored_depth(bits)), stored);
        }
        assert!(wide.sample(&v, [0, 0], true).is_none());
        // 1/W falls to zero just past a corner that is very far away.
        let far = [[0., 0., 1.], [0.5, 0., 1e6], [0., 0.5, 1.]]
            .map(|[x, y, w]: [f32; 3]| corner([x * w, y * w, 0., w]));
        let far = (Projection::new(&far, viewport).unwrap(), far);
        assert_eq!(
            far.0.conservative(&far.1, viewport, UNIT).err(),
            Some("conservative-extrapolated-w")
        );
        // Experimentally the planes go on beyond the viewer.
        TRIAL.set(true);
        let wide = Projection::new(&far.1, viewport)
            .unwrap()
            .conservative(&far.1, viewport, UNIT);
        TRIAL.set(false);
        assert!(wide.unwrap().sample(&far.1, [4, 4], true).is_some());
    }

    /// What is left of a polygon where `distance` is not negative.
    fn cut<const N: usize>(
        poly: &[[f64; N]],
        distance: impl Fn(&[f64; N]) -> f64,
    ) -> Vec<[f64; N]> {
        let mut next = vec![];
        for (i, a) in poly.iter().enumerate() {
            let b = &poly[(i + 1) % poly.len()];
            let [da, db] = [distance(a), distance(b)];
            if da >= 0. {
                next.push(*a);
            }
            if (da > 0. && db < 0.) || (da < 0. && db > 0.) {
                let f = da / (da - db);
                next.push(std::array::from_fn(|i| a[i] + f * (b[i] - a[i])));
            }
        }
        next
    }
    #[test]
    fn conservative_triangles_behind_the_viewer_are_cut_first() {
        let viewport = [16., 16., 1., 16., 16., 0.];
        let mut seed = 11u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            f64::from(seed >> 16) / 65536. * 2. - 1.
        };
        let [mut drawn, mut extra, mut empty, mut rounds] = [0; 4];
        while rounds < 400 {
            let t = [(); 3].map(|_| [1.5 * random(), 1.5 * random(), random(), random()]);
            let behind = t.iter().filter(|v| v[3] <= 0.).count();
            if !(1..=2).contains(&behind) {
                continue;
            }
            let t = t.map(|v| v.map(|c| c as f32));
            let v = t.map(corner);
            let Some(plain) = Projection::clipped(&v, viewport, UNIT) else {
                continue;
            };
            let wide = Projection::clipped(&v, viewport, UNIT).unwrap();
            let wide = match wide.conservative(&v, viewport, UNIT) {
                Ok(wide) => wide,
                Err(why) => {
                    assert_eq!(why, "conservative-extrapolated-w");
                    continue;
                }
            };
            rounds += 1;
            // The planes of depth 0 and 1 leave only points with W >= Z >= 0.
            let rest = cut(&t.map(|v| v.map(f64::from)), |v| v[2]);
            let rest = cut(&rest, |v| v[3] - v[2]);
            // Both planes meet where W is zero, which is at infinity.
            let rest: Vec<_> = (cut(&rest, |v| v[3] - 1e-7).iter())
                .map(|v| [v[0], v[1]].map(|c| 16. + 16. * c / v[3]))
                .collect();
            empty += usize::from(rest.is_empty());
            let touches = |x: u32, y: u32, margin: f64| {
                let [x, y] = [x, y].map(f64::from);
                let rest = cut(&rest, |p| p[0] - x + margin);
                let rest = cut(&rest, |p| x + 1. + margin - p[0]);
                let rest = cut(&rest, |p| p[1] - y + margin);
                !cut(&rest, |p| y + 1. + margin - p[1]).is_empty()
            };
            let [x0, y0, x1, y1] = wide.bounds([0, 0, 32, 32]);
            for y in 0..32 {
                let mut row = [[0.; LANES]; 3];
                let mask = [0, 16].map(|x| wide.sample_row(x, y, &mut row));
                for x in 0..32 {
                    let found = wide.sample(&v, [x, y], true).is_some();
                    assert_eq!(mask[x as usize / 16] >> (x % 16) & 1 != 0, found);
                    // Rounding decides only what is at the very edge.
                    assert!(!found || touches(x, y, 1e-5), "{t:?} {x},{y}");
                    assert!(found || !touches(x, y, -1e-5), "{t:?} {x},{y}");
                    let listed = (x0..x1).contains(&x) && (y0..y1).contains(&y);
                    assert!(listed || !found);
                    let center = plain.sample(&v, [x, y], true).is_some();
                    assert!(found || !center);
                    drawn += usize::from(found);
                    extra += usize::from(found && !center);
                }
            }
        }
        assert!(
            drawn > 10_000 && extra > 2_000 && empty > 10,
            "{drawn} {extra} {empty}"
        );
    }

    #[test]
    fn neighbours_behind_the_viewer_share_pixels_exactly_once() {
        let v = [
            [-1., -1., 0.2, 1.],
            [1., -0.7, 0.2, 1.],
            [0.9, 1.3, 0.1, -0.4],
            [-1.1, 0.8, 0.3, 0.6],
        ];
        let viewport = [16., 16., 1., 16., 16., 0.];
        let make = |ids: [usize; 3]| ids.map(|i| corner(v[i]));
        let [a, b, whole_a, whole_b] = [[0, 1, 2], [0, 2, 3], [0, 1, 3], [1, 2, 3]].map(make);
        let count = |e: &[Exports; 3], x, y| {
            let p = Projection::clipped(e, viewport, UNIT).unwrap();
            usize::from(p.sample(e, [x, y], true).is_some())
        };
        let mut shared = 0;
        for y in 0..32 {
            for x in 0..32 {
                let one = count(&a, x, y) + count(&b, x, y);
                assert!(one <= 1, "{x},{y}");
                assert!(count(&whole_a, x, y) + count(&whole_b, x, y) <= 1);
                shared += one;
            }
        }
        assert!(shared > 50, "{shared}");
    }

    #[test]
    fn depth_planes_remove_only_what_is_outside() {
        let clip = |z: [[f32; 2]; 3]| {
            depth_clip(&z.map(|[z, w]| corner([0., 0., z, w])), [1., 0.], || {
                Ok(UNIT)
            })
        };
        use DepthClip::*;
        assert_eq!(clip([[0., 1.], [1., 1.], [2., 2.]]), Ok(Whole));
        assert_eq!(clip([[-1., 1.], [-0.1, 1.], [-3., 2.]]), Ok(Nothing));
        assert_eq!(clip([[1.1, 1.], [3., 1.], [2.1, 2.]]), Ok(Nothing));
        assert_eq!(clip([[0.5, -1.], [0.5, 0.], [0.5, -2.]]), Ok(Nothing));
        assert_eq!(clip([[-0.1, 1.], [0.5, 1.], [0.5, 1.]]), Ok(Partial));
        assert_eq!(clip([[0.5, 1.], [0.5, 1.], [0.5, -1.]]), Ok(Partial));
        assert_eq!(
            clip([[f32::NAN, 1.], [0.5, 1.], [0.5, 1.]]),
            Err("clip-nonfinite")
        );
        // The range is only needed when a corner is outside.
        let fail = || Err("clip-control-unset");
        let inside = [0., 0.5, 1.].map(|z| corner([0., 0., z, 1.]));
        assert_eq!(depth_clip(&inside, [1., 0.], fail), Ok(Whole));
        let outside = [0., 0.5, 1.5].map(|z| corner([0., 0., z, 1.]));
        assert_eq!(
            depth_clip(&outside, [1., 0.], fail),
            Err("clip-control-unset")
        );
        let line = [0., 1., 2.].map(|x| corner([x, x, 0., 1.]));
        assert_eq!(homogeneous_area(&line), Some(0.));
    }

    #[test]
    fn covered_center_and_flat_inputs_require_real_values() {
        use emulator_shader::exec::Environment;
        let exports = [(0., 0.), (4., 0.), (0., 4.)].map(|(x, y): (f32, f32)| {
            Exports::from([
                (0x70, x.to_bits()),
                (0x74, y.to_bits()),
                (0x7c, 1f32.to_bits()),
                (0x80, x.to_bits()),
                (0x84, 42),
            ])
        });
        let input = FlatLayer {
            log: None,
            missed: None,
            global: None,
            maximum: None,
            store: None,
            prepare: None,
            textures: None,
            primitive: Some(1),
            pixel: [0, 0],
            layer: 2,
            perspective: Perspective::at_pixel(&exports, [1., 1., 1., 0., 0., 0.], [0, 0]),
            read: &|_, _| None,
        };
        assert_eq!(input.interpolation(0x60, true, false), Some(1));
        assert_eq!(input.interpolation(0x64, true, false), Some(2));
        assert_eq!(
            input.interpolation(0x80, false, true),
            Some(0.5f32.to_bits())
        );
        assert_eq!(input.interpolation(0x80, true, false), None);
        assert_eq!(input.interpolation(0x84, true, false), Some(42));
        assert_eq!(input.interpolation(0x88, true, false), None);
        assert_eq!(input.interpolation(0x88, false, true), None);
    }
    #[test]
    fn shared_diagonal_has_one_owner_in_both_windings() {
        let vertex = |x: f32, y: f32| {
            Exports::from([
                (0x70, x.to_bits()),
                (0x74, y.to_bits()),
                (0x7c, 1f32.to_bits()),
            ])
        };
        let vp = [1., 1., 1., 0., 0., 0.];
        let mut a = [vertex(0., 0.), vertex(4., 0.), vertex(0., 4.)];
        let mut b = [vertex(4., 4.), vertex(0., 4.), vertex(4., 0.)];
        for _ in 0..2 {
            let first = Projection::new(&a, vp).unwrap();
            let second = Projection::new(&b, vp).unwrap();
            for y in 0..5 {
                for x in 0..5 {
                    assert_eq!(first.sample(&a, [x, y], true).is_some(), x + y < 3);
                    assert_eq!(
                        second.sample(&b, [x, y], true).is_some(),
                        x < 4 && y < 4 && x + y >= 3
                    );
                }
            }
            a.swap(1, 2);
            b.swap(1, 2);
        }
        assert!(Projection::new(&a, [0.; 6]).is_none());
    }

    use crate::methods::{ExecutionLimits, MethodState};
    use emulator_memory::{AddressSpace, Permissions};

    #[test]
    fn vertex_positions_can_come_from_global_memory() {
        const PT: u64 = 7 << 16;
        let store = 0xeff0_7f80_0007_ff00u64;
        let float = |d: u64| 0x5cb8_0000_0007_0a00u64 | (d << 20) | d;
        // Bytes at 4 GiB + ID hold X; those eight further on hold Y.
        let load = |at: u64, d: u64| (0xeed0 << 48) | (1 << 45) | (at << 20) | PT | (4 << 8) | d;
        let code: Vec<u8> = [
            0,
            0xefd8_7f80_0007_ff00 | (0x2f8 << 20) | (1 << 47) | 3, // instance, vertex
            (0x010 << 52) | (1 << 20) | (0xf << 12) | PT | 5,
            load(0, 2),
            0,
            load(8, 3),
            float(2),
            float(3),
            0,
            store | (0x70 << 20) | (1 << 47) | 2,
            0xe300_0000_0007_000f,
            0,
        ]
        .into_iter()
        .flat_map(u64::to_le_bytes)
        .collect();
        let listing = emulator_shader::maxwell::list(&code);
        let graph = emulator_shader::cfg::build(&listing).unwrap();
        let memory = |address: u64, size: usize| {
            let at = address.checked_sub(1 << 32)?;
            let value = [3, 9, 3, 0, 0, 0, 0, 0, 5, 5, 7].get(at as usize)?;
            let mut bytes = [0; 16];
            bytes[0] = *value;
            (size == 1).then_some(bytes)
        };
        let program = emulator_shader::batch::Program::new(&listing, &graph).unwrap();
        for batch in [None, Some(&program)] {
            let mut exports: [Exports; 3] = Default::default();
            let mut run = |global: Option<&dyn Fn(u64, usize) -> Option<[u8; 16]>>, first| {
                let ids = TriangleIds { first, instance: 0 };
                let read = |_: u8, _: u32| None;
                let result = procedural_vertices(
                    &mut exports,
                    ids,
                    None,
                    None,
                    &listing,
                    &graph,
                    batch,
                    None,
                    None,
                    &read,
                    None,
                    None,
                    global,
                );
                let xy = exports
                    .each_ref()
                    .map(|e| [0x70, 0x74].map(|a| e.get(&a).map_or(-1., |&v| f32::from_bits(v))));
                (result, xy)
            };
            let (result, xy) = run(Some(&memory), 0);
            assert_eq!(result, Ok(0));
            assert_eq!(xy, [[3., 5.], [9., 5.], [3., 7.]]);
            // Unavailable memory stays an explicit refusal.
            assert_eq!(run(None, 0).0, Err("id-probe-blocked"));
            assert_eq!(run(Some(&memory), 9).0, Err("id-probe-blocked"));
        }
    }

    #[test]
    fn a_draw_may_load_many_vertices_but_not_without_end() {
        let fetched = std::cell::Cell::new(0);
        let memory = |address: u64, size: usize, _: crate::fragment_texture::Snapshot| {
            fetched.set(fetched.get() + 1);
            Ok(address.to_le_bytes()[..size].to_vec())
        };
        let loads = GlobalLoads::default();
        let value = |at: u64| loads.get(at, 4, &memory).map(u128::from_le_bytes);
        for at in 0..GLOBAL_LOADS as u64 {
            assert_eq!(value(at), Some(u128::from(at)));
        }
        // What is known stays available without another fetch.
        assert_eq!(value(5), Some(5));
        assert_eq!(value(GLOBAL_LOADS as u64), None);
        assert_eq!(fetched.get(), GLOBAL_LOADS);
    }

    /// Point lists that are not rasterized: capture, reports, refusals, rollback.
    #[test]
    fn stream_output_captures_vertices_atomically() {
        let mut cpu = AddressSpace::default();
        let mut page = vec![0; 4096];
        for (i, v) in [(0, 0x461u32), (52, 0x3200)] {
            page[i..i + 4].copy_from_slice(&v.to_le_bytes());
        }
        let load = |attr: u64, n: u64, reg: u64| {
            0xefd8_7f80_0007_ff00u64 | (attr << 20) | ((n - 1) << 47) | reg
        };
        let store = |attr: u64, n: u64, reg: u64| {
            0xeff0_7f80_0007_ff00u64 | (attr << 20) | ((n - 1) << 47) | reg
        };
        // Swap the two halves of the input so a plain copy cannot pass.
        let code = [
            0,
            load(0x80, 2, 0),
            load(0x90, 1, 2),
            load(0x2fc, 1, 3), // vertex ID
            0,
            store(0x80, 2, 0),
            store(0x90, 1, 2),
            store(0x94, 1, 3),
            0,
            0xe300_0000_0007_000f,
            0,
            0,
        ];
        for (dst, w) in page[80..].chunks_exact_mut(8).zip(code) {
            dst.copy_from_slice(&w.to_le_bytes());
        }
        // 24 vertices of 12 bytes: RG32 float, then RGBA8 UINT.
        const COUNT: u32 = 20;
        for i in 0..24usize {
            let at = 0x400 + 12 * i;
            page[at..at + 4].copy_from_slice(&(i as f32).to_le_bytes());
            page[at + 4..at + 8].copy_from_slice(&(-(i as f32)).to_le_bytes());
            page[at + 8] = 200 + i as u8;
        }
        page[0x800..].fill(0xee);
        cpu.map(0x1000, page, Permissions::READ_WRITE).unwrap();
        let mut space = GpuAddressSpace::new(8192).unwrap();
        let pin = cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap();
        space.map(GpuVa(0x1000), pin).unwrap();
        let regs = [
            (0u32, crate::MAXWELL_B),
            (0x1438, 0),
            (0x1608, 0),
            (0x160c, 0x1000),
            (0x2040, 0x11),
            (0x2044, 0),
            (0x204c, 4),
            (0x164c, 0x1000),
            (0x1160, 4 << 21 | 7 << 27),
            (0x1164, 10 << 21 | 4 << 27 | 8 << 7),
            (0x1c00, 4096 | 12),
            (0x1c04, 0),
            (0x1c08, 0x1400),
            (0x1f00, 0),
            (0x1f04, 0x1400 + 24 * 12 - 1),
            // Buffer 0: both floats and a skipped word. Buffer 1: the rest.
            (0x380, 1),
            (0x384, 0),
            (0x388, 0x1800),
            (0x38c, 0x200),
            (0x390, 0),
            (0x700, 0),
            (0x704, 3),
            (0x708, 12),
            (0x2800, 0x00ff_2120),
            (0x3a0, 1),
            (0x3a4, 0),
            (0x3a8, 0x1c00),
            (0x3ac, 0x200),
            (0x3b0, 8),
            (0x710, 0),
            (0x714, 2),
            (0x718, 8),
            (0x2880, 0x2524),
            (0x37c, 0),
            (0x744, 1),
            (0x1618, 0),
            (0xd74, 2),
            (0xd78, COUNT),
            (0x1614, 0),
            (0x744, 0),
            (0x1b00, 0),
            (0x1b04, 0x1f00),
            (0x1b08, 0),
            (0x1b0c, 0x1d00_5002),
            (0x1b04, 0x1f04),
            (0x1b0c, 0x1d00_5022),
            (0x37c, 1),
        ];
        let write = |offset: u32, data| crate::MethodWrite {
            subchannel: 0,
            method_word: (offset / 4) as u16,
            data,
        };
        let writes: Vec<_> = regs.iter().map(|&(o, data)| write(o, data)).collect();
        let at = |offset: u32| regs.iter().position(|r| r.0 == offset).unwrap();
        let state = MethodState::default();
        let prepare = |w: &[_]| state.prepare(&space, w, ExecutionLimits::default());
        let snapshot = |cpu: &AddressSpace| -> Vec<u32> {
            (0..1024)
                .map(|i| cpu.read_u32(0x1000 + 4 * i).unwrap())
                .collect()
        };
        let original = snapshot(&cpu);
        // The ordinary mode still refuses these registers.
        assert!(prepare(&writes).is_err());
        experimental_layered(|| {
            let refused = |w: &[crate::MethodWrite], why: &str| {
                assert!(prepare(w).is_err(), "{why}");
                assert!(snapshot(&cpu) == original, "{why}");
            };
            let with = |offset: u32, data| {
                let mut w = writes.clone();
                w[at(offset)].data = data;
                w
            };
            for (offset, data, why) in [
                (0x38c, 12 * COUNT - 1, "overflow"),
                (0x1f04, 0x1400 + 12 * 21, "vertex bounds"),
                (0x388, 0x1400, "overwrites its vertices"),
                (0x388, 0x1c00, "buffers overlap"),
                (0x388, 0x4000, "unmapped output"),
                (0x37c, 1, "rasterized points"),
                (0x744, 0, "disabled"),
                (0x2880, 0x2629, "output the shader does not write"),
                (0x700, 1, "other stream"),
                (0x164c, 0, "unsupported vertex ID"),
                (0x1618, 4, "rasterized triangles"),
                (0xd78, 0, "empty draw"),
                (0x1614, 1, "bad END"),
                (0x1b0c, 0x1d00_5042, "report of an unused buffer"),
                (0x1b0c, 0x1d00_5082, "report of a missing buffer"),
                (0x2040, 0x10, "vertex stage off"),
            ] {
                refused(&with(offset, data), why);
            }
            let mut unclosed = writes.clone();
            unclosed.remove(at(0x1614));
            refused(&unclosed, "BEGIN without END");
            for (offset, data) in [(0x1618, 4), (0x1618, 0), (0x19d0, 1), (0x1214, 0x4003_0000)] {
                let mut nested = writes.clone();
                nested.insert(at(0xd78), write(offset, data));
                refused(&nested, "action inside BEGIN");
            }
            // A failure after the capture undoes all of it.
            let mut late = writes.clone();
            late.push(write(0x1b0c, 3));
            refused(&late, "late failure");
            // Dropping prepared work changes nothing.
            drop(prepare(&writes).unwrap());
            assert!(snapshot(&cpu) == original);

            let work = prepare(&writes).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.stats().draw_launches, 1);
            assert!(snapshot(&cpu) == original);
            work.commit();
            // More than one batch of lanes, and a remainder.
            assert_ne!(COUNT as usize % LANES, 0);
            let mut expected = original.clone();
            for i in 0..COUNT as usize {
                let id = i + 2;
                let first = 0x800 / 4 + 3 * i;
                expected[first] = (id as f32).to_bits();
                expected[first + 1] = (-(id as f32)).to_bits();
                let second = 0xc08 / 4 + 2 * i;
                expected[second] = 200 + id as u32;
                expected[second + 1] = id as u32;
            }
            expected[0xf00 / 4] = 12 * COUNT;
            expected[0xf04 / 4] = 8 + 8 * COUNT;
            assert!(snapshot(&cpu) == expected);

            // Once more with nothing changed, and then with another vertex.
            let known = || layered_stats().get("captured-known").copied().unwrap_or(0);
            for (byte, knows) in [(204, true), (99, false), (99, true), (204, true)] {
                for (i, v) in original.iter().enumerate() {
                    cpu.write_u32(0x1000 + 4 * i as u64, *v).unwrap();
                }
                cpu.write_u32(0x1400 + 12 * 4 + 8, byte).unwrap();
                expected[(0x400 + 12 * 4 + 8) / 4] = byte;
                expected[0xc08 / 4 + 2 * 2] = byte;
                let before = known();
                prepare(&writes).unwrap().commit();
                assert!(snapshot(&cpu) == expected, "{byte} {knows}");
                assert_eq!(known() > before, knows, "{byte}");
            }

            // Two draws in one batch append, and a later draw may read what
            // an earlier one captured.
            for (i, v) in original.iter().enumerate() {
                cpu.write_u32(0x1000 + 4 * i as u64, *v).unwrap();
            }
            let mut twice = with(0xd78, 3);
            let end = at(0x1614) + 1;
            let again = [
                (0x1618, 0),
                (0xd74, 5),
                (0xd78, 1),
                (0x1614, 0),
                (0x1c08, 0x1800),
                (0x1f04, 0x1800 + 48 - 1),
                (0x388, 0x1a00),
                (0x390, 0),
                (0x1618, 0),
                (0xd74, 1),
                (0xd78, 1),
                (0x1614, 0),
            ];
            twice.splice(end..end, again.map(|(o, d)| write(o, d)));
            let work = prepare(&twice).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.stats().draw_launches, 3);
            work.commit();
            let float = |a: u64| f32::from_bits(cpu.read_u32(a).unwrap());
            assert_eq!(
                [0x1800, 0x180c, 0x1818, 0x1824].map(float),
                [2., 3., 4., 5.]
            );
            assert_eq!([0x1a00, 0x1a04].map(float), [3., -3.]);
            assert_eq!(cpu.read_u32(0x1808).unwrap(), 0xeeee_eeee);
            assert_eq!(cpu.read_u32(0x1f00).unwrap(), 12);
            assert_eq!(cpu.read_u32(0x1f04).unwrap(), 8 + 8 * 5);
        });
    }

    /// The guest's own textured scenes, forced onto the layered path. Their
    /// draws are also compared there if a device is present.
    /// The repository's textured quad, moved to an indexed layered draw.
    #[test]
    fn textured_scenes_draw_the_same_on_a_device() {
        struct Scene {
            name: &'static str,
            linear: bool,
            perspective: bool,
            blend: Option<[u32; 7]>,
            format: u32,
            scissor: Option<[u32; 2]>,
            /// Filter word and bias of a texture with several levels, whose
            /// level follows from neighbouring pixels.
            mips: Option<(u32, f32)>,
            /// Slot, format and blending of a target for four other values.
            second: Option<(u16, u32, Option<[u32; 7]>)>,
            indices: [u8; 6],
        }
        let plain = Scene {
            name: "nearest",
            linear: false,
            perspective: false,
            blend: None,
            format: crate::RGBA8_UNORM,
            scissor: None,
            mips: None,
            second: None,
            indices: [0, 1, 2, 3, 4, 5],
        };
        let over = Some([0, 0x8006, 0x4302, 0x4303, 0x8006, 0x4302, 0x4303]);
        let scenes = [
            Scene { ..plain },
            Scene {
                name: "linear",
                linear: true,
                ..plain
            },
            Scene {
                name: "bgra",
                linear: true,
                format: crate::BGRA8_UNORM,
                ..plain
            },
            Scene {
                name: "perspective",
                linear: true,
                perspective: true,
                ..plain
            },
            Scene {
                name: "blend",
                linear: true,
                perspective: true,
                blend: over,
                ..plain
            },
            Scene {
                name: "separate-blend",
                blend: Some([1, 0x8006, 2, 0x4303, 0x8006, 1, 2]),
                ..plain
            },
            Scene {
                name: "partial",
                linear: true,
                blend: over,
                scissor: Some([(13 << 16) | 3, (7 << 16) | 2]),
                ..plain
            },
            Scene {
                name: "nearest-level",
                mips: Some((0xa2, 0.)),
                ..plain
            },
            Scene {
                name: "between-levels",
                mips: Some((0xe2, 0.)),
                ..plain
            },
            Scene {
                name: "biased-levels",
                mips: Some((0xe2, -1.3)),
                blend: over,
                ..plain
            },
            Scene {
                name: "perspective-levels",
                perspective: true,
                mips: Some((0xe2, 0.4)),
                scissor: Some([(13 << 16) | 3, (7 << 16) | 1]),
                ..plain
            },
            Scene {
                name: "second-same-format",
                second: Some((1, crate::RGBA8_UNORM, None)),
                ..plain
            },
            Scene {
                name: "second-half",
                linear: true,
                perspective: true,
                scissor: Some([(13 << 16) | 3, (7 << 16) | 1]),
                second: Some((1, crate::R16_FLOAT, None)),
                ..plain
            },
            Scene {
                name: "second-slot-two",
                blend: over,
                second: Some((2, crate::RGB11_FLOAT, None)),
                ..plain
            },
            Scene {
                name: "second-adds",
                second: Some((
                    1,
                    crate::RGB11_FLOAT,
                    Some([1, 0x8006, 0x4001, 0x4001, 0x8006, 0x4001, 0x4001]),
                )),
                ..plain
            },
            Scene {
                name: "both-blend",
                linear: true,
                blend: over,
                second: Some((
                    1,
                    crate::RGB11_FLOAT,
                    Some([1, 0x8006, 0x4001, 0x4001, 0x8006, 0x4001, 0x4001]),
                )),
                ..plain
            },
            Scene {
                name: "second-integer",
                second: Some((1, crate::R8_UINT, None)),
                ..plain
            },
            Scene {
                name: "integer-once",
                second: Some((1, crate::R8_UINT, None)),
                indices: [0, 1, 2, 0, 0, 0],
                ..plain
            },
            Scene {
                name: "integer-again",
                second: Some((1, crate::R8_UINT, None)),
                indices: [0, 1, 2, 0, 1, 2],
                ..plain
            },
            Scene {
                name: "second-once",
                second: Some((1, crate::RGBA8_UNORM, None)),
                indices: [0, 1, 2, 0, 0, 0],
                ..plain
            },
            Scene {
                name: "second-again",
                second: Some((1, crate::RGBA8_UNORM, None)),
                indices: [0, 1, 2, 0, 1, 2],
                ..plain
            },
        ];
        let mut finished = BTreeMap::new();
        let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/gpu/");
        let commands = std::fs::read(format!("{folder}texture-rgba-commands.bin")).unwrap();
        let original = std::fs::read(format!("{folder}texture-rgba-page.bin")).unwrap();
        for scene in scenes {
            let name = scene.name;
            let mut page = original.clone();
            // The commands come from their own file; this space holds the
            // texture handle bank.
            page[..0x400].fill(0);
            page[0x700] = 0x92;
            page[0x704..0x708]
                .copy_from_slice(&(if scene.linear { 0x62u32 } else { 0x51 }).to_le_bytes());
            let coordinate = |register: u64, at: u64| 0xe003_ff80_0ff7_ff00 | (at << 28) | register;
            for (at, word) in [
                (88, coordinate(4, 0x80)),
                (96, coordinate(5, 0x84)),
                // TEXS.LZ into R0..R3 with the handle at the bank's start.
                (
                    104,
                    (0xd8 << 56)
                        | (1 << 53)
                        | (4 << 50)
                        | (2 << 28)
                        | (5 << 20)
                        | (7 << 16)
                        | (4 << 8),
                ),
                // R3 *= 0.75, so that blending has something to do.
                (
                    120,
                    (0x1e << 56) | (0x3f40_0000 << 20) | (7 << 16) | (3 << 8) | 3,
                ),
                (128, 0xe300_0000_0007_000fu64),
            ] {
                page[0xb00 + at..0xb08 + at].copy_from_slice(&word.to_le_bytes());
            }
            if let Some((filter, bias)) = scene.mips {
                let mut put = |at: usize, word: u32| {
                    page[at..at + 4].copy_from_slice(&word.to_le_bytes());
                };
                put(0x704, filter);
                put(0x708, 0xf00 << 12);
                // 32x32 texels in blocks of one GOB, and all smaller levels.
                for (i, word) in [0x2000, 3 << 21 | 1, 5 << 28, 1 << 23 | 31, 1 << 31 | 31]
                    .into_iter()
                    .enumerate()
                {
                    put(0x604 + 4 * i, word);
                }
                put(0x61c, 5 << 4);
                let sample = 0xc038 << 48 | 2 << 55 | 15 << 31 | 2 << 28 | 6 << 20;
                for (at, word) in [
                    (
                        104,
                        0x010 << 52 | u64::from(bias.to_bits()) << 20 | 0xf << 12 | 7 << 16 | 6,
                    ),
                    (120, sample | 7 << 16 | 4 << 8),
                ] {
                    page[0xb00 + at..0xb08 + at].copy_from_slice(&u64::to_le_bytes(word));
                }
                page.resize(0x4000, 0);
                let mut at = 0x2000;
                for level in 0..6u8 {
                    let side = 32usize >> level;
                    let size = (side * 4).div_ceil(64) * 64 * side.next_multiple_of(8);
                    for (i, texel) in page[at..at + size].chunks_exact_mut(4).enumerate() {
                        let noise = (i as u32).wrapping_mul(0x9e37_79b9) >> 27;
                        texel.copy_from_slice(&[level * 45, 200 - level * 30, noise as u8, 230]);
                    }
                    at += size;
                }
            }
            if scene.second.is_some() {
                // Everything of the second target comes from R4 to R7.
                let slot = scene.second.map_or(0, |s| s.0);
                let lanes = 0xfu32 | 0xf << (4 * slot);
                page[0xb00 + 72..0xb00 + 76].copy_from_slice(&lanes.to_le_bytes());
                page.resize(0x4000, 0);
                for (i, texel) in page[0x2000..0x2800].chunks_exact_mut(4).enumerate() {
                    // Small finite numbers in every format.
                    texel.copy_from_slice(&[i as u8, 0x31, (i / 3) as u8, 0x31]);
                }
            }
            if scene.perspective {
                for (vertex, w) in [1f32, 2., 1., 1., 2., 3.].into_iter().enumerate() {
                    let at = 0xd00 + vertex * 32;
                    for lane in [at, at + 4] {
                        let old = f32::from_le_bytes(page[lane..lane + 4].try_into().unwrap());
                        page[lane..lane + 4].copy_from_slice(&(old * w).to_le_bytes());
                    }
                    page[at + 12..at + 16].copy_from_slice(&w.to_le_bytes());
                }
            }
            for (at, index) in scene.indices.into_iter().enumerate() {
                page[0xf00 + at] = index;
            }
            let write = |offset: u32, data: u32| crate::MethodWrite {
                subchannel: 0,
                method_word: (offset / 4) as u16,
                data,
            };
            let mut writes: Vec<_> = commands
                .chunks_exact(8)
                .map(|pair| {
                    let word = |at: usize| u32::from_le_bytes(pair[at..at + 4].try_into().unwrap());
                    write((word(0) & 0x1fff) * 4, word(4))
                })
                .take_while(|w| w.method_word != 0x1214 / 4)
                .collect();
            for w in &mut writes {
                match (w.method_word * 4, scene.scissor) {
                    (0x810, _) => w.data = scene.format,
                    (0xe04, Some([x, _])) => w.data = x,
                    (0xe08, Some([_, y])) => w.data = y,
                    _ => {}
                }
            }
            writes.extend(
                [
                    (0x15cc, 0x10000),
                    (0x1438, 0),
                    (0x1434, 0),
                    // Fragment bank 2 holds the handle.
                    (0x1234, 0),
                    (0x2608, 2),
                    (0x2380, 256),
                    (0x2384, 1),
                    (0x2388, 0),
                    (0x2490, 0x21),
                    (0x17c8, 1),
                    (0x17cc, 0xf00),
                    (0x17d0, 1),
                    (0x17d4, 0xf05),
                ]
                .map(|(offset, data)| write(offset, data)),
            );
            if let Some(blend) = scene.blend {
                writes.push(write(0x12e4, 1));
                writes.push(write(0x1360, 1));
                writes.extend((0..7).map(|i| write(0x1e00 + 4 * i, blend[i as usize])));
            }
            if let Some((slot, format, blend)) = scene.second {
                let at = |offset: u32| offset + 0x40 * u32::from(slot);
                for offset in (0x800..=0x820).step_by(4) {
                    let same = |w: &&crate::MethodWrite| u32::from(w.method_word) * 4 == offset;
                    let first = writes.iter().rev().find(same).map_or(0, |w| w.data);
                    let data = match offset {
                        0x804 => 0x2000,
                        0x810 => format,
                        _ => first,
                    };
                    writes.push(write(at(offset), data));
                    // The slots between them are empty.
                    for between in 1..u32::from(slot) {
                        writes.push(write(offset + 0x40 * between, 0));
                    }
                }
                let slot = u32::from(slot);
                writes.push(write(
                    0x121c,
                    1 + slot | (0..=slot).map(|i| i << (4 + 3 * i)).sum::<u32>(),
                ));
                writes.push(write(
                    0x1a00 + 4 * slot,
                    if format == crate::R16_FLOAT {
                        1
                    } else {
                        0x1111
                    },
                ));
                writes.push(write(0x12e4, 1));
                writes.push(write(0x1360 + 4 * slot, blend.is_some().into()));
                let words = blend.unwrap_or_default();
                writes.extend((0..7).map(|i| write(0x1e00 + 32 * slot + 4 * i, words[i as usize])));
            }
            writes.push(write(0x17ec, 0x4006_0000));
            let size = page.len();
            let mut cpu = AddressSpace::default();
            cpu.map(0x1000, page, Permissions::READ_WRITE).unwrap();
            let mut space = GpuAddressSpace::new(2 * size).unwrap();
            space
                .map(
                    GpuVa(1 << 32),
                    cpu.pin(0x1000, size, Permissions::READ_WRITE).unwrap(),
                )
                .unwrap();
            experimental_layered(|| {
                let state = MethodState::default();
                let work = state
                    .prepare(&space, &writes, ExecutionLimits::default())
                    .unwrap_or_else(|e| panic!("{name}: {e:?} {:?}", layered_stats()));
                work.commit();
                let mut target = vec![0; 512];
                cpu.read(0x1800, &mut target).unwrap();
                let mut colors: Vec<_> = target.chunks_exact(4).collect();
                colors.sort_unstable();
                colors.dedup();
                assert!(colors.len() > 2, "{name}: {} colours", colors.len());
                let stats = layered_stats();
                if scene.second.is_some() {
                    let mut other = vec![0; 0x800];
                    cpu.read(0x3000, &mut other).unwrap();
                    let mut texels: Vec<_> = other[..512].chunks_exact(4).collect();
                    texels.sort_unstable();
                    texels.dedup();
                    assert!(texels.len() > 8, "{name}: {} texels", texels.len());
                    assert!(stats.contains_key("dual-output"), "{name} {stats:?}");
                    finished.insert(name, (target, other));
                    // Two targets in one place have no defined result.
                    let slot = scene.second.map_or(0, |s| u32::from(s.0));
                    let find = |offset: u32| {
                        let same = |w: &crate::MethodWrite| u32::from(w.method_word) * 4 == offset;
                        writes.iter().rposition(same).unwrap()
                    };
                    let mut alias = writes.clone();
                    alias[find(0x804 + 0x40 * slot)].data = alias[find(0x804)].data;
                    let before = cpu.read_u32(0x1800).unwrap();
                    let state = MethodState::default();
                    let work = state.prepare(&space, &alias, ExecutionLimits::default());
                    assert!(work.is_err(), "{name}");
                    drop(work);
                    // Adding to what the other target gets may end it before.
                    let after = layered_stats();
                    let named = ["target-alias", "blend-nonfinite"].map(|n| after.contains_key(n));
                    assert!(named.contains(&true), "{name} {after:?}");
                    assert_eq!(cpu.read_u32(0x1800).unwrap(), before, "{name}");
                }
                let quads = stats.contains_key("shaded-in-quads");
                // A device that is not checked leaves nothing to shade here.
                let shaded = std::env::var_os("EMU_DRAW_LAZY").is_none();
                assert_eq!(quads, shaded && scene.mips.is_some(), "{name} {stats:?}");
                if std::env::var_os("EMU_DRAW_RUN").is_some() {
                    assert_eq!(stats.get("accelerated-draw"), Some(&1), "{name} {stats:?}");
                    println!("device draw {name}: {stats:?}");
                }
            });
        }
        // Covering the same pixels twice in one draw changes nothing.
        for kind in ["integer", "second"] {
            let [once, again] = ["once", "again"].map(|n| &finished[&*format!("{kind}-{n}")]);
            assert!(once == again, "{kind}");
        }
        assert!(finished["integer-once"] != finished["second-integer"]);
    }
    /// Instances that cover nothing are found ahead of time. That must give the
    /// same as drawing each, which a harmless method in between enforces.
    #[test]
    fn hidden_triangles_have_no_pixels() {
        const SIZE: u32 = 24;
        let mut seed = 9u64;
        let mut random = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 40) as f32 / (1u64 << 24) as f32
        };
        let range = DepthRange {
            visible: [0., 1.],
            culled: [0., 1.],
            clamp: [0., 1.],
        };
        let half = SIZE as f32 / 2.;
        let mut seen = std::collections::BTreeMap::<_, u32>::new();
        for case in 0..6000 {
            let viewport = [
                half,
                if case % 2 == 0 { half } else { -half },
                1.,
                half,
                half,
                0.,
            ];
            let reach = [0.05, 0.12, 0.6][case % 3];
            let center = [random() * 2.4 - 1.2, random() * 2.4 - 1.2];
            let behind = case % 11 == 0;
            let corners: [Exports; 3] = std::array::from_fn(|_| {
                let w = 0.5 + 2. * random();
                let z = if behind { 1.5 * w } else { w * random() };
                let [x, y] = center.map(|c| (c + reach * (random() - 0.5)) * w);
                Exports::from([
                    (0x70, x.to_bits()),
                    (0x74, y.to_bits()),
                    (0x78, z.to_bits()),
                    (0x7c, w.to_bits()),
                ])
            });
            let front = [0x900, 0x901][case / 2 % 2];
            let sight = Sight {
                viewport,
                range: Ok(range),
                cull: (case % 5 < 3).then_some((front, [0x404, 0x405][case / 4 % 2])),
                rect: Some([0, 0, SIZE, SIZE]),
                layer: None,
            };
            let why = sight.hides(&corners);
            *seen.entry(why).or_default() += 1;
            let projection = Projection::new(&corners, viewport).unwrap();
            let pixels = (0..SIZE * SIZE)
                .filter(|p| {
                    projection
                        .sample(&corners, [p % SIZE, p / SIZE], true)
                        .is_some()
                })
                .count();
            // Twice the area on the screen, where Y points down.
            let xy = projection.xy.unwrap();
            let clockwise = edge(xy[0], xy[1], xy[2]) > 0.;
            let turned = sight
                .cull
                .is_some_and(|(front, side)| (clockwise == (front == 0x900)) == (side == 0x404));
            match why {
                Some("depth-clipped") => assert!(behind),
                Some("culled") => assert!(turned && !behind),
                Some("between-pixels") => assert!(pixels == 0 && !turned && !behind),
                Some(other) => panic!("{other}"),
                None => assert!(!turned && !behind),
            }
            // Another layer than that of the draw is looked at as usual.
            let other = Sight {
                layer: Some(1),
                ..sight
            };
            assert_eq!(other.hides(&corners), None);
        }
        // Triangles that reach behind the viewer.
        let (mut off, mut shown) = (0, 0);
        for case in 0..4000 {
            let viewport = [half, [half, -half][case % 2], 1., half, half, 0.];
            let center = [random() * 4. - 2., random() * 4. - 2.];
            let corners: [Exports; 3] = std::array::from_fn(|i| {
                let w = if i == case % 3 { -1. } else { 1. } * (0.1 + random());
                let [x, y] = center.map(|c| c + random() - 0.5);
                Exports::from([
                    (0x70, x.to_bits()),
                    (0x74, y.to_bits()),
                    (0x78, (w - 0.1).to_bits()),
                    (0x7c, w.to_bits()),
                ])
            });
            let sight = Sight {
                viewport,
                range: Ok(range),
                cull: None,
                rect: Some([0, 0, SIZE, SIZE]),
                layer: None,
            };
            let projection = Projection::clipped(&corners, viewport, range).unwrap();
            let mut pixels = (0..SIZE * SIZE).map(|p| [p % SIZE, p / SIZE]);
            let seen = pixels.any(|p| projection.sample(&corners, p, true).is_some());
            match sight.hides(&corners) {
                Some("off-screen") => {
                    assert!(!seen);
                    off += 1;
                }
                Some(other) => panic!("{other}"),
                None => shown += u32::from(seen),
            }
        }
        assert!(off > 1000 && shown > 300, "{off} {shown}");
        assert!(
            seen.len() == 4 && seen.values().all(|&n| n > 300),
            "{seen:?}"
        );
    }
    #[test]
    fn empty_instances_are_skipped_without_a_trace() {
        let ids = 0xefd8_7f80_0007_ff00u64 | (0x2f8 << 20) | (1 << 47);
        let and =
            |mask: u64, src: u64, dst: u64| (1 << 58) | (mask << 20) | (7 << 16) | (src << 8) | dst;
        let both = 0x5c47_0000_0007_0000u64 | (1 << 8) | 4;
        // What vertex and instance share counts only under a mask, `c3[0]`.
        let masked = 0x4c47_0000_0007_0000u64 | (3 << 34) | (4 << 8) | 4;
        let float = |d: u64| 0x5cb8000000070a00u64 | (d << 20) | d;
        let store = 0xeff0_7f80_0007_ff00u64;
        let exit = 0xe30000000007000fu64;
        // X is bit 0 of the vertex, Y what vertex and instance share, and the
        // layer comes from the instance.
        let vertex = [
            0,
            ids,
            both,
            masked,
            0,
            and(1, 1, 2),
            and(0x7c, 4, 3),
            float(2),
            0,
            float(3),
            and(3, 0, 5),
            store | (0x70 << 20) | (1 << 47) | 2,
            0,
            store | (0x64 << 20) | 5,
            exit,
            0,
        ];
        let fragment = [0, 0xe003ff800ff7ff00 | (0x7c << 28), exit, 0];
        let regs = [
            (0, crate::MAXWELL_B),
            (0x800, 0),
            (0x804, 0x1800),
            (0x808, 32),
            (0x80c, 8),
            (0x810, crate::R16_FLOAT),
            (0x814, 0x10200),
            (0x818, 4),
            (0x81c, 0),
            (0x820, 0),
            (0xff4, 4 << 16),
            (0xff8, 2 << 16),
            (0xe00, 0),
            (0xc00, 4 << 16),
            (0xc04, 2 << 16),
            (0x12cc, 0),
            (0x1360, 0),
            (0x1918, 0),
            (0x191c, 0x900),
            (0x1920, 0x405),
            (0x1380, 0),
            (0x13ac, 0),
            (0x192c, 1),
            (0x1a00, 0x1111),
            (0x121c, 1),
            (0x15cc, 0x10000),
            (0x1438, 0),
            (0x1608, 0),
            (0x160c, 0x1000),
            (0x2040, 0x11),
            (0x2044, 0),
            (0x204c, 8),
            (0x2140, 0x51),
            (0x2144, 256),
            (0x214c, 1),
            (0xa00, 8f32.to_bits()),
            (0xa04, 1f32.to_bits()),
            (0xa08, 1f32.to_bits()),
            (0xa0c, 0),
            (0xa10, 0),
            (0xa14, 0),
            (0x1514, 1),
            (0x17c8, 0),
            (0x17cc, 0x1400),
            (0x17d0, 0),
            (0x17d4, 0x14ff),
            (0x17d8, 1),
            (0x2380, 0x100),
            (0x2384, 0),
            (0x2388, 0x1700),
            (0x2410, 0x31),
        ];
        let write = |(o, data): (u32, u32)| crate::MethodWrite {
            subchannel: 0,
            method_word: (o / 4) as u16,
            data,
        };
        let run = |instances: u32, switch: u32, mask: u32, apart: bool| {
            let mut page = vec![0; 4096];
            page[0x700..0x704].copy_from_slice(&mask.to_le_bytes());
            for (i, v) in [(0, 0x461u32), (52, 0x3200), (256, 0x62), (328, 1)] {
                page[i..i + 4].copy_from_slice(&v.to_le_bytes());
            }
            for (start, words) in [(80, &vertex[..]), (336, &fragment)] {
                for (dst, w) in page[start..].chunks_exact_mut(8).zip(words) {
                    dst.copy_from_slice(&w.to_le_bytes());
                }
            }
            // Two triangles, visible where bit 6 or bit 4 of the instance is set.
            for (dst, index) in page[0x400..]
                .chunks_exact_mut(2)
                .zip([0u16, 1, 64, 0, 1, 16])
            {
                dst.copy_from_slice(&index.to_le_bytes());
            }
            let mut cpu = AddressSpace::default();
            cpu.map(0x1000, page, Permissions::READ_WRITE).unwrap();
            let mut space = GpuAddressSpace::new(1 << 20).unwrap();
            let pin = cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap();
            space.map(GpuVa(0x1000), pin).unwrap();
            let mut writes = regs.map(write).to_vec();
            for i in 0..instances {
                let begin = if i == 0 { 4 } else { 0x0400_0004 };
                let first = if i < switch { 0 } else { 3 };
                let all = [(0x1618, begin), (0x17dc, first), (0x17e0, 3), (0x1614, 0)];
                writes.extend(all.map(write));
                if apart {
                    writes.push(write((0x110, 0)));
                }
            }
            experimental_layered(|| {
                let state = MethodState::default();
                let done = state.prepare(&space, &writes, ExecutionLimits::channel());
                let done = done.unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                let draws = done.stats().draw_launches;
                let passed = done.passed_samples();
                done.commit();
                let mut target = vec![0; 0x800];
                cpu.read(0x1800, &mut target).unwrap();
                let stats = layered_stats();
                let count = |name| stats.get(name).copied().unwrap_or(0);
                assert_eq!(count("counted-draw"), instances as usize);
                let skipped = count("empty-instance");
                let empty = skipped + count("degenerate-draw");
                let known = ["empty-known", "empty-changed-constant"].map(count);
                ((draws, passed, target, empty), skipped, known)
            })
        };
        for (instances, switch, mask) in [
            (150, 999, !0),
            (64, 40, !0),
            (100, 40, !0),
            (90, 9, !0),
            (3, 1, !0),
            (260, 130, !0),
            (260, 130, 0),
            (260, 130, 16),
            (260, 130, 64),
        ] {
            let (each, none, _) = run(instances, switch, mask, true);
            let (ahead, skipped, _) = run(instances, switch, mask, false);
            assert!(each == ahead, "{instances} {switch} {mask}");
            // Once more, now that the answers are known, and after what they
            // depend on has changed.
            let (again, same, [known, changed]) = run(instances, switch, mask, false);
            assert!(each == again && same == skipped, "{instances} {switch}");
            // Looking ahead may find nothing to skip and is remembered too.
            assert!(changed == 0 && (known > 0 || skipped == 0), "{changed}");
            let (_, _, [_, changed]) = run(instances, switch, mask ^ 0x100, false);
            assert!(changed > 0 || skipped == 0);
            assert_eq!((none, each.0), (0, instances as usize));
            let visible = |i: &u32| i & mask & if *i < switch { 64 } else { 16 } != 0;
            let visible = (0..instances).filter(visible).count();
            assert_eq!(each.3, instances as usize - visible);
            assert_eq!(each.1 > 0, visible > 0);
            // Two of a row are drawn before looking ahead.
            assert!(
                4 * skipped >= 3 * each.3 || instances == 3,
                "{skipped} of {}",
                each.3
            );
        }
    }
    #[test]
    fn empty_instances_are_remembered_with_the_texels_they_read() {
        let and = |mask: u64, dst: u64| (1 << 58) | (mask << 20) | (7 << 16) | (1 << 8) | dst;
        // X is the texel at bit 0 of the vertex, Y the vertex.
        let code = [
            0,
            0xefd8_7f80_0007_ff00u64 | (0x2f8 << 20) | (1 << 47) | 6,
            0x5c98_0780_0077_0001, // mov r1, r7
            and(1, 4),
            0,
            and(0, 5),
            and(3, 1),
            0x5cb8_0000_0007_0a00u64 | (1 << 20) | 1,
            0,
            (0xdau64 << 56)
                | (5 << 53)
                | (9 << 36)
                | (255 << 28)
                | (255 << 20)
                | (7 << 16)
                | (4 << 8),
            0xeff0_7f80_0007_ff00u64 | (0x70 << 20) | (1 << 47),
            0xe300_0000_0007_000f,
        ];
        let mut page = vec![0; 4096];
        page[..4].copy_from_slice(&0x461u32.to_le_bytes());
        page[52..56].copy_from_slice(&0x3200u32.to_le_bytes());
        for (dst, w) in page[80..].chunks_exact_mut(8).zip(code) {
            dst.copy_from_slice(&w.to_le_bytes());
        }
        let mut cpu = AddressSpace::default();
        cpu.map(0x1000, page, Permissions::READ_WRITE).unwrap();
        let mut space = GpuAddressSpace::new(1 << 20).unwrap();
        let pin = cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap();
        space.map(GpuVa(0x1000), pin).unwrap();
        use crate::fragment_texture::tests::{fixture, levels};
        // Loaded at once, as it is not experimental here.
        let other = std::sync::Arc::new(fixture(0x51, 3, 0).unwrap());
        experimental_layered(|| {
            let decoded = decode_program(&space, 0x1000, &mut vec![]).unwrap();
            let program: Program = Decoded::new(decoded).into();
            let black = std::sync::Arc::new(levels(2));
            let black_again = std::sync::Arc::new(levels(2));
            for (image, empty, tag) in [
                (Some(&black), 7, "empty-unmatched"),
                (Some(&black), 7, "empty-known"),
                // Other memory with the same texels.
                (Some(&black_again), 7, "empty-known"),
                (Some(&other), 0, "empty-changed-texture"),
                (Some(&other), 0, "empty-known"),
                (None, 0, "empty-changed-texture"),
                (Some(&black), 7, "empty-changed-texture"),
            ] {
                let count = || layered_stats().get(tag).copied().unwrap_or(0);
                let before = count();
                let textures = |h, layer: Option<u32>| {
                    assert_eq!((h, layer), (9, None));
                    image.cloned()
                };
                let reads = VertexIds {
                    looks: None,
                    read: &|_, _| None,
                    textures: Some(&textures),
                    prepare: Some(&|_| Some(())),
                    global: None,
                    input: None,
                    vertex: 0,
                    instance: 0,
                };
                let found = empty_instances_again(&program, &[[0, 1, 2]], reads, None, 7);
                assert_eq!((found, count() - before), (empty, 1), "{tag}");
            }
        });
    }
    #[test]
    fn full_layer_writes_are_atomic_and_winding_sensitive() {
        let mut cpu = AddressSpace::default();
        let mut page = vec![0; 4096];
        // Vertex IDs select (0,0), (1,0), (0,2). Clip transform is
        // intentionally oversized to exercise a full target with no edge ties.
        let ids = 0xefd8_7f80_0007_ff00u64 | (0x2f8 << 20) | (1 << 47);
        let and = |mask: u64, dst: u64| (1 << 58) | (mask << 20) | (7 << 16) | (1 << 8) | dst;
        let float = |d: u64| 0x5cb8000000070a00u64 | (d << 20) | d;
        let store = 0xeff0_7f80_0007_ff00u64;
        let exit = 0xe30000000007000fu64;
        let mut put = |i: usize, w: u32| page[i..i + 4].copy_from_slice(&w.to_le_bytes());
        for (i, v) in [(0, 0x461), (52, 0x3200), (256, 0x62), (328, 1)] {
            put(i, v);
        }
        for (start, words) in [
            (
                80,
                &[
                    0,
                    ids,
                    and(1, 2),
                    and(2, 3),
                    0,
                    float(2),
                    float(3),
                    store | (0x70 << 20) | (1 << 47) | 2,
                    0,
                    store | (0x64 << 20),
                    exit,
                    0,
                ][..],
            ),
            (336, &[0, 0xe003ff800ff7ff00 | (0x7c << 28), exit, 0][..]),
        ] {
            for (dst, w) in page[start..].chunks_exact_mut(8).zip(words) {
                dst.copy_from_slice(&w.to_le_bytes());
            }
        }
        cpu.map(0x1000, page, Permissions::READ_WRITE).unwrap();
        let mut space = GpuAddressSpace::new(1 << 20).unwrap();
        space
            .map(
                GpuVa(0x1000),
                cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap(),
            )
            .unwrap();
        // A long index list that keeps naming the same triangle.
        const LIST: u64 = 0x100000;
        const LIST_FIRST: u32 = 0x1_0002;
        const LIST_COUNT: u32 = 5868;
        let mut list = vec![0; 2 * LIST_FIRST as usize];
        list.extend((0..LIST_COUNT).flat_map(|i| ((i % 3) as u16).to_le_bytes()));
        list.resize(list.len().next_multiple_of(4096), 0xff);
        let size = list.len();
        cpu.map(LIST, list, Permissions::READ_WRITE).unwrap();
        space
            .map(GpuVa(LIST), cpu.pin(LIST, size, Permissions::READ).unwrap())
            .unwrap();
        let regs = [
            (0, crate::MAXWELL_B),
            (0x800, 0),
            (0x804, 0x1800),
            (0x808, 32),
            (0x80c, 8),
            (0x810, crate::R16_FLOAT),
            (0x814, 0x10200),
            (0x818, 4),
            (0x81c, 0),
            (0x820, 0),
            (0xff4, 4 << 16),
            (0xff8, 2 << 16),
            (0xe00, 0),
            (0xc00, 4 << 16),
            (0xc04, 2 << 16),
            (0x12cc, 0),
            (0x1360, 0),
            (0x1918, 1),
            (0x191c, 0x900),
            (0x1920, 0x405),
            (0x1380, 0),
            (0x13ac, 0),
            (0x192c, 1),
            (0x1a00, 0x1111),
            (0x121c, 1),
            (0x15cc, 0x10000),
            (0x1438, 1),
            (0x1608, 0),
            (0x160c, 0x1000),
            (0x2040, 0x11),
            (0x2044, 0),
            (0x204c, 4),
            (0x2140, 0x51),
            (0x2144, 256),
            (0x214c, 1),
            (0xa00, 8f32.to_bits()),
            (0xa04, 4f32.to_bits()),
            (0xa08, 1f32.to_bits()),
            (0xa0c, 0),
            (0xa10, 0),
            (0xa14, 0),
            (0x1214, 0x40030000),
        ];
        let mut writes: Vec<_> = regs
            .into_iter()
            .map(|(o, data)| crate::MethodWrite {
                subchannel: 0,
                method_word: (o / 4) as u16,
                data,
            })
            .collect();
        let state = MethodState::default();
        let prepare = |w: &[_]| state.prepare(&space, w, ExecutionLimits::default());
        assert!(prepare(&writes).is_err());
        // Layer 4 of a 4-layer volume: only the trial redirects it to layer 0.
        let mut beyond = writes.clone();
        beyond
            .iter_mut()
            .find(|w| w.method_word * 4 == 0x1438)
            .unwrap()
            .data = 4;
        assert!(prepare(&beyond).is_err());
        experimental_layered(|| {
            prepare(&beyond)
                .unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()))
                .commit();
            assert!(layered_stats()["assumed-layer-zero"] > 0);
            assert_eq!(cpu.read_u32(0x1800).unwrap(), 0x3c003c00);
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
            cpu.write_u32(0x1800, 0).unwrap();
            cpu.write_u32(0x1804, 0).unwrap();
        });
        experimental_layered(|| {
            // The second triple uses IDs 3,4,5, mapping to (1,2),
            // (0,0),(1,0). Both triangles contribute four samples.
            let mut pair = writes.clone();
            for w in &mut pair {
                match w.method_word * 4 {
                    0x1214 => w.data = 0x40060000,
                    0xa00 => w.data = 4f32.to_bits(),
                    0xa04 => w.data = 1f32.to_bits(),
                    _ => {}
                }
            }
            let mut masked = pair.clone();
            masked
                .iter_mut()
                .find(|w| w.method_word * 4 == 0x1a00)
                .unwrap()
                .data = 0;
            masked.insert(
                masked.len() - 1,
                crate::MethodWrite {
                    subchannel: 0,
                    method_word: 0x1514 / 4,
                    data: 1,
                },
            );
            let counted = prepare(&masked).unwrap();
            assert_eq!(counted.passed_samples(), 8);
            assert_eq!(counted.stats().drawn_bytes, 0);
            drop(counted);
            cpu.write_u32(0x1100, 0x62 | (1 << 16)).unwrap();
            assert!(prepare(&masked).is_err());
            // A constant coordinate collides across fragments. Restrict the
            // scissor to one pixel to validate a single transactional write.
            let mut surface = masked.clone();
            for (offset, data) in [(0x1574, 0), (0x1578, 0x1500), (0x157c, 0)] {
                surface.insert(
                    surface.len() - 1,
                    crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    },
                );
            }
            for (i, w) in [0x0f | (4 << 7), 0x1e00, 3 << 21, 0, 5 << 23, 0, 0, 0]
                .into_iter()
                .enumerate()
            {
                cpu.write_u32(0x1500 + i as u64 * 4, w).unwrap();
            }
            let sust = 0xeb20_0000_0000_0000u64 | 8 << 39 | 4 << 33 | 15 << 20 | 7 << 16 | 4 << 8;
            cpu.write_u64(0x1000 + 344, 0x0100_0000_0007_f000 | (0xffff_ffffu64 << 20))
                .unwrap();
            cpu.write_u64(0x1000 + 352, sust).unwrap();
            cpu.write_u64(0x1000 + 360, exit).unwrap();
            assert!(prepare(&surface).is_err());
            let maximum = 0xeb50_0000_0000_0000u64 | 8 << 39 | 4 << 33 | 2 << 24 | 7 << 16 | 4 << 8;
            cpu.write_u64(0x1000 + 352, maximum).unwrap();
            let mut bad = surface.clone();
            let mut invalid = *bad.last().unwrap();
            invalid.data = 0;
            bad.push(invalid);
            assert!(prepare(&bad).is_err());
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), 0);
            let reduced =
                prepare(&surface).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(
                (reduced.passed_samples(), reduced.stats().drawn_bytes),
                (8, 4)
            );
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), 0);
            reduced.commit();
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), u32::MAX);
            cpu.write_u64(0x1000 + 344, 0x0100_0000_0007_f000 | (1 << 20))
                .unwrap();
            prepare(&surface).unwrap().commit();
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), u32::MAX);
            cpu.write_u32(0x1e00, 0).unwrap();
            cpu.write_u64(0x1000 + 344, 0x0100_0000_0007_f000 | (0xffff_ffffu64 << 20))
                .unwrap();
            cpu.write_u64(0x1000 + 352, sust).unwrap();
            for w in &mut surface {
                if matches!(w.method_word * 4, 0xc00 | 0xc04 | 0xff4 | 0xff8) {
                    w.data = 1 << 16;
                }
            }
            let staged =
                prepare(&surface).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(staged.stats().drawn_bytes, 4);
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), 0);
            drop(staged);
            let mut invalid = *surface.last().unwrap();
            invalid.data = 0;
            surface.push(invalid);
            assert!(prepare(&surface).is_err());
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), 0);
            surface.pop();
            prepare(&surface).unwrap().commit();
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), u32::MAX);
            // KILL suppresses later stores. An earlier issued store survives
            // the discard but contributes no passing color/depth sample.
            cpu.write_u32(0x1100, 0x62 | (1 << 15) | (1 << 16)).unwrap();
            cpu.write_u32(0x1e00, 0).unwrap();
            let kill = 0xe330_0000_0007_000f;
            cpu.write_u64(0x1000 + 344, kill).unwrap();
            let before = prepare(&surface).unwrap();
            assert_eq!(
                (before.passed_samples(), before.stats().drawn_bytes),
                (0, 0)
            );
            drop(before);
            cpu.write_u64(0x1000 + 344, 0x0100_0000_0007_f000 | (0xffff_ffffu64 << 20))
                .unwrap();
            cpu.write_u64(0x1000 + 360, kill).unwrap();
            cpu.write_u64(0x1000 + 376, exit).unwrap();
            let after = prepare(&surface).unwrap();
            assert_eq!((after.passed_samples(), after.stats().drawn_bytes), (0, 4));
            after.commit();
            assert_eq!(cpu.read_u32(0x1e00).unwrap(), u32::MAX);
            cpu.write_u64(0x1000 + 376, 0).unwrap();
            cpu.write_u64(0x1000 + 352, exit).unwrap();
            cpu.write_u64(0x1000 + 360, 0).unwrap();
            cpu.write_u32(0x1100, 0x62 | (1 << 15)).unwrap();
            cpu.write_u64(0x1000 + 344, 0xe330_0000_0007_000f).unwrap();
            let discarded = prepare(&masked).unwrap();
            assert_eq!(discarded.passed_samples(), 0);
            assert_eq!(discarded.stats().drawn_bytes, 0);
            drop(discarded);
            cpu.write_u32(0x1100, 0x62).unwrap();
            cpu.write_u64(0x1000 + 344, 0xe003ff800ff7ff00 | (0x7c << 28))
                .unwrap();
            let pair_work = prepare(&pair).unwrap();
            assert_eq!(pair_work.stats().draw_launches, 1);
            assert_eq!(pair_work.stats().drawn_bytes, 16);
            drop(pair_work);
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
            for (offset, valid, invalid) in [
                (0x2f8, 0x0cffffff, 0x0d000000),
                (0x2f8, 0x0fffffff, 0x10000000),
                (0x2fc, 1, 2),
                (0x36c, 0xff1, 2),
                (0x370, 0x31, 0x40),
                (0x204, 31, 32),
                (0x2d0, 0x3fffff, 0x400000),
                (0x2dc, 0x3fff, 0x4000),
                (0x21c, 0x1017, 8),
                (0x2d4, 1, 2),
                (0x37c, 1, 0),
                (0x7a0, 0x3ffffff, 0x4000000),
                (0x7dc, 1, 2),
            ] {
                let mut policy = writes.clone();
                policy.insert(
                    1,
                    crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data: valid,
                    },
                );
                assert!(prepare(&policy).is_ok());
                policy[1].data = invalid;
                assert!(prepare(&policy).is_err());
                assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
            }
            let mut late = writes.clone();
            late.push(crate::MethodWrite {
                subchannel: 0,
                method_word: 0x1214 / 4,
                data: 0,
            });
            assert!(prepare(&late).is_err());
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
            // A decoded program is reused only while its bytes are unchanged.
            assert!(prepare(&writes).is_ok());
            let code = cpu.read_u64(0x1000 + 344).unwrap();
            // All ones except the guard, which must be PT rather than !PT.
            cpu.write_u64(0x1000 + 344, !(1 << 19)).unwrap();
            assert!(prepare(&writes).is_err());
            cpu.write_u64(0x1000 + 344, code).unwrap();
            let work = prepare(&writes).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.stats().drawn_bytes, 16);
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
            work.commit();
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0x3c003c00);
            assert_eq!(cpu.read_u32(0x1800).unwrap(), 0);
            // The same IDs through a 16-bit index buffer give the same bytes.
            {
                let mut page = [[0u8; 512]; 2];
                cpu.read(0x1a00, &mut page[0]).unwrap();
                cpu.write(0x1a00, &[0; 512]).unwrap();
                cpu.write(0x1f00, &[9, 0, 0, 0, 1, 0, 2, 0]).unwrap();
                let mut elements = writes.clone();
                elements.pop();
                for (offset, data) in [
                    (0x17c8, 0),
                    (0x17cc, 0x1f00),
                    (0x17d0, 0),
                    (0x17d4, 0x1f07),
                    (0x17e8, 0x40030001),
                ] {
                    elements.push(crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    });
                }
                // Past the index limit, or after unknown state: refused.
                let mut bad = elements.clone();
                bad.last_mut().unwrap().data += 1;
                assert!(prepare(&bad).is_err());
                let mut unknown = elements.clone();
                unknown.insert(
                    1,
                    crate::MethodWrite {
                        subchannel: 0,
                        method_word: 0x12ec / 4,
                        data: 1,
                    },
                );
                assert!(prepare(&unknown).is_err());
                assert!(layered_stats()["refused-blocks-draw-12ec"] > 0);
                assert!(layered_stats()["refused-dry-run-ok"] > 0);
                // Back-face stencil state is inert while the stencil test is off,
                // but only values that exist are accepted.
                for (offset, good, bad) in [
                    (0x1598, 0x1e00, 0x1e04),
                    (0x159c, 0x8507, 0x8509),
                    (0x15a0, 8, 9),
                    (0x15a4, 0x207, 0x208),
                    (0x13b0, 1f32.to_bits(), f32::NAN.to_bits()),
                    (0x13b4, 2f32.to_bits(), (-1f32).to_bits()),
                ] {
                    unknown[1].method_word = offset / 4;
                    unknown[1].data = bad;
                    assert!(prepare(&unknown).is_err(), "{offset:x}");
                    unknown[1].data = good;
                    assert!(prepare(&unknown).is_ok(), "{offset:x}");
                }
                unknown[1].data = 1;
                // An instanced stream the shader never reads has no effect.
                unknown[1].method_word = 0x18c0 / 4;
                assert!(prepare(&unknown).is_ok());
                assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
                prepare(&elements)
                    .unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()))
                    .commit();
                cpu.read(0x1a00, &mut page[1]).unwrap();
                assert_eq!(page[0], page[1]);
            }
            for (format, mask, expected) in [
                (crate::RGB11_FLOAT, 7, 0x3c0u32),
                (crate::RGBA8_UNORM, 15, 0xff),
                (crate::RGB10A2_UNORM, 15, 0x3ff),
                (crate::BGRA8_UNORM, 15, 0xff0000),
            ] {
                let mut wide = writes.clone();
                let change = |items: &mut Vec<crate::MethodWrite>, offset: u16, value| {
                    items
                        .iter_mut()
                        .find(|w| w.method_word == offset / 4)
                        .unwrap()
                        .data = value;
                };
                change(&mut wide, 0x810, format);
                change(&mut wide, 0x214c, 4);
                cpu.write_u32(0x1000 + 328, 1).unwrap();
                assert!(prepare(&wide).is_err());
                cpu.write_u32(0x1000 + 328, mask).unwrap();
                // Red alone leaves the other channels, unknown bits are refused.
                change(&mut wide, 0x1a00, 2);
                assert!(prepare(&wide).is_err());
                change(&mut wide, 0x1a00, 1);
                assert_eq!(prepare(&wide).unwrap().stats().drawn_bytes, 32);
                assert_eq!(cpu.read_u32(0x1800).unwrap(), 0);
                change(&mut wide, 0x1a00, 0x1111);
                if format == crate::RGB11_FLOAT {
                    let mut dual = wide.clone();
                    change(&mut dual, 0x121c, 0x82);
                    change(&mut dual, 0x1438, 0);
                    change(&mut dual, 0x214c, 5);
                    change(&mut dual, 0x814, 0x20);
                    change(&mut dual, 0x818, 1);
                    for (offset, data) in [
                        (0x840, 0),
                        (0x844, 0x1c00),
                        (0x848, 32),
                        (0x84c, 8),
                        (0x850, crate::R16_FLOAT),
                        (0x854, 0x20),
                        (0x858, 1),
                        (0x85c, 0),
                        (0x860, 0),
                        (0x1364, 0),
                        (0x1a04, 1),
                    ] {
                        dual.insert(
                            dual.len() - 1,
                            crate::MethodWrite {
                                subchannel: 0,
                                method_word: offset / 4,
                                data,
                            },
                        );
                    }
                    // RGB from R0..2, second target red from R4.
                    cpu.write_u32(0x1000 + 328, 0x17).unwrap();
                    cpu.write_u64(
                        0x1000 + 352,
                        0x010000000007f004 | (u64::from(0.5f32.to_bits()) << 20),
                    )
                    .unwrap();
                    cpu.write_u64(0x1000 + 360, exit).unwrap();
                    let batch =
                        prepare(&dual).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                    assert_eq!(batch.stats().drawn_bytes, 48);
                    drop(batch);
                    // Move the second live attachment to slot two. The SPH
                    // still allocates its red component to R4.
                    let mut sparse = dual.clone();
                    for w in &mut sparse {
                        match w.method_word * 4 {
                            0x840..=0x860 => w.method_word += 16,
                            0x1364 | 0x1a04 => w.method_word += 1,
                            0x121c => w.data = 0x883,
                            _ => {}
                        }
                    }
                    sparse.insert(
                        sparse.len() - 1,
                        crate::MethodWrite {
                            subchannel: 0,
                            method_word: 0x850 / 4,
                            data: 0,
                        },
                    );
                    // Its output one goes nowhere, and slot two gets nothing.
                    assert_eq!(prepare(&sparse).unwrap().stats().drawn_bytes, 32);
                    cpu.write_u32(0x1000 + 328, 0x107).unwrap();
                    assert_eq!(prepare(&sparse).unwrap().stats().drawn_bytes, 48);
                    cpu.write_u32(0x1000 + 328, 0x17).unwrap();
                    let mut alias = dual.clone();
                    change(&mut alias, 0x844, 0x1800);
                    assert!(prepare(&alias).is_err());
                    let mut partial = dual.clone();
                    change(&mut partial, 0x1a04, 0);
                    // The mask keeps the second target as it is.
                    assert_eq!(prepare(&partial).unwrap().stats().drawn_bytes, 32);
                    assert_eq!(cpu.read_u32(0x1800).unwrap(), 0);
                    assert_eq!(cpu.read_u32(0x1c00).unwrap(), 0);
                    prepare(&dual).unwrap().commit();
                    assert_eq!(cpu.read_u32(0x1800).unwrap(), 0x3c0);
                    assert_eq!(cpu.read_u32(0x1c00).unwrap(), 0x38003800);
                    // Two launches. Target zero replaces red with 1.0 each
                    // time. Only slot two accumulates 0.5 + 0.5.
                    change(&mut sparse, 0x890, crate::RGB11_FLOAT);
                    change(&mut sparse, 0x1368, 1);
                    change(&mut sparse, 0x1a08, 0x1111);
                    change(&mut sparse, 0x214c, 8);
                    cpu.write_u32(0x1000 + 328, 0x707).unwrap();
                    for offset in (0..32).step_by(4) {
                        cpu.write_u32(0x1c00 + offset, 0).unwrap();
                    }
                    for (offset, data) in [
                        (0x12e4, 1),
                        (0x1e44, 0x8006),
                        (0x1e48, 0x4001),
                        (0x1e4c, 0x4001),
                    ] {
                        sparse.insert(
                            sparse.len() - 1,
                            crate::MethodWrite {
                                subchannel: 0,
                                method_word: offset / 4,
                                data,
                            },
                        );
                    }
                    sparse.push(*sparse.last().unwrap());
                    let batch =
                        prepare(&sparse).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                    assert_eq!(batch.stats().drawn_bytes, 128);
                    assert_eq!(cpu.read_u32(0x1c00).unwrap(), 0);
                    batch.commit();
                    assert_eq!(cpu.read_u32(0x1800).unwrap(), 0x3c0);
                    assert_eq!(cpu.read_u32(0x1c00).unwrap(), 0x3c0);
                    for base in [0x1800, 0x1c00] {
                        for row in [0, 16] {
                            for offset in [0, 4, 8, 12] {
                                cpu.write_u32(base + row + offset, 0).unwrap();
                            }
                        }
                    }
                    cpu.write_u32(0x1000 + 328, mask).unwrap();
                    cpu.write_u64(0x1000 + 352, exit).unwrap();
                    cpu.write_u64(0x1000 + 360, 0).unwrap();
                    let mut blended = wide.clone();
                    change(&mut blended, 0x1360, 1);
                    assert!(prepare(&blended).is_err());
                    for (offset, data) in [
                        (0x12e4, 1),
                        (0x1e04, 0x8006),
                        (0x1e08, 0x4001),
                        (0x1e0c, 0x4001),
                    ] {
                        blended.insert(
                            blended.len() - 1,
                            crate::MethodWrite {
                                subchannel: 0,
                                method_word: offset / 4,
                                data,
                            },
                        );
                    }
                    let launch = *blended.last().unwrap();
                    blended.push(launch);
                    cpu.write_u32(0x1a00, 0).unwrap();
                    let batch =
                        prepare(&blended).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                    assert_eq!(batch.stats().drawn_bytes, 64);
                    assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
                    batch.commit();
                    assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0x400);
                    change(&mut blended, 0x1e08, 0x4302);
                    assert!(prepare(&blended).is_err());
                }
                let before = cpu.read_u32(0x1a00).unwrap();
                let batch = prepare(&wide).unwrap();
                assert_eq!(batch.stats().drawn_bytes, 32);
                assert_eq!(cpu.read_u32(0x1a00).unwrap(), before);
                batch.commit();
                assert_eq!(cpu.read_u32(0x1a00).unwrap(), expected);
            }
            // sRGB targets hold encoded colors, unless conversion is off.
            for (format, shift) in [(crate::RGBA8_SRGB, 0), (crate::BGRA8_SRGB, 16)] {
                let mut wide = writes.clone();
                for w in &mut wide {
                    match w.method_word * 4 {
                        0x810 => w.data = format,
                        0x214c => w.data = 4,
                        0x1a00 => w.data = 0x1111,
                        _ => {}
                    }
                }
                let add = |items: &mut Vec<crate::MethodWrite>, offset: u16, data| {
                    items.insert(
                        items.len() - 1,
                        crate::MethodWrite {
                            subchannel: 0,
                            method_word: offset / 4,
                            data,
                        },
                    );
                };
                cpu.write_u32(0x1000 + 328, 15).unwrap();
                // Red becomes one half.
                cpu.write_u64(
                    0x1000 + 352,
                    0x010000000007f000 | (u64::from(0.5f32.to_bits()) << 20),
                )
                .unwrap();
                cpu.write_u64(0x1000 + 360, exit).unwrap();
                cpu.write_u32(0x1a00, 0).unwrap();
                // What the game leaves unset is assumed to convert.
                for (conversion, expected) in [(Some(0), 128), (Some(1), 188), (None, 188)] {
                    let mut wide = wide.clone();
                    if let Some(on) = conversion {
                        add(&mut wide, 0x15b8, on);
                    }
                    let batch =
                        prepare(&wide).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                    assert_eq!(batch.stats().drawn_bytes, 32);
                    batch.commit();
                    // A device may round its transfer function by a step.
                    let stored = cpu.read_u32(0x1a00).unwrap();
                    assert_eq!(stored & !(0xff << shift), 0);
                    assert!((stored >> shift).abs_diff(expected) <= 1, "{stored:x}");
                }
                // One half and one half of what is there, in linear light.
                add(&mut wide, 0x15b8, 1);
                for (offset, data) in [
                    (0x12e4, 1),
                    (0x1e00, 0),
                    (0x1e04, 0x8006),
                    (0x1e08, 0x4001),
                    (0x1e0c, 0x4001),
                    (0x1360, 1),
                ] {
                    add(&mut wide, offset, data);
                }
                cpu.write_u32(0x1a00, 188 << shift).unwrap();
                let batch =
                    prepare(&wide).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                batch.commit();
                assert_eq!(cpu.read_u32(0x1a00).unwrap(), 255 << shift);
            }
            // Four FP32 lanes per pixel, blended with a preserved alpha.
            let mut float = writes.clone();
            for w in &mut float {
                match w.method_word * 4 {
                    0x808 => w.data = 4,
                    0x810 => w.data = crate::RGBA32_FLOAT,
                    0x214c => w.data = 4,
                    0x1360 => w.data = 1,
                    _ => {}
                }
            }
            for (offset, data) in [
                (0x12e4, 1),
                (0x1e04, 0x8006),
                (0x1e08, 0x4302),
                (0x1e0c, 0x4303),
                (0x1e10, 0x8006),
                (0x1e14, 0x4000),
                (0x1e18, 0x4001),
            ] {
                float.insert(
                    float.len() - 1,
                    crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    },
                );
            }
            cpu.write_u32(0x1000 + 328, 15).unwrap();
            cpu.write_u64(
                0x1000 + 352,
                0x010000000007f003 | (u64::from(0.5f32.to_bits()) << 20),
            )
            .unwrap();
            cpu.write_u64(0x1000 + 360, exit).unwrap();
            cpu.write_u32(0x1a00, 0).unwrap();
            cpu.write_u32(0x1a04, 3f32.to_bits()).unwrap();
            cpu.write_u32(0x1a08, 0).unwrap();
            cpu.write_u32(0x1a0c, 0.25f32.to_bits()).unwrap();
            let batch = prepare(&float).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(batch.stats().drawn_bytes, 128);
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
            batch.commit();
            for (offset, value) in [(0, 0.5f32), (4, 1.5), (8, 0.), (12, 0.25)] {
                assert_eq!(cpu.read_u32(0x1a00 + offset).unwrap(), value.to_bits());
            }
            cpu.write_u64(0x1000 + 352, exit).unwrap();
            cpu.write_u64(0x1000 + 360, 0).unwrap();
            cpu.write_u32(0x1000 + 328, 1).unwrap();
            writes
                .iter_mut()
                .find(|w| w.method_word == 0x191c / 4)
                .unwrap()
                .data = 0x901;
            assert_eq!(prepare(&writes).unwrap().stats().drawn_bytes, 0);
        });
        assert!(!trial());

        // Reuse the procedural triangle with an explicit depth-only output,
        // no layer export and a scissor starting in the middle of a sector.
        cpu.write_u32(0x1000 + 52, 0x3000).unwrap();
        cpu.write_u64(0x1000 + 80 + 72, exit).unwrap();
        experimental_layered(|| {
            let mut single = writes.clone();
            for w in &mut single {
                match w.method_word * 4 {
                    0x810 => w.data = crate::R8_UNORM,
                    0x191c => w.data = 0x900,
                    _ => {}
                }
            }
            assert!(prepare(&single).is_err());
            for w in &mut single {
                match w.method_word * 4 {
                    0x814 => w.data = 0,
                    0x818 => w.data = 1,
                    _ => {}
                }
            }
            let mut crop = single.clone();
            for w in &mut crop {
                match w.method_word * 4 {
                    0xc00 => w.data = (2 << 16) | 1,
                    0xc04 => w.data = (3 << 16) | 1,
                    _ => {}
                }
            }
            let clipped = prepare(&crop).unwrap();
            // A host device returns whole storage tiles.
            if std::env::var_os("EMU_DRAW_RUN").is_none() {
                assert_eq!(clipped.stats().drawn_bytes, 2);
            }
            clipped.commit();
            assert_eq!(cpu.read_u32(0x1800).unwrap(), 0);
            assert_eq!(cpu.read_u32(0x1810).unwrap(), 0x00ffff00);
            let work = prepare(&single).unwrap();
            assert_eq!(work.stats().drawn_bytes, 8);
            assert_eq!(cpu.read_u32(0x1800).unwrap(), 0);
            work.commit();
            assert_eq!(cpu.read_u32(0x1800).unwrap(), u32::MAX);
            for row in [0x1800, 0x1810] {
                cpu.write_u32(row, 0).unwrap();
            }

            // Sample the bound target itself. TLDS.LL always reads texel zero,
            // so only a draw limited to pixel zero reads what it overwrites.
            let load =
                (0xdau64 << 56) | (5 << 53) | (255 << 28) | (255 << 20) | (7 << 16) | (4 << 8);
            let varying = cpu.read_u64(0x1000 + 344).unwrap();
            cpu.write_u64(0x1000 + 344, load).unwrap();
            for (i, word) in [
                0x1d | (2 << 7) | (2 << 19) | (7 << 28),
                0x1800,
                3 << 21,
                0,
                (1 << 23) | 31,
                (1 << 31) | 7,
            ]
            .into_iter()
            .enumerate()
            {
                cpu.write_u32(0x1300 + 4 * i as u64, word).unwrap();
            }
            let mut own = single.clone();
            for w in &mut own {
                if matches!(w.method_word * 4, 0xc00 | 0xc04) {
                    w.data = 1 << 16;
                }
            }
            for (offset, data) in [
                (0x1574, 0),
                (0x1578, 0x1300),
                (0x157c, 0),
                (0x2608, 0),
                (0x2380, 32),
                (0x2384, 0),
                (0x2388, 0x1400),
                (0x2490, 1),
            ] {
                own.insert(
                    own.len() - 1,
                    crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    },
                );
            }
            let attempt = |w: &[_]| {
                layered_policy(false, || {
                    let result = prepare(w);
                    (result, layered_stats())
                })
            };
            cpu.write_u32(0x1800, 0x80).unwrap();
            let (work, stats) = attempt(&own);
            let work = work.unwrap_or_else(|e| panic!("{e:?} {stats:?}"));
            if std::env::var_os("EMU_DRAW_RUN").is_none() {
                assert!(stats.contains_key("own-texel-feedback"), "{stats:?}");
                assert_eq!(work.stats().drawn_bytes, 1);
            } else {
                // The device reads a copy, and returns whole storage tiles.
                assert!(stats.contains_key("device-own-texel"), "{stats:?}");
            }
            work.commit();
            assert_eq!(cpu.read_u32(0x1800).unwrap(), 0x80);
            // A second pixel reads a texel that another fragment writes.
            let mut neighbor = own.clone();
            for w in &mut neighbor {
                if w.method_word * 4 == 0xc00 {
                    w.data = 2 << 16;
                }
            }
            let (work, stats) = attempt(&neighbor);
            let error = work.err();
            assert!(
                matches!(error, Some(E::DrawInputFeedback)),
                "{error:?} {stats:?}"
            );
            assert!(stats.contains_key("feedback-near-texel"), "{stats:?}");
            // Equal base, but a taller block maps texels differently.
            cpu.write_u32(0x130c, 1 << 3).unwrap();
            let (work, stats) = attempt(&own);
            if std::env::var_os("EMU_DRAW_RUN").is_none() {
                assert!(matches!(work, Err(E::DrawInputFeedback)));
                assert!(stats.contains_key("feedback-other-layout"), "{stats:?}");
            } else {
                // One pixel reads the bytes from before the draw in any layout.
                let work = work.unwrap_or_else(|e| panic!("{e:?} {stats:?}"));
                assert!(stats.contains_key("device-own-texel"), "{stats:?}");
                work.commit();
            }
            assert_eq!(cpu.read_u32(0x1800).unwrap(), 0x80);
            cpu.write_u32(0x1800, 0).unwrap();
            for i in 0..6 {
                cpu.write_u32(0x1300 + 4 * i, 0).unwrap();
            }
            cpu.write_u64(0x1000 + 344, varying).unwrap();
        });
        cpu.write_u32(0x1000 + 328, 0).unwrap();
        cpu.write_u32(0x1000 + 332, 2).unwrap();
        let ipa_w = 0xe003ff800ff7ff00u64 | (0x7c << 28);
        cpu.write_u64(0x1000 + 344, ipa_w | 1).unwrap();
        let mut depth_regs = regs.to_vec();
        depth_regs.pop();
        depth_regs.extend([
            (0x810, 0),
            (0x1438, 0),
            (0x12cc, 1),
            (0x12e8, 1),
            (0x130c, 8),
            (0xfe0, 0),
            (0xfe4, 0x1800),
            (0xfe8, 10),
            (0xfec, 0),
            (0xff0, 0),
            (0x1228, 16),
            (0x122c, 8),
            (0x1230, 1),
            (0x1538, 1),
            (0x19bc, 0),
            (0x7f8, 0),
            (0x1208, 0),
            (0x179c, 0),
            (0xe00, 1),
            (0xe04, (4 << 16) | 1),
            (0xe08, 2 << 16),
            (0x1214, 0x40030000),
        ]);
        let depth_writes: Vec<_> = depth_regs
            .into_iter()
            .map(|(o, data)| crate::MethodWrite {
                subchannel: 0,
                method_word: (o / 4) as u16,
                data,
            })
            .collect();
        assert!(prepare(&depth_writes).is_err());
        experimental_layered(|| {
            for (offset, value) in [
                (0x130c, 1),
                (0x7f8, 1),
                (0x12e8, 0),
                (0x1380, 2),
                (0xfe8, 0x13),
            ] {
                let mut bad = depth_writes.clone();
                bad.iter_mut()
                    .rev()
                    .find(|w| w.method_word == offset / 4)
                    .unwrap()
                    .data = value;
                assert!(prepare(&bad).is_err());
            }
            // Indexed, color-disabled fixed depth. The first sample fails
            // GEQUAL while the remaining samples pass, preserving stencil.
            let mut indexed = depth_writes.clone();
            indexed.pop();
            for (offset, data) in [
                (0x130c, 7),
                (0xfe8, 0x14),
                (0xf40, 1),
                (0xf44, 1),
                (0xf48, 2),
                (0xf4c, 3),
                (0xf50, 4),
                (0x17c8, 0),
                (0x17cc, 0x1700),
                (0x17d0, 0),
                (0x17d4, 0x1705),
                (0x1434, 0),
                (0x1514, 1),
                (0x17e8, 0x40030000),
                (0xf40, 0),
            ] {
                indexed.push(crate::MethodWrite {
                    subchannel: 0,
                    method_word: offset / 4,
                    data,
                });
            }
            cpu.write_u32(0x1700, 1 << 16).unwrap();
            cpu.write_u32(0x1704, 2).unwrap();
            cpu.write_u32(0x1804, 0xffffffab).unwrap();
            cpu.write_u32(0x1808, 0x12).unwrap();
            cpu.write_u32(0x1000 + 332, 0).unwrap();
            cpu.write_u64(0x1000 + 344, exit).unwrap();
            let work = prepare(&indexed).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.passed_samples(), 5);
            work.commit();
            assert_eq!(cpu.read_u32(0x1804).unwrap(), 0xffffffab);
            assert_eq!(cpu.read_u32(0x1808).unwrap(), 0x12);
            indexed
                .iter_mut()
                .find(|w| w.method_word * 4 == 0x12e8)
                .unwrap()
                .data = 0;
            let readonly =
                prepare(&indexed).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(readonly.passed_samples(), 5);
            assert_eq!(readonly.stats().drawn_bytes, 0);
            readonly.commit();
            // Constant color rendering makes no difference without color.
            let mut plain = indexed.clone();
            plain.retain(|w| w.method_word * 4 != 0xf40);
            let plain = prepare(&plain).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(plain.passed_samples(), 5);
            // The same without indices, and not with a color to replace.
            let constant = |color: bool| {
                let mut writes = indexed.clone();
                let at = writes.iter().position(|w| w.method_word * 4 == 0x17e8);
                let at = at.unwrap();
                writes[at].method_word = 0x1214 / 4;
                if color {
                    for (offset, data) in [(0x121c, 1), (0x810, crate::RGBA8_UNORM)] {
                        let write = crate::MethodWrite {
                            subchannel: 0,
                            method_word: offset / 4,
                            data,
                        };
                        writes.insert(at, write);
                    }
                }
                writes
            };
            let work =
                prepare(&constant(false)).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.passed_samples(), 5);
            assert!(prepare(&constant(true)).is_err());
            // An attachment the shader never writes can stay bound beside
            // depth. An export to it is refused, and so is a target zero.
            let beside = |first: u32, second: u32| {
                let mut writes = indexed.clone();
                for (offset, data) in [(0x121c, 0x82), (0x810, first), (0x850, second), (0x12e8, 1)]
                {
                    let at = writes.iter().position(|w| w.method_word * 4 == 0x17e8);
                    let write = crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    };
                    writes.insert(at.unwrap(), write);
                }
                writes
            };
            let work = prepare(&beside(0, crate::R8_UINT))
                .unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.passed_samples(), 5);
            // A device returns whole blocks.
            if crate::accel::tests::external_device().is_none() {
                assert_eq!(work.stats().drawn_bytes, 24);
            }
            let several = |third: Option<u32>| {
                let mut writes = beside(0, crate::R8_UINT);
                let at = writes.iter().position(|w| w.method_word * 4 == 0x17e8);
                let route = (0x121c, 3 | (1 << 7) | (2 << 10));
                for (offset, data) in third.map(|f| (0x890, f)).into_iter().chain([route]) {
                    let write = crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    };
                    writes.insert(at.unwrap(), write);
                }
                writes
            };
            let work = prepare(&several(Some(crate::RGB11_FLOAT)))
                .unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.passed_samples(), 5);
            assert!(prepare(&several(None)).is_err());
            assert!(prepare(&beside(crate::R8_UINT, 0)).is_err());
            let exports = cpu.read_u32(0x1000 + 328).unwrap();
            cpu.write_u32(0x1000 + 328, 0x10).unwrap();
            assert!(prepare(&beside(0, crate::R8_UINT)).is_err());
            assert!(prepare(&several(Some(crate::RGB11_FLOAT))).is_err());
            // A program without outputs can still drop pixels.
            let old = [256, 344, 352].map(|at| cpu.read_u64(0x1000 + at).unwrap());
            cpu.write_u64(0x1000 + 256, old[0] | 1 << 15).unwrap();
            let work =
                prepare(&beside(0, 0)).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.passed_samples(), 5);
            cpu.write_u64(0x1000 + 344, 0xe330_0000_0007_000f).unwrap();
            cpu.write_u64(0x1000 + 352, exit).unwrap();
            let work =
                prepare(&beside(0, 0)).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.passed_samples(), 0);
            assert_eq!(work.stats().drawn_bytes, 0);
            for (at, word) in [256, 344, 352].into_iter().zip(old) {
                cpu.write_u64(0x1000 + at, word).unwrap();
            }
            // Without a target to go to, an export changes nothing.
            let work =
                prepare(&beside(0, 0)).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.passed_samples(), 5);
            cpu.write_u32(0x1000 + 328, exports).unwrap();
            // Explicit BEGIN/END runs each instance of the same indexed list.
            // A later instance without a first one has no known number.
            for (begins, passed) in [
                (&[4u32][..], Some(5)),
                (&[4, 0x0400_0004], Some(10)),
                (&[0x0400_0004], None),
            ] {
                let mut writes = indexed.clone();
                let at = writes.iter().position(|w| w.method_word * 4 == 0x17e8);
                let calls = begins.iter().flat_map(|&begin| {
                    [
                        (0x17d8, 1),
                        (0x17dc, 0),
                        (0x1618, begin),
                        (0x17e0, 3),
                        (0x1614, 0),
                    ]
                });
                writes.splice(
                    at.unwrap()..=at.unwrap(),
                    calls.map(|(offset, data)| crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    }),
                );
                let work = prepare(&writes);
                assert_eq!(work.ok().map(|w| w.passed_samples()), passed, "{begins:x?}");
            }
            // Polygon offset moves the stored depth of the same pixels.
            let offset_by = |units: Option<f32>| {
                let mut writes = indexed.clone();
                let find = |w: &crate::MethodWrite| w.method_word * 4 == 0x12e8;
                writes.iter_mut().find(|w| find(w)).unwrap().data = 1;
                let state = [
                    (0xdc8, Some(1)),
                    (0x1110, Some(1)),
                    (0x156c, Some(0)),
                    (0x187c, Some(0)),
                    (0x193c, Some(1)),
                    (0xc08, Some(0)),
                    (0xc0c, Some(1f32.to_bits())),
                    (0x15bc, units.map(f32::to_bits)),
                ];
                for (offset, data) in state {
                    let Some(data) = data else { continue };
                    let write = crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    };
                    writes.insert(1, write);
                }
                writes
            };
            let mut saved = [0; 512];
            cpu.read(0x1800, &mut saved).unwrap();
            let mut stored = Vec::new();
            for units in [0f32, 4194304.] {
                cpu.write_u32(0x1804, 0).unwrap();
                let work = prepare(&offset_by(Some(units)))
                    .unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                work.commit();
                stored.push(cpu.read_u32(0x1804).unwrap());
            }
            // The register counts half steps of 2^-24, so this is 1/8.
            assert_eq!(stored[0] >> 8, 0);
            assert_eq!(stored[1] >> 8, 0x200000);
            assert!(prepare(&offset_by(None)).is_err(), "units never set");
            // Every comparison, against stored depth that is equal, farther
            // and nearer. A failing sample keeps the whole stored word.
            let cases = [(0f32, 0f32), (0., 1.), (4194304., 0.)];
            for (format, full) in [(0xa, 1f32.to_bits()), (0x14, 0xffff_ff00)] {
                for function in 0..8usize {
                    for (case, (units, old)) in cases.into_iter().enumerate() {
                        // Units of a float depth near zero are denormal, and a
                        // device can take them for zero.
                        let device = crate::accel::tests::external_device().is_some();
                        if device && format == 0xa && case == 2 {
                            continue;
                        }
                        let stencil = if format == 0x14 { 0x5a } else { 0 };
                        let word = stencil | if old == 0. { 0 } else { full };
                        for at in (0x1800..0x1a00).step_by(4) {
                            cpu.write_u32(at, word).unwrap();
                        }
                        let mut writes = offset_by(Some(units));
                        for (offset, data) in [(0xfe8, format), (0x130c, function as u32 + 1)] {
                            let find = |w: &&mut crate::MethodWrite| w.method_word * 4 == offset;
                            writes.iter_mut().rev().find(find).unwrap().data = data;
                        }
                        let work = prepare(&writes)
                            .unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                        let expected = [
                            [false, false, false],
                            [false, true, false],
                            [true, false, false],
                            [true, true, false],
                            [false, false, true],
                            [false, true, true],
                            [true, false, true],
                            [true, true, true],
                        ][function][case];
                        let name = format!("format {format:x} function {function} case {case}");
                        assert_eq!(
                            work.passed_samples(),
                            if expected { 6 } else { 0 },
                            "{name}"
                        );
                        work.commit();
                        let now = cpu.read_u32(0x1804).unwrap();
                        assert_eq!(now != word, expected && case != 0, "{name}");
                        assert_eq!(now & stencil, stencil, "{name}");
                    }
                }
            }
            cpu.write(0x1800, &saved).unwrap();
            // The explicit registers hold more than the packed launch does.
            let explicit = |first: u32, count: u32, limit: u64| {
                let mut writes = indexed.clone();
                let at = writes.iter().position(|w| w.method_word * 4 == 0x17e8);
                let calls = [
                    (0x17cc, LIST as u32),
                    (0x17d4, limit as u32),
                    (0x17d8, 1),
                    (0x17dc, first),
                    (0x1618, 4),
                    (0x17e0, count),
                    (0x1614, 0),
                ];
                writes.splice(
                    at.unwrap()..=at.unwrap(),
                    calls.map(|(offset, data)| crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    }),
                );
                writes
            };
            let (first, count) = (LIST_FIRST, LIST_COUNT);
            let end = LIST + 2 * u64::from(first + count) - 1;
            let work = prepare(&explicit(first, count, end)).unwrap();
            assert_eq!(work.passed_samples(), 5 * u64::from(count) / 3);
            // One index too few, half a triangle, nothing, and too much work.
            for (count, limit) in [
                (count, end - 2),
                (count - 1, end),
                (0, end),
                (3 * (crate::draw::Launch::MAX_TRIANGLES + 1), end),
            ] {
                assert!(prepare(&explicit(first, count, limit)).is_err(), "{count}");
            }
            assert_eq!(cpu.read_u32(0x1804).unwrap(), 0xffffffab);
            assert_eq!(cpu.read_u32(0x1808).unwrap(), 0x12);
            indexed
                .iter_mut()
                .find(|w| w.method_word * 4 == 0x17d4)
                .unwrap()
                .data = 0x1704;
            assert!(prepare(&indexed).is_err());
            cpu.write_u32(0x1804, 0).unwrap();
            cpu.write_u32(0x1808, 0).unwrap();
            cpu.write_u32(0x1000 + 332, 2).unwrap();
            // Four unbound color lanes and an unused mask precede depth.
            cpu.write_u32(0x1000 + 328, 15).unwrap();
            cpu.write_u64(0x1000 + 344, ipa_w | 5).unwrap();
            prepare(&depth_writes).unwrap().commit();
            assert_eq!(cpu.read_u32(0x1804).unwrap(), 1f32.to_bits());
            cpu.write_u32(0x1804, 0).unwrap();
            cpu.write_u32(0x1000 + 328, 0).unwrap();
            cpu.write_u64(0x1000 + 344, ipa_w | 1).unwrap();
            let mut late = depth_writes.clone();
            late.push(crate::MethodWrite {
                subchannel: 0,
                method_word: 0x1214 / 4,
                data: 0,
            });
            assert!(prepare(&late).is_err());
            let work =
                prepare(&depth_writes).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            // A device writes whole regions.
            if crate::accel::tests::external_device().is_none() {
                assert_eq!(work.stats().drawn_bytes, 24);
            }
            assert_eq!(cpu.read_u32(0x1804).unwrap(), 0);
            work.commit();
            for y in 0..2 {
                for x in 0..5 {
                    let addr = 0x1800 + crate::depth::offset(x, y) as u64;
                    assert_eq!(
                        cpu.read_u32(addr).unwrap(),
                        if (1..4).contains(&x) {
                            1f32.to_bits()
                        } else {
                            0
                        }
                    );
                }
            }
            for (format, expected) in [(0x14, 0xffff_ff78), (0x16, 0x12ff_ffff)] {
                let mut packed = depth_writes.clone();
                packed
                    .iter_mut()
                    .find(|w| w.method_word == 0xfe8 / 4)
                    .unwrap()
                    .data = format;
                cpu.write_u32(0x1804, 0x1234_5678).unwrap();
                let work = prepare(&packed).unwrap();
                assert_eq!(cpu.read_u32(0x1804).unwrap(), 0x1234_5678);
                work.commit();
                assert_eq!(cpu.read_u32(0x1804).unwrap(), expected);
                // Preserve a stencil clear in the same transaction even when
                // its value differs from the original memory.
                let draw = packed.pop().unwrap();
                for (offset, data) in [(0xda0, 0xab), (0x10f8, 0x100), (0x19d0, 2)] {
                    packed.push(crate::MethodWrite {
                        subchannel: 0,
                        method_word: offset / 4,
                        data,
                    });
                }
                packed.push(draw);
                let work = prepare(&packed).unwrap();
                assert_eq!(cpu.read_u32(0x1804).unwrap(), expected);
                work.commit();
                assert_eq!(
                    cpu.read_u32(0x1804).unwrap(),
                    if format == 0x14 {
                        0xffff_ffab
                    } else {
                        0xabff_ffff
                    }
                );
            }
            // A TLDS.LL depth write must read a previous upload in order,
            // without permitting sampling from the current draw destination.
            let load =
                (0xdau64 << 56) | (5 << 53) | (255 << 28) | (255 << 20) | (7 << 16) | (4 << 8);
            cpu.write_u64(0x1000 + 344, load | 1).unwrap();
            let mut textured = depth_writes.clone();
            let draw = textured.pop().unwrap();
            for (offset, data) in [
                (0x1574, 0),
                (0x1578, 0x1300),
                (0x157c, 0),
                (0x2608, 0),
                (0x2380, 32),
                (0x2384, 0),
                (0x2388, 0x1400),
                (0x2490, 1),
                (0x2388, 0x1c00),
                (0x238c, 0),
                (0x2390, 255),
            ] {
                textured.push(crate::MethodWrite {
                    subchannel: 0,
                    method_word: offset / 4,
                    data,
                });
            }
            textured.push(draw);
            for (i, word) in [
                0x1d | (2 << 7) | (2 << 19) | (7 << 28),
                0x1c00,
                2 << 21,
                1,
                (1 << 23) | 3,
                (1 << 31) | 1,
                0,
                0,
            ]
            .into_iter()
            .enumerate()
            {
                cpu.write_u32(0x1300 + 4 * i as u64, word).unwrap();
            }
            let original = cpu.read_u32(0x1804).unwrap();
            let work = prepare(&textured).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            drop(work);
            assert_eq!(cpu.read_u32(0x1c00).unwrap(), 0);
            assert_eq!(cpu.read_u32(0x1804).unwrap(), original);
            cpu.write_u32(0x1304, 0x1800).unwrap();
            assert!(matches!(prepare(&textured), Err(E::DrawInputFeedback)));
            // It is found after drawing, so all is prepared again without it.
            let before = skipped_draws();
            let work = skip_refused_draws(|| prepare(&textured)).unwrap();
            assert_eq!(skipped_draws(), before + 1);
            // What comes before the launch, such as constants, stays.
            let ranges =
                |work: &crate::methods::PreparedBatch| work.write_ranges().collect::<Vec<_>>();
            let alone = prepare(&textured[..textured.len() - 1]).unwrap();
            assert_eq!(ranges(&work), ranges(&alone));
            drop(alone);
            assert!(refused_draws().iter().any(|r| r.0.contains("feedback")));
            drop(work);
            // A two-level view with mip 1 covering the destination is
            // valid while TLDS reads only mip 0. Selecting mip 1 must fail.
            cpu.write_u32(0x1304, 0x1600).unwrap();
            cpu.write_u32(0x1308, 3 << 21).unwrap();
            cpu.write_u32(0x130c, 1 << 28).unwrap();
            cpu.write_u32(0x131c, 0x10).unwrap();
            drop(prepare(&textured).unwrap());
            assert_eq!(cpu.read_u32(0x1804).unwrap(), original);
            cpu.write_u32(0x131c, 0x11).unwrap();
            assert!(matches!(prepare(&textured), Err(E::DrawInputFeedback)));
            // It is found after drawing, so all is prepared again without it.
            let before = skipped_draws();
            let work = skip_refused_draws(|| prepare(&textured)).unwrap();
            assert_eq!(skipped_draws(), before + 1);
            // What comes before the launch, such as constants, stays.
            let ranges =
                |work: &crate::methods::PreparedBatch| work.write_ranges().collect::<Vec<_>>();
            let alone = prepare(&textured[..textured.len() - 1]).unwrap();
            assert_eq!(ranges(&work), ranges(&alone));
            drop(alone);
            assert!(refused_draws().iter().any(|r| r.0.contains("feedback")));
            drop(work);
            assert_eq!(cpu.read_u32(0x1804).unwrap(), original);
            cpu.write_u32(0x131c, 0).unwrap();
            cpu.write_u32(0x1308, 2 << 21).unwrap();
            cpu.write_u32(0x130c, 1).unwrap();
            cpu.write_u32(0x1304, 0x1c00).unwrap();
            prepare(&textured).unwrap().commit();
            assert_eq!(cpu.read_u32(0x1c00).unwrap(), 255);
            assert_eq!(cpu.read_u32(0x1804).unwrap(), 1f32.to_bits());

            // Layer 86/89: experimental null TIC (word == 0, empty TIC[0]) returns
            // zeros only in trial mode; nonzero handle, strict mode, and raw-vs-copy
            // descriptor diagnostics still fail closed without modifying memory.
            let texs =
                (0xd8u64 << 56) | (1 << 53) | (255 << 28) | (255 << 20) | (7 << 16) | (255 << 8);
            cpu.write_u64(0x1000 + 344, texs).unwrap();
            for i in 0..8 {
                cpu.write_u32(0x1300 + 4 * i, 0).unwrap();
            }
            let draw = textured.pop().unwrap();
            for (offset, data) in [(0x1234, 0), (0x155c, 0), (0x1560, 0x1500), (0x1564, 1)] {
                textured.push(crate::MethodWrite {
                    subchannel: 0,
                    method_word: offset / 4,
                    data,
                });
            }
            textured.push(draw);
            let before = cpu.read_u32(0x1804).unwrap();
            // Strict capture_view must still reject zero handle + empty TIC[0].
            let strict_res = std::thread::spawn(|| {
                crate::fragment_texture::capture_view(
                    &crate::fragment_texture::LaunchImages::default(),
                    [[Some(0), Some(0x1300), Some(0)], [None; 3]],
                    Some(0),
                    0,
                    true,
                    None,
                    &|_, n, _| Ok(vec![0; n]),
                )
                .err()
            })
            .join()
            .unwrap();
            assert_eq!(strict_res, Some("tic-layout"));
            let stats = layered_policy(false, || {
                let work =
                    prepare(&textured).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
                drop(work);
                layered_stats()
            });
            for tag in ["experimental-null-tic", "descriptor-empty-from-raw"] {
                assert!(stats.contains_key(tag), "missing {tag} in {stats:?}");
            }
            assert_eq!(cpu.read_u32(0x1804).unwrap(), before);

            cpu.write_u64(0x1000 + 344, texs | (1u64 << 36)).unwrap();
            cpu.write_u32(0x1404, 1 << 20).unwrap();
            cpu.write_u32(0x1520, 0x92).unwrap();
            let stats = layered_policy(false, || {
                assert!(prepare(&textured).is_err());
                layered_stats()
            });
            for tag in [
                "cb-offset-nonzero",
                "tic-handle-nonzero",
                "tsc-nonzero-index",
                "tsc-entry-populated",
                "descriptor-empty-from-raw",
            ] {
                assert!(stats.contains_key(tag), "missing {tag} in {stats:?}");
            }

            let draw = textured.pop().unwrap();
            for (offset, data) in [(0x2388, 0x1300), (0x238c, 0), (0x2390, 0)] {
                textured.push(crate::MethodWrite {
                    subchannel: 0,
                    method_word: offset / 4,
                    data,
                });
            }
            textured.push(draw);
            let stats = layered_policy(false, || {
                assert!(prepare(&textured).is_err());
                layered_stats()
            });
            assert!(
                stats.contains_key("descriptor-empty-from-const-upload"),
                "missing descriptor-empty-from-const-upload in {stats:?}"
            );
            assert!(!stats.contains_key("descriptor-empty-from-raw"));
            assert_eq!(cpu.read_u32(0x1804).unwrap(), before);
        });
    }

    #[test]
    fn unwritten_varyings_get_zero_and_one_in_the_last_component() {
        let read = [0x80, 0x84, 0xb0, 0xbc];
        let mut some = Exports::from([(0x70, 7), (0x84, 5)]);
        assert!(some.complete(&read));
        let one = 1f32.to_bits();
        let all = [(0x70, 7), (0x80, 0), (0x84, 5), (0xb0, 0), (0xbc, one)];
        assert_eq!(some, Exports::from(all));
        // What is there stays, and nothing is copied.
        let before = some.clone();
        assert!(!some.complete(&read));
        assert!(std::sync::Arc::ptr_eq(&some.0, &before.0));
    }
    #[test]
    fn a_refused_draw_is_remembered_with_the_last_names() {
        experimental_layered(|| {
            forget_refusals();
            for _ in 0..2 {
                forget_names();
                ["early", "assumed-x", "detail", "why"].map(note);
                refused("why");
                refused("later");
                publish_refusal(take_refusal(), false);
            }
            assert_eq!(refused_draws(), [("why detail early".to_owned(), 2)]);
            assert_eq!(skipped_draws(), 0);
            for i in 0..2 * REFUSALS {
                publish_refusal(i.to_string(), true);
            }
            assert_eq!(refused_draws().len(), REFUSALS);
            assert_eq!(refused_draws()[0].1, 2);
            assert_eq!(skipped_draws(), 2 * REFUSALS as u64);
            // An abandoned preparation leaves no trace.
            skip_draw();
            forget_refusals();
            publish_skips();
            assert_eq!(skipped_draws(), 2 * REFUSALS as u64);
        });
        experimental_layered(|| assert!(refused_draws().is_empty() && skipped_draws() == 0));
        assert!(!skip_refused_draws(skips_draws));
        assert!(skip_refused_draws(|| experimental_layered(skips_draws)));
        assert!(!experimental_layered(skips_draws));
    }
}

#[cfg(test)]
mod stand_in_tests {
    use super::*;

    #[test]
    fn a_stand_in_covers_the_window_from_the_side_that_stays() {
        let rect = [3, 5, 1280, 720];
        let sides = [
            None,
            Some((0x900, 0x404)),
            Some((0x900, 0x405)),
            Some((0x901, 0x404)),
            Some((0x901, 0x405)),
        ];
        for scale in [[640f32, 360.], [640., -360.], [-7., 360.], [-640., -0.5]] {
            for cull in sides {
                let viewport = [scale[0], scale[1], 0.5, 640., 360., 0.5];
                let exports = stand_in(rect, viewport, cull);
                let area =
                    homogeneous_area(&exports).unwrap() * f64::from(scale[0]) * f64::from(scale[1]);
                if let Some((front, mode)) = cull {
                    let faces = (area > 0.) == (front == 0x900);
                    assert_eq!(faces, mode == 0x405, "{scale:?} {cull:?}");
                }
                let corners = exports.each_ref().map(|v| {
                    let lane = |at| f32::from_bits(*v.get(&at).unwrap());
                    assert_eq!([lane(0x78), lane(0x7c)], [0.5, 1.]);
                    [lane(0x70) * scale[0] + 640., lane(0x74) * scale[1] + 360.]
                });
                let edge = |a: [f32; 2], b: [f32; 2], p: [f32; 2]| {
                    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
                };
                // The centers of the pixels in the corners.
                for x in [3.5, 1279.5] {
                    for y in [5.5, 719.5] {
                        let inside =
                            [0, 1, 2].map(|i| edge(corners[i], corners[(i + 1) % 3], [x, y]) > 0.);
                        assert!(inside == [true; 3] || inside == [false; 3], "{x} {y}");
                    }
                }
            }
        }
    }
}
