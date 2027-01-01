//! Memory whose newest bytes somebody else keeps, and memory that remembers
//! whether it was written. Both are noted for whole pages, so that an access
//! has one byte to look at; the exact ranges decide what happens then.
use crate::shared::{Backing, BackingId, BackingSlice, MemoryView};
use std::{
    cell::{Cell, OnceCell, RefCell},
    ops::Range,
    rc::{Rc, Weak},
};

const PAGE: u32 = 12;
/// Some of the bytes are elsewhere.
const OWED: u8 = 1;
/// The next write is of interest.
const WATCHED: u8 = 2;

/// Keeps bytes that memory does not have yet, for instance a graphics device.
pub trait Elsewhere {
    /// Called once at most, when something is about to use them. Without an
    /// answer they are lost, and memory stays as it is.
    fn bytes(&self) -> Option<&[u8]>;
}
struct Debt {
    /// Offset in the backing, length, and place in the bytes; in order.
    parts: Vec<(usize, usize, usize)>,
    source: Rc<dyn Elsewhere>,
}
/// Whether sorted parts that do not overlap have any of these bytes.
fn touches(parts: &[(usize, usize, usize)], start: usize, end: usize) -> bool {
    // Only the last one before the end can reach it.
    let after = parts.partition_point(|p| p.0 < end);
    after > 0 && parts[after - 1].0 + parts[after - 1].1 > start
}
/// Whether they have all of these bytes.
fn covers(parts: &[(usize, usize, usize)], mut start: usize, end: usize) -> bool {
    while start < end {
        let after = parts.partition_point(|p| p.0 <= start);
        let Some(&(at, n, _)) = after.checked_sub(1).map(|i| &parts[i]) else {
            return false;
        };
        if at + n <= start {
            return false;
        }
        start = at + n;
    }
    true
}
impl Debt {
    fn touches(&self, start: usize, end: usize) -> bool {
        touches(&self.parts, start, end)
    }
    /// Whether these parts have every byte of it.
    fn covered(&self, parts: &[(usize, usize, usize)]) -> bool {
        self.parts.iter().all(|p| covers(parts, p.0, p.0 + p.1))
    }
}
impl std::fmt::Debug for Debt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Debt({} parts)", self.parts.len())
    }
}
/// What has to come through this crate first, as somebody waits for it. Code
/// that reaches the same memory in another way must be kept from that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    Nothing,
    Writes,
    Everything,
}
/// Where pages became held or free, for whoever has to know.
#[derive(Debug, Default)]
pub(crate) struct TrapLog {
    wanted: Cell<bool>,
    changes: RefCell<Vec<(BackingId, Range<usize>)>>,
}
impl TrapLog {
    pub fn start(&self) {
        self.wanted.set(true);
    }
    fn add(&self, id: BackingId, pages: Range<usize>) {
        let mut changes = self.changes.borrow_mut();
        match changes.last_mut() {
            Some((last, all))
                if *last == id && all.start <= pages.end && pages.start <= all.end =>
            {
                *all = all.start.min(pages.start)..all.end.max(pages.end);
            }
            _ => changes.push((id, pages)),
        }
    }
    /// Since the last time, as bytes of whole pages, in order and apart.
    pub fn take(&self) -> Vec<(BackingId, Range<usize>)> {
        let mut changes = self.changes.take();
        changes.sort_unstable_by_key(|(id, pages)| (*id, pages.start));
        changes.dedup_by(|(id, next), (last, all)| {
            let joined = id == last && next.start <= all.end;
            if joined {
                all.end = all.end.max(next.end);
            }
            joined
        });
        for (_, range) in &mut changes {
            *range = range.start << PAGE..range.end << PAGE;
        }
        changes
    }
}
#[derive(Debug)]
pub(crate) struct Traps {
    id: BackingId,
    log: Rc<TrapLog>,
    pages: Box<[Cell<u8>]>,
    /// None of them has a byte in common with another.
    debts: RefCell<Vec<Rc<Debt>>>,
    clock: Cell<u64>,
    /// When each page was first written after it was last watched.
    written: OnceCell<Box<[Cell<u64>]>>,
}
fn pages(start: usize, length: usize) -> Range<usize> {
    match length {
        0 => 0..0,
        _ => start >> PAGE..((start + length - 1) >> PAGE) + 1,
    }
}
impl Traps {
    pub fn new(length: usize, id: BackingId, log: Rc<TrapLog>) -> Self {
        Self {
            id,
            log,
            pages: vec![Cell::new(0); pages(0, length).len()].into(),
            debts: RefCell::default(),
            clock: Cell::new(0),
            written: OnceCell::new(),
        }
    }
    /// Whether an access to a few bytes needs [`Backing::trapped`] first.
    #[inline(always)]
    pub fn near(&self, start: usize, length: usize, write: bool) -> bool {
        let ends = self.pages[start >> PAGE].get() | self.pages[(start + length - 1) >> PAGE].get();
        ends & Self::mask(write) != 0
    }
    pub fn within(&self, start: usize, length: usize, write: bool) -> bool {
        let pages = &self.pages[pages(start, length)];
        pages.iter().any(|p| p.get() & Self::mask(write) != 0)
    }
    const fn mask(write: bool) -> u8 {
        if write {
            OWED | WATCHED
        } else {
            OWED
        }
    }
    fn mark(&self, start: usize, length: usize, flag: u8) {
        self.change(pages(start, length), |old| old | flag);
    }
    fn change(&self, all: Range<usize>, new: impl Fn(u8) -> u8) {
        let mut changed: Option<Range<usize>> = None;
        for (page, at) in self.pages[all.clone()].iter().zip(all) {
            let old = page.get();
            let new = new(old);
            if new != old {
                page.set(new);
                changed = Some(changed.map_or(at, |c| c.start)..at + 1);
            }
        }
        if let Some(changed) = changed.filter(|_| self.log.wanted.get()) {
            self.log.add(self.id, changed);
        }
    }
    /// Runs of pages, as bytes from `start` on, with what is held of them.
    fn held(&self, start: usize, length: usize) -> Vec<(Range<usize>, Held)> {
        let mut runs: Vec<(Range<usize>, Held)> = vec![];
        let all = pages(start, length);
        for (page, at) in self.pages[all.clone()].iter().zip(all) {
            let held = match page.get() {
                flags if flags & OWED != 0 => Held::Everything,
                0 => Held::Nothing,
                _ => Held::Writes,
            };
            let to = ((at + 1) << PAGE).min(start + length) - start;
            match runs.last_mut() {
                Some((run, last)) if *last == held => run.end = to,
                Some((run, _)) => {
                    let from = run.end;
                    runs.push((from..to, held));
                }
                None => runs.push((0..to, held)),
            }
        }
        runs
    }
    /// For those who watch: this was written.
    fn note(&self, start: usize, length: usize) {
        let all = pages(start, length);
        if let Some(written) = self.written.get() {
            for (page, at) in self.pages[all.clone()].iter().zip(all.clone()) {
                if page.get() & WATCHED != 0 {
                    written[at].set(self.clock.get());
                }
            }
        }
        self.change(all, |old| old & !WATCHED);
    }
    /// Take a debt off the list, whatever happens to its bytes.
    fn remove(&self, debt: &Rc<Debt>) {
        let mut debts = self.debts.borrow_mut();
        debts.retain(|d| !Rc::ptr_eq(d, debt));
        for &(start, length, _) in &debt.parts {
            self.change(pages(start, length), |old| old & !OWED);
        }
        // Another one can have bytes in the same pages.
        for other in debts.iter() {
            for &(start, length, _) in &other.parts {
                self.mark(start, length, OWED);
            }
        }
    }
}
impl BackingSlice {
    /// What is held of these bytes, in runs that start at `from`.
    pub(crate) fn held(&self, from: usize, length: usize) -> Vec<(Range<usize>, Held)> {
        self.backing.traps.held(self.offset + from, length)
    }
    /// Let an access through that happens outside of this crate. Returns
    /// whether something was held.
    pub(crate) fn let_through(&self, from: usize, length: usize, write: bool) -> bool {
        let start = self.offset + from;
        let held = self.backing.traps.within(start, length, write);
        if held {
            self.backing.trapped(start, length, write);
        }
        held
    }
}
impl Backing {
    /// Before an access: fetch what it would miss, and note a write.
    #[cold]
    #[inline(never)]
    pub(crate) fn trapped(&self, start: usize, length: usize, write: bool) {
        let traps = &self.traps;
        let all = &traps.pages[pages(start, length)];
        if all.iter().any(|p| p.get() & OWED != 0) {
            loop {
                let debts = traps.debts.borrow();
                let next = debts.iter().find(|d| d.touches(start, start + length));
                let Some(debt) = next.cloned() else { break };
                drop(debts);
                self.settle(&debt);
            }
        }
        if write {
            traps.note(start, length);
        }
    }
    fn settle(&self, debt: &Rc<Debt>) {
        self.traps.remove(debt);
        // This may take long and use other memory.
        let Some(bytes) = debt.source.bytes() else {
            return;
        };
        self.fill(
            debt.parts
                .iter()
                .map(|&(to, n, from)| (to, &bytes[from..from + n])),
        );
    }
    fn owe(&self, debt: Debt) {
        let debt = Rc::new(debt);
        loop {
            let debts = self.traps.debts.borrow();
            let meets = |d: &&Rc<Debt>| {
                let (few, many) = match d.parts.len() < debt.parts.len() {
                    true => (&***d, &*debt),
                    false => (&*debt, &***d),
                };
                few.parts.iter().any(|p| many.touches(p.0, p.0 + p.1))
            };
            let Some(old) = debts.iter().find(meets).cloned() else {
                break;
            };
            drop(debts);
            match old.covered(&debt.parts) {
                true => self.traps.remove(&old),
                false => self.settle(&old),
            }
        }
        for &(start, length, _) in &debt.parts {
            self.traps.note(start, length);
            self.traps.mark(start, length, OWED);
        }
        self.traps.debts.borrow_mut().push(debt);
    }
}
type Parts = Vec<(usize, usize, usize)>;
/// Offset, length and place of every span, for each backing.
fn by_backing<'a>(
    views: impl IntoIterator<Item = (&'a MemoryView, usize)>,
    wanted: impl Fn(&Backing) -> bool,
) -> Vec<(Rc<Backing>, Parts)> {
    let mut all: Vec<(Rc<Backing>, Parts)> = vec![];
    for (view, mut at) in views {
        for span in &view.spans {
            if wanted(&span.backing) {
                // Most often it is that of the span before.
                let i = match all.iter().rposition(|d| Rc::ptr_eq(&d.0, &span.backing)) {
                    Some(i) => i,
                    None => {
                        all.push((span.backing.clone(), vec![]));
                        all.len() - 1
                    }
                };
                all[i].1.push((span.offset, span.len, at));
            }
            at += span.len;
        }
    }
    for (_, parts) in &mut all {
        parts.sort_unstable();
    }
    all
}
/// The bytes of the views are from now on those of `source` at these places.
/// The views must not overlap, and whoever calls has checked that they may be
/// written.
pub fn owe<'a>(
    parts: impl IntoIterator<Item = (&'a MemoryView, usize)>,
    source: &Rc<dyn Elsewhere>,
) {
    for (backing, mut parts) in by_backing(parts, |_| true) {
        parts.dedup_by(|next, last| {
            let joined = last.0 + last.1 == next.0 && last.2 + last.1 == next.2;
            if joined {
                last.1 += next.1;
            }
            joined
        });
        backing.owe(Debt {
            parts,
            source: source.clone(),
        });
    }
}
/// All of the views are about to be written, and nothing reads them before.
/// So what is elsewhere and lies within them need not be fetched.
pub fn release<'a>(views: impl IntoIterator<Item = &'a MemoryView>) {
    let views = views.into_iter().map(|v| (v, 0));
    for (backing, mut parts) in by_backing(views, |b| !b.traps.debts.borrow().is_empty()) {
        parts.dedup_by(|next, last| {
            let joined = last.0 + last.1 >= next.0;
            if joined {
                last.1 = last.1.max(next.0 + next.1 - last.0);
            }
            joined
        });
        let debts = backing.traps.debts.borrow().clone();
        for debt in debts.iter().filter(|d| d.covered(&parts)) {
            backing.traps.remove(debt);
        }
    }
}

