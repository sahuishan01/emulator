//! Colour targets that stay on the host device while a submission is prepared.
//!
//! A draw on the device publishes its writes like every other draw, but their
//! bytes are fetched only when something reads them. The order of the prepared
//! writes decides what each reader sees, so a resident image is usable for as
//! long as no other write reached its memory after the image's own ones.
//!
//! Images outlive their submission. What memory does not have by then it owes
//! to the image, see [`emulator_memory::owe`], and it watches for writes by
//! others. A submission that is prepared may still be abandoned, so it copies
//! such an image on the device before it changes it.
use crate::{accel::HostFormat, clear::ColorClear};
use crate::{AddressSpaceId, GpuAddressSpace, GpuMemoryRange};
use emulator_memory::{BackingRange, Elsewhere, Watch};
use std::{
    cell::{Cell, OnceCell, RefCell},
    ops::Range,
    rc::{Rc, Weak},
    sync::atomic::{AtomicU64, Ordering},
};

/// More would hold device memory for targets that are unlikely to return.
const MAX_IMAGES: usize = 256;
/// Beyond this a new image takes the place of another one. A list that is too
/// short for one picture keeps nothing of use: every image goes just before its
/// next use.
const MAX_IMAGE_BYTES: usize = 768 << 20;
/// Results that memory may wait for, and the bytes of their images, which they
/// hold. One picture has far more results than any program reads back.
const MAX_OWED: usize = 1024;
const MAX_OWED_BYTES: usize = MAX_IMAGE_BYTES;
/// Address spaces whose images are kept.
const MAX_SPACES: usize = 4;

