//! Original bounded B197 triangle and captured vertex/index input preparation.
use crate::{
    clear::ColorRegisters, ColorClear, ExecutionError as E, GpuAddressSpace, GpuMemoryRange, GpuVa,
};
use emulator_memory::Access;
use emulator_shader::{
    batch::{lanes, Lanes, Mask, LANES},
    decode_program, emit, Program, Stage,
};
use std::collections::BTreeMap;
type RasterDepth = (Vec<Option<[u8; 4]>>, Vec<u32>, u64);

/// Owned host-independent draw. Captured inputs precede guest shader execution;
/// surface color is used only for the uniform fragment fast path.
#[derive(Clone, Debug)]
pub struct Draw {
    pub depth: Option<crate::DepthState>,
    pub surface: ColorClear,
    pub vertices: Vec<[u32; 4]>,
    pub varying_inputs: Vec<[u32; 4]>,
    pub indices: Option<IndexBuffer>,
    pub texture: Option<crate::SampledTexture>,
    pub vertex: Program,
    pub fragment: Program,
    pub vertex_spirv: Vec<u32>,
    pub fragment_spirv: Vec<u32>,
}
/// Guest elements are decoded without the base vertex. Vulkan may widen byte
/// elements to u16, but must retain their order and signed base vertex.
#[derive(Clone, Debug)]
pub struct IndexBuffer {
    pub element_bytes: u32,
    pub base_vertex: i32,
    pub values: Vec<u32>,
}
impl IndexBuffer {
    fn effective(&self) -> Result<Vec<usize>, E> {
        let max = match self.element_bytes {
            1 => 255,
            2 => 65535,
            4 => u32::MAX,
            _ => return Err(invalid()),
        };
        if self.values.is_empty() || self.values.len() > 96 || self.values.len() % 3 != 0 {
            return Err(invalid());
        }
        self.values
            .iter()
            .map(|v| {
                let effective = i64::from(*v) + i64::from(self.base_vertex);
                if *v > max || !(0..96).contains(&effective) {
                    return Err(invalid());
                }
                Ok(effective as usize)
            })
            .collect()
    }
}
#[derive(Clone, Copy, Debug)]
pub(crate) struct Command {
    word: u32,
    element_bytes: u32,
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Registers {
    pub(crate) depth: crate::depth::Registers,
    viewport: [Option<u32>; 6],
    swizzle: [Option<u32>; 16],
    base_instance: u32,
    clip: [Option<u32>; 4],
    stream: [Option<u32>; 4],
    limit: [Option<u32>; 2],
    attribute: Option<u32>,
    attribute1: Option<u32>,
    texture_mode: Option<u32>,
    sampler_binding: Option<u32>,
    bindless_bank: Option<u32>,
    texture_pools: [[Option<u32>; 3]; 2],
    region: [Option<u32>; 2],
    pipeline: [[Option<u32>; 3]; 6],
    disabled: [Option<u32>; 4],
    origin: Option<u32>,
    scale: Option<u32>,
    mask: Option<u32>,
    targets: Option<u32>,
    rt_layer: u32,
    index_range: [Option<u32>; 4],
    base_vertex: Option<u32>,
    restart: Option<u32>,
    // Extended Maxwell B197 3D state
    streams_ext: [[Option<u32>; 4]; 32],
    limits_ext: [[Option<u32>; 2]; 32],
    instanced: [Option<u32>; 32],
    per_target_blend: [[Option<u32>; 7]; 8],
    attributes_ext: [Option<u32>; 32],
    viewports_ext: [[Option<u32>; 6]; 16],
    scissors_ext: [[Option<u32>; 3]; 15],
    clips_ext: [[Option<u32>; 4]; 15],
    stencil_params: [Option<u32>; 8],
    blend_targets: [Option<u32>; 8],
    blend_equations: [Option<u32>; 8],
    semaphores: [Option<u32>; 6],
}
fn required(v: Option<u32>) -> Result<u32, E> {
    v.ok_or(E::UninitializedRegister)
}
fn invalid() -> E {
    E::UnsupportedDrawState
}
impl Registers {
    pub(crate) fn depth_clear(
        &self,
        color: &ColorRegisters,
        flags: u32,
    ) -> Result<crate::DepthClear, E> {
        self.depth.clear(color, flags)
    }
    /// None means method belongs to the color engine. A returned draw command
    /// encodes topology/count/first in the public BEGIN_END_INSTANCE_FIRST word.
    pub(crate) fn write(&mut self, offset: u32, data: u32) -> Result<Option<Option<Command>>, E> {
        if self.depth.write(offset, data) {
            return Ok(Some(None));
        }
        match offset {
            0x48..=0x5c => self.semaphores[((offset - 0x48) / 4) as usize] = Some(data),
            0xa00..=0xa14 => {
                self.viewport[((offset - 0xa00) / 4) as usize] = Some(data);
                self.viewports_ext[0][((offset - 0xa00) / 4) as usize] = Some(data);
            }
            0xa18..=0xbf8 if offset % 32 == 24 => {
                self.swizzle[((offset - 0xa18) / 32) as usize] = Some(data);
            }
            0xa18..=0xbf4 => {
                let vp = ((offset - 0xa00) / 32) as usize;
                let f = (((offset - 0xa00) % 32) / 4) as usize;
                if vp < 16 && f < 6 {
                    self.viewports_ext[vp][f] = Some(data);
                }
            }
            0xc00..=0xc0c => self.clip[((offset - 0xc00) / 4) as usize] = Some(data),
            0x1c00..=0x1c0c => {
                self.stream[((offset - 0x1c00) / 4) as usize] = Some(data);
                self.streams_ext[0][((offset - 0x1c00) / 4) as usize] = Some(data);
            }
            0x1c10..=0x1dfc => {
                let s = ((offset - 0x1c00) / 16) as usize;
                let f = (((offset - 0x1c00) % 16) / 4) as usize;
                if s < 32 && f < 4 {
                    self.streams_ext[s][f] = Some(data);
                }
            }
            0x1f00..=0x1f04 => {
                let lane = ((offset - 0x1f00) / 4) as usize;
                self.limit[lane] = Some(data);
                self.limits_ext[0][lane] = Some(data);
            }
            0x1f08..=0x1ffc => {
                let word = ((offset - 0x1f00) / 4) as usize;
                self.limits_ext[word / 2][word % 2] = Some(data);
            }
            0x1884..=0x18fc if data <= 1 => {
                self.instanced[((offset - 0x1880) / 4) as usize] = Some(data)
            }
            0x1e00..=0x1ef8 if offset % 32 != 28 => {
                let word = ((offset - 0x1e00) / 4) as usize;
                self.per_target_blend[word / 8][word % 8] = Some(data);
            }
            0x1160 => {
                self.attribute = Some(data);
                self.attributes_ext[0] = Some(data);
            }
            0x1164 => {
                self.attribute1 = Some(data);
                self.attributes_ext[1] = Some(data);
            }
            0x1168..=0x11dc => {
                let attr = ((offset - 0x1160) / 4) as usize;
                if attr < 32 {
                    self.attributes_ext[attr] = Some(data);
                }
            }
            0x1234 if data > 1 => return Err(invalid()),
            0x2608 if data > 31 => return Err(invalid()),
            0x1234 => self.sampler_binding = Some(data),
            0x2608 => self.bindless_bank = Some(data),
            0xf10 => self.texture_mode = Some(data),
            0x1574..=0x157c => self.texture_pools[0][((offset - 0x1574) / 4) as usize] = Some(data),
            0x155c..=0x1564 => self.texture_pools[1][((offset - 0x155c) / 4) as usize] = Some(data),
            0x1608..=0x160c => self.region[((offset - 0x1608) / 4) as usize] = Some(data),
            0x2000..=0x214c => {
                let slot = ((offset - 0x2000) / 64) as usize;
                let field = match (offset - 0x2000) % 64 {
                    0 => 0,
                    4 => 1,
                    12 => 2,
                    _ => return Ok(None),
                };
                self.pipeline[slot][field] = Some(data);
            }
            0x12cc => self.disabled[0] = Some(data), // depth test
            0x1360 => {
                self.disabled[1] = Some(data); // blend target 0
                self.blend_targets[0] = Some(data);
            }
            0x1364..=0x137c => {
                let target = ((offset - 0x1360) / 4) as usize;
                if target < 8 {
                    self.blend_targets[target] = Some(data);
                }
            }
            0x1300..=0x133c => {
                let eq = ((offset - 0x1300) / 8) as usize;
                if eq < 8 {
                    self.blend_equations[eq] = Some(data);
                }
            }
            0x1918 => self.disabled[2] = Some(data), // OGL cull
            0x1380 => self.disabled[3] = Some(data), // stencil test
            0x1384..=0x13a4 => {
                let param = ((offset - 0x1384) / 4) as usize;
                if param < 8 {
                    self.stencil_params[param] = Some(data);
                }
            }
            // This rasterizer only selects viewport zero. Retain the other
            // slots separately, leaving the reserved fourth scissor word invalid.
            0xc10..=0xcfc => {
                let index = (offset - 0xc10) as usize;
                self.clips_ext[index / 16][index % 16 / 4] = Some(data);
            }
            0xe10..=0xef8 if offset % 16 != 12 => {
                let index = (offset - 0xe10) as usize;
                self.scissors_ext[index / 16][index % 16 / 4] = Some(data);
            }
            0x13ac => self.origin = Some(data),
            0x192c => self.scale = Some(data),
            0x1a00 => self.mask = Some(data),
            0x121c => self.targets = Some(data),
            // SET_RT_LAYER affects draws only. CLEAR_SURFACE encodes its own slice.
            0x15cc if data & !0x1ffff == 0 => self.rt_layer = data,
            0x17c8..=0x17d4 => self.index_range[((offset - 0x17c8) / 4) as usize] = Some(data),
            0x1434 => self.base_vertex = Some(data),
            0xde4 => {} // Primitive restart enable
            0xde8 => self.restart = Some(data),
            0x1214 | 0x17e4 | 0x17e8 | 0x17ec => {
                return Ok(Some(Some(Command {
                    word: data,
                    element_bytes: match offset {
                        0x17e4 => 4,
                        0x17e8 => 2,
                        0x17ec => 1,
                        _ => 0,
                    },
                })))
            }
            _ => return Ok(None),
        }
        Ok(Some(None))
    }
    // Record independent blockers without touching guest memory.
    pub(crate) fn profile(
        &self,
        color: &ColorRegisters,
        counts: &mut std::collections::BTreeMap<&'static str, usize>,
    ) {
        if let (Some(high), Some(low)) = (self.region[0], self.region[1]) {
            crate::shader_census::first_draw_profile(
                (u64::from(high & 0xff) << 32) | u64::from(low),
                &self.pipeline,
                counts,
            );
        }
        if self.rt_layer & 0x10000 != 0 {
            counts.insert("geometry-layer-control", 1);
        } else if self.rt_layer != 0 {
            counts.insert("fixed-nonzero-layer", 1);
        }
        let target = match color.draw_target(self.rt_layer & 0xffff) {
            Ok(s) if s.width > 64 || s.height > 64 => "large-target",
            Ok(s) if s.block_height.is_some() => "tiled-target",
            Ok(_) => "linear-target",
            Err(E::UninitializedRegister) => "missing-target",
            Err(_) => "unsupported-target",
        };
        counts.insert(target, 1);
        for (slot, label) in [(2, "tess-control"), (3, "tess-evaluation"), (4, "geometry")] {
            let stage = self.pipeline[slot];
            if stage[0].is_some_and(|c| c & 1 != 0) {
                counts.insert(label, 1);
            } else if stage[0].is_none() && stage[1].is_some() && stage[2].is_some() {
                counts.insert(label, 0);
            }
        }
        counts.insert(
            "viewport-components",
            self.viewport.iter().flatten().count(),
        );
        counts.insert(
            match self.swizzle[0] {
                None => "swizzle-absent",
                Some(0x6420) => "swizzle-identity",
                Some(v) if v & !0x7777 != 0 => "swizzle-invalid",
                Some(v) if v >> 12 < 4 => "swizzle-w-from-xy",
                Some(_) => "swizzle-other",
            },
            1,
        );

        if self.clip[..2].iter().all(Option::is_some) {
            counts.insert("clip-xy-present", 1);
        }
        if self.clip[2..].contains(&None) {
            counts.insert("clip-z-incomplete", 1);
        }
        if self.base_vertex.is_some_and(|v| v != 0) {
            counts.insert("nonzero-index-base", 1);
        }
        counts.insert("clip-components", self.clip.iter().flatten().count());
        if self.disabled[0] == Some(1) {
            counts.insert("depth-on", 1);
            self.depth.profile_draw(counts);
        }
        if self.scale == Some(0) {
            counts.insert("window-space", 1);
        }
        if self.disabled[0] == Some(0) {
            counts.insert("depth-disabled", 1);
        }
        if let Some(route) = self.targets {
            color.profile_target(route, counts);
        }
        if self.pipeline[1][1].is_some() {
            counts.insert("vertex-offset-present", 1);
        }
        if self.pipeline[1][2].is_some() {
            counts.insert("vertex-registers-present", 1);
        }
        if self.pipeline[0][0].is_some_and(|v| v & 1 != 0) {
            counts.insert("vertex-a-enabled", 1);
        }
        for (label, missing) in [
            (
                "missing-viewport",
                self.viewport.contains(&None) || self.clip.contains(&None),
            ),
            (
                "missing-stream",
                self.stream.contains(&None) || self.limit.contains(&None),
            ),
            ("missing-attribute", self.attribute.is_none()),
            ("missing-region", self.region.contains(&None)),
            ("missing-vertex", self.pipeline[1][0].is_none()),
            ("missing-fragment", self.pipeline[5][0].is_none()),
            (
                "missing-raster",
                [self.origin, self.scale, self.targets, self.mask].contains(&None),
            ),
            ("missing-test", self.disabled.contains(&None)),
        ] {
            if missing {
                counts.insert(label, 1);
            }
        }
    }
    /// Whether stream zero advances once per instance. Only the general path
    /// reads such streams.
    pub(crate) fn first_stream_per_instance(&mut self, set: bool) {
        self.instanced[0] = Some(u32::from(set));
    }
    pub(crate) fn reads_first_stream_per_instance(&self) -> bool {
        self.instanced[0] == Some(1)
    }
    pub(crate) fn base_instance(&mut self, base: u32) {
        self.base_instance = base;
    }
    /// Which element of stream `i` all vertices of this instance read, if it
    /// does not advance with the vertices.
    fn instance_element(&self, i: usize, instance: u32) -> Result<Option<u32>, &'static str> {
        if self.instanced[i].unwrap_or(0) == 0 {
            return Ok(None);
        }
        let base = self.base_instance;
        let since = instance.checked_sub(base).ok_or("index-instance-base")?;
        let step = match self.streams_ext[i][3] {
            Some(0) => {
                crate::layered::note("assumed-instances-share");
                0
            }
            Some(every) => since / every,
            None => return Err("index-instance-step"),
        };
        base.checked_add(step).map(Some).ok_or("index-instance")
    }
    /// Whether the attribute in `slot` changes from instance to instance.
    fn per_instance(&self, slot: usize) -> bool {
        self.attributes_ext[slot]
            .is_some_and(|a| a & 0x40 == 0 && self.instanced[(a & 31) as usize] == Some(1))
    }
    pub(crate) fn shader_layered(&self) -> bool {
        self.rt_layer & 0x10000 != 0
    }

