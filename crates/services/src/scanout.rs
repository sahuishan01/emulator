//! Resolve committed NVMap allocations for synchronous VI presentation.
//! Wire layout references: switchbrew/libnx nx/include/switch/{nvidia/graphic_buffer,
//! display/buffer_producer}.h. The flattened header omits NativeHandle.
use crate::{binder::QueuedFrame, nvmap::NvMap};
use emulator_memory::MemoryView;
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

/// Called once per application queue after IPC preflight, including resolution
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

type Client = Weak<RefCell<NvMap>>;

#[derive(Clone, Debug)]
pub(crate) struct Display {
    backend: Rc<dyn DisplayBackend>,
    clients: Rc<RefCell<Vec<Client>>>,
}

impl Display {
    pub fn new(backend: Rc<dyn DisplayBackend>) -> Self {
        Self {
            backend,
            clients: Rc::default(),
        }
    }
    pub fn register(&self) -> Rc<RefCell<NvMap>> {
        let table = Rc::default();
        let mut clients = self.clients.borrow_mut();
        clients.retain(|c| c.strong_count() != 0);
        clients.push(Rc::downgrade(&table));
        table
    }
    fn lookup(&self, id: u32) -> Result<MemoryView, &'static str> {
        let clients = self.clients.borrow();
        let mut views = clients
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|table| table.borrow().imported_view(id).ok());
        let view = views.next().ok_or("VI missing NVMap allocation")?;
        if views.next().is_some() {
            return Err("VI ambiguous NVMap ID");
        }
        Ok(view)
    }
    pub fn present(&self, frame: &QueuedFrame) -> Result<(), String> {
        let image = decode(frame, |id| self.lookup(id));
        let error = image.as_ref().err().copied();
        self.backend.present(image)?;
        if let Some(reason) = error {
            return Err(reason.into());
        }
        Ok(())
    }
}

fn decode(
    frame: &QueuedFrame,
    lookup: impl FnOnce(u32) -> Result<MemoryView, &'static str>,
) -> Result<DisplayImage, &'static str> {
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
    if (33..=36).any(|i| word(i) != 0) || (39..45).any(|i| word(i) != 0) {
        return Err("VI unsupported surface flags");
    }
    let arg = |i: usize| u32::from_le_bytes(frame.input[i * 4..i * 4 + 4].try_into().unwrap());
    if arg(12) != 0 {
        return Err("VI producer fence unsupported");
    }
    if arg(8) != 0 || arg(9) != 0 {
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
    let view = lookup(word(11))?;
    if word(38) != 0
        || size < required
        || size > word(20) as usize
        || offset % 4 != 0
        || offset.checked_add(size).is_none_or(|end| end > view.len())
    {
        return Err("VI invalid plane range");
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
    for (line, out) in pixels.chunks_exact_mut(row).enumerate() {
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
    Ok(DisplayImage {
        width,
        height,
        bgra,
        pixels,
    })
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
            Ok(v)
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
            assert!(decode(&f, |_| Ok(view())).is_err(), "word {word}");
        }
        for offset in [12, 16, 20, 24, 32, 36, 48] {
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
}
