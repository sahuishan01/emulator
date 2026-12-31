//! Colour targets that stay on the host device while a submission is prepared.
//!
//! A draw on the device publishes its writes like every other draw, but their
//! bytes are fetched only when something reads them. The order of the prepared
//! writes decides what each reader sees, so a resident image is usable for as
//! long as no other write reached its memory after the image's own ones.
use crate::{accel::HostFormat, clear::ColorClear};
use emulator_memory::BackingRange;
use std::{
    cell::{Cell, OnceCell, RefCell},
    ops::Range,
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
};

/// More would hold device memory for targets that are unlikely to return.
const MAX_IMAGES: usize = 32;

thread_local! {
    static RETIRED: RefCell<Vec<u64>> = const { RefCell::new(vec![]) };
    static LOST: Cell<bool> = const { Cell::new(false) };
}
/// Images that no draw will name again. A device may release them.
pub fn retired_images() -> Vec<u64> {
    RETIRED.take()
}
/// The contents of every image are gone. Bytes read from now on are not
/// meaningful, and the submission has to be prepared again without a device.
pub(crate) fn lose() {
    LOST.set(true);
}
pub(crate) fn lost() -> bool {
    LOST.get()
}
pub(crate) fn take_lost() -> bool {
    LOST.take()
}

/// A colour or depth image of the device. Its first use creates it.
#[derive(Debug)]
pub struct HostImage {
    /// Never reused within the process, nor equal to a small number that a
    /// device could choose for its own textures.
    pub id: u64,
    pub format: HostFormat,
    pub size: [u32; 2],
}
impl HostImage {
    pub(crate) fn new(format: HostFormat, size: [u32; 2]) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1 << 63 | 1);
        Self {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            format,
            size,
        }
    }
}
#[cfg(test)]
impl HostImage {
    pub(crate) fn size_only(size: [u32; 2]) -> Self {
        Self::new(HostFormat::Rgba8, size)
    }
}
impl Drop for HostImage {
    fn drop(&mut self) {
        // The thread may be ending, and its device with it.
        let _ = RETIRED.try_with(|r| r.borrow_mut().push(self.id));
    }
}

/// Rows of an image as the guest stores them.
fn read_rows(
    image: &HostImage,
    surface: &ColorClear,
    region: [u32; 4],
    rows: &mut [u8],
) -> Result<(), &'static str> {
    crate::accel::read(image, region, rows)?;
    crate::depth::from_host(surface.format, rows);
    Ok(())
}

/// Where the contiguous stored bytes of a region are.
pub(crate) struct Extent {
    /// Offset in the surface and length.
    pub runs: Vec<(u64, usize)>,
    pub base: usize,
    pub span: usize,
}
impl Extent {
    pub fn new(surface: &ColorClear, region: [u32; 4]) -> Result<Self, &'static str> {
        let runs = ColorClear {
            rect: region,
            ..*surface
        }
        .runs()
        .map_err(|_| "runs")?;
        let base = runs.iter().map(|r| r.0).min().ok_or("runs")?;
        let end = runs.iter().map(|r| r.0 + r.1 as u64).max().ok_or("runs")?;
        Ok(Self {
            runs,
            base: usize::try_from(base).map_err(|_| "span")?,
            span: usize::try_from(end - base).map_err(|_| "span")?,
        })
    }
}
pub(crate) fn row_bytes(surface: &ColorClear, [x0, y0, x1, y1]: [u32; 4]) -> usize {
    ((x1 - x0) * surface.pixel_bytes()) as usize * (y1 - y0) as usize
}

/// Stored bytes of a region whose newest pixels are in an image.
#[derive(Debug)]
pub(crate) struct DeviceRows {
    pub surface: ColorClear,
    pub region: [u32; 4],
    base: usize,
    span: usize,
    image: Rc<HostImage>,
    data: OnceCell<Vec<u8>>,
}
impl DeviceRows {
    pub fn new(of: &Resident, region: [u32; 4], extent: &Extent) -> Self {
        Self {
            surface: of.surface,
            region,
            base: extent.base,
            span: extent.span,
            image: of.image.clone(),
            data: OnceCell::new(),
        }
    }
    pub fn fetch(&self) {
        self.bytes();
    }
    pub fn fetched(&self) -> bool {
        self.data.get().is_some()
    }
    /// Tiled bytes from the start of the first run. Zeros once the device is lost.
    fn bytes(&self) -> &[u8] {
        self.data.get_or_init(|| {
            let _timer = crate::layered::phase("device-fetch");
            let mut stored = vec![0; self.span];
            let mut rows = vec![0; row_bytes(&self.surface, self.region)];
            if !lost() {
                match read_rows(&self.image, &self.surface, self.region, &mut rows) {
                    Ok(()) => {
                        crate::accel::tile(
                            &self.surface,
                            self.region,
                            self.base,
                            &rows,
                            &mut stored,
                        );
                    }
                    Err(reason) => {
                        crate::layered::note_text(format!("device-lost-{reason}"));
                        lose();
                    }
                }
            }
            stored
        })
    }
}

