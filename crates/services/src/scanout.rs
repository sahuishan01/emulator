//! Resolve committed NVMap allocations for fence-ordered VI presentation.
//! Wire layout references: switchbrew/libnx nx/include/switch/{nvidia/graphic_buffer,
//! display/buffer_producer}.h. The flattened header omits NativeHandle.
use crate::{binder::QueuedFrame, nvmap::NvMap};
use emulator_memory::MemoryView;
use std::{
    cell::RefCell,
    collections::VecDeque,
    rc::{Rc, Weak},
};

/// Called after IPC preflight and all producer fences, including resolution
/// errors. Implementations must propagate errors and cannot re-enter the guest.
pub trait DisplayBackend: std::fmt::Debug {
    fn present(&self, image: Result<DisplayImage, &'static str>) -> Result<(), String>;
}

#[derive(Debug)]
pub struct DisplayImage {
    pub width: u32,
    pub height: u32,
    pub bgra: bool,
    pub pixels: Vec<u8>,
}

#[derive(Debug, Default)]
pub(crate) struct Published {
    pub maps: NvMap,
    pub completed: Vec<u32>,
}
type Client = Weak<RefCell<Published>>;

#[derive(Debug)]
pub(crate) struct Waiting {
    frame: QueuedFrame,
    owner: Client,
    view: MemoryView,
}

/// Shared by the application layer and the session's post-IPC pump.
#[derive(Clone, Debug)]
pub struct Display {
    backend: Rc<dyn DisplayBackend>,
    clients: Rc<RefCell<Vec<Client>>>,
    pending: Rc<RefCell<VecDeque<Waiting>>>,
    starved: Rc<std::cell::Cell<u64>>,
    release: Rc<RefCell<Rc<std::cell::Cell<bool>>>>,
}

impl Display {
    pub(crate) fn new(backend: Rc<dyn DisplayBackend>) -> Self {
        Self {
            backend,
            clients: Rc::default(),
            starved: Rc::default(),
            release: Rc::default(),
            pending: Rc::new(RefCell::new(VecDeque::with_capacity(
                crate::binder::NUM_BUFFER_SLOTS,
            ))),
        }
    }
    pub(crate) fn register(&self) -> Rc<RefCell<Published>> {
        let table = Rc::default();
        let mut clients = self.clients.borrow_mut();
        clients.retain(|c| c.strong_count() != 0);
        clients.push(Rc::downgrade(&table));
        table
    }
    fn lookup(&self, id: u32) -> Result<(MemoryView, Vec<u32>, Client), &'static str> {
        let clients = self.clients.borrow();
        let mut views = clients
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|table| {
                let client = table.borrow();
                Some((
                    client.maps.imported_view(id).ok()?,
                    client.completed.clone(),
                    Rc::downgrade(&table),
                ))
            });
        let view = views.next().ok_or("VI missing NVMap allocation")?;
        if views.next().is_some() {
            return Err("VI ambiguous NVMap ID");
        }
        Ok(view)
    }
    pub fn blocked_dequeues(&self) -> u64 {
        self.starved.get()
    }
    pub(crate) fn release_signal(&self) -> Rc<std::cell::Cell<bool>> {
        self.starved.set(self.starved.get().saturating_add(1));
        self.release.borrow().clone()
    }
    pub fn waiting(&self) -> usize {
        self.pending.borrow().len()
    }
    pub(crate) fn held(&self, slot: usize) -> bool {
        self.pending
            .borrow()
            .iter()
            .any(|item| item.frame.slot == slot)
    }
    fn deliver(&self, image: Result<DisplayImage, &'static str>) -> Result<(), String> {
        let error = image.as_ref().err().copied();
        self.backend.present(image)?;
        error.map_or(Ok(()), |reason| Err(reason.into()))
    }
    // Called only from complete(), after reply/handle/alias preflight.
    pub(crate) fn prepare(&self, frame: &QueuedFrame) -> Result<Option<Waiting>, String> {
        if self.held(frame.slot) || self.waiting() >= crate::binder::NUM_BUFFER_SLOTS {
            return Err("VI slot still pending".into());
        }
        let mut binding = None;
        let image = resolve(frame, self.waiting() != 0, |id| {
            let (view, points, owner) = self.lookup(id)?;
            binding = Some((owner, view.clone()));
            Ok((view, points))
        });
        match image {
            Ok(None) => {
                let (owner, view) = binding.expect("validated allocation");
                Ok(Some(Waiting {
                    frame: frame.clone(),
                    owner,
                    view,
                }))
            }
            Ok(Some(image)) => self.deliver(Ok(image)).map(|()| None),
            Err(error) => self.deliver(Err(error)).map(|()| None),
        }
    }
    // Capacity and ownership checked at preflight. No allocation or host callback.
    pub(crate) fn enqueue(&self, item: Waiting) {
        self.pending.borrow_mut().push_back(item);
    }

    /// Poll after committed IPC, outside the kernel's infallible commit.
    /// Keep the original backing pinned. Never re-resolve a reused handle.
    pub fn drain_ready(&self) -> Result<(), String> {
        loop {
            let result = {
                let pending = self.pending.borrow();
                let Some(item) = pending.front() else {
                    return Ok(());
                };
                resolve(&item.frame, false, |_| {
                    let table = item
                        .owner
                        .upgrade()
                        .ok_or("VI producer closed with pending frame")?;
                    let points = table.borrow().completed.clone();
                    Ok((item.view.clone(), points))
                })
            };
            let image = match result {
                Ok(None) => return Ok(()),
                Ok(Some(image)) => Ok(image),
                Err(reason) => Err(reason),
            };
            self.pending.borrow_mut().pop_front();
            self.deliver(image)?;
            // Wake every waiter for this generation. Contenders recheck
            // slot ownership and can park on the next generation.
            self.release.take().set(true);
        }
    }
}

