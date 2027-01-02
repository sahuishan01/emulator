//! Stream output (transform feedback): capture vertex shader outputs in memory.
//!
//! Register layout: NVIDIA open-gpu-doc clb197.h, `SET_STREAM_OUT_*`,
//! `SET_STREAM_OUTPUT` and `SET_RASTER_ENABLE`. A layout byte names an output
//! by its attribute address divided by four; 0xff leaves the bytes unwritten.

const SKIP: u8 = 0xff;

#[derive(Clone, Copy, Debug, Default)]
struct Buffer {
    enable: u32,
    high: Option<u32>,
    low: Option<u32>,
    size: Option<u32>,
    /// Bytes from the start of the buffer to the next captured vertex.
    pointer: Option<u32>,
    stream: Option<u32>,
    components: Option<u32>,
    stride: Option<u32>,
    layout: [Option<u32>; 32],
}
#[derive(Clone, Debug, Default)]
pub(crate) struct StreamOut {
    enable: u32,
    raster_off: bool,
    buffers: [Buffer; 4],
}
/// Where one buffer's part of a draw goes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub address: u64,
    pub stride: usize,
    /// Runs of adjacent components: byte offset in the vertex and attributes.
    pub runs: Vec<(usize, Vec<u16>)>,
}

impl StreamOut {
    /// Accepts a valid stream output register, or returns false.
    pub fn write(&mut self, offset: u32, data: u32) -> bool {
        match offset {
            0x37c if data <= 1 => self.raster_off = data == 0,
            0x744 if data <= 1 => self.enable = data,
            0x380..=0x3f0 => {
                let buffer = &mut self.buffers[(offset as usize - 0x380) / 32];
                match offset & 31 {
                    0 if data <= 1 => buffer.enable = data,
                    4 if data <= 255 => buffer.high = Some(data),
                    8 => buffer.low = Some(data),
                    12 => buffer.size = Some(data),
                    16 => buffer.pointer = Some(data),
                    _ => return false,
                }
            }
            0x700..=0x738 => {
                let buffer = &mut self.buffers[(offset as usize - 0x700) / 16];
                match offset & 15 {
                    0 if data <= 3 => buffer.stream = Some(data),
                    4 if data <= 128 => buffer.components = Some(data),
                    8 => buffer.stride = Some(data),
                    _ => return false,
                }
            }
            0x2800..=0x29fc => {
                let at = offset as usize - 0x2800;
                self.buffers[at / 128].layout[at % 128 / 4] = Some(data);
            }
            _ => return false,
        }
        true
    }
    pub fn raster_off(&self) -> bool {
        self.raster_off
    }
    /// Whether an ordinary draw would miss an effect.
    pub fn active(&self) -> bool {
        self.raster_off || self.enable != 0
    }
    /// STREAMING_BYTE_COUNT of one buffer.
    pub fn byte_count(&self, buffer: usize) -> Option<u32> {
        self.buffers.get(buffer)?.pointer
    }
    /// Destinations of `count` more vertices, advancing the write pointers.
    /// A draw that does not fit is refused, not cut short.
    pub fn reserve(&mut self, count: u32) -> Result<Vec<Target>, &'static str> {
        if !self.raster_off {
            return Err("stream-out-rasterized");
        }
        if self.enable != 1 {
            return Err("stream-out-disabled");
        }
        let mut targets = vec![];
        for buffer in self.buffers.iter_mut().filter(|b| b.enable == 1) {
            let (Some(high), Some(low), Some(size), Some(pointer)) =
                (buffer.high, buffer.low, buffer.size, buffer.pointer)
            else {
                return Err("stream-out-buffer");
            };
            let (Some(0), Some(components @ 1..), Some(stride)) =
                (buffer.stream, buffer.components, buffer.stride)
            else {
                return Err("stream-out-control");
            };
            if low % 4 != 0 || pointer % 4 != 0 || stride % 4 != 0 || stride < 4 * components {
                return Err("stream-out-alignment");
            }
            let end = u64::from(pointer) + u64::from(count) * u64::from(stride);
            if end > u64::from(size) {
                return Err("stream-out-overflow");
            }
            let mut runs: Vec<(usize, Vec<u16>)> = vec![];
            for i in 0..components as usize {
                let word = buffer.layout[i / 4].ok_or("stream-out-layout")?;
                let number = word.to_le_bytes()[i % 4];
                if number == SKIP {
                    continue;
                }
                let attribute = u16::from(number) * 4;
                match runs.last_mut() {
                    Some((start, run)) if *start + 4 * run.len() == 4 * i => run.push(attribute),
                    _ => runs.push((4 * i, vec![attribute])),
                }
            }
            targets.push(Target {
                address: (u64::from(high) << 32 | u64::from(low)) + u64::from(pointer),
                stride: stride as usize,
                runs,
            });
            buffer.pointer = Some(end as u32);
        }
        if targets.is_empty() {
            return Err("stream-out-no-buffer");
        }
        Ok(targets)
    }
}

