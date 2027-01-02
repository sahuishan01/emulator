//! What a capture of vertices read, so that it need not run again.
//!
//! A game captures the same vertices with the same constants in picture after
//! picture. A vertex program only depends on what it reads, and what it reads
//! next only on what it has read so far. So a later capture can repeat the
//! recorded reads one by one: if every value is the same, so are the exports.
//! The reads really happen each time. Budgets, pins and the checks for reads
//! of something still pending therefore work as if the program had run.

use crate::{
    draw::VertexSource,
    fragment_texture::{Read, Snapshot},
    layered::{note, Exports, TriangleIds},
    words::Words,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashMap},
    rc::Rc,
    sync::Arc,
};

const MOST_CAPTURES: usize = 1024;
const MOST_BYTES: usize = 64 << 20;

#[derive(Clone, PartialEq)]
enum Seen {
    Constant(u8, u32, u32),
    Source(usize, VertexSource),
    Bytes(u64, Arc<[u8]>),
}
impl Seen {
    fn asks_like(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Constant(a, b, _), Self::Constant(c, d, _)) => (a, b) == (c, d),
            (Self::Source(a, _), Self::Source(b, _)) => a == b,
            (Self::Bytes(a, x), Self::Bytes(b, y)) => (a, x.len()) == (b, y.len()),
            _ => false,
        }
    }
    fn size(&self) -> usize {
        size_of::<Self>()
            + match self {
                Self::Bytes(_, data) => data.len(),
                _ => 0,
            }
    }
}

/// Everything a capture can read. Each thing is fetched once and recorded in
/// the order in which it was first asked for.
pub(crate) struct Inputs<'a> {
    pub ids: TriangleIds,
    pub count: u32,
    source: &'a dyn Fn(usize) -> Result<VertexSource, &'static str>,
    memory: &'a Read<'a>,
    constants: &'a dyn Fn(u8, u32) -> Option<u32>,
    peek: &'a dyn Fn(u8) -> Option<Vec<u8>>,
    sources: RefCell<HashMap<usize, VertexSource>>,
    bytes: RefCell<HashMap<(u64, usize), Arc<[u8]>>>,
    words: Words,
    seen: RefCell<Vec<Seen>>,
    /// A read failed, so this capture is not worth remembering.
    failed: Cell<bool>,
}
impl<'a> Inputs<'a> {
    pub fn new(
        ids: TriangleIds,
        count: u32,
        source: &'a dyn Fn(usize) -> Result<VertexSource, &'static str>,
        memory: &'a Read<'a>,
        constants: &'a dyn Fn(u8, u32) -> Option<u32>,
    ) -> Self {
        Self {
            ids,
            count,
            source,
            memory,
            constants,
            peek: &|_| None,
            sources: Default::default(),
            bytes: Default::default(),
            words: Default::default(),
            seen: Default::default(),
            failed: Cell::new(false),
        }
    }
    /// With a way to look at whole banks without recording or checking that.
    pub fn with_banks(self, peek: &'a dyn Fn(u8) -> Option<Vec<u8>>) -> Self {
        Self { peek, ..self }
    }
    /// The banks that were read so far, for a guess at what the rest of the
    /// capture will read. Each word of it that is used has to be confirmed
    /// with [`Self::constant`]. None if a bank can not be looked at.
    pub fn banks(&self) -> Option<BTreeMap<u8, Vec<u8>>> {
        let mut banks = BTreeMap::new();
        for seen in self.seen.borrow().iter() {
            if let Seen::Constant(bank, ..) = seen {
                if !banks.contains_key(bank) {
                    banks.insert(*bank, (self.peek)(*bank)?);
                }
            }
        }
        Some(banks)
    }
    pub fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        if let Some(word) = self.words.get(bank, offset) {
            return Some(word);
        }
        let Some(word) = (self.constants)(bank, offset) else {
            self.failed.set(true);
            return None;
        };
        self.words.insert(bank, offset, word);
        self.seen
            .borrow_mut()
            .push(Seen::Constant(bank, offset, word));
        Some(word)
    }
    /// Constants for something that is not part of the record.
    pub fn unrecorded<T>(&self, use_them: impl FnOnce(&dyn Fn(u8, u32) -> Option<u32>) -> T) -> T {
        use_them(self.constants)
    }
    pub fn bytes(
        &self,
        address: u64,
        size: usize,
        kind: Snapshot,
    ) -> Result<Arc<[u8]>, &'static str> {
        if let Some(data) = self.bytes.borrow().get(&(address, size)) {
            return Ok(data.clone());
        }
        let data: Arc<[u8]> = (self.memory)(address, size, kind)
            .inspect_err(|_| self.failed.set(true))?
            .into();
        self.bytes
            .borrow_mut()
            .insert((address, size), data.clone());
        self.seen
            .borrow_mut()
            .push(Seen::Bytes(address, data.clone()));
        Ok(data)
    }
    /// How the attribute in `slot` is stored.
    pub fn source(&self, slot: usize) -> Result<VertexSource, &'static str> {
        if let Some(source) = self.sources.borrow().get(&slot) {
            return Ok(source.clone());
        }
        let source = (self.source)(slot).inspect_err(|_| self.failed.set(true))?;
        self.sources.borrow_mut().insert(slot, source.clone());
        self.seen
            .borrow_mut()
            .push(Seen::Source(slot, source.clone()));
        Ok(source)
    }
    // The trace already contains each distinct request exactly once. Verify it
    // directly, keeping the normal memory reads, pins and budget charges. Only
    // a miss needs the per-invocation maps for the vertex interpreter.
    fn replay(&self, then: &Seen) -> Option<Seen> {
        Some(match then {
            Seen::Constant(bank, offset, _) => {
                Seen::Constant(*bank, *offset, (self.constants)(*bank, *offset)?)
            }
            Seen::Source(slot, _) => Seen::Source(*slot, (self.source)(*slot).ok()?),
            Seen::Bytes(address, data) => {
                let bytes = (self.memory)(*address, data.len(), Snapshot::Global).ok()?;
                if bytes.as_slice() == data.as_ref() {
                    return Some(then.clone());
                }
                Seen::Bytes(*address, bytes.into())
            }
        })
    }

    /// Restore the verified prefix and the first differing value. The vertex
    /// interpreter must see the new value without charging for a second read.
    fn resume(&self, prefix: &[Seen], different: Option<Seen>) {
        let mut seen = self.seen.borrow_mut();
        seen.extend_from_slice(prefix);
        seen.extend(different);
        for item in seen.iter() {
            match item {
                Seen::Constant(bank, offset, value) => {
                    self.words.insert(*bank, *offset, *value);
                }
                Seen::Source(slot, source) => {
                    self.sources.borrow_mut().insert(*slot, source.clone());
                }
                Seen::Bytes(address, bytes) => {
                    self.bytes
                        .borrow_mut()
                        .insert((*address, bytes.len()), bytes.clone());
                }
            }
        }
    }
}

