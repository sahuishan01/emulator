//! Diagnostics: which shader programs Z-A binds at refused draws and which
//! instructions they use (see `emulator_shader::census`). Thread-local like
//! the services' nvdrv failure lists; never affects execution results.
use crate::{GpuAddressSpace, GpuVa};
use std::cell::RefCell;
use std::collections::BTreeMap;

const STAGES: [&str; 6] = [
    "VertexA", "VertexB", "TessCtrl", "TessEval", "Geometry", "Fragment",
];
/// Largest program scanned (header excluded).
const MAX_CODE: usize = 64 * 1024;
const MAX_PROGRAMS: usize = 4096;

#[derive(Clone, Debug)]
pub struct ShaderRecord {
    pub stage: &'static str,
    pub draws: u64,
    query_profile: Option<&'static str>,
    position_mask: Option<u8>,
    wrote_layer: bool,
    inputs: std::collections::BTreeSet<&'static str>,
    position_written: u8,
    /// SPH word 0, or None when the header was unreadable.
    pub header: Option<u32>,
    pub census: emulator_shader::census::Census,
    /// Bytes scanned; less than requested when memory ended early.
    pub code_bytes: usize,
    /// Structured decode: instructions decoded, all-zero words, undecodable
    /// words and the first one as (byte offset into code, word).
    pub decoded: usize,
    pub zero_words: usize,
    pub undecoded: usize,
    pub first_undecoded: Option<(usize, u64)>,
    /// Undecodable words with distinct top 16 bits (offset, word).
    pub undecoded_examples: Vec<(usize, u64)>,
    /// Control-flow graph: reachable block count, or why it failed.
    pub cfg: Result<usize, emulator_shader::cfg::CfgError>,
    /// Distinct XMAD and texture instruction forms (offset, decoded), capped.
    pub forms: Vec<(usize, String)>,
    /// Reference executor with every constant and attribute reading zero:
    /// steps-free outcome, or the first explicit failure.
    pub exec: Option<Result<(), emulator_shader::exec::ExecError>>,
    /// SPIR-V translation of pixel and vertex programs: module words, or why it failed.
    pub spirv: Option<Result<Vec<u32>, emulator_shader::translate::TranslateError>>,
    /// Full 80-byte header when readable.
    pub sph: Option<emulator_shader::sph::Header>,
}

const MAX_FORMS: usize = 48;

