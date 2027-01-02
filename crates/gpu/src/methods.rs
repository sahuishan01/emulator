//! Original synchronous DMA reference executor. Register addresses/fields follow
//! NVIDIA's public MAXWELL_DMA_COPY_A interface; no vendor implementation is used.
use crate::draw::Launch;
use crate::resident::{self, Body, DeviceRows, Extent, Place, Residents};
use crate::{GpuAddressSpace, GpuMemoryError, GpuMemoryRange, GpuVa, MethodWrite};
use emulator_memory::{Access, BackingId, BackingRange};
use std::{ops::Range, rc::Rc};

pub const MAXWELL_DMA_COPY_A: u32 = 0xb0b5;
pub const MAXWELL_COMPUTE_B: u32 = 0xb1c0;
/// Graphics-engine classes without an executor yet: binding is accepted,
/// any class method written to them fails explicitly.
pub const KEPLER_INLINE_TO_MEMORY_B: u32 = 0xa140;
pub const FERMI_TWOD_A: u32 = 0x902d;
const GRAPHICS_CLASSES: [u32; 4] = [
    crate::MAXWELL_B,
    MAXWELL_COMPUTE_B,
    KEPLER_INLINE_TO_MEMORY_B,
    FERMI_TWOD_A,
];

/// Whether a channel whose allocated object context is `context` may bind
/// `class` with SET_OBJECT. A graphics context owns the whole graphics engine
/// (3D, compute, inline-to-memory, 2D) and may also bind the copy engine
/// (Z-A's NVN binds 0xb0b5 on subchannel 4 of its 3D channel); a copy-only
/// context binds only the copy class.
pub fn class_allowed(context: u32, class: u32) -> bool {
    if class == context || (class == MAXWELL_DMA_COPY_A && GRAPHICS_CLASSES.contains(&context)) {
        return true;
    }
    GRAPHICS_CLASSES.contains(&context) && GRAPHICS_CLASSES.contains(&class)
}

/// Configuration ranges of classes without an executor: 2D surface, clip,
/// ROP and pattern setup (below the solid-primitive methods from 0x580), CPU
/// pixel and memory blit setup (their triggers 0x838 / 0x8fc excluded) and
/// inline-to-memory geometry
/// (below LAUNCH_DMA 0x1b0). Writes here change nothing observable on their own.
fn configuration_only(class: u32, offset: u32) -> bool {
    match class {
        FERMI_TWOD_A => {
            offset == 0x100
                || (0x200..0x580).contains(&offset)
                // PIXELS_FROM_CPU setup (data trigger 0x838) and
                // PIXELS_FROM_MEMORY setup (blit trigger SRC_Y0_INT 0x8fc).
                || (0x800..0x838).contains(&offset)
                || (0x860..0x8fc).contains(&offset)
        }
        _ => false,
    }
}

const HOST_SET_REFERENCE: u32 = 0x50;
const HOST_SYNCPOINT_A: u32 = 0x70;
const HOST_SYNCPOINT_B: u32 = 0x74;
const HOST_SEMAPHORE_A: u32 = 0x10;
const HOST_SEMAPHORE_D: u32 = 0x1c;
/// SEMAPHORED operation field (bits 4:0).
const SEM_ACQUIRE: u32 = 1;
const SEM_RELEASE: u32 = 2;
const SEM_ACQ_GEQ: u32 = 4;
const SEM_ACQ_AND: u32 = 8;
/// SEMAPHORED RELEASE_WFI (bit 20) and RELEASE_SIZE 4 bytes (bit 24); bit 12
/// ACQUIRE_SWITCH only affects scheduling while a wait is pending.
const SEM_KNOWN_BITS: u32 = 0x1f | 1 << 12 | 1 << 20 | 1 << 24;

/// Host (PFIFO) methods, byte offsets below 0x100, valid on every subchannel.
const HOST_NOP: u32 = 0x08;
const HOST_FB_FLUSH: u32 = 0x24;
const HOST_MEM_OP_A: u32 = 0x28;
const HOST_MEM_OP_B: u32 = 0x2c;
const HOST_WFI: u32 = 0x78;
/// MEM_OP_B operations (bits 31:27) that only maintain L2: L2_SYSMEM_INVALIDATE
/// and L2_FLUSH_DIRTY. The reference model has no GPU cache, so they are exact.
const MEM_OP_L2_SYSMEM_INVALIDATE: u32 = 0x0e;
const MEM_OP_L2_FLUSH_DIRTY: u32 = 0x10;

/// Execute a host method. Synchronous in-order execution makes NOP, WFI and
/// flushes exact; semaphores, syncpoints and other host methods are not
/// modelled yet and fail explicitly.
fn host_method(subchannel: u8, offset: u32, data: u32) -> Result<(), ExecutionError> {
    match offset {
        HOST_NOP | HOST_FB_FLUSH | HOST_WFI | HOST_MEM_OP_A => Ok(()),
        HOST_MEM_OP_B
            if matches!(
                data >> 27,
                MEM_OP_L2_SYSMEM_INVALIDATE | MEM_OP_L2_FLUSH_DIRTY
            ) =>
        {
            Ok(())
        }
        _ => Err(ExecutionError::UnsupportedMethod { subchannel, offset }),
    }
}
/// NON_PIPELINED transfer, pitch source/destination, virtual addresses, one line.
pub const LINEAR_DMA_LAUNCH: u32 = 0x182;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_LAUNCHES: usize = 64;

pub(crate) fn preparation_span_limit() -> usize {
    if crate::layered::trial() {
        1 << 21
    } else {
        crate::address_space::MAX_BACKING_SPANS
    }
}

