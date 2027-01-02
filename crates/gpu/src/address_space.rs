use crate::{GpuVa, GPU_ADDRESS_LIMIT};
use emulator_memory::{Access, BackingRange, MemoryError, MemoryView};
use std::sync::atomic::AtomicU64;

static NEXT_SPACE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_MAPPING_ID: AtomicU64 = AtomicU64::new(1);
pub(crate) const MAX_BACKING_SPANS: usize = 4096;
/// Live mappings of one space. A title maps each memory pool twice and keeps
/// one small pool per shader file, so thousands are normal.
const MAX_MAPPINGS: usize = 8192;
/// Backing spans of a whole space; `MAX_BACKING_SPANS` bounds one submission.
const MAX_SPACE_SPANS: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AddressSpaceId(u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappingId {
    space: AddressSpaceId,
    serial: u64,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GpuMemoryError {
    Empty,
    AddressOverflow,
    Overlap,
    Limit,
    IdentityExhausted,
    InvalidMapping,
    Unmapped(GpuVa),
    PermissionDenied(Access),
    Memory(MemoryError),
}
impl std::fmt::Display for GpuMemoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GPU memory error: {self:?}")
    }
}
impl std::error::Error for GpuMemoryError {}

#[derive(Clone, Debug)]
struct Mapping {
    id: MappingId,
    start: u64,
    end: u64,
    view: MemoryView,
}
#[derive(Clone, Debug)]
struct Part {
    mapping: MappingId,
    view: MemoryView,
}
#[derive(Clone, Debug)]
pub struct GpuMemoryRange {
    parts: Vec<Part>,
    length: usize,
    access: Access,
}
impl GpuMemoryRange {
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    pub fn backing_ranges(&self) -> impl DoubleEndedIterator<Item = BackingRange> + '_ {
        self.parts.iter().flat_map(|p| p.view.backing_ranges())
    }
    /// The memory in order, and where each part of it starts in the range.
    pub(crate) fn views(&self) -> impl Iterator<Item = (&MemoryView, usize)> {
        self.parts.iter().scan(0, |at, p| {
            let start = *at;
            *at += p.view.len();
            Some((&p.view, start))
        })
    }
    pub fn mapping_ids(&self) -> impl Iterator<Item = MappingId> + '_ {
        self.parts.iter().map(|p| p.mapping)
    }
    pub fn read(&self, output: &mut [u8]) -> Result<(), GpuMemoryError> {
        if self.access != Access::Read {
            return Err(GpuMemoryError::PermissionDenied(Access::Read));
        }
        if output.len() != self.length {
            return Err(GpuMemoryError::Memory(MemoryError::ViewBounds {
                offset: 0,
                size: output.len(),
                length: self.length,
            }));
        }
        let mut at = 0;
        for part in &self.parts {
            part.view
                .read(0, &mut output[at..at + part.view.len()])
                .map_err(GpuMemoryError::Memory)?;
            at += part.view.len();
        }
        Ok(())
    }
    /// Write a part of a range that is one view.
    pub(crate) fn write_at(&self, offset: usize, input: &[u8]) -> Result<(), GpuMemoryError> {
        if self.access != Access::Write {
            return Err(GpuMemoryError::PermissionDenied(Access::Write));
        }
        let [part] = &self.parts[..] else {
            return Err(GpuMemoryError::Memory(MemoryError::ViewBounds {
                offset,
                size: input.len(),
                length: 0,
            }));
        };
        part.view
            .write(offset, input)
            .map_err(GpuMemoryError::Memory)
    }
    pub fn write(&self, input: &[u8]) -> Result<(), GpuMemoryError> {
        if self.access != Access::Write {
            return Err(GpuMemoryError::PermissionDenied(Access::Write));
        }
        if input.len() != self.length {
            return Err(GpuMemoryError::Memory(MemoryError::ViewBounds {
                offset: 0,
                size: input.len(),
                length: self.length,
            }));
        }
        let mut at = 0;
        for part in &self.parts {
            part.view
                .write(0, &input[at..at + part.view.len()])
                .map_err(GpuMemoryError::Memory)?;
            at += part.view.len();
        }
        Ok(())
    }
}
#[derive(Debug)]
pub struct GpuAddressSpace {
    id: AddressSpaceId,
    /// Two spaces with the same one map the same memory to the same places.
    version: u64,
    mappings: Vec<Mapping>,
    byte_limit: usize,
}
impl GpuAddressSpace {
    pub fn new(byte_limit: usize) -> Result<Self, GpuMemoryError> {
        let id =
            crate::allocate_identity(&NEXT_SPACE_ID).ok_or(GpuMemoryError::IdentityExhausted)?;
        Ok(Self {
            id: AddressSpaceId(id),
            version: new_version(),
            mappings: Vec::new(),
            byte_limit,
        })
    }
    /// Isolate metadata for a speculative transaction of this same address space.
    /// Publish at most one branch. Backing bytes are shared, so callers must not
    /// write through a candidate before commit. Mapping identities come from a
    /// non-reused host allocator; discarded branches cannot recycle their IDs.
    pub fn snapshot_for_transaction(&self) -> Self {
        Self {
            id: self.id,
            version: self.version,
            mappings: self.mappings.clone(),
            byte_limit: self.byte_limit,
        }
    }
    pub fn mapped_spans(&self) -> usize {
        self.mappings
            .iter()
            .map(|m| m.view.backing_ranges().count())
            .sum()
    }
    pub fn id(&self) -> AddressSpaceId {
        self.id
    }
    pub(crate) fn version(&self) -> u64 {
        self.version
    }
    pub fn mapped_bytes(&self) -> usize {
        self.mappings.iter().map(|m| m.view.len()).sum()
    }
    pub fn mapping_count(&self) -> usize {
        self.mappings.len()
    }
    pub fn map(&mut self, address: GpuVa, view: MemoryView) -> Result<MappingId, GpuMemoryError> {
        let end = range_end(address, view.len())?;
        if self
            .mappings
            .iter()
            .any(|m| m.start < end && address.0 < m.end)
        {
            return Err(GpuMemoryError::Overlap);
        }
        let spans = self
            .mappings
            .iter()
            .map(|m| m.view.backing_ranges().count())
            .sum::<usize>()
            + view.backing_ranges().count();
        if self.mappings.len() >= MAX_MAPPINGS
            || spans > MAX_SPACE_SPANS
            || self
                .mapped_bytes()
                .checked_add(view.len())
                .is_none_or(|n| n > self.byte_limit)
        {
            return Err(GpuMemoryError::Limit);
        }
        self.mappings
            .try_reserve(1)
            .map_err(|_| GpuMemoryError::Limit)?;
        let id = MappingId {
            space: self.id,
            serial: crate::allocate_identity(&NEXT_MAPPING_ID)
                .ok_or(GpuMemoryError::IdentityExhausted)?,
        };
        self.mappings.push(Mapping {
            id,
            start: address.0,
            end,
            view,
        });
        self.mappings.sort_unstable_by_key(|m| m.start);
        self.version = new_version();
        Ok(id)
    }
    pub fn unmap(&mut self, id: MappingId) -> Result<(), GpuMemoryError> {
        let at = self
            .mappings
            .iter()
            .position(|m| m.id == id)
            .ok_or(GpuMemoryError::InvalidMapping)?;
        self.mappings.remove(at);
        self.version = new_version();
        Ok(())
    }
    pub fn pin(
        &self,
        address: GpuVa,
        size: usize,
        access: Access,
    ) -> Result<GpuMemoryRange, GpuMemoryError> {
        if access == Access::Execute {
            return Err(GpuMemoryError::PermissionDenied(access));
        }
        let end = range_end(address, size)?;
        let mut cursor = address.0;
        let mut parts = Vec::new();
        // Mappings are ordered and disjoint. Start at the first one that
        // can cover this address, even for a tiny sector near the VA limit.
        let first = self.mappings.partition_point(|m| m.end <= address.0);
        for m in &self.mappings[first..] {
            if cursor == end {
                break;
            }
            if m.start > cursor {
                break;
            }
            if !m.view.permissions().allows(access) {
                return Err(GpuMemoryError::PermissionDenied(access));
            }
            let next = end.min(m.end);
            parts.push(Part {
                mapping: m.id,
                view: m
                    .view
                    .slice((cursor - m.start) as usize, (next - cursor) as usize)
                    .map_err(GpuMemoryError::Memory)?,
            });
            cursor = next;
        }
        if cursor != end {
            return Err(GpuMemoryError::Unmapped(GpuVa(cursor)));
        }
        Ok(GpuMemoryRange {
            parts,
            length: size,
            access,
        })
    }
    /// Bytes from this address on, at most `size`, that can be read without a
    /// gap.
    pub fn readable(&self, address: GpuVa, size: usize) -> usize {
        let end = address.0.saturating_add(size as u64);
        let mut cursor = address.0;
        let first = self.mappings.partition_point(|m| m.end <= address.0);
        for m in &self.mappings[first..] {
            if cursor >= end || m.start > cursor || !m.view.permissions().allows(Access::Read) {
                break;
            }
            cursor = end.min(m.end);
        }
        (cursor - address.0) as usize
    }
    pub fn read(&self, address: GpuVa, output: &mut [u8]) -> Result<(), GpuMemoryError> {
        self.pin(address, output.len(), Access::Read)?.read(output)
    }
    pub fn write(&self, address: GpuVa, input: &[u8]) -> Result<(), GpuMemoryError> {
        self.pin(address, input.len(), Access::Write)?.write(input)
    }
}
fn new_version() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}
fn range_end(address: GpuVa, size: usize) -> Result<u64, GpuMemoryError> {
    if size == 0 {
        return Err(GpuMemoryError::Empty);
    }
    address
        .0
        .checked_add(size as u64)
        .filter(|n| *n <= GPU_ADDRESS_LIMIT && address.0 < GPU_ADDRESS_LIMIT)
        .ok_or(GpuMemoryError::AddressOverflow)
}

#[test]
fn readable_bytes_end_at_the_first_gap() {
    use emulator_memory::{AddressSpace, Permissions};
    let rw = Permissions::READ_WRITE;
    let mut cpu = AddressSpace::default();
    cpu.map(0x1_0000, vec![1; 0x4000], rw).unwrap();
    let mut space = GpuAddressSpace::new(1 << 24).unwrap();
    for (to, from, size) in [
        (0x10000, 0x1_0000, 0x1000),
        (0x11000, 0x1_2000, 0x1000),
        (0x13000, 0x1_3000, 0x1000),
    ] {
        space
            .map(GpuVa(to), cpu.pin(from, size, rw).unwrap())
            .unwrap();
    }
    let readable = |at, size| space.readable(GpuVa(at), size);
    assert_eq!(readable(0x10100, 0x200), 0x200);
    assert_eq!(readable(0x10100, 0x1000), 0x1000);
    assert_eq!(readable(0x10100, 0x10000), 0x1f00);
    assert_eq!(readable(0x12000, 0x2000), 0);
    assert_eq!(readable(0xff00, 0x2000), 0);
    assert_eq!(readable(0x13f00, 0x200), 0x100);
}