/// Isolate procedural vertices from attribute fetches. These are test
/// invocations, never a substitute for resolving the guest draw bindings.
struct VertexIds<'a> {
    read: &'a dyn Fn(u8, u32) -> Option<u32>,
    vertex: u32,
    instance: u32,
}
impl emulator_shader::exec::Environment for VertexIds<'_> {
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.read)(bank, offset)
    }
    fn attribute(&self, attr: u16) -> Option<u32> {
        match attr {
            0x2f8 => Some(self.instance),
            0x2fc => Some(self.vertex),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TriangleIds {
    pub first: u32,
    pub instance: u32,
}

fn probe_ids(
    exports: &mut [BTreeMap<u16, u32>; 3],
    launch: TriangleIds,
    valid_layer: &dyn Fn(u32) -> bool,
    listing: &emulator_shader::maxwell::Listing,
    graph: &emulator_shader::cfg::Cfg,
    read: &dyn Fn(u8, u32) -> Option<u32>,
) -> Result<u32, &'static str> {
    use emulator_shader::exec::{run, ExecError, State};
    let mut xy = [[0f64; 2]; 3];
    let mut layer = None;
    for (vertex, point) in xy.iter_mut().enumerate() {
        let ids = VertexIds {
            read,
            vertex: launch.first + vertex as u32,
            instance: launch.instance,
        };
        let state = match run(listing, graph, &ids, State::default(), 4096) {
            Ok(state) => state,
            Err(ExecError::Constant { .. }) => return Err("id-probe-needs-constant"),
            Err(ExecError::Attribute { .. }) => return Err("id-probe-needs-attribute"),
            Err(_) => return Err("id-probe-blocked"),
        };
        let outputs = &state.vertex_outputs;
        let Some(&slice) = outputs.get(&0x64) else {
            return Err("id-probe-no-layer");
        };
        if !valid_layer(slice) {
            return Err("id-probe-invalid-layer");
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
        exports[vertex] = state.vertex_outputs;
    }
    let [a, b, c] = xy;
    if (b[0] - a[0]) * (c[1] - a[1]) == (b[1] - a[1]) * (c[0] - a[0]) {
        Err("id-probe-degenerate")
    } else {
        layer.ok_or("id-probe-no-layer")
    }
}

/// Screen barycentrics for one sample, divided by the three explicit
/// vertex W values. IPA.MUL applies its own multiplier in the executor.
struct Perspective<'a> {
    exports: &'a [BTreeMap<u16, u32>; 3],
    weights: [f64; 3],
    depth_transform: [f64; 2],
}
impl<'a> Perspective<'a> {
    fn at_pixel(
        exports: &'a [BTreeMap<u16, u32>; 3],
        viewport: [f32; 6],
        pixel: [u32; 2],
    ) -> Option<Self> {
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
        let [a, b, c] = xy;
        let edge = |a: [f64; 2], b: [f64; 2], p: [f64; 2]| {
            (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
        };
        let area = edge(a, b, c);
        if !area.is_normal() {
            return None;
        }
        let p = pixel.map(|v| f64::from(v) + 0.5);
        let mut weights = [edge(b, c, p), edge(c, a, p), edge(a, b, p)];
        for i in 0..3 {
            weights[i] /= area * w[i];
            if !weights[i].is_finite() || weights[i] < 0. {
                return None;
            }
        }
        Some(Self {
            exports,
            weights,
            depth_transform: [sz, oz],
        })
    }
    fn interpolate(&self, attr: u16) -> Option<u32> {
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

/// Evaluate one trial center. This never constitutes coverage or a frame.
struct FlatLayer<'a> {
    perspective: Option<Perspective<'a>>,
    pixel: [u32; 2],
    layer: u32,
    read: &'a dyn Fn(u8, u32) -> Option<u32>,
}
impl emulator_shader::exec::Environment for FlatLayer<'_> {
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.read)(bank, offset)
    }
    fn attribute(&self, _: u16) -> Option<u32> {
        None
    }
    fn interpolation(&self, attr: u16, flat: bool, centroid: bool) -> Option<u32> {
        match (attr, flat, centroid) {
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

fn probe_fragment(
    input: &FlatLayer,
    listing: &emulator_shader::maxwell::Listing,
    graph: &emulator_shader::cfg::Cfg,
    header: &emulator_shader::sph::Header,
) -> &'static str {
    use emulator_shader::exec::{run, ExecError, State};
    let Some(layout) = header.fragment_outputs() else {
        return "flat-probe-header";
    };
    if layout.colors.is_empty()
        || layout.colors.iter().any(|out| out.target != 0)
        || layout.depth.is_some()
        || layout.sample_mask.is_some()
    {
        return "flat-probe-layout";
    }
    let mut reduced;
    let listing = if let Some(dead) =
        emulator_shader::liveness::dead_interpolants(listing, graph, &layout)
            .filter(|set| !set.is_empty())
    {
        reduced = listing.clone();
        for (at, op) in &mut reduced.instructions {
            if dead.contains(at) {
                op.instr = emulator_shader::maxwell::Instr::Nop;
            }
        }
        &reduced
    } else {
        listing
    };
    match run(listing, graph, input, State::default(), 4096) {
        Err(ExecError::Constant { .. }) => "flat-probe-needs-constant",
        Err(ExecError::Attribute { attr: 0x78, .. }) => "flat-probe-needs-z",
        Err(ExecError::Attribute { attr: 0x7c, .. }) => "flat-probe-needs-reciprocal-w",
        Err(ExecError::Attribute {
            attr: 0x80..=0x27c, ..
        }) => "flat-probe-needs-varying",
        Err(ExecError::Attribute { .. }) => "flat-probe-needs-interpolant",
        Err(ExecError::Texture { .. }) => "flat-probe-needs-texture",
        Err(_) => "flat-probe-blocked",
        Ok(state)
            if layout.colors.iter().all(|out| {
                f32::from_bits(state.registers[usize::from(out.register)]).is_finite()
            }) =>
        {
            "flat-probe-finite-exit"
        }
        Ok(_) => "flat-probe-nonfinite",
    }
}

/// Probe environment: every input reads 0.
struct Zeros;
impl emulator_shader::exec::Environment for Zeros {
    fn constant(&self, _: u8, _: u32) -> Option<u32> {
        Some(0)
    }
    fn attribute(&self, _: u16) -> Option<u32> {
        Some(0)
    }
    fn interpolation(&self, _: u16, _: bool, _: bool) -> Option<u32> {
        Some(0)
    }
    fn texture_size_2d(&self, _: u16, _: u32) -> Option<[u32; 2]> {
        Some([0, 0])
    }
    fn texture_2d(&self, _: u16, _: f32, _: f32, _: f32, _: [i32; 2]) -> Option<[f32; 4]> {
        Some([0.0; 4])
    }
    fn texture_2d_bias(&self, _: u16, _: f32, _: f32, _: f32, _: [i32; 2]) -> Option<[f32; 4]> {
        Some([0.0; 4])
    }
}

fn forms(listing: &emulator_shader::maxwell::Listing, code: &[u8]) -> Vec<(usize, String)> {
    use emulator_shader::maxwell::{Instr, Source};
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (at, d) in &listing.instructions {
        let word = u64::from_le_bytes(code[*at..*at + 8].try_into().expect("word"));
        // Distinct by flags and operand kind, not register numbers.
        let key = match d.instr {
            Instr::Xmad { b, .. } => {
                let mut i = d.instr;
                if let Instr::Xmad { d, a, c, b: bb, .. } = &mut i {
                    (*d, *a, *c) = (0, 0, 0);
                    if matches!(b, Source::Reg(_)) {
                        *bb = Source::Reg(0);
                    }
                }
                format!("{i:?}")
            }
            Instr::Texs { kind, mask, .. } => format!("Texs kind={kind} mask={mask}"),
            Instr::TexOther { .. } | Instr::Tex { .. } | Instr::Ipa { .. } => {
                format!("top={:#06x}", word >> 48)
            }
            _ => continue,
        };
        if out.len() < MAX_FORMS && seen.insert(key.clone()) {
            out.push((*at, format!("{key} <- {:?} raw={word:#018x}", d.instr)));
        }
    }
    out
}

thread_local! {
    /// (slot, control word, offset set) at each census point.
    static SLOTS: RefCell<BTreeMap<(u8, Option<u32>, bool), usize>> = RefCell::default();
    static PROGRAMS: RefCell<BTreeMap<(u64,usize,bool), ShaderRecord>> = RefCell::default();
}

/// Record every enabled stage (control word bit 0) at a refused draw.
pub(crate) fn record(
    space: &GpuAddressSpace,
    region: u64,
    pipeline: &[[Option<u32>; 3]; 6],
    viewport: Option<[f32; 6]>,
    launch: Option<TriangleIds>,
    valid_layer: &dyn Fn(u32) -> bool,
    read: &dyn Fn(u8, u8, u32) -> Option<u32>,
) -> [Option<&'static str>; 5] {
    let mut outcome = [None; 5];
    let mut xy_only = false;
    let mut exports = Default::default();
    let mut layer = None;
    SLOTS.with(|slots| {
        let mut slots = slots.borrow_mut();
        for (slot, p) in pipeline.iter().enumerate() {
            if slots.len() < 256 {
                *slots.entry((slot as u8, p[0], p[1].is_some())).or_default() += 1;
            }
        }
    });
    for (slot, p) in pipeline.iter().enumerate() {
        let Some(offset) = p[1] else {
            continue;
        };
        // A missing vertex enable may still name a program worth examining.
        // Keep this distinct from an explicitly enabled pipeline stage.
        let candidate = slot == 1 && p[0].is_none() && p[2].is_some_and(|n| (1..=255).contains(&n));
        if !candidate && p[0].is_none_or(|v| v & 1 == 0) {
            continue;
        }
        let Some(base) = region.checked_add(u64::from(offset)) else {
            continue;
        };
        PROGRAMS.with(|programs| {
            let mut programs = programs.borrow_mut();
            let key = (base, slot, candidate);
            // Shader statistics are cached, but IDs, bindings and target
            // layout belong to this launch. Never reuse a prior probe.
            let cached = programs.contains_key(&key);
            if let Some(record) = programs.get_mut(&key) {
                record.draws += 1;
                if !(slot == 1 && launch.is_some() || slot == 5 && layer.is_some()) {
                    return;
                }
            }
            if !cached && programs.len() >= MAX_PROGRAMS {
                return;
            }
            let mut header = [0u8; 4];
            let header = space
                .read(GpuVa(base), &mut header)
                .ok()
                .map(|_| u32::from_le_bytes(header));
            let mut sph = [0u8; emulator_shader::sph::BYTES];
            let sph = space
                .read(GpuVa(base), &mut sph)
                .ok()
                .and_then(|_| emulator_shader::sph::Header::parse(&sph));
            if candidate && !sph.is_some_and(|h| h.is_vertex_program()) {
                return;
            }
            let mut code = Vec::new();
            let mut bundle = [0u8; 32];
            while code.len() < MAX_CODE
                && space
                    .read(GpuVa(base + 80 + code.len() as u64), &mut bundle)
                    .is_ok()
            {
                code.extend_from_slice(&bundle);
                if bundle[8..].chunks_exact(8).any(|w| {
                    u64::from_le_bytes(w.try_into().expect("word"))
                        == emulator_shader::census::SELF_BRANCH
                }) {
                    break;
                }
            }
            let listing = emulator_shader::maxwell::list(&code);
            let graph = emulator_shader::cfg::build(&listing);
            if let (1, Some(ids), Ok(g)) = (slot, launch, &graph) {
                outcome[3] = sph.and_then(|h| h.vertex_clip_mask()).map(|mask| {
                    if mask == 0 {
                        "vertex-no-clip-distances"
                    } else {
                        "vertex-declares-clip-distances"
                    }
                });
                if let Some(header) = sph.filter(|h| h.exports_layer()) {
                    if emulator_shader::translate::validate_vertex_exports(&listing, g, &header)
                        .is_err()
                    {
                        outcome[0] = Some("id-probe-invalid-exports");
                        return;
                    }
                    outcome[0] = Some(
                        match probe_ids(
                            &mut exports,
                            ids,
                            valid_layer,
                            &listing,
                            g,
                            &|bank, off| read(0, bank, off),
                        ) {
                            Ok(slice) => {
                                xy_only = header.vertex_position_mask() == Some(3);
                                layer = Some(slice);
                                "id-probe-layered-triangle"
                            }
                            Err(label) => label,
                        },
                    );
                }
            }
            if let (5, Some(slice), Ok(g), Some(header)) = (slot, layer, &graph, &sph) {
                if let Some(attrs) = header.fragment_outputs().and_then(|outputs| {
                    emulator_shader::liveness::perspective_inputs(&listing, g, &outputs)
                }) {
                    outcome[2] = Some(
                        if attrs
                            .into_iter()
                            .all(|a| exports.iter().all(|v| v.contains_key(&a)))
                        {
                            "perspective-inputs-exported"
                        } else {
                            "perspective-inputs-missing"
                        },
                    );
                }
                outcome[1] = Some(probe_fragment(
                    &FlatLayer {
                        perspective: viewport
                            .and_then(|vp| Perspective::at_pixel(&exports, vp, [0, 0])),
                        pixel: [0, 0],
                        layer: slice,
                        read: &|bank, off| read(4, bank, off),
                    },
                    &listing,
                    g,
                    header,
                ));
                // Counterfactual only. Never modify the shader exports, the
                // strict result above, the draw plan or host presentation.
                if xy_only
                    && matches!(
                        outcome[1],
                        Some("flat-probe-needs-reciprocal-w" | "flat-probe-needs-z")
                    )
                {
                    outcome[4] = Some(match viewport {
                        None => "trial-xy-no-viewport",
                        Some(vp) => {
                            let mut trial = exports.clone();
                            for v in &mut trial {
                                v.insert(0x78, 0f32.to_bits());
                                v.insert(0x7c, 1f32.to_bits());
                            }
                            match Perspective::at_pixel(&trial, vp, [0, 0]) {
                                None => "trial-xy-no-sample",
                                Some(sample) => match probe_fragment(
                                    &FlatLayer {
                                        perspective: Some(sample),
                                        pixel: [0, 0],
                                        layer: slice,
                                        read: &|bank, off| read(4, bank, off),
                                    },
                                    &listing,
                                    g,
                                    header,
                                ) {
                                    "flat-probe-finite-exit" => "trial-xy-z0-w1-finite",
                                    "flat-probe-needs-texture" => "trial-xy-z0-w1-texture",
                                    "flat-probe-needs-varying" => "trial-xy-z0-w1-varying",
                                    _ => "trial-xy-z0-w1-blocked",
                                },
                            }
                        }
                    });
                }
            }
            if cached {
                return;
            }
            let mut query_profile = None;
            let mut position_mask = None;
            let mut wrote_layer = false;
            let mut inputs = std::collections::BTreeSet::new();
            let mut position_written = 0;
            if let (5, Ok(g), Some(outputs)) =
                (slot, &graph, sph.and_then(|h| h.fragment_outputs()))
            {
                let dead = emulator_shader::liveness::dead_interpolants(&listing, g, &outputs);
                for (at, op) in g
                    .blocks
                    .values()
                    .flat_map(|b| &listing.instructions[b.instructions.clone()])
                {
                    if let emulator_shader::maxwell::Instr::Ipa { attr, mode, .. } = op.instr {
                        inputs.insert(match attr {
                            0x7c if dead.as_ref().is_some_and(|d| d.contains(at)) => "dead-w-read",
                            0x7c => "retained-w-read",
                            0x70 | 0x74 => "reads-pixel-xy",
                            0x80..=0x27c if mode == 1 => "reads-scaled-varying",
                            0x80..=0x27c => "reads-varying",
                            0x64 => "reads-layer",
                            _ => "reads-other",
                        });
                    }
                }
            }
            if let (1, Ok(g)) = (slot, &graph) {
                for (_, d) in g
                    .blocks
                    .values()
                    .flat_map(|block| &listing.instructions[block.instructions.clone()])
                {
                    if let emulator_shader::maxwell::Instr::VertexAttribute {
                        store: false,
                        attr,
                        count,
                        ..
                    } = d.instr
                    {
                        for lane in 0..count {
                            inputs.insert(match attr + 4 * u16::from(lane) {
                                0x2f8 => "uses-instance-id",
                                0x2fc => "uses-vertex-id",
                                0x80..=0x27c => "uses-generic",
                                _ => "uses-other",
                            });
                        }
                    }
                }
            }
            for (at, d) in &listing.instructions {
                if let emulator_shader::maxwell::Instr::TexOther { top } = d.instr {
                    if family(top) == "TXQ" {
                        let w = u64::from_le_bytes(code[*at..*at + 8].try_into().unwrap());
                        query_profile = Some(if (w >> 22) & 63 != 1 {
                            "query-other"
                        } else if (w >> 31) & 15 > 3 {
                            "query-extended"
                        } else if (w >> 8) & 255 != 255 {
                            "query-lod"
                        } else {
                            "query-encoding"
                        });
                    }
                }
                if let emulator_shader::maxwell::Instr::VertexAttribute {
                    store: true,
                    attr,
                    count,
                    ..
                } = d.instr
                {
                    for i in 0..count {
                        let a = attr + 4 * u16::from(i);
                        if (0x70..0x80).contains(&a) {
                            position_written |= 1 << ((a - 0x70) / 4);
                        }
                    }
                }
            }

            let exec = graph.as_ref().ok().map(|g| {
                emulator_shader::exec::run(
                    &listing,
                    g,
                    &Zeros,
                    emulator_shader::exec::State::default(),
                    1 << 20,
                )
                .map(|state| {
                    if slot == 1 {
                        wrote_layer = state.vertex_outputs.contains_key(&0x64);
                        position_mask = Some(
                            state
                                .vertex_outputs
                                .range(0x70..0x80)
                                .fold(0u8, |mask, (&a, _)| mask | (1 << ((a - 0x70) / 4))),
                        );
                    }
                })
            });
            let spirv = match (&graph, &sph) {
                (Ok(g), Some(h)) if h.is_vertex_program() => {
                    Some(emulator_shader::translate::translate_vertex(&listing, g, h))
                }
                (Ok(g), Some(h)) if h.kind() == emulator_shader::sph::Kind::Pixel => Some(
                    emulator_shader::translate::translate_fragment(&listing, g, h),
                ),
                _ => None,
            };
            programs.insert(
                key,
                ShaderRecord {
                    stage: if candidate {
                        "VertexCandidate"
                    } else {
                        STAGES[slot]
                    },
                    draws: 1,
                    query_profile,
                    position_mask,
                    wrote_layer,
                    inputs,
                    position_written,
                    header,
                    census: emulator_shader::census::scan(&code),
                    code_bytes: code.len(),
                    decoded: listing.instructions.len(),
                    zero_words: listing.zero_words,
                    undecoded: listing.unsupported_count,
                    first_undecoded: listing.unsupported,
                    cfg: graph.map(|g| g.blocks.len()),
                    forms: forms(&listing, &code),
                    exec,
                    spirv,
                    sph,
                    undecoded_examples: listing.undecoded_examples,
                },
            );
        });
    }
    outcome
}

/// Programs seen at refused draws on this thread, keyed by GPU address.
pub fn shader_census() -> Vec<(u64, ShaderRecord)> {
    PROGRAMS.with(|p| p.borrow().iter().map(|(k, v)| (k.0, v.clone())).collect())
}

/// Pipeline slot control words seen at census points: (slot, control, offset set) -> count.
pub fn pipeline_slots() -> Vec<((u8, Option<u32>, bool), usize)> {
    SLOTS.with(|s| s.borrow().iter().map(|(k, v)| (*k, *v)).collect())
}

/// Inspect only programs named at this draw, before scanning later commands.
pub(crate) fn first_draw_profile(
    region: u64,
    pipeline: &[[Option<u32>; 3]; 6],
    counts: &mut BTreeMap<&'static str, usize>,
) {
    PROGRAMS.with(|records| {
        let records = records.borrow();
        for slot in [1usize, 5] {
            let Some(base) =
                pipeline[slot][1].and_then(|offset| region.checked_add(u64::from(offset)))
            else {
                continue;
            };
            let candidate = slot == 1
                && pipeline[slot][0].is_none()
                && pipeline[slot][2].is_some_and(|n| (1..=255).contains(&n));
            if !candidate && pipeline[slot][0].is_none_or(|v| v & 1 == 0) {
                continue;
            }
            if let Some(r) = records.get(&(base, slot, candidate)) {
                if let Some(header) = r.sph {
                    if slot == 1 && header.is_vertex_program() {
                        if header.exports_layer() {
                            counts.insert("vertex-exports-layer", 1);
                        }
                        if header.words[13] & (1 << 10) != 0 {
                            counts.insert("vertex-exports-viewport", 1);
                        }
                    }
                    if let Some(mask) = header.vertex_position_mask() {
                        counts.insert("declared-position-lanes", mask.count_ones() as usize);
                    }
                    if let Some(outputs) = header.fragment_outputs() {
                        counts.insert("fragment-color-components", outputs.colors.len());
                        if outputs.depth.is_some() {
                            counts.insert("fragment-depth", 1);
                        }
                    }
                }
                if let Err(emulator_shader::cfg::CfgError::Undecoded { word, .. }) = r.cfg {
                    let name = family((word >> 48) as u16);
                    counts.insert(name, 1);
                    if name == "F2F" {
                        counts.insert(
                            match (word >> 8) & 15 {
                                6 => "half-to-float",
                                9 => "float-to-half",
                                10 => "float-to-float",
                                _ => "other-conversion",
                            },
                            1,
                        );
                    }
                }
                if slot == 1 || slot == 5 {
                    for &label in &r.inputs {
                        counts.insert(label, 1);
                    }
                }
                if r.wrote_layer {
                    counts.insert("probe-wrote-layer", 1);
                }
                if let Some(mask) = r.position_mask {
                    counts.insert("first-probe-position-lanes", mask.count_ones() as usize);
                    counts.insert(
                        match mask {
                            3 => "position-xy",
                            12 => "position-zw",
                            15 => "position-full",
                            _ => "position-other",
                        },
                        1,
                    );
                    counts.insert(
                        "static-position-lanes",
                        r.position_written.count_ones() as usize,
                    );
                }
                if let Some(Err(emulator_shader::exec::ExecError::Unsupported {
                    instr: emulator_shader::maxwell::Instr::TexOther { top },
                    ..
                })) = &r.exec
                {
                    counts.insert(family(*top), 1);
                }
                if let Some(Err(emulator_shader::exec::ExecError::Unsupported {
                    instr:
                        emulator_shader::maxwell::Instr::Ipa {
                            mode,
                            sample,
                            index,
                            ..
                        },
                    ..
                })) = &r.exec
                {
                    counts.insert(
                        if *index != 255 {
                            "indexed-ipa"
                        } else if *sample == 2 {
                            "offset-ipa"
                        } else if *mode == 3 {
                            "sc-ipa"
                        } else {
                            "other-ipa"
                        },
                        1,
                    );
                }
                let label = match (slot, &r.spirv) {
                    (1, Some(Ok(_))) => "first-vertex-emitted",
                    (
                        1,
                        Some(Err(emulator_shader::translate::TranslateError::Attribute { .. })),
                    ) => "first-vertex-attribute",
                    (1, Some(Err(emulator_shader::translate::TranslateError::Outputs))) => {
                        "first-vertex-position"
                    }
                    (1, _) => "first-vertex-blocked",
                    (
                        _,
                        Some(Err(emulator_shader::translate::TranslateError::Attribute {
                            attr,
                            ..
                        })),
                    ) => match attr {
                        0x70..=0x7c => "fragment-coordinates",
                        0x80..=0x27c => "fragment-interpolation-conflict",
                        0x060 => "primitive-id",
                        0x064 => "layer",
                        0x068 => "viewport",
                        0x06c => "point-size",
                        0x3fc => "front-face",
                        0x2e0..=0x2fc => "system-c",
                        0x280..=0x2df => "color-or-clip",
                        0x300..=0x39f => "fixed-texture",
                        0x3a0..=0x3fb => "system-d",
                        0x000..=0x05f => "system-a",
                        _ => "fragment-special-input",
                    },
                    (_, Some(Ok(_))) => "first-fragment-emitted",
                    (_, _) => "first-fragment-blocked",
                };
                counts.insert(label, 1);
            }
        }
    })
}

fn family(top: u16) -> &'static str {
    emulator_shader::census::identify(u64::from(top) << 48).unwrap_or("unclassified")
}

/// Aggregate probe results without cloning captured programs or exporting addresses.
pub fn shader_summary() -> BTreeMap<(&'static str, &'static str), usize> {
    PROGRAMS.with(|records| {
        let mut programs = std::collections::BTreeMap::new();
        for r in records.borrow().values() {
            use emulator_shader::{exec::ExecError, translate::TranslateError};
            if let Some(label) = r.query_profile {
                *programs.entry((r.stage, label)).or_insert(0usize) += 1;
            }
            let status = match (&r.cfg, &r.exec) {
                (_, Some(Err(ExecError::Texture { .. }))) => "texture",
                (_, Some(Err(ExecError::StepBudget))) => "budget",
                (_, Some(Err(ExecError::Unsupported { instr, .. }))) => match instr {
                    emulator_shader::maxwell::Instr::TexOther { top } => family(*top),
                    emulator_shader::maxwell::Instr::Tex { .. } => "texture-mode",
                    emulator_shader::maxwell::Instr::Texs { .. } => "texture-scalar",
                    emulator_shader::maxwell::Instr::Xmad { .. } => "xmad-mode",
                    emulator_shader::maxwell::Instr::Ipa { .. } => "ipa-mode",
                    _ => "unsupported",
                },
                (Ok(_), Some(Ok(()))) => "zero-input-exit",
                (Ok(_), _) => "cfg-ok-exec-blocked",
                (Err(emulator_shader::cfg::CfgError::Undecoded { word, .. }), _) => {
                    emulator_shader::census::identify(*word).unwrap_or("unknown-op")
                }
                _ => "cfg-failed",
            };
            *programs.entry((r.stage, status)).or_insert(0usize) += 1;
            // Independent of the zero-input path. Translation visits both sides of branches.
            let translation = match &r.spirv {
                Some(Ok(_)) => "spirv-emitted",
                Some(Err(TranslateError::Outputs)) => "spirv-output-layout",
                Some(Err(TranslateError::Attribute { .. })) => "spirv-attribute",
                Some(Err(TranslateError::Unsupported { .. })) => "spirv-unsupported",
                Some(Err(_)) => "spirv-other",
                None => continue,
            };
            *programs.entry((r.stage, translation)).or_insert(0usize) += 1;
        }

        programs
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use emulator_memory::{AddressSpace, Permissions};
    #[test]
    fn id_probe_requires_real_inputs_and_consistent_layers() {
        let launch = TriangleIds {
            first: 0,
            instance: 0,
        };
        let load = 0xefd8_7f80_0007_ff00u64;
        let store = 0xeff0_7f80_0007_ff00u64;
        let ids = load | (0x2f8 << 20) | (1 << 47);
        let xy = store | (0x70 << 20) | (1 << 47);
        let layer = store | (0x64 << 20);
        let exit = 0xe30000000007000fu64;
        let probe = |input, output| {
            let code = [0, input, xy, output, 0, exit, 0, 0]
                .into_iter()
                .flat_map(u64::to_le_bytes)
                .collect::<Vec<_>>();
            let listing = emulator_shader::maxwell::list(&code);
            probe_ids(
                &mut Default::default(),
                launch,
                &|_| true,
                &listing,
                &emulator_shader::cfg::build(&listing).unwrap(),
                &|_, _| None,
            )
        };
        // Split the two low vertex ID bits across the X and Y lanes.
        // Instance ID stays in R0 for the layer store.
        let and = |mask: u64, dst: u64| (1 << 58) | (mask << 20) | (7 << 16) | (1 << 8) | dst;
        let code = [0, ids, and(1, 2), and(2, 3), 0, xy | 2, layer, exit]
            .into_iter()
            .flat_map(u64::to_le_bytes)
            .collect::<Vec<_>>();
        let listing = emulator_shader::maxwell::list(&code);
        let graph = emulator_shader::cfg::build(&listing).unwrap();
        assert_eq!(
            probe_ids(
                &mut Default::default(),
                launch,
                &|_| true,
                &listing,
                &graph,
                &|_, _| None
            ),
            Ok(0)
        );
        for (limit, expected) in [(3, Err("id-probe-invalid-layer")), (4, Ok(3))] {
            let other = TriangleIds {
                first: 1,
                instance: 3,
            };
            assert_eq!(
                probe_ids(
                    &mut Default::default(),
                    other,
                    &|slice| slice < limit,
                    &listing,
                    &graph,
                    &|_, _| { None }
                ),
                expected
            );
        }
        assert_eq!(probe(ids, layer), Err("id-probe-degenerate"));
        assert_eq!(probe(ids, layer | 1), Err("id-probe-mixed-layer"));
        assert_eq!(
            probe(load | (0x80 << 20), layer),
            Err("id-probe-needs-attribute")
        );
    }

    #[test]
    fn pixel_center_interpolates_reciprocal_w_and_generic_over_w() {
        let mut vertices = [
            (-1f32, -1f32, 1f32, 2f32),
            (2., -2., 2., 4.),
            (-4., 4., 4., 8.),
        ]
        .map(|(x, y, w, v)| {
            BTreeMap::from([
                (0x70, x.to_bits()),
                (0x74, y.to_bits()),
                (0x7c, w.to_bits()),
                (0x80, v.to_bits()),
            ])
        });
        let viewport = [1., 1., 0.5, 1., 1., 0.25];
        let sample = Perspective::at_pixel(&vertices, viewport, [0, 0]).unwrap();
        // Screen weights 1/2, 1/4, 1/4. Reciprocal W is 11/16.
        assert_eq!(sample.interpolate(0x7c), Some(0.6875f32.to_bits()));
        assert_eq!(sample.interpolate(0x80), Some(2f32.to_bits()));
        assert_eq!(sample.interpolate(0x84), None);
        assert_eq!(sample.interpolate(0x78), None);
        for (v, z) in vertices.iter_mut().zip([0f32, 1., 4.]) {
            v.insert(0x78, z.to_bits());
        }
        let sample = Perspective::at_pixel(&vertices, viewport, [0, 0]).unwrap();
        // NDC depth = 0.5*0 + 0.25*0.5 + 0.25*1, then viewport.
        assert_eq!(sample.interpolate(0x78), Some(0.4375f32.to_bits()));
        let mut reversed = viewport;
        reversed[2] = -1.;
        reversed[5] = 1.;
        let sample = Perspective::at_pixel(&vertices, reversed, [0, 0]).unwrap();
        assert_eq!(sample.interpolate(0x78), Some(0.625f32.to_bits()));
        reversed[5] = f32::NAN;
        assert!(Perspective::at_pixel(&vertices, reversed, [0, 0]).is_none());
        assert!(Perspective::at_pixel(&vertices, viewport, [1, 1]).is_none());
        assert!(Perspective::at_pixel(&vertices, [0.; 6], [0, 0]).is_none());
        vertices[1].remove(&0x7c);
        assert!(Perspective::at_pixel(&vertices, viewport, [0, 0]).is_none());
        for w in [0f32, -1., f32::NAN, f32::INFINITY] {
            vertices[1].insert(0x7c, w.to_bits());
            assert!(Perspective::at_pixel(&vertices, viewport, [0, 0]).is_none());
        }
    }

    #[test]
    fn flat_fragment_requires_declared_output_and_real_interpolation() {
        use emulator_shader::exec::Environment;
        let input = FlatLayer {
            perspective: None,
            pixel: [3, 5],
            layer: 1,
            read: &|_, _| None,
        };
        for (attr, expected) in [(0x70, 3.5f32), (0x74, 5.5)] {
            assert_eq!(
                input.interpolation(attr, false, false),
                Some(expected.to_bits())
            );
            assert_eq!(input.interpolation(attr, true, false), None);
            assert_eq!(input.interpolation(attr, false, true), None);
        }
        for attr in [0x78, 0x7c, 0x80] {
            assert_eq!(input.interpolation(attr, false, false), None);
        }
        let mut h = emulator_shader::sph::Header { words: [0; 20] };
        h.words[0] = 0x62;
        h.words[18] = 1;
        let probe = |attr: u64, layer: u32, header: &emulator_shader::sph::Header| {
            let flat = 0xe080_0000_0007_ff00u64 | (0xff << 39) | (7 << 47) | (0xff << 20);
            let code = [0, flat | (attr << 28), 0xe30000000007000f, 0]
                .into_iter()
                .flat_map(u64::to_le_bytes)
                .collect::<Vec<_>>();
            let listing = emulator_shader::maxwell::list(&code);
            let graph = emulator_shader::cfg::build(&listing).unwrap();
            probe_fragment(
                &FlatLayer {
                    pixel: [0, 0],
                    layer,
                    perspective: None,
                    read: &|_, _| None,
                },
                &listing,
                &graph,
                header,
            )
        };
        assert_eq!(probe(0x64, 3, &h), "flat-probe-finite-exit");
        assert_eq!(probe(0x64, f32::NAN.to_bits(), &h), "flat-probe-nonfinite");
        assert_eq!(probe(0x60, 3, &h), "flat-probe-needs-interpolant");
        h.words[18] = 16;
        assert_eq!(probe(0x64, 3, &h), "flat-probe-layout");
    }

    #[test]
    fn cached_program_rechecks_launch_and_links_only_valid_layers() {
        let mut cpu = AddressSpace::default();
        let mut bytes = vec![0u8; 512];
        let ids = 0xefd8_7f80_0007_ff00u64 | (0x2f8 << 20) | (1 << 47);
        let store = 0xeff0_7f80_0007_ff00u64;
        let xy = store | (0x70 << 20) | (1 << 47) | 2;
        let layer = store | (0x64 << 20);
        let exit = 0xe30000000007000fu64;
        let and = |mask: u64, dst: u64| (1 << 58) | (mask << 20) | (7 << 16) | (1 << 8) | dst;
        let flat =
            0xe080_0000_0007_ff00u64 | (0xff << 39) | (7 << 47) | (0xff << 20) | (0x64 << 28);
        for (offset, word) in [(0, 0x461u32), (52, 0x3200), (256, 0x62), (328, 1)] {
            bytes[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        }
        for (start, words) in [
            (80, &[0, ids, and(1, 2), and(2, 3), 0, xy, layer, exit][..]),
            (144, &[0, emulator_shader::census::SELF_BRANCH, 0, 0][..]),
            (336, &[0, flat, exit, 0][..]),
        ] {
            for (dst, word) in bytes[start..].chunks_exact_mut(8).zip(words) {
                dst.copy_from_slice(&word.to_le_bytes());
            }
        }
        cpu.map(0x2000, bytes, Permissions::READ_WRITE).unwrap();
        let mut gpu = GpuAddressSpace::new(512).unwrap();
        gpu.map(
            GpuVa(0x2000),
            cpu.pin(0x2000, 512, Permissions::READ).unwrap(),
        )
        .unwrap();
        let mut stages = [[None; 3]; 6];
        stages[1] = [Some(0x11), Some(0), Some(4)];
        stages[5] = [Some(0x51), Some(256), Some(1)];
        let run = |instance| {
            record(
                &gpu,
                0x2000,
                &stages,
                None,
                Some(TriangleIds { first: 0, instance }),
                &|slice| slice < 2,
                &|_, _, _| None,
            )
        };
        assert_eq!(
            run(1),
            [
                Some("id-probe-layered-triangle"),
                Some("flat-probe-finite-exit"),
                None,
                Some("vertex-no-clip-distances"),
                None
            ]
        );
        assert_eq!(
            run(2),
            [
                Some("id-probe-invalid-layer"),
                None,
                None,
                Some("vertex-no-clip-distances"),
                None
            ]
        );
        // Replace the flat read with a live reciprocal W read. The test
        // triangle has tiny nonzero XY, so place the center on vertex 0.
        let ipa = 0xe003ff800ff7ff00u64 | (0x7c << 28);
        cpu.write(0x2000 + 344, &ipa.to_le_bytes()).unwrap();
        let probe = record(
            &gpu,
            0x2000,
            &stages,
            Some([1e38, 1e38, 1., 0.5, 0.5, 0.]),
            Some(TriangleIds {
                first: 0,
                instance: 1,
            }),
            &|slice| slice < 2,
            &|_, _, _| None,
        );
        assert_eq!(probe[1], Some("flat-probe-needs-reciprocal-w"));
        assert_eq!(probe[4], Some("trial-xy-z0-w1-finite"));
        assert_eq!(run(1)[1], Some("flat-probe-needs-reciprocal-w"));
    }

    #[test]
    fn optional_vertex_header_is_diagnostic_only_and_does_not_hide_explicit_binds() {
        let mut cpu = AddressSpace::default();
        let mut bytes = vec![0u8; 256];
        bytes[..4].copy_from_slice(&0x461u32.to_le_bytes());
        bytes[88..96].copy_from_slice(&0xe30000000007000fu64.to_le_bytes());
        cpu.map(0x1000, bytes, Permissions::READ_WRITE).unwrap();
        let mut gpu = GpuAddressSpace::new(256).unwrap();
        gpu.map(
            GpuVa(0x1000),
            cpu.pin(0x1000, 256, Permissions::READ).unwrap(),
        )
        .unwrap();
        let mut stages = [[None; 3]; 6];
        for (control, gprs) in [(Some(0), Some(1)), (None, None), (None, Some(256))] {
            stages[1] = [control, Some(0), gprs];
            record(&gpu, 0x1000, &stages, None, None, &|_| false, &|_, _, _| {
                None
            });
        }
        assert!(shader_summary().is_empty());
        stages[1] = [None, Some(0), Some(2)];
        record(&gpu, 0x1000, &stages, None, None, &|_| false, &|_, _, _| {
            None
        });
        assert_eq!(stages[1][0], None);
        let mut profile = BTreeMap::new();
        first_draw_profile(0x1000, &stages, &mut profile);
        assert_eq!(profile["first-probe-position-lanes"], 0);
        assert_eq!(profile["first-vertex-position"], 1);
        stages[1][0] = Some(0);
        profile.clear();
        first_draw_profile(0x1000, &stages, &mut profile);
        assert!(profile.is_empty());
        stages[1][0] = Some(0x11);
        record(&gpu, 0x1000, &stages, None, None, &|_| false, &|_, _, _| {
            None
        });
        let summary = shader_summary();
        for label in ["VertexCandidate", "VertexB"] {
            assert_eq!(summary[&(label, "zero-input-exit")], 1);
            assert_eq!(summary[&(label, "spirv-output-layout")], 1);
        }
    }
}
