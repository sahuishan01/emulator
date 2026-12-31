//! Transaction-local typed array writes for the layered reference path.
use crate::fragment_texture::{descriptor, Read};
use emulator_texture::{storage_range, storage_size, StorageLayout, TicHeader};
use std::collections::BTreeMap;

type Error = &'static str;
#[derive(Clone, Copy)]
struct Target {
    base: u64,
    extent: [u32; 3],
    layout: StorageLayout,
    stride: usize,
    bytes: usize,
    format: u32,
    integer: bool,
}
impl Target {
    fn parse(tic: &[u8]) -> Result<Self, Error> {
        let h = TicHeader::parse(tic).map_err(|_| "surface-layout")?;
        let w = |i: usize| u32::from_le_bytes(tic[i * 4..i * 4 + 4].try_into().unwrap());
        if w(4) >> 23 & 15 != 5
            || !matches!(w(4) >> 29, 0 | 7)
            || w(4) & (1 << 22) != 0
            || w(0) >> 31 != 0
        {
            return Err("surface-view");
        }
        if w(3) >> 28 != 0 || w(7) & 0xfff != 0 {
            return Err("surface-mip-msaa");
        }
        if w(2) >> 21 & 7 != 3 || w(3) & 0x3fc7 != 0 {
            return Err("surface-tiling");
        }
        let layout = StorageLayout::BlockLinear {
            height_log2: h.block_linear_height_log2,
        };
        let (bytes, lanes) = match h.format {
            0x21 => (4, 3),
            0x03 => (8, 4),
            0x0c => (4, 2),
            0x1b => (2, 1),
            0x0f => (4, 1),
            _ => return Err("surface-format"),
        };
        let integer = h.format == 0x0f && matches!(w(0) >> 7 & 7, 3 | 4);
        if !integer && (0..lanes).any(|i| w(0) >> (7 + i * 3) & 7 != 7) {
            return Err("surface-type");
        }
        let stride = storage_size(h.width as usize * bytes, h.height as usize, layout)
            .map_err(|_| "surface-size")?;
        if h.address + stride as u64 * u64::from(h.depth) > 1 << 40 {
            return Err("surface-address");
        }
        Ok(Self {
            base: h.address,
            extent: [h.width, h.height, h.depth],
            layout,
            stride,
            bytes,
            format: h.format,
            integer,
        })
    }

    fn encode(self, c: [u32; 3], v: [u32; 4]) -> Result<Option<(u64, u64, usize)>, Error> {
        // IGN drops out-of-bounds coordinates, including negative integers.
        if c.iter().zip(self.extent).any(|(&i, n)| i >= n) {
            return Ok(None);
        }
        let range = storage_range(
            self.extent[0] as usize * self.bytes,
            self.extent[1] as usize,
            self.layout,
            c[0] as usize * self.bytes,
            c[1] as usize,
            self.bytes,
        )
        .ok_or("surface-range")?;
        let addr = self.base + self.stride as u64 * u64::from(c[2]) + range.start as u64;
        use crate::clear::{half, ufloat};
        let lanes = match self.format {
            0x21 => 3,
            0x0f => 1,
            _ => self.bytes / 2,
        };
        if self.format != 0x0f && v[..lanes].iter().any(|&b| !f32::from_bits(b).is_finite()) {
            return Err("surface-nonfinite");
        }
        let value = match self.format {
            0x21 => u64::from(ufloat(v[0], 6) | ufloat(v[1], 6) << 11 | ufloat(v[2], 5) << 22),
            0x0f => u64::from(v[0]),
            _ => v[..lanes]
                .iter()
                .enumerate()
                .fold(0, |a, (i, &b)| a | u64::from(half(b)) << (16 * i)),
        };
        Ok(Some((addr, value, self.bytes)))
    }
}
/// A whole multi-layer surface written through storage images.
pub(crate) struct StorageSurface {
    pub format: crate::accel::HostFormat,
    pub integer: bool,
    pub layers: Vec<crate::ColorClear>,
}