thread_local! {
    static RETIRED: RefCell<Vec<u64>> = const { RefCell::new(vec![]) };
    static LOST: Cell<bool> = const { Cell::new(false) };
    /// The images after the last submission of each address space.
    static KEPT: RefCell<Vec<(AddressSpaceId, Residents)>> = const { RefCell::new(vec![]) };
    /// Results of finished submissions that memory may not have, oldest first.
    static OWED: RefCell<Vec<Weak<DeviceRows>>> = const { RefCell::new(vec![]) };
}
/// Images that no draw will name again. A device may release them.
pub fn retired_images() -> Vec<u64> {
    RETIRED.take()
}
/// The contents of every image are gone. Bytes read from now on are not
/// meaningful, and the submission has to be prepared again without a device.
/// What memory still waits for is lost for good.
pub(crate) fn lose() {
    LOST.set(true);
    drop(KEPT.take());
    crate::accel::forget_loaded();
    for rows in OWED.take().iter().filter_map(Weak::upgrade) {
        if !rows.fetched() {
            crate::layered::note("device-lost-result");
            rows.dead.set(true);
        }
    }
}
/// Get everything from the device that memory may ask for later, and forget
/// its images.
pub(crate) fn fetch_all() {
    drop(KEPT.take());
    for rows in OWED.take().iter().filter_map(Weak::upgrade) {
        rows.fetch();
    }
}
/// Memory is about to wait for these.
pub(crate) fn owed(rows: &Rc<DeviceRows>) {
    let old = OWED.with_borrow_mut(|all| {
        all.retain(|r| r.upgrade().is_some_and(|r| !r.fetched()));
        all.push(Rc::downgrade(rows));
        // Several can be of one image, which then counts more than once.
        let bytes: usize = (all.iter())
            .filter_map(Weak::upgrade)
            .map(|r| row_bytes(&r.surface, [0, 0, r.surface.width, r.surface.height]))
            .sum();
        (all.len() > 1 && (all.len() > MAX_OWED || bytes > MAX_OWED_BYTES)).then(|| all.remove(0))
    });
    if let Some(old) = old.and_then(|r| r.upgrade()) {
        crate::layered::note("device-owed-too-much");
        old.fetch();
    }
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
    /// One that no draw writes, with texels from memory.
    pub(crate) fn loaded(format: HostFormat, size: [u32; 2]) -> Self {
        let mut new = Self::new(format, size);
        new.id |= Self::LOADED;
        new
    }
    pub(crate) fn is_loaded(&self) -> bool {
        self.id & Self::LOADED != 0
    }
    const LOADED: u64 = 1 << 62;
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
    /// Until they are fetched.
    image: RefCell<Option<Rc<HostImage>>>,
    data: OnceCell<Vec<u8>>,
    /// The device was lost after the end of their submission.
    dead: Cell<bool>,
}
impl DeviceRows {
    pub fn new(of: &Resident, region: [u32; 4], extent: &Extent) -> Self {
        Self {
            surface: of.surface,
            region,
            base: extent.base,
            span: extent.span,
            image: RefCell::new(Some(of.image.clone())),
            data: OnceCell::new(),
            dead: Cell::new(false),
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
            let [x0, y0, x1, y1] = self.region;
            crate::layered::note_text(format!(
                "device-fetched-{:x}-{}x{}",
                self.surface.format,
                x1 - x0,
                y1 - y0
            ));
            let mut stored = vec![0; self.span];
            let mut rows = vec![0; row_bytes(&self.surface, self.region)];
            let image = self.image.take();
            if let Some(image) = image.filter(|_| !lost() && !self.dead.get()) {
                match read_rows(&image, &self.surface, self.region, &mut rows) {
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

impl Elsewhere for DeviceRows {
    fn bytes(&self) -> Option<&[u8]> {
        let bytes = self.bytes();
        (!self.dead.get()).then_some(bytes)
    }
}

/// The bytes of one prepared write.
#[derive(Debug)]
pub(crate) enum Body {
    Ready(Vec<u8>),
    /// One pixel over and over.
    Repeated {
        pixel: Box<[u8]>,
        length: usize,
        bytes: OnceCell<Vec<u8>>,
    },
    Device {
        rows: Rc<DeviceRows>,
        at: Range<usize>,
    },
    /// A later write by the same image covers all of this one, and nothing
    /// read or replaced it in between.
    Superseded,
}
impl Body {
    pub fn repeated(pixel: &[u8], length: usize) -> Self {
        Self::Repeated {
            pixel: pixel.into(),
            length,
            bytes: OnceCell::new(),
        }
    }
    /// Where the bytes come from, for statistics.
    fn kind(&self) -> String {
        match self {
            Self::Ready(_) => "memory".into(),
            Self::Repeated { .. } => "clear".into(),
            Self::Device { rows, .. } => format!("image-{:x}", rows.surface.format),
            Self::Superseded => "nothing".into(),
        }
    }
    /// Does not fetch anything.
    pub fn len(&self) -> usize {
        match self {
            Self::Ready(v) => v.len(),
            Self::Repeated { length, .. } => *length,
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
    #[cfg(test)]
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
            Self::Repeated {
                pixel,
                length,
                bytes,
            } => bytes.get_or_init(|| {
                let mut all = vec![0; *length];
                crate::clear::fill_pixels(&mut all, pixel);
                all
            }),
            Self::Device { rows, at } => &rows.bytes()[at.clone()],
            Self::Superseded => &[],
        }
    }
}

/// Writes of an image that nobody may have read yet.
#[derive(Clone)]
pub(crate) struct Pending {
    pub rows: Rc<DeviceRows>,
    /// Their places in the list of prepared writes.
    pub items: Range<usize>,
}
/// Where the bytes of a surface are.
pub(crate) struct Place {
    /// Of every run of its pixels.
    pub ranges: Vec<BackingRange>,
    /// From the first to the last one with whatever is between them, if all
    /// of that is mapped.
    pub span: Option<GpuMemoryRange>,
}
#[derive(Clone)]
pub(crate) struct Resident {
    pub surface: ColorClear,
    pub image: Rc<HostImage>,
    /// Pixels that equal memory after all prepared writes.
    pub valid: Option<[u32; 4]>,
    /// No infinity was loaded, for whatever purpose. Draws add none.
    pub finite: bool,
    /// Backing memory of the whole surface, in order.
    ranges: Rc<[BackingRange]>,
    /// The smallest range with all of them, if there is one.
    bounds: Option<BackingRange>,
    /// Address, length and memory of the span of a [`Place`], and whether
    /// anything wrote to it since the last submission.
    span: Option<(u64, usize, Rc<[BackingRange]>, Watch)>,
    /// The image belongs to an earlier submission and must not change.
    shared: bool,
    /// What memory waited for when this submission began, as far as its own
    /// writes do not replace all of it.
    pub owed: Option<Rc<DeviceRows>>,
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
#[derive(Clone, Default)]
pub(crate) struct Residents {
    list: Vec<Resident>,
    clock: u64,
    /// The mappings of the address space that the ranges are from.
    version: u64,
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
    /// For statistics: one of few, and not where it is.
    fn label(&self) -> String {
        let s = &self.surface;
        format!("{:x}-{}x{}", s.format, s.width, s.height)
    }
    pub fn whole(&self) -> [u32; 4] {
        [0, 0, self.surface.width, self.surface.height]
    }
    pub fn touches(&self, r: BackingRange) -> bool {
        let near = self.bounds.is_none_or(|b| {
            b.id == r.id && r.offset < b.offset + b.length && b.offset < r.offset + r.length
        });
        near && touches(&self.ranges, r)
    }
    /// The last result that nothing fetched, and whether it is of this
    /// submission. An earlier one counts if it covers that as well.
    pub fn unfetched(&self) -> Option<([u32; 4], bool)> {
        let own = self.pending.as_ref().map(|p| &p.rows);
        let own = own.filter(|rows| !rows.fetched()).map(|r| r.region);
        let old = self.owed.as_ref().filter(|rows| !rows.fetched());
        let old = old.map(|r| r.region);
        match (own, old) {
            (Some(own), old) if !old.is_some_and(|old| contains(old, own)) => Some((own, true)),
            (_, old) => old.map(|old| (old, false)),
        }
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
    /// Those of the last submission that still equal memory.
    pub fn resume(space: &GpuAddressSpace) -> Self {
        let new = Self {
            version: space.version(),
            ..Self::default()
        };
        KEPT.with_borrow_mut(|kept| {
            let Some(at) = kept.iter().position(|k| k.0 == space.id()) else {
                return new;
            };
            let old = &mut kept[at].1;
            let moved = old.version != space.version();
            old.version = space.version();
            // An infinity may be gone by now, which only loading it can tell.
            let before = old.list.len();
            old.list.retain(|r| r.finite);
            crate::layered::add("resident-infinite".into(), before - old.list.len());
            old.list.retain(|r| {
                r.span
                    .as_ref()
                    .is_some_and(|(address, length, memory, watch)| {
                        let same = || {
                            let pin = space.pin(
                                crate::GpuVa(*address),
                                *length,
                                emulator_memory::Access::Read,
                            );
                            pin.is_ok_and(|p| p.backing_ranges().eq(memory.iter().copied()))
                        };
                        if watch.changed() {
                            crate::layered::note_text(format!("resident-written-{}", r.label()));
                            return false;
                        }
                        let same = !moved || same();
                        if !same {
                            crate::layered::note("resident-moved");
                        }
                        same
                    })
            });
            if old.list.is_empty() {
                return new;
            }
            crate::layered::add("device-resumed".into(), old.list.len());
            old.clone()
        })
    }
    /// Forget what somebody else wrote to since the submission began.
    pub fn recheck(&mut self) {
        let changed = |r: &Resident| r.span.as_ref().is_some_and(|s| s.3.changed());
        self.list.retain(|r| !changed(r));
    }
    /// Keep them for the next submission. All writes of this one are done.
    pub fn keep(mut self, space: AddressSpaceId) {
        self.list.retain(|r| {
            let keep = r.valid.is_some() && r.span.is_some();
            if !keep {
                crate::layered::note("resident-not-kept");
            }
            keep
        });
        for r in &mut self.list {
            let pending = r.pending.take().map(|p| p.rows);
            r.owed = pending.or(r.owed.take()).filter(|rows| !rows.fetched());
            r.shared = true;
            r.seen = 0;
            if let Some((.., watch)) = &mut r.span {
                watch.renew();
            }
        }
        let old = KEPT.with_borrow_mut(|kept| {
            let old = kept.iter().position(|k| k.0 == space);
            let old = old.or((kept.len() >= MAX_SPACES).then_some(0));
            let old = old.map(|at| kept.remove(at));
            if !self.list.is_empty() {
                kept.push((space, self));
            }
            old
        });
        drop(old);
    }
    /// Call before anything changes the image. `replaced` are the pixels whose
    /// old contents do not matter: if those are all, none is valid afterwards.
    pub fn own(&mut self, at: usize, replaced: Option<[u32; 4]>) -> Result<(), &'static str> {
        let r = &mut self.list[at];
        if !r.shared {
            return Ok(());
        }
        let new = Rc::new(HostImage::new(r.image.format, r.image.size));
        match r.valid {
            Some(valid) if !replaced.is_some_and(|n| contains(n, valid)) => {
                let _timer = crate::layered::phase("device-copy");
                crate::layered::note("device-copied");
                crate::accel::copy(&r.image, &new, valid)?;
            }
            _ => {
                r.valid = None;
                r.finite = true;
            }
        }
        r.image = new;
        r.shared = false;
        Ok(())
    }
    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }
    /// Forget every image that a write after its own ones reached.
    pub fn refresh<'a, I>(&mut self, writes: usize, since: impl Fn(usize) -> I)
    where
        I: Iterator<Item = (&'a Body, &'a crate::GpuMemoryRange)>,
    {
        self.list.retain_mut(|r| {
            let writer = since(r.seen)
                .filter(|(body, _)| !body.superseded())
                .find(|(_, target)| target.backing_ranges().any(|t| r.touches(t)));
            if let Some((body, _)) = writer {
                let by = body.kind();
                crate::layered::note_text(format!("resident-stale-{}-by-{by}", r.label()));
            }
            r.seen = writes;
            writer.is_none()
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
        backing: impl FnOnce(&Extent) -> Result<Place, &'static str>,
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
        let extent = Extent::new(&surface, [0, 0, size[0], size[1]])?;
        let Place { mut ranges, span } = backing(&extent)?;
        ranges.sort_unstable_by_key(|r| (r.id, r.offset));
        let mut joined: Vec<BackingRange> = vec![];
        for r in ranges {
            match joined.last_mut().filter(|l| l.id == r.id) {
                Some(l) if l.offset + l.length > r.offset => return Err("target-alias"),
                Some(l) if l.offset + l.length == r.offset => l.length += r.length,
                _ => joined.push(r),
            }
        }
        let bounds = match &joined[..] {
            [first, .., last] if first.id == last.id => Some(BackingRange {
                length: last.offset + last.length - first.offset,
                ..*first
            }),
            [one] => Some(*one),
            _ => None,
        };
        let span = span.map(|pin| {
            let address = surface.address.0 + extent.base as u64;
            let watch = Watch::new(pin.views().map(|v| v.0));
            (address, pin.len(), pin.backing_ranges().collect(), watch)
        });
        let new = Resident {
            bounds,
            span,
            shared: false,
            owed: None,
            surface,
            image: Rc::new(HostImage::new(format, size)),
            valid: None,
            finite: true,
            ranges: joined.into(),
            seen: writes,
            pending: None,
            used,
        };
        let bytes = |r: &Resident| row_bytes(&r.surface, r.whole());
        let held = self.list.iter().map(bytes).sum::<usize>();
        if self.list.is_empty()
            || self.list.len() < MAX_IMAGES && held + bytes(&new) <= MAX_IMAGE_BYTES
        {
            self.list.push(new);
            return Ok(self.list.len() - 1);
        }
        crate::layered::note("resident-evicted");
        let at = (0..self.list.len())
            .min_by_key(|&i| self.list[i].used)
            .unwrap_or(0);
        self.list[at] = new;
        Ok(at)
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
    #[cfg(test)]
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
            let why = if r.valid.is_some() { "more" } else { "new" };
            let name = format!("load-kib-{why}-{}", r.label());
            crate::layered::add(name, rows.len() >> 10);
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
    #[test]
    fn a_picture_of_many_images_keeps_all_of_them() {
        let mut all = Residents::default();
        let surface = |i: u64, size: u32| ColorClear {
            address: crate::GpuVa(i << 32),
            width: size,
            height: size,
            storage_height: size,
            pitch: size * 4,
            block_height: None,
            block_depth: 1,
            slice: 0,
            format: 0xd5,
            rect: [0, 0, size, size],
            color: [0; 4],
            mask: 15,
            encode_srgb: false,
        };
        let mut use_all = |count: u64, size| {
            for i in 1..=count {
                let place = |_: &Extent| {
                    Ok(Place {
                        ranges: vec![],
                        span: None,
                    })
                };
                let format = HostFormat::target(surface(i, size).format).unwrap();
                all.target(surface(i, size), format, 0, place).unwrap();
            }
            all.list.iter().map(|r| r.image.id).collect::<Vec<_>>()
        };
        let first = use_all(100, 16);
        assert_eq!(first.len(), 100);
        assert_eq!(first, use_all(100, 16));
        // Large ones take the places of others.
        let large = use_all(300, 2048);
        assert!(large.len() < 256, "{}", large.len());
    }
}
