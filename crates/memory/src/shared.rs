//! Owned backing and capability-limited views for CPU/GPU aliases. No public
//! borrows or raw pointers escape; the reference executor is single threaded.
use crate::{
    elsewhere::{TrapLog, Traps},
    Access, MemoryError, Permissions,
};
use emulator_host_memory::Block;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_BACKING_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BackingId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BackingRange {
    pub id: BackingId,
    pub offset: usize,
    pub length: usize,
}

#[derive(Debug)]
pub(crate) struct AllocationBudget {
    pub limit: usize,
    pub used: Cell<usize>,
    /// Where new backings go while it has room.
    pub file: Option<Rc<emulator_host_memory::File>>,
    pub traps: Rc<TrapLog>,
}
#[derive(Debug)]
pub(crate) struct Backing {
    id: BackingId,
    bytes: Block,
    /// Counts writes, so decoded code can tell whether it is still current.
    version: Cell<u64>,
    budget: Rc<AllocationBudget>,
    /// Live slices (mapped regions and views) by (offset, length), counted.
    slices: RefCell<BTreeMap<(usize, usize), usize>>,
    pub(crate) traps: Traps,
}
impl Backing {
    fn register(&self, offset: usize, len: usize) {
        *self.slices.borrow_mut().entry((offset, len)).or_insert(0) += 1;
    }
    /// Store bytes that nobody is meant to notice.
    pub(crate) fn fill<'a>(&self, parts: impl Iterator<Item = (usize, &'a [u8])>) {
        for (at, part) in parts {
            self.bytes.write(at, part);
        }
        self.version.set(self.version.get().wrapping_add(1));
    }
}
impl Drop for Backing {
    fn drop(&mut self) {
        self.budget
            .used
            .set(self.budget.used.get() - self.bytes.len());
    }
}
#[derive(Debug)]
pub(crate) struct BackingSlice {
    pub(crate) backing: Rc<Backing>,
    pub(crate) offset: usize,
    pub len: usize,
}
impl Clone for BackingSlice {
    fn clone(&self) -> Self {
        self.backing.register(self.offset, self.len);
        Self {
            backing: Rc::clone(&self.backing),
            offset: self.offset,
            len: self.len,
        }
    }
}
impl Drop for BackingSlice {
    fn drop(&mut self) {
        let mut slices = self.backing.slices.borrow_mut();
        let key = (self.offset, self.len);
        let count = slices.get_mut(&key).expect("registered backing slice");
        *count -= 1;
        if *count == 0 {
            slices.remove(&key);
        }
    }
}
impl BackingSlice {
    pub fn new(bytes: Vec<u8>, budget: Rc<AllocationBudget>) -> Result<Self, MemoryError> {
        let used = budget
            .used
            .get()
            .checked_add(bytes.len())
            .filter(|n| *n <= budget.limit)
            .ok_or(MemoryError::AllocationLimit)?;
        let mut id = NEXT_BACKING_ID.load(Ordering::Relaxed);
        loop {
            let next = id.checked_add(1).ok_or(MemoryError::AllocationLimit)?;
            match NEXT_BACKING_ID.compare_exchange_weak(
                id,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(actual) => id = actual,
            }
        }
        let len = bytes.len();
        budget.used.set(used);
        // Discard spare Vec capacity so resident payload accounting matches the
        // backing allocation retained by pinned views.
        let bytes = match &budget.file {
            Some(file) => Block::file(file, bytes).unwrap_or_else(Block::heap),
            None => Block::heap(bytes),
        };
        let traps = Traps::new(len, BackingId(id), budget.traps.clone());
        let backing = Rc::new(Backing {
            id: BackingId(id),
            bytes,
            version: Cell::new(0),
            budget,
            slices: RefCell::default(),
            traps,
        });
        backing.register(0, len);
        Ok(Self {
            backing,
            offset: 0,
            len,
        })
    }
    /// Where it is in the memory file.
    pub fn place(&self) -> Option<emulator_host_memory::Place> {
        let mut place = self.backing.bytes.place()?;
        place.offset += self.offset as u64;
        Some(place)
    }
    pub fn slice(&self, offset: usize, len: usize) -> Self {
        debug_assert!(offset <= self.len && len <= self.len - offset);
        let offset = self.offset + offset;
        self.backing.register(offset, len);
        Self {
            backing: Rc::clone(&self.backing),
            offset,
            len,
        }
    }
    /// Take in `next` if it is the memory right after this.
    fn join(&mut self, next: &Self) -> bool {
        let follows =
            Rc::ptr_eq(&self.backing, &next.backing) && self.offset + self.len == next.offset;
        if follows {
            self.backing.register(self.offset, self.len + next.len);
            *self = Self {
                backing: Rc::clone(&self.backing),
                offset: self.offset,
                len: self.len + next.len,
            };
        }
        follows
    }
    pub fn read(&self, offset: usize, output: &mut [u8]) {
        let start = self.offset + offset;
        if self.backing.traps.within(start, output.len(), false) {
            self.backing.trapped(start, output.len(), false);
        }
        self.backing.bytes.read(start, output);
    }
    #[inline]
    pub fn load<const N: usize>(&self, offset: usize) -> [u8; N] {
        let start = self.offset + offset;
        if self.backing.traps.near(start, N, false) {
            self.backing.trapped(start, N, false);
        }
        self.backing.bytes.load(start)
    }
    #[inline]
    pub fn store<const N: usize>(&self, offset: usize, input: [u8; N]) {
        let start = self.offset + offset;
        if self.backing.traps.near(start, N, true) {
            self.backing.trapped(start, N, true);
        }
        self.backing.bytes.store(start, input);
        self.touch();
    }
    pub fn write(&self, offset: usize, input: &[u8]) {
        let start = self.offset + offset;
        if self.backing.traps.within(start, input.len(), true) {
            self.backing.trapped(start, input.len(), true);
        }
        self.backing.bytes.write(start, input);
        self.touch();
    }
    #[inline(always)]
    fn touch(&self) {
        let version = &self.backing.version;
        version.set(version.get().wrapping_add(1));
    }
    pub fn version(&self) -> u64 {
        self.backing.version.get()
    }
    /// Live slices of the same backing (regions and views) that overlap
    /// `range`, which must belong to this backing.
    pub(crate) fn overlapping_slices(&self, range: BackingRange) -> usize {
        debug_assert_eq!(range.id, self.backing.id);
        self.backing
            .slices
            .borrow()
            .iter()
            .filter(|&(&(offset, len), _)| {
                offset < range.offset + range.length && range.offset < offset + len
            })
            .map(|(_, count)| count)
            .sum()
    }
    pub(crate) fn range(&self) -> BackingRange {
        BackingRange {
            id: self.backing.id,
            offset: self.offset,
            length: self.len,
        }
    }
}

