//! Bounded B197 texture reads for the experimental software rasterizer.
//! The caller supplies ordered reads from the current GPU transaction.
use emulator_texture::{storage_size, unpack_2d, StorageLayout, TicHeader, TscHeader};

pub(crate) struct Image {
    mips: Vec<Image>,
    clamp: [f32; 2],
    data: Vec<u8>,
    width: usize,
    height: usize,
    components: u32,
    bytes: usize,
    sampler: Option<TscHeader>,
}

pub(crate) type Read<'a> = dyn Fn(u64, usize) -> Result<Vec<u8>, &'static str> + 'a;

pub(crate) fn capture(
    pools: [[Option<u32>; 3]; 2],
    binding: Option<u32>,
    handle: u32,
    sample: bool,
    read: &Read<'_>,
) -> Result<Image, &'static str> {
    let descriptor = |pool: usize, index: u32| {
        let [Some(hi), Some(lo), Some(limit)] = pools[pool] else {
            return Err("pool-unbound");
        };
        if hi > 255
            || lo & 255 != 0
            || index > limit
            || limit > if pool == 0 { 0x3fffff } else { 0xfffff }
        {
            return Err("pool-range");
        }
        let bytes = read(
            (u64::from(hi) << 32) + u64::from(lo) + u64::from(index) * 32,
            32,
        )?;
        if bytes.len() != 32 {
            return Err("descriptor-length");
        }
        Ok(bytes)
    };
    let index = handle & 0xfffff;
    let tic = descriptor(0, index)?;
    let h = TicHeader::parse(&tic).map_err(|_| "tic-layout")?;
    let w = |n: usize| u32::from_le_bytes(tic[n * 4..n * 4 + 4].try_into().unwrap());
    if h.address >= 1 << 40 {
        return Err("tic-address");
    }
    if h.depth != 1 || !matches!((w(4) >> 23) & 15, 1 | 7) || w(4) >> 29 != 0 {
        return Err("tic-dimension");
    }
    let last = (w(7) >> 4) & 15;
    let first = w(7) & 15;
    if w(7) & 0xf00 != 0
        || first > last
        || last > w(3) >> 28
        || last > h.width.max(h.height).ilog2()
    {
        return Err("tic-mip-or-msaa");
    }
    if w(4) & (1 << 22) != 0 || w(0) >> 31 != 0 {
        return Err("tic-conversion");
    }
    let layout = match (w(2) >> 21) & 7 {
        2 => StorageLayout::Pitch {
            pitch: (w(3) & 65535) as usize * 32,
        },
        3 if w(3) & 0x3fc7 == 0 => StorageLayout::BlockLinear {
            height_log2: h.block_linear_height_log2,
        },
        _ => return Err("tic-block-layout"),
    };
    let (bytes, channels, kind) = match h.format {
        8 => (4, 4, 2),
        0x1d => (1, 1, 2),
        0x0f | 0x2f => (4, 1, 7),
        0x29 | 0x2b => (4, 1, 2),
        _ => return Err("tic-format"),
    };
    for lane in 0..4 {
        let src = (w(0) >> (19 + 3 * lane)) & 7;
        if src == 0 || src == 7 {
            continue;
        }
        if !(2..2 + channels).contains(&src) {
            return Err("tic-swizzle");
        }
        if (w(0) >> (7 + 3 * (src - 2))) & 7 != kind {
            return Err("tic-type");
        }
    }
    let mut clamp = [0., 0.];
    let sampler = if sample {
        let slot = match binding {
            Some(0) => handle >> 20,
            Some(1) => index,
            _ => return Err("sampler-mode"),
        };
        let tsc = descriptor(1, slot)?;
        let s = TscHeader::parse(&tsc).map_err(|_| "tsc-layout")?;
        let bounds = u32::from_le_bytes(tsc[8..12].try_into().unwrap());
        clamp = [
            (bounds & 4095) as f32 / 256.,
            ((bounds >> 12) & 4095) as f32 / 256.,
        ];
        if clamp[0] > clamp[1] || w(7) & 0xfff000 != 0 {
            return Err("tsc-clamp");
        }
        let control = u32::from_le_bytes(tsc[..4].try_into().unwrap());
        let filter = u32::from_le_bytes(tsc[4..8].try_into().unwrap());
        if w(5) >> 31 == 0 || control & (1 << 9) != 0 || filter & 0xc00 != 0 {
            return Err("tsc-conversion");
        }
        if s.mag_filter != s.min_filter || !matches!(s.min_filter, 1 | 2) || s.mip_filter == 0 {
            return Err("tsc-filter");
        }
        if !matches!(s.wrap_s, 0 | 2) || !matches!(s.wrap_t, 0 | 2) {
            return Err("tsc-wrap");
        }
        Some(s)
    } else {
        None
    };
    let mut levels = Vec::new();
    let mut address = h.address;
    let mut layout = layout;
    let mut total = 0;
    for mip in 0..=last {
        let width = (h.width >> mip).max(1) as usize;
        let height = (h.height >> mip).max(1) as usize;
        if mip > 0 {
            let StorageLayout::BlockLinear {
                ref mut height_log2,
            } = layout
            else {
                return Err("pitch-mips");
            };
            while *height_log2 > 0 && height <= (4usize << *height_log2) {
                *height_log2 -= 1;
            }
        }
        let n = storage_size(width * bytes, height, layout).map_err(|_| "tic-size")?;
        if address
            .checked_add(n as u64)
            .is_none_or(|end| end > 1 << 40)
        {
            return Err("tic-address");
        }
        if mip >= first {
            total += n;
            if total > 16 * 1024 * 1024 {
                return Err("tic-budget");
            }
            let data = unpack_2d(&read(address, n)?, width * bytes, height, layout)
                .map_err(|_| "tic-unpack")?;
            levels.push(Image {
                width,
                height,
                data,
                components: w(0),
                bytes,
                sampler,
                clamp,
                mips: vec![],
            });
        }
        address = address.checked_add(n as u64).ok_or("tic-address")?;
    }
    let mut root = levels.remove(0);
    root.mips = levels;
    Ok(root)
}