pub(crate) fn capacity(reason: &'static str) -> ExecutionError {
    if crate::layered::trial() {
        crate::layered::note(reason);
    }
    ExecutionError::Capacity
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExecutionLimits {
    pub bytes: usize,
    pub launches: usize,
}
impl ExecutionLimits {
    // Only for the opt-in headless probe. Keep one atomic transaction,
    // with unchanged per-mapping checks and larger aggregate budgets.
    pub(crate) fn channel() -> Self {
        if crate::layered::trial() {
            Self {
                bytes: 1024 * 1024 * 1024,
                launches: 8192,
            }
        } else {
            Self::default()
        }
    }
}
impl Default for ExecutionLimits {
    fn default() -> Self {
        Self {
            bytes: MAX_BYTES,
            launches: MAX_LAUNCHES,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExecutionStats {
    pub methods: usize,
    pub copy_launches: usize,
    pub copied_bytes: usize,
    pub clear_launches: usize,
    pub cleared_bytes: usize,
    pub draw_launches: usize,
    pub drawn_bytes: usize,
    /// LOAD_CONSTANT_BUFFER bytes (also counted in copied_bytes).
    pub constant_bytes: usize,
    /// Inline-to-memory, compute and semaphore payload bytes (also in
    /// copied_bytes).
    pub inline_bytes: usize,
    /// Compute launches whose threads all ended.
    pub compute_launches: usize,
    pub semaphore_releases: usize,
    pub semaphore_acquires: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecutionError {
    InvalidLimits,
    WrongAddressSpace,
    NotFront,
    UnboundSubchannel(u8),
    UnsupportedClass(u32),
    UnsupportedMethod {
        subchannel: u8,
        offset: u32,
    },
    InvalidAddressUpper(u32),
    UnsupportedLaunch(u32),
    UnsupportedColorState,
    UnsupportedDrawState,
    Shader(String),
    DrawInputFeedback,
    InputsNotSnapshotted,
    UninitializedRegister,
    EmptyCopy,
    Capacity,
    OverlappingCopy,
    Memory(GpuMemoryError),
    Macro(crate::macros::MacroError),
    /// A draw or clear after a 3D state write the model does not interpret
    /// (first such byte offset, then every distinct one recorded, sorted and
    /// capped at `UNMODELLED_CAP`); rendering it would silently ignore state.
    UnmodelledState {
        first: u32,
        offsets: Vec<u32>,
        operation: &'static str,
    },
    ConstantBuffer(&'static str),
    InlineToMemory(&'static str),
    InlineToMemoryLaunch(u32),
    /// A compute launch that is not modelled, or whose program failed.
    Compute(String),
    Semaphore(&'static str),
    SemaphoreOperation(u32),
    /// SYNCPOINTB waits and unknown bits (raw value).
    SyncpointOperation(u32),
    /// Acquire that would wait forever in synchronous execution.
    SemaphoreAcquire {
        address: u64,
        value: u32,
        payload: u32,
    },
}
impl std::fmt::Display for ExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Self::UnmodelledState {
            first,
            offsets,
            operation,
        } = self
        {
            write!(
                f,
                "GPU method execution error: UnmodelledState(first {first:#x}; {} offsets:",
                offsets.len()
            )?;
            for offset in offsets {
                write!(f, " {offset:#x}")?;
            }
            return write!(f, ") operation={operation}");
        }
        write!(f, "GPU method execution error: {self:?}")
    }
}
impl std::error::Error for ExecutionError {}
impl ExecutionError {
    /// The guest has not released it yet, or nothing can be prepared at all.
    pub(crate) fn must_fail(&self) -> bool {
        matches!(
            self,
            Self::SemaphoreAcquire { .. }
                | Self::InvalidLimits
                | Self::WrongAddressSpace
                | Self::NotFront
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct DmaRegisters {
    source_upper: Option<u32>,
    source_lower: Option<u32>,
    target_upper: Option<u32>,
    target_lower: Option<u32>,
    length: Option<u32>,
}
/// 3D-only state outside the draw/clear models.
#[derive(Clone, Debug, Default)]
struct ThreedExtra {
    threed: bool,
    /// CB_SIZE, CB_ADDRESS_HIGH, CB_ADDRESS_LOW, CB_POS (0x2380..=0x238c).
    constant: [Option<u32>; 4],
    // Snapshot the selector at bind time, independently per stage and bank.
    bindings: std::collections::BTreeMap<(u8, u8), (u64, u32)>,
    invalid_bindings: std::collections::BTreeSet<(u8, u8)>,
    report: [Option<u32>; 3],
    render_enable: [Option<u32>; 3],
    /// SET_RENDER_ENABLE_OVERRIDE: 1 ignores the condition and 2 never renders.
    render_override: u32,
    marker_pending: bool,
    triangle_list: bool,
    /// What is open is a strip.
    strip: bool,
    /// Inside BEGIN/END of a point list, which is only captured.
    point_list: bool,
    stream_out: crate::stream_out::StreamOut,
    next_instance: bool,
    instance: Option<u32>,
    base_instance: Option<u32>,
    array_first: Option<u32>,
    index_first: Option<u32>,
    index_size: Option<u32>,
    // State consumed only by programmable draws. Preserve values across
    // submissions and reject draws until their consumers are implemented.
    draw_only: std::collections::BTreeMap<u32, u32>,
    // Valid controls inert for the bounded triangle pipeline. Preserve the
    // register values for future shaders that use more hardware features.
    inactive: std::collections::BTreeMap<u32, u32>,
    /// First recorded 3D state write that the draw/clear models ignore.
    unmodelled: Option<u32>,
    /// Every distinct ignored 3D offset (at most `UNMODELLED_CAP`), for scoping.
    unmodelled_all: std::collections::BTreeSet<u32>,
    i2m: crate::i2m::I2m,
    compute: crate::compute::Registers,
}

/// Whether one draw's written pixels differ from each other. Reports a class
/// only: no pixel value, colour or hash leaves this function.
fn content_class<'a>(
    format: &str,
    stride: usize,
    buffers: impl Iterator<Item = &'a [u8]>,
) -> &'static str {
    let mut first: Option<&[u8]> = None;
    for buffer in buffers {
        if stride == 0 || buffer.len() % stride != 0 {
            return "mixed";
        }
        for pixel in buffer.chunks_exact(stride) {
            if *first.get_or_insert(pixel) != pixel {
                return "varied";
            }
        }
    }
    match first {
        None => "empty",
        Some(p) if p.iter().all(|&b| b == 0) => "zero",
        // Opaque black is as empty as zero in a displayable target.
        Some(p) if matches!(format, "rgba8" | "srgb8") && p[..3] == [0; 3] => "black",
        Some(_) => "flat",
    }
}

/// Run-length summary of draw outputs, in draw order (experiments only).
#[derive(Default)]
struct OutputTrail {
    draws: usize,
    groups: usize,
    /// Start of the current group and end of its latest draw (host time).
    started: Option<std::time::Instant>,
    ended: Option<std::time::Instant>,
    last: Option<(usize, &'static str, &'static str)>,
}
impl OutputTrail {
    fn timed() -> Self {
        Self {
            started: crate::layered::trial().then(std::time::Instant::now),
            ..Self::default()
        }
    }
    fn push(&mut self, format: &'static str, class: &'static str) {
        if self.last.is_none_or(|(_, f, c)| (f, c) != (format, class)) {
            self.close();
            self.last = Some((self.draws, format, class));
        }
        self.draws += 1;
        self.ended = Some(std::time::Instant::now());
    }
    fn close(&mut self) {
        if let Some((first, format, class)) = self.last.take() {
            self.groups += 1;
            if self.groups <= 200 {
                let end = self.draws - 1;
                crate::layered::note_text(format!("out-{first:04}-{end:04}-{format}-{class}"));
                if let (Some(a), Some(b)) = (self.started, self.ended) {
                    crate::layered::add(
                        format!("ms-{first:04}-{end:04}-{format}-{class}"),
                        b.duration_since(a).as_millis() as usize,
                    );
                }
            }
            // Untimed trails stay untimed.
            self.started = self.started.and(self.ended);
        }
    }
}
impl Drop for OutputTrail {
    fn drop(&mut self) {
        self.close();
    }
}

/// Distinct unmodelled offsets kept per 3D engine for error reports.
pub const UNMODELLED_CAP: usize = 512;
impl ThreedExtra {
    fn draw_error(&self, operation: &'static str) -> Option<ExecutionError> {
        self.unmodelled_error(operation).or_else(|| {
            self.draw_only
                .keys()
                .next()
                .map(|&first| ExecutionError::UnmodelledState {
                    first,
                    operation,
                    offsets: self
                        .draw_only
                        .keys()
                        .copied()
                        .take(UNMODELLED_CAP)
                        .collect(),
                })
        })
    }
    fn bind_constant(&mut self, stage: u8, data: u32) {
        let slot = (stage, ((data >> 4) & 31) as u8);
        self.bindings.remove(&slot);
        self.invalid_bindings.remove(&slot);
        if data & !0x1f1 != 0 {
            self.invalid_bindings.insert(slot);
            return;
        }
        if data & 1 == 0 {
            return;
        }
        if let [Some(size), Some(high), Some(low), _] = self.constant {
            let base = (u64::from(high) << 32) | u64::from(low);
            if (4..=CB_MAX).contains(&size)
                && high <= 255
                && low % 4 == 0
                && base + u64::from(size) <= 1 << 40
            {
                self.bindings.insert(slot, (base, size));
                return;
            }
        }
        self.invalid_bindings.insert(slot);
    }

    fn constant_address(&self, stage: u8, bank: u8, offset: u32) -> Option<u64> {
        let &(base, size) = self.bindings.get(&(stage, bank))?;
        (offset % 4 == 0 && offset.checked_add(4)? <= size).then(|| base + u64::from(offset))
    }

    // Normalize packed SUBSEQUENT launches after advancing the instance.
    // The explicit BEGIN path already lowers to a FIRST launch.
    fn advance_instance(&mut self, offset: u32) -> Result<u32, ExecutionError> {
        let first = match offset {
            0x1218 => 0x1214,
            0x17f0 | 0x17f4 | 0x17f8 => offset - 12,
            0x1214 | 0x17e4 | 0x17e8 | 0x17ec => {
                self.instance = Some(0);
                return Ok(offset);
            }
            _ => return Ok(offset),
        };
        self.instance = Some(
            self.instance
                .and_then(|i| i.checked_add(1))
                .ok_or(ExecutionError::UnsupportedDrawState)?,
        );
        Ok(first)
    }

    fn procedural_ids(
        &self,
        offset: u32,
        launch: Launch,
    ) -> Option<(crate::layered::TriangleIds, u32)> {
        let count = launch.triangles().filter(|n| *n <= 2)?;
        self.triangle_ids(offset, Launch { count: 3, ..launch })
            .map(|ids| (ids, count))
    }
    fn triangle_ids(
        &self,
        offset: u32,
        launch: Launch,
    ) -> Option<crate::shader_census::TriangleIds> {
        if offset != 0x1214 || launch.topology != 4 || launch.triangles() != Some(1) {
            return None;
        }
        Some(crate::shader_census::TriangleIds {
            first: self.vertex_id_base(launch.first)?,
            instance: self.base_instance?.checked_add(self.instance?)?,
        })
    }
    /// The vertex ID a shader sees for the first vertex of an array draw.
    fn vertex_id_base(&self, start: u32) -> Option<u32> {
        let mode = self.draw_only.get(&0x164c);
        match mode.or_else(|| self.inactive.get(&0x164c)).copied() {
            Some(0) => Some(0),
            Some(0x1000) => Some(start),
            None if start == 0 => Some(0),
            _ => None,
        }
    }

    /// Whether SET_POLY_OFFSET_FILL is on, which only the general path knows.
    fn offsets_depth(&self) -> bool {
        self.inactive.get(&0xdc8) == Some(&1)
    }
    /// The polygon offset of filled triangles, if it is on.
    fn conservative(&self) -> bool {
        self.inactive.get(&0x1148) == Some(&1)
    }
    fn fill(&self) -> Result<crate::layered::Fill, &'static str> {
        Ok(crate::layered::Fill {
            bias: self.depth_bias()?,
            conservative: self.conservative(),
            front: self.inactive.get(&0x191c).copied(),
            // Reset state has one stencil test for both sides.
            back_stencil: (self.inactive.get(&0x1594) == Some(&1)).then(|| {
                [0x1598, 0x159c, 0x15a0, 0x15a4, 0xf54, 0xf5c, 0xf58]
                    .map(|offset: u32| self.inactive.get(&offset).copied())
            }),
            clip: self.inactive.get(&0x1510).copied(),
        })
    }
    fn depth_bias(&self) -> Result<Option<crate::layered::DepthBias>, &'static str> {
        if !self.offsets_depth() {
            return Ok(None);
        }
        let value = |offset| {
            let value = self.inactive.get(&offset).map(|&v| f32::from_bits(v));
            value.filter(|v| v.is_finite()).ok_or("depth-bias-value")
        };
        let bias = crate::layered::DepthBias {
            slope: value(0x156c)?,
            // The register counts half steps: Mesa's nvc0 driver, following
            // NVIDIA's, writes twice the API's units. Unverified on Maxwell.
            units: value(0x15bc)? / 2.,
            clamp: value(0x187c)?,
        };
        if bias.units != 0. {
            crate::layered::note("assumed-depth-bias-unit");
        }
        crate::layered::note_text(format!(
            "depth-bias-slope-{}-units-{}-clamp-{}-control-{:?}",
            bias.slope,
            bias.units,
            bias.clamp,
            self.inactive.get(&0x1110)
        ));
        // One that moves nothing is like none.
        Ok((bias.slope != 0. || bias.units != 0.).then_some(bias))
    }

    fn stage_draw_state(&mut self, offset: u32, data: u32) -> bool {
        // The planner only accepts filled, single-sample triangles on target
        // zero, with culling and stencil disabled. Revisit these predicates
        // before extending that contract. Invalid writes still block a draw.
        if offset == 0x1438 {
            self.base_instance = Some(data);
            if crate::layered::trial() {
                self.draw_only.remove(&offset);
                return true;
            }
        }
        let inactive = match offset {
            // Z-cull stats and non-ZPASS counters have no raster effect.
            // Reports for them still fail at the report command.
            0x151c => data <= 1,
            // SET_STATISTICS_COUNTER: which geometry counters run.
            0xd68 => data <= 0xffff,
            0x1530 => matches!(data, 2..=4 | 16..=19 | 21..=24 | 26..=31),
            0x20c | 0xf8c | 0x1520 | 0x15e4 | 0x165c => data <= 1,
            0x1518 => f32::from_bits(data).is_finite() && f32::from_bits(data) > 0.0,
            0x1910 => data & !0xff1 == 0,
            0x1604 => data <= 0x1fff && data & 3 != 3,
            // All supported vertex inputs are fully supplied, no flat
            // varyings, calls, or shader-local load/store instructions.
            // The bounded fetcher requires a complete, pinned stream.
            // A failed pin still rejects the whole draw, never substitutes.
            0xf84 => data <= 255,
            0xf88 => true,
            // Only the general shader path can read vertex IDs.
            0x164c => matches!(data, 0 | 0x1000),
            0x1610 => data <= 0x3f,
            0x1684 => data <= 1,
            0xd64 => matches!(data, 0..=8 | 15),
            0x790 => data <= 255,
            0x798 => data <= 63,
            0x77c | 0x794 | 0x79c | 0x1450 => true,
            // Single-sample pipeline, no sample-mask export, iterated
            // blend, target-independent raster or alpha-to-coverage.
            0x2ec | 0xdd0 | 0xfb4 | 0x1528 | 0x1534 => data == 0,
            // Polygon offset is disabled for supported filled triangles.
            0x1110 => data <= 1,
            // SET_SLOPE_SCALE_DEPTH_BIAS, SET_DEPTH_BIAS and its clamp are read
            // only when SET_POLY_OFFSET_FILL (0xdc8) is on, see depth_bias.
            0x156c | 0x15bc | 0x187c => true,
            0x1118 => data == 0,
            // Only single-sample mode is supported. Reject a noncentral
            // first sample, even if other positions are unused.
            0x11e0 => data & 255 == 0x88,
            0x11e4..=0x11ec => true,
            // The bounded SPH decoder rejects sample-mask exports. Neither
            // usage bit can enable a mask absent from the fragment interface.
            0x300 => data <= 3,
            // SET_SPA_VERSION selects the same architecture the NV driver
            // advertises. Code and header validation still apply per shader.
            0x310 => data == crate::GM20B_SPA_VERSION,
            // Layered draws clip pixels by these controls, see
            // Registers::visible_depths. Draw::raster_depth rejects any
            // vertex outside the common -W..W XY, 0..W Z volume, and plan
            // requires Z scale 1, offset 0 and [0,1] viewport limits. There
            // neither legal Z range clips triangles, nor does any clip mode that only
            // removes geometry outside that volume: w=0 (0, 4), XY (2),
            // XYZ (3) or Z (5). Passthrough and W-filling modes, undefined
            // guard bands and reserved bits still block a draw.
            0xd7c => data <= 1,
            0x193c => data & !0x3c9f == 0 && matches!(data >> 11, 0 | 2..=5) && data & 6 != 6,
            0x74c => data <= 255,
            0xfd8 | 0xfdc | 0x12e4 | 0x19c0 => data <= 1,
            0x1130 => data & !0x13 == 0,
            0x1140 => data & !0x10 == 0,
            0x11f8 => data & !0x70 == 0,
            0x12e0 => data <= 2,
            0x16b4 => data <= 3,
            0xdac | 0xdb0 => data == 0x1b02,
            // deko3d Primer, gl_ClipDistance: unwritten distances default
            // to zero. decode_program rejects vertex SPH clip exports.
            0x1510 => data <= 255,
            0xdc8 | 0x1148 if crate::layered::trial() => data <= 1,
            // Line widths: every accepted draw is made of filled triangles.
            0x13b0 | 0x13b4 if crate::layered::trial() => {
                let width = f32::from_bits(data);
                width.is_finite() && width >= 0.
            }
            0xdc8 | 0x1148 | 0x12ec | 0x19c4 => data == 0,
            // SET_ANTI_ALIAS_ALPHA_CONTROL: alpha to coverage and alpha to one
            // apply only while anti-aliasing is on, and a draw with
            // SET_ANTI_ALIAS_ENABLE (0x1534) other than 0 is refused.
            0x153c => data & !0x11 == 0,
            0xf54..=0xf5c => data <= 255,
            0x1594 => data <= 1,
            // Back-face stencil operations and comparison, see fill. Other
            // draw paths require the stencil test itself (0x1380) to be off.
            0x1598..=0x15a0 => matches!(data, 0..=8 | 0x150a | 0x1e00..=0x1e03 | 0x8507 | 0x8508),
            0x15a4 => matches!(data, 1..=8 | 0x200..=0x207),
            0xfbc..=0xfc8 => data <= 0xffff && data & 1 != 0,
            0x191c => matches!(data, 0x900 | 0x901),
            0x1920 => matches!(data, 0x404 | 0x405 | 0x408),
            0x1a04..=0x1a1c => data & !0x1111 == 0,
            _ => false,
        };
        if inactive {
            self.inactive.insert(offset, data);
            self.draw_only.remove(&offset);
            return true;
        }
        let known = match offset {
            // Non-default fragment, instance and coverage controls never
            // affect a clear. Keep unsupported modes as draw blockers.
            0x210 | 0xf1c | 0xf40 | 0x11f0 | 0x1224 | 0x1438 if data == 0 => {
                self.draw_only.remove(&offset);
                return true;
            }
            0x754 if data == 1 => {
                self.draw_only.remove(&offset);
                return true;
            }
            0x210 | 0xf1c | 0xf40 | 0x11f0 if data == 1 => true,
            0x754 if data & !0x3f == 0 => true,
            0x1224 if data <= 15 && data & 3 != 3 => true,
            0x1438 | 0x1118 | 0x1110 => true,
            // Vertex, primitive assembly, line/point and polygon raster state.
            0x20c
            | 0x2ec
            | 0xd7c
            | 0xdac
            | 0xdb0
            | 0xdc8
            | 0xf84..=0xf8c
            | 0x1148
            | 0x1510
            | 0x1518
            | 0x1520
            | 0x15e4
            | 0x1604
            | 0x1610
            | 0x164c
            | 0x165c
            | 0x1684
            | 0x1910
            | 0x191c
            | 0x1920
            | 0x193c => true,
            // Shader local memory, sampler and programmable stage configuration.
            0x300 | 0x310 | 0x77c | 0x790..=0x79c | 0xd64 | 0x1450 | 0x1528 => true,
            // Fragment coverage, blend, alpha and stencil tests. These act on
            // fragment output. CLEAR_SURFACE uses its own channel mask.
            0x74c
            | 0xdd0
            | 0xf54..=0xf5c
            | 0xfb4
            | 0xfbc..=0xfc8
            | 0xfd8
            | 0xfdc
            | 0x1130
            | 0x1140
            | 0x11e0..=0x11ec
            | 0x11f8
            | 0x12e0
            | 0x12e4
            | 0x12ec
            | 0x1534
            | 0x153c
            | 0x1594..=0x15a4
            | 0x16b4
            | 0x19c0
            | 0x19c4
            | 0x1a04..=0x1a1c => true,

            // The general path takes this before, others know no such stream.
            0x1880 if data == 0 => {
                self.draw_only.remove(&offset);
                return true;
            }
            0x1880 if data == 1 => true,
            // Bind groups for the five programmable stages.
            0x2410..=0x2490 if (offset - 0x2410) % 32 == 0 => {
                let stage = ((offset - 0x2410) / 32) as u8;
                self.bind_constant(stage, data);
                if !self.invalid_bindings.iter().any(|&(s, _)| s == stage) {
                    self.draw_only.remove(&offset);
                    return true;
                }
                true
            }
            _ => false,
        };
        if known {
            self.inactive.remove(&offset);
            self.draw_only.insert(offset, data);
        }
        known
    }

    fn unmodelled_error(&self, operation: &'static str) -> Option<ExecutionError> {
        self.unmodelled
            .map(|first| ExecutionError::UnmodelledState {
                first,
                operation,
                offsets: self.unmodelled_all.iter().copied().collect(),
            })
    }
}
const CB_SIZE: u32 = 0x2380;
const CB_POS: u32 = 0x238c;
const CB_DATA_FIRST: u32 = 0x2390;
const CB_DATA_LAST: u32 = 0x23cc;
/// Unimplemented draw triggers must never be treated as state.
const THREED_ACTIONS: [u32; 2] = [0x1614, 0x1618];
/// The report semaphore of the compute class: address, payload and trigger.
const COMPUTE_REPORT: u32 = 0x1b0c;
/// Of its trigger: no flush, which changes nothing here as all writes are in
/// order, and a report of one word. The operation 0 is a release; waking the
/// host, reductions and traps are not modelled.
const COMPUTE_REPORT_NO_FLUSH: u32 = 1 << 2;
const COMPUTE_REPORT_ONE_WORD: u32 = 1 << 28;
/// Methods the draw model turns into draws.
/// The last instance of a draw that covered nothing. Dropped by every method
/// that does more than launch the next instance.
struct EmptyInstances {
    subchannel: u8,
    offset: u32,
    launch: Launch,
    instance: u32,
    /// How many instances in a row went through the whole draw.
    streak: u32,
    /// How many of the next instances are known to cover nothing.
    known: u32,
}
impl EmptyInstances {
    /// BEGIN and END, and the first vertex, first index and size of indices.
    const BETWEEN: [u32; 5] = [0x1614, 0x1618, 0xd74, 0x17dc, 0x17d8];
    fn survives(&self, write: &MethodWrite) -> bool {
        let offset = write.method_byte_offset();
        write.subchannel == self.subchannel
            && (Self::BETWEEN.contains(&offset) || DRAW_TRIGGERS.contains(&offset))
    }
    fn precedes(&self, offset: u32, launch: Launch, instance: u32) -> bool {
        (self.offset, self.launch) == (offset, launch)
            && self.instance.checked_add(1) == Some(instance)
    }
    /// How many instances to look ahead: few at first, as others may follow.
    fn ahead(&self) -> u32 {
        16 << (2 * self.streak.min(4))
    }
}

const DRAW_TRIGGERS: [u32; 10] = [
    0xd78, 0x17e0, 0x1214, 0x17e4, 0x17e8, 0x17ec, 0x1218, 0x17f0, 0x17f4, 0x17f8,
];
/// Bytes one constant-buffer upload run may hold (CB_SIZE is at most 64 KiB).
const CB_MAX: u32 = 0x1_0000;

/// Next LOAD_CONSTANT_BUFFER word address; advances CB_POS by 4.
fn constant_upload(regs: &mut [Option<u32>; 4]) -> Result<u64, ExecutionError> {
    let [Some(size), Some(high), Some(low), Some(pos)] = *regs else {
        return Err(ExecutionError::ConstantBuffer(
            "upload before CB_SIZE/ADDRESS/POS",
        ));
    };
    if size > CB_MAX || pos % 4 != 0 || pos.checked_add(4).is_none_or(|end| end > size) {
        return Err(ExecutionError::ConstantBuffer(
            "upload outside the constant buffer",
        ));
    }
    if high > 0xff || low % 4 != 0 {
        return Err(ExecutionError::InvalidAddressUpper(high));
    }
    regs[3] = Some(pos + 4);
    Ok((u64::from(high) << 32 | u64::from(low)) + u64::from(pos))
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MethodState {
    channels: [Option<EngineState>; 8],
    macros: crate::macros::MacroState,
    /// SEMAPHOREA (address upper), SEMAPHOREB (lower), SEMAPHOREC (payload).
    semaphore: [Option<u32>; 3],
    /// SYNCPOINTA payload (a wait threshold; increments ignore it).
    syncpoint_payload: Option<u32>,
    /// Last SET_REFERENCE value.
    reference: Option<u32>,
    /// GPU time for timestamped releases; set per submit by the channel.
    gpu_time_ns: Option<u64>,
    count_zpass: bool,
    zpass: u64,
}
impl MethodState {
    pub(crate) fn set_gpu_time(&mut self, time: Option<u64>) {
        self.gpu_time_ns = time;
    }
}
#[derive(Clone, Debug)]
enum EngineState {
    Dma(DmaRegisters),
    Color(
        crate::clear::ColorRegisters,
        Box<crate::draw::Registers>,
        Box<ThreedExtra>,
    ),
    /// Class without an executor: configuration writes are accepted (they
    /// have no effect until a trigger), every trigger fails explicitly.
    Unimplemented(u32),
    InlineToMemory(Box<crate::i2m::I2m>),
}
#[derive(Debug)]
enum CopyInput {
    Prepared,
    ConstantUpload,
    Memory(GpuMemoryRange),
    Solid {
        color: [u8; 4],
        mask: u32,
        previous: Option<GpuMemoryRange>,
    },
}
#[derive(Debug)]
struct Copy {
    depth: bool,
    source: CopyInput,
    target: GpuMemoryRange,
    /// Offsets and lengths of the only bytes of the target that are written, in
    /// ascending order, if not all are. The buffer has just these. A target
    /// with pieces is one backing range.
    pieces: Box<[(u16, u16)]>,
    buffer: Body,
}
impl Copy {
    /// The memory that is written, in the order of the buffer.
    fn written(&self) -> impl DoubleEndedIterator<Item = BackingRange> + '_ {
        let base = self.target.backing_ranges().next();
        let base = base.filter(|_| !self.pieces.is_empty());
        let whole = base.is_none().then(|| self.target.backing_ranges());
        let pieces = base.into_iter().flat_map(|base| {
            self.pieces.iter().map(move |&(at, length)| BackingRange {
                id: base.id,
                offset: base.offset + usize::from(at),
                length: usize::from(length),
            })
        });
        whole.into_iter().flatten().chain(pieces)
    }
    fn touches(&self, range: BackingRange) -> bool {
        self.target.backing_ranges().any(|t| overlaps(t, range))
            && (self.pieces.is_empty() || self.written().any(|t| overlaps(t, range)))
    }
}
/// What a run of a draw does to memory.
#[derive(Clone, Copy, PartialEq)]
enum Effect {
    Store,
    /// The run has four floats for each pixel.
    Blend(crate::blend::Blend),
    Max,
    /// Depths that the whole draw changed besides its colors.
    Depth,
}
/// How a draw tests and stores the depths among its runs.
struct DepthRule {
    depth: bool,
    reads: bool,
    compare: u32,
    packed_shift: Option<u32>,
}
/// Consecutive runs of a draw in one block. Separate pixels of small triangles
/// become one write that way, which has just their bytes.
struct Group {
    address: u64,
    /// Offset and length in memory.
    pieces: Vec<(usize, usize)>,
    bytes: Vec<u8>,
    effect: Effect,
    owner: Option<u8>,
}
impl Group {
    fn new(address: u64, bytes: Vec<u8>, effect: Effect, owner: Option<u8>) -> Self {
        Self {
            address,
            pieces: vec![(0, effect.stored(bytes.len()))],
            bytes,
            effect,
            owner,
        }
    }
    /// One group for each piece.
    fn split(&self) -> Vec<Group> {
        let scale = self.bytes.len() / self.pieces.iter().map(|p| p.1).sum::<usize>().max(1);
        let mut bytes = &self.bytes[..];
        let part = |&(at, length): &(usize, usize)| {
            let (piece, rest) = bytes.split_at(length * scale);
            bytes = rest;
            let address = self.address + at as u64;
            Self::new(address, piece.to_vec(), self.effect, self.owner)
        };
        self.pieces.iter().map(part).collect()
    }
    fn extent(&self) -> usize {
        self.pieces.last().map_or(0, |(at, length)| at + length)
    }
    /// Whether the run could be added. Runs in descending or repeated places
    /// are left out, as the order of writes matters.
    fn add(&mut self, address: u64, bytes: &[u8], effect: Effect, owner: Option<u8>) -> bool {
        let length = effect.stored(bytes.len());
        let end = self.address + self.extent() as u64;
        let block = self.address >> COPY_BLOCK;
        let fits = (effect, owner) == (self.effect, self.owner)
            && length != 0
            && address >= end
            && (address + length as u64 - 1) >> COPY_BLOCK == block;
        if fits {
            self.pieces
                .push(((address - self.address) as usize, length));
            self.bytes.extend_from_slice(bytes);
        }
        fits
    }
}
impl Effect {
    /// Bytes in memory for the bytes of a run.
    fn stored(&self, length: usize) -> usize {
        match self {
            Self::Blend(plan) => length / 16 * plan.pixel_bytes(),
            _ => length,
        }
    }
}
/// What all writes before `upto` leave in a block that many of them touch.
#[derive(Debug)]
struct Fold {
    upto: usize,
    bytes: [u8; 1 << COPY_BLOCK],
    known: [bool; 1 << COPY_BLOCK],
}
/// Prepared writes in order, indexed by the backing blocks they touch. Targets
/// never change once pushed, so the index always covers every entry.
#[derive(Debug, Default)]
struct CopyList {
    items: Vec<Copy>,
    blocks: std::collections::HashMap<CopyBlock, Vec<usize>>,
    /// The subset of `blocks` that is not an explicit constant upload.
    foreign: std::collections::HashMap<CopyBlock, Vec<usize>>,
    /// Writes before this one have their final bytes.
    settled: usize,
    folds: std::cell::RefCell<std::collections::HashMap<CopyBlock, Box<Fold>>>,
}
/// Log2 bytes per indexed block, and the block's number.
type CopyBlock = (BackingId, u32, usize);
const COPY_BLOCK: u32 = 10;
/// Blocks of long ranges, such as whole images. A range is in one kind only.
const COPY_BLOCK_LONG: u32 = 16;
/// Writes to a block that a read goes through before it makes a summary.
const FOLD_AFTER: usize = 24;
impl std::ops::Deref for CopyList {
    type Target = [Copy];
    fn deref(&self) -> &[Copy] {
        &self.items
    }
}
impl CopyList {
    fn try_reserve(&mut self, n: usize) -> Result<(), std::collections::TryReserveError> {
        self.items.try_reserve(n)
    }
    fn blocks(range: BackingRange, shift: u32) -> impl Iterator<Item = CopyBlock> {
        let end = match range.length {
            0 => range.offset >> shift,
            n => ((range.offset + n - 1) >> shift) + 1,
        };
        (range.offset >> shift..end).map(move |block| (range.id, shift, block))
    }
    /// The blocks that a write of the range is listed under.
    fn listed(range: BackingRange) -> impl Iterator<Item = CopyBlock> {
        let long = range.length >= 1 << COPY_BLOCK_LONG;
        Self::blocks(range, if long { COPY_BLOCK_LONG } else { COPY_BLOCK })
    }
    /// All blocks that may list a write to the range.
    fn searched(range: BackingRange) -> impl Iterator<Item = CopyBlock> {
        Self::blocks(range, COPY_BLOCK).chain(Self::blocks(range, COPY_BLOCK_LONG))
    }
    fn push(&mut self, copy: Copy) {
        let index = self.items.len();
        let foreign = !matches!(copy.source, CopyInput::ConstantUpload);
        for block in copy.target.backing_ranges().flat_map(Self::listed) {
            let entries = self.blocks.entry(block).or_default();
            if entries.last() != Some(&index) {
                entries.push(index);
                if foreign {
                    self.foreign.entry(block).or_default().push(index);
                }
            }
        }
        self.items.push(copy);
    }
    /// Every write among the first `limit` that can overlap `source`, in order.
    fn near(&self, source: &GpuMemoryRange, limit: usize) -> impl Iterator<Item = &Copy> {
        let mut found = Vec::new();
        for block in source.backing_ranges().flat_map(Self::searched) {
            if let Some(entries) = self.blocks.get(&block) {
                found.extend_from_slice(&entries[..entries.partition_point(|&i| i < limit)]);
            }
        }
        found.sort_unstable();
        found.dedup();
        found.into_iter().map(|i| &self.items[i])
    }
    /// Whether any write other than a constant upload touches `source`.
    fn foreign_write(&self, source: &GpuMemoryRange) -> bool {
        source.backing_ranges().any(|input| {
            Self::searched(input)
                .filter_map(|block| self.foreign.get(&block))
                .flatten()
                .any(|&i| self.items[i].touches(input))
        })
    }
    /// Whether a write from number `first` on touches `source`.
    fn written_since(&self, source: &GpuMemoryRange, first: usize) -> bool {
        let later = self.items.get(first..).unwrap_or_default();
        if later.is_empty() {
            return false;
        }
        source.backing_ranges().any(|input| {
            // Whatever is shorter, the new writes or the places they can be.
            if later.len() <= input.length >> COPY_BLOCK {
                later.iter().any(|c| c.touches(input))
            } else {
                Self::searched(input)
                    .filter_map(|block| self.blocks.get(&block))
                    .flat_map(|entries| &entries[entries.partition_point(|&i| i < first)..])
                    .any(|&i| self.items[i].touches(input))
            }
        })
    }
    /// Whether the bytes of a write are here and will not change.
    fn foldable(&self, index: usize) -> bool {
        let copy = &self.items[index];
        match &copy.buffer {
            // Those of a clear that go to the device do so before any read.
            Body::Superseded | Body::Repeated { .. } => true,
            Body::Device { rows, .. } => rows.fetched(),
            Body::Ready(_) => {
                let source = &copy.source;
                index < self.settled
                    || matches!(source, CopyInput::Prepared | CopyInput::ConstantUpload)
            }
        }
    }
    /// Bring the summary of a block up to date with the listed writes, as far
    /// as they are final.
    fn fold(&self, fold: &mut Fold, block: CopyBlock, lists: [&[usize]; 2], limit: usize) {
        let origin = block.2 << COPY_BLOCK;
        let range = BackingRange {
            id: block.0,
            offset: origin,
            length: 1 << COPY_BLOCK,
        };
        let mut new = lists.map(|l| &l[l.partition_point(|&i| i < fold.upto)..]);
        while let Some(&index) = new.iter().filter_map(|l| l.first()).min() {
            if !self.foldable(index) {
                fold.upto = index;
                return;
            }
            for list in &mut new {
                if list.first() == Some(&index) {
                    *list = &list[1..];
                }
            }
            let copy = &self.items[index];
            if copy.buffer.superseded() {
                continue;
            }
            let mut at = 0;
            for target in copy.written() {
                if overlaps(range, target) {
                    let from = origin.max(target.offset);
                    let to = (origin + range.length).min(target.offset + target.length);
                    let bytes = &copy.buffer[at + from - target.offset..][..to - from];
                    fold.bytes[from - origin..to - origin].copy_from_slice(bytes);
                    fold.known[from - origin..to - origin].fill(true);
                }
                at += target.length;
            }
        }
        fold.upto = limit;
    }
    /// Apply the first `limit` writes to bytes read from `source`. Works from
    /// the newest write back and stops once every byte of a block is known: a
    /// batch can rewrite the same constant buffer thousands of times. A block
    /// where that takes many steps gets a summary, so that thousands of small
    /// reads between small writes do not all repeat them.
    fn overlay(&self, source: &GpuMemoryRange, output: &mut [u8], limit: usize) {
        const SIZE: usize = 1 << COPY_BLOCK;
        let mut base = 0;
        for input in source.backing_ranges() {
            let visible = |block: CopyBlock| {
                let entries = self.blocks.get(&block).map_or(&[][..], |e| e);
                &entries[..entries.partition_point(|&i| i < limit)]
            };
            let mut long = (usize::MAX, &[][..]);
            for block in Self::blocks(input, COPY_BLOCK) {
                let origin = block.2 << COPY_BLOCK;
                let outer = origin >> COPY_BLOCK_LONG;
                if long.0 != outer {
                    long = (outer, visible((input.id, COPY_BLOCK_LONG, outer)));
                }
                // Both lists are in order, and a write can be in both.
                let mut lists = [visible(block), long.1];
                if lists.iter().all(|l| l.is_empty()) {
                    continue;
                }
                let folds = &mut *self.folds.borrow_mut();
                let mut fold = folds.get_mut(&block).filter(|f| f.upto <= limit);
                let after =
                    |upto: usize| lists.map(|l: &[usize]| &l[l.partition_point(|&i| i < upto)..]);
                let newer = after(fold.as_ref().map_or(0, |f| f.upto));
                if newer.iter().map(|l| l.len()).sum::<usize>() > FOLD_AFTER {
                    // A read of earlier writes than a summary has gets none.
                    if fold.is_none() && !folds.contains_key(&block) {
                        folds.insert(
                            block,
                            Box::new(Fold {
                                upto: 0,
                                bytes: [0; SIZE],
                                known: [false; SIZE],
                            }),
                        );
                    }
                    fold = folds.get_mut(&block).filter(|f| f.upto <= limit);
                    if let Some(fold) = &mut fold {
                        self.fold(fold, block, lists, limit);
                    }
                }
                let fold = fold.as_deref();
                lists = after(fold.map_or(0, |f| f.upto));
                let low = origin.max(input.offset);
                let high = (origin + SIZE).min(input.offset + input.length);
                let mut known = [false; SIZE];
                let mut missing = high - low;
                while missing != 0 {
                    let Some(&index) = lists.iter().filter_map(|l| l.last()).max() else {
                        break;
                    };
                    for list in &mut lists {
                        if list.last() == Some(&index) {
                            *list = &list[..list.len() - 1];
                        }
                    }
                    let copy = &self.items[index];
                    let near = BackingRange {
                        id: input.id,
                        offset: low,
                        length: high - low,
                    };
                    if copy.buffer.superseded()
                        || !copy.target.backing_ranges().any(|t| overlaps(t, near))
                    {
                        continue;
                    }
                    // Later spans of one target win, so walk them backwards.
                    let mut end = copy.buffer.len();
                    for target in copy.written().rev() {
                        end -= target.length;
                        if target.id != input.id {
                            continue;
                        }
                        let from = low.max(target.offset);
                        let to = high.min(target.offset + target.length);
                        if from >= to {
                            continue;
                        }
                        let known = &mut known[from - origin..to - origin];
                        // The bytes may have to be fetched from a device.
                        if known.iter().all(|&k| k) {
                            continue;
                        }
                        let bytes = &copy.buffer[end + from - target.offset..][..to - from];
                        let out = &mut output[base + from - input.offset..][..to - from];
                        if missing == high - low {
                            out.copy_from_slice(bytes);
                            known.fill(true);
                            missing -= to - from;
                            continue;
                        }
                        for ((out, byte), known) in out.iter_mut().zip(bytes).zip(known) {
                            if !*known {
                                (*out, *known) = (*byte, true);
                                missing -= 1;
                            }
                        }
                    }
                }
                if let Some(fold) = fold.filter(|_| missing != 0) {
                    let out = &mut output[base + low - input.offset..][..high - low];
                    let part = low - origin..high - origin;
                    let old = fold.bytes[part.clone()]
                        .iter()
                        .zip(&fold.known[part.clone()]);
                    for ((out, known), (byte, there)) in out.iter_mut().zip(&known[part]).zip(old) {
                        if !*known && *there {
                            *out = *byte;
                        }
                    }
                }
            }
            base += input.length;
        }
    }
    /// Snapshot the inputs of write `index` as seen after all earlier writes.
    fn resolve(&mut self, index: usize) -> Result<(), ExecutionError> {
        let Some(buffer) = self.items[index].buffer.ready_mut() else {
            self.settled = self.settled.max(index + 1);
            return Ok(());
        };
        let mut buffer = std::mem::take(buffer);
        let result = self.items[index]
            .source
            .resolve(&mut buffer, |source, out| {
                read_before(source, out, self, index)
            });
        self.items[index].buffer = buffer.into();
        if result.is_ok() {
            self.settled = self.settled.max(index + 1);
        }
        result
    }
}
impl CopyInput {
    fn resolve(
        &self,
        buffer: &mut [u8],
        read: impl Fn(&GpuMemoryRange, &mut [u8]) -> Result<(), ExecutionError>,
    ) -> Result<(), ExecutionError> {
        match self {
            CopyInput::Prepared | CopyInput::ConstantUpload => {}
            CopyInput::Memory(source) => read(source, buffer)?,
            CopyInput::Solid {
                color,
                mask,
                previous,
            } => {
                if let Some(source) = previous {
                    read(source, buffer)?;
                }
                if *mask == 15 {
                    for chunk in buffer.chunks_mut(4) {
                        chunk.copy_from_slice(&color[..chunk.len()]);
                    }
                    return Ok(());
                }
                for pixel in buffer.chunks_exact_mut(4) {
                    for component in 0..pixel.len() {
                        if mask & (1 << component) != 0 {
                            pixel[component] = color[component];
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
#[derive(Debug)]
pub(crate) struct PreparedBatch {
    depth_clears: Vec<crate::DepthClear>,
    state: MethodState,
    copies: CopyList,
    residents: Residents,
    space: crate::AddressSpaceId,
    clears: Vec<crate::ColorClear>,
    pub(crate) graphics_order: Vec<bool>, // false=clear, true=draw
    draws: Vec<crate::Draw>,
    draw_inputs: Vec<GpuMemoryRange>,
    texture_inputs: Vec<Rc<GpuMemoryRange>>,
    constant_inputs: Vec<GpuMemoryRange>,
    depth_inputs: Vec<GpuMemoryRange>,
    byte_limit: usize,
    snapshot_bytes: usize,
    /// Part of `drawn_bytes` whose writes are on the device.
    device_drawn: usize,
    /// Bytes of the device's writes that no later one replaces.
    device_held: usize,
    /// What layered draws read and dropped again: work, not held memory.
    read_bytes: usize,
    inputs_snapshotted: bool,
    resolved_copies: usize,
    stats: ExecutionStats,
    /// Syncpoint indices raised by SYNCPOINTB increments, in order.
    syncpoint_increments: Vec<u32>,
}
impl PreparedBatch {
    pub(crate) fn depth_clears(&self) -> &[crate::DepthClear] {
        &self.depth_clears
    }
    pub(crate) fn next_state(&self) -> MethodState {
        self.state.clone()
    }
    pub(crate) fn clears(&self) -> &[crate::ColorClear] {
        &self.clears
    }
    pub(crate) fn draws(&self) -> &[crate::Draw] {
        &self.draws
    }
    #[cfg(test)]
    pub(crate) fn passed_samples(&self) -> u64 {
        self.state.zpass
    }
    pub(crate) fn stats(&self) -> ExecutionStats {
        self.stats
    }
    pub(crate) fn write_ranges(&self) -> impl Iterator<Item = BackingRange> + '_ {
        self.copies.iter().flat_map(Copy::written)
    }
    pub(crate) fn read_after(
        &self,
        source: &GpuMemoryRange,
        output: &mut [u8],
    ) -> Result<(), ExecutionError> {
        if !self.inputs_snapshotted {
            return Err(ExecutionError::InputsNotSnapshotted);
        }
        if output.len() > MAX_BYTES {
            return Err(capacity("projection-bytes"));
        }
        read_projected(source, output, &self.copies)
    }
    pub(crate) fn snapshot_inputs(&mut self) -> Result<(), ExecutionError> {
        {
            for index in self.resolved_copies..self.copies.len() {
                self.copies.resolve(index)?;
            }
            self.inputs_snapshotted = true;
            self.resolved_copies = self.copies.len();
        }
        Ok(())
    }
    pub(crate) fn verify_frame_pixels(&self, pixels: &[u8]) -> Result<(), String> {
        let clear = self.clears.first().ok_or("Missing frame clear")?;
        let row_bytes = clear.width as usize * 4;
        let rows = clear.height as usize;
        if pixels.len() != row_bytes * rows || self.copies.len() < rows {
            return Err("Frame projection size mismatch".into());
        }
        for (row, expected) in self.copies[..rows]
            .iter()
            .zip(pixels.chunks_exact(row_bytes))
        {
            // A full, unmasked first clear establishes every row byte even if
            // the destination is write-only. No read permission is synthesized.
            if row.buffer.len() != row_bytes
                || !matches!(
                    row.source,
                    CopyInput::Solid {
                        mask: 15,
                        previous: None,
                        ..
                    }
                )
            {
                return Err("Frame projection requires a full first clear".into());
            }
            let mut projected = row.buffer.to_vec();
            overlay(&row.target, &mut projected, self.copies.iter());
            if projected != expected {
                return Err("Raster oracle differs from prepared memory effects".into());
            }
        }
        Ok(())
    }
    /// All fallible validation/allocation finishes before any memory changes.
    /// Pins hold immutable permissions/lengths; the executor is single threaded,
    /// and no callbacks or borrowed storage escape. Exact-sized accesses below
    /// therefore cannot fail unless an internal pin invariant is broken.
    pub(crate) fn commit(mut self) -> (MethodState, ExecutionStats) {
        let _timer = crate::layered::phase("commit-submit");
        self.residents.recheck();
        let waits = |copy: &Copy| match &copy.buffer {
            Body::Device { rows, .. } if !rows.fetched() => Some(rows.clone()),
            _ => None,
        };
        // Since the end of the preparation. Memory stays as it is then.
        let lost = resident::lost();
        if self.inputs_snapshotted {
            let whole = self.copies.iter().filter(|c| {
                !c.buffer.superseded() && c.pieces.is_empty() && !(lost && waits(c).is_some())
            });
            emulator_memory::release(whole.flat_map(|c| c.target.views()).map(|v| v.0));
        }
        let mut next = 0;
        while next < self.copies.len() {
            let first = next;
            next += 1;
            if let Some(rows) = waits(&self.copies[first]) {
                let rest = self.copies.items[next..].iter();
                let same = |c: &&Copy| waits(c).is_some_and(|r| Rc::ptr_eq(&r, &rows));
                next += rest.take_while(same).count();
                if lost {
                    continue;
                }
                resident::owed(&rows);
                let parts = self.copies.items[first..next].iter().flat_map(|c| {
                    let from = match &c.buffer {
                        Body::Device { at, .. } => at.start,
                        _ => unreachable!("only those wait"),
                    };
                    c.target.views().map(move |(view, at)| (view, from + at))
                });
                let source: Rc<dyn emulator_memory::Elsewhere> = rows;
                emulator_memory::owe(parts, &source);
                continue;
            }
            let copy = &mut self.copies.items[first];
            if copy.buffer.superseded() {
                continue;
            }
            if let (false, Some(buffer)) = (self.inputs_snapshotted, copy.buffer.ready_mut()) {
                // Default execution-time reads see preceding published effects.
                // Explicit snapshots instead own all input-dependent bytes.
                copy.source
                    .resolve(buffer, |source, out| {
                        source.read(out).map_err(ExecutionError::Memory)
                    })
                    .expect("prepared read pin");
            }
            if copy.pieces.is_empty() {
                copy.target.write(&copy.buffer).expect("prepared write pin");
                continue;
            }
            let mut bytes = &copy.buffer[..];
            for &(at, length) in &copy.pieces {
                let (piece, rest) = bytes.split_at(length.into());
                copy.target
                    .write_at(at.into(), piece)
                    .expect("prepared write pin");
                bytes = rest;
            }
        }
        if !resident::lost() {
            let copies = &self.copies;
            self.residents.refresh(copies.len(), |from| {
                copies[from..].iter().map(|c| (&c.buffer, &c.target))
            });
            self.residents.keep(self.space);
        }
        (self.state, self.stats)
    }
}
/// The kind of an error without its arguments, which can hold addresses.
fn error_name(error: &ExecutionError) -> String {
    let text = format!("{error:?}");
    text.chars().take_while(|c| c.is_alphanumeric()).collect()
}
/// Draws and clears that a submission is prepared without, as they were
/// refused. Only for [`crate::skip_refused_draws`].
#[derive(Default)]
struct LeftOut {
    /// Why, by the place of the launch among the expanded methods.
    draws: std::collections::BTreeMap<usize, String>,
    /// The draw or clear being prepared.
    launching: std::cell::Cell<Option<usize>>,
    /// The method being prepared.
    reached: std::cell::Cell<Option<usize>>,
    /// Everything that draws or clears from this place on.
    rest: Option<usize>,
    /// Other methods that are not carried out.
    methods: std::collections::BTreeSet<usize>,
    /// The last resort: whatever fails is not carried out, so that the guest
    /// at least gets the signals at the end.
    signals: bool,
}
impl LeftOut {
    /// Errors of methods and draws that are refused before they change any
    /// state, other than what the batch holds.
    fn leaves_no_trace(error: &ExecutionError) -> bool {
        Self::refuses_draw(error)
            || matches!(
                error,
                ExecutionError::UnsupportedMethod { .. }
                    | ExecutionError::Compute(_)
                    | ExecutionError::SemaphoreOperation(_)
                    | ExecutionError::Semaphore(_)
            )
    }
    fn refuses_draw(error: &ExecutionError) -> bool {
        matches!(
            error,
            ExecutionError::UnsupportedDrawState
                | ExecutionError::UnsupportedColorState
                | ExecutionError::UnmodelledState { .. }
                | ExecutionError::UninitializedRegister
                | ExecutionError::ConstantBuffer(_)
                | ExecutionError::Shader(_)
                | ExecutionError::DrawInputFeedback
        )
    }
    /// Each one costs another preparation of everything before it.
    const MOST: usize = 32;
    /// Limits and broken inputs concern the whole submission.
    fn may_add(&self, index: usize, error: &ExecutionError) -> bool {
        self.draws.len() < Self::MOST
            && !self.draws.contains_key(&index)
            && Self::refuses_draw(error)
    }
    fn launch(&self, index: usize) -> bool {
        self.draws.contains_key(&index) || self.rest.is_some_and(|rest| index >= rest)
    }
    /// The guest waits for the end of every submission, so one that leaves
    /// much out is better than none. Returns the name of what is left out now,
    /// or nothing if that would not help.
    fn give_up_more(&mut self, error: &ExecutionError) -> Option<&'static str> {
        if error.must_fail() {
            return None;
        }
        let full = matches!(error, ExecutionError::Capacity);
        match (self.launching.get(), self.reached.get(), self.rest) {
            (Some(index), _, None) if full => {
                self.rest = Some(index);
                Some("without-rest-of-draws")
            }
            (None, Some(index), _)
                if !full && self.methods.len() < Self::MOST && self.methods.insert(index) =>
            {
                Some("without-method")
            }
            // What follows the draws, such as the signal of the end, needs room.
            (None, _, Some(rest)) if full && rest > 1 => {
                self.rest = Some(rest / 2);
                Some("without-half-of-draws")
            }
            (_, _, rest) if rest != Some(0) => {
                self.rest = Some(0);
                Some("without-any-draw")
            }
            _ if !self.signals => {
                self.signals = true;
                Some("without-all-that-fails")
            }
            _ => None,
        }
    }
}
impl MethodState {
    pub(crate) fn prepare(
        &self,
        space: &GpuAddressSpace,
        writes: &[MethodWrite],
        limits: ExecutionLimits,
    ) -> Result<PreparedBatch, ExecutionError> {
        // Nothing is published before the end, so a failed device, a guess
        // about textures that was wrong or a refused draw costs only time.
        let mut left_out = LeftOut::default();
        let mut device_tries = 4;
        loop {
            left_out.launching.set(None);
            left_out.reached.set(None);
            crate::layered::forget_refusals();
            let without = device_tries == 0;
            if without {
                crate::accel::suspend(true);
            }
            let result = self.prepare_once(space, writes, limits, &left_out);
            if without {
                crate::accel::suspend(false);
            } else {
                let guessed = crate::accel::unresolved_reads();
                let lost = resident::take_lost();
                if guessed || lost {
                    drop(result);
                    crate::layered::note("prepared-again");
                    device_tries = if lost { 0 } else { device_tries - 1 };
                    continue;
                }
            }
            if let (Err(error), Some(index)) = (&result, left_out.launching.get()) {
                let name = crate::layered::take_refusal();
                if crate::layered::skips_draws() && left_out.may_add(index, error) {
                    crate::layered::note("prepared-without-draw");
                    left_out.draws.insert(index, name);
                    continue;
                }
                crate::layered::publish_refusal(name, false);
            }
            if let (Err(error), true) = (&result, crate::layered::skips_draws()) {
                if let Some(name) = left_out.give_up_more(error) {
                    crate::layered::note_text(format!("prepared-{name}-{}", error_name(error)));
                    crate::layered::publish_refusal(name.into(), true);
                    continue;
                }
            }
            if result.is_ok() {
                for name in left_out.draws.into_values() {
                    crate::layered::publish_refusal(name, true);
                }
                crate::layered::publish_skips();
            }
            return result;
        }
    }
    fn prepare_once(
        &self,
        space: &GpuAddressSpace,
        writes: &[MethodWrite],
        limits: ExecutionLimits,
        left_out: &LeftOut,
    ) -> Result<PreparedBatch, ExecutionError> {
        let ceiling = ExecutionLimits::channel();
        if limits.bytes == 0
            || limits.bytes > ceiling.bytes
            || limits.launches == 0
            || limits.launches > ceiling.launches
        {
            return Err(ExecutionError::InvalidLimits);
        }
        let mut batch = PreparedBatch {
            depth_clears: Vec::new(),
            state: self.clone(),
            copies: CopyList::default(),
            residents: Residents::resume(space),
            space: space.id(),
            clears: Vec::new(),
            graphics_order: Vec::new(),
            draws: Vec::new(),
            draw_inputs: Vec::new(),
            texture_inputs: Vec::new(),
            constant_inputs: Vec::new(),
            depth_inputs: Vec::new(),
            byte_limit: limits.bytes,
            snapshot_bytes: 0,
            device_drawn: 0,
            device_held: 0,
            read_bytes: 0,
            inputs_snapshotted: false,
            resolved_copies: 0,
            syncpoint_increments: Vec::new(),
            stats: ExecutionStats {
                methods: writes.len(),
                ..ExecutionStats::default()
            },
        };
        let _timer = crate::layered::phase("prepare-submit");
        crate::survey::submission();
        let expanded = batch.state.macros.expand(writes)?;
        // What an abandoned submission may have left.
        crate::accel::forget_passed();
        if crate::layered::trial() {
            DRAW_PROFILE.with_borrow_mut(|p| p.clear());
            CLEAR_PROFILE.with_borrow_mut(|p| p.clear());
        }
        let reached = std::cell::Cell::new(0);
        let result = Self::prepare_expanded(batch, space, &expanded, limits, &reached, left_out);
        if resident::lost() {
            return result;
        }
        if let (Err(error), Some(_)) = (&result, left_out.launching.get()) {
            // Before the names below, which say where it was and not why.
            crate::layered::refused(match error {
                ExecutionError::DrawInputFeedback => "input-feedback",
                _ => "other",
            });
        }
        let result = result.and_then(|mut batch| {
            batch.collect_passed();
            if !batch.residents.is_empty() {
                // Publishing replaces what they read.
                batch.snapshot_inputs()?;
            }
            Ok(batch)
        });
        result.inspect_err(|error| {
            if !crate::layered::trial() {
                return;
            }
            // Static method and mode numbers only, never addresses or payloads.
            crate::layered::note_text(match expanded.get(reached.get()) {
                Some(w) => format!("stopped-at-{}-{:x}", w.subchannel, w.method_byte_offset()),
                None => "stopped-after-last-method".into(),
            });
            match error {
                ExecutionError::SemaphoreOperation(mode) => {
                    crate::layered::note_text(format!("semaphore-mode-{mode:08x}"))
                }
                ExecutionError::Semaphore(reason) => crate::layered::note(reason),
                _ => {}
            }
            // On early errors (such as a capacity limit), classify the batch
            // without running rejected commands or reading later programs.
            for (slot, engine) in self.channels.iter().enumerate() {
                let Some(EngineState::Color(color, draw, extra)) = engine else {
                    continue;
                };
                let sub = slot as u8;
                if !extra.threed
                    || !expanded.iter().any(|w| {
                        w.subchannel == sub
                            && (DRAW_TRIGGERS.contains(&w.method_byte_offset())
                                || w.method_byte_offset() == 0x19d0)
                    })
                {
                    continue;
                }
                if CLEAR_PROFILE.with_borrow(|p| p.is_empty()) {
                    census_clears(color.clone(), draw.depth.clone(), sub, &expanded);
                }
                if DRAW_PROFILE.with_borrow(|p| !p.keys().any(|k| k.starts_with("later-"))) {
                    census_rest(None, color.clone(), (**draw).clone(), sub, &expanded);
                }
                break;
            }
        })
    }

    fn prepare_expanded(
        mut batch: PreparedBatch,
        space: &GpuAddressSpace,
        writes: &[MethodWrite],
        limits: ExecutionLimits,
        reached: &std::cell::Cell<usize>,
        left_out: &LeftOut,
    ) -> Result<PreparedBatch, ExecutionError> {
        let mut spans = 0;
        let mut outputs = OutputTrail::timed();
        // Contiguous LOAD_CONSTANT_BUFFER words not yet turned into a write.
        let mut cb_run: Option<(u64, Vec<u8>)> = None;
        let level_reads = std::cell::RefCell::new(LevelReads::default());
        let mut shared_pins = SharedPins::default();
        let mut empty: Option<EmptyInstances> = None;
        // How much the batch held before the method that is being prepared.
        let mut held_before = [0; 7];
        let mut from = 0;
        // Goes around again only after a refused method that is left out.
        loop {
            let result = (|| -> Result<(), ExecutionError> {
                for (index, write) in writes.iter().enumerate().skip(from) {
                    reached.set(index);
                    left_out.reached.set(Some(index));
                    left_out.launching.set(None);
                    if left_out.methods.contains(&index) {
                        continue;
                    }
                    empty = empty.filter(|e| e.survives(write));
                    let cb_data =
                        (CB_DATA_FIRST..=CB_DATA_LAST).contains(&write.method_byte_offset());
                    if !cb_data {
                        if let Some(run) = cb_run.take() {
                            batch.flush_constant(space, run, &mut spans)?;
                        }
                    }
                    held_before = batch.entries();
                    if crate::layered::trial()
                        && (DRAW_TRIGGERS.contains(&write.method_byte_offset())
                            || write.method_byte_offset() == 0x19d0)
                    {
                        batch.snapshot_inputs()?;
                    }
                    let held = batch.held_bytes();
                    let channel = &mut batch.state.channels[usize::from(write.subchannel)];
                    let offset = write.method_byte_offset();
                    if matches!(channel,Some(EngineState::Color(_,_,e)) if e.marker_pending)
                        && (offset, write.data) != (0x154, 0x4900_0001)
                    {
                        return Err(ExecutionError::UnsupportedDrawState);
                    }
                    if offset == 0 {
                        if matches!(channel,Some(EngineState::Color(_,_,e)) if e.triangle_list || e.point_list)
                        {
                            return Err(ExecutionError::UnsupportedDrawState);
                        }
                        let engine = match write.data {
                            MAXWELL_DMA_COPY_A => EngineState::Dma(DmaRegisters::default()),
                            crate::MAXWELL_B | MAXWELL_COMPUTE_B => EngineState::Color(
                                crate::clear::ColorRegisters::default(),
                                Box::default(),
                                Box::new(ThreedExtra {
                                    threed: write.data == crate::MAXWELL_B,
                                    ..ThreedExtra::default()
                                }),
                            ),
                            KEPLER_INLINE_TO_MEMORY_B => {
                                EngineState::InlineToMemory(Box::default())
                            }
                            FERMI_TWOD_A => EngineState::Unimplemented(write.data),
                            _ => return Err(ExecutionError::UnsupportedClass(write.data)),
                        };
                        // This subset binds a class directly. NV object handles and
                        // engine selection bits require the future NV object registry.
                        *channel = Some(engine);
                        continue;
                    }
                    if offset < 0x100 {
                        if (HOST_SEMAPHORE_A..=HOST_SEMAPHORE_D).contains(&offset) {
                            batch.semaphore(space, offset, write.data, &mut spans)?;
                        } else if offset == HOST_SET_REFERENCE {
                            // The channel reference counter (host-readable through
                            // USERD). No reader is modelled; the value is kept.
                            batch.state.reference = Some(write.data);
                        } else if offset == HOST_SYNCPOINT_A {
                            batch.state.syncpoint_payload = Some(write.data);
                        } else if offset == HOST_SYNCPOINT_B {
                            batch.syncpoint(write.data)?;
                        } else {
                            host_method(write.subchannel, offset, write.data)?;
                        }
                        continue;
                    }
                    let engine = channel
                        .as_mut()
                        .ok_or(ExecutionError::UnboundSubchannel(write.subchannel))?;
                    if let EngineState::InlineToMemory(i2m) = engine {
                        if crate::i2m::I2m::handles(offset) {
                            for (address, bytes) in i2m.write(offset, write.data)? {
                                batch.push_prepared(space, address, bytes, &mut spans, false)?;
                            }
                            continue;
                        }
                        i2m.require_idle()?;
                        if offset == 0x100 {
                            continue;
                        }
                        return Err(ExecutionError::UnsupportedMethod {
                            subchannel: write.subchannel,
                            offset,
                        });
                    }
                    if let EngineState::Unimplemented(class) = engine {
                        if configuration_only(*class, offset) {
                            continue;
                        }
                        return Err(ExecutionError::UnsupportedMethod {
                            subchannel: write.subchannel,
                            offset,
                        });
                    }
                    if let EngineState::Color(registers, draw_registers, extra) = engine {
                        if crate::i2m::I2m::handles(offset) {
                            for (address, bytes) in extra.i2m.write(offset, write.data)? {
                                batch.push_prepared(space, address, bytes, &mut spans, false)?;
                            }
                            continue;
                        }
                        extra.i2m.require_idle()?;
                        if !extra.threed {
                            // Compute: state only matters at LAUNCH.
                            if offset == crate::compute::LAUNCH {
                                let registers = extra.compute.clone();
                                batch.compute(space, &registers, write.data, &mut spans)?;
                            } else if (COMPUTE_REPORT - 12..COMPUTE_REPORT).contains(&offset) {
                                let word = (offset - (COMPUTE_REPORT - 12)) / 4;
                                extra.report[word as usize] = Some(write.data);
                            } else if offset == COMPUTE_REPORT {
                                let [Some(high), Some(low), Some(payload)] = extra.report else {
                                    return Err(ExecutionError::Semaphore(
                                        "operation before address/payload",
                                    ));
                                };
                                let mode = write.data;
                                if mode & !(COMPUTE_REPORT_NO_FLUSH | COMPUTE_REPORT_ONE_WORD) != 0
                                {
                                    return Err(ExecutionError::SemaphoreOperation(mode));
                                }
                                if high > 255 || low % 4 != 0 {
                                    return Err(ExecutionError::Semaphore("invalid address"));
                                }
                                let address = u64::from(high) << 32 | u64::from(low);
                                let timestamped = mode & COMPUTE_REPORT_ONE_WORD == 0;
                                batch.release(
                                    space,
                                    address,
                                    payload.into(),
                                    timestamped,
                                    &mut spans,
                                )?;
                            } else {
                                extra.compute.write(offset, write.data);
                            }
                            continue;
                        }
                        // B197 INCREMENT_SYNC_POINT. Both stream-out and ROP
                        // completion are observed at atomic commit. All writes
                        // are materialized, including when CLEAN_L2 is requested.
                        if extra.threed && offset == 0x2c8 {
                            if write.data & !0x00110fff != 0 {
                                return Err(ExecutionError::SyncpointOperation(write.data));
                            }
                            batch.increment_syncpoint(write.data & 0xfff)?;
                            continue;
                        }
                        if extra.threed && (CB_SIZE..=CB_DATA_LAST).contains(&offset) {
                            if offset <= CB_POS {
                                extra.constant[((offset - CB_SIZE) / 4) as usize] =
                                    Some(write.data);
                            } else {
                                let address = constant_upload(&mut extra.constant)?;
                                cb_run = batch.append_constant(
                                    space,
                                    cb_run.take(),
                                    address,
                                    write.data,
                                    &mut spans,
                                )?;
                            }
                            continue;
                        }
                        // NVIDIA clb197 CHECK_{SPH,AAM}_VERSION packs current and
                        // oldest supported versions. Accept only the Tegra graphics
                        // ABI used by the public deko3d initialization sequence.
                        // Actual shader decoding remains independently checked.
                        match (offset, write.data) {
                            (0x16a8, 0x0003_0003) | (0x1794, 0x0002_0002) => continue,
                            // Recognize the paired initialization marker only.
                            // There is no host instrumentation stream to publish to.
                            (0x150, 0x4900_0000) if !extra.marker_pending => {
                                extra.marker_pending = true;
                                continue;
                            }
                            (0x154, 0x4900_0001) if extra.marker_pending => {
                                extra.marker_pending = false;
                                continue;
                            }
                            // Tegra tile cache settings (deko3d engine_3d.def).
                            // Projected writes are fully materialized, so only the
                            // known cache geometry and policy are accepted here.
                            // No tile or texture cache. A discard releases the
                            // preservation requirement, so retaining backing is valid.
                            (0xf64, size)
                                if [size & 65535, size >> 16]
                                    .iter()
                                    .all(|side| matches!(side, 16 | 32 | 64 | 128 | 256 | 512)) =>
                            {
                                continue
                            }
                            // DECOMPRESS_SURFACE (target 2:0, array index 19:4) and
                            // DECOMPRESS_ZETA_SURFACE rewrite an attachment without
                            // hardware compression. Attachments here are always raw.
                            (0x2e0, bits) if bits & !0x000f_fff7 == 0 => continue,
                            (0x11fc, bits) if bits & !0x11 == 0 => continue,
                            (0xf74, bits) if bits & !0x03ff_fff1 == 0 => continue,
                            (0xf78, bits) if bits & !0x71 == 0 => continue,
                            (0xf60, 0 | 1)
                            | (0xf68, 0x1109)
                            | (0xf6c, 0x0808_0202)
                            | (0xf70, 0x0008_0001)
                            | (0x1108, 0x1f)
                            | (0xf7c | 0xf80, 0)
                            | (0x15b4, 0) => continue, // CSAA disabled
                            _ => {}
                        }
                        // Explicit BEGIN/END, normal non-instanced triangle lists.
                        // Lower to the same checked draw model as a packed launch.
                        let mut launch = Launch::packed(write.data);
                        // A point list that is not rasterized only captures vertices.
                        if extra.point_list {
                            match offset {
                                0xd74 => {}
                                0x1614 if write.data == 0 => {
                                    extra.point_list = false;
                                    continue;
                                }
                                0xd78 => {
                                    batch.capture_points(
                                        space,
                                        usize::from(write.subchannel),
                                        write.data,
                                        limits,
                                        &mut spans,
                                    )?;
                                    continue;
                                }
                                o if THREED_ACTIONS.contains(&o)
                                    || DRAW_TRIGGERS.contains(&o)
                                    || o == 0x19d0 =>
                                {
                                    return Err(ExecutionError::UnsupportedDrawState)
                                }
                                _ => {}
                            }
                        }
                        let offset = match offset {
                            0x1618
                                if !extra.triangle_list
                                    && write.data == 0
                                    && extra.stream_out.raster_off()
                                    && crate::layered::trial() =>
                            {
                                extra.point_list = true;
                                extra.instance = Some(0);
                                continue;
                            }
                            0x1618
                                if !extra.triangle_list
                                    && (write.data == 4
                                        || write.data == 5 && crate::layered::trial()) =>
                            {
                                extra.triangle_list = true;
                                extra.strip = write.data == 5;
                                continue;
                            }
                            0x1614
                                if extra.triangle_list
                                    && !extra.next_instance
                                    && write.data == 0 =>
                            {
                                extra.triangle_list = false;
                                continue;
                            }
                            0x1618
                                if !extra.triangle_list
                                    && matches!(write.data, 0x04000004 | 0x04000005)
                                    && crate::layered::trial() =>
                            {
                                extra.triangle_list = true;
                                extra.strip = write.data & 1 == 1;
                                extra.next_instance = true;
                                continue;
                            }
                            0x1618 | 0x1614 => {
                                if crate::layered::trial() {
                                    crate::layered::note(match (offset, write.data & 65535) {
                                        (0x1614, _) => "end",
                                        (_, 4) => "begin-triangles",
                                        (_, 5) => "begin-strip",
                                        _ => "begin-other",
                                    });
                                    crate::layered::note_text(format!(
                                        "begin-end-{offset:x}-{:08x}-open-{}",
                                        write.data, extra.triangle_list
                                    ));
                                }
                                return Err(ExecutionError::UnsupportedMethod {
                                    subchannel: write.subchannel,
                                    offset,
                                });
                            }
                            0xd74 => {
                                extra.array_first = Some(write.data);
                                continue;
                            }
                            0x17dc => {
                                extra.index_first = Some(write.data);
                                continue;
                            }
                            0x17d8 if write.data <= 2 => {
                                extra.index_size = Some(write.data);
                                continue;
                            }
                            0xd78 | 0x17e0 => {
                                let first = if offset == 0xd78 {
                                    extra.array_first
                                } else {
                                    extra.index_first
                                }
                                .ok_or(ExecutionError::UninitializedRegister)?;
                                if !extra.triangle_list {
                                    if crate::layered::trial() {
                                        crate::layered::note_text(format!(
                                            "explicit-draw-begun-{}-first-{first}-count-{}",
                                            extra.triangle_list, write.data
                                        ));
                                    }
                                    return Err(ExecutionError::UnsupportedDrawState);
                                }
                                // These registers are 32 bits wide, unlike the packed launch.
                                launch = Launch {
                                    topology: 4 + u32::from(extra.strip),
                                    first,
                                    count: write.data,
                                };
                                let subsequent = std::mem::take(&mut extra.next_instance);
                                if offset == 0xd78 {
                                    if subsequent {
                                        0x1218
                                    } else {
                                        0x1214
                                    }
                                } else {
                                    // Later instances use the SUBSEQUENT launch, which
                                    // `advance_instance` lowers after counting it.
                                    (if subsequent { 0x17f8 } else { 0x17ec })
                                        - 4 * extra
                                            .index_size
                                            .ok_or(ExecutionError::UninitializedRegister)?
                                }
                            }
                            o if extra.triangle_list
                                && (DRAW_TRIGGERS.contains(&o) || o == 0x19d0) =>
                            {
                                return Err(ExecutionError::UnsupportedDrawState)
                            }
                            o => o,
                        };
                        let left = left_out.launch(index);
                        if DRAW_TRIGGERS.contains(&offset) || offset == 0x19d0 {
                            left_out.launching.set(Some(index));
                            crate::layered::forget_names();
                        }
                        if !left
                            && ((DRAW_TRIGGERS.contains(&offset) && extra.stream_out.active())
                                || (offset == 0x19d0 && extra.stream_out.raster_off()))
                        {
                            crate::layered::note("stream-out-other-draw");
                            return Err(ExecutionError::UnsupportedDrawState);
                        }
                        let launched = offset;
                        let offset = extra.advance_instance(offset)?;
                        if left {
                            empty = None;
                            continue;
                        }
                        if crate::layered::trial() && matches!(launched, 0x1214 | 0x1218) {
                            if let Some(i) = extra.instance.filter(|i| *i < 40) {
                                let kind = if launched == 0x1214 { "first" } else { "next" };
                                let base = extra.base_instance;
                                crate::layered::note_text(format!(
                                    "launch-{kind}-{i:02}-base-{base:?}-method-{:x}",
                                    write.method_byte_offset()
                                ));
                            }
                        }
                        if crate::layered::trial() {
                            if (0x1550..=0x1558).contains(&offset) {
                                extra.render_enable[((offset - 0x1550) / 4) as usize] =
                                    Some(write.data);
                                continue;
                            }
                            if offset == 0x1944 {
                                extra.render_override = write.data;
                                continue;
                            }
                            if DRAW_TRIGGERS.contains(&offset) || offset == 0x19d0 {
                                // SET_RENDER_ENABLE gates rendering only. Preserve state
                                // changes, instance advancement and independent reports.
                                let enabled = match extra.render_enable {
                                    _ if matches!(extra.render_override, 1 | 2) => {
                                        extra.render_override == 1
                                    }
                                    _ if extra.render_override != 0 => {
                                        crate::layered::note("unsupported-render-override");
                                        return Err(ExecutionError::UnsupportedDrawState);
                                    }
                                    [_, _, None | Some(1)] => true,
                                    [_, _, Some(0)] => false,
                                    [Some(hi), Some(lo), Some(mode @ (3 | 4))]
                                        if hi <= 255 && lo % 16 == 0 =>
                                    {
                                        // Compare two report values. The intervening
                                        // timestamp is not part of either operand.
                                        let start = (u64::from(hi) << 32) | u64::from(lo);
                                        let used = held;
                                        if batch.byte_limit.saturating_sub(used) < 16 {
                                            return Err(capacity("predicate-bytes"));
                                        }
                                        let mut values = [[0; 8]; 2];
                                        for (value, delta) in values.iter_mut().zip([0, 16]) {
                                            let pin = space
                                                .pin(GpuVa(start + delta), 8, Access::Read)
                                                .map_err(ExecutionError::Memory)?;
                                            spans += pin.backing_ranges().count();
                                            if spans > preparation_span_limit() {
                                                return Err(capacity("predicate-spans"));
                                            }
                                            read_projected(&pin, value, &batch.copies)?;
                                            batch.texture_inputs.push(pin.into());
                                            batch.snapshot_bytes += 8;
                                        }
                                        let equal = values[0] == values[1];
                                        crate::layered::note(if equal {
                                            "reports-equal"
                                        } else {
                                            "reports-different"
                                        });
                                        equal == (mode == 3)
                                    }
                                    _ => {
                                        crate::layered::note("unsupported-render-condition");
                                        return Err(ExecutionError::UnsupportedDrawState);
                                    }
                                };
                                if !enabled {
                                    crate::layered::note(if offset == 0x19d0 {
                                        "conditional-clear-suppressed"
                                    } else {
                                        "conditional-draw-suppressed"
                                    });
                                    continue;
                                }
                            }
                        }
                        // This executor has no asynchronous work or persistent host
                        // caches. Reads observe prior writes through the batch projection.
                        match offset {
                            0x110 | 0x1a2c | 0xda4 | 0x1288 | 0x1424 | 0x1428 => continue,
                            // B197 Z-cull is a hierarchical rejection cache. The software
                            // path always tests materialized samples, so the cache is
                            // permanently empty. CLEAR_ZCULL_REGION invalidates metadata
                            // only, never attachment pixels or Z-pass counts. Explicit
                            // cache transfers and statistics queries remain unsupported.
                            // Allocation, scheduling and report selection affect
                            // hierarchical metadata only. No stats transfer here.
                            0x2f8
                                if crate::layered::trial()
                                    && matches!(write.data >> 24, 0..=12 | 15) =>
                            {
                                crate::layered::note("zcull-allocation");
                                continue;
                            }
                            0x2fc if crate::layered::trial() && write.data <= 1 => {
                                crate::layered::note("zcull-assignment");
                                continue;
                            }
                            0x36c if crate::layered::trial() && write.data & !0xff1 == 0 => {
                                crate::layered::note("zcull-report-select");
                                continue;
                            }
                            0x370 if crate::layered::trial() && write.data & !0x31 == 0 => {
                                crate::layered::note("zcull-report-type");
                                continue;
                            }
                            0x204 if crate::layered::trial() && write.data <= 31 => {
                                crate::layered::note("early-z-threshold");
                                continue;
                            }
                            0x2d0 if crate::layered::trial() && write.data < 1 << 22 => {
                                crate::layered::note("primitive-throttle");
                                continue;
                            }
                            0x2dc if crate::layered::trial() && write.data < 1 << 14 => {
                                crate::layered::note("alpha-cache-size");
                                continue;
                            }
                            0x2e8 if write.data & !0x0fff_fff1 == 0 => continue,
                            0x7c0 | 0x7c4 | 0x7c8 | 0x7cc | 0x7e4 | 0x15fc | 0x1600
                                if write.data <= 0xffff =>
                            {
                                continue
                            }
                            0x7e0 => continue, // Two packed 16-bit fields.
                            0x15c8 if write.data <= 12 => continue,
                            0x12c8 if write.data <= 0x1f_ffff => continue,
                            0x2e8 | 0x7c0 | 0x7c4 | 0x7c8 | 0x7cc | 0x7e4 | 0x15fc | 0x1600
                            | 0x15c8 | 0x12c8 | 0x1464 | 0x1500 => {
                                return Err(ExecutionError::UnsupportedMethod {
                                    subchannel: write.subchannel,
                                    offset,
                                });
                            }
                            // B197 direction and format select the hierarchical cache
                            // representation. Neither changes the actual Z comparison.
                            0xdbc if write.data & !0x0003_0001 == 0 => continue,
                            0xda8 if write.data & !0x31 == 0 => continue,
                            // The synchronous backend has no instruction prefetch or
                            // outstanding pixel shader invocations at method boundaries.
                            0xd94 | 0xde0 if write.data <= 1 => continue,
                            // B197 shader and ROP cache controls. The serial trial
                            // re-reads programs, constants and textures each launch.
                            0x21c if crate::layered::trial() && write.data & !0x1017 == 0 => {
                                crate::layered::note("shader-cache");
                                continue;
                            }
                            0x2d4 if crate::layered::trial() && write.data <= 1 => {
                                crate::layered::note("rop-cache");
                                continue;
                            }
                            0x37c | 0x380..=0x3f0 | 0x700..=0x738 | 0x744 | 0x2800..=0x29fc
                                if crate::layered::trial()
                                    && extra.stream_out.write(offset, write.data) =>
                            {
                                continue;
                            }
                            // No local-memory ops or fetch cache in this path.
                            0x7a0 if crate::layered::trial() && write.data < 1 << 26 => {
                                crate::layered::note("local-warp-size");
                                continue;
                            }
                            0x7dc if crate::layered::trial() && write.data <= 1 => {
                                crate::layered::note("fetch-policy");
                                continue;
                            }
                            // All supported stores are ordered and materialized. B197
                            // compression and cache policy do not change sample bytes.
                            0x10e8 if write.data & !0x003f_003f == 0 => continue,
                            0x111c | 0x1144 if write.data <= 1 => continue,
                            0x11fc if write.data & !0x11 == 0 => continue,
                            0x11f4 => continue,
                            // Cache policies, compression heuristics and Z-cull hints
                            // have no representation in fully materialized backing.
                            0x218 | 0x374 | 0x7a4 | 0x7a8 | 0xd9c | 0xdd8 | 0x1000 | 0x10cc
                            | 0x10e0 | 0x10e4 | 0x10ec | 0x10f0 | 0x10fc | 0x1220 | 0x1290
                            | 0x12d8 | 0x12dc | 0x1590 | 0x1968 | 0x196c => continue,
                            // Subtile scheduling fractions do not change the serial raster order.
                            0x360 => continue,
                            0x364 if write.data <= 255 => continue,
                            0x1514 if write.data <= 1 => {
                                batch.state.count_zpass = write.data == 1;
                                continue;
                            }
                            0x1530 if write.data == 1 => {
                                crate::layered::note("counter-reset");
                                batch.state.zpass = 0;
                                crate::accel::forget_passed();
                                continue;
                            }
                            0x1134 if write.data <= 1 => continue, // Serialized method processing.
                            // Only unconditional loads and single-sample.
                            0x30c | 0x15d0 | 0x194c if write.data == 0 => continue,
                            // Geometry is inert unless window clipping is enabled.
                            0xd00..=0xd3c => continue,
                            _ => {}
                        }
                        // 3D report registers are local to this engine, independent
                        // of the channel semaphore and compute report state.
                        if (0x1b00..=0x1b08).contains(&offset) {
                            extra.report[((offset - 0x1b00) / 4) as usize] = Some(write.data);
                            continue;
                        }
                        if offset == 0x1b0c {
                            let [Some(high), Some(low), Some(payload)] = extra.report else {
                                return Err(ExecutionError::UnsupportedMethod {
                                    subchannel: write.subchannel,
                                    offset,
                                });
                            };
                            let mode = write.data;
                            // RELEASE or REPORT_ONLY for the Z-pass counter.
                            // Interrupts, reductions and unsupported counters fail.
                            // STREAMING_BYTE_COUNT, one sub-report for each buffer.
                            let streamed = crate::layered::trial()
                                && (mode & 3, (mode >> 12) & 15, (mode >> 23) & 31) == (2, 5, 26);
                            let sub_report = if streamed { 7 << 5 } else { 0 };
                            if mode & !(0x1f80_f017 | sub_report) != 0
                                || !matches!((mode>>12)&15,0..=2|4..=10|12|15)
                            {
                                return Err(ExecutionError::SemaphoreOperation(mode));
                            }
                            let payload = match (mode & 3, (mode >> 23) & 31) {
                                (0, 0) => u64::from(payload),
                                (2, 2) if mode & (1 << 28) != 0 => {
                                    crate::layered::note("counter-report");
                                    batch.collect_passed();
                                    batch.state.zpass & 0xffff_ffff
                                }
                                (2, 21) if mode & (1 << 28) == 0 => {
                                    crate::layered::note("counter-report");
                                    batch.collect_passed();
                                    batch.state.zpass
                                }
                                (2, 26) if streamed => extra
                                    .stream_out
                                    .byte_count((mode >> 5) as usize & 7)
                                    .ok_or(ExecutionError::SemaphoreOperation(mode))?
                                    .into(),
                                // REPORT_ONLY without a counter, four words: used for its
                                // timestamp. A zero counter value is an assumption.
                                (2, 0) if mode & (1 << 28) == 0 && crate::layered::trial() => {
                                    crate::layered::note("assumed-timestamp-report-zero");
                                    0
                                }
                                _ => return Err(ExecutionError::SemaphoreOperation(mode)),
                            };
                            if high > 255 || low % 4 != 0 {
                                return Err(ExecutionError::Semaphore("invalid address"));
                            }
                            let address = u64::from(high) << 32 | u64::from(low);
                            batch.release(
                                space,
                                address,
                                payload,
                                mode & (1 << 28) == 0,
                                &mut spans,
                            )?;
                            continue;
                        }
                        if crate::layered::trial() && (0xf44..=0xf50).contains(&offset) {
                            // Constant RGBA registers have no effect until enabled.
                            extra.inactive.insert(offset, write.data);
                            continue;
                        }
                        // Other attachments remain in ColorRegisters. The draw
                        // planner requires exactly one output mapped to target zero.
                        if offset == 0x1438 {
                            draw_registers.base_instance(write.data);
                        }
                        if crate::layered::trial() && offset == 0x1880 && write.data <= 1 {
                            draw_registers.first_stream_per_instance(write.data == 1);
                            extra.draw_only.remove(&offset);
                            continue;
                        }
                        if extra.stage_draw_state(offset, write.data) {
                            continue;
                        }
                        if DRAW_TRIGGERS.contains(&offset)
                            && !draw_registers.shader_layered()
                            && draw_registers.reads_first_stream_per_instance()
                        {
                            crate::layered::note("unlayered-instanced-stream");
                            return Err(ExecutionError::UnsupportedDrawState);
                        }
                        if crate::layered::trial()
                            && DRAW_TRIGGERS.contains(&offset)
                            && !draw_registers.shader_layered()
                            && extra.base_instance.is_some_and(|i| i != 0)
                        {
                            crate::layered::note("unlayered-base-instance");
                            return Err(ExecutionError::UnsupportedDrawState);
                        }
                        if DRAW_TRIGGERS.contains(&offset)
                            && !draw_registers.shader_layered()
                            && (extra.offsets_depth() || extra.conservative())
                        {
                            crate::layered::note("unlayered-fill-state");
                            return Err(ExecutionError::UnsupportedDrawState);
                        }
                        // Constant color rendering has no effect without color.
                        let depth_only = registers.draw_format() == "disabled"
                            && extra.unmodelled.is_none()
                            && extra.draw_only.iter().all(|state| state == (&0xf40, &1))
                            && launch.triangles().is_some();
                        // Strips and longer lists without indices are drawn as
                        // if they had some, if both count vertices alike.
                        let many =
                            launch.topology == 5 || launch.triangles().is_some_and(|n| n > 2);
                        let array = crate::layered::trial()
                            && offset == 0x1214
                            && (many || (depth_only && !extra.draw_only.is_empty()))
                            && extra.vertex_id_base(launch.first) == Some(launch.first);
                        let indexed_depth =
                            depth_only && (array || matches!(offset, 0x17e4 | 0x17e8 | 0x17ec));
                        let indexed_color = crate::layered::trial()
                            && (array || matches!(offset, 0x17e4 | 0x17e8 | 0x17ec))
                            && registers.draw_format() != "disabled"
                            && launch.triangles().is_some();
                        if crate::layered::trial()
                            && draw_registers.shader_layered()
                            && (indexed_depth
                                || indexed_color
                                || extra.draw_error("draw").is_none())
                        {
                            let primitives = if indexed_depth || indexed_color {
                                extra
                                    .triangle_ids(0x1214, Launch::packed(0x40030000))
                                    .zip(launch.triangles())
                            } else {
                                extra.procedural_ids(offset, launch)
                            };
                            if let Some((ids, count)) = primitives {
                                if resident::lost() {
                                    // Prepared again without the device.
                                    return Err(ExecutionError::UnsupportedDrawState);
                                }
                                empty = empty.filter(|e| e.precedes(offset, launch, ids.instance));
                                if let Some(EmptyInstances {
                                    known: known @ 1..,
                                    instance,
                                    ..
                                }) = &mut empty
                                {
                                    // Same state, programs and memory as when it was run.
                                    *known -= 1;
                                    *instance = ids.instance;
                                    batch.empty_draw(limits)?;
                                    crate::layered::note("empty-instance");
                                    crate::layered::note("prepared");
                                    continue;
                                }
                                if crate::accel::available() {
                                    // Later writes must not reach what earlier ones
                                    // read, nor what this draw reads.
                                    let copies = &mut batch.copies;
                                    for index in batch.resolved_copies..copies.len() {
                                        copies.resolve(index)?;
                                    }
                                    batch.inputs_snapshotted = true;
                                    batch.resolved_copies = copies.len();
                                    batch.residents.refresh(copies.len(), |from| {
                                        copies[from..].iter().map(|c| (&c.buffer, &c.target))
                                    });
                                }
                                // Cache only for this launch. Reads see earlier uploads in order.
                                let cache = std::cell::RefCell::new(ConstantWords::new(1024));
                                // Bindings differ per stage, so vertices have their own.
                                let vtx_images = crate::fragment_texture::LaunchImages::default();
                                vtx_images
                                    .ahead
                                    .set(empty.as_ref().map_or(0, |e| e.ahead()));
                                let images = crate::fragment_texture::LaunchImages::default();
                                let texture_pins = std::cell::RefCell::new(Vec::new());
                                // What vertices read, which can be a million small
                                // places. The values are known, so nothing keeps pins.
                                let vertex_reads =
                                    std::cell::RefCell::new(Vec::<BackingRange>::new());
                                // The depth test uses a separate immutable attachment.
                                // Charge both resources to the transaction, and bound
                                // each cache independently for this launch.
                                let texture_bytes = std::cell::Cell::new(0usize);
                                let depth_bytes = std::cell::Cell::new(0usize);
                                // Both triangles see the same pre-launch snapshots. Publish
                                // neither if either fails, and retain primitive order.
                                let timer = crate::layered::phase("draw");
                                if batch.state.count_zpass {
                                    crate::layered::note("counted-draw");
                                }
                                let fill = extra.fill();
                                let shade = || {
                                    let fill = fill?;
                                    let depth = || images.depth.get().and_then(|d| d.as_ref().ok());
                                    if let Some(depth) = depth() {
                                        depth.restart();
                                    }
                                    vtx_images.whole.set(false);
                                    let mut combined: Option<crate::layered::Raster> = None;
                                    for triangle in 0..count {
                                        // The first one tells what all have in common.
                                        let hidden =
                                            vtx_images.hidden.get().filter(|_| combined.is_some());
                                        if let Some(Some(why)) =
                                            hidden.and_then(|h| h.get(triangle as usize))
                                        {
                                            crate::layered::note(why);
                                            continue;
                                        }
                                        if combined.is_some()
                                            && crate::layered::goes_along(&vtx_images, triangle)
                                        {
                                            continue;
                                        }
                                        let part = draw_registers.layered_triangle(
                                    space,
                                    registers,
                                    crate::layered::TriangleIds {
                                        first: ids.first + triangle * 3,
                                        ..ids
                                    },
                                    [triangle, count],
                                    (array || offset != 0x1214).then_some((offset, launch)),
                                    [
                                        extra.inactive.get(&0x191c).copied(),
                                        extra.inactive.get(&0x1920).copied(),
                                    ],
                                    [
                                        extra.inactive.get(&0x193c).copied(),
                                        extra.inactive.get(&0xd7c).copied(),
                                    ],
                                    fill,
                                    extra.inactive.get(&0x12e4).copied(),
                                    &|slot| {
                                        extra.inactive.get(&(0x1a00 + 4 * slot as u32)).copied()
                                    },
                                    [&vtx_images, &images],
                                    &|address, size, usage| {
                                        let _timer = crate::layered::phase(usage.phase());
                                        let next = cache_budget(
                                            texture_bytes.get(),
                                            depth_bytes.get(),
                                            size,
                                            matches!(
                                                usage,
                                                crate::fragment_texture::Snapshot::Depth
                                            ),
                                            limits.bytes.saturating_sub(batch.snapshot_bytes),
                                        )?;
                                        let plain = matches!(
                                            usage,
                                            crate::fragment_texture::Snapshot::Vertex
                                                | crate::fragment_texture::Snapshot::Global
                                        );
                                        let pin = shared_pins
                                            .pin(space, (address, size), !plain)
                                            .map_err(|_| "texture-map")?;
                                        let same = match &usage {
                                            crate::fragment_texture::Snapshot::Level(_, stamp)
                                            | crate::fragment_texture::Snapshot::Kept(stamp) => {
                                                level_reads.borrow_mut().same(
                                                    (address, size),
                                                    &pin,
                                                    &batch.copies,
                                                    stamp,
                                                )
                                            }
                                            _ => false,
                                        };
                                        let mut data = vec![];
                                        if !same {
                                            data.resize(size, 0);
                                            read_projected(&pin, &mut data, &batch.copies)
                                                .map_err(|_| "texture-read")?;
                                        }
                                        if crate::layered::trial()
                                            && matches!(
                                                usage,
                                                crate::fragment_texture::Snapshot::Descriptor
                                            )
                                            && data.iter().all(|&b| b == 0)
                                        {
                                            let mut from_copy = false;
                                            let mut from_const = false;
                                            for copy in batch.copies.near(&pin, batch.copies.len()) {
                                                if pin
                                                    .backing_ranges()
                                                    .any(|input| copy.touches(input))
                                                {
                                                    from_copy = true;
                                                    if matches!(
                                                        copy.source,
                                                        CopyInput::ConstantUpload
                                                    ) {
                                                        from_const = true;
                                                    }
                                                }
                                            }
                                            crate::layered::note(if from_const {
                                                "descriptor-empty-from-const-upload"
                                            } else if from_copy {
                                                "descriptor-empty-from-copy"
                                            } else {
                                                "descriptor-empty-from-raw"
                                            });
                                        }
                                        match usage {
                                            // Plain memory, often in very many pieces.
                                            crate::fragment_texture::Snapshot::Vertex
                                            | crate::fragment_texture::Snapshot::Kept(_)
                                            | crate::fragment_texture::Snapshot::Global => {
                                                let mut all = vertex_reads.borrow_mut();
                                                for range in pin.backing_ranges() {
                                                    if !all.last_mut().is_some_and(|last| join(last, range)) { all.push(range); }
                                                }
                                            }
                                            _ => texture_pins.borrow_mut().push((pin, usage)),
                                        }
                                        texture_bytes.set(next.0);
                                        depth_bytes.set(next.1);
                                        Ok(data)
                                    },
                                    &|stage, bank, offset| {
                                        let why = |reason: &str| {
                                            crate::layered::note_text(format!(
                                                "constant-refused-{reason}-stage-{stage}-bank-{bank}"
                                            ));
                                        };
                                        let Some(address) =
                                            extra.constant_address(stage, bank, offset)
                                        else {
                                            let bound =
                                                extra.bindings.contains_key(&(stage, bank));
                                            why(if bound { "out-of-bounds" } else { "unbound" });
                                            return None;
                                        };
                                        let mut cache = cache.borrow_mut();
                                        let word = cache.read(space, &batch.copies, address);
                                        word.map_err(why).ok()
                                    },
                                )?;
                                        if let Some(batch) = combined.as_mut() {
                                            if (batch.depth, batch.packed_shift, batch.pixel_bytes)
                                                != (part.depth, part.packed_shift, part.pixel_bytes)
                                            {
                                                return Err("mixed-target");
                                            }
                                            batch.blended.extend(part.blended);
                                            batch.maxima.merge(part.maxima)?;
                                            batch.surface_writes |= part.surface_writes;
                                            for (all, more) in
                                                batch.owners.iter_mut().zip(part.owners)
                                            {
                                                all.extend(more);
                                            }
                                            batch.passed += part.passed;
                                            batch.runs.extend(part.runs);
                                            batch.pins.extend(part.pins);
                                        } else {
                                            combined = Some(part);
                                        }
                                        if vtx_images.empty.get() || vtx_images.whole.get() {
                                            break;
                                        }
                                    }
                                    let mut raster = combined.ok_or("empty-primitive-list")?;
                                    if let Some(depth) = depth() {
                                        raster.depth_runs = depth.changes();
                                    }
                                    Ok(raster)
                                };
                                let mut accelerated = None;
                                let mut raster;
                                // Again only if the device cannot run the vertices.
                                loop {
                                    crate::accel::begin(|| batch.residents.views());
                                    raster = shade();
                                    let whole = vtx_images.whole.get();
                                    let collected = crate::accel::finish();
                                    if whole && raster.is_err() {
                                        crate::layered::note("vertices-on-cpu");
                                        vtx_images.on_cpu.set(true);
                                        continue;
                                    }
                                    match collected {
                                        crate::accel::Collected::Nothing => {}
                                        crate::accel::Collected::Repeat => raster = shade(),
                                        crate::accel::Collected::Draw(pending) => {
                                            let held = (texture_bytes.get(), depth_bytes.get());
                                            let result = match &mut raster {
                                                Ok(_) => accelerate(
                                                    &shade,
                                                    space,
                                                    &batch.copies,
                                                    &mut batch.residents,
                                                    batch.state.count_zpass,
                                                    &mut batch.state.zpass,
                                                    &extra,
                                                    &texture_pins,
                                                    &vertex_reads,
                                                    &pending,
                                                ),
                                                Err(_) => Err("later-triangle"),
                                            };
                                            match result {
                                                Ok(pins) => {
                                                    crate::layered::note("accelerated-draw");
                                                    if pending.has_stores() {
                                                        crate::layered::note("accelerated-stores");
                                                    }
                                                    if whole
                                                        && vtx_images.empty.get()
                                                        && !pins.surveyed
                                                    {
                                                        // Known from the check. There are
                                                        // often thousands of these.
                                                        crate::layered::note(
                                                            "vertices-cover-nothing",
                                                        );
                                                        pending.refuse_stage();
                                                    }
                                                    if pins.surveyed {
                                                        texture_bytes.set(held.0);
                                                        depth_bytes.set(held.1);
                                                    }
                                                    accelerated = Some(pins);
                                                }
                                                Err(reason) => {
                                                    crate::layered::note_text(format!(
                                                        "accel-refused-{reason}"
                                                    ));
                                                    if resident::lost() {
                                                        return Err(
                                                            ExecutionError::UnsupportedDrawState,
                                                        );
                                                    }
                                                    if whole {
                                                        crate::layered::note("vertices-on-cpu");
                                                        vtx_images.on_cpu.set(true);
                                                        continue;
                                                    }
                                                    raster = shade();
                                                }
                                            }
                                        }
                                    }
                                    break;
                                }
                                drop(timer);
                                let _timer = crate::layered::phase("publish-draw");
                                match raster {
                                    Err(reason) => {
                                        if batch.state.count_zpass {
                                            crate::layered::note("counter-active");
                                        }
                                        crate::layered::note(reason);
                                        crate::layered::refused(reason);
                                    }
                                    // Unknown state: a dry run only names what would
                                    // block next. The draw is refused below.
                                    Ok(_)
                                        if !indexed_depth && extra.draw_error("draw").is_some() =>
                                    {
                                        crate::layered::note("refused-dry-run-ok");
                                    }
                                    Ok(raster) => {
                                        for pin in cache.into_inner().into_pins(space)? {
                                            spans += pin.backing_ranges().count();
                                            batch.snapshot_bytes += pin.len();
                                            batch.constant_inputs.push(pin);
                                        }
                                        let inputs = texture_pins.into_inner();
                                        let vertex_reads =
                                            Covered::new(vertex_reads.into_inner().into_iter());
                                        spans += vertex_reads.0.len();
                                        let first = batch.copies.len();
                                        charge_reads(
                                            &mut batch.read_bytes,
                                            texture_bytes.get(),
                                            limits,
                                        )?;
                                        spans += inputs
                                            .iter()
                                            .map(|(p, _)| p.backing_ranges().count())
                                            .sum::<usize>();
                                        let surface_writes = raster.surface_writes;
                                        let stride = raster.pixel_bytes;
                                        let format = if raster.depth {
                                            "depth"
                                        } else {
                                            registers.draw_format()
                                        };
                                        let passed = raster.passed;
                                        if indexed_depth {
                                            crate::layered::note("indexed-depth");
                                        }
                                        if let Some(done) = accelerated {
                                            outputs.push(format, "device");
                                            batch.add_device(
                                                raster.pins,
                                                done,
                                                limits,
                                                &mut spans,
                                            )?;
                                            let inputs = inputs.into_iter().map(|(p, _)| p);
                                            batch.texture_inputs.extend(shared_pins.unseen(inputs));
                                            crate::layered::note("prepared");
                                            continue;
                                        }
                                        if vtx_images.empty.get() {
                                            empty = Some(EmptyInstances {
                                                subchannel: write.subchannel,
                                                offset,
                                                launch,
                                                instance: ids.instance,
                                                streak: empty.map_or(0, |e| e.streak + 1),
                                                known: vtx_images.empty_ahead.get(),
                                            });
                                        } else {
                                            empty = None;
                                        }
                                        let owners =
                                            batch.add_layered(space, raster, limits, &mut spans)?;
                                        if crate::layered::trial() {
                                            let own = batch.copies[first..].iter();
                                            let own =
                                                own.filter(|c| c.depth == (format == "depth"));
                                            let buffers = own.map(|c| &*c.buffer);
                                            outputs.push(
                                                format,
                                                content_class(format, stride, buffers),
                                            );
                                        }
                                        let own = batch.copies[first..].iter();
                                        let written =
                                            Covered::new(own.clone().flat_map(Copy::written));
                                        let colors = own.clone().filter(|c| !c.depth);
                                        let colors = Covered::new(colors.flat_map(Copy::written));
                                        let reads_output =
                                    |usage: &crate::fragment_texture::Snapshot,
                                     pin: &GpuMemoryRange| {
                                        // The depth test sees the draw's own
                                        // depths, but never its colors.
                                        let written = match usage {
                                            crate::fragment_texture::Snapshot::Depth => &colors,
                                            _ => &written,
                                        };
                                        usage.used()
                                            && pin.backing_ranges().any(|r| written.touches(r))
                                    };
                                        if vertex_reads.0.iter().any(|&r| written.touches(r)) {
                                            crate::layered::note("texture-feedback");
                                            crate::fragment_texture::Snapshot::Vertex
                                                .describe_feedback();
                                            return Err(ExecutionError::DrawInputFeedback);
                                        }
                                        let mut own_texels = false;
                                        // Earlier writes are visible through snapshots. A draw
                                        // reading its own destinations has undefined feedback,
                                        // except for each fragment's own destination texel.
                                        for (pin, usage) in &inputs {
                                            if !reads_output(usage, pin) {
                                                continue;
                                            }
                                            if usage.own_texel_only() {
                                                own_texels = true;
                                                continue;
                                            }
                                            crate::layered::note("texture-feedback");
                                            usage.describe_feedback();
                                            crate::layered::note(match passed {
                                                0..=1 => "feedback-one-sample",
                                                2..=4096 => "feedback-small",
                                                _ => "feedback-large",
                                            });
                                            return Err(ExecutionError::DrawInputFeedback);
                                        }
                                        // Triangles may cover a pixel again, in order.
                                        // Two targets in one place have no order.
                                        if targets_alias(&owners, &batch.copies[first..]) {
                                            crate::layered::note("target-alias");
                                            return Err(ExecutionError::DrawInputFeedback);
                                        }
                                        if surface_writes || own_texels {
                                            // Check physical aliases across all primitives of this
                                            // draw. An own-texel read also needs single coverage.
                                            let mut ranges: Vec<_> =
                                                own.flat_map(Copy::written).collect();
                                            ranges.sort_unstable_by_key(|r| (r.id, r.offset));
                                            if ranges.windows(2).any(|w| overlaps(w[0], w[1])) {
                                                crate::layered::note("surface-alias");
                                                return Err(ExecutionError::DrawInputFeedback);
                                            }
                                        }
                                        if own_texels {
                                            crate::layered::note("own-texel-feedback");
                                        }
                                        let inputs = inputs.into_iter().map(|(p, _)| p);
                                        batch.texture_inputs.extend(shared_pins.unseen(inputs));
                                        crate::layered::note("prepared");
                                        continue;
                                    }
                                }
                            }
                        }
                        if extra.unmodelled.is_some()
                            || (DRAW_TRIGGERS.contains(&offset)
                                && (!extra.draw_only.is_empty() || draw_registers.shader_layered()))
                        {
                            let launches = offset == 0x19d0 || DRAW_TRIGGERS.contains(&offset);
                            if launches && crate::layered::trial() {
                                for (kind, offsets) in [
                                    ("unmodelled", extra.unmodelled_all.iter().copied().collect()),
                                    (
                                        "blocks-draw",
                                        extra.draw_only.keys().copied().collect::<Vec<_>>(),
                                    ),
                                ] {
                                    for o in offsets {
                                        crate::layered::note_text(format!("refused-{kind}-{o:x}"));
                                    }
                                }
                                crate::layered::refused("state");
                                if let Some(clip) = extra.draw_only.get(&0x193c) {
                                    crate::layered::note_text(format!(
                                        "refused-clip-control-{clip:x}"
                                    ));
                                }
                                if matches!(offset, 0x17e4 | 0x17e8 | 0x17ec) {
                                    crate::layered::note_text(format!(
                                "refused-indexed-{}-topology-{}-width-{}-color-{}-layered-{}",
                                launch.count,
                                launch.topology,
                                1 << ((0x17ec - offset) / 4),
                                registers.draw_format(),
                                draw_registers.shader_layered(),
                            ));
                                    if !crate::layered::skips_draws() {
                                        draw_registers.probe_indexed(space);
                                    }
                                }
                            }
                            // Nothing of it is in the batch yet. What follows only
                            // explains a submission that ends here, and looks at
                            // all the commands after this one.
                            if launches && crate::layered::skips_draws() && !resident::lost() {
                                crate::layered::skip_draw();
                                empty = None;
                                continue;
                            }
                            if launches {
                                census_clears(
                                    registers.clone(),
                                    draw_registers.depth.clone(),
                                    write.subchannel,
                                    &writes[index..],
                                );
                                // Probe only. Project earlier uploads without committing the batch.
                                let remaining = std::cell::Cell::new(128usize);
                                let ids = extra.triangle_ids(offset, launch);
                                let probe = draw_registers.record_with_constants(
                                    space,
                                    ids,
                                    &|slice| draw_registers.valid_shader_slice(registers, slice),
                                    &|stage, bank, offset| {
                                        remaining.set(remaining.get().checked_sub(1)?);
                                        let address =
                                            extra.constant_address(stage, bank, offset)?;
                                        let source =
                                            space.pin(GpuVa(address), 4, Access::Read).ok()?;
                                        // Unresolved DMA/solid writes have no trustworthy bytes yet.
                                        if batch.copies[batch.resolved_copies..].iter().any(
                                            |copy| {
                                                !matches!(
                                                    copy.source,
                                                    CopyInput::Prepared | CopyInput::ConstantUpload
                                                ) && source
                                                    .backing_ranges()
                                                    .any(|input| copy.touches(input))
                                            },
                                        ) {
                                            return None;
                                        }
                                        let mut word = [0; 4];
                                        read_projected(&source, &mut word, &batch.copies).ok()?;
                                        Some(u32::from_le_bytes(word))
                                    },
                                );
                                DRAW_PROFILE.with(|p| {
                                    let mut counts = p.borrow_mut();
                                    counts.clear();
                                    counts.insert("bound-constant-banks", extra.bindings.len());
                                    counts.insert(
                                        "invalid-constant-banks",
                                        extra.invalid_bindings.len(),
                                    );
                                    counts.insert("prepared-color", batch.clears.len());
                                    counts.insert("prepared-depth", batch.depth_clears.len());
                                    counts.insert("unknown", extra.unmodelled_all.len());
                                    if offset != 0x19d0 {
                                        counts.insert(
                                            if offset == 0x1214 {
                                                "array-launch"
                                            } else {
                                                "indexed-launch"
                                            },
                                            1,
                                        );
                                        if extra.base_instance.is_none() {
                                            counts.insert("missing-base-instance", 1);
                                        }
                                        if let Some(ids) = ids {
                                            counts.insert("launch-ids-resolved", 1);
                                            if ids.first != 0 {
                                                counts.insert("nonzero-first-id", 1);
                                            }
                                            if ids.instance != 0 {
                                                counts.insert("nonzero-instance-id", 1);
                                            }
                                        }
                                        for label in probe.into_iter().flatten() {
                                            counts.insert(label, 1);
                                        }
                                        let count = launch.count;
                                        counts.insert(
                                            match launch.topology {
                                                0 => "points",
                                                4 => "triangles",
                                                5 => "triangle-strip",
                                                6 => "triangle-fan",
                                                _ => "other-topology",
                                            },
                                            1,
                                        );
                                        counts.insert(
                                            match count {
                                                0 => "empty-draw",
                                                1..=2 => "one-or-two",
                                                3 => "single-triangle",
                                                4 => "four-vertices",
                                                5..=96 => "bounded-vertices",
                                                _ => "large-draw",
                                            },
                                            1,
                                        );
                                        if let Some(c) = extra
                                            .draw_only
                                            .get(&0x193c)
                                            .or_else(|| extra.inactive.get(&0x193c))
                                        {
                                            counts.insert(
                                                match (c >> 11) & 7 {
                                                    0 => "clip-w",
                                                    1 => "passthrough",
                                                    2 => "clip-xy",
                                                    3 => "clip-xyz",
                                                    4 => "clip-w-no-z",
                                                    5 => "clip-z",
                                                    _ => "clip-other",
                                                },
                                                1,
                                            );
                                        }
                                        if extra.draw_only.contains_key(&0xf40) {
                                            crate::layered::note_text(format!(
                                                "constant-color-{}-by-{offset:x}",
                                                registers.draw_format()
                                            ));
                                        }
                                        for &o in extra.draw_only.keys() {
                                            let group = match o {
                                                0x1880..=0x18fc => "instancing",
                                                0x2410..=0x2490 => "bindings",
                                                0x754 => "hybrid-aa",
                                                _ => "other-draw-state",
                                            };
                                            *counts.entry(group).or_default() += 1;
                                            if group == "other-draw-state" {
                                                let family = match o {
                                                    0x11e0..=0x11ec => "sample-positions",
                                                    0xd7c | 0x193c => "clip-controls",
                                                    0xf84 | 0xf88 => "stream-substitution",
                                                    0x164c => "vertex-id-mode",
                                                    0x210 => "fragment-control",
                                                    0xf1c | 0xf40 => "raster-control",
                                                    0x11f0 | 0x1224 => "coverage-control",
                                                    0x1438 => "instance-base",
                                                    0x1510 => "reserved-user-clip",
                                                    0x310 if extra.draw_only[&o] > 65535 => {
                                                        "reserved-shader-version"
                                                    }
                                                    0x1684 => "provoking-mode",
                                                    0x19c4 => "logic-op",
                                                    0x1a04..=0x1a1c => "extra-target-mask",
                                                    0xfbc..=0xfc8 => "coverage-mask",
                                                    0xdac | 0xdb0 | 0xdc8 => "polygon-control",
                                                    0x1520 | 0x1518 | 0x1604 | 0x165c | 0x1910 => {
                                                        "point-control"
                                                    }
                                                    0x11f8 => "coverage-to-color",
                                                    0x790..=0x79c => "local-memory",
                                                    0x1610 => "attribute-default",
                                                    0x191c | 0x1920 => "face-control",
                                                    0x310 => "shader-version",
                                                    0x151c | 0x1530 => "counter-controls",
                                                    0x1534 => "anti-alias-enable",
                                                    0x300 => "sample-mask-control",
                                                    0x153c => "alpha-coverage",
                                                    0x2ec => "raster-bounds",
                                                    0x1528 => "shader-exceptions",
                                                    0x12ec => "alpha-test",
                                                    0x1148 => "conservative-raster",
                                                    _ => "remaining-controls",
                                                };
                                                *counts.entry(family).or_default() += 1;
                                            }
                                        }
                                        draw_registers.profile(registers, &mut counts);
                                    }
                                });
                                census_rest(
                                    Some(space),
                                    registers.clone(),
                                    (**draw_registers).clone(),
                                    write.subchannel,
                                    &writes[index + 1..],
                                );
                                let operation = match (offset, write.data) {
                                    (0x19d0, 1) => "depth-clear",
                                    (0x19d0, flags)
                                        if flags != 0 && flags & 3 == 0 && flags & 0x3c != 0 =>
                                    {
                                        "color-clear"
                                    }
                                    (0x19d0, _) => "other-clear",
                                    _ => "draw",
                                };
                                return Err(extra
                                    .draw_error(operation)
                                    .unwrap_or(ExecutionError::UnsupportedDrawState));
                            }
                        }
                        if offset == 0x19d0 && write.data & 3 != 0 {
                            // CLEAR_SURFACE shares the array slice across planes. Only
                            // layer zero is supported by the depth planner. Prepare both
                            // effects before publishing either one.
                            if write.data & !0x1ff != 0
                                || (write.data & 0x3c == 0 && write.data > 3)
                            {
                                if crate::layered::trial() {
                                    crate::layered::note("indexed-depth-clear");
                                }
                                return Err(ExecutionError::UnsupportedDrawState);
                            }
                            let flags = write.data & 3;
                            if crate::layered::trial() {
                                crate::layered::note("depth-attempt");
                            }
                            let clear =
                                draw_registers
                                    .depth_clear(registers, flags)
                                    .inspect_err(|_| {
                                        if crate::layered::trial() {
                                            crate::layered::note(
                                                draw_registers.depth.classify(registers, flags),
                                            );
                                        }
                                    })?;
                            let color = if write.data & 0x3c != 0 {
                                registers.write(offset, write.data & !3)?
                            } else {
                                None
                            };
                            batch
                                .add_depth_clear(space, clear, limits, &mut spans)
                                .inspect_err(|_| {
                                    if crate::layered::trial() {
                                        crate::layered::note("depth-preparation");
                                    }
                                })?;
                            if let Some(color) = color {
                                batch.add_clear(space, color, limits, &mut spans)?;
                            }
                            continue;
                        }
                        // Viewport zero is shared by the rasterizer and surface clears.
                        if matches!(offset, 0xc00 | 0xc04) {
                            registers.write(offset, write.data)?;
                        }
                        // The small planner only knows the packed launch.
                        let word = launch.word().ok_or(ExecutionError::UnsupportedDrawState)?;
                        if let Some(command) = draw_registers.write(offset, word)? {
                            if let Some(command) = command {
                                // Constant uploads are ordered. Capture the bytes visible at this
                                // launch and reject other overlapping writes before publication.
                                let (draw, pins) = draw_registers
                                    .plan(space, registers, command, |stage, bank, offset| {
                                        let address = extra
                                            .constant_address(stage, bank, offset)
                                            .ok_or(ExecutionError::ConstantBuffer(
                                            "unbound or short shader bank",
                                        ))?;
                                        let pin = space
                                            .pin(GpuVa(address), 4, Access::Read)
                                            .map_err(ExecutionError::Memory)?;
                                        if constant_feedback(&pin, &batch.copies) {
                                            return Err(ExecutionError::DrawInputFeedback);
                                        }
                                        let mut word = [0; 4];
                                        read_projected(&pin, &mut word, &batch.copies)?;
                                        spans += pin.backing_ranges().count();
                                        batch.snapshot_bytes += 4;
                                        batch.constant_inputs.push(pin);
                                        Ok(u32::from_le_bytes(word))
                                    })
                                    .inspect_err(|_| {
                                        if crate::layered::trial() {
                                            crate::layered::note("draw-plan");
                                            draw_registers.record_shaders(space);
                                            DRAW_PROFILE.with_borrow_mut(|counts| {
                                                counts.clear();
                                                draw_registers.profile(registers, counts);
                                            });
                                        }
                                    })?;
                                batch
                                    .add_draw(space, draw, pins, limits, &mut spans)
                                    .inspect_err(|_| {
                                        if crate::layered::trial() {
                                            crate::layered::note("draw-preparation");
                                        }
                                    })?;
                            }
                            continue;
                        }
                        let clear = match registers.write(offset, write.data) {
                            Ok(clear) => clear,
                            // Plain 3D state the models do not interpret is recorded
                            // (the macro register file keeps its value); later draws
                            // and clears then fail with UnmodelledState.
                            Err(ExecutionError::UnsupportedMethod { offset, .. })
                                if extra.threed && !THREED_ACTIONS.contains(&offset) =>
                            {
                                extra.unmodelled.get_or_insert(offset);
                                if extra.unmodelled_all.len() < UNMODELLED_CAP {
                                    if extra.unmodelled_all.insert(offset)
                                        && crate::layered::trial()
                                    {
                                        // Draws with colour go on without it.
                                        crate::layered::note_text(format!(
                                            "assumed-state-{offset:x}"
                                        ));
                                    }
                                }
                                None
                            }
                            Err(ExecutionError::UnsupportedMethod { offset, .. }) => {
                                if extra.threed && offset == 0x1618 {
                                    draw_registers.record_shaders(space);
                                }
                                return Err(ExecutionError::UnsupportedMethod {
                                    subchannel: write.subchannel,
                                    offset,
                                });
                            }
                            Err(error) => {
                                if crate::layered::trial() && offset == 0x19d0 {
                                    census_clears(
                                        registers.clone(),
                                        draw_registers.depth.clone(),
                                        write.subchannel,
                                        &writes[index..],
                                    );
                                    crate::layered::note(registers.classify(write.data));
                                }
                                return Err(error);
                            }
                        };
                        if let Some(clear) = clear {
                            if crate::layered::trial() {
                                crate::layered::note("color-attempt");
                            }
                            batch
                                .add_clear(space, clear, limits, &mut spans)
                                .inspect_err(|_| {
                                    if crate::layered::trial() {
                                        crate::layered::note("color-preparation");
                                    }
                                })?;
                        }
                        continue;
                    }
                    let EngineState::Dma(registers) = engine else {
                        unreachable!()
                    };
                    match offset {
                        0x100 => {} // Class NOP carries no effect.
                        0x400 | 0x408 => {
                            if write.data > 0xff {
                                return Err(ExecutionError::InvalidAddressUpper(write.data));
                            }
                            if offset == 0x400 {
                                registers.source_upper = Some(write.data);
                            } else {
                                registers.target_upper = Some(write.data);
                            }
                        }
                        0x404 => registers.source_lower = Some(write.data),
                        0x40c => registers.target_lower = Some(write.data),
                        0x418 => registers.length = Some(write.data),
                        0x300 => {
                            if write.data != LINEAR_DMA_LAUNCH {
                                return Err(ExecutionError::UnsupportedLaunch(write.data));
                            }
                            let initialized =
                                |v: Option<u32>| v.ok_or(ExecutionError::UninitializedRegister);
                            let source = GpuVa(
                                (u64::from(initialized(registers.source_upper)?) << 32)
                                    | u64::from(initialized(registers.source_lower)?),
                            );
                            let target = GpuVa(
                                (u64::from(initialized(registers.target_upper)?) << 32)
                                    | u64::from(initialized(registers.target_lower)?),
                            );
                            let length = initialized(registers.length)? as usize;
                            if length == 0 {
                                return Err(ExecutionError::EmptyCopy);
                            }
                            if batch.stats.copy_launches
                                + batch.stats.clear_launches
                                + batch.stats.draw_launches
                                >= limits.launches
                                || length > limits.bytes.saturating_sub(batch.held_bytes())
                            {
                                return Err(capacity("dma-budget"));
                            }
                            let source = space
                                .pin(source, length, Access::Read)
                                .map_err(ExecutionError::Memory)?;
                            let target = space
                                .pin(target, length, Access::Write)
                                .map_err(ExecutionError::Memory)?;
                            spans +=
                                source.backing_ranges().count() + target.backing_ranges().count();
                            if spans > preparation_span_limit() {
                                return Err(capacity("dma-spans"));
                            }
                            // Compare backing identity, not just GPU VA: aliases can
                            // overlap even when their virtual addresses are disjoint.
                            if source.backing_ranges().any(|a| {
                                target.backing_ranges().any(|b| {
                                    a.id == b.id
                                        && a.offset < b.offset + b.length
                                        && b.offset < a.offset + a.length
                                })
                            }) {
                                return Err(ExecutionError::OverlappingCopy);
                            }
                            let mut buffer = Vec::new();
                            buffer
                                .try_reserve_exact(length)
                                .map_err(|_| ExecutionError::Capacity)?;
                            buffer.resize(length, 0);
                            batch
                                .copies
                                .try_reserve(1)
                                .map_err(|_| ExecutionError::Capacity)?;
                            batch.copies.push(Copy {
                                depth: false,
                                source: CopyInput::Memory(source),
                                target,
                                pieces: Box::default(),
                                buffer: buffer.into(),
                            });
                            batch.stats.copy_launches += 1;
                            batch.stats.copied_bytes += length;
                        }
                        _ => {
                            return Err(ExecutionError::UnsupportedMethod {
                                subchannel: write.subchannel,
                                offset,
                            })
                        }
                    }
                }
                Ok(())
            })();
            let Err(error) = result else { break };
            // Preparing everything again without it would cost as much as all
            // that came before. Nothing of it may be in the batch.
            let refused = crate::layered::skips_draws()
                && !resident::lost()
                && (batch.entries() == held_before && LeftOut::leaves_no_trace(&error)
                    || left_out.signals && !error.must_fail());
            if !refused {
                return Err(error);
            }
            let index = reached.get();
            if left_out.launching.get().is_some() {
                crate::layered::skip_draw();
            } else {
                crate::layered::skip_method(&writes[index], &error);
            }
            empty = None;
            from = index + 1;
        }
        reached.set(writes.len());
        left_out.reached.set(None);
        left_out.launching.set(None);
        if let Some(run) = cb_run.take() {
            batch.flush_constant(space, run, &mut spans)?;
        }
        if batch
            .constant_inputs
            .iter()
            .any(|pin| constant_feedback(pin, &batch.copies))
        {
            return Err(ExecutionError::DrawInputFeedback);
        }
        if batch.inputs_snapshotted {
            batch.snapshot_inputs()?;
        }
        let depth = batch
            .depth_inputs
            .iter()
            .flat_map(|p| p.backing_ranges())
            .chain(
                batch
                    .copies
                    .iter()
                    .filter(|c| c.depth)
                    .flat_map(Copy::written),
            );
        let other = batch
            .copies
            .iter()
            .filter(|c| !c.depth)
            .flat_map(Copy::written);
        let inputs = batch.draw_inputs.iter().flat_map(|p| p.backing_ranges());
        if sets_overlap(depth, other) || sets_overlap(inputs, batch.write_ranges()) {
            return Err(ExecutionError::DrawInputFeedback);
        }
        for engine in batch.state.channels.iter().flatten() {
            match engine {
                EngineState::Color(_, _, extra)
                    if extra.triangle_list || extra.point_list || extra.marker_pending =>
                {
                    return Err(ExecutionError::UnsupportedDrawState)
                }
                EngineState::Color(_, _, extra) => extra.i2m.require_idle()?,
                EngineState::InlineToMemory(i2m) => i2m.require_idle()?,
                _ => {}
            }
        }
        // A draw or clear anywhere in a batch whose 3D state includes ignored
        // writes (earlier or later in the batch) is rejected as a whole. When
        // refused draws are skipped, each was judged by the state it had.
        if !crate::layered::skips_draws()
            && !(batch.stats.draw_launches == 0
                && batch.clears.is_empty()
                && batch.depth_clears.is_empty())
        {
            if let Some(error) = batch.state.channels.iter().flatten().find_map(|e| match e {
                EngineState::Color(_, _, extra) if batch.stats.draw_launches != 0 => {
                    extra.draw_error("batch")
                }
                EngineState::Color(_, _, extra) => extra.unmodelled_error("batch"),
                _ => None,
            }) {
                return Err(error);
            }
        }
        Ok(batch)
    }
}

impl PreparedBatch {
    /// The sizes of the lists that methods add to.
    fn entries(&self) -> [usize; 7] {
        [
            self.copies.len(),
            self.clears.len(),
            self.depth_clears.len(),
            self.draws.len(),
            self.graphics_order.len(),
            self.syncpoint_increments.len(),
            self.device_drawn,
        ]
    }
    /// Extend the pending constant-buffer run with one word, or flush it and
    /// start a new run when `address` is not contiguous.
    fn append_constant(
        &mut self,
        space: &GpuAddressSpace,
        run: Option<(u64, Vec<u8>)>,
        address: u64,
        data: u32,
        spans: &mut usize,
    ) -> Result<Option<(u64, Vec<u8>)>, ExecutionError> {
        let mut run = match run {
            Some((start, bytes)) if start + bytes.len() as u64 == address => (start, bytes),
            Some(other) => {
                self.flush_constant(space, other, spans)?;
                (address, Vec::new())
            }
            None => (address, Vec::new()),
        };
        run.1.extend_from_slice(&data.to_le_bytes());
        Ok(Some(run))
    }
    /// Append the outputs of `count` vertices to the stream output buffers.
    fn capture_points(
        &mut self,
        space: &GpuAddressSpace,
        subchannel: usize,
        count: u32,
        limits: ExecutionLimits,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let _timer = crate::layered::phase("capture-points");
        let refuse = |reason: &'static str| {
            crate::layered::note(reason);
            ExecutionError::UnsupportedDrawState
        };
        let Some(EngineState::Color(_, draw, extra)) = &mut self.state.channels[subchannel] else {
            return Err(refuse("stream-out-channel"));
        };
        if let Some(error) = extra.draw_error("draw") {
            return Err(error);
        }
        let condition = match extra.render_override {
            0 => extra.render_enable[2],
            mode => Some(u32::from(mode == 1)),
        };
        if !matches!(condition, None | Some(1)) {
            return Err(refuse("stream-out-conditional"));
        }
        let first = extra
            .array_first
            .ok_or(ExecutionError::UninitializedRegister)?;
        if count == 0 || count > 1 << 16 || first > 1 << 24 {
            return Err(refuse("stream-out-count"));
        }
        // Array fetches always use the array index, so a shader-visible ID
        // that differs from it is not implemented.
        if extra.vertex_id_base(first) != Some(first) {
            return Err(refuse("stream-out-vertex-id"));
        }
        let instance = extra
            .base_instance
            .zip(extra.instance)
            .and_then(|(a, b)| a.checked_add(b))
            .ok_or_else(|| refuse("stream-out-instance"))?;
        let launches =
            self.stats.copy_launches + self.stats.clear_launches + self.stats.draw_launches;
        if launches >= limits.launches {
            return Err(capacity("stream-out-launches"));
        }
        let targets = extra.stream_out.reserve(count).map_err(refuse)?;
        let copies = &self.copies;
        let available = limits.bytes.saturating_sub(self.snapshot_bytes);
        let bytes = std::cell::Cell::new(0usize);
        let inputs = std::cell::RefCell::new(Vec::new());
        let memory = |address, size, _| {
            let next = cache_budget(bytes.get(), 0, size, false, available)?;
            let pin = space
                .pin(GpuVa(address), size, Access::Read)
                .map_err(|_| "stream-out-input-map")?;
            let mut data = vec![0; size];
            read_projected(&pin, &mut data, copies).map_err(|_| "stream-out-input-read")?;
            inputs.borrow_mut().push(pin);
            bytes.set(next.0);
            Ok(data)
        };
        let words = std::cell::RefCell::new(ConstantWords::new(1 << 16));
        let constant = |bank, offset| {
            // Vertex shaders use the first set of bindings.
            let address = extra.constant_address(0, bank, offset)?;
            let word = words.borrow_mut().read(space, copies, address);
            word.map_err(|reason| {
                crate::layered::note_text(format!("stream-out-constant-{reason}"));
            })
            .ok()
        };
        let peek = |bank| {
            let &(base, size) = extra.bindings.get(&(0, bank))?;
            let size = (size as usize).min(1 << 16);
            let pin = space.pin(GpuVa(base), size, Access::Read).ok()?;
            let mut data = vec![0; size];
            read_projected(&pin, &mut data, copies).ok()?;
            Some(data)
        };
        let ids = crate::layered::TriangleIds { first, instance };
        let (outputs, programs) = draw
            .vertex_exports(space, ids, count, &memory, &constant, &peek)
            .map_err(refuse)?;
        let constants = words.into_inner().into_pins(space)?;
        let mut inputs = inputs.into_inner();
        self.snapshot_bytes += bytes.get()
            + constants.iter().map(GpuMemoryRange::len).sum::<usize>()
            + programs.iter().map(GpuMemoryRange::len).sum::<usize>();
        inputs.extend(programs);
        *spans += inputs
            .iter()
            .chain(&constants)
            .map(|p| p.backing_ranges().count())
            .sum::<usize>();
        if *spans > preparation_span_limit() {
            return Err(capacity("stream-out-input-spans"));
        }
        let _timer = crate::layered::phase("capture-writes");
        let before = self.copies.len();
        for target in &targets {
            for (address, bytes) in target.writes(&outputs).map_err(refuse)? {
                self.push_prepared(space, address, bytes, spans, false)?;
            }
        }
        // Reading its own output, or two outputs in one place, has no
        // defined order.
        let mut written: Vec<_> = self.copies[before..]
            .iter()
            .flat_map(Copy::written)
            .collect();
        let read = inputs.iter().chain(&constants);
        if sets_overlap(
            read.flat_map(|p| p.backing_ranges()),
            written.iter().copied(),
        ) {
            crate::layered::note("stream-out-feedback");
            return Err(ExecutionError::DrawInputFeedback);
        }
        crate::layered::add("captured-pieces".into(), written.len());
        written.sort_unstable_by_key(|r| (r.id, r.offset));
        if written.windows(2).any(|w| overlaps(w[0], w[1])) {
            crate::layered::note("stream-out-alias");
            return Err(ExecutionError::DrawInputFeedback);
        }
        self.texture_inputs.extend(inputs.into_iter().map(Rc::new));
        self.constant_inputs.extend(constants);
        self.stats.draw_launches += 1;
        crate::layered::note("points-captured");
        Ok(())
    }
    /// Both the host channel and 3D engine release in prepared write order.
    fn release(
        &mut self,
        space: &GpuAddressSpace,
        address: u64,
        payload: u64,
        timestamped: bool,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let mut bytes = (payload as u32).to_le_bytes().to_vec();
        if timestamped {
            // 16-byte report contains the full counter and 64-bit timestamp.
            let time = self.state.gpu_time_ns.ok_or(ExecutionError::Semaphore(
                "16-byte release needs a GPU timestamp",
            ))?;
            if address % 16 != 0 {
                return Err(ExecutionError::Semaphore("16-byte release misaligned"));
            }
            bytes.extend_from_slice(&((payload >> 32) as u32).to_le_bytes());
            bytes.extend_from_slice(&time.to_le_bytes());
        }
        self.push_prepared(space, address, bytes, spans, false)?;
        self.stats.semaphore_releases += 1;
        Ok(())
    }

    fn semaphore(
        &mut self,
        space: &GpuAddressSpace,
        offset: u32,
        data: u32,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        if offset != HOST_SEMAPHORE_D {
            self.state.semaphore[((offset - HOST_SEMAPHORE_A) / 4) as usize] = Some(data);
            return Ok(());
        }
        let [Some(high), Some(low), Some(payload)] = self.state.semaphore else {
            return Err(ExecutionError::Semaphore(
                "operation before address/payload",
            ));
        };
        if high > 0xff || low % 4 != 0 {
            return Err(ExecutionError::Semaphore("invalid address"));
        }
        if data & !SEM_KNOWN_BITS != 0 {
            return Err(ExecutionError::SemaphoreOperation(data));
        }
        let address = u64::from(high) << 32 | u64::from(low);
        match data & 0x1f {
            SEM_RELEASE => {
                self.release(
                    space,
                    address,
                    u64::from(payload),
                    data & (1 << 24) == 0,
                    spans,
                )?;
            }
            op @ (SEM_ACQUIRE | SEM_ACQ_GEQ | SEM_ACQ_AND) => {
                let source = space
                    .pin(GpuVa(address), 4, Access::Read)
                    .map_err(ExecutionError::Memory)?;
                let mut value = [0; 4];
                read_projected(&source, &mut value, &self.copies)?;
                let value = u32::from_le_bytes(value);
                let satisfied = match op {
                    SEM_ACQUIRE => value == payload,
                    // GEQ compares as a wrapping sequence number.
                    SEM_ACQ_GEQ => (value.wrapping_sub(payload) as i32) >= 0,
                    _ => value & payload != 0,
                };
                if !satisfied {
                    return Err(ExecutionError::SemaphoreAcquire {
                        address,
                        value,
                        payload,
                    });
                }
                self.stats.semaphore_acquires += 1;
            }
            _ => return Err(ExecutionError::SemaphoreOperation(data)),
        }
        Ok(())
    }
    /// SYNCPOINTB: bit 0 operation (0 wait, 1 increment), bit 4 wait switch,
    /// bits 8-19 syncpoint index. Increments are reported to the channel
    /// owner, which applies them on commit; waits need the syncpoint table
    /// and fail explicitly.
    fn syncpoint(&mut self, data: u32) -> Result<(), ExecutionError> {
        if data & !(1 | 1 << 4 | 0xfff << 8) != 0 {
            return Err(ExecutionError::SyncpointOperation(data));
        }
        if data & 1 == 0 {
            return Err(ExecutionError::SyncpointOperation(data));
        }
        self.increment_syncpoint((data >> 8) & 0xfff)
    }
    fn increment_syncpoint(&mut self, id: u32) -> Result<(), ExecutionError> {
        self.syncpoint_increments
            .try_reserve(1)
            .map_err(|_| ExecutionError::Capacity)?;
        self.syncpoint_increments.push(id);
        Ok(())
    }
    pub(crate) fn syncpoint_increments(&self) -> &[u32] {
        &self.syncpoint_increments
    }
    /// Turn a constant-buffer run into an ordered prepared write.
    fn flush_constant(
        &mut self,
        space: &GpuAddressSpace,
        (start, bytes): (u64, Vec<u8>),
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        self.push_prepared(space, start, bytes, spans, true)
    }
    /// Queue an ordered write of known bytes (constant buffer or I2M data).
    /// Run a compute launch on memory as all earlier writes leave it.
    fn compute(
        &mut self,
        space: &GpuAddressSpace,
        registers: &crate::compute::Registers,
        data: u32,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        self.snapshot_inputs()?;
        let result = crate::compute::launch(registers, data, &|address, size| {
            let pin = space
                .pin(GpuVa(address), size, Access::Read)
                .map_err(|e| format!("memory {e:?}"))?;
            let mut bytes = vec![0; size];
            self.read_after(&pin, &mut bytes)
                .map_err(|e| format!("memory {e:?}"))?;
            Ok((pin, bytes))
        });
        crate::survey::launched(result.as_deref().map_err(String::as_str));
        let writes = result.map_err(|reason| {
            if crate::layered::trial() {
                crate::layered::note("compute-refused");
            }
            ExecutionError::Compute(reason)
        })?;
        self.stats.compute_launches += 1;
        for (address, bytes) in writes {
            self.push_prepared(space, address, bytes, spans, false)?;
        }
        Ok(())
    }
    fn push_prepared(
        &mut self,
        space: &GpuAddressSpace,
        start: u64,
        bytes: Vec<u8>,
        spans: &mut usize,
        constant: bool,
    ) -> Result<(), ExecutionError> {
        let total = self.held_bytes();
        if bytes.len() > self.byte_limit.saturating_sub(total) {
            return Err(capacity("upload-bytes"));
        }
        let target = space
            .pin(GpuVa(start), bytes.len(), Access::Write)
            .map_err(ExecutionError::Memory)?;
        *spans += target.backing_ranges().count();
        if *spans > preparation_span_limit() {
            return Err(capacity("upload-spans"));
        }
        self.copies
            .try_reserve(1)
            .map_err(|_| ExecutionError::Capacity)?;
        self.stats.copied_bytes += bytes.len();
        if constant {
            self.stats.constant_bytes += bytes.len();
        } else {
            self.stats.inline_bytes += bytes.len();
        }
        self.copies.push(Copy {
            depth: false,
            source: if constant {
                CopyInput::ConstantUpload
            } else {
                CopyInput::Prepared
            },
            target,
            pieces: Box::default(),
            buffer: bytes.into(),
        });
        Ok(())
    }
    /// Clear the image of a surface as well, which would have to be loaded
    /// again otherwise. The writes from `first` on are those of the clear.
    /// With `part`, these bits of every word and the size in bytes, there are
    /// none yet, and the clear is only done if this returns true.
    fn fill_device(
        &mut self,
        space: &GpuAddressSpace,
        surface: crate::ColorClear,
        mut texel: Vec<u8>,
        first: usize,
        part: Option<(u32, usize)>,
    ) -> Result<bool, ExecutionError> {
        use crate::accel::{self, HostFormat};
        if (self.copies.len() == first && part.is_none()) || !accel::available() {
            return Ok(false);
        }
        let Some(format) = HostFormat::target(surface.format) else {
            return Ok(false);
        };
        let mut mask = u32::MAX;
        if let Some((part, _)) = part {
            // In the order of the device: the stencil is the highest byte.
            let mut bytes = part.to_le_bytes();
            crate::depth::to_host(surface.format, &mut bytes);
            mask = u32::from_le_bytes(bytes);
            if format != HostFormat::Depth24Stencil8 || ![0xff_ffff, 0xff00_0000].contains(&mask) {
                return Ok(false);
            }
        }
        let region = surface.rect;
        // Earlier writes must not see the image as it is after this one.
        self.snapshot_inputs()?;
        let copies = &self.copies;
        self.residents.refresh(first, |from| {
            copies[from..first].iter().map(|c| (&c.buffer, &c.target))
        });
        let surface = crate::ColorClear {
            color: [0; 4],
            mask: 15,
            encode_srgb: false,
            ..surface
        };
        let at = self.residents.target(surface, format, first, |extent| {
            place_of(space, &surface, extent)
        });
        let Ok(at) = at else {
            return Ok(false);
        };
        let resident = self.residents.get(at);
        if part.is_some() {
            // The other part has to be there, and memory for all of it.
            let held = resident
                .valid
                .is_some_and(|v| resident::contains(v, region));
            let pinned = || {
                let extent = Extent::new(&surface, region)?;
                pin_runs(space, &surface, &extent, Access::Write)
            };
            if !held || pinned().is_err() {
                crate::layered::note("device-clear-part-absent");
                return Ok(false);
            }
        }
        let valid = resident.valid.unwrap_or(region);
        let valid = if part.is_none() && resident::contains(region, valid) {
            region
        } else if resident::contains(valid, region) {
            valid
        } else {
            // These writes make the image stale, as it is known by one region.
            return Ok(false);
        };
        crate::depth::to_host(surface.format, &mut texel);
        let _timer = crate::layered::phase("device-clear");
        let owned = (self.residents).own(at, part.is_none().then_some(region));
        let image = &self.residents.get(at).image;
        if let Err(reason) = owned.and_then(|()| accel::fill(image, region, &texel, mask)) {
            crate::layered::note_text(format!("device-clear-{reason}"));
            self.residents.forget(at);
            return Ok(false);
        }
        crate::layered::note("device-cleared");
        let resident = self.residents.get_mut(at);
        resident.valid = Some(valid);
        if surface.format == crate::RGB11_FLOAT {
            let others = resident.finite || valid == region;
            resident.finite = others && crate::surface::finite(&texel);
        }
        let writes = &self.copies.items[first..];
        let (depth, bytes) = match part {
            Some((_, bytes)) => (true, bytes),
            None => (
                writes[0].depth,
                writes.iter().map(|c| c.buffer.len()).sum::<usize>(),
            ),
        };
        let covered = |p: &mut resident::Pending| {
            !p.rows.fetched() && resident::contains(region, p.rows.region)
        };
        if let Some(old) = resident.pending.take_if(covered) {
            crate::layered::note("device-superseded");
            for copy in &mut self.copies.items[old.items] {
                self.device_held -= copy.buffer.len();
                copy.buffer = Body::Superseded;
            }
        }
        // Draws may still change rows that nothing fetched, which stand before
        // these writes. So the clear has to be a part of them, or they are done.
        if let Some(old) = resident.pending.take_if(|p| !p.rows.fetched()) {
            if resident::contains(old.rows.region, region) {
                crate::layered::note("device-clear-joined");
                for copy in &mut self.copies.items[first..] {
                    copy.buffer = Body::Superseded;
                }
                resident.pending = Some(old);
                self.device_drawn += bytes;
                resident.seen = self.copies.len();
                return Ok(true);
            }
        }
        // The image has the bytes, so memory can wait for them like for those
        // of a draw. All of what it waits for already is written again.
        let old = resident.unfetched().map(|old| old.0);
        let dirty = old.filter(|old| resident::contains(*old, region));
        let dirty = dirty.unwrap_or(region);
        let pinned = Extent::new(&surface, dirty).and_then(|extent| {
            let pins = pin_runs(space, &surface, &extent, Access::Write)?;
            Ok((extent, pins))
        });
        if let Ok((extent, pins)) = pinned {
            let rows = Rc::new(DeviceRows::new(resident, dirty, &extent));
            let bodies = extent.runs.iter().map(|&(offset, length)| {
                let at = offset as usize - extent.base;
                Body::Device {
                    rows: rows.clone(),
                    at: at..at + length,
                }
            });
            let written = &mut self.copies.items[first..];
            let lengths = written.iter().map(|c| c.buffer.len());
            if dirty == region && lengths.eq(extent.runs.iter().map(|r| r.1)) {
                for (copy, body) in written.iter_mut().zip(bodies) {
                    copy.buffer = body;
                }
            } else {
                written.iter_mut().for_each(|c| c.buffer = Body::Superseded);
                for (target, buffer) in pins.into_iter().zip(bodies) {
                    self.copies.push(Copy {
                        depth,
                        source: CopyInput::Prepared,
                        target,
                        pieces: Box::default(),
                        buffer,
                    });
                }
            }
            self.device_held += extent.runs.iter().map(|r| r.1).sum::<usize>();
            self.device_drawn += bytes;
            drop(
                resident
                    .owed
                    .take_if(|o| resident::contains(dirty, o.region)),
            );
            resident.pending = Some(resident::Pending {
                rows,
                items: first..self.copies.len(),
            });
        } else if part.is_some() {
            return Err(capacity("depth-part-memory"));
        }
        resident.seen = self.copies.len();
        Ok(true)
    }
    fn add_depth_clear(
        &mut self,
        space: &GpuAddressSpace,
        mut clear: crate::DepthClear,
        limits: ExecutionLimits,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let (mask, bits) = clear.storage_word();
        let empty = mask == 0 || clear.rect[0] == clear.rect[2] || clear.rect[1] == clear.rect[3];
        let full = clear.width == 16 && clear.height == 8 && clear.rect == [0, 0, 16, 8];
        let tiled = crate::layered::trial()
            || clear.width > 16
            || clear.height > 8
            || clear.depth_shift.is_some();
        let [left, top, right, bottom] = clear.rect;
        let bytes = if empty {
            0
        } else if tiled {
            ((right - left) * (bottom - top) * 4) as usize
        } else {
            512
        };
        let snapshot = if mask != u32::MAX {
            bytes
        } else if empty || full || tiled {
            0
        } else {
            512
        };
        if self.stats.copy_launches + self.stats.clear_launches + self.stats.draw_launches
            >= limits.launches
            || bytes + snapshot > limits.bytes.saturating_sub(self.held_bytes())
        {
            return Err(capacity("depth-budget"));
        }
        self.snapshot_inputs()?;
        let first = self.copies.len();
        let on_device = !empty && tiled && mask != u32::MAX && {
            let texel = bits.to_le_bytes().to_vec();
            self.fill_device(space, clear.surface(), texel, first, Some((mask, bytes)))?
        };
        if on_device {
            crate::layered::note("device-cleared-part");
        } else if !empty && tiled {
            // Emit exact depth intervals so partial blocks and padding are
            // preserved without a snapshot of the entire depth allocation.
            let runs = crate::clear::tiled_runs(
                [left * 4, top, right * 4, bottom],
                (clear.width * 4).next_multiple_of(64),
                clear.height,
                clear.block_height,
                1,
                0,
            )?;
            self.copies
                .try_reserve(runs.len())
                .map_err(|_| ExecutionError::Capacity)?;
            for (offset, length) in runs {
                let target = space
                    .pin(GpuVa(clear.address.0 + offset), length, Access::Write)
                    .map_err(ExecutionError::Memory)?;
                *spans += target.backing_ranges().count();
                if *spans > preparation_span_limit() {
                    return Err(capacity("depth-write-spans"));
                }
                let buffer = if mask != u32::MAX {
                    let source = space
                        .pin(GpuVa(clear.address.0 + offset), length, Access::Read)
                        .map_err(ExecutionError::Memory)?;
                    *spans += source.backing_ranges().count();
                    if *spans > preparation_span_limit() {
                        return Err(capacity("depth-read-spans"));
                    }
                    let mut raw = vec![0; length];
                    read_projected(&source, &mut raw, &self.copies)?;
                    for pixel in raw.chunks_exact_mut(4) {
                        let old = u32::from_le_bytes(pixel.try_into().unwrap());
                        let word = (old & !mask) | bits;
                        pixel.copy_from_slice(&word.to_le_bytes());
                    }
                    self.depth_inputs.push(source);
                    raw.into()
                } else {
                    Body::repeated(&bits.to_le_bytes(), length)
                };
                self.copies.push(Copy {
                    depth: true,
                    source: CopyInput::Prepared,
                    target,
                    pieces: Box::default(),
                    buffer,
                });
            }
        } else if !empty {
            let target = space
                .pin(clear.address, 512, Access::Write)
                .map_err(ExecutionError::Memory)?;
            let source = if full {
                None
            } else {
                Some(
                    space
                        .pin(clear.address, 512, Access::Read)
                        .map_err(ExecutionError::Memory)?,
                )
            };
            *spans += target.backing_ranges().count()
                + source.as_ref().map_or(0, |s| s.backing_ranges().count());
            if *spans > preparation_span_limit() {
                return Err(capacity("depth-gob-spans"));
            }
            let mut raw = vec![0; 512];
            if let Some(source) = &source {
                read_projected(source, &mut raw, &self.copies)?;
            }
            for y in clear.rect[1]..clear.rect[3] {
                for x in clear.rect[0]..clear.rect[2] {
                    let at = crate::depth::offset(x as usize, y as usize);
                    raw[at..at + 4].copy_from_slice(&clear.value.to_le_bytes());
                }
            }
            if let Some(source) = source {
                self.depth_inputs.push(source);
            }
            self.copies.push(Copy {
                depth: true,
                source: CopyInput::Prepared,
                target,
                pieces: Box::default(),
                buffer: raw.into(),
            });
        }
        if mask != u32::MAX && !on_device {
            crate::layered::note_text(format!("depth-clear-part-{mask:08x}"));
        }
        if tiled && mask == u32::MAX {
            let texel = bits.to_le_bytes().to_vec();
            self.fill_device(space, clear.surface(), texel, first, None)?;
        }
        clear.before_draw = self.draws.len() as u32;
        self.depth_clears.push(clear);
        self.stats.clear_launches += 1;
        self.stats.cleared_bytes += bytes;
        self.snapshot_bytes += snapshot;
        Ok(())
    }
    fn add_clear(
        &mut self,
        space: &GpuAddressSpace,
        clear: crate::ColorClear,
        limits: ExecutionLimits,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let length = (clear.rect[2] - clear.rect[0]) as usize * clear.pixel_bytes() as usize;
        let rows = (clear.rect[3] - clear.rect[1]) as usize;
        let bytes = length.checked_mul(rows).ok_or(ExecutionError::Capacity)?;
        if self.stats.copy_launches + self.stats.clear_launches + self.stats.draw_launches
            >= limits.launches
            || bytes > limits.bytes.saturating_sub(self.held_bytes())
        {
            return Err(capacity("color-budget"));
        }
        self.clears
            .try_reserve(1)
            .map_err(|_| ExecutionError::Capacity)?;
        let pattern = clear.pattern();
        let (color, mask) = if pattern.is_some() {
            ([0; 4], 15)
        } else {
            clear.storage_color()
        };
        let first = self.copies.len();
        if bytes > 0 {
            let runs = clear.runs()?;
            self.copies
                .try_reserve(runs.len())
                .map_err(|_| ExecutionError::Capacity)?;
            for (offset, length) in runs {
                let address = clear
                    .address
                    .0
                    .checked_add(offset)
                    .ok_or(ExecutionError::Capacity)?;
                let target = space
                    .pin(GpuVa(address), length, Access::Write)
                    .map_err(ExecutionError::Memory)?;
                let previous = if mask != 15 {
                    Some(
                        space
                            .pin(GpuVa(address), length, Access::Read)
                            .map_err(ExecutionError::Memory)?,
                    )
                } else {
                    None
                };
                *spans += target.backing_ranges().count()
                    + previous.as_ref().map_or(0, |p| p.backing_ranges().count());
                if *spans > preparation_span_limit() {
                    return Err(capacity("color-spans"));
                }
                if let Some(pixel) = &pattern {
                    self.copies.push(Copy {
                        depth: false,
                        source: CopyInput::Prepared,
                        target,
                        pieces: Box::default(),
                        buffer: Body::repeated(pixel, length),
                    });
                    continue;
                }
                let buffer = if mask == 15 {
                    Body::repeated(&color, length)
                } else {
                    let kept = |i| if mask & (1u32 << i) != 0 { color[i] } else { 0 };
                    let mut buffer = vec![0; length];
                    let pixel: [u8; 4] = std::array::from_fn(kept);
                    crate::clear::fill_pixels(&mut buffer, &pixel);
                    buffer.into()
                };
                self.copies.push(Copy {
                    depth: false,
                    source: CopyInput::Solid {
                        color,
                        mask,
                        previous,
                    },
                    target,
                    pieces: Box::default(),
                    buffer,
                });
            }
        }
        if mask == 15 {
            let texel = pattern.unwrap_or_else(|| color.to_vec());
            self.fill_device(space, clear, texel, first, None)?;
        }
        self.graphics_order.push(false);
        self.clears.push(clear);
        self.stats.clear_launches += 1;
        self.stats.cleared_bytes += bytes;
        Ok(())
    }
}

// Many small tiled rows can refer to a shared allocation. Sort only the
// validation metadata, keeping ordered memory effects intact.
pub(crate) fn sets_overlap(
    left: impl Iterator<Item = BackingRange>,
    right: impl Iterator<Item = BackingRange>,
) -> bool {
    let mut a: Vec<_> = left.collect();
    if a.is_empty() {
        return false;
    }
    let mut b: Vec<_> = right.collect();
    if b.is_empty() {
        return false;
    }
    let key = |r: &BackingRange| (r.id, r.offset);
    a.sort_unstable_by_key(key);
    b.sort_unstable_by_key(key);
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        if overlaps(a[i], b[j]) {
            return true;
        }
        if key(&a[i]) < key(&b[j]) {
            i += 1;
        } else {
            j += 1;
        }
    }
    false
}

/// Memory that is compared with many ranges: sorted, and without overlaps.
struct Covered(Vec<BackingRange>);
impl Covered {
    fn new(ranges: impl Iterator<Item = BackingRange>) -> Self {
        let mut all: Vec<_> = ranges.filter(|r| r.length != 0).collect();
        all.sort_unstable_by_key(|r| (r.id, r.offset));
        all.dedup_by(|next, last| join(last, *next));
        Self(all)
    }
    fn touches(&self, range: BackingRange) -> bool {
        let before = |r: &BackingRange| (r.id, r.offset + r.length) <= (range.id, range.offset);
        let next = self.0.get(self.0.partition_point(before));
        next.is_some_and(|r| overlaps(*r, range))
    }
}

/// Extend a range by one that starts in it or right after it.
fn join(range: &mut BackingRange, next: BackingRange) -> bool {
    let end = range.offset + range.length;
    let joined = next.id == range.id && (range.offset..=end).contains(&next.offset);
    if joined {
        range.length = end.max(next.offset + next.length) - range.offset;
    }
    joined
}
/// Whether writes to different targets of one draw share memory.
/// `owners` has the slot of each write, or nothing for a single target.
fn targets_alias(owners: &[u8], copies: &[Copy]) -> bool {
    let ranges = |slot: u8| {
        let own = owners.iter().zip(copies).filter(move |(o, _)| **o == slot);
        own.flat_map(|(_, c)| c.written())
    };
    let used = |slot: &u8| owners.contains(slot);
    (1..8u8).filter(used).any(|i| {
        (0..i)
            .filter(used)
            .any(|j| sets_overlap(ranges(i), ranges(j)))
    })
}

fn overlaps(a: BackingRange, b: BackingRange) -> bool {
    a.id == b.id && a.offset < b.offset + b.length && b.offset < a.offset + a.length
}
fn cache_budget(
    total: usize,
    depth: usize,
    size: usize,
    is_depth: bool,
    available: usize,
) -> Result<(usize, usize), &'static str> {
    const MAX: usize = 32 * 1024 * 1024;
    let bytes = total.checked_add(size).ok_or("texture-budget")?;
    let z = if is_depth {
        depth.checked_add(size).ok_or("depth-cache-budget")?
    } else {
        depth
    };
    if z > MAX {
        return Err("depth-cache-budget");
    }
    // One scene draw can sample several full-size images and texture sets,
    // still within the caller's transaction limit. Depth has a smaller cap.
    if bytes.checked_sub(z).is_none_or(|n| n > 6 * MAX) {
        return Err("texture-cache-budget");
    }
    if bytes > available {
        return Err("texture-transaction-budget");
    }
    Ok((bytes, z))
}

// Only explicit constant uploads may alias a shader bank. Check before
// reading a word and again after later writes have been collected.
/// The constants that a launch read. Programs read many words that are close
/// together, so memory is read a line at a time. Only the words that were asked
/// for count as read: a later write next to them is no conflict.
struct ConstantWords {
    lines: std::collections::BTreeMap<u64, Option<ConstantLine>>,
    /// Words of lines that can not be read as a whole.
    single: std::collections::BTreeMap<u64, u32>,
    count: usize,
    limit: usize,
}
struct ConstantLine {
    pin: GpuMemoryRange,
    bytes: [u8; ConstantWords::LINE],
    /// One bit for each word.
    used: u16,
}
impl ConstantWords {
    const LINE: usize = 64;
    fn new(limit: usize) -> Self {
        Self {
            lines: Default::default(),
            single: Default::default(),
            count: 0,
            limit,
        }
    }
    /// The word at an aligned address, as it is before the launch.
    fn read(
        &mut self,
        space: &GpuAddressSpace,
        copies: &CopyList,
        address: u64,
    ) -> Result<u32, &'static str> {
        let base = address & !(Self::LINE as u64 - 1);
        let line = self.lines.entry(base).or_insert_with(|| {
            let pin = space.pin(GpuVa(base), Self::LINE, Access::Read).ok()?;
            if constant_feedback(&pin, copies) {
                return None;
            }
            let mut bytes = [0; Self::LINE];
            read_projected(&pin, &mut bytes, copies).ok()?;
            Some(ConstantLine {
                pin,
                bytes,
                used: 0,
            })
        });
        let at = (address - base) as usize;
        let bit = 1 << (at / 4);
        let known = match line {
            Some(line) => line.used & bit != 0,
            None => self.single.contains_key(&address),
        };
        if !known && self.count >= self.limit {
            return Err("word-limit");
        }
        let word = match line {
            Some(line) => {
                line.used |= bit;
                u32::from_le_bytes(line.bytes[at..at + 4].try_into().unwrap())
            }
            None if known => self.single[&address],
            None => {
                let pin = space.pin(GpuVa(address), 4, Access::Read);
                let pin = pin.map_err(|_| "unmapped")?;
                if constant_feedback(&pin, copies) {
                    return Err("pending-write");
                }
                let mut word = [0; 4];
                read_projected(&pin, &mut word, copies).map_err(|_| "unreadable")?;
                let word = u32::from_le_bytes(word);
                self.single.insert(address, word);
                word
            }
        };
        self.count += usize::from(!known);
        Ok(word)
    }
    /// The memory of exactly the words that were read.
    fn into_pins(self, space: &GpuAddressSpace) -> Result<Vec<GpuMemoryRange>, ExecutionError> {
        let pin = |address, size| {
            let pin = space.pin(GpuVa(address), size, Access::Read);
            pin.map_err(ExecutionError::Memory)
        };
        let mut pins = Vec::with_capacity(self.lines.len() + self.single.len());
        for (base, line) in self.lines {
            let Some(line) = line else { continue };
            if line.used == u16::MAX {
                pins.push(line.pin);
                continue;
            }
            let mut left = line.used;
            while left != 0 {
                let first = left.trailing_zeros();
                let words = (left >> first).trailing_ones();
                pins.push(pin(base + 4 * u64::from(first), 4 * words as usize)?);
                left &= !(((1u32 << words) - 1) << first) as u16;
            }
        }
        for address in self.single.into_keys() {
            pins.push(pin(address, 4)?);
        }
        Ok(pins)
    }
}
fn constant_feedback(pin: &GpuMemoryRange, copies: &CopyList) -> bool {
    copies.foreign_write(pin)
}
/// The memory that the draws of a submission read images and descriptors
/// from. Most are read by many draws, and a large one has many pieces.
/// Mappings cannot change while this is used.
#[derive(Default)]
struct SharedPins {
    known: std::cell::RefCell<ByPlace<Rc<GpuMemoryRange>>>,
    /// Those that the submission already holds.
    held: std::collections::HashSet<*const GpuMemoryRange>,
}
impl SharedPins {
    fn pin(
        &self,
        space: &GpuAddressSpace,
        range: (u64, usize),
        keep: bool,
    ) -> Result<Rc<GpuMemoryRange>, GpuMemoryError> {
        let new = || {
            space
                .pin(GpuVa(range.0), range.1, Access::Read)
                .map(Rc::new)
        };
        if !keep {
            return new();
        }
        if let Some(pin) = self.known.borrow().get(&range) {
            return Ok(pin.clone());
        }
        let pin = new()?;
        crate::layered::add("input-pieces".into(), pin.backing_ranges().count());
        self.known.borrow_mut().insert(range, pin.clone());
        Ok(pin)
    }
    /// Those that the submission does not hold yet. Each of them came from
    /// here and lives as long, so its address is its own.
    fn unseen<'a>(
        &'a mut self,
        pins: impl Iterator<Item = Rc<GpuMemoryRange>> + 'a,
    ) -> impl Iterator<Item = Rc<GpuMemoryRange>> + 'a {
        pins.filter(|p| self.held.insert(Rc::as_ptr(p)))
    }
}
/// Which bytes the textures of a submission were read as. A stamp names the
/// bytes of a range for as long as no prepared write reaches it.
#[derive(Default)]
struct LevelReads(ByPlace<LevelRead>);
struct LevelRead {
    name: u64,
    /// How many prepared writes there were when it was last looked at.
    seen: usize,
    /// Everything lies in here, if it is all in one piece of memory.
    around: Option<BackingRange>,
}
impl LevelRead {
    /// Whether a write since then may have reached it. Most are nowhere near.
    fn reached(&self, pin: &GpuMemoryRange, copies: &CopyList) -> bool {
        const FEW: usize = 256;
        let later = copies.get(self.seen..).unwrap_or_default();
        let near = |around| {
            let mut targets = later.iter().flat_map(|c| c.target.backing_ranges());
            targets.any(|t| overlaps(t, around))
        };
        match self.around {
            Some(around) if later.len() <= FEW && !near(around) => false,
            _ => copies.written_since(pin, self.seen),
        }
    }
}
/// The range around all of them, if they are in the same memory.
fn around_all(mut ranges: impl Iterator<Item = BackingRange>) -> Option<BackingRange> {
    let first = ranges.next()?;
    let (mut low, mut high) = (first.offset, first.offset + first.length);
    for r in ranges {
        if r.id != first.id {
            return None;
        }
        low = low.min(r.offset);
        high = high.max(r.offset + r.length);
    }
    Some(BackingRange {
        offset: low,
        length: high - low,
        ..first
    })
}
/// By address and size. The game does not choose what collides here to any
/// gain, and these are asked for thousands of times in a picture.
type ByPlace<T> =
    std::collections::HashMap<(u64, usize), T, std::hash::BuildHasherDefault<PlaceHasher>>;
#[derive(Default)]
struct PlaceHasher(u64);
impl std::hash::Hasher for PlaceHasher {
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|&b| self.write_u64(b.into()));
    }
    fn write_u64(&mut self, v: u64) {
        let mixed = (self.0 ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        self.0 = mixed ^ mixed >> 29;
    }
    fn write_usize(&mut self, v: usize) {
        self.write_u64(v as u64);
    }
    fn finish(&self) -> u64 {
        // The map takes its tag from the upper bits.
        self.0.wrapping_mul(0x9e37_79b9_7f4a_7c15)
    }
}
/// The name of bytes that a submission read from memory. It is good for the
/// next one too while the address means the same memory and nothing wrote there.
struct KeptName {
    name: u64,
    ranges: Box<[BackingRange]>,
    watch: emulator_memory::Watch,
}
thread_local! {
    static KEPT_NAMES: std::cell::RefCell<std::collections::HashMap<(u64, usize), KeptName>> =
        Default::default();
}
impl LevelReads {
    const KEPT: usize = 1 << 16;
    /// Whether `stamp` names what a read would return now. Sets it otherwise.
    fn same(
        &mut self,
        range: (u64, usize),
        pin: &GpuMemoryRange,
        copies: &CopyList,
        stamp: &crate::fragment_texture::Stamp,
    ) -> bool {
        #[cfg(test)]
        if crate::accel::tests::MODE.get() == crate::accel::tests::Mode::Eager {
            return false; // What the shorter way is compared with.
        }
        let name = match self.0.get_mut(&range) {
            Some(known) => {
                if known.reached(pin, copies) {
                    known.name = Self::name(range, pin, copies);
                }
                known.seen = copies.len();
                known.name
            }
            None => {
                let name = Self::name(range, pin, copies);
                let read = LevelRead {
                    name,
                    seen: copies.len(),
                    around: around_all(pin.backing_ranges()),
                };
                self.0.insert(range, read);
                name
            }
        };
        stamp.replace(name) == name
    }
    fn name(range: (u64, usize), pin: &GpuMemoryRange, copies: &CopyList) -> u64 {
        // Never reused.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let new = || NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if copies.written_since(pin, 0) {
            // Not what memory has, and the submission may still be dropped.
            return new();
        }
        KEPT_NAMES.with_borrow_mut(|all| {
            let kept = all.get(&range).filter(|k| {
                pin.backing_ranges().eq(k.ranges.iter().copied()) && !k.watch.changed()
            });
            if let Some(kept) = kept {
                crate::layered::note("level-kept");
                return kept.name;
            }
            if all.len() >= Self::KEPT {
                all.clear();
            }
            let kept = KeptName {
                name: new(),
                ranges: pin.backing_ranges().collect(),
                watch: emulator_memory::Watch::new(pin.views().map(|v| v.0)),
            };
            let name = kept.name;
            all.insert(range, kept);
            name
        })
    }
}
#[test]
fn draws_of_a_submission_share_pins() {
    let mut cpu = emulator_memory::AddressSpace::default();
    let rw = emulator_memory::Permissions::READ_WRITE;
    cpu.map(0x1000, vec![3; 0x2000], rw).unwrap();
    let mut space = GpuAddressSpace::new(1 << 24).unwrap();
    let view = cpu.pin(0x1000, 0x2000, rw).unwrap();
    space.map(GpuVa(0x10000), view).unwrap();
    let mut pins = SharedPins::default();
    let all: Vec<_> = [(0x10000, 64), (0x10000, 64), (0x10000, 128)]
        .map(|range| pins.pin(&space, range, true).unwrap())
        .into();
    assert!(Rc::ptr_eq(&all[0], &all[1]) && !Rc::ptr_eq(&all[0], &all[2]));
    assert_eq!(all[2].len(), 128);
    assert_eq!(pins.unseen(all.clone().into_iter()).count(), 2);
    assert_eq!(pins.unseen(all.into_iter()).count(), 0);
    // Others are not remembered, and what fails fails again.
    let [a, b] = [(); 2].map(|()| pins.pin(&space, (0x10040, 64), false).unwrap());
    assert!(!Rc::ptr_eq(&a, &b));
    for _ in 0..2 {
        assert!(pins.pin(&space, (0x12000, 64), true).is_err());
    }
}
#[test]
fn a_level_keeps_its_name_until_its_memory_changes() {
    use emulator_memory::{AddressSpace, Permissions};
    let mut cpu = AddressSpace::default();
    cpu.map(0x1_0000, vec![1; 0x4000], Permissions::READ_WRITE)
        .unwrap();
    let mut space = GpuAddressSpace::new(1 << 24).unwrap();
    let view = cpu.pin(0x1_0000, 0x2000, Permissions::READ_WRITE).unwrap();
    let first = space.map(GpuVa(0x10000), view).unwrap();
    let range = (0x10000, 0x1000);
    let stamp = crate::fragment_texture::Stamp::default();
    let same = |space: &GpuAddressSpace, copies: &CopyList| {
        let pin = space.pin(GpuVa(range.0), range.1, Access::Read).unwrap();
        // Each call stands for the first read of another submission.
        LevelReads::default().same(range, &pin, copies, &stamp)
    };
    let none = CopyList::default();
    assert!(!same(&space, &none) && same(&space, &none));
    // A neighbour does not matter, a write does, but only once.
    cpu.write_u8(0x1_1000, 2).unwrap();
    assert!(same(&space, &none));
    cpu.write_u8(0x1_0fff, 2).unwrap();
    assert!(!same(&space, &none) && same(&space, &none));
    // A prepared write may never happen, so its name is not kept.
    let mut copies = CopyList::default();
    copies.push(Copy {
        depth: false,
        pieces: Box::default(),
        source: CopyInput::Prepared,
        target: space.pin(GpuVa(0x10100), 4, Access::Write).unwrap(),
        buffer: Body::Ready(vec![7; 4]),
    });
    assert!(!same(&space, &copies) && !same(&space, &copies));
    assert!(!same(&space, &none) && same(&space, &none));
    // The same address, but other memory.
    space.unmap(first).unwrap();
    let other = cpu.pin(0x1_2000, 0x2000, Permissions::READ_WRITE).unwrap();
    space.map(GpuVa(0x10000), other).unwrap();
    assert!(!same(&space, &none) && same(&space, &none));
}
/// Resolve an ordered read without publishing any prepared writes. Backing IDs
/// and offsets, rather than virtual addresses, preserve aliases and split views.
/// Applying each target span in its write order also matches repeated backing
/// spans within a single target pin. No extra copy of the pending effects is made.
fn read_projected(
    source: &GpuMemoryRange,
    output: &mut [u8],
    copies: &CopyList,
) -> Result<(), ExecutionError> {
    read_before(source, output, copies, copies.len())
}
/// [`read_projected`], but only the first `limit` prepared writes are visible.
fn read_before(
    source: &GpuMemoryRange,
    output: &mut [u8],
    copies: &CopyList,
    limit: usize,
) -> Result<(), ExecutionError> {
    source.read(output).map_err(ExecutionError::Memory)?;
    copies.overlay(source, output, limit);
    Ok(())
}
/// A draw whose results are in an image of the device.
struct Accelerated {
    constants: Vec<GpuMemoryRange>,
    /// Samples that are not in the device's count.
    passed: u64,
    /// Bytes of the drawn regions.
    bytes: usize,
    outputs: Vec<Output>,
    /// The reference path ran besides, which must have no consequences.
    surveyed: bool,
}
/// What a draw did to one of its images.
struct Output {
    image: u64,
    depth: bool,
    /// Everything of the image that memory does not have yet.
    rows: Rc<DeviceRows>,
    writes: Vec<(GpuMemoryRange, Range<usize>)>,
}
/// An image that a draw is bound to.
struct Attachment<'a> {
    surface: &'a crate::ColorClear,
    write: bool,
    region: [u32; 4],
    exact: std::cell::OnceCell<(Extent, Vec<GpuMemoryRange>)>,
}
impl Attachment<'_> {
    /// Memory of the region if the draw writes it, which takes long to find
    /// and few draws need.
    fn exact(
        &self,
        space: &GpuAddressSpace,
    ) -> Result<&(Extent, Vec<GpuMemoryRange>), &'static str> {
        if self.exact.get().is_none() {
            let extent = Extent::new(self.surface, self.region)?;
            let pins = match self.write {
                true => pin_runs(space, self.surface, &extent, Access::Write)?,
                false => vec![],
            };
            let _ = self.exact.set((extent, pins));
        }
        self.exact.get().ok_or("runs")
    }
    /// Whether the draw writes to the memory of an image.
    fn reaches(
        &self,
        space: &GpuAddressSpace,
        image: &resident::Resident,
    ) -> Result<bool, &'static str> {
        let (_, pins) = self.exact(space)?;
        let mut written = pins.iter().flat_map(GpuMemoryRange::backing_ranges);
        Ok(written.any(|w| image.touches(w)))
    }
}
fn place_of(
    space: &GpuAddressSpace,
    surface: &crate::ColorClear,
    extent: &Extent,
) -> Result<Place, &'static str> {
    let pins = pin_runs(space, surface, extent, Access::Read)?;
    let start = surface.address.0.checked_add(extent.base as u64);
    Ok(Place {
        ranges: pins
            .iter()
            .flat_map(GpuMemoryRange::backing_ranges)
            .collect(),
        span: start.and_then(|at| space.pin(GpuVa(at), extent.span, Access::Read).ok()),
    })
}
fn pin_runs(
    space: &GpuAddressSpace,
    surface: &crate::ColorClear,
    extent: &Extent,
    access: Access,
) -> Result<Vec<GpuMemoryRange>, &'static str> {
    let pin = |&(offset, length): &(u64, usize)| {
        let address = surface.address.0.checked_add(offset).ok_or("address")?;
        space
            .pin(GpuVa(address), length, access)
            .map_err(|_| "target-map")
    };
    extent.runs.iter().map(pin).collect()
}
/// Stored bytes of a region from its first run on, after all prepared writes.
fn read_region(
    space: &GpuAddressSpace,
    copies: &CopyList,
    surface: &crate::ColorClear,
    region: [u32; 4],
) -> Result<(Extent, Vec<u8>), &'static str> {
    let extent = Extent::new(surface, region)?;
    let mut stored = vec![0; extent.span];
    let pins = pin_runs(space, surface, &extent, Access::Read)?;
    for (pin, &(offset, length)) in pins.iter().zip(&extent.runs) {
        let at = offset as usize - extent.base;
        read_projected(pin, &mut stored[at..at + length], copies).map_err(|_| "target-read")?;
    }
    Ok((extent, stored))
}
/// Let the device produce a collected draw. Nothing that memory will hold
/// changes on an error.
fn accelerate(
    reference: &dyn Fn() -> Result<crate::layered::Raster, &'static str>,
    space: &GpuAddressSpace,
    copies: &CopyList,
    residents: &mut Residents,
    count: bool,
    zpass: &mut u64,
    extra: &ThreedExtra,
    inputs: &std::cell::RefCell<Vec<(Rc<GpuMemoryRange>, crate::fragment_texture::Snapshot)>>,
    vertex_reads: &std::cell::RefCell<Vec<BackingRange>>,
    pending: &crate::accel::Pending,
) -> Result<Accelerated, &'static str> {
    let _timer = crate::layered::phase("accelerate");
    let region = pending.region();
    let attachment = |surface, write, region| Attachment {
        surface,
        write,
        region,
        exact: std::cell::OnceCell::new(),
    };
    let attachments: Vec<_> = pending
        .attachments()
        .map(|(surface, write)| attachment(surface, write, region))
        .collect();
    struct StorageLayer<'a> {
        group: usize,
        layer: usize,
        format: crate::accel::HostFormat,
        surface: &'a crate::ColorClear,
        target: Attachment<'a>,
    }
    let mut storage_layers = Vec::new();
    for (gi, g) in pending.storage.iter().enumerate() {
        for (li, surface) in g.layers.iter().enumerate() {
            storage_layers.push(StorageLayer {
                group: gi,
                layer: li,
                format: g.format,
                surface,
                target: attachment(surface, true, surface.rect),
            });
        }
    }
    if !count && !attachments.iter().any(|a| a.write) && storage_layers.is_empty() {
        // Such a draw only counts samples, which nobody asked for.
        return Ok(Accelerated {
            constants: vec![],
            passed: 0,
            bytes: 0,
            outputs: vec![],
            surveyed: false,
        });
    }
    // The images in use become the newest, so the targets replace none.
    for image in pending.images() {
        residents.of_image(image.id).ok_or("resident-gone")?;
    }
    let mut find = |surface: &crate::ColorClear, format| {
        residents.target(*surface, format, copies.len(), |extent| {
            place_of(space, surface, extent)
        })
    };
    let mut places = vec![];
    for a in &attachments {
        let format = crate::accel::HostFormat::target(a.surface.format).ok_or("target-format")?;
        places.push(find(a.surface, format)?);
    }
    let mut storage_places = vec![];
    for s in &storage_layers {
        storage_places.push(find(s.surface, s.format)?);
    }
    let targets: Vec<(usize, &Attachment)> = places
        .iter()
        .copied()
        .zip(&attachments)
        .chain(
            storage_places
                .iter()
                .copied()
                .zip(storage_layers.iter().map(|s| &s.target)),
        )
        .collect();
    // Then a write to one image never makes another one stale.
    for (i, &(at, _)) in targets.iter().enumerate() {
        for (j, &(other, target)) in targets.iter().enumerate() {
            if i != j
                && target.write
                && residents.get(at).meets(residents.get(other))
                && target.reaches(space, residents.get(at))?
            {
                return Err("target-alias");
            }
        }
    }
    // The whole region is written, which must not reach any input. The
    // reference path knows which texels were really read.
    let feeds_back = |input: &[BackingRange]| {
        for &(at, target) in targets.iter().filter(|(_, t)| t.write) {
            // Most inputs are nowhere near the surface.
            if input.iter().any(|&r| residents.get(at).touches(r)) {
                let (_, pins) = target.exact(space)?;
                let written = pins.iter().flat_map(GpuMemoryRange::backing_ranges);
                if sets_overlap(input.iter().copied(), written) {
                    return Ok(true);
                }
            }
        }
        Ok::<_, &'static str>(false)
    };
    let mut own = false;
    for (pin, usage) in inputs.borrow().iter() {
        if feeds_back(&pin.backing_ranges().collect::<Vec<_>>())? {
            // The bytes were read before this draw.
            if pending.is_one_pixel()
                && matches!(usage, crate::fragment_texture::Snapshot::Level(..))
            {
                own = true;
                continue;
            }
            pending.describe_textures();
            return Err("feedback");
        }
    }
    // Not borrowed any longer than this: the reference path adds to it.
    let read = Covered::new(vertex_reads.borrow().iter().copied()).0;
    if feeds_back(&read)? {
        return Err("feedback-vertices");
    }
    let mut constants = vec![];
    let banks = pending.banks(|stage, bank| {
        let &(address, size) = extra.bindings.get(&(stage, bank)).ok_or("bank-unbound")?;
        let mut size = (size as usize).min(65536);
        // A game may bind more than there is. The reference path only reads
        // what the program asks for, and refuses what is not mapped.
        if crate::layered::trial() {
            let mapped = space.readable(GpuVa(address), size);
            if mapped < size {
                crate::layered::note("bank-partly-mapped");
                size = mapped;
            }
            if size == 0 {
                return Ok(vec![0; 65536]);
            }
        }
        let pin = space.pin(GpuVa(address), size, Access::Read);
        let pin = pin.map_err(|_| "bank-map")?;
        if constant_feedback(&pin, copies) || feeds_back(&pin.backing_ranges().collect::<Vec<_>>())?
        {
            return Err("bank-pending-write");
        }
        let mut bytes = vec![0; size];
        read_projected(&pin, &mut bytes, copies).map_err(|_| "bank-read")?;
        // What lies beyond the end reads as zero.
        bytes.resize(65536, 0);
        constants.push(pin);
        Ok(bytes)
    })?;
    let load = |surface: &crate::ColorClear, region: [u32; 4]| {
        let _timer = crate::layered::phase("accel-load");
        let (extent, stored) = read_region(space, copies, surface, region)?;
        let mut rows = vec![0; resident::row_bytes(surface, region)];
        crate::accel::untile(surface, region, extent.base, &stored, &mut rows);
        crate::layered::add("accel-load-kib".into(), rows.len() >> 10);
        Ok(rows)
    };
    let load_target = |surface: &crate::ColorClear, region: [u32; 4]| {
        let rows = load(surface, region)?;
        // A device keeps no other depths.
        let depth = |b: &[u8]| f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        if surface.format == crate::depth::ZF32
            && !rows.chunks_exact(4).all(|b| (0.0..=1.).contains(&depth(b)))
        {
            return Err("depth-range");
        }
        Ok(rows)
    };
    for image in pending.images() {
        let at = residents.of_image(image.id).ok_or("resident-gone")?;
        for &(other, target) in targets.iter().filter(|(_, t)| t.write) {
            let r = residents.get(at);
            // The device reads a copy from before the draw.
            if at == other && pending.is_one_pixel() && !image.format.is_depth() {
                own = true;
                continue;
            }
            if r.meets(residents.get(other)) && target.reaches(space, r)? {
                pending.describe_textures();
                return Err("feedback-image");
            }
        }
        crate::layered::note("device-sampled");
        let whole = residents.get(at).whole();
        residents.complete(at, whole, load)?;
    }
    if own {
        crate::layered::note("device-own-texel");
    }
    let replaces = !own && pending.replaces(region);
    for &at in &places {
        let valid = residents.get(at).valid;
        if !replaces || valid.is_some_and(|v| !resident::contains(region, v)) {
            residents.complete(at, region, load_target)?;
        }
        // Stores replace or keep a texel by blending, which multiplies the
        // old one by zero. That is only certain for finite numbers.
        if pending.program.store_blend().is_some() && !residents.get(at).finite {
            return Err("store-over-nonfinite");
        }
    }
    for (s, &at) in storage_layers.iter().zip(&storage_places) {
        residents.complete(at, s.surface.rect, load_target)?;
    }
    let mut before = vec![];
    let mut before_storage = vec![];
    let checked = pending.check_due();
    if checked && count {
        *zpass = zpass.wrapping_add(crate::accel::take_passed());
    }
    if checked {
        // Fetch what the images are about to lose.
        for &at in places.iter().chain(&storage_places) {
            if let Some(p) = &residents.get(at).pending {
                p.rows.fetch();
            }
        }
        for a in &attachments {
            before.push(match a.write {
                true => read_region(space, copies, a.surface, region)?.1,
                false => vec![],
            });
        }
        for s in &storage_layers {
            before_storage.push(read_region(space, copies, s.surface, s.surface.rect)?.1);
        }
    }
    let mut surveyed = !checked
        && !own
        && storage_layers.is_empty()
        && !pending.surfaces.is_empty()
        && pending.surveyed(&residents.get(places[0]).image, region);
    if surveyed {
        for &at in &places {
            if let Some(p) = &residents.get(at).pending {
                p.rows.fetch();
            }
        }
        for a in attachments.iter().take(pending.surfaces.len()) {
            match read_region(space, copies, a.surface, region) {
                Ok((_, bytes)) => before.push(bytes),
                Err(_) => surveyed = false,
            }
        }
    }
    for (i, &(at, target)) in targets.iter().enumerate() {
        if target.write {
            // Stores may leave texels out.
            let replaced = (i < places.len() && replaces).then_some(region);
            residents.own(at, replaced)?;
        }
    }
    let images: Vec<_> = places
        .iter()
        .map(|&at| residents.get(at).image.clone())
        .collect();
    let mut storage_groups: Vec<Vec<Rc<resident::HostImage>>> =
        pending.storage.iter().map(|_| Vec::new()).collect();
    for (s, &at) in storage_layers.iter().zip(&storage_places) {
        storage_groups[s.group].push(residents.get(at).image.clone());
    }
    // Everything that can fail comes before the draw changes the images.
    let mut bytes = 0;
    let mut outputs = vec![];
    for &(at, target) in targets.iter().filter(|(_, t)| t.write) {
        let (surface, region) = (target.surface, target.region);
        bytes += resident::row_bytes(surface, region);
        // An unfetched result is replaced together with its writes, unless
        // those already cover the draw: then they stand for the new result.
        let old = residents.get(at).unfetched();
        if old.is_some_and(|(old, own)| own && resident::contains(old, region)) {
            crate::layered::note("device-extended");
            continue;
        }
        let old = old.map(|old| old.0);
        let mut dirty = region;
        if let Some(old) = old.filter(|old| resident::contains(*old, region)) {
            // Of the last submission, and still nothing but device memory.
            dirty = old;
        } else if let Some(old) = old.filter(|old| !resident::contains(region, *old)) {
            // A target that grows will grow again. The rest of it is only
            // written back as it is.
            let whole = residents.get(at).whole();
            dirty = match residents.complete(at, whole, load_target) {
                Ok(()) => whole,
                Err(_) if resident::lost() => return Err("device-lost"),
                Err(_) => resident::around(old, region),
            };
        }
        let other = if dirty == region {
            None
        } else {
            let extent = Extent::new(surface, dirty)?;
            let pins = pin_runs(space, surface, &extent, Access::Write)?;
            Some((extent, pins))
        };
        let (extent, pins) = match &other {
            None => target.exact(space)?,
            Some(other) => other,
        };
        let writes = pins.iter().cloned().zip(&extent.runs);
        let writes = writes.map(|(pin, &(offset, length))| {
            let at = offset as usize - extent.base;
            (pin, at..at + length)
        });
        let resident = residents.get(at);
        outputs.push(Output {
            image: resident.image.id,
            depth: crate::accel::HostFormat::is_depth(resident.image.format),
            writes: writes.collect(),
            rows: Rc::new(DeviceRows::new(resident, dirty, extent)),
        });
    }
    let whole = places
        .first()
        .is_some_and(|&at| replaces && region == residents.get(at).whole());
    let timer = crate::layered::phase("accel-device");
    let (colors, depth) = images.split_at(pending.surfaces.len());
    let depth = depth.first().map(|i| &**i);
    pending.run(
        colors,
        depth,
        &storage_groups,
        region,
        &banks,
        !whole,
        count,
    )?;
    drop(timer);
    for &at in &places {
        let resident = residents.get_mut(at);
        resident.valid = Some(
            resident
                .valid
                .map_or(region, |v| resident::around(v, region)),
        );
    }
    for (s, &at) in storage_layers.iter().zip(&storage_places) {
        let resident = residents.get_mut(at);
        resident.valid = Some(s.surface.rect);
    }
    let part = match surveyed {
        true => crate::survey::part(region),
        false => None,
    };
    surveyed = part.is_some();
    if let Some(part) = part {
        // The reference adds what it reads to the inputs and the statistics.
        let kept = (inputs.borrow().len(), vertex_reads.borrow().clone());
        let notes = crate::layered::Undo::start();
        crate::survey::compare(part, || {
            let result = reference()?;
            let parts = attachments.iter().zip(&before);
            let parts = parts.map(|(a, b)| Ok((a.exact(space)?.0.base, &b[..])));
            let parts = parts.collect::<Result<Vec<_>, &'static str>>()?;
            let mut lines = vec![format!("passed={}", result.passed)];
            for (index, a) in attachments.iter().take(before.len()).enumerate() {
                let mut rows = vec![0; resident::row_bytes(a.surface, part)];
                crate::accel::read(&residents.get(places[index]).image, part, &mut rows)?;
                let found = pending.compare(index, part, &parts, &result, &rows)?;
                lines.push(format!("out{index} {found}"));
            }
            Ok(lines.join("; "))
        });
        notes.undo();
        inputs.borrow_mut().truncate(kept.0);
        *vertex_reads.borrow_mut() = kept.1;
    }
    let mut passed = 0;
    if checked {
        let _timer = crate::layered::phase("accel-check");
        passed = crate::accel::take_passed();
        let compare = || {
            let result = reference()?;
            if count && result.passed as u64 != passed {
                crate::layered::note("accel-check-count-differs");
            }
            let mut good = true;
            let written = attachments.iter().zip(&places).zip(&before);
            let parts = attachments.iter().zip(&before);
            let parts = parts.map(|(a, b)| Ok((a.exact(space)?.0.base, &b[..])));
            let parts = parts.collect::<Result<Vec<_>, &'static str>>()?;
            for (index, ((a, &at), before)) in
                written.enumerate().filter(|(_, ((a, _), _))| a.write)
            {
                let mut rows = vec![0; resident::row_bytes(a.surface, region)];
                let resident = residents.get(at);
                resident.read(region, &mut rows)?;
                let base = a.exact(space)?.0.base;
                // The region is dirty as it is after a fetch.
                good &= match resident.image.format.is_depth() {
                    true => pending.check_depth(region, base, before, &result, &rows)?,
                    false => pending.check(index, region, &parts, &result, &rows)?,
                };
            }
            for ((s, &at), before) in storage_layers
                .iter()
                .zip(&storage_places)
                .zip(&before_storage)
            {
                let mut rows = vec![0; resident::row_bytes(s.surface, s.surface.rect)];
                let resident = residents.get(at);
                resident.read(s.surface.rect, &mut rows)?;
                good &= pending.check_storage(
                    s.group,
                    s.layer,
                    s.target.exact(space)?.0.base,
                    before,
                    &result,
                    &rows,
                )?;
            }
            Ok(good)
        };
        let good = compare();
        if good != Ok(true) {
            // Their contents are no longer those of memory.
            for image in images
                .iter()
                .chain(storage_groups.iter().flat_map(|g| g.iter()))
            {
                if let Some(at) = residents.of_image(image.id) {
                    residents.forget(at);
                }
            }
            return Err(good.err().unwrap_or("check-failed"));
        }
    }
    Ok(Accelerated {
        constants,
        passed,
        bytes,
        outputs,
        surveyed,
    })
}
fn overlay<'a>(source: &GpuMemoryRange, output: &mut [u8], copies: impl Iterator<Item = &'a Copy>) {
    for copy in copies.filter(|c| !c.buffer.superseded()) {
        let mut written = 0;
        for target in copy.written() {
            let mut read = 0;
            for input in source.backing_ranges() {
                if overlaps(target, input) {
                    let start = target.offset.max(input.offset);
                    let end = (target.offset + target.length).min(input.offset + input.length);
                    let to = read + start - input.offset;
                    let from = written + start - target.offset;
                    output[to..to + end - start]
                        .copy_from_slice(&copy.buffer[from..from + end - start]);
                }
                read += input.length;
            }
            written += target.length;
        }
    }
}
/// Bounds the bytes that layered draws read in one transaction. Each draw
/// drops them before the next, so they do not count as held memory. A frame
/// with thousands of draws reads the same large images again and again.
fn charge_reads(
    total: &mut usize,
    n: usize,
    limits: ExecutionLimits,
) -> Result<(), ExecutionError> {
    const READS_PER_HELD_BYTE: usize = 64;
    let next = total.saturating_add(n);
    if next > limits.bytes.saturating_mul(READS_PER_HELD_BYTE) {
        return Err(capacity("layered-read-bytes"));
    }
    *total = next;
    Ok(())
}
#[test]
fn reads_are_bounded_apart_from_held_bytes() {
    let limits = ExecutionLimits {
        bytes: 100,
        launches: 1,
    };
    let mut total = 0;
    charge_reads(&mut total, 6300, limits).unwrap();
    charge_reads(&mut total, 100, limits).unwrap();
    assert!(charge_reads(&mut total, 1, limits).is_err());
    assert!(charge_reads(&mut total, usize::MAX, limits).is_err());
    assert_eq!(total, 6400);
}
impl PreparedBatch {
    /// Memory that the batch needs until it is published. A device keeps one
    /// result for each image, however many draws went into it.
    fn held_bytes(&self) -> usize {
        self.stats.copied_bytes + self.stats.cleared_bytes + self.stats.drawn_bytes
            - self.device_drawn
            + self.device_held
            + self.snapshot_bytes
    }
    /// Fetch every result that is still on the device, to compare with.
    #[cfg(test)]
    fn settle(&mut self) {
        let _timer = crate::layered::phase("device-settle");
        self.collect_passed();
        self.copies.iter().for_each(|c| c.buffer.fetch());
        self.residents.clear();
    }
    /// Add what the draws on the device have counted.
    fn collect_passed(&mut self) {
        let passed = crate::accel::take_passed();
        self.state.zpass = self.state.zpass.wrapping_add(passed);
    }
    /// Publish the results of a draw without fetching them.
    fn add_device(
        &mut self,
        vertex_inputs: Vec<GpuMemoryRange>,
        done: Accelerated,
        limits: ExecutionLimits,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let launches =
            self.stats.copy_launches + self.stats.clear_launches + self.stats.draw_launches;
        if launches >= limits.launches {
            return Err(capacity("layered-launches"));
        }
        let read = vertex_inputs.iter().chain(&done.constants);
        charge_reads(
            &mut self.read_bytes,
            read.map(GpuMemoryRange::len).sum(),
            limits,
        )?;
        *spans += vertex_inputs
            .iter()
            .chain(&done.constants)
            .chain(done.outputs.iter().flat_map(|o| &o.writes).map(|w| &w.0))
            .map(|p| p.backing_ranges().count())
            .sum::<usize>();
        if *spans > preparation_span_limit() {
            return Err(capacity("layered-write-spans"));
        }
        let writes = done.outputs.iter().map(|o| o.writes.len());
        let end = self.copies.len() + writes.sum::<usize>();
        for output in done.outputs {
            let at = self.residents.of_image(output.image);
            let at = at.ok_or(ExecutionError::UnsupportedDrawState)?;
            let resident = self.residents.get_mut(at);
            if let Some(old) = resident.pending.take().filter(|p| !p.rows.fetched()) {
                crate::layered::note("device-superseded");
                // Nothing read them, and everything they covered is written again.
                for copy in &mut self.copies.items[old.items] {
                    self.device_held -= copy.buffer.len();
                    copy.buffer = Body::Superseded;
                }
            }
            self.device_held += output.writes.iter().map(|w| w.1.len()).sum::<usize>();
            let first = self.copies.len();
            for (target, at) in output.writes {
                self.copies.push(Copy {
                    depth: output.depth,
                    source: CopyInput::Prepared,
                    target,
                    pieces: Box::default(),
                    buffer: Body::Device {
                        rows: output.rows.clone(),
                        at,
                    },
                });
            }
            let covered =
                |old: &mut Rc<DeviceRows>| resident::contains(output.rows.region, old.region);
            drop(resident.owed.take_if(covered));
            resident.pending = Some(resident::Pending {
                rows: output.rows,
                items: first..self.copies.len(),
            });
            // None of the writes reaches another of the images.
            resident.seen = end;
        }
        self.state.zpass = self.state.zpass.wrapping_add(done.passed);
        self.draw_inputs.extend(vertex_inputs);
        self.constant_inputs.extend(done.constants);
        self.stats.draw_launches += 1;
        self.stats.drawn_bytes += done.bytes;
        self.device_drawn += done.bytes;
        // An error drops the whole batch, so it may come after the changes.
        if self.held_bytes() > limits.bytes {
            return Err(capacity("layered-bytes"));
        }
        #[cfg(test)]
        if crate::accel::tests::MODE.get() == crate::accel::tests::Mode::Eager {
            self.settle();
        }
        Ok(())
    }
    /// Adds the runs of a group as one write.
    fn add_group(
        &mut self,
        space: &GpuAddressSpace,
        group: Group,
        rule: &DepthRule,
        first: usize,
        passed: &mut u64,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let extent = group.extent();
        let mut pin = |access, reason| {
            let pin = space
                .pin(GpuVa(group.address), extent, access)
                .map_err(ExecutionError::Memory)?;
            *spans += pin.backing_ranges().count();
            if *spans > preparation_span_limit() {
                return Err(capacity(reason));
            }
            Ok(pin)
        };
        let target = pin(Access::Write, "layered-write-spans");
        // Pages are larger than blocks, so this is only for memory that is
        // mapped in smaller parts, or not all of it.
        let split = !matches!(&target, Ok(pin) if pin.backing_ranges().count() == 1);
        if split && group.pieces.len() > 1 {
            for part in group.split() {
                self.add_group(space, part, rule, first, passed, spans)?;
            }
            return Ok(());
        }
        let target = target?;
        let pieces: Box<[_]> = match &group.pieces[..] {
            [_] => Box::default(),
            pieces => pieces.iter().map(|&(a, n)| (a as u16, n as u16)).collect(),
        };
        let mut buffer = group.bytes;
        let written = group.pieces.iter().map(|p| p.1).sum::<usize>();
        // What the pieces had before, as seen after the first `limit` writes.
        let copies = &self.copies;
        let before = |source: &GpuMemoryRange, limit| {
            let mut all = vec![0; source.len()];
            read_before(source, &mut all, copies, limit)?;
            if pieces.is_empty() {
                return Ok::<_, ExecutionError>(all);
            }
            let mut packed = Vec::with_capacity(written);
            for &(at, length) in &group.pieces {
                packed.extend_from_slice(&all[at..at + length]);
            }
            Ok(packed)
        };
        match group.effect {
            Effect::Store | Effect::Depth => {}
            Effect::Blend(plan) => {
                let source = pin(Access::Read, "blend-inputs")?;
                let mut packed = before(&source, copies.len())?;
                let stride = plan.pixel_bytes();
                for (dst, src) in packed.chunks_exact_mut(stride).zip(buffer.chunks_exact(16)) {
                    let values = std::array::from_fn(|i| {
                        u32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap())
                    });
                    let value = plan.apply_bytes(values, dst).ok_or_else(|| {
                        crate::layered::note("blend-nonfinite");
                        ExecutionError::UnsupportedDrawState
                    })?;
                    dst.copy_from_slice(&value[..stride]);
                }
                buffer = packed;
                self.texture_inputs.push(source.into());
            }
            Effect::Max => {
                let source = pin(Access::Read, "surface-max-inputs")?;
                let previous = before(&source, first)?;
                for (dst, src) in buffer.chunks_exact_mut(4).zip(previous.chunks_exact(4)) {
                    let value = u32::from_le_bytes((*dst).try_into().unwrap())
                        .max(u32::from_le_bytes(src.try_into().unwrap()));
                    dst.copy_from_slice(&value.to_le_bytes());
                }
                self.texture_inputs.push(source.into());
            }
        }
        let whole_draw = group.effect == Effect::Depth;
        if rule.reads && !whole_draw {
            let source = pin(Access::Read, "depth-stencil-inputs")?;
            let saved = before(&source, copies.len())?;
            for (new, old) in buffer.chunks_exact_mut(4).zip(saved.chunks_exact(4)) {
                let value = f32::from_le_bytes(new.try_into().unwrap());
                let prior = u32::from_le_bytes(old.try_into().unwrap());
                let stored = crate::depth::store(rule.compare, rule.packed_shift, value, prior);
                let Some(word) = stored else {
                    *passed = passed
                        .checked_sub(1)
                        .ok_or(ExecutionError::UnsupportedDrawState)?;
                    new.copy_from_slice(old);
                    continue;
                };
                new.copy_from_slice(&word.to_le_bytes());
            }
            // A depth write says itself which bytes are depths. The bytes
            // between its pieces are not known to be any.
            match rule.depth {
                true => self.texture_inputs.push(source.into()),
                false => self.depth_inputs.push(source),
            }
        }
        self.copies.push(Copy {
            depth: rule.depth || whole_draw,
            source: CopyInput::Prepared,
            target,
            pieces,
            buffer: buffer.into(),
        });
        Ok(())
    }
    /// Returns the slot of each write if the draw has several targets.
    fn charge_launch(&self, limits: ExecutionLimits) -> Result<(), ExecutionError> {
        let stats = &self.stats;
        if stats.copy_launches + stats.clear_launches + stats.draw_launches >= limits.launches {
            return Err(capacity("layered-launches"));
        }
        Ok(())
    }
    /// A draw known to cover nothing, which still counts as one.
    fn empty_draw(&mut self, limits: ExecutionLimits) -> Result<(), ExecutionError> {
        self.charge_launch(limits)?;
        if self.state.count_zpass {
            crate::layered::note("counted-draw");
        }
        self.stats.draw_launches += 1;
        Ok(())
    }
    fn add_layered(
        &mut self,
        space: &GpuAddressSpace,
        mut raster: crate::layered::Raster,
        limits: ExecutionLimits,
        spans: &mut usize,
    ) -> Result<Vec<u8>, ExecutionError> {
        let mut passed = raster.passed;
        let reductions = raster.maxima.into_runs().map_err(capacity)?;
        let reduction_bytes = reductions.iter().map(|r| r.1.len()).sum::<usize>();
        let runs = raster.runs.iter().chain(&raster.depth_runs);
        let stored = runs.map(|r| r.1.len()).sum::<usize>();
        let expanded = raster.blended.iter().map(|r| r.1.len()).sum::<usize>();
        let expanded_dst = raster
            .blended
            .iter()
            .map(|(_, b, p)| b.len() / 16 * p.pixel_bytes())
            .sum::<usize>();
        let bytes = reduction_bytes + stored + expanded_dst;
        let reads_depth = raster.packed_shift.is_some()
            || (raster.depth && raster.compare != crate::depth::ALWAYS);
        let snapshots = expanded
            + reduction_bytes
            + raster.pins.iter().map(GpuMemoryRange::len).sum::<usize>()
            + if reads_depth { bytes } else { 0 };
        self.charge_launch(limits)?;
        charge_reads(&mut self.read_bytes, snapshots, limits)?;
        let held = self.held_bytes();
        if bytes > limits.bytes.saturating_sub(held) {
            crate::layered::note_text(format!(
                "layered-held-mib-{}-read-mib-{}",
                held >> 20,
                self.read_bytes >> 20
            ));
            return Err(capacity("layered-bytes"));
        }
        *spans += raster
            .pins
            .iter()
            .map(|p| p.backing_ranges().count())
            .sum::<usize>();
        if *spans > preparation_span_limit() {
            return Err(capacity("layered-input-spans"));
        }
        if reads_depth || reduction_bytes != 0 || expanded != 0 {
            self.snapshot_inputs()?;
        }
        let first = self.copies.len();
        let raster_depth = DepthRule {
            depth: raster.depth,
            reads: reads_depth,
            compare: raster.compare,
            packed_shift: raster.packed_shift,
        };
        if reduction_bytes != 0 {
            crate::layered::note("max-reduction");
        }
        let owners = std::mem::take(&mut raster.owners).concat();
        let plain = raster.runs.into_iter().map(|r| (r, Effect::Store));
        let blended = raster.blended.into_iter();
        let blended = blended.map(|(at, bytes, plan)| ((at, bytes), Effect::Blend(plan)));
        let maxima = reductions.into_iter().map(|r| (r, Effect::Max));
        let depths = raster.depth_runs.into_iter().map(|r| (r, Effect::Depth));
        let runs = plain.chain(blended).chain(maxima).chain(depths);
        let mut slots = vec![];
        let mut group: Option<Group> = None;
        for (index, ((address, bytes), effect)) in runs.enumerate() {
            // Those after the runs with an owner have none.
            let owner = owners.get(index).copied();
            if let Some(open) = &mut group {
                if open.add(address, &bytes, effect, owner) {
                    continue;
                }
            }
            let new = Group::new(address, bytes, effect, owner);
            if let Some(full) = group.replace(new) {
                let (owner, before) = (full.owner, self.copies.len());
                self.add_group(space, full, &raster_depth, first, &mut passed, spans)?;
                slots.extend(owner.into_iter().cycle().take(self.copies.len() - before));
            }
        }
        if let Some(last) = group {
            let (owner, before) = (last.owner, self.copies.len());
            self.add_group(space, last, &raster_depth, first, &mut passed, spans)?;
            slots.extend(owner.into_iter().cycle().take(self.copies.len() - before));
        }
        if self.state.count_zpass {
            self.state.zpass = self.state.zpass.wrapping_add(passed);
        }
        self.draw_inputs.extend(raster.pins);
        self.stats.draw_launches += 1;
        self.stats.drawn_bytes += bytes;
        Ok(slots)
    }
    fn add_draw(
        &mut self,
        space: &GpuAddressSpace,
        mut draw: crate::Draw,
        pins: Vec<GpuMemoryRange>,
        limits: ExecutionLimits,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let mut depth_effect = None;
        let mut depth_capture = 0;
        if let Some(depth) = &mut draw.depth {
            self.snapshot_inputs()?;
            let source = space
                .pin(depth.address, 512, Access::Read)
                .map_err(ExecutionError::Memory)?;
            let mut raw = vec![0; 512];
            read_projected(&source, &mut raw, &self.copies)?;
            for y in 0..draw.surface.height as usize {
                for x in 0..draw.surface.width as usize {
                    let at = crate::depth::offset(x, y);
                    let value = u32::from_le_bytes(raw[at..at + 4].try_into().expect("depth word"));
                    if !f32::from_bits(value).is_finite()
                        || !(0.0..=1.0).contains(&f32::from_bits(value))
                    {
                        return Err(ExecutionError::UnsupportedDrawState);
                    }
                    depth.initial.push(value);
                }
            }
            *spans += source.backing_ranges().count();
            self.depth_inputs.push(source);
            depth_capture = 512 + depth.initial.len() * 4;
            if depth.write {
                let target = space
                    .pin(depth.address, 512, Access::Write)
                    .map_err(ExecutionError::Memory)?;
                *spans += target.backing_ranges().count();
                depth_effect = Some((target, raw));
            }
        }
        let (pixels, depth_values, passed) = draw.raster_depth()?;
        if self.state.count_zpass {
            self.state.zpass = self.state.zpass.wrapping_add(passed);
        }
        let s = draw.surface;
        let bpp = s.pixel_bytes();
        let sector_pixels = 16 / bpp;
        let bytes = pixels.iter().filter(|p| p.is_some()).count() * bpp as usize
            + if depth_effect.is_some() { 512 } else { 0 };
        let snapshots = pins.iter().map(GpuMemoryRange::len).sum::<usize>()
            + draw.texture.as_ref().map_or(0, |t| t.pixels.len())
            + draw.indices.as_ref().map_or(0, |i| i.values.len() * 4)
            + (draw.vertex_spirv.len() + draw.fragment_spirv.len()) * 4
            + depth_capture;
        if self.stats.copy_launches + self.stats.clear_launches + self.stats.draw_launches
            >= limits.launches
            || bytes + snapshots > limits.bytes.saturating_sub(self.held_bytes())
        {
            return Err(capacity("draw-budget"));
        }
        *spans += pins
            .iter()
            .map(|p| p.backing_ranges().count())
            .sum::<usize>();
        if *spans > preparation_span_limit() {
            return Err(capacity("draw-input-spans"));
        }
        for y in 0..s.height {
            let mut x = 0;
            while x < s.width {
                if pixels[(y * s.width + x) as usize].is_none() {
                    x += 1;
                    continue;
                }
                let first = x;
                let end = if s.block_height.is_some() {
                    s.width.min((first / sector_pixels + 1) * sector_pixels)
                } else {
                    s.width
                };
                while x < end && pixels[(y * s.width + x) as usize].is_some() {
                    x += 1;
                }
                let length = ((x - first) * bpp) as usize;
                let address = GpuVa(s.address.0 + s.draw_offset(first, y));
                let target = space
                    .pin(address, length, Access::Write)
                    .map_err(ExecutionError::Memory)?;
                *spans += target.backing_ranges().count();
                if *spans > preparation_span_limit() {
                    return Err(capacity("draw-write-spans"));
                }
                self.copies.push(Copy {
                    depth: false,
                    source: CopyInput::Prepared,
                    target,
                    pieces: Box::default(),
                    buffer: (first..x)
                        .flat_map(|x| {
                            pixels[(y * s.width + x) as usize]
                                .expect("covered pixel")
                                .into_iter()
                                .take(bpp as usize)
                        })
                        .collect(),
                });
            }
        }
        if let Some((target, mut raw)) = depth_effect {
            for y in 0..s.height as usize {
                for x in 0..s.width as usize {
                    let at = crate::depth::offset(x, y);
                    raw[at..at + 4]
                        .copy_from_slice(&depth_values[y * s.width as usize + x].to_le_bytes());
                }
            }
            self.copies.push(Copy {
                depth: true,
                source: CopyInput::Prepared,
                target,
                pieces: Box::default(),
                buffer: raw.into(),
            });
        }
        self.draw_inputs.extend(pins);
        self.snapshot_bytes += snapshots;
        self.graphics_order.push(true);
        self.draws.push(draw);
        self.stats.draw_launches += 1;
        self.stats.drawn_bytes += bytes;
        Ok(())
    }
}