    // Only follow a vertex export when this draw actually selects it.
    // An enabled later graphics stage could replace the layer.
    pub(crate) fn valid_shader_slice(&self, color: &ColorRegisters, slice: u32) -> bool {
        self.rt_layer == 0x10000
            && self.targets.is_some_and(|route| {
                color.only_target_zero(route) || slice == 0 && color.known_beside_zero(route)
            })
            && self.pipeline[2..=4].iter().all(|p| {
                !p[0].is_some_and(|v| v & 1 != 0)
                    && !(p[0].is_none() && p[1].is_some() && p[2].is_some())
            })
            && color.procedural_target(slice).is_ok()
    }

    /// Diagnostics at a refused draw: census the bound shader programs.
    pub(crate) fn record_shaders(&self, space: &GpuAddressSpace) {
        self.record_with_constants(space, None, &|_| false, &|_, _, _| None);
    }
    pub(crate) fn record_with_constants(
        &self,
        space: &GpuAddressSpace,
        launch: Option<crate::shader_census::TriangleIds>,
        valid_layer: &dyn Fn(u32) -> bool,
        read: &dyn Fn(u8, u8, u32) -> Option<u32>,
    ) -> [Option<&'static str>; 5] {
        if let (Some(high), Some(low)) = (self.region[0], self.region[1]) {
            let region = (u64::from(high & 0xff) << 32) | u64::from(low);
            return crate::shader_census::record(
                space,
                region,
                &self.pipeline,
                match (self.viewport, self.scale, self.swizzle[0]) {
                    (
                        [Some(x), Some(y), Some(z), Some(ox), Some(oy), Some(oz)],
                        Some(1),
                        None | Some(0x6420),
                    ) => Some([x, y, z, ox, oy, oz].map(f32::from_bits)),
                    _ => None,
                },
                launch,
                valid_layer,
                read,
            );
        }
        [None; 5]
    }
    pub(crate) fn plan(
        &self,
        space: &GpuAddressSpace,
        color: &ColorRegisters,
        command: Command,
        mut read_constant: impl FnMut(u8, u8, u32) -> Result<u32, E>,
    ) -> Result<(Draw, Vec<GpuMemoryRange>), E> {
        let mut count = ((command.word >> 16) & 0xfff) as usize;
        let mut first = (command.word & 65535) as usize;
        if command.word >> 28 != 4 || count == 0 || count > 96 || count % 3 != 0 {
            return Err(invalid());
        }
        let depth_on = match required(self.disabled[0])? {
            0 => false,
            1 => !self.depth.no_draw_target(),
            _ => return Err(invalid()),
        };
        // No geometry-stage layer selection or layered depth attachment yet.
        if self.shader_layered() || (self.rt_layer != 0 && depth_on) {
            return Err(invalid());
        }
        let mut surface = color.draw_target(self.rt_layer)?;
        if self.swizzle[0].is_some_and(|v| v != 0x6420) || surface.width > 64
            || surface.height > 64
            || required(self.origin)? != 0
            || required(self.scale)? != 1
            // Only routing for active outputs matters. Blend equations
            // are inert because blending must be disabled on this target.
            || !color.only_target_zero(required(self.targets)?)
            || required(self.mask)? != 0x1111
        {
            return Err(invalid());
        }
        let depth = if depth_on {
            Some(self.depth.plan(surface)?)
        } else {
            None
        };
        for setting in self.disabled[1..].iter().copied() {
            if required(setting)? != 0 {
                return Err(invalid());
            }
        }
        let viewport = [
            surface.width as f32 / 2.,
            surface.height as f32 / 2.,
            1.,
            surface.width as f32 / 2.,
            surface.height as f32 / 2.,
            0.,
        ]
        .map(f32::to_bits);
        for (actual, expected) in self.viewport.iter().zip(viewport) {
            if required(*actual)? != expected {
                return Err(invalid());
            }
        }
        for (actual, expected) in
            self.clip
                .iter()
                .zip([surface.width << 16, surface.height << 16, 0, 1f32.to_bits()])
        {
            if required(*actual)? != expected {
                return Err(invalid());
            }
        }
        if required(self.attribute)? != 0x38200000 || required(self.stream[3])? != 0 {
            return Err(invalid());
        }
        for (i, p) in self.pipeline.iter().enumerate() {
            if i != 1 && i != 5 && required(p[0])? != 0 {
                return Err(invalid());
            }
        }
        let region = address(required(self.region[0])?, required(self.region[1])?)?;
        if region % 256 != 0 {
            return Err(invalid());
        }
        let mut pins = vec![];
        let indices = if command.element_bytes != 0 {
            if required(self.restart)? != 0 {
                return Err(invalid());
            }
            let base_vertex = required(self.base_vertex)? as i32;
            let begin = address(
                required(self.index_range[0])?,
                required(self.index_range[1])?,
            )?;
            let limit = address(
                required(self.index_range[2])?,
                required(self.index_range[3])?,
            )?;
            let width = command.element_bytes as usize;
            let start = begin
                .checked_add((first * width) as u64)
                .ok_or_else(invalid)?;
            let end = start
                .checked_add((count * width) as u64)
                .ok_or_else(invalid)?;
            if begin % width as u64 != 0 || end == 0 || end - 1 > limit {
                return Err(invalid());
            }
            let raw = capture(space, GpuVa(start), count * width, &mut pins)?;
            let indices = IndexBuffer {
                element_bytes: command.element_bytes,
                base_vertex,
                values: raw
                    .chunks_exact(width)
                    .map(|v| {
                        let mut word = [0; 4];
                        word[..width].copy_from_slice(v);
                        u32::from_le_bytes(word)
                    })
                    .collect(),
            };
            count = indices.effective()?.into_iter().max().ok_or_else(invalid)? + 1;
            first = 0;
            Some(indices)
        } else {
            if self.restart.is_some_and(|v| v != 0) {
                return Err(invalid());
            }
            None
        };
        let mut program = |slot: usize, stage: Stage| -> Result<Program, E> {
            let p = self.pipeline[slot];
            if required(p[0])? != (1 | ((slot as u32) << 4)) {
                return Err(invalid());
            }
            let offset = u64::from(required(p[1])?);
            if offset % 256 != 0 {
                return Err(invalid());
            }
            let base = region.checked_add(offset).ok_or_else(invalid)?;
            let mut bytes = capture(space, GpuVa(base), 80, &mut pins)?;
            // Executable has no length field. Fetch whole bundles through the
            // first unconditional EXIT, bounded to the decoder's 2048 code bytes.
            let mut ended = false;
            for block in 0..64 {
                let bundle = capture(space, GpuVa(base + 80 + block * 32), 32, &mut pins)?;
                ended = bundle[8..]
                    .chunks_exact(8)
                    .any(|w| u64::from_le_bytes(w.try_into().expect("word")) == 0xe30000000007000f);
                bytes.extend(bundle);
                if ended {
                    break;
                }
            }
            if !ended {
                return Err(E::Shader("Missing EXIT within code budget".into()));
            }
            let shader = decode_program(&bytes, stage).map_err(|e| E::Shader(e.to_string()))?;
            let registers = required(p[2])?;
            if registers == 0 || registers > 255 || shader.required_registers() > registers as usize
            {
                return Err(invalid());
            }
            let group = if stage == Stage::Vertex { 0 } else { 4 };
            shader.resolve_constants(|bank, offset| read_constant(group, bank, offset))
        };
        let vertex = program(1, Stage::Vertex)?;
        let fragment = program(5, Stage::Fragment)?;
        let extra = vertex.input_mask() & 0xf0 != 0;
        let stride = if extra { 32 } else { 16 };
        if required(self.stream[0])? != 0x1000 | stride as u32
            || extra && required(self.attribute1)? != 0x38200800
            || fragment.input_mask() & 15 != 0 && vertex.varying_outputs().is_none()
        {
            return Err(invalid());
        }

        let texture = if let Some(handle) = fragment.texture_handle() {
            // Explicit selector writes require actual header/CB resolution.
            // Never reinterpret them as the legacy packed immediate handle.
            if self.sampler_binding.is_some() || self.bindless_bank.is_some() {
                return Err(invalid());
            }
            if required(self.texture_mode)? != 1 {
                return Err(invalid());
            }
            let mut pools = [[0; 3]; 2];
            for (out, source) in pools.iter_mut().zip(self.texture_pools) {
                for (out, field) in out.iter_mut().zip(source) {
                    *out = required(field)?;
                }
            }
            Some(crate::sampled_texture::capture(
                space, pools, handle, &mut pins,
            )?)
        } else {
            None
        };
        let vertex_spirv = emit(&vertex).map_err(|e| E::Shader(e.to_string()))?;
        let fragment_spirv = emit(&fragment).map_err(|e| E::Shader(e.to_string()))?;
        surface.color = if fragment.input_mask() == 0 && texture.is_none() {
            fragment
                .evaluate([0; 4])
                .map_err(|e| E::Shader(e.to_string()))?
        } else {
            [0; 4]
        };
        if surface
            .color
            .iter()
            .any(|v| !f32::from_bits(*v).is_finite())
        {
            return Err(invalid());
        }
        let begin = address(required(self.stream[1])?, required(self.stream[2])?)?;
        let limit = address(required(self.limit[0])?, required(self.limit[1])?)?;
        let start = begin
            .checked_add((first * stride) as u64)
            .ok_or_else(invalid)?;
        let end = start
            .checked_add((count * stride) as u64)
            .ok_or_else(invalid)?;
        if begin % 4 != 0 || end == 0 || end - 1 > limit {
            return Err(invalid());
        }
        let bytes = capture(space, GpuVa(start), count * stride, &mut pins)?;
        let vertices = bytes
            .chunks_exact(stride)
            .map(|v| {
                std::array::from_fn(|c| {
                    u32::from_le_bytes(v[c * 4..c * 4 + 4].try_into().expect("word"))
                })
            })
            .collect();
        let varying_inputs = bytes
            .chunks_exact(stride)
            .map(|v| {
                if extra {
                    std::array::from_fn(|c| {
                        u32::from_le_bytes(v[16 + c * 4..20 + c * 4].try_into().expect("word"))
                    })
                } else {
                    [0; 4]
                }
            })
            .collect();
        let draw = Draw {
            depth,
            surface,
            vertices,
            varying_inputs,
            indices,
            texture,
            vertex,
            fragment,
            vertex_spirv,
            fragment_spirv,
        };
        // The batch captures attachment inputs and validates rasterization before publication.
        Ok((draw, pins))
    }
}
fn address(upper: u32, lower: u32) -> Result<u64, E> {
    if upper > 255 {
        return Err(invalid());
    }
    Ok((u64::from(upper) << 32) | u64::from(lower))
}
/// Attribute slot and component of a generic vertex input address.
/// How target zero blends. None for formats that cannot.
fn blend_format(color: &ColorRegisters) -> Option<crate::blend::Format> {
    use crate::blend::Format;
    Some(match color.target_format(0)? {
        crate::RGB11_FLOAT => Format::Rgb11f,
        crate::RGBA32_FLOAT => Format::Rgba32f,
        crate::RGBA16_FLOAT => Format::Rgba16f,
        crate::RG32_FLOAT => Format::Rg32f,
        crate::RG16_FLOAT => Format::Rg16f,
        crate::R32_FLOAT => Format::R32f,
        crate::R16_FLOAT => Format::R16f,
        crate::RG8_UNORM => Format::Rg8,
        crate::R8_UNORM => Format::R8,
        crate::RGB10A2_UNORM => Format::Rgb10a2,
        crate::RGBA8_UNORM => Format::Rgba8,
        crate::BGRA8_UNORM => Format::Bgra8,
        // The format a draw sees depends on the write control.
        crate::RGBA8_SRGB | crate::BGRA8_SRGB => match color.procedural_target(0).ok()?.format {
            crate::RGBA8_SRGB => Format::Rgba8Srgb,
            crate::BGRA8_SRGB => Format::Bgra8Srgb,
            crate::RGBA8_UNORM => Format::Rgba8,
            crate::BGRA8_UNORM => Format::Bgra8,
            _ => return None,
        },
        _ => return None,
    })
}
/// How a draw changes target zero: `blend` within the written channels.
fn masked(
    color: &ColorRegisters,
    blend: Option<crate::blend::Blend>,
    mask: Option<u32>,
) -> Option<crate::blend::Blend> {
    match (blend_format(color), mask) {
        (Some(format), Some(mask)) => crate::blend::Blend::masked(format, blend, mask),
        _ => blend,
    }
}
/// Whether a write mask only has known bits, and all that `format` needs if
/// single channels of it cannot be kept.
fn mask_allowed(color: &ColorRegisters, format: u32, mask: Option<u32>) -> bool {
    let required = match format {
        crate::R8_UINT => 1,
        _ if blend_format(color).is_some() => 0,
        _ => 0x1111,
    };
    mask.is_some_and(|m| m & !0x1111 == 0 && m & required == required)
}
fn attribute_slot(attr: u16) -> Result<(usize, u32), &'static str> {
    if !(0x80..0x280).contains(&attr) || attr % 4 != 0 {
        return Err("index-system");
    }
    Ok((usize::from((attr - 0x80) / 16), u32::from(attr % 16 / 4)))
}
/// Most bytes one attribute is read with at once.
pub(crate) const MAX_VERTEX_BLOCK: usize = 8 << 20;
/// Vertices of a span for each index of the draw, above which vertices are
/// read one by one. One such read takes as long as copying several kilobytes,
/// and meshes of less detail often use few of the vertices they share.
const MAX_SPARSE: usize = 64;
/// The first vertex of a draw and their number, unless they lie too far apart
/// to be read together.
pub(crate) fn vertex_span(ids: &[u32]) -> Option<(u32, u32)> {
    let (first, last) = (*ids.iter().min()?, *ids.iter().max()?);
    let count = (last - first).checked_add(1)?;
    (count as usize <= MAX_SPARSE * ids.len()).then_some((first, count))
}