/// Tells whether memory was written after a moment, without keeping it alive.
#[derive(Clone, Debug)]
pub struct Watch {
    parts: Vec<Watched>,
}
#[derive(Clone, Debug)]
struct Watched {
    backing: Weak<Backing>,
    offset: usize,
    length: usize,
    since: u64,
}
impl Watch {
    /// Start now.
    pub fn new<'a>(views: impl IntoIterator<Item = &'a MemoryView>) -> Self {
        let mut parts: Vec<Watched> = vec![];
        for span in views.into_iter().flat_map(|v| &v.spans) {
            let backing = Rc::downgrade(&span.backing);
            match parts.last_mut() {
                Some(l) if l.backing.ptr_eq(&backing) && l.offset + l.length == span.offset => {
                    l.length += span.len;
                }
                _ => parts.push(Watched {
                    backing,
                    offset: span.offset,
                    length: span.len,
                    since: 0,
                }),
            }
        }
        let mut watch = Self { parts };
        watch.renew();
        watch
    }
    /// Forget every write until now.
    pub fn renew(&mut self) {
        for part in &mut self.parts {
            let Some(backing) = part.backing.upgrade() else {
                continue;
            };
            let traps = &backing.traps;
            let count = traps.pages.len();
            traps
                .written
                .get_or_init(|| vec![Cell::new(0); count].into());
            traps.clock.set(traps.clock.get() + 1);
            part.since = traps.clock.get();
            traps.mark(part.offset, part.length, WATCHED);
        }
    }
    /// Whether something wrote to one of the pages, or the memory is gone.
    pub fn changed(&self) -> bool {
        self.parts.iter().any(|part| {
            let Some(backing) = part.backing.upgrade() else {
                return true;
            };
            let written = backing.traps.written.get();
            written.is_none_or(|w| {
                let mut pages = w[pages(part.offset, part.length)].iter();
                pages.any(|t| t.get() >= part.since)
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AddressSpace, Permissions};

    struct Kept {
        bytes: Vec<u8>,
        asked: Cell<u32>,
    }
    impl Elsewhere for Kept {
        fn bytes(&self) -> Option<&[u8]> {
            self.asked.set(self.asked.get() + 1);
            (!self.bytes.is_empty()).then_some(&self.bytes)
        }
    }
    fn kept(bytes: Vec<u8>) -> (Rc<Kept>, Rc<dyn Elsewhere>) {
        let asked = Cell::new(0);
        let kept = Rc::new(Kept { bytes, asked });
        (kept.clone(), kept)
    }
    const AT: u64 = 0x1_0000;
    fn memory() -> AddressSpace {
        let mut m = AddressSpace::default();
        m.map(AT, vec![1; 0x6000], Permissions::READ_WRITE).unwrap();
        m
    }
    fn view(m: &AddressSpace, offset: u64, length: usize) -> MemoryView {
        m.pin(AT + offset, length, Permissions::READ_WRITE).unwrap()
    }

    #[test]
    fn bytes_come_when_they_are_read_and_only_then() {
        let mut m = memory();
        let (kept, source) = kept((0..=255).collect());
        let parts = [view(&m, 0x1ff0, 32), view(&m, 0x3000, 16)];
        owe([(&parts[0], 16), (&parts[1], 100)], &source);
        // The same pages, but other bytes.
        assert_eq!(m.read_u8(AT + 0x1fef), Ok(1));
        assert_eq!(m.read_u8(AT + 0x3010), Ok(1));
        m.write_u8(AT + 0x3011, 9).unwrap();
        assert_eq!(kept.asked.get(), 0);
        // A write in the middle keeps what is around it.
        m.write_u8(AT + 0x2000, 7).unwrap();
        assert_eq!(kept.asked.get(), 1);
        assert_eq!(m.read_u8(AT + 0x1fff), Ok(31));
        assert_eq!(m.read_u8(AT + 0x2000), Ok(7));
        assert_eq!(m.read_u8(AT + 0x2001), Ok(33));
        assert_eq!(m.read_u8(AT + 0x300f), Ok(115));
        assert_eq!(m.read_u8(AT + 0x3011), Ok(9));
        assert_eq!(kept.asked.get(), 1);
    }
    #[test]
    fn newer_bytes_replace_older_ones() {
        let m = memory();
        let (old, old_source) = kept(vec![2; 64]);
        let (new, new_source) = kept(vec![3; 64]);
        let (part, part_source) = kept(vec![4; 64]);
        owe([(&view(&m, 0x100, 32), 0)], &old_source);
        owe([(&view(&m, 0xf0, 64), 0)], &new_source);
        // All of the old ones are covered.
        owe([(&view(&m, 0x100, 8), 0)], &part_source);
        assert_eq!((old.asked.get(), new.asked.get()), (0, 1));
        let mut out = [0; 66];
        view(&m, 0xef, 66).read(0, &mut out).unwrap();
        let mut expected = [3; 66];
        (expected[0], expected[65]) = (1, 1);
        expected[17..25].fill(4);
        assert_eq!(out, expected);
        assert_eq!(part.asked.get(), 1);
    }
    #[test]
    fn lost_and_released_bytes_leave_memory_as_it_was() {
        let m = memory();
        let (lost, lost_source) = kept(vec![]);
        owe([(&view(&m, 0, 64), 0)], &lost_source);
        assert_eq!(m.read_u8(AT + 5), Ok(1));
        assert_eq!(lost.asked.get(), 1);
        let (gone, gone_source) = kept(vec![5; 64]);
        let place = view(&m, 0x2000, 64);
        owe([(&place, 0)], &gone_source);
        // Not all of it, so that it is still missed.
        release([&view(&m, 0x2000, 40), &view(&m, 0x2020, 31)]);
        assert!(!place.spans[0].backing.traps.debts.borrow().is_empty());
        release([&view(&m, 0x2000, 40), &view(&m, 0x2020, 32)]);
        assert_eq!(m.read_u8(AT + 0x2005), Ok(1));
        assert_eq!(gone.asked.get(), 0);
    }
    #[test]
    fn a_watch_sees_writes_but_not_reads_or_fetches() {
        let mut m = memory();
        let place = view(&m, 0x1000, 0x2000);
        let mut watch = Watch::new([&place]);
        let other = Watch::new([&view(&m, 0x4000, 0x1000)]);
        let (_, source) = kept(vec![6; 64]);
        owe([(&view(&m, 0x1000, 64), 0)], &source);
        // It has new bytes, even if nobody has seen them.
        assert!(watch.changed());
        watch.renew();
        assert_eq!(m.read_u8(AT + 0x1000), Ok(6));
        m.write_u8(AT + 0xfff, 1).unwrap();
        m.write_u8(AT + 0x3000, 1).unwrap();
        assert!(!watch.changed());
        let second = watch.clone();
        m.write_u8(AT + 0x2fff, 1).unwrap();
        assert!(watch.changed() && second.changed());
        watch.renew();
        assert!(!watch.changed() && second.changed());
        place.write(8, &[1]).unwrap();
        assert!(watch.changed() && !other.changed());
        drop(place);
        drop(m);
        assert!(other.changed());
    }
}