struct Capture<P> {
    /// Kept alive, so nothing else can be at its address.
    program: Rc<P>,
    ids: TriangleIds,
    count: u32,
    seen: Vec<Seen>,
    exports: Rc<[Exports]>,
    size: usize,
    used: u64,
}
/// The captures of one thread. Those used longest ago go first.
pub(crate) struct Captures<P> {
    all: Vec<Capture<P>>,
    size: usize,
    clock: u64,
}
impl<P> Default for Captures<P> {
    fn default() -> Self {
        Self {
            all: vec![],
            size: 0,
            clock: 0,
        }
    }
}
impl<P> Captures<P> {
    /// Exports of an earlier capture that read just what this one would.
    /// On a miss, whatever was read to find out stays in `inputs`.
    pub fn find(&mut self, program: &Rc<P>, inputs: &Inputs) -> Option<Rc<[Exports]>> {
        let _timer = crate::layered::phase("capture-lookup");
        debug_assert!(inputs.seen.borrow().is_empty());
        let mut left: Vec<usize> = (0..self.all.len())
            .filter(|&i| {
                let c = &self.all[i];
                Rc::ptr_eq(&c.program, program)
                    && (c.ids.first, c.ids.instance, c.count)
                        == (inputs.ids.first, inputs.ids.instance, inputs.count)
            })
            .collect();
        // With the same values so far, all of them read the same thing next.
        for at in 0.. {
            let &first = left.first()?;
            let Some(then) = self.all[first].seen.get(at) else {
                let found = &mut self.all[first];
                self.clock += 1;
                found.used = self.clock;
                note("captured-known");
                return Some(found.exports.clone());
            };
            let Some(now) = inputs.replay(then) else {
                inputs.failed.set(true);
                inputs.resume(&self.all[first].seen[..at], None);
                return None;
            };
            left.retain(|&i| {
                let then = self.all[i].seen.get(at);
                debug_assert!(then.is_some_and(|t| t.asks_like(&now)));
                then == Some(&now)
            });
            if left.is_empty() {
                inputs.resume(&self.all[first].seen[..at], Some(now));
                return None;
            }
        }
        None
    }
    pub fn keep(&mut self, program: Rc<P>, inputs: &Inputs, exports: Rc<[Exports]>) {
        if inputs.failed.get() {
            return;
        }
        let seen = inputs.seen.take();
        let size = seen.iter().map(Seen::size).sum::<usize>()
            + exports.iter().map(Exports::size).sum::<usize>();
        if size > MOST_BYTES / 4 {
            return note("captured-too-large");
        }
        while self.all.len() >= MOST_CAPTURES || self.size + size > MOST_BYTES {
            let oldest = (0..self.all.len())
                .min_by_key(|&i| self.all[i].used)
                .expect("a capture to forget");
            self.size -= self.all.swap_remove(oldest).size;
        }
        self.clock += 1;
        self.size += size;
        self.all.push(Capture {
            program,
            ids: inputs.ids,
            count: inputs.count,
            seen,
            exports,
            size,
            used: self.clock,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A program that reads a constant, and memory where the constant says.
    fn capture(
        captures: &mut Captures<u8>,
        program: &Rc<u8>,
        first: u32,
        constant: Option<u32>,
        memory: &[u8],
        reads: &Cell<usize>,
    ) -> (u32, bool) {
        let source = |_| Err("no-source");
        let constants = |_, _| {
            reads.set(reads.get() + 1);
            constant
        };
        let fetch = |at: u64, size: usize, _: Snapshot| {
            reads.set(reads.get() + 1);
            Ok(memory[at as usize..at as usize + size].to_vec())
        };
        let ids = TriangleIds { first, instance: 0 };
        let inputs = Inputs::new(ids, 1, &source, &fetch, &constants);
        if let Some(known) = captures.find(program, &inputs) {
            assert!(inputs.seen.borrow().is_empty());
            assert!(inputs.bytes.borrow().is_empty());
            assert!(inputs.words.is_empty());
            return (*known[0].get(&0x80).unwrap(), true);
        }
        let at = inputs.constant(3, 8).unwrap_or(0);
        let byte = inputs.bytes(at.into(), 1, Snapshot::Global).unwrap()[0];
        let value = u32::from(byte) + 1000 * first;
        captures.keep(
            program.clone(),
            &inputs,
            [Exports::from([(0x80, value)])].into(),
        );
        (value, false)
    }

    #[test]
    fn a_capture_is_known_only_if_all_it_read_is_the_same() {
        let all = &mut Captures::default();
        let (program, other) = (Rc::new(0), Rc::new(0));
        let reads = Cell::new(0);
        let old = [7, 8, 9];
        assert_eq!(capture(all, &program, 0, Some(1), &old, &reads), (8, false));
        assert_eq!(capture(all, &program, 0, Some(2), &old, &reads), (9, false));
        reads.set(0);
        assert_eq!(capture(all, &program, 0, Some(1), &old, &reads), (8, true));
        assert_eq!(capture(all, &program, 0, Some(2), &old, &reads), (9, true));
        // It still reads everything once, and nothing of the other capture.
        assert_eq!(reads.get(), 4);
        // Memory that it did not read may change, and what it read may not.
        let new = [0, 8, 5];
        assert_eq!(capture(all, &program, 0, Some(1), &new, &reads), (8, true));
        reads.set(0);
        assert_eq!(capture(all, &program, 0, Some(2), &new, &reads), (5, false));
        assert_eq!(reads.get(), 2, "what was compared is not read again");
        assert_eq!(capture(all, &program, 0, Some(2), &old, &reads), (9, true));
        assert_eq!(capture(all, &program, 0, Some(2), &new, &reads), (5, true));
        // Other vertices, or equal code at another address.
        assert_eq!(
            capture(all, &program, 1, Some(1), &old, &reads),
            (1008, false)
        );
        assert_eq!(capture(all, &other, 0, Some(1), &old, &reads), (8, false));
        // Without an answer there is nothing to compare.
        let count = all.all.len();
        assert_eq!(capture(all, &program, 2, None, &old, &reads), (2007, false));
        assert_eq!(capture(all, &program, 2, None, &old, &reads), (2007, false));
        assert_eq!(all.all.len(), count);
    }

    #[test]
    fn a_failed_replay_retains_the_prefix_but_never_caches_partial_results() {
        let program = Rc::new(0);
        let mut all = Captures::default();
        let reads = Cell::new(0);
        assert_eq!(
            capture(&mut all, &program, 0, Some(0), &[7], &reads),
            (7, false)
        );
        let unavailable = |_, _, _| Err("unmapped");
        let constants = |_, _| {
            reads.set(reads.get() + 1);
            Some(0)
        };
        let inputs = Inputs::new(
            TriangleIds {
                first: 0,
                instance: 0,
            },
            1,
            &|_| Err("no-source"),
            &unavailable,
            &constants,
        );
        reads.set(0);
        assert!(all.find(&program, &inputs).is_none());
        assert_eq!(inputs.constant(3, 8), Some(0));
        assert_eq!(reads.get(), 1);
        all.keep(program.clone(), &inputs, Rc::from([]));
        assert_eq!(all.all.len(), 1);
        assert_eq!(
            capture(&mut all, &program, 0, Some(0), &[7], &reads),
            (7, true)
        );
    }

    #[test]
    fn the_capture_used_longest_ago_is_forgotten() {
        let all = &mut Captures::default();
        let program = Rc::new(0);
        let reads = Cell::new(0);
        let mut known = |first| capture(all, &program, first, Some(0), &[1], &reads).1;
        for first in 0..MOST_CAPTURES as u32 {
            assert!(!known(first));
        }
        assert!(known(0));
        assert!(!known(MOST_CAPTURES as u32));
        assert!(known(0));
        assert!(!known(1));
        assert_eq!(all.all.len(), MOST_CAPTURES);
        let size: usize = all.all.iter().map(|c| c.size).sum();
        assert_eq!(all.size, size);
    }
}