/// What a draw launches: one primitive topology over a range of vertices or
/// indices. The packed registers hold a 16-bit start and a 12-bit count; the
/// ones between BEGIN and END hold 32 bits each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Launch {
    pub topology: u32,
    pub first: u32,
    pub count: u32,
}
impl Launch {
    /// Most triangles one launch may have. Bounds the work, not the format.
    pub const MAX_TRIANGLES: u32 = 1 << 16;

    pub fn packed(word: u32) -> Self {
        Self {
            topology: word >> 28,
            first: word & 0xffff,
            count: (word >> 16) & 0xfff,
        }
    }
    /// The packed form, unless a field does not fit.
    pub fn word(self) -> Option<u32> {
        (self.topology <= 15 && self.first <= 0xffff && self.count <= 0xfff)
            .then_some(self.topology << 28 | self.count << 16 | self.first)
    }
    /// How many triangles a non-empty list of whole triangles has, or a strip.
    pub fn triangles(self) -> Option<u32> {
        let n = match self.topology {
            4 if self.count % 3 == 0 => self.count / 3,
            5 => self.count.checked_sub(2)?,
            _ => return None,
        };
        (1..=Self::MAX_TRIANGLES).contains(&n).then_some(n)
    }
}

/// `COMPONENT_BIT_WIDTHS_A2B10G10R10`
const PACKED_10_10_10_2: u32 = 0x30;
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct VertexSource {
    /// Address of this attribute in vertex zero.
    pub start: u64,
    /// Last readable address of the stream.
    limit: u64,
    pub stride: u64,
    /// Bytes per component, or of the whole word if `packed`.
    size: u32,
    /// Ten bits each for X, Y and Z from bit 0, then two for W.
    packed: bool,
    channels: u32,
    /// `SET_VERTEX_ATTRIBUTE_A_NUMERICAL_TYPE`.
    kind: u32,
}
/// The inputs of the vertices of a draw.
struct DrawInputs<'a> {
    registers: &'a Registers,
    instance: u32,
    launch: &'a crate::fragment_texture::LaunchImages,
    read: &'a crate::fragment_texture::Read<'a>,
}
impl DrawInputs<'_> {
    /// Remember when what was read is not the same for the next instance.
    fn look(&self, attr: u16) {
        if attribute_slot(attr).is_ok_and(|(slot, _)| self.registers.per_instance(slot)) {
            self.launch.per_instance.set(true);
        }
    }
}
impl crate::layered::Attributes for DrawInputs<'_> {
    fn one(&self, id: u32, attr: u16) -> Option<u32> {
        self.look(attr);
        let at = (id, self.instance);
        let word = (self.registers).draw_vertex_word(at, attr, self.launch, self.read);
        word.map_err(crate::layered::note).ok()
    }
    fn many(&self, ids: &Lanes, attr: u16, mask: Mask) -> Option<Lanes> {
        self.look(attr);
        let Self {
            registers,
            instance,
            launch,
            read,
        } = self;
        if let Some(all) = registers.draw_vertex_words((ids, *instance), attr, mask, launch, read) {
            return Some(all);
        }
        let mut out = [0; LANES];
        for i in lanes(mask) {
            out[i] = self.one(ids[i], attr)?;
        }
        Some(out)
    }
}
/// The inputs of captured vertices. Each attribute is read once for all.
struct CaptureInputs<'a> {
    inputs: &'a crate::captures::Inputs<'a>,
    blocks: std::cell::RefCell<BTreeMap<usize, CaptureBlock>>,
}
type CaptureBlock = Result<(VertexSource, std::sync::Arc<[u8]>), &'static str>;
/// The attributes that some vertices have read, for the others of the capture.
struct CapturedBlocks {
    first: u32,
    blocks: BTreeMap<usize, (VertexSource, std::sync::Arc<[u8]>)>,
}
impl crate::layered::Attributes for CapturedBlocks {
    fn one(&self, id: u32, attr: u16) -> Option<u32> {
        Some(self.many(&[id; LANES], attr, 1)?[0])
    }
    fn many(&self, ids: &Lanes, attr: u16, mask: Mask) -> Option<Lanes> {
        let (slot, lane) = attribute_slot(attr).ok()?;
        let (source, data) = self.blocks.get(&slot)?;
        source.gather(lane, data, self.first, ids, mask).ok()
    }
}
impl crate::layered::Attributes for CaptureInputs<'_> {
    fn one(&self, id: u32, attr: u16) -> Option<u32> {
        Some(self.many(&[id; LANES], attr, 1)?[0])
    }
    fn many(&self, ids: &Lanes, attr: u16, mask: Mask) -> Option<Lanes> {
        let inputs = self.inputs;
        let words = || {
            let (slot, lane) = attribute_slot(attr)?;
            let mut blocks = self.blocks.borrow_mut();
            let block = blocks.entry(slot).or_insert_with(|| {
                let source = inputs.source(slot)?;
                let (start, size) = source.vertices(inputs.ids.first, inputs.count)?;
                let kind = crate::fragment_texture::Snapshot::Vertex;
                Ok((source, inputs.bytes(start, size, kind)?))
            });
            let (source, data) = block.as_ref().map_err(|e| *e)?;
            source.gather(lane, data, inputs.ids.first, ids, mask)
        };
        words().map_err(crate::layered::note).ok()
    }
    fn shared(&self) -> Option<Box<dyn crate::layered::Attributes + Send + Sync>> {
        let blocks = self.blocks.borrow();
        let known = blocks.iter().filter_map(|(slot, block)| {
            let block = block.as_ref().ok()?;
            Some((*slot, block.clone()))
        });
        Some(Box::new(CapturedBlocks {
            first: self.inputs.ids.first,
            blocks: known.collect(),
        }))
    }
}
impl VertexSource {
    /// Bytes of this attribute in one vertex.
    pub fn bytes(&self) -> u64 {
        u64::from(if self.packed { 1 } else { self.channels } * self.size)
    }
    /// All four components for these vertices, each to the start of the next
    /// place. The data starts with the first of them.
    pub fn unpack<'a>(
        &self,
        ids: &[u32],
        data: &[u8],
        places: &mut impl Iterator<Item = &'a mut [u32]>,
    ) -> Result<(), &'static str> {
        let first = ids.first().copied().unwrap_or(0);
        let (stride, bytes) = (self.stride as usize, self.bytes() as usize);
        let missing = [0, 1, 2, 3].map(|lane| self.missing(lane));
        // Floats and integers of 32 bits are the bits in memory.
        let plain = !self.packed && self.size == 4 && matches!(self.kind, 3 | 4 | 7);
        let size = self.size as usize;
        for (&id, place) in ids.iter().zip(places) {
            let at = (id - first) as usize * stride;
            let vertex = data.get(at..at + bytes).ok_or("index-vertex-short")?;
            place[..4].copy_from_slice(&missing);
            if plain {
                for (word, raw) in place.iter_mut().zip(vertex.chunks_exact(4)) {
                    *word = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
                }
                continue;
            }
            for lane in 0..self.channels {
                let at = self.offset(lane) as usize;
                place[lane as usize] = self.decode(lane, &vertex[at..at + size])?;
            }
        }
        Ok(())
    }
    /// One component of the vertices of the lanes in `mask`, given the data
    /// from vertex `first` on.
    fn gather(
        &self,
        lane: u32,
        data: &[u8],
        first: u32,
        ids: &Lanes,
        mask: Mask,
    ) -> Result<Lanes, &'static str> {
        if lane >= self.channels {
            return Ok([self.missing(lane); LANES]);
        }
        let (offset, size) = (self.offset(lane), self.size as usize);
        // As in `unpack`.
        let plain = !self.packed && size == 4 && matches!(self.kind, 3 | 4 | 7);
        let mut out = [0; LANES];
        for i in lanes(mask) {
            let vertex = ids[i].checked_sub(first).ok_or("index-vertex-short")?;
            let at = (u64::from(vertex) * self.stride + offset) as usize;
            let bytes = data.get(at..at + size).ok_or("index-vertex-short")?;
            out[i] = match *bytes {
                [a, b, c, d] if plain => u32::from_le_bytes([a, b, c, d]),
                _ => self.decode(lane, bytes)?,
            };
        }
        Ok(out)
    }
    /// Address and size of this attribute in `count` consecutive vertices.
    pub fn vertices(&self, first: u32, count: u32) -> Result<(u64, usize), &'static str> {
        let start = self.start + u64::from(first) * self.stride;
        let last = u64::from(count.checked_sub(1).ok_or("index-vertex-count")?);
        let size = last * self.stride + self.bytes();
        let size_ok = start.checked_add(size - 1).is_some_and(|e| e <= self.limit);
        if start % u64::from(self.size) != 0
            || (count > 1 && self.stride % u64::from(self.size) != 0)
            || !size_ok
        {
            return Err("index-vertex-bounds");
        }
        Ok((
            start,
            usize::try_from(size).map_err(|_| "index-vertex-bounds")?,
        ))
    }
    /// Components the format does not have read as (0, 0, 0, 1).
    fn missing(&self, lane: u32) -> u32 {
        match (lane, self.kind) {
            (3, 3 | 4) => 1,
            (3, _) => 1f32.to_bits(),
            _ => 0,
        }
    }
    /// Where a component starts inside its vertex.
    fn offset(&self, lane: u32) -> u64 {
        u64::from(if self.packed { 0 } else { lane * self.size })
    }
    fn decode(&self, lane: u32, bytes: &[u8]) -> Result<u32, &'static str> {
        let mut raw = [0; 4];
        if bytes.len() != self.size as usize {
            return Err("index-vertex-short");
        }
        raw[..bytes.len()].copy_from_slice(bytes);
        let raw = u32::from_le_bytes(raw);
        let (raw, bits) = match (self.packed, lane) {
            (false, _) => (raw, 8 * self.size),
            (true, 0..=2) => (raw >> (10 * lane) & 0x3ff, 10),
            (true, _) => (raw >> 30, 2),
        };
        let signed = ((raw << (32 - bits)) as i32) >> (32 - bits);
        Ok(match self.kind {
            1 => (signed as f32 / ((1u32 << (bits - 1)) - 1) as f32)
                .max(-1.)
                .to_bits(),
            2 => (raw as f32 / ((1u32 << bits) - 1) as f32).to_bits(),
            3 => signed as u32,
            4 => raw,
            5 => (raw as f32).to_bits(),
            6 => (signed as f32).to_bits(),
            7 if bits == 16 => emulator_shader::packed::expand(raw as u16, false).to_bits(),
            7 => raw,
            _ => return Err("index-source"),
        })
    }
}
fn capture(
    space: &GpuAddressSpace,
    address: GpuVa,
    size: usize,
    pins: &mut Vec<GpuMemoryRange>,
) -> Result<Vec<u8>, E> {
    let pin = space.pin(address, size, Access::Read).map_err(E::Memory)?;
    let mut bytes = vec![0; size];
    pin.read(&mut bytes).map_err(E::Memory)?;
    pins.push(pin);
    Ok(bytes)
}
impl Draw {
    /// Candidate host-only projection policy. Reject anything outside the
    /// current validated unclipped/linear profile before emitting alternate code.
    /// Captured guest inputs and the independent reference image never change.
    pub fn normalized_position_spirv(&self) -> Result<Vec<u32>, E> {
        self.raster()?;
        if self.indices.is_some() || self.depth.is_some() || self.fragment.input_mask() & 0x80 != 0
        {
            return Err(invalid());
        }
        for (input, extra) in self.vertices.iter().zip(&self.varying_inputs) {
            let p = self
                .vertex
                .invoke([*input, *extra], None)
                .map_err(|e| E::Shader(e.to_string()))?
                .output
                .map(f32::from_bits);
            for component in &p[..3] {
                let exact = f64::from(*component) / f64::from(p[3]);
                if f64::from(exact as f32) != exact {
                    return Err(invalid());
                }
            }
        }
        emulator_shader::emit_normalized_position(&self.vertex)
            .map_err(|e| E::Shader(e.to_string()))
    }
    /// Fixed 1/16-pixel grid, pixel-center sampling and top-left edge ownership.
    /// Finite positive normal W with a normal reciprocal is required. Unclipped
    /// projected XY must lie exactly on this grid. IPA.PASS attributes remain
    /// screen-linear; enabled depth interpolates Z/W. No clipping/blending/culling.
    pub(crate) fn raster(&self) -> Result<Vec<Option<[u8; 4]>>, E> {
        self.raster_depth().map(|r| r.0)
    }
    pub(crate) fn raster_depth(&self) -> Result<RasterDepth, E> {
        let s = self.surface;
        if self.vertices.len() != self.varying_inputs.len() || s.width > 64 || s.height > 64 {
            return Err(invalid());
        }
        let mut points = vec![];
        let mut attributes = vec![];
        let mut depths = vec![];
        let mut inverse_w = vec![];
        let mut depth_values = self
            .depth
            .as_ref()
            .map_or_else(Vec::new, |d| d.initial.clone());
        if self.depth.is_some() && depth_values.len() != (s.width * s.height) as usize {
            return Err(invalid());
        }
        let order = if let Some(indices) = &self.indices {
            indices.effective()?
        } else {
            if self.vertices.is_empty() || self.vertices.len() > 96 || self.vertices.len() % 3 != 0
            {
                return Err(invalid());
            }
            (0..self.vertices.len()).collect()
        };
        if order.iter().any(|i| *i >= self.vertices.len()) {
            return Err(invalid());
        }
        for (i, (input, extra)) in self.vertices.iter().zip(&self.varying_inputs).enumerate() {
            if !order.contains(&i) {
                points.push([0; 2]);
                attributes.push([0.; 4]);
                depths.push(0.);
                inverse_w.push(0.);
                continue;
            }
            let invocation = self
                .vertex
                .invoke([*input, *extra], None)
                .map_err(|e| E::Shader(e.to_string()))?;
            let p = invocation.output.map(f32::from_bits);
            let varying = invocation.varying.unwrap_or([0; 4]).map(f32::from_bits);
            if varying.iter().any(|x| !x.is_finite()) {
                return Err(invalid());
            }
            attributes.push(varying);
            if p.iter().any(|x| !x.is_finite())
                || p[3] <= 0.
                || !p[3].is_normal()
                || !(1. / p[3]).is_normal()
                || !(0.0..=p[3]).contains(&p[2])
                || !(-p[3]..=p[3]).contains(&p[0])
                || !(-p[3]..=p[3]).contains(&p[1])
            {
                return Err(invalid());
            }
            // Wider reference arithmetic avoids accepting a rounded off-grid
            // quotient. Retain captured clip coordinates for the host backend:
            // its fixed-function stage performs the actual perspective divide.
            let w = f64::from(p[3]);
            depths.push(f64::from(p[2]) / w);
            inverse_w.push(w.recip());
            let xy = [
                (f64::from(p[0]) / w + 1.) * f64::from(s.width) * 8.,
                (f64::from(p[1]) / w + 1.) * f64::from(s.height) * 8.,
            ];
            if xy.iter().any(|v| v.fract() != 0.) {
                return Err(invalid());
            }
            // A rounded viewport sum must not make an off-grid NDC value
            // appear aligned. Require an exact reversible grid position.
            if (xy[0] / (f64::from(s.width) * 8.) - 1.) * w != f64::from(p[0])
                || (xy[1] / (f64::from(s.height) * 8.) - 1.) * w != f64::from(p[1])
            {
                return Err(invalid());
            }
            points.push([xy[0] as i64, xy[1] as i64]);
        }
        let mut samples_passed = 0u64;
        let mut pixels = vec![None; (s.width * s.height) as usize];
        let uniform = self.fragment.input_mask() == 0 && self.texture.is_none();
        let constant = if uniform {
            Some(
                self.fragment
                    .evaluate([0; 4])
                    .map_err(|e| E::Shader(e.to_string()))?,
            )
        } else {
            None
        };
        for triangle in order.chunks_exact(3) {
            let [az, mut bz, mut cz] = [
                depths[triangle[0]],
                depths[triangle[1]],
                depths[triangle[2]],
            ];
            let [aw, mut bw, mut cw] = [
                inverse_w[triangle[0]],
                inverse_w[triangle[1]],
                inverse_w[triangle[2]],
            ];
            let [a, mut b, mut c] = [
                points[triangle[0]],
                points[triangle[1]],
                points[triangle[2]],
            ];
            let [av, mut bv, mut cv] = [
                attributes[triangle[0]],
                attributes[triangle[1]],
                attributes[triangle[2]],
            ];
            let area = edge(a, b, c);
            if area == 0 {
                continue;
            }
            if area < 0 {
                std::mem::swap(&mut b, &mut c);
                std::mem::swap(&mut bv, &mut cv);
                std::mem::swap(&mut bz, &mut cz);
                std::mem::swap(&mut bw, &mut cw);
            }
            let area = edge(a, b, c) as f64;
            for y in s.rect[1]..s.rect[3] {
                for x in s.rect[0]..s.rect[2] {
                    let p = [i64::from(x) * 16 + 8, i64::from(y) * 16 + 8];
                    let inside = [(a, b), (b, c), (c, a)].into_iter().all(|(u, v)| {
                        let e = edge(u, v, p);
                        e > 0 || e == 0 && (v[1] < u[1] || v[1] == u[1] && v[0] > u[0])
                    });
                    if inside {
                        let at = (y * s.width + x) as usize;
                        let weights = if self.depth.is_some() || constant.is_none() {
                            [edge(b, c, p), edge(c, a, p), edge(a, b, p)]
                        } else {
                            [0; 3]
                        };
                        // Both Z/W and 1/W are screen-linear. Use the same
                        // interpolated Z for depth testing and fragment reads.
                        let interpolate = |a: f64, b: f64, c: f64| {
                            ((weights[0] as f64 * a
                                + weights[1] as f64 * b
                                + weights[2] as f64 * c)
                                / area) as f32
                        };
                        let z = interpolate(az, bz, cz);
                        if let Some(depth) = &self.depth {
                            if !z.is_finite() || !(0.0..=1.0).contains(&z) {
                                return Err(invalid());
                            }
                            if !depth.passes(z, f32::from_bits(depth_values[at])) {
                                continue;
                            }
                            if depth.write {
                                depth_values[at] = z.to_bits();
                            }
                        }
                        let color = if let Some(color) = constant {
                            color
                        } else {
                            let input = std::array::from_fn(|i| {
                                ((weights[0] as f64 * av[i] as f64
                                    + weights[1] as f64 * bv[i] as f64
                                    + weights[2] as f64 * cv[i] as f64)
                                    / area) as f32
                            });
                            let coord =
                                [x as f32 + 0.5, y as f32 + 0.5, z, interpolate(aw, bw, cw)];
                            self.fragment
                                .invoke(
                                    [input.map(f32::to_bits), coord.map(f32::to_bits)],
                                    self.texture.as_ref().map(|t| t.image()),
                                )
                                .map_err(|e| E::Shader(e.to_string()))?
                                .output
                        };
                        if color.iter().any(|x| !f32::from_bits(*x).is_finite()) {
                            return Err(invalid());
                        }
                        samples_passed += 1;
                        let mut surface = s;
                        surface.color = color;
                        // Only the attachment's actual pixel bytes are committed.
                        pixels[at] = Some(if s.format == crate::R16_FLOAT {
                            let [lo, hi] = crate::clear::half(color[0]).to_le_bytes();
                            [lo, hi, 0, 0]
                        } else {
                            surface.storage_color().0
                        });
                    }
                }
            }
        }
        Ok((pixels, depth_values, samples_passed))
    }
}
fn edge(a: [i64; 2], b: [i64; 2], p: [i64; 2]) -> i64 {
    (b[0] - a[0]) * (p[1] - a[1]) - (b[1] - a[1]) * (p[0] - a[0])
}

