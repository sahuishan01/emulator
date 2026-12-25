//! Bounded procedural triangles with shader-selected render target slices.
use crate::{ColorClear, ExecutionError as E, GpuAddressSpace, GpuMemoryRange, GpuVa};
use emulator_shader::{
    cfg::{build, Cfg},
    maxwell::{list, Listing},
    sph::Header,
};
use std::collections::BTreeMap;

/// Procedural vertices have no array input.
struct VertexIds<'a> {
    input: Option<&'a dyn Fn(u32, u16) -> Option<u32>>,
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
            0x80..=0x27c => (self.input?)(self.vertex, attr),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct TriangleIds {
    pub first: u32,
    pub instance: u32,
}

pub(crate) fn probe_ids(
    exports: &mut [BTreeMap<u16, u32>; 3],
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
        read,
    )
}

fn procedural_vertices(
    exports: &mut [BTreeMap<u16, u32>; 3],
    launch: TriangleIds,
    indexed: Option<([u32; 3], &dyn Fn(u32, u16) -> Option<u32>)>,
    valid_layer: Option<&dyn Fn(u32) -> bool>,
    listing: &Listing,
    graph: &Cfg,
    read: &dyn Fn(u8, u32) -> Option<u32>,
) -> Result<u32, &'static str> {
    use emulator_shader::exec::{run, ExecError, State};
    let mut xy = [[0f64; 2]; 3];
    let mut layer = None;
    for (vertex, point) in xy.iter_mut().enumerate() {
        let ids = VertexIds {
            read,
            input: indexed.map(|(_, f)| f),
            vertex: indexed.map_or_else(
                || launch.first + vertex as u32,
                |(indices, _)| indices[vertex],
            ),
            instance: launch.instance,
        };
        let state = match run(listing, graph, &ids, State::default(), 4096) {
            Ok(state) => state,
            Err(ExecError::Constant { .. }) => return Err("id-probe-needs-constant"),
            Err(ExecError::Attribute { .. }) => return Err("id-probe-needs-attribute"),
            Err(_) => return Err("id-probe-blocked"),
        };
        let outputs = &state.vertex_outputs;
        let slice = match (valid_layer, outputs.get(&0x64)) {
            (None, None) => 0,
            (None, Some(_)) => return Err("unexpected-layer"),
            (Some(_), None) => return Err("id-probe-no-layer"),
            (Some(check), Some(&slice)) if check(slice) => slice,
            _ => return Err("id-probe-invalid-layer"),
        };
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
pub(crate) struct Perspective<'a> {
    exports: &'a [BTreeMap<u16, u32>; 3],
    weights: [f64; 3],
    depth_transform: [f64; 2],
}
// Compute the projection once per triangle. A failed projection must
// remain distinguishable from a pixel outside a valid primitive.
struct Projection {
    xy: [[f64; 2]; 3],
    divisor: [f64; 3],
    inclusive: [bool; 3],
    depth_transform: [f64; 2],
}
fn edge(a: [f64; 2], b: [f64; 2], p: [f64; 2]) -> f64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}
impl Projection {
    fn new(exports: &[BTreeMap<u16, u32>; 3], viewport: [f32; 6]) -> Option<Self> {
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
            xy,
            divisor,
            inclusive,
            depth_transform: [sz, oz],
        })
    }
    fn sample<'a>(
        &self,
        exports: &'a [BTreeMap<u16, u32>; 3],
        pixel: [u32; 2],
        top_left: bool,
    ) -> Option<Perspective<'a>> {
        let [a, b, c] = self.xy;
        let p = pixel.map(|v| f64::from(v) + 0.5);
        let mut weights = [edge(b, c, p), edge(c, a, p), edge(a, b, p)];
        for (i, w) in weights.iter_mut().enumerate() {
            *w /= self.divisor[i];
            if !w.is_finite() || *w < 0. || (top_left && *w == 0. && !self.inclusive[i]) {
                return None;
            }
        }
        Some(Perspective {
            exports,
            weights,
            depth_transform: self.depth_transform,
        })
    }
}
impl<'a> Perspective<'a> {
    pub(crate) fn at_pixel(
        exports: &'a [BTreeMap<u16, u32>; 3],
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
pub(crate) struct FlatLayer<'a> {
    pub(crate) global: Option<&'a dyn Fn(u64, usize) -> Option<[u8; 16]>>,
    pub(crate) maximum: Option<&'a dyn Fn(u32, [u32; 3], u32) -> bool>,
    pub(crate) store: Option<&'a dyn Fn(u32, [u32; 3], [u32; 4]) -> bool>,
    pub(crate) prepare: Option<&'a dyn Fn(&crate::fragment_texture::Image) -> Option<()>>,
    pub(crate) textures:
        Option<&'a dyn Fn(u16, Option<u32>) -> Option<std::rc::Rc<crate::fragment_texture::Image>>>,
    pub(crate) perspective: Option<Perspective<'a>>,
    pub(crate) pixel: [u32; 2],
    pub(crate) layer: u32,
    pub(crate) primitive: Option<u32>,
    pub(crate) read: &'a dyn Fn(u8, u32) -> Option<u32>,
}
impl emulator_shader::exec::Environment for FlatLayer<'_> {
    fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
        (self.global?)(address, size)
    }
    fn max_array_2d(&self, h: u32, c: [u32; 3], v: u32) -> bool {
        self.maximum.is_some_and(|f| f(h, c, v))
    }
    fn store_array_2d(&self, h: u32, c: [u32; 3], v: [u32; 4]) -> bool {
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
        Some((self.textures?)(h, None)?.level(lod)?.size())
    }
    fn texture_2d(&self, h: u16, x: f32, y: f32, lod: f32, offset: [i32; 2]) -> Option<[f32; 4]> {
        (self.textures?)(h, None)?
            .sample_with([x, y], offset, lod, self.prepare?)
            .or_else(|| {
                if trial() {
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
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (self.read)(bank, offset)
    }
    fn attribute(&self, _: u16) -> Option<u32> {
        None
    }
    fn interpolation(&self, attr: u16, flat: bool, centroid: bool) -> Option<u32> {
        // In this single-sample raster path a covered center is the
        // only sample available for centroid interpolation.
        let centroid = centroid && self.primitive.is_none();
        match (attr, flat, centroid) {
            (0x60, true, false) => self.primitive,
            (0x80..=0x27c, true, false) if attr % 4 == 0 => {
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
    static TRIAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STATS: std::cell::RefCell<BTreeMap<&'static str,usize>> = const { std::cell::RefCell::new(BTreeMap::new()) };
}

/// Only for explicitly requested headless experiments. Never affects Android.
pub fn experimental_layered<T>(run: impl FnOnce() -> T) -> T {
    layered_policy(false, run)
}
pub fn layered_policy<T>(robust: bool, run: impl FnOnce() -> T) -> T {
    struct Restore(bool, bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            TRIAL.set(self.0);
            ROBUST_ARRAY.set(self.1);
        }
    }
    let _restore = Restore(TRIAL.replace(true), ROBUST_ARRAY.replace(robust));
    STATS.with_borrow_mut(|s| s.clear());
    run()
}
pub fn layered_stats() -> BTreeMap<&'static str, usize> {
    STATS.with_borrow(Clone::clone)
}
pub(crate) fn note(key: &'static str) {
    STATS.with_borrow_mut(|s| *s.entry(key).or_default() += 1);
}
pub(crate) fn trial() -> bool {
    TRIAL.get()
}

pub(crate) struct Raster {
    pub gequal: bool,
    pub blended: Vec<(u64, Vec<u8>, crate::blend::Blend)>,
    pub maxima: crate::surface::Maxima,
    pub surface_writes: bool,
    pub passed: u64,
    pub depth: bool,
    pub pixel_bytes: usize,
    pub packed_shift: Option<u32>,
    pub runs: Vec<(u64, Vec<u8>)>,
    pub pins: Vec<GpuMemoryRange>,
}

fn program(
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
            let mut listing = list(&code);
            // A disabled predicate suppresses the entire instruction. A
            // live unimplemented condition must trap, never fall through.
            if trial() && h.kind() == emulator_shader::sph::Kind::Pixel {
                use emulator_shader::maxwell::Instr;
                for (_, d) in &mut listing.instructions {
                    if !d.guard.is_always() && matches!(d.instr,Instr::Bra{cc,..} if cc!=15) {
                        d.instr = Instr::GuardedFault;
                    }
                }
            }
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
                return Err(match result.unwrap_err() {
                    Undecoded { offset, .. } | BadTarget { target: offset, .. } => {
                        if let Some(bytes) = code.get(offset..).and_then(|b| b.get(..8)) {
                            let word = u64::from_le_bytes(bytes.try_into().unwrap());
                            note(
                                emulator_shader::census::identify(word).unwrap_or("unknown-family"),
                            );
                            match emulator_shader::census::identify(word) {
                                Some("LOP3") => "blocked-lop3",
                                Some("I2I") => "blocked-i2i",
                                Some("F2I") => "blocked-f2i",
                                Some("BFE") => "blocked-bfe",
                                Some("IMNMX") => "blocked-imnmx",
                                Some("XMAD") => "blocked-xmad",
                                Some("ST") => "blocked-store",
                                _ => "shader-undecoded",
                            }
                        } else {
                            "shader-target"
                        }
                    }
                    ConditionCode { .. } => "shader-cc",
                    StackMismatch { .. } => "shader-join",
                    SyncWithoutSsy { .. } => "shader-sync",
                    SsyTooDeep { .. } => "shader-stack",
                    EmptyProgram => "shader-empty",
                    FallsOffEnd { .. } => "shader-fallthrough",
                });
            }
        }
    }
    Err("shader-budget")
}

