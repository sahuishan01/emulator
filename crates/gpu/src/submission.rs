use crate::address_space::MAX_BACKING_SPANS;
use crate::{
    decode_pushbuffer, AddressSpaceId, DecodeError, GpEntry, GpuAddressSpace, GpuMemoryError,
    GpuMemoryRange, MethodWrite, MAX_METHOD_WRITES, MAX_SUBMIT_WORDS,
};
use emulator_memory::{Access, BackingRange};
use std::{collections::VecDeque, sync::atomic::AtomicU64};
static NEXT_QUEUE_ID: AtomicU64 = AtomicU64::new(1);
const MAX_PENDING: usize = 16;
/// A channel's GPFIFO holds at most 64K entries; one submit cannot exceed it.
const MAX_ENTRIES: usize = 0x10000;
const MAX_BYTES: usize = MAX_PENDING * MAX_SUBMIT_WORDS * 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmissionId {
    queue: u64,
    serial: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueLimits {
    pub pending: usize,
    pub bytes: usize,
    pub writes: usize,
}
impl Default for QueueLimits {
    fn default() -> Self {
        Self {
            pending: MAX_PENDING,
            bytes: MAX_BYTES,
            writes: MAX_METHOD_WRITES,
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueueStats {
    pub pending: usize,
    pub captured_bytes: usize,
    pub decoded_writes: usize,
    pub pinned_spans: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueError {
    InvalidLimits,
    InvalidEntries,
    WrongAddressSpace,
    Capacity,
    IdentityExhausted,
    NotFront,
    Memory(GpuMemoryError),
    Decode(DecodeError),
}
impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GPU submission error: {self:?}")
    }
}
impl std::error::Error for QueueError {}
#[derive(Debug)]
pub struct Submission {
    id: SubmissionId,
    bytes: Vec<u8>,
    writes: Vec<MethodWrite>,
    sources: Vec<GpuMemoryRange>,
}
impl Submission {
    pub fn id(&self) -> SubmissionId {
        self.id
    }
    pub fn captured_bytes(&self) -> &[u8] {
        &self.bytes
    }
    pub fn writes(&self) -> &[MethodWrite] {
        &self.writes
    }
    pub fn source_ranges(&self) -> impl Iterator<Item = BackingRange> + '_ {
        self.sources.iter().flat_map(|s| s.backing_ranges())
    }
}
/// Methods below this belong to the channel itself: binding an engine,
/// semaphores and syncpoints.
const HOST_METHODS: u32 = 0x100;
/// Separates a ChannelProcessor error from its method census (diagnostics).
pub const CENSUS_SEPARATOR: &str = "\n    methods: ";

/// Diagnostic summary of a batch's writes: SET_OBJECT classes per subchannel,
/// then the most frequent (subchannel, byte offset) pairs.
fn method_census(writes: &[MethodWrite]) -> String {
    let mut binds = Vec::new();
    let mut counts = std::collections::BTreeMap::<(u8, u32), usize>::new();
    for w in writes {
        if w.method_word == 0 {
            binds.push(format!("s{}={:#x}", w.subchannel, w.data));
        }
        *counts
            .entry((w.subchannel, w.method_byte_offset()))
            .or_default() += 1;
    }
    binds.dedup();
    let first: Vec<String> = writes
        .iter()
        .take(12)
        .map(|w| {
            format!(
                "s{}:{:#x}={:#x}",
                w.subchannel,
                w.method_byte_offset(),
                w.data
            )
        })
        .collect();
    let mut top: Vec<_> = counts.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let top: Vec<String> = top
        .iter()
        .take(48)
        .map(|((sub, off), n)| format!("s{sub}:{off:#x}x{n}"))
        .collect();
    format!(
        "writes={} binds=[{}] first=[{}] top=[{}]",
        writes.len(),
        binds.join(" "),
        first.join(" "),
        top.join(" ")
    )
}

/// Persistent method state for one synchronous guest channel. Preparation returns
/// an isolated successor and a cancelable effect; neither writes memory.
#[derive(Clone, Debug, Default)]
pub struct ChannelProcessor {
    methods: crate::methods::MethodState,
}
impl ChannelProcessor {
    pub fn prepare(
        &self,
        space: &GpuAddressSpace,
        entries: &[u8],
    ) -> Result<(Self, PreparedSubmission), String> {
        self.prepare_for_class(space, entries, None)
    }
    /// NV contexts may restrict which class a command stream can bind.
    pub fn prepare_for_class(
        &self,
        space: &GpuAddressSpace,
        entries: &[u8],
        class: Option<u32>,
    ) -> Result<(Self, PreparedSubmission), String> {
        self.prepare_at(space, entries, class, None)
    }
    /// As `prepare_for_class`, with the GPU time (ns) stamped into 16-byte
    /// semaphore releases. Without a time those releases fail explicitly.
    pub fn prepare_at(
        &self,
        space: &GpuAddressSpace,
        entries: &[u8],
        class: Option<u32>,
        gpu_time_ns: Option<u64>,
    ) -> Result<(Self, PreparedSubmission), String> {
        let mut queue =
            SubmissionQueue::new(space, QueueLimits::default()).map_err(|e| e.to_string())?;
        queue.methods = self.methods.clone();
        queue.methods.set_gpu_time(gpu_time_ns);
        let timer = crate::layered::phase("read-methods");
        let id = queue.submit(space, entries).map_err(|e| e.to_string())?;
        drop(timer);
        if let Some(class) = class {
            if let Some(bad) = queue
                .front()
                .expect("submitted batch")
                .writes()
                .iter()
                .find(|w| w.method_word == 0 && !crate::methods::class_allowed(class, w.data))
            {
                return Err(format!(
                    "method class {:#x} on subchannel {} does not match allocated context {class:#x}",
                    bad.data, bad.subchannel
                ));
            }
        }
        let writes = queue.front().expect("submitted batch").writes();
        crate::layered::add("methods".into(), writes.len());
        let limits = crate::ExecutionLimits::channel();
        let work = match queue.prepare_front(space, id, limits) {
            Err(error) if crate::skips_draws() && !error.must_fail() => {
                // The guest waits for the end of it, whatever it was.
                crate::layered::skip_submission(&error);
                self.only_signals(space, entries, gpu_time_ns)
                    .map_err(|_| error)
            }
            other => other,
        }
        .map_err(|e| {
            // Only a failure is worth the time of reading it all again.
            let again = SubmissionQueue::new(space, QueueLimits::default());
            let census = again.ok().and_then(|mut queue| {
                queue.submit(space, entries).ok()?;
                Some(method_census(queue.front()?.writes()))
            });
            format!("{e}{CENSUS_SEPARATOR}{}", census.unwrap_or_default())
        })?;
        let next = Self {
            methods: work.batch.next_state(),
        };
        Ok((next, work))
    }
    /// A submission without anything but the methods of the channel itself.
    fn only_signals(
        &self,
        space: &GpuAddressSpace,
        entries: &[u8],
        gpu_time_ns: Option<u64>,
    ) -> Result<PreparedSubmission, String> {
        let mut queue =
            SubmissionQueue::new(space, QueueLimits::default()).map_err(|e| e.to_string())?;
        queue.methods = self.methods.clone();
        queue.methods.set_gpu_time(gpu_time_ns);
        let id = queue.submit(space, entries).map_err(|e| e.to_string())?;
        let front = queue.pending.front_mut().expect("submitted batch");
        front
            .writes
            .retain(|w| w.method_byte_offset() < HOST_METHODS);
        queue
            .prepare_front(space, id, crate::ExecutionLimits::channel())
            .map_err(|e| e.to_string())
    }
}

/// An owned, fully validated batch. Dropping cancels without side effects;
/// commit executes exactly once and returns the queue with its updated state.
#[derive(Debug)]
pub struct PreparedSubmission {
    queue: SubmissionQueue,
    pub(crate) batch: crate::methods::PreparedBatch,
}
impl PreparedSubmission {
    pub fn depth_clears(&self) -> &[crate::DepthClear] {
        self.batch.depth_clears()
    }
    pub fn draws(&self) -> &[crate::Draw] {
        self.batch.draws()
    }
    pub fn color_clears(&self) -> &[crate::ColorClear] {
        self.batch.clears()
    }
    pub fn stats(&self) -> crate::ExecutionStats {
        self.batch.stats()
    }
    /// Syncpoint indices this batch increments (host SYNCPOINTB), in order.
    /// The channel owner applies them when it commits the batch.
    pub fn syncpoint_increments(&self) -> &[u32] {
        self.batch.syncpoint_increments()
    }
    pub fn write_ranges(&self) -> impl Iterator<Item = BackingRange> + '_ {
        self.batch.write_ranges()
    }
    /// Resolve deferred inputs through an ordered backing overlay without
    /// publishing writes. Repeating preserves the first snapshot. Commit then
    /// uses captured bytes, despite later CPU mutation/unmapping. The default
    /// path retains execution-time reads unless this is explicitly requested.
    pub fn snapshot_inputs(mut self) -> Result<Self, crate::ExecutionError> {
        self.batch.snapshot_inputs()?;
        Ok(self)
    }
    /// After snapshot_inputs, read this batch's ordered writes overlaid on a pin
    /// without changing memory or consuming the batch. The pin must permit reads and
    /// exactly match output (at most 4 MiB). Unwritten bytes are read at this call;
    /// prepared writes are immutable. This is a synchronous reference projection,
    /// not a guest fence or an asynchronous visibility/cache model.
    pub fn read_after(
        &self,
        source: &GpuMemoryRange,
        output: &mut [u8],
    ) -> Result<(), crate::ExecutionError> {
        self.batch.read_after(source, output)
    }
    pub fn commit(mut self) -> (SubmissionQueue, crate::ExecutionStats) {
        let (state, stats) = self.batch.commit();
        self.queue.methods = state;
        self.queue.pending.pop_front();
        (self.queue, stats)
    }
}

#[derive(Debug)]
pub struct SubmissionQueue {
    id: u64,
    owner: AddressSpaceId,
    next: u64,
    limits: QueueLimits,
    pending: VecDeque<Submission>,
    methods: crate::methods::MethodState,
}
impl SubmissionQueue {
    pub fn new(space: &GpuAddressSpace, limits: QueueLimits) -> Result<Self, QueueError> {
        if limits.pending == 0
            || limits.pending > MAX_PENDING
            || limits.bytes == 0
            || limits.bytes > MAX_BYTES
            || limits.writes > MAX_METHOD_WRITES
        {
            return Err(QueueError::InvalidLimits);
        }
        let id = crate::allocate_identity(&NEXT_QUEUE_ID).ok_or(QueueError::IdentityExhausted)?;
        Ok(Self {
            id,
            owner: space.id(),
            next: 1,
            limits,
            pending: VecDeque::new(),
            methods: crate::methods::MethodState::default(),
        })
    }
    pub fn stats(&self) -> QueueStats {
        QueueStats {
            pending: self.pending.len(),
            captured_bytes: self.pending.iter().map(|s| s.bytes.len()).sum(),
            decoded_writes: self.pending.iter().map(|s| s.writes.len()).sum(),
            pinned_spans: self.pending.iter().map(|s| s.source_ranges().count()).sum(),
        }
    }
    pub fn front(&self) -> Option<&Submission> {
        self.pending.front()
    }
    /// Capture immutable command bytes now; retain their original backing until
    /// release. This reference policy is not asynchronous hardware fetch timing.
    pub fn submit(
        &mut self,
        space: &GpuAddressSpace,
        entries: &[u8],
    ) -> Result<SubmissionId, QueueError> {
        if space.id() != self.owner {
            return Err(QueueError::WrongAddressSpace);
        }
        if entries.is_empty() || entries.len() % 8 != 0 || entries.len() / 8 > MAX_ENTRIES {
            return Err(QueueError::InvalidEntries);
        }
        let stats = self.stats();
        if stats.pending >= self.limits.pending {
            return Err(QueueError::Capacity);
        }
        let mut bytes = Vec::new();
        let mut sources = Vec::new();
        let mut spans = stats.pinned_spans;
        // The segments of a submit form one stream: a packet may continue
        // from any segment into the next. One left open at the end is truncated.
        for raw in entries.chunks_exact(8) {
            let entry = match GpEntry::parse(raw).map_err(QueueError::Decode)? {
                GpEntry::Fetch(entry) | GpEntry::Subroutine(entry) => entry,
                GpEntry::ControlNop => continue,
            };
            let size = entry.word_count as usize * 4;
            let total = bytes.len() + size;
            if total > MAX_SUBMIT_WORDS * 4
                || total > self.limits.bytes.saturating_sub(stats.captured_bytes)
            {
                return Err(QueueError::Capacity);
            }
            let source = space
                .pin(entry.address, size, Access::Read)
                .map_err(QueueError::Memory)?;
            spans += source.backing_ranges().count();
            if spans > MAX_BACKING_SPANS {
                return Err(QueueError::Capacity);
            }
            let offset = bytes.len();
            bytes.resize(total, 0);
            source
                .read(&mut bytes[offset..])
                .map_err(QueueError::Memory)?;
            sources.push(source);
        }
        let budget = self.limits.writes.saturating_sub(stats.decoded_writes);
        let writes = decode_pushbuffer(&bytes, budget).map_err(QueueError::Decode)?;
        let next = self
            .next
            .checked_add(1)
            .ok_or(QueueError::IdentityExhausted)?;
        let id = SubmissionId {
            queue: self.id,
            serial: self.next,
        };
        self.pending
            .try_reserve(1)
            .map_err(|_| QueueError::Capacity)?;
        self.pending.push_back(Submission {
            id,
            bytes,
            writes,
            sources,
        });
        self.next = next;
        Ok(id)
    }
    /// Consume this queue into a prepared transaction, preserving all pins.
    /// Preparation errors/drop have no memory effects. No mapping changes or
    /// callbacks occur during commit; data is read through its retained pins.
    /// Call snapshot_inputs explicitly for immutable, ordered input resolution.
    pub fn prepare_front(
        self,
        space: &GpuAddressSpace,
        id: SubmissionId,
        limits: crate::ExecutionLimits,
    ) -> Result<PreparedSubmission, crate::ExecutionError> {
        if space.id() != self.owner {
            return Err(crate::ExecutionError::WrongAddressSpace);
        }
        let front = self
            .pending
            .front()
            .filter(|s| s.id == id)
            .ok_or(crate::ExecutionError::NotFront)?;
        let batch = self.methods.prepare(space, front.writes(), limits)?;
        #[cfg(feature = "replay-submit")]
        crate::replay::measure(&batch, || {
            self.methods.prepare(space, front.writes(), limits)
        });
        Ok(PreparedSubmission { queue: self, batch })
    }
    /// Execute the front batch synchronously, then consume it exactly once.
    /// Validation failure changes neither method state, memory nor the queue.
    /// Data addresses resolve at execution; command bytes were captured at submit.
    pub fn execute_front(
        &mut self,
        space: &GpuAddressSpace,
        id: SubmissionId,
        limits: crate::ExecutionLimits,
    ) -> Result<crate::ExecutionStats, crate::ExecutionError> {
        if space.id() != self.owner {
            return Err(crate::ExecutionError::WrongAddressSpace);
        }
        let front = self
            .pending
            .front()
            .filter(|s| s.id == id)
            .ok_or(crate::ExecutionError::NotFront)?;
        let prepared = self.methods.prepare(space, front.writes(), limits)?;
        let (state, stats) = prepared.commit();
        self.methods = state;
        self.pending.pop_front();
        Ok(stats)
    }
    /// Explicitly release a decoded batch. No GPU methods/fences execute here.
    pub fn release_front(&mut self, id: SubmissionId) -> Result<(), QueueError> {
        if self.pending.front().is_none_or(|s| s.id != id) {
            return Err(QueueError::NotFront);
        }
        self.pending.pop_front();
        Ok(())
    }
}

#[test]
fn the_signals_of_a_submission_come_without_the_rest() {
    use emulator_memory::{AddressSpace, Permissions};
    let rw = Permissions::READ_WRITE;
    let mut cpu = AddressSpace::default();
    cpu.map(0x1000, vec![0; 0x2000], rw).unwrap();
    let mut space = GpuAddressSpace::new(1 << 24).unwrap();
    let view = cpu.pin(0x1000, 0x2000, rw).unwrap();
    space.map(crate::GpuVa(0x10000), view).unwrap();
    let writes: [(u32, u32); 9] = [
        (0, crate::MAXWELL_B),
        (0x19d0, 0xffff_ffff), // A clear of nothing that was set up.
        (0x1618, 0xe),
        (0x10, 0),
        (0x14, 0x11000),
        (0x18, 77),
        (0x1c, 2 | 1 << 24),
        (0x70, 0),
        (0x74, 0x0501),
    ];
    let words: Vec<u32> = (writes.iter())
        .flat_map(|(offset, data)| [0x2001_0000 | offset / 4, *data])
        .collect();
    for (at, word) in words.iter().enumerate() {
        cpu.write_u32(0x1000 + 4 * at as u64, *word).unwrap();
    }
    let entry = (0x10000u64 | (words.len() as u64) << 42).to_le_bytes();
    let channel = ChannelProcessor::default();
    assert!(channel.prepare(&space, &entry).is_err());
    let work = channel.only_signals(&space, &entry, None).unwrap();
    assert_eq!(work.syncpoint_increments(), &[5]);
    assert_eq!(cpu.read_u32(0x2000), Ok(0));
    work.commit();
    assert_eq!(cpu.read_u32(0x2000), Ok(77));
}