/// Diagnostics after a refused 3D launch: the batch is discarded, but later
/// writes may still bind shader programs. Replay the program-pipeline and code-region
/// registers of the same subchannel and census the bound programs at every
/// later launch. No state or memory is changed.
fn census_rest(
    space: Option<&GpuAddressSpace>,
    mut color: crate::clear::ColorRegisters,
    mut draw: crate::draw::Registers,
    subchannel: u8,
    rest: &[MethodWrite],
) {
    let mut later = std::collections::BTreeMap::new();
    for write in rest {
        if write.subchannel != subchannel {
            continue;
        }
        let offset = write.method_byte_offset();
        if offset == 0 {
            break;
        }
        let field = match offset {
            0x2040 => Some("later-vertex-control"),
            0x2044 => Some("later-vertex-program"),
            0x204c => Some("later-vertex-registers"),
            0x2140 => Some("later-fragment-control"),
            0x1160 => Some("later-attribute"),
            0x1c00 => Some("later-stream"),
            0xa00 => Some("later-viewport"),
            0x1214 | 0x1218 | 0xd78 => Some("later-array-draw"),
            0x17e0 | 0x17e4..=0x17f8 => Some("later-indexed-draw"),
            0x15cc if write.data & 0x10000 != 0 => Some("later-layered"),
            0x19d0 if write.data & 3 != 0 && write.data & 0x3c != 0 => Some("later-combined-clear"),
            0x19d0 if write.data & 3 != 0 && write.data > 3 => Some("later-indexed-depth-clear"),
            0x19d0 if write.data & 2 != 0 => Some("later-stencil-clear"),
            0xf60..=0xf80 => Some("later-tile-cache"),
            0x11fc => Some("later-depth-decompression"),
            0x1464 | 0x1500 => Some("later-zcull-transfer"),
            _ => None,
        };
        if let Some(label) = field {
            *later.entry(label).or_insert(0usize) += 1;
        }
        if DRAW_TRIGGERS.contains(&offset) {
            // Inspect only register state. No memory access through later
            // draw descriptors, no shader dispatch or projected writes.
            let label = match color.draw_format() {
                "rgba8" => "later-rgba8",
                "srgb8" => "later-srgb8",
                "r16f" => "later-r16f",
                "rgba16f" => "later-rgba16f",
                "rgba32f" => "later-rgba32f",
                "rgb10a2" => "later-rgb10a2",
                "rgb11f" => "later-rgb11f",
                "disabled" => "later-color-disabled",
                _ => "later-other-format",
            };
            *later.entry(label).or_default() += 1;
            if label == "later-other-format" {
                *later.entry(color.later_other_format_detail()).or_default() += 1;
            }
            let count = match offset {
                0xd78 | 0x17e0 => write.data,
                _ => (write.data >> 16) & 0xfff,
            };
            let shape = match count {
                3 => "later-three-vertices",
                6 => "later-six-vertices",
                _ => "later-other-count",
            };
            *later.entry(shape).or_default() += 1;
        }
        if offset == 0x19d0 || DRAW_TRIGGERS.contains(&offset) || offset == 0x1618 {
            if let Some(space) = space {
                draw.record_shaders(space);
            }
        } else {
            let _ = draw.write(offset, write.data);
            let _ = color.write(offset, write.data);
        }
    }
    DRAW_PROFILE.with(|p| p.borrow_mut().extend(later));
}

