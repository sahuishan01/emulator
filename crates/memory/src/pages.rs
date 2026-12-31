//! Direct-mapped lookup from guest pages to their region. It only shortcuts the
//! search: every hit still carries the rights and bounds of its region.
use crate::{shared::BackingSlice, Access, AddressSpace};
use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Bytes in one code page.
pub const CODE_PAGE: usize = PAGE;
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Identifies the exact contents of an executable page. Equal stamps mean that
/// neither the mappings nor the page's backing changed in between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodeStamp {
    generation: u64,
    version: u64,
}

const PAGE: usize = 4096;
const SLOTS: usize = 1024;

#[derive(Clone, Copy)]
struct Entry {
    page: u64,
    /// Offset of the page inside the region.
    offset: usize,
    region: u32,
    rights: u8,
}
const EMPTY: Entry = Entry {
    page: u64::MAX,
    offset: 0,
    region: 0,
    rights: 0,
};

pub(crate) struct PageCache {
    slots: Box<[Cell<Entry>; SLOTS]>,
    /// Unique to one state of one address space's mappings.
    generation: Cell<u64>,
}
impl Default for PageCache {
    fn default() -> Self {
        Self {
            slots: Box::new([const { Cell::new(EMPTY) }; SLOTS]),
            generation: Cell::new(NEXT_GENERATION.fetch_add(1, Relaxed)),
        }
    }
}
impl std::fmt::Debug for PageCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PageCache")
    }
}
impl PageCache {
    pub fn clear(&self) {
        self.slots.iter().for_each(|slot| slot.set(EMPTY));
        self.generation.set(NEXT_GENERATION.fetch_add(1, Relaxed));
    }
}

#[inline(always)]
fn right(access: Access) -> u8 {
    match access {
        Access::Read => 1,
        Access::Write => 2,
        Access::Execute => 4,
    }
}

impl AddressSpace {
    /// Backing and offset of an access inside one page. None sends the caller
    /// to the general path, which also reports the exact error.
    #[inline(always)]
    pub(crate) fn locate(
        &self,
        address: u64,
        size: usize,
        access: Access,
    ) -> Option<(&BackingSlice, usize)> {
        let page = address / PAGE as u64;
        let within = address as usize % PAGE;
        if size > PAGE - within {
            return None;
        }
        let mut entry = self.pages.slots[page as usize % SLOTS].get();
        if entry.page != page {
            entry = self.remember(page)?;
        }
        if entry.rights & right(access) == 0 {
            return None;
        }
        let bytes = self.regions[entry.region as usize].bytes.as_ref()?;
        Some((bytes, entry.offset + within))
    }

    /// Stamp of the executable page at `address`, or None when only
    /// [`AddressSpace::fetch_u32`] can decide about its instructions.
    pub fn code_stamp(&self, address: u64) -> Option<CodeStamp> {
        let page = address & !(PAGE as u64 - 1);
        let (bytes, _) = self.locate(page, PAGE, Access::Execute)?;
        Some(CodeStamp {
            generation: self.pages.generation.get(),
            version: bytes.version(),
        })
    }
    /// Contents of the executable page at `address`.
    pub fn code_page(&self, address: u64, output: &mut [u8; PAGE]) -> Option<()> {
        let page = address & !(PAGE as u64 - 1);
        let (bytes, offset) = self.locate(page, PAGE, Access::Execute)?;
        bytes.read(offset, output);
        Some(())
    }

    /// A loaned region is never remembered: its rights change when the last
    /// lease drops. An expired loan cannot come back, so it does not matter.
    #[cold]
    #[inline(never)]
    fn remember(&self, page: u64) -> Option<Entry> {
        let start = page * PAGE as u64;
        let index = self.regions.partition_point(|r| r.end <= start);
        let region = self.regions.get(index)?;
        let last = start + (PAGE as u64 - 1);
        if region.start > start || last >= region.end || region.bytes.is_none() || region.loaned() {
            return None;
        }
        let rights = [Access::Read, Access::Write, Access::Execute]
            .into_iter()
            .filter(|a| region.permissions.allows(*a))
            .fold(0, |all, a| all | right(a));
        let entry = Entry {
            page,
            offset: (start - region.start) as usize,
            region: index as u32,
            rights,
        };
        self.pages.slots[page as usize % SLOTS].set(entry);
        Some(entry)
    }
}

#[cfg(test)]
mod tests {
    use crate::{Access, AddressSpace, MemoryError, Permissions};

    #[test]
    fn remembered_pages_follow_every_mapping_change() {
        let mut m = AddressSpace::default();
        m.map(0x1000, vec![1; 0x2000], Permissions::READ_WRITE)
            .unwrap();
        m.write_u32(0x1ffe, 0x0403_0201).unwrap(); // Crosses two pages.
        assert_eq!(m.read_u32(0x1ffe), Ok(0x0403_0201));
        m.protect(0x1000, 0x1000, Permissions::READ).unwrap();
        assert_eq!(m.read_u8(0x1ffe), Ok(1));
        let denied = |address, access| Err(MemoryError::PermissionDenied { address, access });
        assert_eq!(m.write_u8(0x1000, 9), denied(0x1000, Access::Write));
        assert_eq!(
            m.fetch_u32(0x1000).map(drop),
            denied(0x1000, Access::Execute)
        );
        m.write_u8(0x2000, 9).unwrap();
        m.unmap(0x2000, 0x1000).unwrap();
        assert!(matches!(
            m.read_u8(0x2000),
            Err(MemoryError::Unmapped { .. })
        ));
        m.map(0x2000, vec![7; 0x1000], Permissions::READ).unwrap();
        assert_eq!(m.read_u8(0x2000), Ok(7));
    }

    #[test]
    fn loans_and_partial_pages_keep_exact_rights() {
        let mut m = AddressSpace::default();
        m.map(0x1000, vec![0; 0x1000], Permissions::READ_WRITE)
            .unwrap();
        m.map(0x3800, vec![5; 0x100], Permissions::READ).unwrap();
        m.write_u64(0x1000, 1).unwrap();
        let lease = m.lend(0x1000, 0x1000, Permissions::NONE).unwrap();
        assert!(m.read_u8(0x1000).is_err());
        assert!(m.write_u8(0x1000, 1).is_err());
        drop(lease);
        for value in [2, 3] {
            m.write_u64(0x1000, value).unwrap();
            assert_eq!(m.read_u64(0x1000), Ok(value));
        }
        assert_eq!(m.read_u8(0x38ff), Ok(5));
        assert!(m.read_u8(0x37ff).is_err());
        assert!(m.read_u8(0x3900).is_err());
        assert!(m.read_u64(u64::MAX - 3).is_err());
    }
}