impl Registers {
    /// Ordered reads see uploads earlier in this submission. No host pointer
    /// survives the callback and every byte is checked against the inclusive limit.
    /// Names what a refused indexed draw needs: shader decode results and the
    /// format codes of the attributes it reads. Never reads vertex data.
    pub(crate) fn probe_indexed(&self, space: &GpuAddressSpace) {
        use crate::layered::note_text;
        let [Some(hi), Some(lo)] = [self.region[0], self.region[1]] else {
            return note_text("probe-region-unset".into());
        };
        let Ok(base) = address(hi, lo) else {
            return note_text("probe-region-invalid".into());
        };
        for (stage, i) in [("vertex", 1), ("fragment", 5)] {
            let Some(offset) = self.pipeline[i][1] else {
                note_text(format!("probe-{stage}-unset"));
                continue;
            };
            let inputs = match crate::layered::probe_program(space, base + u64::from(offset)) {
                Ok(inputs) => {
                    note_text(format!("probe-{stage}-decodes"));
                    inputs
                }
                Err(reason) => {
                    note_text(format!("probe-{stage}-{reason}"));
                    continue;
                }
            };
            if stage != "vertex" {
                continue;
            }
            for slot in (0..32).filter(|s| inputs >> (4 * s) & 15 != 0) {
                note_text(match self.attributes_ext[slot] {
                    None => format!("probe-attribute-{slot:02}-unset"),
                    Some(a) => format!(
                        "probe-attribute-{slot:02}-width-{:x}-type-{}-instanced-{:?}",
                        (a >> 21) & 63,
                        (a >> 27) & 7,
                        self.instanced[(a & 31) as usize]
                    ),
                });
            }
        }
    }