/// The bytes of one prepared write.
#[derive(Debug)]
pub(crate) enum Body {
    Ready(Vec<u8>),
    Device {
        rows: Rc<DeviceRows>,
        at: Range<usize>,
    },
    /// A later write by the same image covers all of this one, and nothing
    /// read or replaced it in between.
    Superseded,
}
impl Body {
    /// Does not fetch anything.
    pub fn len(&self) -> usize {
        match self {
            Self::Ready(v) => v.len(),
            Self::Device { at, .. } => at.len(),
            Self::Superseded => 0,
        }
    }
    pub fn superseded(&self) -> bool {
        matches!(self, Self::Superseded)
    }
    pub fn ready_mut(&mut self) -> Option<&mut Vec<u8>> {
        match self {
            Self::Ready(v) => Some(v),
            _ => None,
        }
    }
    /// Later uses need no device.
    pub fn fetch(&self) {
        if let Self::Device { rows, .. } = self {
            rows.bytes();
        }
    }
}
impl From<Vec<u8>> for Body {
    fn from(v: Vec<u8>) -> Self {
        Self::Ready(v)
    }
}
impl FromIterator<u8> for Body {
    fn from_iter<I: IntoIterator<Item = u8>>(bytes: I) -> Self {
        Self::Ready(bytes.into_iter().collect())
    }
}
impl std::ops::Deref for Body {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Ready(v) => v,
            Self::Device { rows, at } => &rows.bytes()[at.clone()],
            Self::Superseded => &[],
        }
    }
}