impl Image {
    pub fn level(&self, lod: u32) -> Option<&Self> {
        if lod == 0 {
            Some(self)
        } else {
            self.mips.get(lod as usize - 1)
        }
    }
    pub fn sample_lod(&self, uv: [f32; 2], offset: [i32; 2], lod: f32) -> Option<[f32; 4]> {
        if !lod.is_finite() {
            return None;
        }
        let s = self.sampler?;
        let l = lod
            .clamp(self.clamp[0], self.clamp[1])
            .min(self.mips.len() as f32);
        match s.mip_filter {
            1 => self.sample(uv, offset),
            2 => self.level(l.round() as u32)?.sample(uv, offset),
            3 => {
                let a = self.level(l.floor() as u32)?.sample(uv, offset)?;
                if l.fract() == 0. {
                    return Some(a);
                }
                let b = self.level(l.ceil() as u32)?.sample(uv, offset)?;
                Some(std::array::from_fn(|i| a[i] + l.fract() * (b[i] - a[i])))
            }
            _ => None,
        }
    }
    pub fn size(&self) -> [u32; 2] {
        [self.width as u32, self.height as u32]
    }
    pub fn fetch(&self, [x, y]: [i32; 2]) -> Option<[f32; 4]> {
        if x as usize >= self.width || y as usize >= self.height {
            return None;
        }
        let i = (y as usize * self.width + x as usize) * self.bytes;
        let p = &self.data[i..i + self.bytes];
        let word = || u32::from_le_bytes(p.try_into().unwrap());
        let mut pixel = [0f32; 4];
        match self.components & 127 {
            8 | 0x1d => {
                for (out, &v) in pixel.iter_mut().zip(p) {
                    *out = f32::from(v) / 255.;
                }
            }
            0x0f | 0x2f => pixel[0] = f32::from_bits(word()),
            0x29 => pixel[0] = (word() >> 8) as f32 / 16777215.,
            0x2b => pixel[0] = (word() & 0xffffff) as f32 / 16777215.,
            _ => return None,
        }
        Some(std::array::from_fn(|i| {
            match (self.components >> (19 + i * 3)) & 7 {
                0 => 0.,
                7 => 1.,
                src => pixel[src as usize - 2],
            }
        }))
    }
    pub fn sample(&self, uv: [f32; 2], delta: [i32; 2]) -> Option<[f32; 4]> {
        let s = self.sampler?;
        let linear = s.min_filter == 2;
        let mut pairs = [[0; 2]; 2];
        let mut frac = [0.; 2];
        for i in 0..2 {
            let size = self.size()[i] as i32;
            let coord = uv[i] * size as f32 - if linear { 0.5 } else { 0. };
            if !coord.is_finite() || coord.abs() > 16_777_216. {
                return None;
            }
            let base = (coord.floor() as i32).checked_add(delta[i])?;
            frac[i] = coord - coord.floor();
            for k in 0..2 {
                let at = base.checked_add(k as i32)?;
                pairs[i][k] = match [s.wrap_s, s.wrap_t][i] {
                    0 => at.rem_euclid(size),
                    2 => at.clamp(0, size - 1),
                    _ => return None,
                };
            }
        }
        let [[x, x1], [y, y1]] = pairs;
        let a = self.fetch([x, y])?;
        if !linear {
            return Some(a);
        }
        let mix =
            |a: [f32; 4], b: [f32; 4], t: f32| std::array::from_fn(|i| a[i] * (1. - t) + b[i] * t);
        let b = self.fetch([x1, y])?;
        let c = self.fetch([x, y1])?;
        let d = self.fetch([x1, y1])?;
        Some(mix(mix(a, b, frac[0]), mix(c, d, frac[0]), frac[1]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(filter: u32, layout: u32, mode: u32) -> Result<Image, &'static str> {
        let pools = [
            [Some(0), Some(0x100), Some(3)],
            [Some(0), Some(0x200), Some(4)],
        ];
        let bytes = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect();
        capture(
            pools,
            Some(mode),
            3 | (4 << 20),
            true,
            &|addr, n| match (addr, n) {
                (0x160, 32) => Ok(bytes([
                    0x1d | (2 << 7) | (2 << 19) | (7 << 28),
                    0x400,
                    layout << 21,
                    if layout == 2 { 1 } else { 0 },
                    (1 << 23) | 1,
                    (1 << 31) | 1,
                    0,
                    0,
                ])),
                (0x280, 32) | (0x260, 32) => Ok(bytes([
                    if addr == 0x280 { 0x92 } else { 0 },
                    filter,
                    0,
                    0,
                    0,
                    0,
                    0,
                    0,
                ])),
                (0x400, 64) | (0x400, 512) => {
                    let mut data = vec![0; n];
                    let row = if layout == 2 { 32 } else { 16 };
                    data[1] = 255;
                    data[row] = 255;
                    Ok(data)
                }
                _ => Err("unmapped"),
            },
        )
    }
    #[test]
    fn normalized_sampling_and_integer_loads_obey_layout_and_sampler_selection() {
        for layout in [2, 3] {
            let image = fixture(0x51, layout, 0).unwrap();
            assert_eq!(image.fetch([1, 0]), Some([1., 0., 0., 1.]));
            assert_eq!(image.fetch([0, 1]), Some([1., 0., 0., 1.]));
            assert!(image.fetch([-1, 0]).is_none());
            assert!(image.fetch([0, 2]).is_none());
            assert_eq!(image.sample([-0.25, 0.25], [0, 0]).unwrap()[0], 0.);
            assert_eq!(image.sample([0.25, 0.25], [1, 0]).unwrap()[0], 1.);
            assert_eq!(
                fixture(0x51, layout, 1)
                    .unwrap()
                    .sample([-0.25, 0.25], [0, 0])
                    .unwrap()[0],
                1.
            );
            assert_eq!(
                fixture(0x62, layout, 0)
                    .unwrap()
                    .sample([0.5, 0.5], [0, 0])
                    .unwrap()[0],
                0.5
            );
            assert!(fixture(0x61, layout, 0).is_err());
            assert!(fixture(0x51, layout, 2).is_err());
        }
        assert!(fixture(0x51, 0, 0).is_err());
        let pools = [[Some(0); 3]; 2];
        assert!(matches!(
            capture(pools, None, 0, false, &|_, _| Ok(vec![0; 31])),
            Err("descriptor-length")
        ));
        assert!(matches!(
            capture(pools, None, 1, false, &|_, _| unreachable!()),
            Err("pool-range")
        ));
    }
}

#[test]
fn tiled_depth_mips_shrink_blocks_and_preserve_view_origin() {
    let pools = [
        [Some(0), Some(0x100), Some(0)],
        [Some(0), Some(0x200), Some(0)],
    ];
    let words = |w: [u32; 8]| w.into_iter().flat_map(u32::to_le_bytes).collect();
    for view in [0, 1] {
        let image = capture(pools, Some(0), 0, true, &|addr, n| match (addr, n) {
            (0x100, 32) => Ok(words([
                0x29 | (2 << 7) | (2 << 19) | (7 << 28),
                0x400,
                3 << 21,
                (1 << 28) | 8,
                (1 << 23) | 15,
                (1 << 31) | 15,
                0,
                0x10 | view,
            ])),
            (0x200, 32) => Ok(words([0x92, 0xd1, 256 << 12, 0, 0, 0, 0, 0])),
            (0x400, 1024) if view == 0 => Ok([0x55, 0, 0, 0].repeat(256)),
            (0x800, 512) => Ok([0, 255, 255, 255].repeat(128)),
            _ => Err("unexpected-read"),
        })
        .unwrap();
        if view == 0 {
            assert_eq!(image.sample_lod([0.5; 2], [0, 0], 0.5).unwrap()[0], 0.5);
        }
        let mip = image.level(1 - view).unwrap();
        assert_eq!(mip.size(), [8, 8]);
        assert_eq!(mip.fetch([7, 7]).unwrap()[0], 1.);
        assert!(mip.fetch([8, 7]).is_none());
        assert!(image.level(2 - view).is_none());
    }
}