impl Target {
    /// Byte runs of the captured vertices. Bytes no component covers are left out.
    pub fn writes(
        &self,
        outputs: &[crate::layered::Exports],
    ) -> Result<Vec<(u64, Vec<u8>)>, &'static str> {
        let mut writes: Vec<(u64, Vec<u8>)> = vec![];
        let all: usize = self.runs.iter().map(|r| r.1.len()).sum();
        let mut places = vec![0; all];
        for (vertex, exports) in outputs.iter().enumerate() {
            let mut places = places.iter_mut();
            for (start, attributes) in &self.runs {
                let at = self.address + (vertex * self.stride + start) as u64;
                if writes.last().is_none_or(|(a, b)| a + b.len() as u64 != at) {
                    writes.push((at, vec![]));
                }
                let bytes = &mut writes.last_mut().expect("run").1;
                for (&attribute, place) in attributes.iter().zip(&mut places) {
                    let value = exports
                        .get_near(attribute, place)
                        .ok_or("stream-out-missing-output")?;
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
            }
        }
        Ok(writes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ready() -> StreamOut {
        let mut s = StreamOut::default();
        for (offset, data) in [
            (0x37c, 0),
            (0x744, 1),
            (0x3a0, 1),
            (0x3a4, 2),
            (0x3a8, 0x100),
            (0x3ac, 40),
            (0x3b0, 8),
            (0x710, 0),
            (0x714, 3),
            (0x718, 16),
            (0x2880, 0x0024_ff20),
        ] {
            assert!(s.write(offset, data), "{offset:x}");
        }
        s
    }
    #[test]
    fn layouts_skip_components_and_pointers_advance_by_whole_vertices() {
        let mut s = ready();
        let targets = s.reserve(2).unwrap();
        assert_eq!(
            targets,
            [Target {
                address: 0x2_0000_0108,
                stride: 16,
                runs: vec![(0, vec![0x80]), (8, vec![0x90])],
            }]
        );
        assert_eq!((s.byte_count(1), s.byte_count(0)), (Some(40), None));
        let vertex = |x| crate::layered::Exports::from([(0x80, x), (0x90, x + 1)]);
        let writes = targets[0].writes(&[vertex(1), vertex(5)]).unwrap();
        let expected = [(0x108, 1), (0x110, 2), (0x118, 5), (0x120, 6)]
            .map(|(at, v): (u64, u32)| (0x2_0000_0000 + at, v.to_le_bytes().to_vec()));
        assert_eq!(writes, expected);
        assert!(targets[0]
            .writes(&[crate::layered::Exports::from([(0x80, 1)])])
            .is_err());
        assert_eq!(s.reserve(1), Err("stream-out-overflow"));
    }
    #[test]
    fn incomplete_or_unsupported_setups_are_refused() {
        for (offset, data, reason) in [
            (0x37c, 1, "stream-out-rasterized"),
            (0x744, 0, "stream-out-disabled"),
            (0x3a0, 0, "stream-out-no-buffer"),
            (0x380, 1, "stream-out-buffer"),
            (0x710, 1, "stream-out-control"),
            (0x714, 0, "stream-out-control"),
            (0x718, 8, "stream-out-alignment"),
            (0x3b0, 2, "stream-out-alignment"),
            (0x3ac, 39, "stream-out-overflow"),
        ] {
            let mut s = ready();
            assert!(s.write(offset, data));
            assert_eq!(s.reserve(2), Err(reason), "{offset:x}");
        }
        for (offset, data) in [
            (0x37c, 2),
            (0x744, 2),
            (0x380, 2),
            (0x384, 256),
            (0x394, 0),
            (0x700, 4),
            (0x704, 129),
            (0x70c, 0),
        ] {
            assert!(!ready().write(offset, data), "{offset:x}");
        }
    }
}
