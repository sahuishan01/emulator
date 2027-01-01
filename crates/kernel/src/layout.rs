//! Where a process finds its memory.
use crate::scheduler::{LOW_TLS_THREADS, MAX_THREADS};
use crate::{ALIAS_REGION_BASE, ALIAS_REGION_SIZE, DEFAULT_HEAP_BASE, HEAP_REGION_SIZE};
use std::ops::Range;

/// Start addresses of everything that the emulator or the kernel places, and
/// what the kernel tells the guest about its address space.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// The program's image.
    pub image: u64,
    /// The pages for thread-local data of the first threads, and of the others.
    pub tls: u64,
    pub high_tls: u64,
    /// The environment of homebrew programs.
    pub config: u64,
    /// The first thread's stack.
    pub stack: u64,
    pub heap: u64,
    pub alias: u64,
    /// The guest picks addresses in here for other stacks and for anything.
    pub stacks: Range<u64>,
    pub aslr: Range<u64>,
}
impl Default for Layout {
    /// The whole 39-bit address space.
    fn default() -> Self {
        Self {
            image: 0x10_0000,
            tls: crate::scheduler::THREAD_TLS_ARENA,
            high_tls: crate::scheduler::HIGH_TLS_ARENA,
            config: 0x7fff_0000,
            stack: 0x8000_0000,
            heap: DEFAULT_HEAP_BASE,
            alias: ALIAS_REGION_BASE,
            stacks: 0x70_0000_0000..0x70_1000_0000,
            aslr: 0x10_0000..0x7f_ff10_0000,
        }
    }
}
impl Layout {
    /// How much address space [`Self::within`] takes.
    pub const SPAN: u64 = 0x20_0000_0000;
    /// Everything in [`Self::SPAN`] bytes from `start`, for hosts that have
    /// something elsewhere. None if that is no 39-bit range of whole GiB.
    pub fn within(start: u64) -> Option<Self> {
        let end = start.checked_add(Self::SPAN)?;
        if start % (1 << 30) != 0 || end > 1 << 39 {
            return None;
        }
        let low = Self::default();
        let heap = start + low.heap;
        let stacks = (heap + HEAP_REGION_SIZE).next_multiple_of(1 << 32);
        let alias = start + 0x8_0000_0000;
        debug_assert!(alias + ALIAS_REGION_SIZE < end);
        Some(Self {
            image: start + low.image,
            tls: start + low.tls,
            high_tls: stacks + (1 << 32),
            config: start + low.config,
            stack: start + low.stack,
            heap,
            alias,
            stacks: stacks..stacks + (low.stacks.end - low.stacks.start),
            aslr: start + low.image..end,
        })
    }
    /// The 4 KiB page for the thread-local data of this thread.
    pub fn tls_page(&self, thread: usize) -> u64 {
        match thread.checked_sub(LOW_TLS_THREADS) {
            None => self.tls + thread as u64 * 4096,
            Some(high) => self.high_tls + high as u64 * 4096,
        }
    }
    /// Whether `[address, end)` has a page for any thread's local data.
    pub fn overlaps_tls(&self, address: u64, end: u64) -> bool {
        let low = self.tls + LOW_TLS_THREADS as u64 * 4096;
        let high = self.high_tls + (MAX_THREADS - LOW_TLS_THREADS) as u64 * 4096;
        (address < low && self.tls < end) || (address < high && self.high_tls < end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parts(layout: &Layout) -> Vec<Range<u64>> {
        let threads = MAX_THREADS - LOW_TLS_THREADS;
        let mut parts = vec![
            layout.image..layout.tls,
            layout.tls..layout.tls + LOW_TLS_THREADS as u64 * 4096,
            layout.config..layout.config + 4096,
            layout.stack - 4096..layout.heap,
            layout.heap..layout.heap + HEAP_REGION_SIZE,
            layout.stacks.clone(),
            layout.high_tls..layout.high_tls + threads as u64 * 4096,
            layout.alias..layout.alias + ALIAS_REGION_SIZE,
        ];
        parts.sort_by_key(|r| r.start);
        parts
    }
    #[test]
    fn nothing_overlaps_and_all_is_inside() {
        let start = 0x10_0000_0000;
        let moved = Layout::within(start).unwrap();
        for (layout, all) in [
            (Layout::default(), 0..1 << 39),
            (moved, start..start + Layout::SPAN),
        ] {
            let parts = parts(&layout);
            assert!(parts.windows(2).all(|p| p[0].end <= p[1].start));
            assert!(all.start <= parts[0].start && parts.last().unwrap().end <= all.end);
            assert!(layout.aslr.start == layout.image && layout.aslr.end <= all.end);
            for thread in [0, LOW_TLS_THREADS - 1, LOW_TLS_THREADS, MAX_THREADS - 1] {
                let page = layout.tls_page(thread);
                assert!(layout.overlaps_tls(page, page + 4096), "{thread}");
                assert!(!layout.overlaps_tls(layout.heap, layout.heap + 4096));
            }
        }
        assert_eq!(Layout::within(4096), None);
        assert_eq!(Layout::within((1 << 39) - Layout::SPAN + (1 << 30)), None);
    }
}