pub(crate) fn raster(
    space: &GpuAddressSpace,
    addresses: [u64; 2],
    ids: TriangleIds,
    indexed: Option<([u32; 3], &dyn Fn(u32, u16) -> Option<u32>)>,
    viewport: [f32; 6],
    cull: Option<(u32, u32)>,
    blend: Option<crate::blend::Blend>,
    depth: Option<crate::depth::FragmentDepth>,
    test: Option<&crate::depth::DepthTest>,
    single_slice: bool,
    secondary: Option<(u8, ColorClear, Option<crate::blend::Blend>)>,
    masked_rect: Option<[u32; 4]>,
    primitive: u32,
    pools: [[Option<u32>; 3]; 2],
    memory: &crate::fragment_texture::Read<'_>,
    prepare: &dyn Fn(&crate::fragment_texture::Image) -> Option<()>,
    capture: &dyn Fn(
        u16,
        bool,
        Option<u32>,
    ) -> Result<std::rc::Rc<crate::fragment_texture::Image>, &'static str>,
    target: impl Fn(u32) -> Result<ColorClear, E>,
    read: &dyn Fn(u8, u8, u32) -> Option<u32>,
) -> Result<Raster, &'static str> {
    let mut pins = vec![];
    let (vh, vs, vg) = program(space, addresses[0], &mut pins)?;
    let mask = emulator_shader::translate::validate_vertex_exports(&vs, &vg, &vh)
        .map_err(|_| "vertex-interface")?;
    if vh.words[13] & (1 << 10) != 0 {
        return Err("layer-interface");
    }
    let mut exports = Default::default();
    let valid = |s| {
        if depth.is_some() {
            s == 0
        } else {
            target(s).is_ok()
        }
    };
    let layer = procedural_vertices(
        &mut exports,
        ids,
        indexed,
        if vh.exports_layer() {
            Some(&valid)
        } else {
            None
        },
        &vs,
        &vg,
        &|b, o| read(0, b, o),
    )?;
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
    if mask == 3 && trial() {
        note("assumed-z0-w1");
        for v in &mut exports {
            v.insert(0x78, 0f32.to_bits());
            v.insert(0x7c, 1f32.to_bits());
        }
    } else if mask != 15 {
        return Err("partial-position");
    }
    for v in &exports {
        let z = f32::from_bits(*v.get(&0x78).ok_or("missing-z")?);
        let w = f32::from_bits(*v.get(&0x7c).ok_or("missing-w")?);
        if !(0.0..=w).contains(&z) || w <= 0. || !w.is_normal() {
            return Err("clip-depth");
        }
    }
    if let Some((front, mode)) = cull {
        let [a, b, c] = exports.each_ref().map(|v| {
            let w = f64::from(f32::from_bits(v[&0x7c]));
            [0x70, 0x74].map(|coord| f64::from(f32::from_bits(v[&coord])) / w)
        });
        let area = ((b[0] - a[0]) * (c[1] - a[1]) - (b[1] - a[1]) * (c[0] - a[0]))
            * f64::from(viewport[0])
            * f64::from(viewport[1]);
        if !area.is_normal() {
            return Err("orientation");
        }
        // Upper-left window origin. Positive signed area is clockwise.
        let facing = match front {
            0x900 => area > 0.,
            0x901 => area < 0.,
            _ => return Err("front-face"),
        };
        if match mode {
            0x404 => facing,
            0x405 => !facing,
            0x408 => true,
            _ => return Err("cull-mode"),
        } {
            note("culled");
            return Ok(Raster {
                gequal: indexed.is_some(),
                blended: Vec::new(),
                maxima: Default::default(),
                surface_writes: false,
                passed: 0,
                depth: depth.is_some(),
                pixel_bytes,
                packed_shift: depth.and_then(|z| z.shift),
                runs: Vec::new(),
                pins,
            });
        }
    }
    let (fh, mut fs, fg) = program(space, addresses[1], &mut pins)?;
    let has_store = masked && fh.words[0] & (1 << 16) != 0;
    if has_store
        && !fg
            .blocks
            .values()
            .flat_map(|b| &fs.instructions[b.instructions.clone()])
            .any(|(_, d)| {
                matches!(
                    d.instr,
                    emulator_shader::maxwell::Instr::SurfaceStore { .. }
                        | emulator_shader::maxwell::Instr::SurfaceMax { .. }
                )
            })
    {
        for (_, d) in fg
            .blocks
            .values()
            .flat_map(|b| &fs.instructions[b.instructions.clone()])
        {
            if let emulator_shader::maxwell::Instr::TexOther { top } = d.instr {
                note(
                    emulator_shader::census::identify((top as u64) << 48)
                        .unwrap_or("store-unknown"),
                );
            }
        }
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
    let mut handles = BTreeMap::new();
    for (_, decoded) in fg
        .blocks
        .values()
        .flat_map(|b| &fs.instructions[b.instructions.clone()])
    {
        use emulator_shader::maxwell::Instr;
        match decoded.instr {
            Instr::Texs {
                handle,
                kind: 1..=3,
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
            Instr::TexOther { top } => {
                note(
                    emulator_shader::census::identify((top as u64) << 48).unwrap_or("other-family"),
                );
                if top & 0xf600 == 0xd200 {
                    note(if top & 0x800 == 0 {
                        "half-load"
                    } else {
                        "full-load"
                    });
                    note(match (top >> 5) & 15 {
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
            }
            _ => {}
        }
    }
    if handles.len() > 16 {
        return Err("texture-count");
    }
    // Only executed operations can read a descriptor. The launch cache
    // keeps one immutable snapshot per handle across both triangles.
    let textures = |handle: u16, layer| {
        let sample = *handles.get(&handle)?;
        capture(handle, sample, layer).map_err(note).ok()
    };
    let layout = fh.fragment_outputs().ok_or("pixel-header")?;
    if layout.sample_mask.is_some() {
        return Err("pixel-sample-mask");
    }
    let test_only = indexed.is_some() && test.is_some() && depth.is_some();
    if test_only && layout.depth.is_some() {
        return Err("index-depth-export");
    }
    let fixed_depth = indexed.is_some() && depth.is_some() && layout.depth.is_none();
    if fixed_depth
        && (fh.kills_pixels() || fh.words[0] & (1 << 16) != 0 || !layout.colors.is_empty())
    {
        return Err("indexed-exports");
    }
    if !fixed_depth && layout.depth.is_some() != depth.is_some() {
        return Err("pixel-depth-layout");
    }
    if layout
        .colors
        .iter()
        .any(|c| c.target != 0 && secondary.is_none_or(|(slot, _, _)| slot != c.target))
    {
        return Err("pixel-mrt");
    }
    // Draw planning requires every routed color attachment to be disabled
    // for this depth-only path. Color exports still consume registers before
    // the depth result, but cannot write any color bytes.
    if depth.is_some() && !layout.colors.is_empty() {
        note("unbound-color-exports");
    }
    let channels = if masked || fixed_depth {
        0
    } else {
        match color.map(|s| s.format) {
            None | Some(crate::R16_FLOAT | crate::R8_UNORM) => 1,
            Some(crate::RGB11_FLOAT) if blend.is_some_and(|b| b.needs_alpha()) => 4,
            Some(crate::RGB11_FLOAT) => 3,
            Some(crate::RGBA8_UNORM | crate::BGRA8_UNORM) => 4,
            _ => return Err("format"),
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
    let mut second_results = [0usize; 4];
    let mut second_channels = 0;
    if let Some((slot, surface, plan)) = secondary {
        if surface.rect != rect || color.is_none() || layer != 0 {
            return Err("dual-rect");
        }
        second_channels = match surface.format {
            crate::RGB11_FLOAT if plan.is_some_and(|b| b.needs_alpha()) => 4,
            crate::R16_FLOAT | crate::R8_UNORM => 1,
            crate::RGB11_FLOAT => 3,
            crate::RGBA8_UNORM | crate::BGRA8_UNORM => 4,
            _ => return Err("dual-format"),
        };
        for (lane, out) in second_results[..second_channels].iter_mut().enumerate() {
            *out = layout
                .colors
                .iter()
                .find(|c| c.target == slot && c.component as usize == lane)
                .ok_or("dual-channel")?
                .register as usize;
        }
        note("dual-output");
    }
    let overwritten = emulator_shader::liveness::overwritten_inputs(&fs, &fg);
    for (at, d) in &mut fs.instructions {
        if overwritten.contains(at) {
            note("overwritten-ipa");
            d.instr = emulator_shader::maxwell::Instr::Nop;
        }
    }
    if let Some(dead) = emulator_shader::liveness::dead_interpolants(&fs, &fg, &layout) {
        for (at, op) in &mut fs.instructions {
            if dead.contains(at) {
                op.instr = emulator_shader::maxwell::Instr::Nop;
            }
        }
    }
    // Stage samples in linear order, then sort physical offsets
    // before coalescing. Nothing is published until the whole batch passes.
    let projection = Projection::new(&exports, viewport).ok_or("projection")?;
    let early = test.is_some()
        && fh.permits_depth_rejection()
        && fg
            .blocks
            .values()
            .flat_map(|b| &fs.instructions[b.instructions.clone()])
            .all(|(_, d)| {
                use emulator_shader::maxwell::Instr;
                match d.instr {
                    Instr::SurfaceStore { .. }
                    | Instr::SurfaceMax { .. }
                    | Instr::VertexAttribute { store: true, .. } => false,
                    Instr::TexOther { top } => {
                        matches!(top & 0xfff0, 0xe250 | 0xe2a0 | 0xe340)
                            || top & 0xff40 == 0xdf00
                            || top & 0xf600 == 0xd200
                    }
                    _ => true,
                }
            });
    if test.is_some() {
        note(if early {
            "early-depth-eligible"
        } else {
            "late-depth-required"
        });
    }
    let mut early_count = 0usize;
    let mut remaining = 128_000_000usize;
    let mut passed = 0;
    // Cache exact ranges only. The projected read callback pins the
    // backing and includes every load in launch feedback checks.
    let globals = std::cell::RefCell::new(BTreeMap::new());
    let global = |address, size| {
        let mut cache = globals.borrow_mut();
        if let Some(result) = cache.get(&(address, size)) {
            return Some(*result);
        }
        if cache.len() >= 4096 {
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
    };
    let mut second_samples = Vec::new();
    let mut samples = Vec::new();
    let mut blend_samples = Vec::new();
    let mut runs: Vec<(u64, Vec<u8>)> = vec![];
    for y in y0..y1 {
        for x in x0..x1 {
            let pixel = [x, y];
            let Some(sample) = projection.sample(&exports, pixel, true) else {
                continue;
            };
            let accepted = if let Some(test) = test {
                let z = sample.interpolate(0x78).ok_or("depth-interpolation")?;
                test.accepts(x, y, f32::from_bits(z))?
            } else {
                true
            };
            if early && !accepted {
                early_count += 1;
                continue;
            }
            let env = FlatLayer {
                global: Some(&global),
                maximum: if has_store { Some(&maximum) } else { None },
                store: if has_store { Some(&store) } else { None },
                textures: Some(&textures),
                primitive: Some(primitive),
                prepare: Some(prepare),
                pixel,
                layer,
                perspective: Some(sample),
                read: &|b, o| read(4, b, o),
            };
            let state = emulator_shader::exec::run_metered(
                &fs,
                &fg,
                &env,
                Default::default(),
                4096,
                &mut remaining,
            );
            if matches!(state, Err(emulator_shader::exec::ExecError::Discarded)) {
                if !fh.kills_pixels() {
                    return Err("undeclared-discard");
                }
                continue;
            }
            let state = state.map_err(|e| match e {
                emulator_shader::exec::ExecError::Texture { .. } => "pixel-texture",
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
                emulator_shader::exec::ExecError::StepBudget => "pixel-budget",
                emulator_shader::exec::ExecError::Unsupported { instr, .. } => match instr {
                    emulator_shader::maxwell::Instr::Xmad { cc: true, .. } => "pixel-xmad-cc",
                    emulator_shader::maxwell::Instr::Xmad { x: true, .. } => "pixel-xmad-carry",
                    emulator_shader::maxwell::Instr::Xmad { .. } => "pixel-xmad-csfu",
                    emulator_shader::maxwell::Instr::LoadGlobal { .. } => "pixel-global",
                    emulator_shader::maxwell::Instr::GuardedFault => "pixel-live-cc",
                    emulator_shader::maxwell::Instr::TexOther { top } => {
                        note("pixel-live-other");
                        emulator_shader::census::identify((top as u64) << 48)
                            .unwrap_or("pixel-texture-other")
                    }
                    emulator_shader::maxwell::Instr::Texs { .. } => "pixel-texs",
                    emulator_shader::maxwell::Instr::Tex { blod, .. } => [
                        "tex-implicit",
                        "tex-zero",
                        "tex-bias",
                        "tex-level",
                        "tex-reserved",
                        "tex-reserved",
                        "tex-lba",
                        "tex-lla",
                    ][blod as usize],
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
            if !accepted {
                continue;
            }
            passed += 1;
            if masked || test_only {
                continue;
            }
            let values = results.map(|r| state.registers[r]);
            if values[..channels]
                .iter()
                .any(|&v| !f32::from_bits(v).is_finite())
            {
                return Err("pixel-nonfinite");
            }
            if let Some(z) = depth {
                let value = if fixed_depth {
                    env.perspective
                        .as_ref()
                        .and_then(|s| s.interpolate(0x78))
                        .ok_or("index-z")?
                } else {
                    values[0]
                };
                if !(0.0..=1.0).contains(&f32::from_bits(value)) {
                    return Err("pixel-depth-range");
                }
                samples.push((z.address.0 + z.offset(x, y), value));
                continue;
            }
            if let Some((_, mut surface, plan)) = secondary {
                surface.color = second_results.map(|r| state.registers[r]);
                if surface.color[..second_channels]
                    .iter()
                    .any(|v| !f32::from_bits(*v).is_finite())
                {
                    return Err("dual-nonfinite");
                }
                let addr = surface
                    .address
                    .0
                    .checked_add(surface.draw_offset(x, y))
                    .ok_or("dual-address")?;
                if let Some(plan) = plan {
                    blend_samples.push((addr, surface.color, plan));
                } else {
                    second_samples.push((addr, surface.fragment_word().ok_or("dual-format")?));
                }
            }
            let mut surface = color.ok_or("target")?;
            surface.color = values;
            let addr = surface
                .address
                .0
                .checked_add(surface.draw_offset(x, y))
                .ok_or("address")?;
            if let Some(plan) = blend {
                blend_samples.push((addr, values, plan));
                continue;
            }
            samples.push((addr, surface.fragment_word().ok_or("format")?));
        }
    }
    if early_count != 0 && blend.is_none() {
        note(if samples.is_empty() {
            "depth-rejection-no-writes"
        } else {
            "depth-rejection-with-writes"
        });
    }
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
    let mut blended: Vec<(u64, Vec<u8>, crate::blend::Blend)> = Vec::new();
    blend_samples.sort_unstable_by_key(|s| s.0);
    for (addr, values, plan) in blend_samples {
        if blended
            .last()
            .is_none_or(|(a, b, p)| *p != plan || *a + b.len() as u64 / 4 != addr)
        {
            if blended.len() >= crate::methods::preparation_span_limit() {
                return Err("blend-run-limit");
            }
            blended.push((addr, vec![], plan));
        }
        blended
            .last_mut()
            .unwrap()
            .1
            .extend(values.into_iter().flat_map(u32::to_le_bytes));
    }
    for (mut samples, pixel_bytes) in [
        (samples, pixel_bytes),
        (
            second_samples,
            secondary.map_or(0, |(_, s, _)| s.pixel_bytes() as usize),
        ),
    ] {
        samples.sort_unstable_by_key(|s| s.0);
        for (addr, value) in samples {
            if runs.last().is_none_or(|(a, b)| *a + b.len() as u64 != addr) {
                if runs.len() >= crate::methods::preparation_span_limit() {
                    return Err("raster-run-limit");
                }
                runs.push((addr, vec![]));
            }
            runs.last_mut()
                .unwrap()
                .1
                .extend_from_slice(&value.to_le_bytes()[..pixel_bytes]);
        }
    }
    Ok(Raster {
        gequal: indexed.is_some(),
        blended,
        maxima,
        surface_writes: has_store || secondary.is_some(),
        passed,
        depth: depth.is_some(),
        pixel_bytes,
        packed_shift: depth.and_then(|z| z.shift),
        runs,
        pins,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn covered_center_and_flat_inputs_require_real_values() {
        use emulator_shader::exec::Environment;
        let exports = [(0., 0.), (4., 0.), (0., 4.)].map(|(x, y): (f32, f32)| {
            BTreeMap::from([
                (0x70, x.to_bits()),
                (0x74, y.to_bits()),
                (0x7c, 1f32.to_bits()),
                (0x80, x.to_bits()),
                (0x84, 42),
            ])
        });
        let input = FlatLayer {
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
            BTreeMap::from([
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
        let mut space = GpuAddressSpace::new(8192).unwrap();
        space
            .map(
                GpuVa(0x1000),
                cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap(),
            )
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
            let work = prepare(&writes).unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            assert_eq!(work.stats().drawn_bytes, 16);
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0);
            work.commit();
            assert_eq!(cpu.read_u32(0x1a00).unwrap(), 0x3c003c00);
            assert_eq!(cpu.read_u32(0x1800).unwrap(), 0);
            for (format, mask, expected) in [
                (crate::RGB11_FLOAT, 7, 0x3c0u32),
                (crate::RGBA8_UNORM, 15, 0xff),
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
                change(&mut wide, 0x1a00, 1);
                assert!(prepare(&wide).is_err());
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
                    assert!(prepare(&sparse).is_err());
                    cpu.write_u32(0x1000 + 328, 0x107).unwrap();
                    assert_eq!(prepare(&sparse).unwrap().stats().drawn_bytes, 48);
                    cpu.write_u32(0x1000 + 328, 0x17).unwrap();
                    let mut alias = dual.clone();
                    change(&mut alias, 0x844, 0x1800);
                    assert!(prepare(&alias).is_err());
                    let mut partial = dual.clone();
                    change(&mut partial, 0x1a04, 0);
                    assert!(prepare(&partial).is_err());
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
            assert_eq!(clipped.stats().drawn_bytes, 2);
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
                (0x1380, 1),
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
            assert_eq!(work.stats().drawn_bytes, 24);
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
            assert_eq!(cpu.read_u32(0x1804).unwrap(), original);
            cpu.write_u32(0x131c, 0).unwrap();
            cpu.write_u32(0x1308, 2 << 21).unwrap();
            cpu.write_u32(0x130c, 1).unwrap();
            cpu.write_u32(0x1304, 0x1c00).unwrap();
            prepare(&textured).unwrap().commit();
            assert_eq!(cpu.read_u32(0x1c00).unwrap(), 255);
            assert_eq!(cpu.read_u32(0x1804).unwrap(), 1f32.to_bits());
        });
    }
}