/// All layers of a stored image (`RGB11_FLOAT` or `R32`), each as a 2D slice.
pub(crate) fn storage_target(
    pools: [[Option<u32>; 3]; 2],
    read: &Read,
    handle: u32,
) -> Result<StorageSurface, Error> {
    if handle >> 20 != 0 {
        return Err("surface-high");
    }
    let t = Target::parse(&descriptor(pools, read, 0, handle)?)?;
    let StorageLayout::BlockLinear { height_log2 } = t.layout else {
        return Err("surface-tiling");
    };
    let [width, height, depth] = t.extent;
    if depth == 0 || depth > 64 {
        return Err("store-layers");
    }
    let (host_format, clear_format) = match t.format {
        0x21 => (crate::accel::HostFormat::Rgb11f, crate::RGB11_FLOAT),
        0x0f => (crate::accel::HostFormat::R32f, 0x0f),
        _ => return Err("store-format"),
    };
    let layers = (0..depth)
        .map(|layer| crate::ColorClear {
            address: crate::GpuVa(t.base + t.stride as u64 * u64::from(layer)),
            width,
            height,
            storage_height: height,
            pitch: (width * t.bytes as u32).next_multiple_of(64),
            block_height: Some(1 << height_log2),
            block_depth: 1,
            slice: 0,
            format: clear_format,
            rect: [0, 0, width, height],
            color: [0; 4],
            mask: 0,
            encode_srgb: false,
        })
        .collect();
    Ok(StorageSurface {
        format: host_format,
        integer: t.integer,
        layers,
    })
}

