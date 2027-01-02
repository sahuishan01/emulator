//! Indexed meshes and their vertices in the form a device takes, kept for as
//! long as the memory they came from stays the same.
//!
//! Every read still goes to the reader of the draw, so that it is charged,
//! and compared with what the draw writes. A reader that knows the bytes to be
//! those of the last read answers with none.

use crate::{
    draw::{vertex_span, VertexSource, MAX_VERTEX_BLOCK},
    fragment_texture::{Read, Snapshot, Stamp},
    layered::note,
};
use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
    hash::Hash,
    rc::Rc,
};

/// Bytes of one of the two generations of each cache.
const MOST_BYTES: usize = 64 << 20;
/// Unused vertices between two used ones up to which both are read together.
const MAX_GAP: u32 = 64;
/// Most places a kept table may come from.
const MAX_KEPT_READS: usize = 1024;

/// The triangles of a draw.
pub(crate) struct Mesh {
    /// Of no other mesh in this process.
    id: u64,
    triangles: Vec<[u32; 3]>,
    places: OnceCell<Places>,
}
struct Places {
    /// Every vertex once, in order.
    ids: Vec<u32>,
    /// Three places in `ids` for each triangle.
    indices: Rc<[u32]>,
    /// Ranges of `ids` that are read together.
    runs: Vec<std::ops::Range<usize>>,
}
impl std::ops::Deref for Mesh {
    type Target = [[u32; 3]];
    fn deref(&self) -> &Self::Target {
        &self.triangles
    }
}
impl Mesh {
    pub fn new(triangles: Vec<[u32; 3]>) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self {
            id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            triangles,
            places: OnceCell::new(),
        }
    }
    /// Every vertex once, in order.
    pub fn ids(&self) -> &[u32] {
        &self.places().ids
    }
    /// The triangles by the places of their vertices in [`Self::ids`].
    pub fn indices(&self) -> Rc<[u32]> {
        self.places().indices.clone()
    }
    fn places(&self) -> &Places {
        self.places.get_or_init(|| {
            let all = self.triangles.as_flattened();
            let mut ids = all.to_vec();
            ids.sort_unstable();
            ids.dedup();
            let place = |id: &u32| ids.binary_search(id).unwrap_or_default() as u32;
            let first = ids.first().copied().unwrap_or(0);
            // Mostly there are no gaps.
            let dense = (ids.last()).is_none_or(|l| (l - first) as usize + 1 == ids.len());
            let indices = match dense {
                true => all.iter().map(|id| id - first).collect(),
                false => all.iter().map(place).collect(),
            };
            let mut runs = vec![];
            let mut start = 0;
            if vertex_span(all).is_none() {
                for at in 1..ids.len() {
                    if ids[at] - ids[at - 1] > MAX_GAP {
                        runs.push(start..at);
                        start = at;
                    }
                }
            }
            runs.push(start..ids.len());
            Places { ids, indices, runs }
        })
    }
}

/// Four words of every vertex.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) enum Part {
    Fixed([u32; 4]),
    /// The number of the vertex and three zeros.
    Id,
    Memory(VertexSource),
}

/// Values by key, of which those not used for a while go. Whatever was used
/// since the younger generation last filled up is still there.
struct Generations<K, V> {
    young: HashMap<K, (V, usize)>,
    old: HashMap<K, (V, usize)>,
    bytes: usize,
}
impl<K, V> Default for Generations<K, V> {
    fn default() -> Self {
        Self {
            young: HashMap::new(),
            old: HashMap::new(),
            bytes: 0,
        }
    }
}
impl<K: Hash + Eq, V> Generations<K, V> {
    fn take(&mut self, key: &K) -> Option<V> {
        if let Some((value, size)) = self.young.remove(key) {
            self.bytes -= size;
            return Some(value);
        }
        Some(self.old.remove(key)?.0)
    }
    fn put(&mut self, key: K, value: V, size: usize) {
        if size > MOST_BYTES / 4 {
            return;
        }
        if self.bytes + size > MOST_BYTES {
            self.old = std::mem::take(&mut self.young);
            self.bytes = 0;
        }
        if let Some((_, size)) = self.young.insert(key, (value, size)) {
            self.bytes -= size;
        }
        self.bytes += size;
    }
}
/// Address, size, bytes per index, base vertex, and for a strip whether its
/// first triangle is turned.
type IndexList = (u64, usize, usize, i32, Option<bool>);
type TableKey = (u64, Vec<Part>);
struct Table {
    words: Rc<[u32]>,
    /// One for each read.
    stamps: Vec<Stamp>,
}
thread_local! {
    static MESHES: RefCell<Generations<IndexList, (Stamp, Rc<Mesh>)>> = Default::default();
    static TABLES: RefCell<Generations<TableKey, Table>> = Default::default();
}