#[cfg(feature = "replay-submit")]
pub(crate) fn isolated_profiles<T>(run: impl FnOnce() -> T) -> T {
    type Profile = std::collections::BTreeMap<&'static str, usize>;
    struct Restore(Profile, Profile);
    impl Drop for Restore {
        fn drop(&mut self) {
            DRAW_PROFILE.set(std::mem::take(&mut self.0));
            CLEAR_PROFILE.set(std::mem::take(&mut self.1));
        }
    }
    let _restore = Restore(DRAW_PROFILE.take(), CLEAR_PROFILE.take());
    run()
}

thread_local! {
    static DRAW_PROFILE: std::cell::RefCell<std::collections::BTreeMap<&'static str,usize>>=std::cell::RefCell::default();
    static CLEAR_PROFILE: std::cell::RefCell<std::collections::BTreeMap<&'static str,usize>>=std::cell::RefCell::default();
}

/// Only aggregate state, without guest addresses, commands or shader bytes.
pub fn last_draw_profile() -> std::collections::BTreeMap<&'static str, usize> {
    DRAW_PROFILE.with(|p| p.borrow().clone())
}

/// Static categories from clear commands at and after a rejected launch.
pub fn last_clear_profile() -> std::collections::BTreeMap<&'static str, usize> {
    CLEAR_PROFILE.with(|p| p.borrow().clone())
}