    /// Which window depths are drawn, from the view volume clip control and
    /// the depth mode. Every admitted geometry clip mode agrees with the pixel
    /// clip if the view volume covers the viewport's depth range. Clamped
    /// pixels are supported for the modes that leave Z to the pixel controls.
    fn visible_depths(
        &self,
        [control, mode]: [Option<u32>; 2],
        viewport: [f32; 6],
    ) -> Result<crate::layered::DepthRange, &'static str> {
        let control = control.ok_or("clip-control-unset")?;
        let [Some(near), Some(far)] = [self.clip[2], self.clip[3]] else {
            return Err("clip-range-unset");
        };
        let [near, far] = [near, far].map(|v| f64::from(f32::from_bits(v)));
        // Bits 3 and 4 clamp pixels to the range instead of removing them.
        let clamps = [control & 8 != 0, control & 0x10 != 0];
        let low = match (control & 1, mode) {
            (1, _) | (_, Some(1)) => 0.,
            (_, Some(0)) => -1.,
            _ => return Err("clip-mode-unset"),
        };
        let [scale, bias] = [viewport[2], viewport[5]].map(f64::from);
        let [a, b] = [scale * low + bias, scale + bias];
        // Also false for NaN.
        if !(0. <= near && near <= far && far <= 1. && a.min(b) <= near && a.max(b) >= far) {
            return Err("clip-depth-volume");
        }
        let open = [f64::NEG_INFINITY, f64::INFINITY];
        let volume = [a.min(b), a.max(b)];
        // What remains beyond a side that clamps, first of all pixels and
        // then of whole triangles.
        let [kept, culled] = match (control >> 11) & 7 {
            // Clipped only at the viewer, but still culled in Z: mode 4 is
            // the same without that culling.
            0 => [open, volume],
            2 | 4 => [open; 2],
            // Clipped at the planes of the volume.
            3 | 5 => [volume; 2],
            _ => return Err("clip-geometry-mode"),
        };
        // Unverified: that mode 0 culls such triangles even when it clamps.
        if clamps.contains(&true) && (control >> 11) & 7 == 0 {
            crate::layered::note("assumed-clip-z-cull");
        }
        let sides = |beyond: [f64; 2]| {
            [
                if clamps[0] { beyond[0] } else { near },
                if clamps[1] { beyond[1] } else { far },
            ]
        };
        Ok(crate::layered::DepthRange {
            visible: sides(kept),
            culled: sides(culled),
            clamp: [near, far],
        })
    }

    /// Vertex ids of consecutive triangles of an index list, in one read.
    pub(crate) fn triangle_indices(
        &self,
        offset: u32,
        launch: Launch,
        triangles: std::ops::Range<u32>,
        read: &crate::fragment_texture::Read<'_>,
    ) -> Result<std::rc::Rc<crate::meshes::Mesh>, &'static str> {
        if offset == 0x1214 {
            return crate::meshes::array(launch, triangles);
        }
        let width = match offset {
            0x17e4 => 4,
            0x17e8 => 2,
            0x17ec => 1,
            _ => return Err("index-launch"),
        };
        if triangles.is_empty() || launch.triangles().is_none_or(|n| triangles.end > n) {
            return Err("index-count");
        }
        if self.restart.is_some_and(|v| v != 0) {
            return Err("index-restart");
        }
        let [Some(hi), Some(lo), Some(end_hi), Some(end_lo)] = self.index_range else {
            return Err("index-binding");
        };
        let begin = address(hi, lo).map_err(|_| "index-begin")?;
        let limit = address(end_hi, end_lo).map_err(|_| "index-end")?;
        let strip = launch.topology == 5;
        let (step, more) = if strip { (1, 2) } else { (3, 0) };
        let first = u64::from(launch.first) + step * u64::from(triangles.start);
        let start = begin + first * width;
        let size = (step * triangles.len() as u64 + more) * width;
        let odd = triangles.start % 2 == 1;
        if begin % width != 0 || start + size - 1 > limit {
            return Err("index-bounds");
        }
        let base = self.base_vertex.unwrap_or(0) as i32;
        let id = |raw: &[u8]| {
            let mut v = [0; 4];
            v[..raw.len()].copy_from_slice(raw);
            u32::from_le_bytes(v)
                .checked_add_signed(base)
                .ok_or("index-overflow")
        };
        let width = width as usize;
        let size = size as usize;
        let list = (start, size, width, base, strip.then_some(odd));
        crate::meshes::indexed(list, read, |data| {
            if data.len() != size {
                return Err("index-short");
            }
            if strip {
                let ids: Result<Vec<_>, _> = data.chunks_exact(width).map(id).collect();
                return Ok(crate::meshes::strip(&ids?, odd));
            }
            data.chunks_exact(3 * width)
                .map(|t| {
                    Ok([
                        id(&t[..width])?,
                        id(&t[width..2 * width])?,
                        id(&t[2 * width..])?,
                    ])
                })
                .collect()
        })
    }
    /// One component of an indexed draw's vertex. The attribute is read once
    /// for all vertices of the draw when they lie close together.
    fn draw_vertex_word(
        &self,
        (id, instance): (u32, u32),
        attr: u16,
        launch: &crate::fragment_texture::LaunchImages,
        read: &crate::fragment_texture::Read<'_>,
    ) -> Result<u32, &'static str> {
        let Some(&(first, count)) = launch.span.get() else {
            return self.vertex_word((id, instance), attr, read);
        };
        let (slot, lane) = attribute_slot(attr)?;
        if let Some(value) = self.fixed_attribute(slot, lane)? {
            return Ok(value);
        }
        let mut blocks = launch.blocks.borrow_mut();
        let block = blocks.entry(slot).or_insert_with(|| {
            let source = self.vertex_source(slot, instance).ok()?;
            let (start, size) = source.vertices(first, count).ok()?;
            let data = (size <= MAX_VERTEX_BLOCK)
                .then(|| read(start, size, crate::fragment_texture::Snapshot::Vertex))?;
            Some((source, data.ok()?))
        });
        if block.is_none() {
            crate::layered::note("vertices-block-unread");
        }
        // Reading the vertex alone also names what is wrong.
        let at = id.checked_sub(first).filter(|at| *at < count);
        let (Some((source, data)), Some(at)) = (block, at) else {
            return self.vertex_word((id, instance), attr, read);
        };
        if lane >= source.channels {
            return Ok(source.missing(lane));
        }
        let at = u64::from(at) * source.stride + source.offset(lane);
        data.get(at as usize..(at + u64::from(source.size)) as usize)
            .ok_or("index-vertex-short")
            .and_then(|b| source.decode(lane, b))
    }
    /// The same for the vertices of several lanes, or none if one of them has
    /// to be read alone.
    fn draw_vertex_words(
        &self,
        (ids, instance): (&Lanes, u32),
        attr: u16,
        mask: Mask,
        launch: &crate::fragment_texture::LaunchImages,
        read: &crate::fragment_texture::Read<'_>,
    ) -> Option<Lanes> {
        let &(first, count) = launch.span.get()?;
        let (slot, lane) = attribute_slot(attr).ok()?;
        // The first one also fetches the attribute for all of them.
        let one = lanes(mask).next()?;
        let word = self
            .draw_vertex_word((ids[one], instance), attr, launch, read)
            .ok()?;
        if self.fixed_attribute(slot, lane).ok()?.is_some() {
            return Some([word; LANES]);
        }
        if lanes(mask).any(|i| ids[i].checked_sub(first).is_none_or(|at| at >= count)) {
            return None;
        }
        let blocks = launch.blocks.borrow();
        let (source, data) = blocks.get(&slot)?.as_ref()?;
        source.gather(lane, data, first, ids, mask).ok()
    }
    /// Attributes of every vertex of a mesh, and with `id` what number each
    /// vertex has, as `meshes::table` returns them.
    fn draw_vertex_table(
        &self,
        mesh: &crate::meshes::Mesh,
        slots: &[u16],
        (id, instance): (bool, u32),
        read: &crate::fragment_texture::Read<'_>,
    ) -> Result<std::rc::Rc<[u32]>, &'static str> {
        use crate::meshes::Part;
        let part = |&slot: &u16| {
            let (slot, _) = attribute_slot(0x80 + 16 * slot)?;
            if self.fixed_attribute(slot, 0)?.is_none() {
                return self.vertex_source(slot, instance).map(Part::Memory);
            }
            let mut value = [0; 4];
            for (word, lane) in value.iter_mut().zip(0..) {
                *word = self.fixed_attribute(slot, lane)?.unwrap_or(0);
            }
            Ok(Part::Fixed(value))
        };
        let mut parts = slots.iter().map(part).collect::<Result<Vec<_>, _>>()?;
        if id {
            parts.push(Part::Id);
        }
        if parts.is_empty() {
            parts.push(Part::Fixed([0; 4]));
        }
        crate::meshes::table(mesh, parts, read)
    }

    /// The stencil tests of front and back faces, or none if they have no
    /// effect. `back` is set if the sides differ.
    fn stencil(
        &self,
        back: Option<crate::stencil::FaceRegisters>,
    ) -> Result<Option<[crate::stencil::Face; 2]>, &'static str> {
        let [fail, depth_fail, pass, function, reference, compare, ..] = self.stencil_params;
        let write = self.depth.stencil_mask();
        let front = [fail, depth_fail, pass, function, reference, compare, write];
        let front = crate::stencil::Face::decode(front)?;
        let back = back.map_or(Ok(front), crate::stencil::Face::decode)?;
        Ok((!front.inert() || !back.inert()).then_some([front, back]))
    }

    /// The value of an attribute that no vertex buffer supplies.
    fn fixed_attribute(&self, slot: usize, lane: u32) -> Result<Option<u32>, &'static str> {
        let a = self.attributes_ext[slot].ok_or("index-attribute")?;
        if a & 0x40 == 0 {
            return Ok(None);
        }
        // Setting another value than the initial one is an unknown method,
        // which stops the draw.
        if a >> 27 != 7 {
            return Err("index-source");
        }
        crate::layered::note("assumed-fixed-attribute");
        Ok(Some(if lane == 3 { 1f32.to_bits() } else { 0 }))
    }

    /// The stream and format one attribute is read with.
    fn vertex_source(&self, slot: usize, instance: u32) -> Result<VertexSource, &'static str> {
        let a = self.attributes_ext[slot].ok_or("index-attribute")?;
        // Inactive sources, reserved bits and swapped channels.
        if a & 0xc0000060 != 0 {
            return Err("index-source");
        }
        let widths = (a >> 21) & 63;
        let (bits, channels) = match widths {
            1 => (32, 4),
            2 => (32, 3),
            4 => (32, 2),
            18 => (32, 1),
            3 => (16, 4),
            5 => (16, 3),
            15 => (16, 2),
            27 => (16, 1),
            10 => (8, 4),
            19 => (8, 3),
            24 => (8, 2),
            29 => (8, 1),
            PACKED_10_10_10_2 => (32, 4),
            _ => return Err("index-attribute-format"),
        };
        let kind = (a >> 27) & 7;
        // There are no 8-bit floats, and normalized or scaled 32-bit
        // integers are not implemented.
        let packed = widths == PACKED_10_10_10_2;
        let known = match bits {
            _ if packed => matches!(kind, 1..=6),
            32 => matches!(kind, 3 | 4 | 7),
            16 => matches!(kind, 1..=7),
            _ => matches!(kind, 1..=6),
        };
        if !known {
            return Err("index-source");
        }
        let i = (a & 31) as usize;
        let [Some(fmt), Some(hi), Some(lo), _] = self.streams_ext[i] else {
            return Err("index-stream");
        };
        let [Some(end_hi), Some(end_lo)] = self.limits_ext[i] else {
            return Err("index-limit");
        };
        if fmt & !4095 != 4096 {
            return Err("index-stream-format");
        }
        let begin = address(hi, lo).map_err(|_| "index-vertex-begin")?;
        let (mut start, mut stride) = (begin + u64::from((a >> 7) & 16383), u64::from(fmt & 4095));
        if let Some(element) = self.instance_element(i, instance)? {
            // As if every vertex was this one.
            start += u64::from(element) * stride;
            stride = 0;
        }
        Ok(VertexSource {
            start,
            limit: address(end_hi, end_lo).map_err(|_| "index-vertex-limit")?,
            stride,
            size: bits / 8,
            packed,
            channels,
            kind,
        })
    }
    fn vertex_word(
        &self,
        (id, instance): (u32, u32),
        attr: u16,
        read: &crate::fragment_texture::Read<'_>,
    ) -> Result<u32, &'static str> {
        let (slot, lane) = attribute_slot(attr)?;
        if let Some(value) = self.fixed_attribute(slot, lane)? {
            return Ok(value);
        }
        let source = self.vertex_source(slot, instance)?;
        if lane >= source.channels {
            return Ok(source.missing(lane));
        }
        let (start, size) = source.vertices(id, 1)?;
        let at = source.offset(lane);
        let data = read(
            start + at,
            source.size as usize,
            crate::fragment_texture::Snapshot::Vertex,
        )?;
        debug_assert!(at < size as u64);
        source.decode(lane, &data)
    }
    /// Run the vertex program for `count` array vertices and return what each
    /// one exports, with the pinned program. Only for draws that are not
    /// rasterized: no position, layer or viewport is checked.
    pub(crate) fn vertex_exports(
        &self,
        space: &GpuAddressSpace,
        ids: crate::layered::TriangleIds,
        count: u32,
        memory: &crate::fragment_texture::Read<'_>,
        read: &dyn Fn(u8, u32) -> Option<u32>,
        peek: &dyn Fn(u8) -> Option<Vec<u8>>,
    ) -> Result<(std::rc::Rc<[crate::layered::Exports]>, Vec<GpuMemoryRange>), &'static str> {
        if self.pipeline[0][0].is_some_and(|v| v & 1 != 0)
            || self.pipeline[2..=4]
                .iter()
                .any(|p| p[0].is_some_and(|v| v & 1 != 0) || (p[0].is_none() && p[1].is_some()))
        {
            return Err("stream-out-stage");
        }
        match self.pipeline[1] {
            [Some(0x11), _, Some(1..=255)] => {}
            [None, _, Some(1..=255)] => crate::layered::note("assumed-vertex-enabled"),
            _ => return Err("vertex-control"),
        }
        let [Some(hi), Some(lo)] = self.region else {
            return Err("region");
        };
        let program = address(hi, lo).map_err(|_| "region")?
            + u64::from(self.pipeline[1][1].ok_or("program")?);
        let source = |slot| self.vertex_source(slot, ids.instance);
        let inputs = crate::captures::Inputs::new(ids, count, &source, memory, read);
        let inputs = inputs.with_banks(peek);
        let input = CaptureInputs {
            inputs: &inputs,
            blocks: Default::default(),
        };
        crate::layered::vertex_exports(space, program, &inputs, &input)
    }
    /// The color outputs that the fragment program declares, one bit each.
    fn declared_outputs(&self, space: &GpuAddressSpace) -> Option<u8> {
        let base = address(self.region[0]?, self.region[1]?).ok()?;
        let at = GpuVa(base + u64::from(self.pipeline[5][1]?));
        let mut header = [0u8; 80];
        let pin = space.pin(at, 80, emulator_memory::Access::Read).ok()?;
        pin.read(&mut header).ok()?;
        let outputs = emulator_shader::sph::Header::parse(&header)?.fragment_outputs()?;
        Some(outputs.colors.iter().fold(0, |all, c| all | 1 << c.target))
    }
    pub(crate) fn layered_triangle(
        &self,
        space: &GpuAddressSpace,
        color: &ColorRegisters,
        ids: crate::layered::TriangleIds,
        [primitive, count]: [u32; 2],
        index_command: Option<(u32, Launch)>,
        faces: [Option<u32>; 2],
        clip_modes: [Option<u32>; 2],
        fill: crate::layered::Fill,
        independent: Option<u32>,
        second_mask: &dyn Fn(usize) -> Option<u32>,
        [vtx_images, images]: [&crate::fragment_texture::LaunchImages; 2],
        memory: &crate::fragment_texture::Read<'_>,
        read: &dyn Fn(u8, u8, u32) -> Option<u32>,
    ) -> Result<crate::layered::Raster, &'static str> {
        let mut test = None;
        let stencil = match self.disabled[3] {
            Some(0) => None,
            Some(1) if self.depth.has_stencil()? => self.stencil(fill.back_stencil)?,
            Some(1) => None,
            _ => return Err("stencil"),
        };
        let tests = |depth| {
            let test = || self.depth.color_test(color, depth, stencil);
            images.depth.get_or_init(test).as_ref().map_err(|e| *e)
        };
        // No color target, though others can stay bound. The shader is checked
        // later and must not export a color for them.
        let colorless = color.draw_format() == "disabled"
            && self
                .targets
                .is_some_and(|route| color.known_beside_zero(route));
        // The bound targets after the first that the program writes.
        let mut beside = self
            .targets
            .map_or(vec![], |route| color.beside_zero(route));
        beside.retain(|(slot, _)| second_mask(*slot) != Some(0));
        if !beside.is_empty() {
            let declared = self.declared_outputs(space).ok_or("pixel-header")?;
            beside.retain(|(slot, _)| declared >> slot & 1 != 0);
        }
        let depth = match self.disabled[0] {
            Some(0) if stencil.is_some() => {
                if !color.single_color_slice() || color.draw_format() == "disabled" && !colorless {
                    return Err("stencil-without-color");
                }
                test = Some(tests(false)?);
                None
            }
            Some(0) => None,
            Some(1) if self.depth.no_draw_target() => None,
            // As with every color masked, only the tests and what they store
            // are left.
            Some(1) if colorless && (stencil.is_some() || !beside.is_empty()) => {
                test = Some(tests(true)?);
                None
            }
            Some(1) if colorless => {
                if self.rt_layer != 0x10000
                    || self.pipeline[2..=4].iter().any(|p| {
                        p[0].is_some_and(|v| v & 1 != 0) || (p[0].is_none() && p[1].is_some())
                    })
                {
                    return Err("depth-stage");
                }
                if index_command.is_some() && self.depth.test_only() {
                    let z = tests(true)?;
                    test = Some(z);
                    Some(z.surface())
                } else {
                    Some(
                        if index_command.is_some() {
                            self.depth.indexed_target(color)
                        } else {
                            self.depth.fragment_target(color)
                        }
                        .map_err(|_| "depth-target")?,
                    )
                }
            }
            Some(1) if color.single_color_slice() && color.draw_format() != "disabled" => {
                test = Some(tests(true)?);
                None
            }
            _ => return Err("depth"),
        };
        // Nothing is written to target zero.
        let tests_only = colorless && depth.is_none() && (test.is_some() || !beside.is_empty());
        if index_command.is_some() {
            if depth.is_none()
                && !tests_only
                && !(crate::layered::trial() && color.draw_format() != "disabled")
            {
                return Err("index-depth-disabled");
            }
            if self.base_vertex.is_none() {
                crate::layered::note("assumed-base-zero");
            }
        }
        let blend = match self.disabled[1] {
            Some(0) => None,
            Some(1) if index_command.is_some() && depth.is_some() || tests_only => None,
            // Blending only exists for results that are not integers.
            Some(1)
                if independent == Some(1)
                    && depth.is_none()
                    && color.target_format(0) == Some(crate::R8_UINT) =>
            {
                crate::layered::note("integer-target-unblended");
                None
            }
            Some(1) if independent == Some(1) && depth.is_none() && self.mask != Some(0) => {
                let format = blend_format(color);
                if let Some(format) = format {
                    let mut regs = self.per_target_blend[0];
                    let decoded = match crate::blend::Blend::decode_for(format, regs) {
                        Ok(plan) => Ok(plan),
                        Err("blend-separate")
                            if crate::layered::trial()
                                && regs[0].is_none()
                                && regs[4].is_some()
                                && regs[5].is_some()
                                && regs[6].is_some() =>
                        {
                            regs[0] = Some(1);
                            let res = crate::blend::Blend::decode_for(format, regs);
                            if res.is_ok() {
                                crate::layered::note("assumed-blend-separate");
                            }
                            res
                        }
                        Err(reason) => Err(reason),
                    };
                    match decoded {
                        Ok(plan) => Some(plan),
                        Err(reason) => {
                            if crate::layered::trial() {
                                let [sep, op, src, dst, aop, asrc, adst] = self.per_target_blend[0];
                                crate::layered::note(match sep {
                                    None => "blend-sep-none",
                                    Some(0) => "blend-sep-0",
                                    Some(1) => "blend-sep-1",
                                    Some(_) => "blend-sep-other",
                                });
                                if sep.is_none() {
                                    crate::layered::note(
                                        if aop == op && asrc == src && adst == dst {
                                            "blend-alpha-matches-rgb"
                                        } else {
                                            "blend-alpha-differs"
                                        },
                                    );
                                    for (prefix, val) in
                                        [("src", src), ("dst", dst), ("asrc", asrc), ("adst", adst)]
                                    {
                                        crate::layered::note(match (prefix, val) {
                                            ("src", Some(1 | 0x4000)) => "b-src-zero",
                                            ("src", Some(2 | 0x4001)) => "b-src-one",
                                            ("src", Some(5 | 0x4302)) => "b-src-sa",
                                            ("src", Some(6 | 0x4303)) => "b-src-isa",
                                            ("dst", Some(1 | 0x4000)) => "b-dst-zero",
                                            ("dst", Some(2 | 0x4001)) => "b-dst-one",
                                            ("dst", Some(5 | 0x4302)) => "b-dst-sa",
                                            ("dst", Some(6 | 0x4303)) => "b-dst-isa",
                                            ("asrc", Some(1 | 0x4000)) => "b-asrc-zero",
                                            ("asrc", Some(2 | 0x4001)) => "b-asrc-one",
                                            ("asrc", Some(5 | 0x4302)) => "b-asrc-sa",
                                            ("asrc", Some(6 | 0x4303)) => "b-asrc-isa",
                                            ("adst", Some(1 | 0x4000)) => "b-adst-zero",
                                            ("adst", Some(2 | 0x4001)) => "b-adst-one",
                                            ("adst", Some(5 | 0x4302)) => "b-adst-sa",
                                            ("adst", Some(6 | 0x4303)) => "b-adst-isa",
                                            _ => "b-other",
                                        });
                                    }
                                }
                                for (val, ok, bad) in [
                                    (op, "blend-op-add", "blend-op-other"),
                                    (aop, "blend-aop-add", "blend-aop-other"),
                                ] {
                                    crate::layered::note(if matches!(val, Some(1 | 0x8006)) {
                                        ok
                                    } else {
                                        bad
                                    });
                                }
                                for (val, known, other) in [
                                    (src, "blend-src-known", "blend-src-other"),
                                    (dst, "blend-dst-known", "blend-dst-other"),
                                    (asrc, "blend-asrc-known", "blend-asrc-other"),
                                    (adst, "blend-adst-known", "blend-adst-other"),
                                ] {
                                    crate::layered::note(
                                        if matches!(
                                            val,
                                            Some(1 | 2 | 5 | 6 | 0x4000 | 0x4001 | 0x4302 | 0x4303)
                                        ) {
                                            known
                                        } else {
                                            other
                                        },
                                    );
                                }
                            }
                            return Err(reason);
                        }
                    }
                } else {
                    if crate::layered::trial() {
                        let format = color.target_format(0).unwrap_or(0);
                        crate::layered::note_text(format!("blend-fmt-other-{format:x}"));
                    }
                    return Err("blend");
                }
            }
            _ => {
                if crate::layered::trial() {
                    crate::layered::note(match independent {
                        None => "blend-indep-none",
                        Some(0) => "blend-indep-off",
                        Some(1) => "blend-indep-on",
                        Some(_) => "blend-indep-other",
                    });
                    if self.mask == Some(0) {
                        crate::layered::note("blend-mask-zero");
                    }
                    if depth.is_some() {
                        crate::layered::note("blend-with-depth");
                    }
                }
                return Err("blend");
            }
        };
        let blend = match depth.is_some() || tests_only || self.mask == Some(0) {
            true => blend,
            false => masked(color, blend, self.mask),
        };
        let cull = match (self.disabled[2], faces) {
            (Some(0), _) => None,
            (Some(1), [Some(front), Some(mode)]) => Some((front, mode)),
            _ => return Err("cull-controls"),
        };
        if self.origin != Some(0) {
            return Err("origin");
        }
        // Zero makes every component X, so that nothing could be seen. Games
        // leave it at that in pictures that are not empty.
        let unset = crate::layered::trial() && self.swizzle[0] == Some(0);
        if unset {
            crate::layered::note("assumed-swizzle-unset");
        }
        if self.scale != Some(1) || !unset && !matches!(self.swizzle[0], None | Some(0x6420)) {
            crate::layered::note_text(format!(
                "transform-{:x}-swizzle-{:x}",
                self.scale.unwrap_or(u32::MAX),
                self.swizzle[0].unwrap_or(u32::MAX)
            ));
            return Err("transform");
        }
        if depth.is_none() && !tests_only && self.mask.is_none_or(|m| m & !0x1111 != 0) {
            return Err("color-mask-bits");
        }
        if self.pipeline[0][0].unwrap_or(0) & 1 != 0 || self.pipeline[5][0] != Some(0x51) {
            return Err("stage-control");
        }
        if self.pipeline[1][0].is_none() && crate::layered::trial() {
            crate::layered::note("assumed-vertex-b");
        } else if self.pipeline[1][0] != Some(0x11) {
            return Err("vertex-control");
        }
        let base = address(
            self.region[0].ok_or("region")?,
            self.region[1].ok_or("region")?,
        )
        .map_err(|_| "region")?;
        let mut addresses = [0; 2];
        for (out, i) in addresses.iter_mut().zip([1, 5]) {
            if !matches!(self.pipeline[i][2], Some(1..=255)) {
                return Err("registers");
            }
            *out = base + self.pipeline[i][1].ok_or("program")? as u64;
        }
        if self.viewport.contains(&None) {
            return Err("viewport");
        }
        let viewport = self.viewport.map(|v| f32::from_bits(v.unwrap()));
        let fetch = DrawInputs {
            registers: self,
            instance: ids.instance,
            launch: vtx_images,
            read: memory,
        };
        let table = |mesh: &crate::meshes::Mesh, slots: &[u16], id| {
            self.draw_vertex_table(mesh, slots, (id, ids.instance), memory)
                .map_err(crate::layered::note)
                .ok()
        };
        // All vertices of a draw run together.
        let corners = |triangles: std::ops::Range<u32>| match index_command {
            Some((offset, launch)) => self.triangle_indices(offset, launch, triangles, memory),
            None => {
                let corners = triangles.map(|triangle| {
                    let first = ids.first - 3 * primitive + 3 * triangle;
                    [0, 1, 2].map(|i| first.wrapping_add(i))
                });
                Ok(std::rc::Rc::new(crate::meshes::Mesh::new(
                    corners.collect(),
                )))
            }
        };
        let triangles = vtx_images.triangles.get_or_init(|| {
            let all = corners(0..count).ok()?;
            if index_command.is_some() {
                match vertex_span(all.as_flattened()) {
                    Some(span) => _ = vtx_images.span.set(span),
                    None => crate::layered::note("vertices-read-alone"),
                }
            }
            Some(all)
        });
        let indexed = if index_command.is_some() {
            Some((
                match triangles {
                    Some(all) => all[primitive as usize],
                    None => corners(primitive..primitive + 1)?[0],
                },
                &fetch as &dyn crate::layered::Attributes,
                &table as &crate::accel::Tables<'_>,
            ))
        } else {
            None
        };
        // Outputs whose colors go nowhere.
        let dead = self.targets.map_or(0, |route| {
            color.dead_outputs(route, &|slot| match slot {
                0 => self.mask,
                _ => second_mask(slot),
            })
        });
        // What is wrong with a target only matters if the program writes it.
        let alone = beside.is_empty();
        let others = beside.into_iter().map(|(slot, other)| {
            let target = || {
                if !other.single_color_slice()
                    || !tests_only && !color.single_color_slice()
                    || self.rt_layer != 0x10000
                    || self.pipeline[2..=4].iter().any(|p| {
                        p[0].is_some_and(|v| v & 1 != 0) || (p[0].is_none() && p[1].is_some())
                    })
                {
                    return Err("dual-state");
                }
                let mut surface = other.procedural_target(0).map_err(|_| "dual-target")?;
                if !mask_allowed(&other, surface.format, second_mask(slot)) {
                    return Err("dual-mask");
                }
                surface.rect = other
                    .fragment_rect(surface.width, surface.height)
                    .map_err(|_| "dual-rect")?;
                let blend = match self.blend_targets[slot] {
                    Some(0) => None,
                    Some(1)
                        if independent == Some(1)
                            && other.target_format(0) == Some(crate::R8_UINT) =>
                    {
                        None
                    }
                    Some(1) if independent == Some(1) => {
                        let format = blend_format(&other).ok_or("dual-blend")?;
                        let registers = self.per_target_blend[slot];
                        Some(crate::blend::Blend::decode_for(format, registers)?)
                    }
                    _ => return Err("dual-blend"),
                };
                Ok((surface, masked(&other, blend, second_mask(slot))))
            };
            (slot as u8, target())
        });
        let others = others.collect();
        if crate::layered::trial()
            && depth.is_none()
            && self.mask != Some(0)
            && color.draw_format() == "disabled"
            && self.depth.no_draw_target()
        {
            crate::layered::note(match self.mask {
                None => "no-target-mask-none",
                Some(_) => "no-target-mask-nonzero",
            });
            crate::layered::note(if self.rt_layer == 0x10000 {
                "no-target-rt-single"
            } else {
                "no-target-rt-other"
            });
            crate::layered::note(
                if self.pipeline[2..=4]
                    .iter()
                    .any(|p| p[0].is_some_and(|v| v & 1 != 0))
                {
                    "no-target-mid-active"
                } else {
                    "no-target-mid-clean"
                },
            );
            crate::layered::note(match self.disabled[0] {
                Some(0) => "no-target-ztest-off",
                Some(1) => "no-target-ztest-on",
                _ => "no-target-ztest-other",
            });
            if let Some(route) = self.targets {
                let count = (route & 15).min(8);
                let mut missing = false;
                let mut enabled = false;
                for i in 0..count {
                    let slot = ((route >> (4 + 3 * i)) & 7) as usize;
                    match color.target_format(slot) {
                        Some(0) => {}
                        None => missing = true,
                        Some(_) => enabled = true,
                    }
                }
                crate::layered::note(if enabled {
                    "no-target-some-ct-enabled"
                } else if missing {
                    "no-target-some-ct-missing"
                } else {
                    "no-target-all-ct-disabled"
                });
            }
            if let (Some(hi), Some(lo), Some(off)) =
                (self.region[0], self.region[1], self.pipeline[5][1])
            {
                if let Ok(base) = address(hi, lo) {
                    if let Ok(pin) = space.pin(
                        GpuVa(base + u64::from(off)),
                        80,
                        emulator_memory::Access::Read,
                    ) {
                        let mut hdr = [0u8; 80];
                        if pin.read(&mut hdr).is_ok() {
                            if let Some(h) = emulator_shader::sph::Header::parse(&hdr) {
                                crate::layered::note(if h.words[0] & (1 << 16) != 0 {
                                    "no-target-frag-store-bit"
                                } else {
                                    "no-target-frag-no-store-bit"
                                });
                                crate::layered::note(if h.kills_pixels() {
                                    "no-target-frag-kill"
                                } else {
                                    "no-target-frag-no-kill"
                                });
                            }
                        }
                    }
                }
            }
        }
        crate::layered::raster(
            space,
            addresses,
            ids,
            indexed,
            viewport,
            self.visible_depths(clip_modes, viewport),
            fill,
            cull,
            blend,
            depth,
            test,
            color.single_color_slice(),
            others,
            dead,
            if depth.is_none()
                && (self.mask == Some(0)
                    || tests_only
                    || (crate::layered::trial()
                        && self.depth.no_draw_target()
                        && color.draw_format() == "disabled"))
            {
                if !(tests_only || self.targets.is_some_and(|r| color.only_target_zero(r)))
                    || self.rt_layer != 0x10000
                    || self.pipeline[2..=4]
                        .iter()
                        .any(|p| p[0].is_some_and(|v| v & 1 != 0))
                {
                    return Err("masked-routing");
                }
                let without_target = self.mask != Some(0) && !tests_only;
                if without_target {
                    crate::layered::note("no-target-all-disabled");
                }
                Some(
                    if crate::layered::trial() && without_target {
                        color.masked_rect()
                    } else {
                        color.fragment_rect(4096, 4096)
                    }
                    .map_err(|_| {
                        if crate::layered::trial() {
                            color.profile_rect(4096, 4096);
                        }
                        "masked-rect"
                    })?,
                )
            } else {
                None
            },
            primitive,
            self.texture_pools,
            memory,
            &|image| {
                image
                    .materialize(images, memory)
                    .map_err(crate::layered::note)
                    .ok()
            },
            &|stage, handle, sample, layer| {
                let bank = self.bindless_bank.ok_or("no-bank")?;
                let word = read(stage, bank as u8, u32::from(handle) * 4).ok_or("no-binding")?;
                let cache = if stage == 0 { vtx_images } else { images };
                // Once per binding: these reads pin memory.
                if word == 0
                    && sample
                    && crate::layered::trial()
                    && !cache.contains((handle, layer))
                {
                    for (side, adj_h) in [
                        ("prev", handle.checked_sub(1)),
                        ("next", handle.checked_add(1)),
                    ] {
                        if let Some(v) =
                            adj_h.and_then(|h| read(stage, bank as u8, u32::from(h) * 4))
                        {
                            if v != 0 {
                                match crate::fragment_texture::capture_view(
                                    cache,
                                    self.texture_pools,
                                    self.sampler_binding,
                                    v,
                                    sample,
                                    layer,
                                    memory,
                                ) {
                                    Ok(_) => crate::layered::note(if side == "prev" {
                                        "cb-prev-valid-tic"
                                    } else {
                                        "cb-next-valid-tic"
                                    }),
                                    Err(reason) => {
                                        crate::layered::note(if side == "prev" {
                                            "cb-prev-err"
                                        } else {
                                            "cb-next-err"
                                        });
                                        crate::layered::note(reason);
                                    }
                                }
                            }
                        }
                    }
                }
                cache.get((handle, layer), || {
                    crate::fragment_texture::capture_view(
                        cache,
                        self.texture_pools,
                        self.sampler_binding,
                        word,
                        sample,
                        layer,
                        memory,
                    )
                    .inspect_err(|reason| {
                        if *reason == "tic-layout" && crate::layered::trial() {
                            crate::layered::note(if word == 0 {
                                "tic-handle-zero"
                            } else {
                                "tic-handle-nonzero"
                            });
                            crate::layered::note(if word >> 20 == 0 {
                                "tsc-zero-index"
                            } else {
                                "tsc-nonzero-index"
                            });
                            crate::layered::note(if handle == 0 {
                                "cb-offset-zero"
                            } else {
                                "cb-offset-nonzero"
                            });
                            crate::layered::note(match self.sampler_binding {
                                Some(0) => "sampler-combined",
                                Some(1) => "sampler-separate",
                                _ => "sampler-unset",
                            });
                            if word == 0 {
                                crate::layered::note(match bank {
                                    0 => "cb-bank-0",
                                    1 => "cb-bank-1",
                                    2 => "cb-bank-2",
                                    3 => "cb-bank-3",
                                    _ => "cb-bank-other",
                                });
                                crate::layered::note(match handle {
                                    0..=7 => "cb-idx-lt-8",
                                    8..=31 => "cb-idx-8-31",
                                    32..=127 => "cb-idx-32-127",
                                    _ => "cb-idx-ge-128",
                                });
                                crate::layered::note(if handle % 2 == 0 {
                                    "cb-idx-even"
                                } else {
                                    "cb-idx-odd"
                                });
                                let prev = handle
                                    .checked_sub(1)
                                    .and_then(|h| read(stage, bank as u8, u32::from(h) * 4));
                                let next = handle
                                    .checked_add(1)
                                    .and_then(|h| read(stage, bank as u8, u32::from(h) * 4));
                                crate::layered::note(match prev {
                                    Some(v) if v != 0 => {
                                        if crate::fragment_texture::capture_view(
                                            cache,
                                            self.texture_pools,
                                            self.sampler_binding,
                                            v,
                                            sample,
                                            layer,
                                            memory,
                                        )
                                        .is_ok()
                                        {
                                            "cb-prev-valid-tic"
                                        } else {
                                            "cb-prev-nonzero"
                                        }
                                    }
                                    Some(_) => "cb-prev-zero",
                                    None => "cb-prev-oob",
                                });
                                crate::layered::note(match next {
                                    Some(v) if v != 0 => {
                                        if crate::fragment_texture::capture_view(
                                            cache,
                                            self.texture_pools,
                                            self.sampler_binding,
                                            v,
                                            sample,
                                            layer,
                                            memory,
                                        )
                                        .is_ok()
                                        {
                                            "cb-next-valid-tic"
                                        } else {
                                            "cb-next-nonzero"
                                        }
                                    }
                                    Some(_) => "cb-next-zero",
                                    None => "cb-next-oob",
                                });
                                let adj = [prev, next].into_iter().flatten().any(|v| v != 0);
                                crate::layered::note(if adj {
                                    "cb-adj-nonzero"
                                } else {
                                    "cb-adj-zero"
                                });
                                let mut other_bank_nonzero = false;
                                let mut any_other_bank_bound = false;
                                for b in 0u8..4 {
                                    if u32::from(b) == bank {
                                        continue;
                                    }
                                    if let Some(v) = read(stage, b, u32::from(handle) * 4) {
                                        any_other_bank_bound = true;
                                        if v != 0 {
                                            other_bank_nonzero = true;
                                        }
                                    }
                                }
                                crate::layered::note(if other_bank_nonzero {
                                    "other-bank-nonzero"
                                } else if any_other_bank_bound {
                                    "other-bank-zero"
                                } else {
                                    "other-bank-unbound"
                                });
                                let head_nonzero = (0u32..4).any(|h| {
                                    read(stage, bank as u8, h * 4).is_some_and(|v| v != 0)
                                });
                                crate::layered::note(if head_nonzero {
                                    "cb-head-nonzero"
                                } else {
                                    "cb-head-zero"
                                });
                            }
                            if sample && self.sampler_binding == Some(0) && word >> 20 != 0 {
                                if let Ok(tsc) = crate::fragment_texture::descriptor(
                                    self.texture_pools,
                                    memory,
                                    1,
                                    word >> 20,
                                ) {
                                    crate::layered::note(if tsc.iter().all(|&b| b == 0) {
                                        "tsc-entry-empty"
                                    } else {
                                        "tsc-entry-populated"
                                    });
                                } else {
                                    crate::layered::note("tsc-entry-unreadable");
                                }
                            }
                        }
                    })
                })
            },
            vtx_images,
            |slice| {
                // Experimental: an exported layer past the end of a volume
                // selects layer 0, as Direct3D specifies. Unverified for
                // Maxwell. The returned `slice` tells the caller.
                let slice = if crate::layered::trial()
                    && alone
                    && color.beyond_volume(slice)
                    && self.valid_shader_slice(color, 0)
                {
                    crate::layered::note("assumed-layer-zero");
                    0
                } else {
                    slice
                };
                if !self.valid_shader_slice(color, slice) {
                    if let Some(route) = self.targets {
                        color.profile_routes(route);
                    }
                    for b in self.blend_targets {
                        crate::layered::note(match b {
                            Some(0) => "blend-disabled",
                            Some(1) => "blend-enabled",
                            _ => "blend-unknown",
                        });
                    }
                    crate::layered::note("invalid-slice");
                    crate::layered::note_text(format!(
                        "invalid-slice-{slice}-instance-{}-first-{}",
                        ids.instance, ids.first
                    ));
                    crate::layered::note_text(color.volume_shape());
                    if crate::layered::trial() {
                        crate::layered::note(match self.mask {
                            None => "inv-mask-none",
                            Some(0) => "inv-mask-zero",
                            Some(_) => "inv-mask-nonzero",
                        });
                        crate::layered::note(if self.rt_layer == 0x10000 {
                            "inv-rt-single"
                        } else {
                            "inv-rt-other"
                        });
                        crate::layered::note(
                            if self.targets.is_some_and(|r| color.only_target_zero(r)) {
                                "inv-otz-true"
                            } else {
                                "inv-otz-false"
                            },
                        );
                        crate::layered::note(if color.procedural_target(slice).is_ok() {
                            "inv-pt-ok"
                        } else {
                            "inv-pt-err"
                        });
                        crate::layered::note(match color.target_format(0) {
                            Some(0) => "inv-ct0-disabled",
                            None => "inv-ct0-none",
                            Some(_) => "inv-ct0-other",
                        });
                    }
                    return Err(invalid());
                }
                let mut s = color.procedural_target(slice)?;
                if self.mask != Some(0) && !mask_allowed(color, s.format, self.mask) {
                    crate::layered::note("color-mask");
                    return Err(invalid());
                }
                // Intersect with the viewport without shrinking the backing
                // pitch or shifting the shader's pixel coordinates.
                s.rect = color.fragment_rect(s.width, s.height)?;
                Ok(s)
            },
            read,
        )
    }
}

