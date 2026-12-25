//! Original bounded B197 triangle and captured vertex/index input preparation.
use crate::{
    clear::ColorRegisters, ColorClear, ExecutionError as E, GpuAddressSpace, GpuMemoryRange, GpuVa,
};
use emulator_memory::Access;
use emulator_shader::{decode_program, emit, Program, Stage};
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
    pub(crate) fn shader_layered(&self) -> bool {
        self.rt_layer & 0x10000 != 0
    }

    // Only follow a vertex export when this draw actually selects it.
    // An enabled later graphics stage could replace the layer.
    pub(crate) fn valid_shader_slice(&self, color: &ColorRegisters, slice: u32) -> bool {
        self.rt_layer == 0x10000
            && self
                .targets
                .is_some_and(|route| color.only_target_zero(route))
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
    pub(crate) fn triangle_indices(
        &self,
        offset: u32,
        word: u32,
        triangle: u32,
        read: &crate::fragment_texture::Read<'_>,
    ) -> Result<[u32; 3], &'static str> {
        let width = match offset {
            0x17e4 => 4,
            0x17e8 => 2,
            0x17ec => 1,
            _ => return Err("index-launch"),
        };
        let count = (word >> 16) & 4095;
        if word >> 28 != 4 || count % 3 != 0 || count > 96 || triangle >= count / 3 {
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
        let first = u64::from((word & 65535) + 3 * triangle);
        let start = begin + first * width;
        if begin % width != 0 || start + 3 * width - 1 > limit {
            return Err("index-bounds");
        }
        let data = read(
            start,
            (3 * width) as usize,
            crate::fragment_texture::Snapshot::Vertex,
        )?;
        if data.len() != (3 * width) as usize {
            return Err("index-short");
        }
        let mut ids = [0; 3];
        for (id, raw) in ids.iter_mut().zip(data.chunks_exact(width as usize)) {
            let mut v = [0; 4];
            v[..raw.len()].copy_from_slice(raw);
            let base = self.base_vertex.unwrap_or(0) as i32;
            *id = u32::from_le_bytes(v)
                .checked_add_signed(base)
                .ok_or("index-overflow")?;
        }
        Ok(ids)
    }

    fn vertex_word(
        &self,
        id: u32,
        attr: u16,
        read: &crate::fragment_texture::Read<'_>,
    ) -> Result<u32, &'static str> {
        if !(0x80..0x280).contains(&attr) || attr % 4 != 0 {
            return Err("index-system");
        }
        let slot = usize::from((attr - 0x80) / 16);
        let lane = u32::from(attr % 16 / 4);
        let a = self.attributes_ext[slot].ok_or("index-attribute")?;
        if a & 0xc0000060 != 0 || (a >> 27) & 7 != 7 {
            return Err("index-source");
        }
        let channels = match (a >> 21) & 63 {
            1 => 4,
            2 => 3,
            4 => 2,
            18 => 1,
            _ => return Err("index-attribute-format"),
        };
        if lane >= channels {
            return Ok(if lane == 3 { 1f32.to_bits() } else { 0 });
        }
        let i = (a & 31) as usize;
        if self.instanced[i].unwrap_or(0) != 0 {
            return Err("index-instance");
        }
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
        let limit = address(end_hi, end_lo).map_err(|_| "index-vertex-limit")?;
        let start = begin
            + u64::from(id) * u64::from(fmt & 4095)
            + u64::from(((a >> 7) & 16383) + 4 * lane);
        if start % 4 != 0 || start + 3 > limit {
            return Err("index-vertex-bounds");
        }
        let data = read(start, 4, crate::fragment_texture::Snapshot::Vertex)?;
        Ok(u32::from_le_bytes(
            data.try_into().map_err(|_| "index-vertex-short")?,
        ))
    }
    pub(crate) fn layered_triangle(
        &self,
        space: &GpuAddressSpace,
        color: &ColorRegisters,
        ids: crate::layered::TriangleIds,
        primitive: u32,
        index_command: Option<(u32, u32)>,
        faces: [Option<u32>; 2],
        independent: Option<u32>,
        second_mask: &dyn Fn(usize) -> Option<u32>,
        images: &crate::fragment_texture::LaunchImages,
        memory: &crate::fragment_texture::Read<'_>,
        read: &dyn Fn(u8, u8, u32) -> Option<u32>,
    ) -> Result<crate::layered::Raster, &'static str> {
        let mut test = None;
        let depth = match self.disabled[0] {
            Some(0) => None,
            Some(1) if self.depth.no_draw_target() => None,
            Some(1)
                if color.draw_format() == "disabled"
                    && self
                        .targets
                        .is_some_and(|route| color.only_target_zero(route)) =>
            {
                if self.rt_layer != 0x10000
                    || self.pipeline[2..=4].iter().any(|p| {
                        p[0].is_some_and(|v| v & 1 != 0) || (p[0].is_none() && p[1].is_some())
                    })
                {
                    return Err("depth-stage");
                }
                if index_command.is_some() && self.depth.test_only() {
                    let z = images
                        .depth
                        .get_or_init(|| self.depth.color_test(color, memory))
                        .as_ref()
                        .map_err(|e| *e)?;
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
                test = Some(
                    images
                        .depth
                        .get_or_init(|| self.depth.color_test(color, memory))
                        .as_ref()
                        .map_err(|e| *e)?,
                );
                None
            }
            _ => return Err("depth"),
        };
        if index_command.is_some() {
            if depth.is_none() {
                return Err("index-depth-disabled");
            }
            if self.base_vertex.is_none() {
                crate::layered::note("assumed-base-zero");
            }
        }
        let blend = match self.disabled[1] {
            Some(0) => None,
            Some(1) if index_command.is_some() && depth.is_some() => None,
            Some(1)
                if independent == Some(1)
                    && depth.is_none()
                    && self.mask != Some(0)
                    && color.draw_format() == "rgb11f" =>
            {
                Some(crate::blend::Blend::decode(self.per_target_blend[0])?)
            }
            _ => return Err("blend"),
        };
        let cull = match (self.disabled[2], faces) {
            (Some(0), _) => None,
            (Some(1), [Some(front), Some(mode)]) => Some((front, mode)),
            _ => return Err("cull-controls"),
        };
        if self.disabled[3] != Some(0) {
            return Err("stencil");
        }
        if self.origin != Some(0) {
            return Err("origin");
        }
        if self.scale != Some(1) || !matches!(self.swizzle[0], None | Some(0x6420)) {
            return Err("transform");
        }
        if depth.is_none()
            && self
                .mask
                .is_none_or(|m| m & !0x1111 != 0 || (m != 0 && m & 1 == 0))
        {
            return Err("red-mask");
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
        let fetch = |id, attr| {
            self.vertex_word(id, attr, memory)
                .map_err(crate::layered::note)
                .ok()
        };
        let indexed = if let Some((offset, word)) = index_command {
            Some((
                self.triangle_indices(offset, word, primitive, memory)?,
                &fetch as &dyn Fn(u32, u16) -> Option<u32>,
            ))
        } else {
            None
        };
        let secondary = self.targets.and_then(|route| color.secondary(route));
        let second = if let Some((slot, other)) = secondary.as_ref() {
            crate::layered::note(match self.blend_targets[*slot] {
                Some(0) => "second-no-blend",
                Some(1) => "second-blend",
                _ => "second-blend-unknown",
            });
            if !color.single_color_slice()
                || !other.single_color_slice()
                || self.rt_layer != 0x10000
                || self.pipeline[2..=4]
                    .iter()
                    .any(|p| p[0].is_some_and(|v| v & 1 != 0) || (p[0].is_none() && p[1].is_some()))
                || depth.is_some()
                || test.is_some()
            {
                return Err("dual-state");
            }
            let mut surface = other.procedural_target(0).map_err(|_| "dual-target")?;
            let required = match surface.format {
                crate::R16_FLOAT | crate::R8_UNORM => 1,
                crate::RGB11_FLOAT => 0x111,
                _ => 0x1111,
            };
            if second_mask(*slot).is_none_or(|m| m & required != required) {
                return Err("dual-mask");
            }
            surface.rect = other
                .fragment_rect(surface.width, surface.height)
                .map_err(|_| "dual-rect")?;
            let second_blend = match self.blend_targets[*slot] {
                Some(0) => None,
                Some(1) if independent == Some(1) && surface.format == crate::RGB11_FLOAT => {
                    Some(crate::blend::Blend::decode(self.per_target_blend[*slot])?)
                }
                _ => return Err("dual-blend"),
            };
            Some((*slot as u8, surface, second_blend))
        } else {
            None
        };
        crate::layered::raster(
            space,
            addresses,
            ids,
            indexed,
            viewport,
            cull,
            blend,
            depth,
            test,
            color.single_color_slice(),
            second,
            if depth.is_none() && self.mask == Some(0) {
                if !self.targets.is_some_and(|r| color.only_target_zero(r))
                    || self.rt_layer != 0x10000
                    || self.pipeline[2..=4]
                        .iter()
                        .any(|p| p[0].is_some_and(|v| v & 1 != 0))
                {
                    return Err("masked-routing");
                }
                Some(color.fragment_rect(4096, 4096).map_err(|_| "masked-rect")?)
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
            &|handle, sample, layer| {
                let bank = self.bindless_bank.ok_or("no-bank")?;
                let word = read(4, bank as u8, u32::from(handle) * 4).ok_or("no-binding")?;
                images.get((handle, layer), || {
                    crate::fragment_texture::capture_view(
                        images,
                        self.texture_pools,
                        self.sampler_binding,
                        word,
                        sample,
                        layer,
                        memory,
                    )
                })
            },
            |slice| {
                if !(second.is_some() && slice == 0) && !self.valid_shader_slice(color, slice) {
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
                    return Err(invalid());
                }
                let mut s = color.procedural_target(slice)?;
                let required = match s.format {
                    crate::R16_FLOAT | crate::R8_UNORM => 1,
                    crate::RGB11_FLOAT => 0x111,
                    _ => 0x1111,
                };
                if self.mask != Some(0) && self.mask.unwrap_or(0) & required != required {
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
    use super::*;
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
            assert!(matches!(usage, crate::fragment_texture::Snapshot::Vertex));
            match (addr, len) {
                (0x1002, 6) => Ok(vec![3, 0, 1, 0, 2, 0]),
                (0x2014, 4) => Ok(2f32.to_le_bytes().to_vec()),
                _ => panic!("unexpected read"),
            }
        };
        assert_eq!(
            r.triangle_indices(0x17e8, 0x40030001, 0, &memory).unwrap(),
            [2, 0, 1]
        );
        assert_eq!(r.vertex_word(2, 0x84, &memory).unwrap(), 2f32.to_bits());
        assert_eq!(r.vertex_word(2, 0x8c, &memory).unwrap(), 1f32.to_bits());
        assert!(r.triangle_indices(0x17e8, 0x40030002, 0, &memory).is_err());
        assert!(r.vertex_word(3, 0x80, &memory).is_err());
        r.write(0x1434, (-2i32) as u32).unwrap();
        assert!(r.triangle_indices(0x17e8, 0x40030001, 0, &memory).is_err());
    }
}