fn census_clears(
    mut state: crate::clear::ColorRegisters,
    mut depth: crate::depth::Registers,
    subchannel: u8,
    writes: &[MethodWrite],
) {
    let mut result = std::collections::BTreeMap::new();
    for w in writes.iter().filter(|w| w.subchannel == subchannel) {
        match w.method_byte_offset() {
            0 => break, // object rebind ends the recorded state lifetime
            0x19d0 => {
                if w.data & 3 != 0 {
                    let kind = if w.data & !0x1ff != 0 || (w.data & 0x3c == 0 && w.data > 3) {
                        "indexed-depth-clear"
                    } else {
                        depth.classify(&state, w.data & 3)
                    };
                    *result.entry(kind).or_insert(0) += 1;
                }
                if w.data & 3 == 0 || w.data & 0x3c != 0 {
                    *result.entry(state.classify(w.data & !3)).or_insert(0) += 1;
                }
            }
            o => {
                if !depth.write(o, w.data) {
                    let _ = state.write(o, w.data);
                }
            }
        }
    }
    CLEAR_PROFILE.with(|p| *p.borrow_mut() = result);
}

#[cfg(test)]
mod setup_tests {
    use super::*;

    #[test]
    fn probe_limits_are_scoped_and_overlap_matches_pairwise_validation() {
        assert_eq!(
            preparation_span_limit(),
            crate::address_space::MAX_BACKING_SPANS
        );
        crate::experimental_layered(|| {
            assert_eq!(preparation_span_limit(), 1 << 21);
            assert_eq!(ExecutionLimits::channel().bytes, 1024 * 1024 * 1024);
            assert_eq!(ExecutionLimits::channel().launches, 8192);
        });
        assert_eq!(
            preparation_span_limit(),
            crate::address_space::MAX_BACKING_SPANS
        );
        assert_eq!(ExecutionLimits::channel(), ExecutionLimits::default());
        let mut memory = emulator_memory::AddressSpace::with_limit(64);
        let mut spans = vec![];
        for base in [0x1000, 0x2000] {
            memory
                .map(base, vec![0; 32], emulator_memory::Permissions::READ_WRITE)
                .unwrap();
            for (offset, len) in [(16, 8), (0, 8), (8, 9), (0, 16)] {
                spans.extend(
                    memory
                        .pin(base + offset, len, emulator_memory::Permissions::READ)
                        .unwrap()
                        .backing_ranges(),
                );
            }
        }
        for i in 0..=spans.len() {
            for j in i..=spans.len() {
                let a = &spans[..i];
                let b = &spans[j..];
                assert_eq!(
                    sets_overlap(a.iter().copied(), b.iter().copied()),
                    a.iter().any(|x| b.iter().any(|y| overlaps(*x, *y)))
                );
                let covered = Covered::new(a.iter().copied());
                for y in b {
                    let any = a.iter().any(|x| overlaps(*x, *y));
                    assert_eq!(covered.touches(*y), any);
                }
            }
        }
    }