/// The mesh of an index list, which `parse` makes of its bytes.
pub(crate) fn indexed(
    list: IndexList,
    read: &Read<'_>,
    parse: impl FnOnce(&[u8]) -> Result<Vec<[u32; 3]>, &'static str>,
) -> Result<Rc<Mesh>, &'static str> {
    let known = MESHES.with_borrow_mut(|all| all.take(&list));
    let (stamp, known) = known.map_or_else(Default::default, |(s, m)| (s, Some(m)));
    let data = read(list.0, list.1, Snapshot::Kept(stamp.clone()))?;
    let mesh = match known {
        Some(mesh) if data.is_empty() => {
            note("mesh-kept");
            mesh
        }
        _ => Rc::new(Mesh::new(parse(&data)?)),
    };
    // With the places, which most of them come to need.
    let size = 256 + 28 * mesh.len();
    MESHES.with_borrow_mut(|all| all.put(list, (stamp, mesh.clone()), size));
    Ok(mesh)
}

/// The triangles of a strip, of which every other one turns the other way
/// round. `odd` tells whether the first one does.
pub(crate) fn strip(ids: &[u32], odd: bool) -> Vec<[u32; 3]> {
    let turned = (0..).map(|n| (n % 2 == 1) != odd);
    (ids.windows(3).zip(turned))
        .map(|(t, turned)| match turned {
            true => [t[0], t[2], t[1]],
            false => [t[0], t[1], t[2]],
        })
        .collect()
}
/// The mesh of a draw without indices, kept so that its vertices can be too.
pub(crate) fn array(
    launch: crate::draw::Launch,
    triangles: std::ops::Range<u32>,
) -> Result<Rc<Mesh>, &'static str> {
    if triangles.is_empty() || launch.triangles().is_none_or(|n| triangles.end > n) {
        return Err("array-count");
    }
    launch
        .first
        .checked_add(launch.count)
        .ok_or("array-vertices")?;
    let of_strip = launch.topology == 5;
    let odd = triangles.start % 2 == 1;
    let step = if of_strip { 1 } else { 3 };
    let first = launch.first + step * triangles.start;
    let count = step * triangles.len() as u32 + if of_strip { 2 } else { 0 };
    // No index has no bytes.
    let list = (first.into(), count as usize, 0, 0, of_strip.then_some(odd));
    let known = MESHES.with_borrow_mut(|all| all.take(&list));
    let (stamp, mesh) = known.unwrap_or_else(|| {
        let ids: Vec<u32> = (first..first + count).collect();
        let triangles = match of_strip {
            true => strip(&ids, odd),
            false => ids.chunks_exact(3).map(|t| [t[0], t[1], t[2]]).collect(),
        };
        (Stamp::default(), Rc::new(Mesh::new(triangles)))
    });
    let size = 256 + 28 * mesh.len();
    MESHES.with_borrow_mut(|all| all.put(list, (stamp, mesh.clone()), size));
    Ok(mesh)
}

/// Attributes of one stream, which are read together.
struct Stream {
    start: u64,
    end: u64,
    stride: u64,
}
fn streams(parts: &[Part]) -> (Vec<Stream>, Vec<usize>) {
    let mut all: Vec<Stream> = vec![];
    let of = parts.iter().map(|part| {
        let Part::Memory(source) = part else {
            return 0;
        };
        let (start, end) = (source.start, source.start + source.bytes());
        let at = all.iter().position(|s| {
            let (low, high) = (s.start.min(start), s.end.max(end));
            s.stride == source.stride && high - low <= s.stride
        });
        let at = at.unwrap_or_else(|| {
            all.push(Stream {
                start,
                end,
                stride: source.stride,
            });
            all.len() - 1
        });
        let stream = &mut all[at];
        (stream.start, stream.end) = (stream.start.min(start), stream.end.max(end));
        at
    });
    let of = of.collect();
    (all, of)
}

