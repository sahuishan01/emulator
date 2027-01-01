//! Guest virtual memory for the initial single-threaded interpreter.

mod elsewhere;
mod loans;
mod pages;
mod shared;
pub use elsewhere::{owe, release, Elsewhere, Held, Watch};
pub use loans::MemoryLease;
pub use pages::{CodeStamp, CODE_PAGE};
use shared::{AllocationBudget, BackingSlice};
pub use shared::{BackingId, BackingRange, MemoryView};
use std::{cell::Cell, fmt, rc::Rc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Execute,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Permissions {
    read: bool,
    write: bool,
    execute: bool,
}

impl Permissions {
    pub const NONE: Self = Self {
        read: false,
        write: false,
        execute: false,
    };
    pub const READ: Self = Self {
        read: true,
        write: false,
        execute: false,
    };
    pub const WRITE: Self = Self {
        read: false,
        write: true,
        execute: false,
    };
    pub const READ_WRITE: Self = Self {
        read: true,
        write: true,
        execute: false,
    };
    pub const READ_EXECUTE: Self = Self {
        read: true,
        write: false,
        execute: true,
    };
    pub const EXECUTE: Self = Self {
        read: false,
        write: false,
        execute: true,
    };
    pub const READ_WRITE_EXECUTE: Self = Self {
        read: true,
        write: true,
        execute: true,
    };

    pub fn allows(self, access: Access) -> bool {
        match access {
            Access::Read => self.read,
            Access::Write => self.write,
            Access::Execute => self.execute,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MemoryError {
    EmptyMapping,
    InvalidLoan,
    LoanConflict,
    AddressOverflow,
    OverlappingMapping,
    Unmapped {
        address: u64,
        size: usize,
    },
    PermissionDenied {
        address: u64,
        access: Access,
    },
    UnalignedInstruction {
        address: u64,
    },
    NotReserved {
        address: u64,
    },
    NotCommitted {
        address: u64,
    },
    AllocationLimit,
    AllocationFailed,
    TooManyMappings,
    ViewBounds {
        offset: usize,
        size: usize,
        length: usize,
    },
}

impl fmt::Display for MemoryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidLoan => write!(f, "unsupported guest memory loan rights or backing"),
            Self::LoanConflict => write!(
                f,
                "guest memory loan conflicts with a loan, alias or outstanding view"
            ),
            Self::EmptyMapping => write!(f, "guest memory mapping must not be empty"),
            Self::AddressOverflow => write!(f, "guest memory address range overflows"),
            Self::OverlappingMapping => write!(f, "guest memory mappings overlap"),
            Self::Unmapped { address, size } => {
                write!(f, "unmapped guest access at {address:#x}, size {size}")
            }
            Self::PermissionDenied { address, access } => {
                write!(f, "guest {access:?} denied at {address:#x}")
            }
            Self::UnalignedInstruction { address } => {
                write!(f, "unaligned instruction address {address:#x}")
            }
            Self::NotReserved { address } => {
                write!(f, "guest range at {address:#x} is not reserved")
            }
            Self::NotCommitted { address } => {
                write!(f, "guest range at {address:#x} is not committed")
            }
            Self::AllocationLimit => write!(f, "guest memory allocation limit exceeded"),
            Self::AllocationFailed => write!(f, "guest memory backing allocation failed"),
            Self::TooManyMappings => write!(f, "guest mapping limit exceeded"),
            Self::ViewBounds {
                offset,
                size,
                length,
            } => write!(f, "backing view range {offset}+{size} exceeds {length}"),
        }
    }
}

impl std::error::Error for MemoryError {}

#[derive(Debug)]
struct Region {
    start: u64,
    end: u64,
    bytes: Option<BackingSlice>,
    permissions: Permissions,
    state: Option<u32>,
    loan: Option<std::rc::Weak<loans::LoanState>>,
}
impl Region {
    fn loaned(&self) -> bool {
        self.loan
            .as_ref()
            .is_some_and(|loan| loan.strong_count() != 0)
    }
    fn effective_permissions(&self) -> Permissions {
        self.loan
            .as_ref()
            .and_then(std::rc::Weak::upgrade)
            .map_or(self.permissions, |loan| loan.permissions)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemoryDescriptor {
    pub base_address: u64,
    pub size: u64,
    pub state: u32,
    pub attribute: u32,
    pub permission: u32,
    pub ipc_count: u32,
    pub device_count: u32,
}

#[derive(Debug)]
pub struct AddressSpace {
    regions: Vec<Region>,
    /// Recently used pages. Cleared whenever `regions` changes.
    pages: pages::PageCache,
    budget: Rc<AllocationBudget>,
    /// Counts changes of `regions` and of their rights.
    layout: Rc<Cell<u64>>,
    /// Debug write watchpoint `[start, end)`; matching writes are logged.
    watch: Option<(u64, u64)>,
    watch_hits: Vec<WatchHit>,
}

/// A guest or host write that overlapped the debug watch range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatchHit {
    pub address: u64,
    pub bytes: Vec<u8>,
}

const MAX_MAPPINGS: usize = 16_384;

pub struct Mapping {
    pub start: u64,
    pub bytes: Vec<u8>,
    pub permissions: Permissions,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MappingInfo {
    pub start: u64,
    pub end: u64,
    pub permissions: Permissions,
    pub committed: bool,
    pub borrowed: bool,
}

/// A committed region and its bytes in the memory file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Placed {
    pub start: u64,
    pub end: u64,
    /// What is allowed now, which is less than usual during a loan.
    pub permissions: Permissions,
    pub place: Option<emulator_host_memory::Place>,
    pub backing: BackingRange,
}

impl Default for AddressSpace {
    fn default() -> Self {
        Self::with_limit(256 * 1024 * 1024)
    }
}

impl AddressSpace {
    /// As [`Self::with_limit`], with all bytes in this file as long as it has
    /// room, so that they can be mapped a second time.
    pub fn with_file(byte_limit: usize, file: Rc<emulator_host_memory::File>) -> Self {
        Self::new(byte_limit, Some(file))
    }
    pub fn with_limit(byte_limit: usize) -> Self {
        Self::new(byte_limit, None)
    }
    fn new(byte_limit: usize, file: Option<Rc<emulator_host_memory::File>>) -> Self {
        Self {
            regions: Vec::new(),
            pages: pages::PageCache::default(),
            budget: Rc::new(AllocationBudget {
                limit: byte_limit,
                used: Cell::new(0),
                file,
                traps: Rc::default(),
            }),
            layout: Rc::default(),
            watch: None,
            watch_hits: Vec::new(),
        }
    }

    pub fn mapped_bytes(&self) -> usize {
        self.regions
            .iter()
            .filter_map(|region| region.bytes.as_ref())
            .map(|slice| slice.len)
            .sum()
    }

    pub fn query(&self, address: u64) -> Option<MappingInfo> {
        self.regions
            .iter()
            .find(|region| region.start <= address && address < region.end)
            .map(|region| MappingInfo {
                start: region.start,
                end: region.end,
                permissions: region.effective_permissions(),
                borrowed: region.loaned(),
                committed: region.bytes.is_some(),
            })
    }

    pub fn query_memory(&self, address: u64) -> MemoryDescriptor {
        let max_address: u64 = 1_u64 << 39;
        if address >= max_address {
            return MemoryDescriptor {
                base_address: max_address,
                size: 0u64.wrapping_sub(max_address),
                state: 0,
                attribute: 0,
                permission: 0,
                ipc_count: 0,
                device_count: 0,
            };
        }

        if self.regions.is_empty() {
            return MemoryDescriptor {
                base_address: 0,
                size: max_address,
                state: 0,
                attribute: 0,
                permission: 0,
                ipc_count: 0,
                device_count: 0,
            };
        }

        if address < self.regions[0].start {
            return MemoryDescriptor {
                base_address: 0,
                size: self.regions[0].start,
                state: 0,
                attribute: 0,
                permission: 0,
                ipc_count: 0,
                device_count: 0,
            };
        }

        for (i, region) in self.regions.iter().enumerate() {
            if region.start <= address && address < region.end {
                let permission = if region.bytes.is_none() {
                    0
                } else {
                    let p = region.effective_permissions();
                    let mut perm = 0u32;
                    if p.allows(Access::Read) {
                        perm |= 1;
                    }
                    if p.allows(Access::Write) {
                        perm |= 2;
                    }
                    if p.allows(Access::Execute) {
                        perm |= 4;
                    }
                    perm
                };
                let state = if let Some(s) = region.state {
                    s
                } else if region.bytes.is_none() {
                    0x10 // Inaccessible
                } else if region.loaned() {
                    0x0D // Transferred
                } else if region.effective_permissions().allows(Access::Execute) {
                    0x03 // CodeStatic (0x03 in Horizon OS)
                } else if region.effective_permissions().allows(Access::Write) {
                    0x04 // CodeMutable (0x04 in Horizon OS)
                } else {
                    0x03 // CodeStatic (retail NSO .rodata segment default)
                };
                let attribute = if region.loaned() { 1 << 1 } else { 0 };
                return MemoryDescriptor {
                    base_address: region.start,
                    size: region.end - region.start,
                    state,
                    attribute,
                    permission,
                    ipc_count: 0,
                    device_count: 0,
                };
            }

            if let Some(next) = self.regions.get(i + 1) {
                if region.end <= address && address < next.start {
                    return MemoryDescriptor {
                        base_address: region.end,
                        size: next.start - region.end,
                        state: 0,
                        attribute: 0,
                        permission: 0,
                        ipc_count: 0,
                        device_count: 0,
                    };
                }
            }
        }

        let last_end = self.regions.last().unwrap().end;
        let base_address = last_end;
        let size = max_address.saturating_sub(base_address);
        MemoryDescriptor {
            base_address,
            size,
            state: 0,
            attribute: 0,
            permission: 0,
            ipc_count: 0,
            device_count: 0,
        }
    }

    pub fn set_state(&mut self, address: u64, size: usize, state: u32) -> Result<(), MemoryError> {
        if size == 0 {
            return Err(MemoryError::EmptyMapping);
        }
        let spans = self.covered(address, size, None)?;
        for &(index, _, _) in &spans {
            self.regions[index].state = Some(state);
        }
        Ok(())
    }
    /// Bytes that can still be allocated before the budget is exhausted.
    pub fn remaining_budget(&self) -> usize {
        self.budget.limit.saturating_sub(self.budget.used.get())
    }

    /// Originating allocations remain charged while any CPU/GPU view owns them.
    fn regions_changed(&mut self) {
        self.pages.clear();
        self.layout.set(self.layout.get() + 1);
    }
    /// A number that is different after every change of what is mapped where,
    /// and with which rights.
    pub fn layout(&self) -> u64 {
        self.layout.get()
    }
    /// Where the bytes of every committed region are in the memory file, in the
    /// order of their addresses. None for bytes that are not in it.
    pub fn placed(&self) -> impl Iterator<Item = Placed> + '_ {
        self.regions.iter().filter_map(|region| {
            let bytes = region.bytes.as_ref()?;
            Some(Placed {
                start: region.start,
                end: region.end,
                permissions: region.effective_permissions(),
                place: bytes.place(),
                backing: bytes.range(),
            })
        })
    }
    /// From now on [`Self::held_changes`] tells what changes.
    pub fn follow_held(&self) {
        self.budget.traps.start();
    }
    /// Where [`Self::held`] may have another answer than the last time.
    pub fn held_changes(&self) -> Vec<(BackingId, std::ops::Range<usize>)> {
        self.budget.traps.take()
    }
    /// What is held in the part of this range that the region at its start has.
    pub fn held(&self, address: u64, size: usize) -> Vec<(std::ops::Range<u64>, Held)> {
        let Some((bytes, from, length)) = self.bytes_at(address, size) else {
            return vec![];
        };
        let runs = bytes.held(from, length).into_iter();
        runs.map(|(r, held)| (address + r.start as u64..address + r.end as u64, held))
            .collect()
    }
    /// Code outside of this crate failed to access held memory. Afterwards it
    /// can do so if this returns true. Rights are not checked.
    pub fn let_through(&self, address: u64, size: usize, write: bool) -> bool {
        self.bytes_at(address, size)
            .is_some_and(|(bytes, from, length)| bytes.let_through(from, length, write))
    }
    fn bytes_at(&self, address: u64, size: usize) -> Option<(&BackingSlice, usize, usize)> {
        let at = self.regions.partition_point(|r| r.end <= address);
        let region = self.regions.get(at).filter(|r| r.start <= address)?;
        let length = (region.end - address).min(size as u64) as usize;
        let bytes = region.bytes.as_ref().filter(|_| length > 0)?;
        Some((bytes, (address - region.start) as usize, length))
    }
    pub fn resident_bytes(&self) -> usize {
        self.budget.used.get()
    }

    pub fn pin(
        &self,
        address: u64,
        size: usize,
        permissions: Permissions,
    ) -> Result<MemoryView, MemoryError> {
        if size == 0 {
            return Err(MemoryError::EmptyMapping);
        }
        let spans = self.covered(address, size, None)?;
        for &(index, _, _) in &spans {
            let region = &self.regions[index];
            if region.bytes.is_none() {
                return Err(MemoryError::NotCommitted { address });
            }
            for access in [Access::Read, Access::Write, Access::Execute] {
                if permissions.allows(access) && !region.effective_permissions().allows(access) {
                    return Err(MemoryError::PermissionDenied {
                        address: region.start.max(address),
                        access,
                    });
                }
            }
        }
        let parts = spans
            .into_iter()
            .map(|(index, offset, size)| {
                self.regions[index]
                    .bytes
                    .as_ref()
                    .expect("committed preflight")
                    .slice(offset, size)
            })
            .collect();
        Ok(MemoryView::new(parts, size, permissions))
    }
    pub fn map_alias(
        &mut self,
        address: u64,
        view: &MemoryView,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        if !view.permits(permissions) {
            return Err(MemoryError::PermissionDenied {
                address,
                access: [Access::Read, Access::Write, Access::Execute]
                    .into_iter()
                    .find(|a| permissions.allows(*a) && !view.permissions().allows(*a))
                    .expect("missing permission"),
            });
        }
        checked_end(address, view.len())?;
        let mut next = address;
        let mut pending = Vec::new();
        for span in &view.spans {
            let end = checked_end(next, span.len)?;
            pending.push(Region {
                start: next,
                end,
                bytes: Some(span.clone()),
                permissions,
                state: None,
                loan: None,
            });
            next = end;
        }
        self.append_regions(pending)
    }

    pub fn map(
        &mut self,
        start: u64,
        bytes: Vec<u8>,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        self.map_batch(vec![Mapping {
            start,
            bytes,
            permissions,
        }])
    }

    pub fn map_batch(&mut self, mappings: Vec<Mapping>) -> Result<(), MemoryError> {
        if mappings.len() > MAX_MAPPINGS.saturating_sub(self.regions.len()) {
            return Err(MemoryError::TooManyMappings);
        }
        let mut pending = Vec::new();
        for mapping in mappings {
            if mapping.bytes.is_empty() {
                return Err(MemoryError::EmptyMapping);
            }
            let end = checked_end(mapping.start, mapping.bytes.len())?;
            pending.push(Region {
                start: mapping.start,
                end,
                bytes: Some(BackingSlice::new(mapping.bytes, Rc::clone(&self.budget))?),
                permissions: mapping.permissions,
                state: None,
                loan: None,
            });
        }
        self.append_regions(pending)
    }

    fn append_regions(&mut self, pending: Vec<Region>) -> Result<(), MemoryError> {
        for new in &pending {
            if let Some(a) = &new.bytes {
                if self.regions.iter().any(|r| {
                    r.loaned()
                        && r.bytes
                            .as_ref()
                            .is_some_and(|b| loans::overlaps(a.range(), b.range()))
                }) {
                    return Err(MemoryError::LoanConflict);
                }
            }
        }
        if self.regions.len() + pending.len() > MAX_MAPPINGS {
            return Err(MemoryError::TooManyMappings);
        }
        let mut ranges: Vec<_> = self
            .regions
            .iter()
            .chain(&pending)
            .map(|r| (r.start, r.end))
            .collect();
        ranges.sort_unstable();
        if ranges.windows(2).any(|pair| pair[0].1 > pair[1].0) {
            return Err(MemoryError::OverlappingMapping);
        }
        let additional = pending
            .iter()
            .filter_map(|r| r.bytes.as_ref())
            .try_fold(0_usize, |sum, bytes| sum.checked_add(bytes.len))
            .ok_or(MemoryError::AllocationLimit)?;
        if self
            .mapped_bytes()
            .checked_add(additional)
            .is_none_or(|size| size > self.budget.limit)
        {
            return Err(MemoryError::AllocationLimit);
        }
        self.regions
            .try_reserve(pending.len())
            .map_err(|_| MemoryError::AllocationFailed)?;
        self.regions.extend(pending);
        self.regions.sort_unstable_by_key(|region| region.start);
        self.regions_changed();
        Ok(())
    }

    pub fn reserve(&mut self, address: u64, size: usize) -> Result<(), MemoryError> {
        if size == 0 {
            return Err(MemoryError::EmptyMapping);
        }
        let end = checked_end(address, size)?;
        self.append_regions(vec![Region {
            start: address,
            end,
            bytes: None,
            permissions: Permissions::NONE,
            state: Some(0x10), // Inaccessible
            loan: None,
        }])
    }

    pub fn commit(
        &mut self,
        address: u64,
        bytes: Vec<u8>,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        if bytes.is_empty() {
            return Err(MemoryError::EmptyMapping);
        }
        let end = checked_end(address, bytes.len())?;
        let spans = self.covered(address, bytes.len(), None)?;
        if spans
            .iter()
            .any(|&(index, _, _)| self.regions[index].bytes.is_some())
        {
            return Err(MemoryError::NotReserved { address });
        }
        if self
            .mapped_bytes()
            .checked_add(bytes.len())
            .is_none_or(|size| size > self.budget.limit)
        {
            return Err(MemoryError::AllocationLimit);
        }
        self.replace_range(
            address,
            end,
            Some(Region {
                start: address,
                end,
                bytes: Some(BackingSlice::new(bytes, Rc::clone(&self.budget))?),
                permissions,
                state: None,
                loan: None,
            }),
            None,
        )
    }

    pub fn protect(
        &mut self,
        address: u64,
        size: usize,
        permissions: Permissions,
    ) -> Result<(), MemoryError> {
        if size == 0 {
            return Err(MemoryError::EmptyMapping);
        }
        let end = checked_end(address, size)?;
        let spans = self.covered(address, size, None)?;
        if spans
            .iter()
            .any(|&(index, _, _)| self.regions[index].bytes.is_none())
        {
            return Err(MemoryError::NotCommitted { address });
        }
        self.replace_range(address, end, None, Some(permissions))
    }

    pub fn unmap(&mut self, address: u64, size: usize) -> Result<(), MemoryError> {
        if size == 0 {
            return Err(MemoryError::EmptyMapping);
        }
        let end = checked_end(address, size)?;
        self.covered(address, size, None)?;
        self.replace_range(address, end, None, None)
    }

    // Build a replacement before publishing it; failed checks or allocations leave mappings intact.
    fn replace_range(
        &mut self,
        start: u64,
        end: u64,
        replacement: Option<Region>,
        protect: Option<Permissions>,
    ) -> Result<(), MemoryError> {
        if self
            .regions
            .iter()
            .any(|r| r.start < end && start < r.end && r.loaned())
        {
            return Err(MemoryError::LoanConflict);
        }
        let mut result = Vec::new();
        result
            .try_reserve(self.regions.len() + 3)
            .map_err(|_| MemoryError::AllocationFailed)?;
        for region in &self.regions {
            if region.end <= start || region.start >= end {
                result.push(fragment(
                    region,
                    region.start,
                    region.end,
                    region.permissions,
                )?);
                continue;
            }
            if region.start < start {
                result.push(fragment(region, region.start, start, region.permissions)?);
            }
            if let Some(permissions) = protect {
                result.push(fragment(
                    region,
                    region.start.max(start),
                    region.end.min(end),
                    permissions,
                )?);
            }
            if region.end > end {
                result.push(fragment(region, end, region.end, region.permissions)?);
            }
        }
        if let Some(region) = replacement {
            result.push(region);
        }
        if result.len() > MAX_MAPPINGS {
            return Err(MemoryError::TooManyMappings);
        }
        let bytes = result
            .iter()
            .filter_map(|r| r.bytes.as_ref())
            .try_fold(0_usize, |sum, bytes| sum.checked_add(bytes.len))
            .ok_or(MemoryError::AllocationLimit)?;
        if bytes > self.budget.limit {
            return Err(MemoryError::AllocationLimit);
        }
        result.sort_unstable_by_key(|r| r.start);
        self.regions = result;
        self.regions_changed();
        Ok(())
    }

    fn covered(
        &self,
        address: u64,
        size: usize,
        access: Option<Access>,
    ) -> Result<Vec<(usize, usize, usize)>, MemoryError> {
        let end = checked_end(address, size)?;
        let mut cursor = address;
        let mut spans = Vec::new();
        let first = self.regions.partition_point(|r| r.end <= address);
        for (index, region) in self.regions.iter().enumerate().skip(first) {
            if cursor == end {
                break;
            }
            if region.end <= cursor {
                continue;
            }
            if region.start > cursor {
                break;
            }
            if let Some(access) = access {
                if !region.effective_permissions().allows(access) {
                    return Err(MemoryError::PermissionDenied {
                        address: cursor,
                        access,
                    });
                }
            }
            let next = end.min(region.end);
            spans.push((
                index,
                (cursor - region.start) as usize,
                (next - cursor) as usize,
            ));
            cursor = next;
        }
        if cursor != end {
            return Err(MemoryError::Unmapped {
                address: cursor,
                size: (end - cursor) as usize,
            });
        }
        Ok(spans)
    }

    pub fn check_access(
        &self,
        address: u64,
        size: usize,
        access: Access,
    ) -> Result<(), MemoryError> {
        if size == 0 {
            return Ok(());
        }
        self.covered(address, size, Some(access)).map(|_| ())
    }

    pub fn read(&self, address: u64, output: &mut [u8]) -> Result<(), MemoryError> {
        if output.is_empty() {
            return Ok(());
        }
        self.read_access(address, output, Access::Read)
    }

    fn read_access(
        &self,
        address: u64,
        output: &mut [u8],
        access: Access,
    ) -> Result<(), MemoryError> {
        if let Some((bytes, offset)) = self.locate(address, output.len(), access) {
            bytes.read(offset, output);
            return Ok(());
        }
        let spans = self.covered(address, output.len(), Some(access))?;
        let mut written = 0;
        for (index, offset, size) in spans {
            let bytes = self.regions[index]
                .bytes
                .as_ref()
                .expect("accessible region has backing");
            bytes.read(offset, &mut output[written..written + size]);
            written += size;
        }
        Ok(())
    }

    pub fn write(&mut self, address: u64, input: &[u8]) -> Result<(), MemoryError> {
        if input.is_empty() {
            return Ok(());
        }
        if self.watch.is_none() {
            if let Some((bytes, offset)) = self.locate(address, input.len(), Access::Write) {
                bytes.write(offset, input);
                return Ok(());
            }
        }
        let end = checked_end(address, input.len())?;
        if let Some((start, stop)) = self.watch {
            if address < stop && start < end {
                self.watch_hits.push(WatchHit {
                    address,
                    bytes: input.to_vec(),
                });
            }
        }
        let spans = self.covered(address, input.len(), Some(Access::Write))?;
        let mut consumed = 0;
        for (index, offset, size) in spans {
            let bytes = self.regions[index]
                .bytes
                .as_ref()
                .expect("writable region has backing");
            bytes.write(offset, &input[consumed..consumed + size]);
            consumed += size;
        }
        Ok(())
    }

    /// Installs (or clears) a debug write watchpoint over `[start, start + len)`.
    pub fn set_write_watch(&mut self, range: Option<(u64, u64)>) {
        self.watch = range.map(|(start, len)| (start, start.saturating_add(len)));
        self.watch_hits.clear();
    }

    /// Whether a debug write watchpoint is installed.
    pub fn watching(&self) -> bool {
        self.watch.is_some()
    }

    /// Drains writes recorded by the debug watchpoint since the last call.
    pub fn take_watch_hits(&mut self) -> Vec<WatchHit> {
        std::mem::take(&mut self.watch_hits)
    }

    #[inline]
    pub fn fetch_u32(&self, address: u64) -> Result<u32, MemoryError> {
        if address & 3 != 0 {
            return Err(MemoryError::UnalignedInstruction { address });
        }
        if let Some((bytes, offset)) = self.locate(address, 4, Access::Execute) {
            return Ok(u32::from_le_bytes(bytes.load(offset)));
        }
        let mut bytes = [0; 4];
        self.read_access(address, &mut bytes, Access::Execute)?;
        Ok(u32::from_le_bytes(bytes))
    }

    #[inline]
    fn read_array<const N: usize>(&self, address: u64) -> Result<[u8; N], MemoryError> {
        if let Some((bytes, offset)) = self.locate(address, N, Access::Read) {
            return Ok(bytes.load(offset));
        }
        let mut bytes = [0; N];
        self.read_access(address, &mut bytes, Access::Read)?;
        Ok(bytes)
    }

    #[inline]
    fn write_array<const N: usize>(
        &mut self,
        address: u64,
        value: [u8; N],
    ) -> Result<(), MemoryError> {
        if self.watch.is_none() {
            if let Some((bytes, offset)) = self.locate(address, N, Access::Write) {
                bytes.store(offset, value);
                return Ok(());
            }
        }
        self.write(address, &value)
    }

    #[inline]
    pub fn read_u8(&self, address: u64) -> Result<u8, MemoryError> {
        let bytes = self.read_array::<1>(address)?;
        Ok(bytes[0])
    }

    #[inline]
    pub fn read_u16(&self, address: u64) -> Result<u16, MemoryError> {
        let bytes = self.read_array::<2>(address)?;
        Ok(u16::from_le_bytes(bytes))
    }

    #[inline]
    pub fn read_u32(&self, address: u64) -> Result<u32, MemoryError> {
        let bytes = self.read_array::<4>(address)?;
        Ok(u32::from_le_bytes(bytes))
    }

    #[inline]
    pub fn read_u64(&self, address: u64) -> Result<u64, MemoryError> {
        let bytes = self.read_array::<8>(address)?;
        Ok(u64::from_le_bytes(bytes))
    }

    #[inline]
    pub fn write_u8(&mut self, address: u64, value: u8) -> Result<(), MemoryError> {
        self.write_array(address, [value])
    }

    #[inline]
    pub fn write_u16(&mut self, address: u64, value: u16) -> Result<(), MemoryError> {
        self.write_array(address, value.to_le_bytes())
    }

    #[inline]
    pub fn write_u32(&mut self, address: u64, value: u32) -> Result<(), MemoryError> {
        self.write_array(address, value.to_le_bytes())
    }

    #[inline]
    pub fn write_u64(&mut self, address: u64, value: u64) -> Result<(), MemoryError> {
        self.write_array(address, value.to_le_bytes())
    }
}

fn fragment(
    region: &Region,
    start: u64,
    end: u64,
    permissions: Permissions,
) -> Result<Region, MemoryError> {
    let bytes = if let Some(bytes) = &region.bytes {
        let size = (end - start) as usize;
        let offset = (start - region.start) as usize;
        Some(bytes.slice(offset, size))
    } else {
        None
    };
    Ok(Region {
        start,
        end,
        bytes,
        permissions,
        state: region.state,
        loan: region.loan.clone(),
    })
}

fn checked_end(start: u64, size: usize) -> Result<u64, MemoryError> {
    start
        .checked_add(u64::try_from(size).map_err(|_| MemoryError::AddressOverflow)?)
        .ok_or(MemoryError::AddressOverflow)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_view_joins_regions_of_the_same_memory() {
        let mut m = AddressSpace::default();
        let bytes = (0..0x4000).map(|i| (i >> 4) as u8).collect::<Vec<_>>();
        m.map(0x1000, bytes.clone(), Permissions::READ_WRITE)
            .unwrap();
        m.protect(0x2000, 0x1000, Permissions::READ).unwrap();
        m.map(0x5000, vec![7; 0x1000], Permissions::READ_WRITE)
            .unwrap();
        assert!(m.query(0x1000).unwrap().end == 0x2000);
        // Three regions of one backing, and then another one.
        let view = m.pin(0x1800, 0x4000, Permissions::READ).unwrap();
        let ranges: Vec<_> = view
            .backing_ranges()
            .map(|r| (r.offset, r.length))
            .collect();
        assert_eq!(ranges, [(0x800, 0x3800), (0, 0x800)]);
        let mut out = vec![0; 0x4000];
        view.read(0, &mut out).unwrap();
        assert_eq!(out[..0x3800], bytes[0x800..]);
        assert_eq!(out[0x3800..], [7; 0x800]);
        let part = view.slice(0x700, 0x3200).unwrap();
        assert_eq!(part.backing_ranges().count(), 2);
        // All of them are let go of again.
        drop((view, part));
        m.unmap(0x1000, 0x5000).unwrap();
        assert_eq!(m.resident_bytes(), 0);
    }

    #[test]
    fn little_endian_unaligned_data_access() {
        let mut memory = AddressSpace::default();
        memory
            .map(0x1000, vec![0; 16], Permissions::READ_WRITE)
            .unwrap();
        memory.write_u64(0x1001, 0x0102_0304_0506_0708).unwrap();
        assert_eq!(memory.read_u32(0x1001).unwrap(), 0x0506_0708);
        assert_eq!(memory.read_u64(0x1001).unwrap(), 0x0102_0304_0506_0708);
    }

    #[test]
    fn mapping_checks_are_not_host_pointer_arithmetic() {
        let mut memory = AddressSpace::default();
        assert_eq!(
            memory.map(0, vec![], Permissions::READ),
            Err(MemoryError::EmptyMapping)
        );
        assert_eq!(
            memory.map(u64::MAX, vec![0], Permissions::READ),
            Err(MemoryError::AddressOverflow)
        );
        memory
            .map(0x1000, vec![0; 8], Permissions::READ_WRITE)
            .unwrap();
        assert_eq!(
            memory.map(0x1007, vec![0; 8], Permissions::READ),
            Err(MemoryError::OverlappingMapping)
        );
        memory.map(0x1008, vec![0; 8], Permissions::READ).unwrap();
        assert!(matches!(
            memory.read_u64(u64::MAX),
            Err(MemoryError::AddressOverflow)
        ));
    }

    #[test]
    fn failed_write_does_not_partially_modify_guest_memory() {
        let mut memory = AddressSpace::default();
        memory
            .map(0x1000, vec![0xaa; 8], Permissions::READ_WRITE)
            .unwrap();
        assert!(memory.write_u64(0x1004, 0).is_err());
        assert_eq!(memory.read_u64(0x1000).unwrap(), 0xaaaa_aaaa_aaaa_aaaa);
    }

    #[test]
    fn read_write_execute_are_independent() {
        let mut memory = AddressSpace::default();
        memory
            .map(0x1000, vec![0; 8], Permissions::READ_WRITE)
            .unwrap();
        memory
            .map(0x2000, vec![0; 8], Permissions::EXECUTE)
            .unwrap();
        assert!(matches!(
            memory.fetch_u32(0x1000),
            Err(MemoryError::PermissionDenied {
                access: Access::Execute,
                ..
            })
        ));
        assert_eq!(memory.fetch_u32(0x2000).unwrap(), 0);
        assert!(matches!(
            memory.read_u32(0x2000),
            Err(MemoryError::PermissionDenied {
                access: Access::Read,
                ..
            })
        ));
        assert!(matches!(
            memory.write_u32(0x2000, 1),
            Err(MemoryError::PermissionDenied {
                access: Access::Write,
                ..
            })
        ));
        assert!(matches!(
            memory.fetch_u32(0x2001),
            Err(MemoryError::UnalignedInstruction { .. })
        ));
    }
}