#[cfg(test)]
mod indexed_tests {
    #[test]
    fn vertex_formats_decode_to_shader_words() {
        let source = |size, kind| VertexSource {
            start: 0x100,
            limit: 0x13f,
            stride: 16,
            size,
            packed: false,
            channels: 2,
            kind,
        };
        let f = f32::to_bits;
        for (size, kind, bytes, word) in [
            (2, 7, &[0x00, 0x3c][..], f(1.)),
            (2, 7, &[0x00, 0xc0], f(-2.)),
            (2, 7, &[0x01, 0x00], f(2f32.powi(-24))),
            (2, 2, &[0xff, 0xff], f(1.)),
            (2, 1, &[0x00, 0x80], f(-1.)),
            (2, 1, &[0x01, 0x80], f(-1.)),
            (1, 1, &[0x7f], f(1.)),
            (1, 2, &[51], f(0.2)),
            (1, 3, &[0xfe], -2i32 as u32),
            (1, 4, &[0xfe], 254),
            (1, 5, &[0xfe], f(254.)),
            (2, 6, &[0xfe, 0xff], f(-2.)),
            (4, 7, &[1, 2, 3, 4], 0x0403_0201),
            (4, 3, &[1, 2, 3, 0x84], 0x8403_0201),
        ] {
            assert_eq!(
                source(size, kind).decode(0, bytes),
                Ok(word),
                "{size} {kind}"
            );
            assert!(source(size, kind).decode(0, &[0; 3]).is_err());
        }
        let missing = |kind| [1, 2, 3].map(|lane| source(2, kind).missing(lane));
        assert_eq!(missing(7), [0, 0, f(1.)]);
        assert_eq!(missing(4), [0, 0, 1]);
        assert_eq!(source(2, 7).vertices(1, 3), Ok((0x110, 36)));
        assert!(source(2, 7).vertices(1, 4).is_err());
        assert!(source(2, 7).vertices(0, 0).is_err());
    }
    #[test]
    fn packed_vertex_components_come_from_one_word() {
        let mut r = Registers::default();
        for (o, v) in [
            (0x1c00, 0x1008),
            (0x1c04, 0),
            (0x1c08, 0x2000),
            (0x1f00, 0),
            (0x1f04, 0x200f),
        ] {
            r.write(o, v).unwrap();
        }
        // X = 511, Y = -512, Z = -1, W = 1, in the second vertex at byte 4.
        let word = 511 | 0x200 << 10 | 0x3ff << 20 | 1u32 << 30;
        let memory = |addr, len, _| {
            assert_eq!((addr, len), (0x200c, 4));
            Ok(word.to_le_bytes().to_vec())
        };
        let mut read = |kind: u32| {
            r.write(0x1160, 0x30 << 21 | kind << 27 | 4 << 7).unwrap();
            [0x80, 0x84, 0x88, 0x8c].map(|attr| r.vertex_word((1, 0), attr, &memory))
        };
        let f = |v: [f32; 4]| v.map(|v| Ok(v.to_bits()));
        assert_eq!(read(1), f([1., -1., -1. / 511., 1.]));
        assert_eq!(read(2), f([511. / 1023., 512. / 1023., 1., 1. / 3.]));
        assert_eq!(read(3), [511, -512i32 as u32, u32::MAX, 1].map(Ok));
        assert_eq!(read(4), [511, 512, 1023, 1].map(Ok));
        assert_eq!(read(5), f([511., 512., 1023., 1.]));
        assert_eq!(read(6), f([511., -512., -1., 1.]));
        assert!(read(7).iter().all(Result::is_err));
        // Without a vertex buffer it has the initial value of all attributes.
        let none = |_, _, _| panic!("no memory belongs to it");
        r.write(0x1160, 0x3a40_0040).unwrap();
        let fixed = [0x80, 0x84, 0x88, 0x8c].map(|attr| r.vertex_word((9, 0), attr, &none));
        assert_eq!(fixed, f([0., 0., 0., 1.]));
        r.write(0x1160, 0x2240_0040).unwrap();
        assert_eq!(r.vertex_word((9, 0), 0x80, &none), Err("index-source"));
        // The word of the third vertex would end past the stream.
        r.write(0x1160, 0x30 << 21 | 1 << 27 | 4 << 7).unwrap();
        assert!(r.vertex_word((2, 0), 0x80, &memory).is_err());
    }
    use super::*;
    #[test]
    fn visible_depths_need_a_covering_volume_and_pixel_clipping() {
        let mut r = Registers::default();
        let range = |visible| crate::layered::DepthRange {
            visible,
            culled: visible,
            clamp: [0., 1.],
        };
        let direct = [1., 1., 1., 0., 0., 0.];
        let centered = [1., 1., 0.5, 0., 0., 0.5];
        assert_eq!(
            r.visible_depths([None, Some(1)], direct),
            Err("clip-control-unset")
        );
        assert_eq!(
            r.visible_depths([Some(1), None], direct),
            Err("clip-range-unset")
        );
        r.clip[2] = Some(0f32.to_bits());
        r.clip[3] = Some(1f32.to_bits());
        for control in [1, 0x1801, 0x2801] {
            assert_eq!(
                r.visible_depths([Some(control), None], direct),
                Ok(range([0., 1.]))
            );
        }
        assert_eq!(
            r.visible_depths([Some(0), Some(1)], direct),
            Ok(range([0., 1.]))
        );
        // The -W..W volume covers the range under either transform.
        assert_eq!(
            r.visible_depths([Some(0), Some(0)], centered),
            Ok(range([0., 1.]))
        );
        assert_eq!(
            r.visible_depths([Some(0), Some(0)], direct),
            Ok(range([0., 1.]))
        );
        let [low, high] = [f64::NEG_INFINITY, f64::INFINITY];
        for (control, visible) in [
            (0x1019, [low, high]),
            (0x2019, [low, high]),
            (0x1009, [low, 1.]),
            (0x1011, [0., high]),
        ] {
            let found = r.visible_depths([Some(control), None], direct);
            assert_eq!(found, Ok(range(visible)));
        }
        // Clipping at the volume leaves what is inside of it to be clamped.
        let wide = [1., 1., 2., 0., 0., -0.5];
        for control in [0x1819, 0x2819] {
            let found = r.visible_depths([Some(control), None], wide);
            assert_eq!(found, Ok(range([-0.5, 1.5])));
        }
        // Clipping at the viewer only rejects what is wholly outside.
        for (control, visible, culled) in [
            (0x19, [low, high], [-0.5, 1.5]),
            (0x9, [low, 1.], [-0.5, 1.]),
            (0x11, [0., high], [0., 1.5]),
        ] {
            let found = r.visible_depths([Some(control), None], wide);
            let wanted = crate::layered::DepthRange {
                culled,
                ..range(visible)
            };
            assert_eq!(found, Ok(wanted));
        }
        for (state, viewport, reason) in [
            ([Some(0x819), None], direct, "clip-geometry-mode"),
            ([Some(0), None], direct, "clip-mode-unset"),
            ([Some(1), None], centered, "clip-depth-volume"),
            (
                [Some(1), None],
                [1., 1., f32::NAN, 0., 0., 0.],
                "clip-depth-volume",
            ),
        ] {
            assert_eq!(r.visible_depths(state, viewport), Err(reason));
        }
    }