    #[test]
    fn newest_write_wins_exactly_as_when_replaying_every_write() {
        replay_writes(1, [4, 16, 700, 2300], [4, 80, 3000]);
        // Long writes are listed under other blocks than short ones.
        replay_writes(64, [4, 700, 70_000, 150_000], [80, 3000, 100_000]);
    }
    fn replay_writes(scale: u32, writes: [u32; 4], reads: [u32; 3]) {
        use emulator_memory::{AddressSpace, Permissions};
        let mut cpu = AddressSpace::default();
        cpu.map(
            0x1000,
            vec![7; 4096 * scale as usize],
            Permissions::READ_WRITE,
        )
        .unwrap();
        let mut gpu = GpuAddressSpace::new(1 << 24).unwrap();
        // The second half of the first alias is the first half of the next.
        for (at, from) in [(0, 0), (0x800, 0x400), (0x1000, 0x400)] {
            let from = 0x1000 + from * u64::from(scale);
            let size = 2048 * scale as usize;
            let view = cpu.pin(from, size, Permissions::READ_WRITE).unwrap();
            let at = 0x1000 + at * u64::from(scale);
            gpu.map(GpuVa(at), view).unwrap();
        }
        let mut seed = 9u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % n
        };
        let mut copies = CopyList::default();
        let (mut foreign, mut grouped) = (0, 0);
        for i in 0..400u32 {
            let size = writes[next(4) as usize];
            let at = GpuVa(u64::from(0x1000 + next(0x1800 * scale - size)));
            let constant = next(3) != 0;
            let target = gpu.pin(at, size as usize, Access::Write).unwrap();
            let mut pieces = Box::default();
            let mut size = size;
            if size < 1024 && next(2) == 0 && target.backing_ranges().count() == 1 {
                // Only some bytes of it, up to the last one.
                let mut some = vec![];
                let (mut from, all) = (0, size);
                size = 0;
                while from < all {
                    let length = (1 + next(5)).min(all - from);
                    some.push((from as u16, length as u16));
                    size += length;
                    from += length + next(9);
                }
                pieces = some.into();
                grouped += 1;
            }
            copies.push(Copy {
                depth: false,
                source: if constant {
                    CopyInput::ConstantUpload
                } else {
                    CopyInput::Prepared
                },
                target,
                pieces,
                buffer: (0..size).map(|b| (b * 31 + i) as u8).collect(),
            });
            let size = reads[next(3) as usize];
            let at = GpuVa(u64::from(0x1000 + next(0x1800 * scale - size)));
            let source = gpu.pin(at, size as usize, Access::Read).unwrap();
            let limit = next(i + 2) as usize;
            let mut expected = vec![7; size as usize];
            overlay(&source, &mut expected, copies.iter().take(limit));
            let mut found = vec![0; size as usize];
            read_before(&source, &mut found, &copies, limit).unwrap();
            assert_eq!(found, expected, "{i}");
            let touched = copies
                .iter()
                .filter(|c| !matches!(c.source, CopyInput::ConstantUpload))
                .flat_map(Copy::written)
                .any(|t| source.backing_ranges().any(|r| overlaps(r, t)));
            assert_eq!(constant_feedback(&source, &copies), touched);
            foreign += usize::from(!touched);
        }
        assert!(foreign > 0);
        assert!(grouped > 0);
        assert!(!copies.folds.borrow().is_empty());
    }

    /// Reading whole lines finds the same words, refuses the same ones and
    /// keeps no more memory than single reads.
    #[test]
    fn constant_lines_are_like_single_words() {
        use emulator_memory::{AddressSpace, Permissions};
        let mut cpu = AddressSpace::default();
        let old = (0..0x400u32).flat_map(|i| (i * 0x10_4351).to_le_bytes());
        cpu.map(0x1000, old.collect(), Permissions::READ_WRITE)
            .unwrap();
        // Mappings that meet, and one that ends, inside of a line.
        let mut gpu = GpuAddressSpace::new(1 << 24).unwrap();
        for (at, size) in [(0x1000, 0x110), (0x1110, 0x304)] {
            let view = cpu.pin(at, size, Permissions::READ_WRITE).unwrap();
            gpu.map(GpuVa(at), view).unwrap();
        }
        let end = 0x1414;
        let mut seed = 3u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % n
        };
        let mut seen = [0; 3];
        for round in 0..60 {
            let mut copies = CopyList::default();
            for i in 0..round % 7 {
                let size = 4 * (1 + next(6)) as usize;
                let at = 0x1000 + 4 * u64::from(next(0x100));
                copies.push(Copy {
                    depth: false,
                    source: if next(2) == 0 {
                        CopyInput::Prepared
                    } else {
                        CopyInput::ConstantUpload
                    },
                    target: gpu.pin(GpuVa(at), size, Access::Write).unwrap(),
                    pieces: Box::default(),
                    buffer: vec![i as u8 + 1; size].into(),
                });
            }
            let limit = [20, 1024][round % 2];
            let mut words = ConstantWords::new(limit);
            let mut expected = std::collections::BTreeMap::new();
            for _ in 0..200 {
                let at = 0x1000 + 4 * u64::from(next(0x120));
                let found = words.read(&gpu, &copies, at);
                let single = if expected.len() >= limit && !expected.contains_key(&at) {
                    Err("word-limit")
                } else if let Ok(pin) = gpu.pin(GpuVa(at), 4, Access::Read) {
                    if constant_feedback(&pin, &copies) {
                        Err("pending-write")
                    } else {
                        let mut word = [0; 4];
                        read_projected(&pin, &mut word, &copies).unwrap();
                        expected.insert(at, ());
                        Ok(u32::from_le_bytes(word))
                    }
                } else {
                    assert!(at >= end);
                    Err("unmapped")
                };
                assert_eq!(found, single, "{round} {at:x}");
                match single {
                    Ok(_) => seen[0] += 1,
                    Err("pending-write") => seen[1] += 1,
                    Err(_) => seen[2] += 1,
                }
            }
            let bytes = |pins: &[GpuMemoryRange]| {
                let ranges = pins.iter().flat_map(|p| p.backing_ranges());
                let all =
                    ranges.flat_map(|r| (r.offset..r.offset + r.length).map(move |o| (r.id, o)));
                let mut all: Vec<_> = all.collect();
                all.sort_unstable();
                all
            };
            let pins = words.into_pins(&gpu).unwrap();
            let single = expected.keys();
            let single = single.map(|&at| gpu.pin(GpuVa(at), 4, Access::Read).unwrap());
            assert_eq!(bytes(&pins), bytes(&single.collect::<Vec<_>>()), "{round}");
        }
        assert!(seen.iter().all(|&n| n > 100), "{seen:?}");
    }

    /// Scattered runs of every kind leave what one write for each would leave.
    #[test]
    fn grouped_runs_leave_the_same_memory_as_single_ones() {
        use emulator_memory::{AddressSpace, Permissions};
        let mut seed = 5u32;
        let mut next = move |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % n
        };
        let blend = [0, 1, 0x4302, 0x4001, 1, 0x4302, 0x4001].map(Some);
        let blend = crate::blend::Blend::decode_for(crate::blend::Format::Rgb11f, blend).unwrap();
        // The last mapping has parts that are smaller than a block.
        for (round, part) in [(0, 0x4000), (1, 0x4000), (2, 0x4000), (3, 0x100)] {
            let mut results = vec![];
            let mut runs = vec![];
            for _ in 0..2 {
                let mut at = 0x1000 + u64::from(next(9)) * 4;
                while at < 0x4000 {
                    let pixels = 1 + next(3) as usize;
                    runs.push((at, pixels));
                    at += (pixels as u64 + u64::from(next(40))) * 4;
                }
            }
            for single in [false, true] {
                let mut cpu = AddressSpace::default();
                let old = (0..0x4000u32).flat_map(|i| (i % 977).to_le_bytes());
                let old = old.take(0x4000).collect::<Vec<_>>();
                cpu.map(0x1000, old, Permissions::READ_WRITE).unwrap();
                let mut gpu = GpuAddressSpace::new(1 << 24).unwrap();
                for at in (0..0x4000).step_by(part) {
                    let view = cpu.pin(0x1000 + at, part, Permissions::READ_WRITE);
                    gpu.map(GpuVa(0x1000 + at), view.unwrap()).unwrap();
                }
                let mut batch = MethodState::default()
                    .prepare_once(&gpu, &[], ExecutionLimits::channel(), &LeftOut::default())
                    .unwrap();
                let rule = DepthRule {
                    depth: round == 2,
                    reads: round == 2,
                    compare: 1,
                    packed_shift: None,
                };
                let (mut passed, mut spans) = (100_000, 0);
                let effect = match round {
                    0 => Effect::Blend(blend),
                    1 => Effect::Max,
                    _ => Effect::Store,
                };
                let mut groups: Vec<Group> = vec![];
                for (i, &(at, pixels)) in runs.iter().enumerate() {
                    let value = |p: usize| match round {
                        0 => [0.25f32, 0.5, i as f32, 1.0]
                            .iter()
                            .flat_map(|v| v.to_le_bytes())
                            .collect::<Vec<_>>(),
                        1 => ((i * 13 + p) as u32).to_le_bytes().to_vec(),
                        _ => ((i + p) as f32 * 1e-42).to_le_bytes().to_vec(),
                    };
                    let bytes = (0..pixels).flat_map(value).collect::<Vec<_>>();
                    let open = groups.last_mut().filter(|_| !single);
                    if !open.is_some_and(|g| g.add(at, &bytes, effect, None)) {
                        groups.push(Group::new(at, bytes, effect, None));
                    }
                }
                assert_eq!(groups.len() == runs.len(), single);
                for group in groups {
                    batch
                        .add_group(&gpu, group, &rule, 0, &mut passed, &mut spans)
                        .unwrap();
                }
                if part == 0x4000 && !single {
                    // Two passes of at most twelve blocks, and what crosses one.
                    assert!(batch.copies.len() < 80 && runs.len() > 200);
                }
                batch.commit();
                let mut found = vec![0; 0x4000];
                cpu.read(0x1000, &mut found).unwrap();
                results.push((found, passed));
            }
            assert!(results[0] == results[1], "{round}");
        }
    }

    #[test]
    fn packed_draw_ids_require_known_state_and_track_instances() {
        let mut e = ThreedExtra::default();
        let array = 0x1214;
        let triangle = 0x4003_0000;
        assert!(e.advance_instance(0x1218).is_err());
        assert_eq!(e.advance_instance(array).unwrap(), array);
        assert!(e.triangle_ids(array, Launch::packed(triangle)).is_none());
        e.stage_draw_state(0x1438, 5);
        assert_eq!(
            e.triangle_ids(array, Launch::packed(triangle))
                .unwrap()
                .instance,
            5
        );
        assert!(e
            .triangle_ids(array, Launch::packed(triangle | 7))
            .is_none());
        for (mode, first) in [(0, 0), (0x1000, 7)] {
            e.stage_draw_state(0x164c, mode);
            assert_eq!(
                e.triangle_ids(array, Launch::packed(triangle | 7))
                    .unwrap()
                    .first,
                first
            );
        }
        assert_eq!(e.advance_instance(0x1218).unwrap(), array);
        assert_eq!(
            e.triangle_ids(array, Launch::packed(triangle))
                .unwrap()
                .instance,
            6
        );
        assert!(e.triangle_ids(array, Launch::packed(0x5003_0000)).is_none());
        assert!(e.triangle_ids(array, Launch::packed(0x4006_0000)).is_none());
        let (ids, count) = e
            .procedural_ids(array, Launch::packed(0x4006_0007))
            .unwrap();
        assert_eq!((ids.first, ids.instance, count), (7, 6, 2));
        assert!(e
            .procedural_ids(array, Launch::packed(0x4005_0000))
            .is_none());
        assert!(e
            .procedural_ids(array, Launch::packed(0x5006_0000))
            .is_none());
        for (next, first) in [(0x17f0, 0x17e4), (0x17f4, 0x17e8), (0x17f8, 0x17ec)] {
            assert_eq!(e.advance_instance(next).unwrap(), first);
            assert!(e.triangle_ids(first, Launch::packed(triangle)).is_none());
        }
        e.stage_draw_state(0x1438, u32::MAX);
        assert!(e.triangle_ids(array, Launch::packed(triangle)).is_none());
        e.advance_instance(array).unwrap();
        assert_eq!(
            e.triangle_ids(array, Launch::packed(triangle))
                .unwrap()
                .instance,
            u32::MAX
        );
        e.instance = Some(u32::MAX);
        assert!(e.advance_instance(0x1218).is_err());
        e.advance_instance(array).unwrap();
        e.stage_draw_state(0x164c, 1);
        assert!(e.triangle_ids(array, Launch::packed(triangle)).is_none());
    }

    #[test]
    fn constant_bindings_snapshot_stage_bank_and_bounds() {
        let mut state = ThreedExtra::default();
        state.constant = [Some(8), Some(1), Some(16), None];
        assert!(state.stage_draw_state(0x2410, 0x31));
        state.constant[2] = Some(64);
        assert!(state.stage_draw_state(0x2490, 0x31));
        assert!(state.stage_draw_state(0x2410, 0x11));
        assert_eq!(state.constant_address(0, 3, 4), Some((1 << 32) + 20));
        assert_eq!(state.constant_address(4, 3, 4), Some((1 << 32) + 68));
        for off in [2, 8, u32::MAX - 3] {
            assert_eq!(state.constant_address(0, 3, off), None);
        }
        assert!(state.draw_error("draw").is_none());
        let previous = state.clone();
        state.stage_draw_state(0x2410, 0x30);
        assert_eq!(state.constant_address(0, 3, 0), None);
        assert!(previous.constant_address(0, 3, 0).is_some());
        assert!(state.constant_address(0, 1, 0).is_some());
        state.constant = [Some(8), Some(255), Some(0xffff_fffc), None];
        state.stage_draw_state(0x2410, 0x11);
        assert_eq!(state.constant_address(0, 1, 0), None);
        state.stage_draw_state(0x2490, 0x33);
        assert_eq!(state.constant_address(4, 3, 0), None);
        assert!(state.draw_error("draw").is_some());
        // A valid write to a different bank cannot repair an invalid slot.
        state.stage_draw_state(0x2410, 0x20);
        state.stage_draw_state(0x2490, 0x30);
        assert!(state.draw_error("draw").is_some());
        state.stage_draw_state(0x2410, 0x10);
        assert!(state.draw_error("draw").is_none());
    }

    fn writes(input: &[(u32, u32)]) -> Vec<MethodWrite> {
        input
            .iter()
            .map(|&(offset, data)| MethodWrite {
                subchannel: 0,
                method_word: (offset / 4) as u16,
                data,
            })
            .collect()
    }
    #[test]
    fn render_predicates_observe_pending_reports_and_preserve_rollback() {
        use emulator_memory::{AddressSpace, Permissions};
        let mut cpu = AddressSpace::default();
        cpu.map(0x1000, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        let mut gpu = GpuAddressSpace::new(8192).unwrap();
        gpu.map(
            GpuVa(0x1000),
            cpu.pin(0x1000, 4096, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
        let mut state = MethodState::default();
        state.set_gpu_time(Some(99));
        let prepare =
            |commands: &[_]| state.prepare(&gpu, &writes(commands), ExecutionLimits::default());
        crate::experimental_layered(|| {
            let mut commands = vec![
                (0, crate::MAXWELL_B),
                (0x1b00, 0),
                (0x1b04, 0x1000),
                (0x1b08, 7),
                (0x1b0c, 0),
                (0x1550, 0),
                (0x1554, 0x1000),
                (0x1558, 3),
                (0x1214, 0x40030000),
            ];
            let prepared = prepare(&commands).unwrap();
            assert_eq!(prepared.texture_inputs.len(), 2);
            assert_eq!(prepared.stats.semaphore_releases, 1);
            drop(prepared);
            commands[7].1 = 4;
            // Enabled draw lacks pipeline state and must abort the report too.
            assert!(prepare(&commands).is_err());
            assert_eq!(cpu.read_u32(0x1000).unwrap(), 0);
            cpu.write_u32(0x1010, 7).unwrap();
            // Different timestamps do not make the reports unequal.
            assert!(prepare(&commands).is_ok());
            cpu.write_u32(0x1014, 1).unwrap();
            assert!(prepare(&commands).is_err());
            commands[7].1 = 3;
            assert!(prepare(&commands).is_ok());
            for bad in [0x1004, 0x1ff0, 0x2000] {
                commands[6].1 = bad;
                assert!(prepare(&commands).is_err());
            }
            commands[7].1 = 0;
            commands.push((0x19d0, 60));
            assert!(prepare(&commands).is_ok());
            for mode in [1, 2, 5] {
                commands[7].1 = mode;
                assert!(prepare(&commands).is_err());
            }
            // The override decides before any condition is looked at, also one
            // that could not be evaluated.
            commands.insert(8, (0x1944, 2));
            for mode in [0, 1, 5] {
                commands[7].1 = mode;
                assert!(prepare(&commands).is_ok());
            }
            commands[7].1 = 0;
            for (mode, suppressed) in [(0, true), (1, false), (2, true), (3, false)] {
                commands[8].1 = mode;
                assert_eq!(prepare(&commands).is_ok(), suppressed, "{mode}");
            }
            // It stays until it is changed.
            commands[8].1 = 2;
            commands.extend([(0x1558, 1), (0xd68, 0xffff), (0x1214, 0x40030000)]);
            assert!(prepare(&commands).is_ok());
            commands.extend([(0x1944, 0), (0x1214, 0x40030000)]);
            assert!(prepare(&commands).is_err());
        });
    }

    #[test]
    fn output_trail_groups_draws_by_class_without_pixel_values() {
        let class = |format, bytes: &[u8]| content_class(format, 4, [bytes].into_iter());
        assert_eq!(class("rgba8", &[]), "empty");
        assert_eq!(class("rgba8", &[0; 8]), "zero");
        assert_eq!(class("rgba8", &[0, 0, 0, 255, 0, 0, 0, 255]), "black");
        assert_eq!(class("rgb11f", &[0, 0, 0, 255]), "flat");
        assert_eq!(class("rgba8", &[9; 8]), "flat");
        assert_eq!(class("rgba8", &[1, 0, 0, 0, 0, 0, 0, 0]), "varied");
        assert_eq!(class("rgba8", &[0; 6]), "mixed");
        let split = [&[1u8, 1, 1, 1][..], &[2, 2, 2, 2]];
        assert_eq!(content_class("rgba8", 4, split.into_iter()), "varied");
        let stats = crate::experimental_layered(|| {
            let mut trail = OutputTrail::default();
            for class in ["zero", "zero", "varied"] {
                trail.push("rgba8", class);
            }
            drop(trail);
            crate::layered_stats()
        });
        assert_eq!(
            stats.into_keys().collect::<Vec<_>>(),
            ["out-0000-0001-rgba8-zero", "out-0002-0002-rgba8-varied"]
        );
    }

    #[test]
    fn late_error_cannot_consume_pending_firmware_arguments() {
        let gpu = GpuAddressSpace::new(4096).unwrap();
        let limits = ExecutionLimits::default();
        let original = MethodState::default();
        let state = original
            .prepare(
                &gpu,
                &writes(&[(0, crate::MAXWELL_B), (0x3400, 0), (0x3404, 1), (0x3408, 1)]),
                limits,
            )
            .unwrap()
            .commit()
            .0;
        let call = (0x2310, 0x419a04);
        assert!(state
            .prepare(&gpu, &writes(&[call, (0x19d0, 60)]), limits)
            .is_err());
        let after = state
            .prepare(&gpu, &writes(&[call]), limits)
            .unwrap()
            .commit()
            .0;
        assert!(matches!(
            after.prepare(&gpu, &writes(&[call]), limits),
            Err(ExecutionError::Macro(
                crate::MacroError::UnsupportedFirmwareWrite
            ))
        ));
    }
}

#[test]
fn depth_and_texture_caches_share_the_transaction_limit() {
    const M: usize = 32 * 1024 * 1024;
    assert_eq!(cache_budget(M, 0, M, true, 2 * M), Ok((2 * M, M)));
    assert_eq!(cache_budget(M, M, M, false, 2 * M), Ok((2 * M, M)));
    assert_eq!(
        cache_budget(M, M, 1, true, 2 * M),
        Err("depth-cache-budget")
    );
    assert_eq!(
        cache_budget(6 * M, 0, 1, false, 7 * M),
        Err("texture-cache-budget")
    );
    assert_eq!(
        cache_budget(M, 0, 1, true, M),
        Err("texture-transaction-budget")
    );
    assert!(cache_budget(1, 0, usize::MAX, false, usize::MAX).is_err());
}