/// Writes of an image that nobody may have read yet.
pub(crate) struct Pending {
    pub rows: Rc<DeviceRows>,
    /// Their places in the list of prepared writes.
    pub items: Range<usize>,
}
pub(crate) struct Resident {
    pub surface: ColorClear,
    pub image: Rc<HostImage>,
    /// Pixels that equal memory after all prepared writes.
    pub valid: Option<[u32; 4]>,
    /// No infinity was loaded, for whatever purpose. Draws add none.
    pub finite: bool,
    /// Backing memory of the whole surface, in order.
    ranges: Vec<BackingRange>,
    /// Prepared writes known not to disturb the image.
    pub seen: usize,
    pub pending: Option<Pending>,
    used: u64,
}
/// What a triangle needs to know to bind the image as a texture.
#[derive(Clone)]
pub(crate) struct View {
    pub surface: ColorClear,
    pub image: Rc<HostImage>,
}
impl std::fmt::Debug for Residents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Residents({})", self.list.len())
    }
}
#[derive(Default)]
pub(crate) struct Residents {
    list: Vec<Resident>,
    clock: u64,
}
pub(crate) fn same_storage(a: &ColorClear, b: &ColorClear) -> bool {
    let plain = |s: &ColorClear| ColorClear {
        rect: [0; 4],
        color: [0; 4],
        mask: 0,
        encode_srgb: false,
        ..*s
    };
    plain(a) == plain(b)
}
pub(crate) fn contains(outer: [u32; 4], inner: [u32; 4]) -> bool {
    outer[0] <= inner[0] && outer[1] <= inner[1] && outer[2] >= inner[2] && outer[3] >= inner[3]
}
pub(crate) fn around(a: [u32; 4], b: [u32; 4]) -> [u32; 4] {
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}
/// The parts of `outer` outside of `inner`, which lies within it.
pub(crate) fn frame(outer: [u32; 4], inner: [u32; 4]) -> impl Iterator<Item = [u32; 4]> {
    let ([x0, y0, x1, y1], [a, b, c, d]) = (outer, inner);
    [
        [x0, y0, x1, b],
        [x0, b, a, d],
        [c, b, x1, d],
        [x0, d, x1, y1],
    ]
    .into_iter()
    .filter(|r| r[0] < r[2] && r[1] < r[3])
}
fn touches(sorted: &[BackingRange], r: BackingRange) -> bool {
    // The ranges do not overlap, so only the last one that starts before the
    // end of `r` can reach it.
    let after = sorted.partition_point(|s| (s.id, s.offset) < (r.id, r.offset + r.length));
    after > 0 && {
        let s = sorted[after - 1];
        s.id == r.id && s.offset + s.length > r.offset
    }
}
impl Resident {
    pub fn whole(&self) -> [u32; 4] {
        [0, 0, self.surface.width, self.surface.height]
    }
    pub fn touches(&self, r: BackingRange) -> bool {
        touches(&self.ranges, r)
    }
    /// Whether the two have memory in common.
    pub fn meets(&self, other: &Self) -> bool {
        let (few, many) = match self.ranges.len() < other.ranges.len() {
            true => (self, other),
            false => (other, self),
        };
        few.ranges.iter().any(|&r| many.touches(r))
    }
    pub fn read(&self, region: [u32; 4], rows: &mut [u8]) -> Result<(), &'static str> {
        read_rows(&self.image, &self.surface, region, rows)
    }
}
impl Residents {
    /// Forget every image that a write after its own ones reached.
    pub fn refresh<'a, I>(&mut self, writes: usize, since: impl Fn(usize) -> I)
    where
        I: Iterator<Item = (&'a Body, &'a crate::GpuMemoryRange)>,
    {
        self.list.retain_mut(|r| {
            let clean = since(r.seen)
                .filter(|(body, _)| !body.superseded())
                .all(|(_, target)| !target.backing_ranges().any(|t| touches(&r.ranges, t)));
            r.seen = writes;
            clean
        });
    }
    pub fn views(&self) -> Vec<View> {
        let view = |r: &Resident| View {
            surface: r.surface,
            image: r.image.clone(),
        };
        self.list.iter().map(view).collect()
    }
    /// Index of the image for a target, which may be new and without contents.
    /// `backing` finds the memory of the whole surface.
    pub fn target(
        &mut self,
        surface: ColorClear,
        format: HostFormat,
        writes: usize,
        backing: impl FnOnce(&Extent) -> Result<Vec<BackingRange>, &'static str>,
    ) -> Result<usize, &'static str> {
        self.clock += 1;
        let used = self.clock;
        if let Some(at) = self
            .list
            .iter()
            .position(|r| same_storage(&r.surface, &surface))
        {
            self.list[at].used = used;
            return Ok(at);
        }
        let size = [surface.width, surface.height];
        let mut ranges = backing(&Extent::new(&surface, [0, 0, size[0], size[1]])?)?;
        ranges.sort_unstable_by_key(|r| (r.id, r.offset));
        let mut joined: Vec<BackingRange> = vec![];
        for r in ranges {
            match joined.last_mut().filter(|l| l.id == r.id) {
                Some(l) if l.offset + l.length > r.offset => return Err("target-alias"),
                Some(l) if l.offset + l.length == r.offset => l.length += r.length,
                _ => joined.push(r),
            }
        }
        let new = Resident {
            surface,
            image: Rc::new(HostImage::new(format, size)),
            valid: None,
            finite: true,
            ranges: joined,
            seen: writes,
            pending: None,
            used,
        };
        if self.list.len() < MAX_IMAGES {
            self.list.push(new);
            return Ok(self.list.len() - 1);
        }
        let at = (0..self.list.len())
            .min_by_key(|&i| self.list[i].used)
            .unwrap_or(0);
        self.list[at] = new;
        Ok(at)
    }
    pub fn holds(&self, surface: &ColorClear) -> bool {
        self.list.iter().any(|r| same_storage(&r.surface, surface))
    }
    pub fn of_image(&mut self, id: u64) -> Option<usize> {
        let at = self.list.iter().position(|r| r.image.id == id)?;
        self.clock += 1;
        self.list[at].used = self.clock;
        Some(at)
    }
    pub fn get(&self, at: usize) -> &Resident {
        &self.list[at]
    }
    pub fn get_mut(&mut self, at: usize) -> &mut Resident {
        &mut self.list[at]
    }
    pub fn forget(&mut self, at: usize) {
        self.list.remove(at);
    }
    pub fn clear(&mut self) {
        self.list.clear();
    }
    /// Make `region` valid, with what is already on the device kept. `load`
    /// returns packed rows as they are after all prepared writes.
    pub fn complete(
        &mut self,
        at: usize,
        region: [u32; 4],
        mut load: impl FnMut(&ColorClear, [u32; 4]) -> Result<Vec<u8>, &'static str>,
    ) -> Result<(), &'static str> {
        let r = &mut self.list[at];
        // An empty rectangle at the corner leaves one strip: everything.
        let [x, y, ..] = region;
        let old = r.valid.unwrap_or([x, y, x, y]);
        let all = around(old, region);
        for strip in frame(all, old) {
            let mut rows = load(&r.surface, strip)?;
            crate::depth::to_host(r.surface.format, &mut rows);
            if r.surface.format == crate::RGB11_FLOAT {
                r.finite &= crate::surface::finite(&rows);
            }
            crate::accel::upload(&r.image, strip, &rows)?;
        }
        r.valid = Some(all);
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_frame_covers_the_rest_exactly_once() {
        let outer = [2, 3, 20, 17];
        for inner in [
            [2, 3, 2, 3],
            [2, 3, 20, 17],
            [5, 6, 9, 10],
            [2, 3, 12, 9],
            [7, 3, 20, 17],
        ] {
            let mut hits = [[0; 24]; 24];
            for [x0, y0, x1, y1] in frame(outer, inner).chain([inner]) {
                (y0..y1).for_each(|y| (x0..x1).for_each(|x| hits[y as usize][x as usize] += 1));
            }
            for (y, row) in hits.iter().enumerate() {
                for (x, &n) in row.iter().enumerate() {
                    let inside = (2..20).contains(&x) && (3..17).contains(&y);
                    assert_eq!(n, i32::from(inside), "{x} {y} {inner:?}");
                }
            }
        }
    }
}