    #[test]
    fn a_launch_keeps_what_the_packed_word_cannot_hold() {
        for word in [0, 0x4003_0000, 0x4fff_ffff, 0x5006_0007, u32::MAX] {
            assert_eq!(Launch::packed(word).word(), Some(word));
        }
        let launch = |first, count| Launch {
            topology: 4,
            first,
            count,
        };
        assert_eq!(launch(0xffff, 4095).word(), Some(0x4fff_ffff));
        assert_eq!(launch(0x10000, 3).word(), None);
        assert_eq!(launch(0, 4096).word(), None);
        assert_eq!(launch(0, 5868).triangles(), Some(1956));
        let most = 3 * Launch::MAX_TRIANGLES;
        assert_eq!(launch(0, most).triangles(), Some(Launch::MAX_TRIANGLES));
        for count in [0, 1, 5867, most + 3] {
            assert_eq!(launch(0, count).triangles(), None, "{count}");
        }
        for (word, triangles) in [
            (0x5002_0000, None),
            (0x5003_0000, Some(1)),
            (0x5006_0007, Some(4)),
            (0x6006_0000, None),
        ] {
            assert_eq!(Launch::packed(word).triangles(), triangles, "{word:x}");
        }
    }

    #[test]
    fn meshes_that_skip_vertices_are_still_read_together() {
        assert_eq!(vertex_span(&[7]), Some((7, 1)));
        assert_eq!(vertex_span(&[9, 4, 6]), Some((4, 6)));
        // Less than one vertex in twenty is used.
        assert_eq!(vertex_span(&[100, 130, 160]), Some((100, 61)));
        assert_eq!(vertex_span(&[0, 1, 191]), Some((0, 192)));
        assert_eq!(vertex_span(&[0, 1, 192]), None);
        assert_eq!(vertex_span(&[0, 1, u32::MAX]), None);
        assert_eq!(vertex_span(&[]), None);
    }

