//! Original synchronous DMA reference executor. Register addresses/fields follow
//! NVIDIA's public MAXWELL_DMA_COPY_A interface; no vendor implementation is used.
use crate::{GpuAddressSpace, GpuMemoryError, GpuMemoryRange, GpuVa, MethodWrite};
use emulator_memory::{Access, BackingRange};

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
        32768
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
                bytes: 192 * 1024 * 1024,
                launches: 256,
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
    /// Inline-to-memory and semaphore payload bytes (also in copied_bytes).
    pub inline_bytes: usize,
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
    marker_pending: bool,
    triangle_list: bool,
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

    fn procedural_ids(&self, offset: u32, word: u32) -> Option<(crate::layered::TriangleIds, u32)> {
        let count = match word >> 16 {
            0x4003 => 1,
            0x4006 => 2,
            _ => return None,
        };
        self.triangle_ids(offset, 0x40030000 | (word & 0xffff))
            .map(|ids| (ids, count))
    }
    fn triangle_ids(&self, offset: u32, word: u32) -> Option<crate::shader_census::TriangleIds> {
        if offset != 0x1214 || word >> 16 != 0x4003 {
            return None;
        }
        let start = word & 0xffff;
        let first = match self
            .draw_only
            .get(&0x164c)
            .or_else(|| self.inactive.get(&0x164c))
            .copied()
        {
            Some(0) => 0,
            Some(0x1000) => start,
            None if start == 0 => 0,
            _ => return None,
        };
        Some(crate::shader_census::TriangleIds {
            first,
            instance: self.base_instance?.checked_add(self.instance?)?,
        })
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
            // Draw::raster_depth rejects any vertex outside the common
            // -W..W XY, 0..W Z volume, and plan requires Z scale 1,
            // offset 0 and [0,1] viewport limits. Neither legal Z range
            // clips those triangles. Accept only frustum XYZ clipping
            // with defined guard bands and no reserved bits.
            0xd7c => data <= 1,
            0x193c => data & !0x3c9f == 0 && data >> 11 == 3 && data & 6 != 6,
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
            0xdc8 | 0x1148 | 0x12ec | 0x153c | 0x19c4 => data == 0,
            0xf54..=0xf5c => data <= 255,
            0x1594 => data <= 1,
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
            | 0x1594
            | 0x16b4
            | 0x19c0
            | 0x19c4
            | 0x1a04..=0x1a1c => true,

            // Only stream zero can be fetched by the current draw planner.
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
/// Compute methods with effects: LAUNCH (0x2bc) and the report semaphore
/// trigger (0x1b0c).
const COMPUTE_ACTIONS: [u32; 2] = [0x2bc, 0x1b0c];
/// Methods the draw model turns into draws.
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
    buffer: Vec<u8>,
}
impl Copy {
    fn resolve(&mut self, earlier: &[Copy]) -> Result<(), ExecutionError> {
        match &self.source {
            CopyInput::Prepared | CopyInput::ConstantUpload => {}
            CopyInput::Memory(source) => read_projected(source, &mut self.buffer, earlier)?,
            CopyInput::Solid {
                color,
                mask,
                previous,
            } => {
                if let Some(source) = previous {
                    read_projected(source, &mut self.buffer, earlier)?;
                }
                if *mask == 15 {
                    for chunk in self.buffer.chunks_mut(4) {
                        chunk.copy_from_slice(&color[..chunk.len()]);
                    }
                    return Ok(());
                }
                for pixel in self.buffer.chunks_exact_mut(4) {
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
    copies: Vec<Copy>,
    clears: Vec<crate::ColorClear>,
    pub(crate) graphics_order: Vec<bool>, // false=clear, true=draw
    draws: Vec<crate::Draw>,
    draw_inputs: Vec<GpuMemoryRange>,
    texture_inputs: Vec<GpuMemoryRange>,
    constant_inputs: Vec<GpuMemoryRange>,
    depth_inputs: Vec<GpuMemoryRange>,
    byte_limit: usize,
    snapshot_bytes: usize,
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
        self.copies
            .iter()
            .flat_map(|copy| copy.target.backing_ranges())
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
                let (earlier, current) = self.copies.split_at_mut(index);
                current[0].resolve(earlier)?;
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
            let mut projected = row.buffer.clone();
            overlay(&row.target, &mut projected, &self.copies);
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
        for copy in &mut self.copies {
            if !self.inputs_snapshotted {
                // Default execution-time reads see preceding published effects.
                // Explicit snapshots instead own all input-dependent bytes.
                copy.resolve(&[]).expect("prepared read pin");
            }
            copy.target.write(&copy.buffer).expect("prepared write pin");
        }
        (self.state, self.stats)
    }
}
impl MethodState {
    pub(crate) fn prepare(
        &self,
        space: &GpuAddressSpace,
        writes: &[MethodWrite],
        limits: ExecutionLimits,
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
            copies: Vec::new(),
            clears: Vec::new(),
            graphics_order: Vec::new(),
            draws: Vec::new(),
            draw_inputs: Vec::new(),
            texture_inputs: Vec::new(),
            constant_inputs: Vec::new(),
            depth_inputs: Vec::new(),
            byte_limit: limits.bytes,
            snapshot_bytes: 0,
            inputs_snapshotted: false,
            resolved_copies: 0,
            syncpoint_increments: Vec::new(),
            stats: ExecutionStats {
                methods: writes.len(),
                ..ExecutionStats::default()
            },
        };
        let expanded = batch.state.macros.expand(writes)?;
        if crate::layered::trial() {
            DRAW_PROFILE.with_borrow_mut(|p| p.clear());
            CLEAR_PROFILE.with_borrow_mut(|p| p.clear());
        }
        Self::prepare_expanded(batch, space, &expanded, limits).inspect_err(|_| {
            if !crate::layered::trial() {
                return;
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
    ) -> Result<PreparedBatch, ExecutionError> {
        let mut spans = 0;
        // Contiguous LOAD_CONSTANT_BUFFER words not yet turned into a write.
        let mut cb_run: Option<(u64, Vec<u8>)> = None;
        for (index, write) in writes.iter().enumerate() {
            let cb_data = (CB_DATA_FIRST..=CB_DATA_LAST).contains(&write.method_byte_offset());
            if !cb_data {
                if let Some(run) = cb_run.take() {
                    batch.flush_constant(space, run, &mut spans)?;
                }
            }
            if crate::layered::trial()
                && (DRAW_TRIGGERS.contains(&write.method_byte_offset())
                    || write.method_byte_offset() == 0x19d0)
            {
                batch.snapshot_inputs()?;
            }
            let channel = &mut batch.state.channels[usize::from(write.subchannel)];
            let offset = write.method_byte_offset();
            if matches!(channel,Some(EngineState::Color(_,_,e)) if e.marker_pending)
                && (offset, write.data) != (0x154, 0x4900_0001)
            {
                return Err(ExecutionError::UnsupportedDrawState);
            }
            if offset == 0 {
                if matches!(channel,Some(EngineState::Color(_,_,e)) if e.triangle_list) {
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
                    KEPLER_INLINE_TO_MEMORY_B => EngineState::InlineToMemory(Box::default()),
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
                    // Compute: state only matters at LAUNCH, which is not
                    // modelled; the launch and report trigger fail explicitly.
                    if COMPUTE_ACTIONS.contains(&offset) {
                        if crate::layered::trial() {
                            crate::layered::note(if offset == 0x2bc {
                                "compute-launch"
                            } else {
                                "compute-report"
                            });
                        }
                        return Err(ExecutionError::UnsupportedMethod {
                            subchannel: write.subchannel,
                            offset,
                        });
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
                        extra.constant[((offset - CB_SIZE) / 4) as usize] = Some(write.data);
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
                let mut launch_data = write.data;
                let offset = match offset {
                    0x1618 if !extra.triangle_list && write.data == 4 => {
                        extra.triangle_list = true;
                        continue;
                    }
                    0x1614 if extra.triangle_list && !extra.next_instance && write.data == 0 => {
                        extra.triangle_list = false;
                        continue;
                    }
                    0x1618
                        if !extra.triangle_list
                            && write.data == 0x04000004
                            && crate::layered::trial() =>
                    {
                        extra.triangle_list = true;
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
                        if !extra.triangle_list || first > 0xffff || write.data > 0xfff {
                            return Err(ExecutionError::UnsupportedDrawState);
                        }
                        launch_data = (4 << 28) | (write.data << 16) | first;
                        let subsequent = std::mem::take(&mut extra.next_instance);
                        if offset == 0xd78 {
                            if subsequent {
                                0x1218
                            } else {
                                0x1214
                            }
                        } else {
                            if subsequent {
                                return Err(ExecutionError::UnsupportedDrawState);
                            }
                            0x17ec
                                - 4 * extra
                                    .index_size
                                    .ok_or(ExecutionError::UninitializedRegister)?
                        }
                    }
                    o if extra.triangle_list && (DRAW_TRIGGERS.contains(&o) || o == 0x19d0) => {
                        return Err(ExecutionError::UnsupportedDrawState)
                    }
                    o => o,
                };
                let offset = extra.advance_instance(offset)?;
                if crate::layered::trial() {
                    if (0x1550..=0x1558).contains(&offset) {
                        extra.render_enable[((offset - 0x1550) / 4) as usize] = Some(write.data);
                        continue;
                    }
                    if DRAW_TRIGGERS.contains(&offset) || offset == 0x19d0 {
                        // SET_RENDER_ENABLE gates rendering only. Preserve state
                        // changes, instance advancement and independent reports.
                        let enabled = match extra.render_enable {
                            [_, _, None | Some(1)] => true,
                            [_, _, Some(0)] => false,
                            [Some(hi), Some(lo), Some(mode @ (3 | 4))]
                                if hi <= 255 && lo % 16 == 0 =>
                            {
                                // Compare two report values. The intervening
                                // timestamp is not part of either operand.
                                let start = (u64::from(hi) << 32) | u64::from(lo);
                                let used = batch.stats.copied_bytes
                                    + batch.stats.cleared_bytes
                                    + batch.stats.drawn_bytes
                                    + batch.snapshot_bytes;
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
                                    batch.texture_inputs.push(pin);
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
                    0x2f8 if crate::layered::trial() && matches!(write.data >> 24, 0..=12 | 15) => {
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
                    0x2e8 | 0x7c0 | 0x7c4 | 0x7c8 | 0x7cc | 0x7e4 | 0x15fc | 0x1600 | 0x15c8
                    | 0x12c8 | 0x1464 | 0x1500 => {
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
                    0x37c if crate::layered::trial() && write.data == 1 => {
                        crate::layered::note("raster-enabled");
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
                    0x218 | 0x374 | 0x7a4 | 0x7a8 | 0xd9c | 0xdd8 | 0x1000 | 0x10cc | 0x10e0
                    | 0x10e4 | 0x10ec | 0x10f0 | 0x10fc | 0x1220 | 0x1290 | 0x12d8 | 0x12dc
                    | 0x1590 | 0x1968 | 0x196c => continue,
                    // Subtile scheduling fractions do not change the serial raster order.
                    0x360 => continue,
                    0x364 if write.data <= 255 => continue,
                    0x1514 if write.data <= 1 => {
                        batch.state.count_zpass = write.data == 1;
                        continue;
                    }
                    0x1530 if write.data == 1 => {
                        batch.state.zpass = 0;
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
                    if mode & !0x1f80_f017 != 0 || !matches!((mode>>12)&15,0..=2|4..=10|12|15) {
                        return Err(ExecutionError::SemaphoreOperation(mode));
                    }
                    let payload = match (mode & 3, (mode >> 23) & 31) {
                        (0, 0) => u64::from(payload),
                        (2, 2) if mode & (1 << 28) != 0 => batch.state.zpass & 0xffff_ffff,
                        (2, 21) if mode & (1 << 28) == 0 => batch.state.zpass,
                        _ => return Err(ExecutionError::SemaphoreOperation(mode)),
                    };
                    if high > 255 || low % 4 != 0 {
                        return Err(ExecutionError::Semaphore("invalid address"));
                    }
                    let address = u64::from(high) << 32 | u64::from(low);
                    batch.release(space, address, payload, mode & (1 << 28) == 0, &mut spans)?;
                    continue;
                }
                if crate::layered::trial() && (0xf44..=0xf50).contains(&offset) {
                    // Constant RGBA registers have no effect until enabled.
                    extra.inactive.insert(offset, write.data);
                    continue;
                }
                // Other attachments remain in ColorRegisters. The draw
                // planner requires exactly one output mapped to target zero.
                if extra.stage_draw_state(offset, write.data) {
                    continue;
                }
                if crate::layered::trial()
                    && DRAW_TRIGGERS.contains(&offset)
                    && !draw_registers.shader_layered()
                    && extra.base_instance.is_some_and(|i| i != 0)
                {
                    return Err(ExecutionError::UnsupportedDrawState);
                }
                let indexed_depth = matches!(offset, 0x17e4 | 0x17e8 | 0x17ec)
                    && registers.draw_format() == "disabled"
                    && extra.unmodelled.is_none()
                    && extra.draw_only.len() == 1
                    && extra.draw_only.get(&0xf40) == Some(&1)
                    && launch_data >> 28 == 4
                    && matches!((launch_data >> 16) & 4095, 3..=96)
                    && ((launch_data >> 16) & 4095) % 3 == 0;
                if crate::layered::trial()
                    && draw_registers.shader_layered()
                    && (indexed_depth || extra.draw_error("draw").is_none())
                {
                    let launch = if indexed_depth {
                        extra
                            .triangle_ids(0x1214, 0x40030000)
                            .map(|ids| (ids, ((launch_data >> 16) & 4095) / 3))
                    } else {
                        extra.procedural_ids(offset, launch_data)
                    };
                    if let Some((ids, count)) = launch {
                        // Cache only for this launch. Reads see earlier uploads in order.
                        let cache = std::cell::RefCell::new(std::collections::BTreeMap::new());
                        let images = crate::fragment_texture::LaunchImages::default();
                        let texture_pins = std::cell::RefCell::new(Vec::new());
                        // The depth test uses a separate immutable attachment.
                        // Charge both resources to the transaction, and bound
                        // each cache independently for this launch.
                        let texture_bytes = std::cell::Cell::new(0usize);
                        let depth_bytes = std::cell::Cell::new(0usize);
                        // Both triangles see the same pre-launch snapshots. Publish
                        // neither if either fails, and retain primitive order.
                        let raster = (|| {
                            let mut combined: Option<crate::layered::Raster> = None;
                            for triangle in 0..count {
                                let part = draw_registers.layered_triangle(
                                    space,
                                    registers,
                                    crate::layered::TriangleIds {
                                        first: ids.first + triangle * 3,
                                        ..ids
                                    },
                                    triangle,
                                    (offset != 0x1214).then_some((offset, launch_data)),
                                    [
                                        extra.inactive.get(&0x191c).copied(),
                                        extra.inactive.get(&0x1920).copied(),
                                    ],
                                    extra.inactive.get(&0x12e4).copied(),
                                    &|slot| {
                                        extra.inactive.get(&(0x1a00 + 4 * slot as u32)).copied()
                                    },
                                    &images,
                                    &|address, size, usage| {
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
                                        let pin = space
                                            .pin(GpuVa(address), size, Access::Read)
                                            .map_err(|_| "texture-map")?;
                                        let mut data = vec![0; size];
                                        read_projected(&pin, &mut data, &batch.copies)
                                            .map_err(|_| "texture-read")?;
                                        texture_pins.borrow_mut().push((pin, usage));
                                        texture_bytes.set(next.0);
                                        depth_bytes.set(next.1);
                                        Ok(data)
                                    },
                                    &|stage, bank, offset| {
                                        let address =
                                            extra.constant_address(stage, bank, offset)?;
                                        let mut cache = cache.borrow_mut();
                                        if let Some(&(word, _)) = cache.get(&address) {
                                            return Some(word);
                                        }
                                        if cache.len() >= 128 {
                                            return None;
                                        }
                                        let pin =
                                            space.pin(GpuVa(address), 4, Access::Read).ok()?;
                                        if constant_feedback(&pin, &batch.copies) {
                                            return None;
                                        }
                                        let mut word = [0; 4];
                                        read_projected(&pin, &mut word, &batch.copies).ok()?;
                                        let word = u32::from_le_bytes(word);
                                        cache.insert(address, (word, pin));
                                        Some(word)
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
                                    batch.passed += part.passed;
                                    batch.runs.extend(part.runs);
                                    batch.pins.extend(part.pins);
                                } else {
                                    combined = Some(part);
                                }
                            }
                            combined.ok_or("empty-primitive-list")
                        })();
                        match raster {
                            Err(reason) => {
                                if batch.state.count_zpass {
                                    crate::layered::note("counter-active");
                                }
                                crate::layered::note(reason)
                            }
                            Ok(raster) => {
                                for (_, pin) in cache.into_inner().into_values() {
                                    spans += pin.backing_ranges().count();
                                    batch.snapshot_bytes += 4;
                                    batch.constant_inputs.push(pin);
                                }
                                let inputs = texture_pins.into_inner();
                                let first = batch.copies.len();
                                batch.snapshot_bytes += texture_bytes.get();
                                spans += inputs
                                    .iter()
                                    .map(|(p, _)| p.backing_ranges().count())
                                    .sum::<usize>();
                                let surface_writes = raster.surface_writes;
                                if indexed_depth {
                                    crate::layered::note("indexed-depth");
                                }
                                batch.add_layered(space, raster, limits, &mut spans)?;
                                if surface_writes {
                                    // Check physical aliases across all primitives of this draw.
                                    let mut ranges: Vec<_> = batch.copies[first..]
                                        .iter()
                                        .flat_map(|c| c.target.backing_ranges())
                                        .collect();
                                    ranges.sort_unstable_by_key(|r| (r.id, r.offset));
                                    if ranges.windows(2).any(|w| overlaps(w[0], w[1])) {
                                        crate::layered::note("surface-alias");
                                        return Err(ExecutionError::DrawInputFeedback);
                                    }
                                }
                                // Earlier writes are visible through snapshots. A draw
                                // reading its own destinations still has undefined feedback.
                                if sets_overlap(
                                    inputs
                                        .iter()
                                        .filter(|(_, used)| used.used())
                                        .flat_map(|(p, _)| p.backing_ranges()),
                                    batch.copies[first..]
                                        .iter()
                                        .flat_map(|c| c.target.backing_ranges()),
                                ) {
                                    crate::layered::note("texture-feedback");
                                    return Err(ExecutionError::DrawInputFeedback);
                                }
                                batch
                                    .texture_inputs
                                    .extend(inputs.into_iter().map(|(p, _)| p));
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
                    if launches {
                        census_clears(
                            registers.clone(),
                            draw_registers.depth.clone(),
                            write.subchannel,
                            &writes[index..],
                        );
                        // Probe only. Project earlier uploads without committing the batch.
                        let remaining = std::cell::Cell::new(128usize);
                        let ids = extra.triangle_ids(offset, launch_data);
                        let probe = draw_registers.record_with_constants(
                            space,
                            ids,
                            &|slice| draw_registers.valid_shader_slice(registers, slice),
                            &|stage, bank, offset| {
                                remaining.set(remaining.get().checked_sub(1)?);
                                let address = extra.constant_address(stage, bank, offset)?;
                                let source = space.pin(GpuVa(address), 4, Access::Read).ok()?;
                                // Unresolved DMA/solid writes have no trustworthy bytes yet.
                                if batch.copies[batch.resolved_copies..].iter().any(|copy| {
                                    !matches!(
                                        copy.source,
                                        CopyInput::Prepared | CopyInput::ConstantUpload
                                    ) && copy.target.backing_ranges().any(|target| {
                                        source.backing_ranges().any(|input| overlaps(target, input))
                                    })
                                }) {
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
                            counts.insert("invalid-constant-banks", extra.invalid_bindings.len());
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
                                let count = (launch_data >> 16) & 0xfff;
                                counts.insert(
                                    match launch_data >> 28 {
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
                    if write.data & !0x1ff != 0 || (write.data & 0x3c == 0 && write.data > 3) {
                        if crate::layered::trial() {
                            crate::layered::note("indexed-depth-clear");
                        }
                        return Err(ExecutionError::UnsupportedDrawState);
                    }
                    let flags = write.data & 3;
                    if crate::layered::trial() {
                        crate::layered::note("depth-attempt");
                    }
                    let clear = draw_registers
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
                if let Some(command) = draw_registers.write(offset, launch_data)? {
                    if let Some(command) = command {
                        // Constant uploads are ordered. Capture the bytes visible at this
                        // launch and reject other overlapping writes before publication.
                        let (draw, pins) = draw_registers
                            .plan(space, registers, command, |stage, bank, offset| {
                                let address = extra.constant_address(stage, bank, offset).ok_or(
                                    ExecutionError::ConstantBuffer("unbound or short shader bank"),
                                )?;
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
                            extra.unmodelled_all.insert(offset);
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
                        || length
                            > limits.bytes.saturating_sub(
                                batch.stats.copied_bytes
                                    + batch.stats.cleared_bytes
                                    + batch.stats.drawn_bytes
                                    + batch.snapshot_bytes,
                            )
                    {
                        return Err(capacity("dma-budget"));
                    }
                    let source = space
                        .pin(source, length, Access::Read)
                        .map_err(ExecutionError::Memory)?;
                    let target = space
                        .pin(target, length, Access::Write)
                        .map_err(ExecutionError::Memory)?;
                    spans += source.backing_ranges().count() + target.backing_ranges().count();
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
                        buffer,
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
                    .flat_map(|c| c.target.backing_ranges()),
            );
        let other = batch
            .copies
            .iter()
            .filter(|c| !c.depth)
            .flat_map(|c| c.target.backing_ranges());
        let inputs = batch.draw_inputs.iter().flat_map(|p| p.backing_ranges());
        if sets_overlap(depth, other) || sets_overlap(inputs, batch.write_ranges()) {
            return Err(ExecutionError::DrawInputFeedback);
        }
        for engine in batch.state.channels.iter().flatten() {
            match engine {
                EngineState::Color(_, _, extra) if extra.triangle_list || extra.marker_pending => {
                    return Err(ExecutionError::UnsupportedDrawState)
                }
                EngineState::Color(_, _, extra) => extra.i2m.require_idle()?,
                EngineState::InlineToMemory(i2m) => i2m.require_idle()?,
                _ => {}
            }
        }
        // A draw or clear anywhere in a batch whose 3D state includes ignored
        // writes (earlier or later in the batch) is rejected as a whole.
        if !(batch.stats.draw_launches == 0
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
    fn push_prepared(
        &mut self,
        space: &GpuAddressSpace,
        start: u64,
        bytes: Vec<u8>,
        spans: &mut usize,
        constant: bool,
    ) -> Result<(), ExecutionError> {
        let total = self.stats.copied_bytes
            + self.stats.cleared_bytes
            + self.stats.drawn_bytes
            + self.snapshot_bytes;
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
            buffer: bytes,
        });
        Ok(())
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
            || bytes + snapshot
                > limits.bytes.saturating_sub(
                    self.stats.copied_bytes
                        + self.stats.cleared_bytes
                        + self.stats.drawn_bytes
                        + self.snapshot_bytes,
                )
        {
            return Err(capacity("depth-budget"));
        }
        self.snapshot_inputs()?;
        if !empty && tiled {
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
                    raw
                } else {
                    bits.to_le_bytes().repeat(length / 4)
                };
                self.copies.push(Copy {
                    depth: true,
                    source: CopyInput::Prepared,
                    target,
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
                buffer: raw,
            });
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
            || bytes
                > limits.bytes.saturating_sub(
                    self.stats.copied_bytes
                        + self.stats.cleared_bytes
                        + self.stats.drawn_bytes
                        + self.snapshot_bytes,
                )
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
                let mut buffer = Vec::new();
                buffer
                    .try_reserve_exact(length)
                    .map_err(|_| ExecutionError::Capacity)?;
                buffer.resize(length, 0);
                if let Some(pixel) = &pattern {
                    for p in buffer.chunks_exact_mut(pixel.len()) {
                        p.copy_from_slice(pixel);
                    }
                    self.copies.push(Copy {
                        depth: false,
                        source: CopyInput::Prepared,
                        target,
                        buffer,
                    });
                    continue;
                }
                for pixel in buffer.chunks_mut(4) {
                    for component in 0..pixel.len() {
                        if mask & (1 << component) != 0 {
                            pixel[component] = color[component];
                        }
                    }
                }
                self.copies.push(Copy {
                    depth: false,
                    source: CopyInput::Solid {
                        color,
                        mask,
                        previous,
                    },
                    target,
                    buffer,
                });
            }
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
fn sets_overlap(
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
    // Allow up to four unique full-size images, still within
    // the caller's transaction limit. Depth has its own smaller cap.
    if bytes.checked_sub(z).is_none_or(|n| n > 2 * MAX) {
        return Err("texture-cache-budget");
    }
    if bytes > available {
        return Err("texture-transaction-budget");
    }
    Ok((bytes, z))
}

// Only explicit constant uploads may alias a shader bank. Check before
// reading a word and again after later writes have been collected.
fn constant_feedback(pin: &GpuMemoryRange, copies: &[Copy]) -> bool {
    pin.backing_ranges().any(|input| {
        copies
            .iter()
            .filter(|copy| !matches!(copy.source, CopyInput::ConstantUpload))
            .flat_map(|copy| copy.target.backing_ranges())
            .any(|target| overlaps(input, target))
    })
}
/// Resolve an ordered read without publishing any prepared writes. Backing IDs
/// and offsets, rather than virtual addresses, preserve aliases and split views.
/// Applying each target span in its write order also matches repeated backing
/// spans within a single target pin. No extra copy of the pending effects is made.
fn read_projected(
    source: &GpuMemoryRange,
    output: &mut [u8],
    copies: &[Copy],
) -> Result<(), ExecutionError> {
    source.read(output).map_err(ExecutionError::Memory)?;
    overlay(source, output, copies);
    Ok(())
}
fn overlay(source: &GpuMemoryRange, output: &mut [u8], copies: &[Copy]) {
    for copy in copies {
        let mut written = 0;
        for target in copy.target.backing_ranges() {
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
impl PreparedBatch {
    fn add_layered(
        &mut self,
        space: &GpuAddressSpace,
        raster: crate::layered::Raster,
        limits: ExecutionLimits,
        spans: &mut usize,
    ) -> Result<(), ExecutionError> {
        let mut passed = raster.passed;
        let reductions = raster.maxima.into_runs().map_err(capacity)?;
        let reduction_bytes = reductions.iter().map(|r| r.1.len()).sum::<usize>();
        let stored = raster.runs.iter().map(|r| r.1.len()).sum::<usize>();
        let expanded = raster.blended.iter().map(|r| r.1.len()).sum::<usize>();
        let bytes = reduction_bytes + stored + expanded / 4;
        let snapshots = expanded
            + reduction_bytes
            + raster.pins.iter().map(GpuMemoryRange::len).sum::<usize>()
            + if raster.packed_shift.is_some() {
                bytes
            } else {
                0
            };
        if self.stats.copy_launches + self.stats.clear_launches + self.stats.draw_launches
            >= limits.launches
            || bytes + snapshots
                > limits.bytes.saturating_sub(
                    self.stats.copied_bytes
                        + self.stats.cleared_bytes
                        + self.stats.drawn_bytes
                        + self.snapshot_bytes,
                )
        {
            return Err(capacity("layered-budget"));
        }
        *spans += raster
            .pins
            .iter()
            .map(|p| p.backing_ranges().count())
            .sum::<usize>();
        if *spans > preparation_span_limit() {
            return Err(capacity("layered-input-spans"));
        }
        if raster.packed_shift.is_some() || reduction_bytes != 0 || expanded != 0 {
            self.snapshot_inputs()?;
        }
        let first = self.copies.len();
        if reduction_bytes != 0 {
            crate::layered::note("max-reduction");
        }
        for ((address, mut buffer), reduce, plan) in raster
            .runs
            .into_iter()
            .map(|r| (r, false, None))
            .chain(
                raster
                    .blended
                    .into_iter()
                    .map(|(a, b, p)| ((a, b), false, Some(p))),
            )
            .chain(reductions.into_iter().map(|r| (r, true, None)))
        {
            if let Some(plan) = plan {
                let size = buffer.len() / 4;
                let source = space
                    .pin(GpuVa(address), size, Access::Read)
                    .map_err(ExecutionError::Memory)?;
                *spans += source.backing_ranges().count();
                if *spans > preparation_span_limit() {
                    return Err(capacity("blend-inputs"));
                }
                let mut packed = vec![0; size];
                read_projected(&source, &mut packed, &self.copies)?;
                for (dst, src) in packed.chunks_exact_mut(4).zip(buffer.chunks_exact(16)) {
                    let values = std::array::from_fn(|i| {
                        u32::from_le_bytes(src[4 * i..4 * i + 4].try_into().unwrap())
                    });
                    let old = u32::from_le_bytes((*dst).try_into().unwrap());
                    let value = plan.apply(values, old).ok_or_else(|| {
                        crate::layered::note("blend-nonfinite");
                        ExecutionError::UnsupportedDrawState
                    })?;
                    dst.copy_from_slice(&value.to_le_bytes());
                }
                buffer = packed;
                self.texture_inputs.push(source);
            }
            if reduce {
                let source = space
                    .pin(GpuVa(address), buffer.len(), Access::Read)
                    .map_err(ExecutionError::Memory)?;
                *spans += source.backing_ranges().count();
                if *spans > preparation_span_limit() {
                    return Err(capacity("surface-max-inputs"));
                }
                let mut previous = vec![0; buffer.len()];
                read_projected(&source, &mut previous, &self.copies[..first])?;
                for (dst, src) in buffer.chunks_exact_mut(4).zip(previous.chunks_exact(4)) {
                    let value = u32::from_le_bytes((*dst).try_into().unwrap())
                        .max(u32::from_le_bytes(src.try_into().unwrap()));
                    dst.copy_from_slice(&value.to_le_bytes());
                }
                self.texture_inputs.push(source);
            }
            if let Some(shift) = raster.packed_shift {
                let source = space
                    .pin(GpuVa(address), buffer.len(), Access::Read)
                    .map_err(ExecutionError::Memory)?;
                *spans += source.backing_ranges().count();
                if *spans > preparation_span_limit() {
                    return Err(capacity("depth-stencil-inputs"));
                }
                let mut saved = vec![0; buffer.len()];
                read_projected(&source, &mut saved, &self.copies)?;
                for (new, old) in buffer.chunks_exact_mut(4).zip(saved.chunks_exact(4)) {
                    let value = f32::from_le_bytes(new.try_into().unwrap());
                    let depth = (f64::from(value) * 16777215.).round_ties_even() as u32;
                    let prior = u32::from_le_bytes(old.try_into().unwrap());
                    if raster.gequal && depth < ((prior >> shift) & 0xffffff) {
                        passed = passed
                            .checked_sub(1)
                            .ok_or(ExecutionError::UnsupportedDrawState)?;
                        new.copy_from_slice(old);
                        continue;
                    }
                    let stencil = prior & !(0xffffffu32 << shift);
                    new.copy_from_slice(&(stencil | (depth << shift)).to_le_bytes());
                }
                self.depth_inputs.push(source);
            }
            let target = space
                .pin(GpuVa(address), buffer.len(), Access::Write)
                .map_err(ExecutionError::Memory)?;
            *spans += target.backing_ranges().count();
            if *spans > preparation_span_limit() {
                return Err(capacity("layered-write-spans"));
            }
            self.copies.push(Copy {
                depth: raster.depth,
                source: CopyInput::Prepared,
                target,
                buffer,
            });
        }
        if self.state.count_zpass {
            self.state.zpass = self.state.zpass.wrapping_add(passed);
        }
        self.draw_inputs.extend(raster.pins);
        self.snapshot_bytes += snapshots;
        self.stats.draw_launches += 1;
        self.stats.drawn_bytes += bytes;
        Ok(())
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
            || bytes + snapshots
                > limits.bytes.saturating_sub(
                    self.stats.copied_bytes
                        + self.stats.cleared_bytes
                        + self.stats.drawn_bytes
                        + self.snapshot_bytes,
                )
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
                buffer: raw,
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
                "rgb11f" => "later-rgb11f",
                "disabled" => "later-color-disabled",
                _ => "later-other-format",
            };
            *later.entry(label).or_default() += 1;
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
            assert_eq!(preparation_span_limit(), 32768);
            assert_eq!(ExecutionLimits::channel().bytes, 192 * 1024 * 1024);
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
            }
        }
    }

    #[test]
    fn packed_draw_ids_require_known_state_and_track_instances() {
        let mut e = ThreedExtra::default();
        let array = 0x1214;
        let triangle = 0x4003_0000;
        assert!(e.advance_instance(0x1218).is_err());
        assert_eq!(e.advance_instance(array).unwrap(), array);
        assert!(e.triangle_ids(array, triangle).is_none());
        e.stage_draw_state(0x1438, 5);
        assert_eq!(e.triangle_ids(array, triangle).unwrap().instance, 5);
        assert!(e.triangle_ids(array, triangle | 7).is_none());
        for (mode, first) in [(0, 0), (0x1000, 7)] {
            e.stage_draw_state(0x164c, mode);
            assert_eq!(e.triangle_ids(array, triangle | 7).unwrap().first, first);
        }
        assert_eq!(e.advance_instance(0x1218).unwrap(), array);
        assert_eq!(e.triangle_ids(array, triangle).unwrap().instance, 6);
        assert!(e.triangle_ids(array, 0x5003_0000).is_none());
        assert!(e.triangle_ids(array, 0x4006_0000).is_none());
        let (ids, count) = e.procedural_ids(array, 0x4006_0007).unwrap();
        assert_eq!((ids.first, ids.instance, count), (7, 6, 2));
        assert!(e.procedural_ids(array, 0x4005_0000).is_none());
        assert!(e.procedural_ids(array, 0x5006_0000).is_none());
        for (next, first) in [(0x17f0, 0x17e4), (0x17f4, 0x17e8), (0x17f8, 0x17ec)] {
            assert_eq!(e.advance_instance(next).unwrap(), first);
            assert!(e.triangle_ids(first, triangle).is_none());
        }
        e.stage_draw_state(0x1438, u32::MAX);
        assert!(e.triangle_ids(array, triangle).is_none());
        e.advance_instance(array).unwrap();
        assert_eq!(e.triangle_ids(array, triangle).unwrap().instance, u32::MAX);
        e.instance = Some(u32::MAX);
        assert!(e.advance_instance(0x1218).is_err());
        e.advance_instance(array).unwrap();
        e.stage_draw_state(0x164c, 1);
        assert!(e.triangle_ids(array, triangle).is_none());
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
        });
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
        cache_budget(2 * M, 0, 1, false, 3 * M),
        Err("texture-cache-budget")
    );
    assert_eq!(
        cache_budget(M, 0, 1, true, M),
        Err("texture-transaction-budget")
    );
    assert!(cache_budget(1, 0, usize::MAX, false, usize::MAX).is_err());
}