/// The parts of every vertex of a mesh, one vertex after the other.
pub(crate) fn table(
    mesh: &Mesh,
    parts: Vec<Part>,
    read: &Read<'_>,
) -> Result<Rc<[u32]>, &'static str> {
    let Places { ids, runs, .. } = mesh.places();
    if ids.is_empty() {
        return Err("index-vertex-count");
    }
    let (streams, stream_of) = streams(&parts);
    // Runs of vertices, each short enough for one read of any stream.
    let widest = streams.iter().map(|s| s.stride).max().unwrap_or(0);
    let most = (MAX_VERTEX_BLOCK as u64 / widest.max(1)).clamp(1, u32::MAX.into()) as u32;
    let mut pieces = vec![];
    for run in runs {
        let mut start = run.start;
        while start < run.end {
            let rest = &ids[start..run.end];
            let count = match rest[rest.len() - 1] - rest[0] < most {
                true => rest.len(),
                false => rest.partition_point(|id| id - rest[0] < most),
            };
            pieces.push(start..start + count);
            start += count;
        }
    }
    let mut ranges = Vec::with_capacity(pieces.len() * streams.len());
    for piece in &pieces {
        let (first, last) = (ids[piece.start], ids[piece.end - 1]);
        for part in &parts {
            if let Part::Memory(source) = part {
                source.vertices(first, last - first + 1)?;
            }
        }
        ranges.extend(streams.iter().map(|s| {
            let size = u64::from(last - first) * s.stride + s.end - s.start;
            (s.start + u64::from(first) * s.stride, size as usize)
        }));
    }
    let keep = ranges.len() <= MAX_KEPT_READS;
    let key = (mesh.id, parts);
    let known = TABLES.with_borrow_mut(|all| all.take(&key));
    let known = known.filter(|t| t.stamps.len() == ranges.len());
    let (words, stamps) = match known {
        Some(known) => (Some(known.words), known.stamps),
        None => {
            let new = || Stamp::default();
            (None, ranges.iter().map(|_| new()).collect())
        }
    };
    let mut data = Vec::with_capacity(ranges.len());
    for (&(address, size), stamp) in ranges.iter().zip(&stamps) {
        let kind = match keep {
            true => Snapshot::Kept(stamp.clone()),
            false => Snapshot::Vertex,
        };
        data.push(read(address, size, kind)?);
    }
    let words = match words {
        Some(words) if data.iter().all(Vec::is_empty) => {
            note("vertices-kept");
            words
        }
        _ => {
            for (data, &(address, size)) in data.iter_mut().zip(&ranges) {
                if data.is_empty() {
                    *data = read(address, size, Snapshot::Vertex)?;
                }
                if data.len() != size {
                    return Err("index-vertex-short");
                }
            }
            let stride = 4 * key.1.len();
            let mut words = vec![0; ids.len() * stride];
            for (at, part) in key.1.iter().enumerate() {
                let places = words[4 * at..].chunks_mut(stride);
                match part {
                    Part::Fixed(value) => places.for_each(|p| p[..4].copy_from_slice(value)),
                    Part::Id => places.zip(ids).for_each(|(p, id)| p[0] = *id),
                    Part::Memory(source) => {
                        let stream = stream_of[at];
                        let offset = (source.start - streams[stream].start) as usize;
                        let mut places = places;
                        for (i, piece) in pieces.iter().enumerate() {
                            let data = &data[i * streams.len() + stream][offset..];
                            source.unpack(&ids[piece.clone()], data, &mut places)?;
                        }
                    }
                }
            }
            words.into()
        }
    };
    if keep {
        let size = 256 + 4 * words.len() + 64 * stamps.len() + size_of_val(&key.1[..]);
        let table = Table {
            words: words.clone(),
            stamps,
        };
        TABLES.with_borrow_mut(|all| all.put(key, table, size));
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_mesh_is_kept_until_its_memory_changes() {
        // What a reader knows of the one place where memory changes.
        let version = Cell::new(1);
        let reads = Cell::new(0);
        let read = |_: u64, size: usize, kind: Snapshot| {
            if let Snapshot::Kept(stamp) = &kind {
                if stamp.replace(version.get()) == version.get() {
                    return Ok(vec![]);
                }
            }
            reads.set(reads.get() + 1);
            Ok::<_, &'static str>(vec![version.get() as u8; size])
        };
        let parse = |data: &[u8]| Ok(vec![[0, 1, data[0].into()]]);
        let list = (0x7000_1000, 3, 1, 0, None);
        let first = indexed(list, &read, parse).unwrap();
        let again = indexed(list, &read, |_| panic!()).unwrap();
        assert!(Rc::ptr_eq(&first, &again) && reads.get() == 1);
        // Another base is another mesh.
        let other = indexed((list.0, 3, 1, 5, None), &read, parse).unwrap();
        assert!(other.id != first.id);
        version.set(2);
        let changed = indexed(list, &read, parse).unwrap();
        assert_eq!(changed[..], [[0, 1, 2]]);
        // A failure leaves nothing behind that looks known.
        version.set(3);
        assert!(indexed(list, &read, |_| Err("no")).is_err());
        assert_eq!(indexed(list, &read, parse).unwrap()[..], [[0, 1, 3]]);

        reads.set(0);
        let parts = || vec![Part::Id, Part::Fixed([1, 2, 3, 4])];
        let none = table(&first, parts(), &read).unwrap();
        assert_eq!(none[..8], [0, 0, 0, 0, 1, 2, 3, 4]);
        assert!(Rc::ptr_eq(&none, &table(&first, parts(), &read).unwrap()));
        assert_eq!(reads.get(), 0);
    }
    #[test]
    fn what_is_not_used_goes_first() {
        let mut all = Generations::default();
        let size = MOST_BYTES / 4;
        for n in 0..20 {
            all.put(n, n, size);
            // One that is always used.
            if n == 0 {
                continue;
            }
            assert_eq!(all.take(&0), Some(0));
            all.put(0, 0, size);
            assert!(all.bytes <= MOST_BYTES);
            assert!(all.young.len() + all.old.len() <= 9);
        }
        assert_eq!(all.take(&1), None);
        all.put(1, 1, MOST_BYTES);
        assert_eq!(all.take(&1), None);
    }
}