    #[test]
    fn a_dense_indexed_draw_reads_each_attribute_once() {
        let mut r = Registers::default();
        for (o, v) in [
            (0x1160, 0x38800000),
            (0x1c00, 0x1008),
            (0x1c04, 0),
            (0x1c08, 0x2000),
            (0x1f00, 0),
            (0x1f04, 0x201f),
        ] {
            r.write(o, v).unwrap();
        }
        let reads = std::cell::RefCell::new(Vec::new());
        let memory = |addr: u64, len: usize, _| {
            reads.borrow_mut().push((addr, len));
            let bytes = (addr..addr + len as u64).map(|a| (a - 0x2000) as u8);
            Ok::<_, &'static str>(bytes.collect::<Vec<u8>>())
        };
        // Vertices 1 to 3, eight bytes apart.
        let launch = crate::fragment_texture::LaunchImages::default();
        launch.span.set((1, 3)).unwrap();
        for id in [3, 1, 2, 3] {
            let word = r.draw_vertex_word((id, 0), 0x84, &launch, &memory).unwrap();
            let at = 8 * id as u8 + 4;
            assert_eq!(word.to_le_bytes(), [at, at + 1, at + 2, at + 3]);
            // Lanes the format lacks need no memory.
            let missing = r.draw_vertex_word((id, 0), 0x8c, &launch, &memory);
            assert_eq!(missing, Ok(1f32.to_bits()));
        }
        assert_eq!(*reads.borrow(), [(0x2008, 24)]);
        // Lanes have the same words, without another read.
        let ids: Lanes = std::array::from_fn(|i| 1 + i as u32 % 3);
        let together =
            |ids: &Lanes, attr, mask| r.draw_vertex_words((ids, 0), attr, mask, &launch, &memory);
        for attr in [0x80, 0x84, 0x88, 0x8c] {
            let each = ids.map(|id| r.draw_vertex_word((id, 0), attr, &launch, &memory).unwrap());
            assert_eq!(together(&ids, attr, Mask::MAX), Some(each), "{attr:x}");
        }
        let mut stray = ids;
        stray[5] = 4;
        assert!(together(&stray, 0x80, Mask::MAX).is_none());
        assert!(together(&stray, 0x80, !(1 << 5)).is_some());
        assert!(together(&ids, 0x90, Mask::MAX).is_none());
        assert_eq!(*reads.borrow(), [(0x2008, 24)]);
        reads.borrow_mut().clear();
        // A table has the same words, from one read for each run of vertices.
        let mesh = |ids: [u32; 3]| crate::meshes::Mesh::new(vec![ids]);
        let words = |ids: &[u32]| -> Vec<u32> {
            let lane = |id, i: u16| r.draw_vertex_word((id, 0), 0x80 + 4 * i, &launch, &memory);
            let each = ids.iter().flat_map(|&id| {
                [0, 1, 2, 3]
                    .map(|i| lane(id, i).unwrap())
                    .into_iter()
                    .chain([id, 0, 0, 0])
            });
            each.collect()
        };
        let (near, far) = (mesh([3, 1, 2]), mesh([3, 0, 3]));
        assert_eq!(
            (near.ids(), &near.indices()[..]),
            (&[1, 2, 3][..], &[2, 0, 1][..])
        );
        let table = |mesh: &_| r.draw_vertex_table(mesh, &[0], (true, 0), &memory);
        assert_eq!(table(&near).unwrap()[..], words(&[1, 2, 3]));
        assert_eq!(*reads.borrow(), [(0x2008, 24)]);
        assert_eq!(table(&far).unwrap()[..], words(&[0, 3]));
        assert!(table(&mesh([3, 4, 3])).is_err());
        // Other vertices are still read, or refused, one by one.
        assert!(r.draw_vertex_word((0, 0), 0x80, &launch, &memory).is_ok());
        assert!(r.draw_vertex_word((4, 0), 0x80, &launch, &memory).is_err());
        // A span past the end of the stream falls back the same way.
        reads.borrow_mut().clear();
        let launch = crate::fragment_texture::LaunchImages::default();
        launch.span.set((1, 4)).unwrap();
        assert!(r.draw_vertex_word((3, 0), 0x80, &launch, &memory).is_ok());
        assert!(r.draw_vertex_word((4, 0), 0x80, &launch, &memory).is_err());
        assert_eq!(*reads.borrow(), [(0x2018, 4)]);
    }

    #[test]
    fn a_stream_can_advance_with_the_instances() {
        let mut r = Registers::default();
        for (o, v) in [
            (0x1160, 0x38800000),
            (0x1164, 0x38800001),
            (0x1c00, 0x1008),
            (0x1c04, 0),
            (0x1c08, 0x2000),
            (0x1c0c, 1),
            (0x1f00, 0),
            (0x1f04, 0x201f),
            (0x1c10, 0x1008),
            (0x1c14, 0),
            (0x1c18, 0x2000),
            (0x1f08, 0),
            (0x1f0c, 0x201f),
        ] {
            r.write(o, v).unwrap();
        }
        let memory = |addr: u64, len: usize, _: crate::fragment_texture::Snapshot| {
            let bytes = (addr..addr + len as u64).map(|a| (a - 0x2000) as u8);
            Ok::<_, &'static str>(bytes.collect::<Vec<u8>>())
        };
        let starts = |r: &Registers, id, instance| {
            let word = r.vertex_word((id, instance), 0x80, &memory);
            word.map(|w| w.to_le_bytes()[0])
        };
        assert_eq!(starts(&r, 2, 1), Ok(16));
        r.first_stream_per_instance(true);
        for id in [0, 1, 900] {
            assert_eq!(starts(&r, id, 3), Ok(24));
        }
        assert!(starts(&r, 0, 4).is_err());
        // Every second one, then none of them, counted from the first.
        r.write(0x1c0c, 2).unwrap();
        assert_eq!(
            [2, 3, 4, 7].map(|i| starts(&r, 0, i)),
            [8, 8, 16, 24].map(Ok)
        );
        r.base_instance(2);
        assert_eq!([2, 3, 4].map(|i| starts(&r, 0, i)), [16, 16, 24].map(Ok));
        assert!(starts(&r, 0, 1).is_err());
        r.write(0x1c0c, 0).unwrap();
        assert_eq!([2, 9].map(|i| starts(&r, 0, i)), [16, 16].map(Ok));
        r.base_instance(0);
        r.write(0x1c0c, 1).unwrap();
        // Blocks, lanes and tables have the same.
        let launch = crate::fragment_texture::LaunchImages::default();
        launch.span.set((1, 3)).unwrap();
        let fetch = DrawInputs {
            registers: &r,
            instance: 3,
            launch: &launch,
            read: &memory,
        };
        let ids: Lanes = std::array::from_fn(|i| 1 + i as u32 % 3);
        use crate::layered::Attributes;
        assert!(fetch.one(2, 0x90).is_some() && !launch.per_instance.get());
        assert_eq!(fetch.one(2, 0x80).unwrap().to_le_bytes()[0], 24);
        assert!(launch.per_instance.get());
        let all = fetch.many(&ids, 0x80, Mask::MAX).unwrap();
        assert!(all.iter().all(|w| w.to_le_bytes()[0] == 24));
        let mesh = crate::meshes::Mesh::new(vec![[3, 1, 2]]);
        let table = |i| {
            r.draw_vertex_table(&mesh, &[0, 1], (false, i), &memory)
                .unwrap()
        };
        for instance in [3, 1] {
            let table = table(instance);
            for (vertex, words) in table.chunks_exact(8).enumerate() {
                let first = |w: u32| u32::from(w.to_le_bytes()[0]);
                assert_eq!(first(words[0]), 8 * instance);
                assert_eq!(first(words[4]), 8 * (vertex as u32 + 1));
            }
        }
    }

    #[test]
    fn projected_index_and_vertex_fetch_checks_inclusive_limits() {
        let mut r = Registers::default();
        for (o, v) in [
            (0x17c8, 0),
            (0x17cc, 0x1000),
            (0x17d0, 0),
            (0x17d4, 0x1007),
            (0x1434, u32::MAX),
            (0x1160, 0x38800000),
            (0x1c00, 0x1008),
            (0x1c04, 0),
            (0x1c08, 0x2000),
            (0x1f00, 0),
            (0x1f04, 0x2017),
        ] {
            r.write(o, v).unwrap();
        }
        let memory = |addr, len, usage| {
            use crate::fragment_texture::Snapshot;
            assert!(matches!(usage, Snapshot::Vertex | Snapshot::Kept(_)));
            match (addr, len) {
                (0x1002, 6) => Ok(vec![3, 0, 1, 0, 2, 0]),
                (0x1000, 8) => Ok(vec![4, 0, 3, 0, 1, 0, 2, 0]),
                (0x2014, 4) => Ok(2f32.to_le_bytes().to_vec()),
                _ => panic!("unexpected read"),
            }
        };
        assert_eq!(
            r.triangle_indices(0x17e8, Launch::packed(0x40030001), 0..1, &memory)
                .unwrap()[..],
            [[2, 0, 1]]
        );
        // The same three as a strip, and no fourth one.
        let strip = |word, range| r.triangle_indices(0x17e8, Launch::packed(word), range, &memory);
        assert_eq!(strip(0x50030001, 0..1).unwrap()[..], [[2, 0, 1]]);
        // The second triangle is turned, also if it is read alone.
        let both = [[3, 2, 0], [2, 1, 0]];
        assert_eq!(strip(0x50040000, 0..2).unwrap()[..], both);
        assert_eq!(strip(0x50040000, 1..2).unwrap()[..], both[1..]);
        assert!(strip(0x50040001, 0..2).is_err() && strip(0x50030001, 0..2).is_err());
        assert_eq!(
            r.vertex_word((2, 0), 0x84, &memory).unwrap(),
            2f32.to_bits()
        );
        assert_eq!(
            r.vertex_word((2, 0), 0x8c, &memory).unwrap(),
            1f32.to_bits()
        );
        assert!(r
            .triangle_indices(0x17e8, Launch::packed(0x40030002), 0..1, &memory)
            .is_err());
        assert!(r.vertex_word((3, 0), 0x80, &memory).is_err());
        r.write(0x1434, (-2i32) as u32).unwrap();
        assert!(r
            .triangle_indices(0x17e8, Launch::packed(0x40030001), 0..1, &memory)
            .is_err());
    }
}