/// One layer of the stored image as the target of a draw limited to `rect`. A draw drops
/// what lies outside the image, as a store does.
pub(crate) fn color_target(
    pools: [[Option<u32>; 3]; 2],
    read: &Read,
    handle: u32,
    layer: u32,
    rect: [u32; 4],
) -> Result<crate::ColorClear, Error> {
    if handle >> 20 != 0 {
        return Err("surface-high");
    }
    let t = Target::parse(&descriptor(pools, read, 0, handle)?)?;
    let StorageLayout::BlockLinear { height_log2 } = t.layout else {
        return Err("surface-tiling");
    };
    let [width, height, layers] = t.extent;
    if layer >= layers {
        return Err("store-layers");
    }
    if t.format != 0x21 {
        return Err("store-format");
    }
    Ok(crate::ColorClear {
        address: crate::GpuVa(t.base + t.stride as u64 * u64::from(layer)),
        width,
        height,
        storage_height: height,
        pitch: (width * t.bytes as u32).next_multiple_of(64),
        block_height: Some(1 << height_log2),
        block_depth: 1,
        slice: 0,
        format: crate::RGB11_FLOAT,
        rect: [
            rect[0].min(width),
            rect[1].min(height),
            rect[2].min(width),
            rect[3].min(height),
        ],
        color: [0; 4],
        mask: 0,
        encode_srgb: false,
    })
}
/// Whether packed texels of the only format `color_target` allows have no
/// infinity or NaN in them.
pub(crate) fn finite(texels: &[u8]) -> bool {
    texels.chunks_exact(4).all(|t| {
        let v = u32::from_le_bytes([t[0], t[1], t[2], t[3]]);
        [6, 17, 27].iter().all(|exponent| v >> exponent & 31 != 31)
    })
}
// Associative, no destination register. Fold all invocations of one
// launch before combining with the ordered pre-launch image.
#[derive(Default)]
pub(crate) struct Maxima(BTreeMap<u64, u32>);
impl Maxima {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn entries(&self) -> impl Iterator<Item = (u64, u32)> + '_ {
        self.0.iter().map(|(&addr, &value)| (addr, value))
    }
    fn record(&mut self, addr: u64, value: u32) -> Result<(), Error> {
        if self.0.len() >= 1 << 20 && !self.0.contains_key(&addr) {
            return Err("surface-reduction-limit");
        }
        self.0
            .entry(addr)
            .and_modify(|old| *old = (*old).max(value))
            .or_insert(value);
        Ok(())
    }
    pub fn merge(&mut self, other: Self) -> Result<(), Error> {
        for (addr, v) in other.0 {
            self.record(addr, v)?;
        }
        Ok(())
    }
    pub fn into_runs(self) -> Result<Vec<(u64, Vec<u8>)>, Error> {
        let mut runs: Vec<(u64, Vec<u8>)> = vec![];
        for (addr, v) in self.0 {
            if let Some((start, bytes)) = runs.last_mut() {
                if *start + bytes.len() as u64 == addr {
                    bytes.extend_from_slice(&v.to_le_bytes());
                    continue;
                }
            }
            if runs.len() >= crate::methods::preparation_span_limit() {
                return Err("surface-run-limit");
            }
            runs.push((addr, v.to_le_bytes().to_vec()));
        }
        Ok(runs)
    }
}
#[derive(Default)]
pub(crate) struct Stores {
    targets: BTreeMap<u32, Target>,
    writes: Vec<(u64, u64, usize)>,
    pub maxima: Maxima,
}
impl Stores {
    fn target(
        &mut self,
        pools: [[Option<u32>; 3]; 2],
        read: &Read,
        handle: u32,
    ) -> Result<Target, Error> {
        if handle >> 20 != 0 {
            return Err("surface-high");
        }
        if !self.targets.contains_key(&handle) {
            if self.targets.len() >= 16 {
                return Err("surface-target-limit");
            }
            let t = Target::parse(&descriptor(pools, read, 0, handle)?)?;
            crate::layered::note(match t.format {
                0x0f => "surface-r32",
                0x21 => "surface-rgb11",
                3 => "surface-rgba16",
                12 => "surface-rg16",
                _ => "surface-r16",
            });
            self.targets.insert(handle, t);
        }
        Ok(self.targets[&handle])
    }
    pub fn maximum(
        &mut self,
        pools: [[Option<u32>; 3]; 2],
        read: &Read,
        handle: u32,
        c: [u32; 3],
        v: u32,
    ) -> Result<(), Error> {
        let target = self.target(pools, read, handle)?;
        if !target.integer {
            return Err("surface-max-type");
        }
        if let Some((addr, _, _)) = target.encode(c, [v; 4])? {
            self.maxima.record(addr, v)?;
        }
        Ok(())
    }
    pub fn stage(
        &mut self,
        pools: [[Option<u32>; 3]; 2],
        read: &Read,
        handle: u32,
        c: [u32; 3],
        v: [u32; 4],
    ) -> Result<(), Error> {
        if let Some(write) = self.target(pools, read, handle)?.encode(c, v)? {
            if self.writes.len() >= 1 << 20 {
                return Err("surface-write-limit");
            }
            self.writes.push(write);
        }
        Ok(())
    }
    pub fn finish(mut self) -> Result<Vec<(u64, Vec<u8>)>, Error> {
        self.writes.sort_unstable_by_key(|w| w.0);
        let mut runs: Vec<(u64, Vec<u8>)> = vec![];
        for (addr, value, len) in self.writes {
            if let Some((start, data)) = runs.last_mut() {
                let end = *start + data.len() as u64;
                if end > addr {
                    return Err("surface-collision");
                }
                if end == addr {
                    data.extend_from_slice(&value.to_le_bytes()[..len]);
                    continue;
                }
            }
            if runs.len() >= crate::methods::preparation_span_limit() {
                return Err("surface-run-limit");
            }
            runs.push((addr, value.to_le_bytes()[..len].to_vec()));
        }
        Ok(runs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn header() -> Vec<u8> {
        [
            0x1bu32 | 7 << 7,
            0x4000,
            3 << 21,
            0,
            5 << 23 | 7,
            1 << 16 | 7,
            0,
            0,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect()
    }
    #[test]
    fn typed_store_caches_views_and_packs_layers_in_address_order() {
        let mut stores = Stores::default();
        let pools = [[Some(0), Some(0x100), Some(1)], [None; 3]];
        let calls = std::cell::Cell::new(0);
        let read = |a, n, _| {
            assert_eq!((a, n), (0x120, 32));
            calls.set(calls.get() + 1);
            Ok(header())
        };
        for (c, f) in [
            ([1, 0, 1], -2f32),
            ([0, 0, 1], 1.),
            ([0, 0, 0], 0.),
            ([0, 0, 2], 1.),
            ([u32::MAX, 0, 0], 0.),
        ] {
            stores.stage(pools, &read, 1, c, [f.to_bits(); 4]).unwrap();
        }
        assert_eq!(calls.get(), 1);
        assert_eq!(
            stores.finish().unwrap(),
            vec![(0x4000, vec![0, 0]), (0x4200, vec![0, 60, 0, 192])]
        );
    }
    #[test]
    fn typed_formats_preserve_integer_bits_and_round_float_channels() {
        let mut tic = header();
        for (format, kind, expected, len) in [
            (0x0fu32, 3u32, 0xffff_ffffu64, 4),
            (0x0f, 4, 0xffff_ffff, 4),
            (0x0f, 7, 0x3f800000, 4),
            (0x21, 7, 0x3c0 | 0x3c0 << 11 | 0x1e0 << 22, 4),
            (0x03, 7, 0x3c003c003c003c00, 8),
            (0x0c, 7, 0x3c003c00, 4),
        ] {
            let word = format | kind << 7 | kind << 10 | kind << 13 | kind << 16;
            tic[..4].copy_from_slice(&word.to_le_bytes());
            let t = Target::parse(&tic).unwrap();
            let v = if kind == 7 { 1f32.to_bits() } else { u32::MAX };
            assert_eq!(
                t.encode([0; 3], [v; 4]).unwrap(),
                Some((0x4000, expected, len))
            );
            if format != 0x0f {
                assert!(t.encode([0; 3], [f32::NAN.to_bits(); 4]).is_err());
            }
        }
    }
    #[test]
    fn only_finite_texels_can_be_blended_away() {
        let texel = |v: u32| [[0; 4], v.to_le_bytes()].concat();
        for good in [0, 30 << 6 | 63, 30 << 17, 0xf7ff_ffff & !(1 << 6 | 1 << 17)] {
            assert!(finite(&texel(good)), "{good:x}");
        }
        for bad in [31 << 6, 31 << 17 | 1, 31 << 27] {
            assert!(!finite(&texel(bad)), "{bad:x}");
        }
    }
    #[test]
    fn a_store_target_is_one_layer_of_the_whole_image() {
        let pools = [[Some(0), Some(0x100), Some(1)], [None; 3]];
        let find = |word: u32, layer, rect| {
            let mut h = header();
            h[..4].copy_from_slice(&word.to_le_bytes());
            h[12] = 1 << 3;
            color_target(pools, &|_, _, _| Ok(h.clone()), 1, layer, rect)
        };
        let rgb = 0x21 | 7 << 7 | 7 << 10 | 7 << 13 | 7 << 16;
        let t = find(rgb, 1, [2, 0, 100, 5]).unwrap();
        // Eight by eight texels in a block of two GOBs.
        assert_eq!((t.address.0, t.block_height), (0x4400, Some(2)));
        assert_eq!((t.width, t.height, t.rect), (8, 8, [2, 0, 8, 5]));
        assert_eq!(find(rgb, 2, [0; 4]).unwrap_err(), "store-layers");
        assert_eq!(find(0x0f | 7 << 7, 0, [0; 4]).unwrap_err(), "store-format");
        let high = color_target(pools, &|_, _, _| unreachable!(), 1 << 20, 0, [0; 4]);
        assert_eq!(high.unwrap_err(), "surface-high");
    }
    #[test]
    fn maxima_fold_across_primitives_and_coalesce_only_adjacent_words() {
        let mut a = Maxima::default();
        let mut b = Maxima::default();
        for (addr, value) in [(8, 1), (4, 9), (8, 12), (16, 3)] {
            a.record(addr, value).unwrap();
        }
        b.record(4, 10).unwrap();
        b.record(8, 3).unwrap();
        a.merge(b).unwrap();
        assert_eq!(
            a.into_runs().unwrap(),
            vec![(4, vec![10, 0, 0, 0, 12, 0, 0, 0]), (16, vec![3, 0, 0, 0])]
        );
    }
    #[test]
    fn conflicting_writes_and_unverified_views_fail_closed() {
        let mut stores = Stores::default();
        stores.writes = vec![(16, 0, 8), (20, 0, 4)];
        assert_eq!(stores.finish().unwrap_err(), "surface-collision");
        for (byte, bit) in [(3, 128), (12, 1), (15, 16), (19, 1), (28, 1)] {
            let mut h = header();
            h[byte] ^= bit;
            assert!(Target::parse(&h).is_err());
        }
    }
}