#[derive(Clone, Debug)]
pub struct MemoryView {
    pub(crate) spans: Vec<BackingSlice>,
    length: usize,
    permissions: Permissions,
}
impl MemoryView {
    /// Spans that follow each other in one backing become one, as mappings are
    /// often made in far smaller steps than what is read.
    pub(crate) fn new(
        mut spans: Vec<BackingSlice>,
        length: usize,
        permissions: Permissions,
    ) -> Self {
        spans.dedup_by(|next, last| last.join(next));
        Self {
            spans,
            length,
            permissions,
        }
    }
    pub fn len(&self) -> usize {
        self.length
    }
    pub fn is_empty(&self) -> bool {
        self.length == 0
    }
    pub fn permissions(&self) -> Permissions {
        self.permissions
    }
    pub fn backing_ranges(&self) -> impl DoubleEndedIterator<Item = BackingRange> + '_ {
        self.spans.iter().map(BackingSlice::range)
    }
    fn bounds(&self, offset: usize, size: usize) -> Result<(), MemoryError> {
        if offset > self.length || size > self.length - offset {
            return Err(MemoryError::ViewBounds {
                offset,
                size,
                length: self.length,
            });
        }
        Ok(())
    }
    pub(crate) fn permits(&self, permissions: Permissions) -> bool {
        [Access::Read, Access::Write, Access::Execute]
            .into_iter()
            .all(|a| !permissions.allows(a) || self.permissions.allows(a))
    }
    pub fn slice(&self, offset: usize, length: usize) -> Result<Self, MemoryError> {
        self.bounds(offset, length)?;
        if length == 0 {
            return Err(MemoryError::EmptyMapping);
        }
        let mut spans = Vec::new();
        spans
            .try_reserve(self.spans.len())
            .map_err(|_| MemoryError::AllocationFailed)?;
        let mut skip = offset;
        let mut left = length;
        for span in &self.spans {
            if skip >= span.len {
                skip -= span.len;
                continue;
            }
            let count = left.min(span.len - skip);
            spans.push(span.slice(skip, count));
            left -= count;
            skip = 0;
            if left == 0 {
                break;
            }
        }
        Ok(Self::new(spans, length, self.permissions))
    }
    pub fn read(&self, offset: usize, output: &mut [u8]) -> Result<(), MemoryError> {
        self.bounds(offset, output.len())?;
        if !self.permissions.allows(Access::Read) {
            return Err(MemoryError::PermissionDenied {
                address: offset as u64,
                access: Access::Read,
            });
        }
        let mut skip = offset;
        let mut copied = 0;
        for span in &self.spans {
            if copied == output.len() {
                break;
            }
            if skip >= span.len {
                skip -= span.len;
                continue;
            }
            let count = (output.len() - copied).min(span.len - skip);
            span.read(skip, &mut output[copied..copied + count]);
            copied += count;
            skip = 0;
        }
        Ok(())
    }
    pub fn write(&self, offset: usize, input: &[u8]) -> Result<(), MemoryError> {
        self.bounds(offset, input.len())?;
        if !self.permissions.allows(Access::Write) {
            return Err(MemoryError::PermissionDenied {
                address: offset as u64,
                access: Access::Write,
            });
        }
        let mut skip = offset;
        let mut copied = 0;
        for span in &self.spans {
            if copied == input.len() {
                break;
            }
            if skip >= span.len {
                skip -= span.len;
                continue;
            }
            let count = (input.len() - copied).min(span.len - skip);
            span.write(skip, &input[copied..copied + count]);
            copied += count;
            skip = 0;
        }
        Ok(())
    }
}