#[cfg(test)]
fn decode(
    frame: &QueuedFrame,
    lookup: impl FnOnce(u32) -> Result<(MemoryView, Vec<u32>), &'static str>,
) -> Result<DisplayImage, &'static str> {
    resolve(frame, false, lookup)?.ok_or("VI pending producer fence")
}

fn resolve(
    frame: &QueuedFrame,
    mut waiting: bool,
    lookup: impl FnOnce(u32) -> Result<(MemoryView, Vec<u32>), &'static str>,
) -> Result<Option<DisplayImage>, &'static str> {
    let b = &frame.buffer;
    // 10 GBFR words plus 81 native integers (three 88-byte surface records).
    if b.raw.len() != 91 * 4 {
        return Err("VI invalid graphic buffer length");
    }
    let word = |i: usize| u32::from_le_bytes(b.raw[i * 4..i * 4 + 4].try_into().unwrap());
    if word(0) != 0x47424652
        || word(8) != 0
        || word(9) != 81
        || word(13) != 0xdaffcaff
        || word(21) != 1
    {
        return Err("VI unsupported native handle");
    }
    let (w, h, s) = (b.width, b.height, b.stride);
    if !(1..=4096).contains(&w)
        || !(1..=4096).contains(&h)
        || !(w..=4096).contains(&s)
        || (word(19), word(23), word(24), word(28)) != (s, w, h, s * 4)
    {
        return Err("VI invalid geometry or pitch");
    }
    let color = word(25) as u64 | ((word(26) as u64) << 32);
    let bgra = match (b.format, word(17), word(18), color) {
        (1, 1, 1, 0x0100532120) => false,
        (5, 5, 5, 0x0100d12120) => true,
        _ => return Err("VI unsupported pixel format"),
    };
    if word(33) != 0 {
        return Err("VI interlaced or invalid scan");
    }
    if word(34) != 0 {
        return Err("VI second field offset");
    }
    // NvRmSurfaceFlags::SIZE_VALIDATED is an allocator annotation. Never
    // trust it in place of the pitch, size, offset and backing checks below.
    if word(35) != 0 || word(36) & !0x8000_0000 != 0 {
        return Err("VI unsupported plane flags");
    }
    if (39..45).any(|i| word(i) != 0) {
        return Err("VI auxiliary metadata");
    }
    let arg = |i: usize| u32::from_le_bytes(frame.input[i * 4..i * 4 + 4].try_into().unwrap());
    if arg(12) > 4 {
        return Err("VI invalid fence count");
    }
    let transform = arg(8);
    // BufferQueueProducer assigns the item transform from transform alone.
    // stickyTransform is producer bookkeeping, never an image operation.
    if transform & !7 != 0 {
        return Err("VI transform unsupported");
    }
    let [left, top, right, bottom] = match [arg(3), arg(4), arg(5), arg(6)] {
        [0, 0, 0, 0] => [0, 0, w, h],
        rect => rect,
    };
    if right > w || bottom > h || left >= right || top >= bottom {
        return Err("VI invalid crop");
    }
    let pitch = s as usize * 4;
    let block_rows = match (word(27), word(31), word(32)) {
        (1, 0, 0) => 1,
        (3, 0xfe, log @ 0..=5) if pitch % 64 == 0 => 8usize << log,
        _ => return Err("VI unsupported surface layout"),
    };
    // All multipliers bounded above. Validate even cropped-away storage.
    let required = pitch * (h as usize).next_multiple_of(block_rows);
    let offset = word(30) as usize;
    let size = word(37) as usize;
    let (view, completed) = lookup(word(11))?;
    for i in 0..arg(12) as usize {
        let id = arg(13 + 2 * i);
        let threshold = arg(14 + 2 * i);
        let current = completed
            .get(id.wrapping_sub(1) as usize)
            .ok_or("VI unknown producer syncpoint")?;
        if current.wrapping_sub(threshold) >= 1 << 31 {
            waiting = true;
        }
    }
    if word(38) != 0
        || size < required
        || size > word(20) as usize
        || offset % 4 != 0
        || offset.checked_add(size).is_none_or(|end| end > view.len())
    {
        return Err("VI invalid plane range");
    }
    if waiting {
        return Ok(None);
    }
    let (width, height) = (right - left, bottom - top);
    let row = width as usize * 4;
    let mut pixels = vec![0; row * height as usize];
    let mut block = vec![
        0;
        if block_rows > 1 {
            pitch * block_rows
        } else {
            0
        }
    ];
    for line in 0..height as usize {
        let dest = if transform & 2 != 0 {
            height as usize - 1 - line
        } else {
            line
        };
        let out = &mut pixels[dest * row..(dest + 1) * row];
        let y = top as usize + line;
        let x = left as usize * 4;
        if block_rows == 1 {
            view.read(offset + y * pitch + x, out)
                .map_err(|_| "VI row read failed")?;
            continue;
        }
        // One block row at a time. GOB order within a 64x8 byte tile
        // interleaves x[5], y[2:1], x[4], y[0], x[3:0].
        if line == 0 || y % block_rows == 0 {
            view.read(offset + (y / block_rows) * block_rows * pitch, &mut block)
                .map_err(|_| "VI tile read failed")?;
        }
        let base = (y % block_rows / 8) * 512 + (y & 6) * 32 + (y & 1) * 16;
        let mut done = 0;
        while done < row {
            let pos = x + done;
            let src =
                base + (pos / 64) * 64 * block_rows + (pos & 32) * 8 + (pos & 16) * 2 + (pos & 15);
            let n = (16 - (pos & 15)).min(row - done);
            out[done..done + n].copy_from_slice(&block[src..src + n]);
            done += n;
        }
    }
    if transform & 1 != 0 {
        for line in pixels.chunks_exact_mut(row) {
            for x in 0..width as usize / 2 {
                for c in 0..4 {
                    line.swap(x * 4 + c, row - 4 - x * 4 + c);
                }
            }
        }
    }
    // Native window ROT_90 is clockwise, after any source-axis flips.
    let (width, height) = if transform & 4 != 0 {
        let mut rotated = vec![0; pixels.len()];
        for (index, pixel) in pixels.chunks_exact(4).enumerate() {
            let x = index % width as usize;
            let y = index / width as usize;
            let dst = (x * height as usize + height as usize - 1 - y) * 4;
            rotated[dst..dst + 4].copy_from_slice(pixel);
        }
        pixels = rotated;
        (height, width)
    } else {
        (width, height)
    };
    Ok(Some(DisplayImage {
        width,
        height,
        bgra,
        pixels,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::GraphicBuffer;
    use emulator_memory::{AddressSpace, Permissions};

    fn tiled() -> QueuedFrame {
        let mut words = [0u32; 91];
        words[..10].copy_from_slice(&[0x47424652, 20, 17, 32, 5, 0, 42, 0, 0, 81]);
        words[11] = 9;
        words[13] = 0xdaffcaff;
        words[17..22].copy_from_slice(&[5, 5, 32, 4096, 1]);
        words[23..33].copy_from_slice(&[20, 17, 0x00d12120, 1, 3, 128, 0, 0, 0xfe, 1]);
        words[37] = 4096;
        QueuedFrame {
            slot: 0,
            frame_number: 1,
            input: [0; 84],
            buffer: GraphicBuffer {
                raw: words.into_iter().flat_map(u32::to_le_bytes).collect(),
                width: 20,
                height: 17,
                stride: 32,
                format: 5,
                usage: 0,
            },
        }
    }
    fn view() -> MemoryView {
        let mut m = AddressSpace::default();
        m.map(0x8000, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        m.pin(0x8000, 4096, Permissions::READ_WRITE).unwrap()
    }
    #[test]
    fn cropped_bgra_crosses_sectors_gobs_and_block_rows() {
        let mut f = tiled();
        for (i, x) in [3u32, 1, 18, 17].into_iter().enumerate() {
            f.input[12 + i * 4..16 + i * 4].copy_from_slice(&x.to_le_bytes());
        }
        let v = view();
        // Hand-selected byte offsets for (3,1), (4,1), (8,2), (16,8), (17,16).
        for (src, value) in [(28, 1), (48, 2), (320, 3), (1536, 4), (3076, 5)] {
            v.write(src, &[value; 4]).unwrap();
        }
        let result = decode(&f, |id| {
            assert_eq!(id, 9);
            Ok((v, vec![]))
        })
        .unwrap();
        assert_eq!((result.width, result.height, result.bgra), (15, 16, true));
        let mut expected = vec![0; 15 * 16 * 4];
        for (pixel, value) in [(0, 1), (1, 2), (20, 3), (118, 4), (239, 5)] {
            expected[pixel * 4..pixel * 4 + 4].fill(value);
        }
        assert_eq!(result.pixels, expected);
    }
    #[test]
    fn rejects_invalid_planes_geometry_and_queue_metadata() {
        for (word, value) in [
            (8, 1),
            (9, 80),
            (13, 0),
            (17, 2),
            (21, 2),
            (25, 0),
            (27, 2),
            (28, 80),
            (30, u32::MAX - 3),
            (31, 0),
            (32, 32),
            (33, 1),
            (37, 4095),
            (38, 1),
            (39, 1),
        ] {
            let mut f = tiled();
            f.buffer.raw[word * 4..word * 4 + 4].copy_from_slice(&value.to_le_bytes());
            assert!(decode(&f, |_| Ok((view(), vec![]))).is_err(), "word {word}");
        }
        for offset in [12, 16, 20, 24, 32, 48] {
            let mut f = tiled();
            f.input[offset] = 255;
            assert!(decode(&f, |_| panic!("unexpected read")).is_err());
        }
        let mut f = tiled();
        f.buffer.width = u32::MAX;
        assert!(decode(&f, |_| panic!()).is_err());
        f.buffer.raw.clear();
        assert!(decode(&f, |_| panic!()).is_err());
    }

    #[test]
    fn size_annotation_never_bypasses_validation() {
        let mut f = tiled();
        f.buffer.raw[36 * 4 + 3] = 0x80;
        decode(&f, |_| Ok((view(), vec![]))).unwrap();
        for (word, value, reason) in [
            (33, 1, "VI interlaced or invalid scan"),
            (34, 1, "VI second field offset"),
            (35, 1, "VI unsupported plane flags"),
            (35, 2, "VI unsupported plane flags"),
            (36, 1, "VI unsupported plane flags"),
            (37, 0, "VI invalid plane range"),
            (39, 1, "VI auxiliary metadata"),
        ] {
            let mut bad = f.clone();
            bad.buffer.raw[word * 4..word * 4 + 4].copy_from_slice(&u32::to_le_bytes(value));
            assert_eq!(decode(&bad, |_| Ok((view(), vec![]))).unwrap_err(), reason);
        }
    }
    #[test]
    fn cropped_flips_preserve_channels_and_cross_tiles() {
        for (transform, expected) in [
            (0, [1, 2, 3, 4]),
            (1, [2, 1, 4, 3]),
            (2, [3, 4, 1, 2]),
            (3, [4, 3, 2, 1]),
        ] {
            let mut f = tiled();
            f.input[32] = transform;
            for (i, n) in [15, 15, 17, 17].into_iter().enumerate() {
                f.input[12 + 4 * i] = n;
            }
            let v = view();
            for (offset, n) in [(1020, 1), (1744, 2), (2348, 3), (3072, 4)] {
                v.write(offset, &[n, 5, 6, 7]).unwrap();
            }
            let image = decode(&f, |_| Ok((v, vec![]))).unwrap();
            assert_eq!(
                image.pixels,
                expected
                    .into_iter()
                    .flat_map(|n| [n, 5, 6, 7])
                    .collect::<Vec<_>>()
            );
        }
    }
    #[test]
    fn producer_requires_all_points_including_wraparound() {
        let mut f = tiled();
        for (i, n) in [2, 1, u32::MAX, 2, 7].into_iter().enumerate() {
            f.input[48 + i * 4..52 + i * 4].copy_from_slice(&n.to_le_bytes());
        }
        let check = |points| decode(&f, |_| Ok((view(), points)));
        assert_eq!(check(vec![0]).unwrap_err(), "VI unknown producer syncpoint");
        assert_eq!(check(vec![0, 6]).unwrap_err(), "VI pending producer fence");
        assert_eq!(
            check(vec![0, 7 + (1 << 31)]).unwrap_err(),
            "VI pending producer fence"
        );
        check(vec![0, 7]).unwrap();
        check(vec![u32::MAX, 8]).unwrap();
    }

    #[test]
    fn waiting_fence_cannot_hide_invalid_plane_or_second_syncpoint() {
        let mut frame = tiled();
        for (i, n) in [2u32, 1, 3, 2, 0].into_iter().enumerate() {
            frame.input[48 + i * 4..52 + i * 4].copy_from_slice(&n.to_le_bytes());
        }
        assert_eq!(
            resolve(&frame, false, |_| Ok((view(), vec![0]))).unwrap_err(),
            "VI unknown producer syncpoint"
        );
        frame.buffer.raw[37 * 4..38 * 4].fill(0);
        assert_eq!(
            resolve(&frame, false, |_| Ok((view(), vec![0, 0]))).unwrap_err(),
            "VI invalid plane range"
        );
    }

    #[test]
    fn clockwise_rotation_follows_flips_without_reapplying_sticky_transform() {
        for (transform, expected) in [
            (4, [4, 1, 5, 2, 6, 3]),
            (5, [6, 3, 5, 2, 4, 1]),
            (6, [1, 4, 2, 5, 3, 6]),
            (7, [3, 6, 2, 5, 1, 4]),
        ] {
            let mut f = tiled();
            f.input[32] = transform;
            f.input[36..40].fill(0xff);
            f.input[20] = 3;
            f.input[24] = 2;
            let v = view();
            for (offset, n) in [(0, 1), (4, 2), (8, 3), (16, 4), (20, 5), (24, 6)] {
                v.write(offset, &[n; 4]).unwrap();
            }
            let image = decode(&f, |_| Ok((v, vec![]))).unwrap();
            assert_eq!((image.width, image.height), (2, 3));
            assert_eq!(
                image.pixels,
                expected
                    .into_iter()
                    .flat_map(|n| [n; 4])
                    .collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn committed_gpu_clear_reaches_cropped_tiled_scanout_only_after_fence() {
        use emulator_gpu::{ChannelProcessor, GpuAddressSpace, GpuVa, BGRA8_UNORM, MAXWELL_B};
        let mut frame = tiled();
        frame.buffer.raw[36 * 4 + 3] = 0x80;
        frame.input[48] = 1;
        frame.input[52] = 1;
        frame.input[56] = 2;
        let backing = view();
        let mut gpu = GpuAddressSpace::new(8192).unwrap();
        gpu.map(GpuVa(2 << 32), backing.clone()).unwrap();
        let commands: Vec<u8> = [
            (0, MAXWELL_B),
            (0x800, 2),
            (0x804, 0),
            (0x808, 32),
            (0x80c, 32),
            (0x810, BGRA8_UNORM),
            (0x814, 0x10),
            (0x818, 1),
            (0x81c, 0),
            (0x820, 0),
            (0xff4, 32 << 16),
            (0xff8, 32 << 16),
            (0x10f8, 0),
            (0xd80, 1f32.to_bits()),
            (0xd84, 0),
            (0xd88, 0),
            (0xd8c, 1f32.to_bits()),
            (0x19d0, 0x3c),
        ]
        .into_iter()
        .flat_map(|(offset, value)| [0x20010000u32 | (offset / 4), value])
        .flat_map(u32::to_le_bytes)
        .collect();
        let stream = view();
        stream.write(0, &commands).unwrap();
        gpu.map(GpuVa(1 << 32), stream).unwrap();
        let entries = [0u32, 1 | ((commands.len() as u32 / 4) << 10)]
            .into_iter()
            .flat_map(u32::to_le_bytes)
            .collect::<Vec<_>>();
        let (_, work) = ChannelProcessor::default().prepare(&gpu, &entries).unwrap();
        let scan = |point| decode(&frame, |_| Ok((backing.clone(), vec![point])));
        assert_eq!(scan(1).unwrap_err(), "VI pending producer fence");
        let mut before = [1; 4];
        backing.read(0, &mut before).unwrap();
        assert_eq!(before, [0; 4]);
        work.commit();
        assert_eq!(scan(1).unwrap_err(), "VI pending producer fence");
        let image = scan(2).unwrap();
        assert!(image.bgra);
        assert_eq!(image.pixels, [0, 0, 255, 255].repeat(20 * 17));
    }
}
