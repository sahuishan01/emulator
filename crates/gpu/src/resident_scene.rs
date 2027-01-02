//! Long random mixes of draws, clears, copies and uploads over surfaces that
//! alias each other. Keeping results on a device must never show.
use crate::{
    accel::{
        set_accelerator, tests::Mode, tests::MODE, Accelerator, HostDraw, HostFormat, HostSwizzle,
        ImageKind,
    },
    layered::{experimental_layered, layered_stats},
    methods::MethodState,
    resident::HostImage,
    ExecutionLimits, GpuAddressSpace, GpuVa, MethodWrite,
};
use emulator_memory::{AddressSpace, Permissions};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    rc::Rc,
};

/// Draws by a rule that depends on everything a real draw depends on: the
/// covered pixels, the texels, the vertices, and the old pixels if it blends.
#[derive(Default)]
struct Software {
    images: HashMap<u64, Vec<u8>>,
    calls: u32,
    draws: u32,
    passed: u64,
    /// Refuse every so many draws, as beyond a limit.
    refuse: Option<u32>,
    /// Lose everything at this call.
    fail: Option<u32>,
    junk: u8,
    /// Number of targets, depth and region of every draw.
    log: Rc<RefCell<Vec<(usize, bool, [u32; 4])>>>,
    /// Uploads, copies, reads and draws by their first letters.
    moves: Rc<RefCell<String>>,
}
fn swap(format: HostFormat, [a, b, c, d]: [u8; 4]) -> [u8; 4] {
    match format {
        HostFormat::Bgra8 => [c, b, a, d],
        HostFormat::Rgba8 | HostFormat::Rgb11f => [a, b, c, d],
        _ => panic!("{format:?}"),
    }
}
impl Software {
    fn image(&mut self, image: &HostImage) -> &mut Vec<u8> {
        self.junk = self.junk.wrapping_mul(5).wrapping_add(1);
        let junk = self.junk;
        // What nobody wrote has no particular value.
        self.images
            .entry(image.id)
            .or_insert_with(|| vec![junk; (image.size[0] * image.size[1] * 4) as usize])
    }
    fn call(&mut self) -> Result<(), &'static str> {
        for id in crate::retired_images() {
            self.images.remove(&id);
        }
        self.calls += 1;
        if self.fail == Some(self.calls) {
            self.images.clear();
            return Err("device-error");
        }
        Ok(())
    }
    fn rows(
        &mut self,
        image: &HostImage,
        [x0, y0, x1, y1]: [u32; 4],
        mut visit: impl FnMut(&mut [u8], std::ops::Range<usize>),
    ) {
        let n = (4 * (x1 - x0)) as usize;
        let width = image.size[0];
        let data = self.image(image);
        for (i, y) in (y0..y1).enumerate() {
            let at = (4 * (y * width + x0)) as usize;
            visit(&mut data[at..at + n], i * n..(i + 1) * n);
        }
    }
}
impl Accelerator for Software {
    fn upload(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        rows: &[u8],
    ) -> Result<(), &'static str> {
        self.call()?;
        self.moves.borrow_mut().push('u');
        self.rows(image, region, |d, at| d.copy_from_slice(&rows[at]));
        Ok(())
    }
    fn copy(
        &mut self,
        from: &HostImage,
        to: &HostImage,
        region: [u32; 4],
    ) -> Result<(), &'static str> {
        self.call()?;
        self.moves.borrow_mut().push('c');
        assert!((from.format, from.size) == (to.format, to.size) && from.id != to.id);
        let old = self.images[&from.id].clone();
        let (width, x0, y0) = (from.size[0], region[0], region[1]);
        let n = (4 * (region[2] - x0)) as usize;
        self.rows(to, region, |d, at| {
            let y = y0 + (at.start / n) as u32;
            let from = (4 * (y * width + x0)) as usize;
            d.copy_from_slice(&old[from..from + n]);
        });
        Ok(())
    }
    fn read(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        rows: &mut [u8],
    ) -> Result<(), &'static str> {
        self.call()?;
        self.moves.borrow_mut().push('r');
        self.rows(image, region, |d, at| rows[at].copy_from_slice(d));
        Ok(())
    }
    fn fill(
        &mut self,
        image: &HostImage,
        region: [u32; 4],
        texel: &[u8],
        mask: u32,
    ) -> Result<(), &'static str> {
        self.call()?;
        let mask = mask.to_le_bytes();
        self.rows(image, region, |d, _| {
            for (i, byte) in d.iter_mut().enumerate() {
                *byte = *byte & !mask[i % 4] | texel[i % 4] & mask[i % 4];
            }
        });
        Ok(())
    }
    fn marks(&mut self, _: &mut [u32; 256]) -> Result<(), &'static str> {
        self.call()
    }
    fn passed(&mut self) -> Result<u64, &'static str> {
        self.call()?;
        Ok(std::mem::take(&mut self.passed))
    }
    fn forget_passed(&mut self) -> Result<(), &'static str> {
        self.passed = 0;
        Ok(())
    }
    fn draw(&mut self, d: &HostDraw<'_>) -> Result<(), &'static str> {
        self.draws += 1;
        self.log
            .borrow_mut()
            .push((d.targets.len(), d.depth.is_some(), d.region));
        if self.refuse.is_some_and(|n| self.draws % n == 0) {
            return Err("device-limit");
        }
        self.call()?;
        let [w, h] = d.size;
        let outputs = d.targets;
        // Depths are found by row, because the image can be larger.
        let mut depths = d.depth.map(|z| {
            assert!(d.load && z.image.size[0] >= w && z.image.size[1] >= h);
            (z, std::mem::take(self.image(z.image)))
        });
        if !d.load {
            // The promise is that the whole image is replaced.
            outputs.iter().for_each(|i| drop(self.images.remove(&i.id)));
            assert_eq!(d.region, [0, 0, w, h]);
        }
        let mut olds: Vec<_> = outputs
            .iter()
            .map(|i| std::mem::take(self.image(i)))
            .collect();
        // A draw can read its own target as it was before.
        let before: HashMap<u64, Vec<u8>> = (outputs.iter().zip(&olds))
            .filter(|(o, _)| {
                d.textures
                    .iter()
                    .any(|t| t.images.iter().any(|i| i.id == o.id))
            })
            .map(|(o, old)| (o.id, old.clone()))
            .collect();
        let stride = 4 * (d.program.locations.len() + 1);
        let mut seed = 0u32;
        let mut edges = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
        for v in d.vertices.chunks_exact(stride) {
            let x = (v[0] / v[3] + 1.) / 2. * w as f32;
            let y = (v[1] / v[3] + 1.) / 2. * h as f32;
            edges = [
                edges[0].min(x),
                edges[1].min(y),
                edges[2].max(x),
                edges[3].max(y),
            ];
            for f in v {
                seed = (seed ^ f.to_bits()).wrapping_mul(0x0100_0193);
            }
        }
        for byte in d.banks.iter().flatten() {
            seed = (seed ^ u32::from(*byte)).wrapping_mul(0x0100_0193);
        }
        let [l, t, r, b] = edges;
        let mut passed = 0;
        let area = [0, 1, 2, 3].map(|i| match i {
            0 | 1 => d.region[i].max(d.scissor[i]),
            _ => d.region[i].min(d.scissor[i]),
        });
        for y in area[1]..area[3] {
            for x in area[0]..area[2] {
                let (cx, cy) = (x as f32 + 0.5, y as f32 + 0.5);
                if cx < l || cx >= r || cy < t || cy >= b {
                    continue;
                }
                if let Some((z, data)) = &mut depths {
                    let at = (4 * (y * z.image.size[0] + x)) as usize;
                    let word: &mut [u8] = &mut data[at..at + 4];
                    let old = u32::from_le_bytes((&*word).try_into().unwrap());
                    // One value for a draw is as good as any.
                    let (new, incoming, stored) = match z.image.format {
                        HostFormat::Depth24Stencil8 => {
                            let new = seed >> 8;
                            let kept = old & 0xff00_0000;
                            (new | kept, new as f32, (old & 0xff_ffff) as f32)
                        }
                        HostFormat::Depth32f => {
                            let new = (seed >> 8) as f32 / 16_777_215.;
                            (new.to_bits(), new, f32::from_bits(old))
                        }
                        format => panic!("{format:?}"),
                    };
                    let near = crate::depth::passes(z.function, incoming, stored);
                    let allowed = z.stencil.is_none_or(|s| {
                        assert_eq!(z.image.format, HostFormat::Depth24Stencil8);
                        let [a, b] = [s.reference, old >> 24].map(|v| (v & s.compare_mask) as f32);
                        crate::depth::passes(s.function, a, b)
                    });
                    let mut now = if allowed && near && z.write { new } else { old };
                    if let Some(s) = z.stencil {
                        let op = match (allowed, near) {
                            (false, _) => 0,
                            (_, false) => 1,
                            _ => 2,
                        };
                        let v = operate(1 + s.operations[op], old >> 24, s.reference);
                        let v = (old >> 24 & !s.write_mask) | (v & s.write_mask);
                        now = now & 0xff_ffff | v << 24;
                    }
                    word.copy_from_slice(&now.to_le_bytes());
                    if !(allowed && near) {
                        continue;
                    }
                }
                passed += 1;
                if olds.is_empty() {
                    continue;
                }
                let mut color = seed.to_le_bytes();
                for texture in d.textures {
                    let [tw, th] = texture.size;
                    // As in the program for arrays.
                    let layer = if texture.kind == ImageKind::Array {
                        (x % 2 + y % 2) as usize
                    } else {
                        0
                    };
                    let data: &[u8] = match texture.images.get(layer) {
                        Some(i) => before.get(&i.id).unwrap_or_else(|| &self.images[&i.id]),
                        None => &texture.texels[layer],
                    };
                    // An image can be larger than what the program sees.
                    let row = texture.images.get(layer).map_or(tw, |i| i.size[0]);
                    let at = (4 * (y % th * row + x % tw)) as usize;
                    let texel = data[at..at + 4].try_into().unwrap();
                    let texel = match texture.format {
                        HostFormat::Depth32f => texel,
                        HostFormat::Depth24Stencil8 => {
                            let depth = u32::from_le_bytes(texel) & 0xff_ffff;
                            (depth as f32 / 16_777_215.).to_le_bytes()
                        }
                        HostFormat::R32f => texel,
                        format => swap(format, texel),
                    };
                    for (out, lane) in color.iter_mut().zip(texture.swizzle) {
                        let v = match lane {
                            HostSwizzle::Zero => 0,
                            HostSwizzle::One => 255,
                            HostSwizzle::Red => texel[0],
                            HostSwizzle::Green => texel[1],
                            HostSwizzle::Blue => texel[2],
                            HostSwizzle::Alpha => texel[3],
                        };
                        *out = out.wrapping_mul(31).wrapping_add(v ^ (x + 3 * y) as u8);
                    }
                }
                let at = (4 * (y * w + x)) as usize;
                if d.targets[0].format == HostFormat::Rgb11f {
                    // Stores: with a blend every pixel chooses its images.
                    for (i, old) in olds.iter_mut().enumerate() {
                        if d.blends[0].is_none() || (x + y + i as u32) % 3 != 0 {
                            let value = (u32::from_le_bytes(color) ^ i as u32) & FINITE;
                            old[at..at + 4].copy_from_slice(&value.to_le_bytes());
                        }
                    }
                    continue;
                }
                let pixel: &mut [u8] = &mut olds[0][at..at + 4];
                if d.blends[0].is_some() {
                    let before = swap(d.targets[0].format, (&*pixel).try_into().unwrap());
                    for (out, v) in color.iter_mut().zip(before) {
                        *out = (*out / 2).wrapping_add(v.wrapping_mul(3));
                    }
                }
                let color = color.map(|v| v & FINITE as u8);
                pixel.copy_from_slice(&swap(d.targets[0].format, color));
            }
        }
        if let Some((z, data)) = depths {
            self.images.insert(z.image.id, data);
        }
        for (image, old) in outputs.iter().zip(olds) {
            self.images.insert(image.id, old);
        }
        self.passed += if d.count { passed } else { 0 };
        Ok(())
    }
}

const WIDTH: u32 = 64;
const HEIGHT: u32 = 32;
const SURFACE: u64 = 0x2000;
/// Texture descriptors, then one constant bank for each of them.
const TABLES: u64 = 2 << 32;
/// The same memory again.
const ALIAS: u64 = 3 << 32;
/// Four separate surfaces, one across two of them, and one that is another
/// mapping of the third.
const SURFACES: [u64; 6] = [
    TABLES + 0x1000,
    TABLES + 0x3000,
    TABLES + 0x5000,
    TABLES + 0x7000,
    TABLES + 0x2000,
    ALIAS + 0x5000,
];
/// Depths from zero to one as floats, which nothing else is written over.
const FLOAT_DEPTH: u64 = TABLES + 0x9000;
/// Packed depths that are never anything else.
const PACKED_DEPTH: u64 = TABLES + 0xb000;
/// Counts of samples, one for each step of two submissions.
const REPORTS: u64 = TABLES + 0xd000;
const MEMORY: usize = 0xe000;
/// What the draws of a run use.
#[derive(Clone, Copy, Debug, Default)]
struct Scene {
    tiled: bool,
    /// A third of the draws store to the three layers of an image across the
    /// first three surfaces.
    stores: bool,
    /// Half of the draws have a depth attachment. It needs tiles.
    depth: bool,
}
const ROWS: Scene = Scene {
    tiled: false,
    stores: false,
    depth: false,
};
const TILES: Scene = Scene {
    tiled: true,
    ..ROWS
};
const STORES: Scene = Scene {
    stores: true,
    ..TILES
};
const DEPTHS: Scene = Scene {
    depth: true,
    ..TILES
};
const EVERYTHING: Scene = Scene {
    depth: true,
    ..STORES
};
/// Clears a bit of every exponent of three packed numbers.
const FINITE: u32 = 0xb5b5_b5b5;
/// Fragment programs that store to all layers, and to some of them.
const STORE_PROGRAMS: [u32; 2] = [0x1000, 0x1200];
/// Samples one of the first three surfaces as a layer of the image for stores.
const LAYER_PROGRAM: u32 = 0x1400;
/// Its bank, away from those of the other sources.
const LAYER_BANK: u32 = 0x200;
/// Code that picks a layer by the position and leaves its texel in 0 to 3.
fn layer_code() -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let integer = |r: u64| 0x5cb0 << 48 | 3 << 39 | r << 20 | 7 << 16 | 0xa00 | r;
    let at_most_one = |r: u64| 0x3860 << 48 | 7 << 39 | 0x3f800 << 20 | 7 << 16 | r << 8 | r;
    let odd = |r: u64| 0x0400 << 48 | 1 << 20 | 7 << 16 | r << 8 | r;
    vec![
        load(0x70, 8),
        load(0x74, 9),
        integer(8),
        integer(9),
        odd(8),
        odd(9),
        0x5c10 << 48 | 9 << 20 | 7 << 16 | 8 << 8 | 4,
        load(0x80, 5),
        load(0x84, 6),
        // An array: the layer and X from register 4 on, then Y.
        0xd8 << 56 | 7 << 53 | 4 << 50 | 2 << 28 | 6 << 20 | 7 << 16 | 4 << 8,
        // Other draws leave bits that are no number, which this makes one.
        at_most_one(0),
        at_most_one(1),
        at_most_one(2),
        at_most_one(3),
        0xe300_0000_0007_000f,
    ]
}
/// Discards the pixels of odd columns and samples a texture for the others.
const ODD_PROGRAM: u32 = 0x1600;
fn odd_code() -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    vec![
        load(0x70, 8),
        0x5cb0 << 48 | 3 << 39 | 8 << 20 | 7 << 16 | 0xa00 | 8,
        0x010 << 52 | 1 << 20 | 0xf << 12 | 7 << 16 | 13,
        0x5c40_2000_00d7_08ff,
        0xe330_0000_0008_000f,
        load(0x80, 4),
        load(0x84, 5),
        0xd8 << 56 | 1 << 53 | 4 << 50 | 2 << 28 | 5 << 20 | 7 << 16 | 4 << 8,
        0xe300_0000_0007_000f,
    ]
}
/// Like the first program, but exporting colors for two targets.
const WIDE_PROGRAM: u32 = 0x2800;
/// Four programs that export a sampled color, each with other channels first,
/// and one that exports the colors of all of them for four targets.
const TARGET_PROGRAMS: [u32; 5] = [0x3000, 0x3100, 0x3200, 0x3300, 0x3400];
fn target_code(outputs: &[u64]) -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let mov = |d: u64, b: u64| 0x5c98 << 48 | 0xf << 39 | b << 20 | 7 << 16 | d;
    let mut code = vec![
        load(0x80, 16),
        load(0x84, 17),
        0xd8 << 56 | 1 << 53 | 4 << 50 | 18 << 28 | 17 << 20 | 7 << 16 | 16 << 8 | 16,
    ];
    for (i, turn) in outputs.iter().enumerate() {
        code.extend((0..4).map(|c| mov(4 * i as u64 + c, 16 + (c + turn) % 4)));
    }
    code.push(0xe300_0000_0007_000f);
    code
}
/// Red on the front of a triangle, and green by a varying on both sides.
const SIDE_PROGRAM: u32 = 0x1800;
fn side_code() -> Vec<u64> {
    let value = |d: u64, v: u64| 0x010 << 52 | v << 20 | 0xf << 12 | 7 << 16 | d;
    let one = 1f32.to_bits().into();
    vec![
        // The side, uninterpolated, is all bits or none.
        0xe083_ff80_0ff7_ff00 | 0x3fc << 28 | 4,
        value(3, one),
        0x5c47 << 48 | 3 << 20 | 7 << 16 | 4 << 8,
        0xe003_ff80_0ff7_ff00 | 0x80 << 28 | 1,
        value(2, 0),
        0xe300_0000_0007_000f,
    ]
}
/// Samples a volume at coordinates that go beyond its edges.
const VOLUME_PROGRAM: u32 = 0x1900;
const VOLUME_BANK: u32 = 0x300;
/// Four samplers of 32 bytes.
const VOLUME_SAMPLERS: u32 = 0x400;
const VOLUME: [u32; 3] = [20, 9, 5];
fn volume_code() -> Vec<u64> {
    let add = |a: u64, b: u64, d: u64| 0x5c58 << 48 | b << 20 | 7 << 16 | a << 8 | d;
    vec![
        0xe003_ff80_0ff7_ff00 | 0x80 << 28 | 8,
        0xe003_ff80_0ff7_ff00 | 0x84 << 28 | 9,
        add(8, 9, 4),
        add(4, 9, 5),
        add(5, 4, 6),
        // At level zero.
        0xc038 << 48 | 1 << 55 | 2 << 36 | 15 << 31 | 4 << 28 | 0xff << 20 | 7 << 16 | 4 << 8,
        0xe300_0000_0007_000f,
    ]
}
/// Samples a cube in the direction of a varying plus three constants.
const CUBE_PROGRAM: u32 = 0x1a00;
/// Where the indices of a draw with many triangles start, and their number.
const MANY_INDICES: u32 = 0x5000;
const MANY: u32 = 3 * 5000;
/// The side of a face.
const CUBE: u32 = 16;
/// How to filter, and what to do at edges.
const CUBE_SAMPLERS: [(u32, u32); 4] = [(2, 3), (1, 3), (2, 2), (2, 1)];
/// What is added to the direction, for each bank.
fn cube_middle(bank: usize) -> [f32; 3] {
    let bit = |n: usize| if bank >> n & 1 != 0 { 1. } else { -1. };
    let near = [0.31, 0.12][bank >> 1 & 1];
    match bank >> 2 {
        0 => [-0.52, -0.47, near * bit(0)],
        _ => [0.6 * bit(0) - 0.5, 0.7 * bit(1) - 0.5, 0.55],
    }
}
fn cube_code() -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let add =
        |a: u64, word: u64, d: u64| 0x4c58 << 48 | 2 << 34 | word << 20 | 7 << 16 | a << 8 | d;
    vec![
        load(0x80, 8),
        load(0x84, 9),
        add(8, 8, 4),
        add(9, 9, 5),
        add(0xff, 10, 6),
        // At level zero, with the handle in word four.
        0xc038 << 48 | 1 << 55 | 4 << 36 | 15 << 31 | 6 << 28 | 0xff << 20 | 7 << 16 | 4 << 8,
        0xe300_0000_0007_000f,
    ]
}
/// Samples a cube with levels, at one that grows to the right.
const CUBE_LEVEL_PROGRAM: u32 = 0x1d00;
fn cube_level_code() -> Vec<u64> {
    let mut code = cube_code();
    // The first varying plus word six, next to the third coordinate.
    code[5] = 0x4c58 << 48 | 2 << 34 | 6 << 20 | 7 << 16 | 8 << 8 | 7;
    // Four components, with the handle in word five.
    code[6] = 0xd8 << 56 | 13 << 53 | 4 << 50 | 5 << 36 | 2 << 28 | 6 << 20 | 7 << 16 | 4 << 8;
    code.push(0xe300_0000_0007_000f);
    code
}
/// Goes on by a table that the column chooses from.
const JUMP_PROGRAM: u32 = 0x1b00;
/// Of the table, in words of bank 2.
const JUMP_TABLE: u64 = 16;
/// Instructions the table leads to. The third samples a texture.
const JUMPS: [usize; 4] = [11, 13, 15, 19];
fn jump_at(i: usize) -> usize {
    8 + i / 3 * 32 + i % 3 * 8
}
fn jump_code() -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let value =
        |d: u64, v: f32| 0x010 << 52 | u64::from(v.to_bits()) << 20 | 0xf << 12 | 7 << 16 | d;
    let end = |from: usize| {
        0xe240 << 48 | ((jump_at(20) - jump_at(from) - 8) as u64) << 20 | 7 << 16 | 0xf
    };
    vec![
        value(1, 0.),
        value(2, 1.),
        value(3, 1.),
        load(0x70, 8),
        0x5cb0 << 48 | 3 << 39 | 8 << 20 | 7 << 16 | 0xa00 | 8,
        0x0400 << 48 | 7 << 20 | 7 << 16 | 8 << 8 | 8,
        0x1c00 << 48 | 0xffff_ffff << 20 | 7 << 16 | 8 << 8 | 8,
        0x3820 << 48 | 7 << 39 | 3 << 20 | 7 << 16 | 8 << 8 | 8,
        0x3848 << 48 | 2 << 20 | 7 << 16 | 8 << 8 | 8,
        0xef94 << 48 | 2 << 36 | (4 * JUMP_TABLE) << 20 | 7 << 16 | 8 << 8 | 9,
        0xe250 << 48 | 7 << 16 | 9 << 8 | 0xf,
        value(0, 0.2),
        end(12),
        value(0, 0.4),
        end(14),
        load(0x80, 4),
        load(0x84, 5),
        0xd8 << 56 | 1 << 53 | 4 << 50 | 2 << 28 | 5 << 20 | 7 << 16 | 4 << 8,
        end(18),
        value(0, 1.),
        0xe300_0000_0007_000f,
    ]
}
/// Exports a depth that grows to the right, and colors that go nowhere.
/// Discards some columns.
const DEPTH_PROGRAM: u32 = 0x1e00;
/// Mixed 2D/Array shader reading PrimitiveId (0x60) and Layer (0x64).
const MIXED_ARRAY_PROGRAM: u32 = 0x2000;
/// Quad-shuffle + Y_DIRECTION fragment shader.
const SHFL_PROGRAM: u32 = 0x2200;
/// `TldsArray` with `mask = 0` (1-comp and 3-comp).
const TLDS_ARRAY_PROGRAM: u32 = 0x2300;
/// Computed-coordinate `SurfaceStore` to `RGB11_FLOAT` with dynamic layer.
const STORAGE_RGB11_PROGRAM: u32 = 0x2400;
/// `SurfaceStore` + colliding `SurfaceMax` to `R32_UINT` 2D array.
const STORAGE_R32_MAX_PROGRAM: u32 = 0x2600;
/// Fetches a packed word: a normalized channel, an integer and a constant.
/// Shows how the product of a pixel's coordinates changes within its quad.
const DIFFERENCE_PROGRAM: u32 = 0x4e00;
const INTEGER_PROGRAM: u32 = 0x3900;
/// The same with all 32 bits of an integer, from an array.
const WIDE_INTEGER_PROGRAM: u32 = 0x3a00;
const INTEGER_BANKS: [u32; 3] = [0x1e0, 0x1f0, 0x1f4];
/// Reads whole bytes with a sampler, and a bank with such a view.
const BYTE_PROGRAM: u32 = 0x8e00;
const BYTE_BANK: u32 = 0xd680;
const BYTE_TEXTURE: u32 = 25;
/// A vertex program that goes on by a table its vertex number chooses from.
const VERTEX_JUMP_PROGRAM: u32 = 0x4f00;
/// Its table, from there.
const VERTEX_TABLE: u32 = 0xf0;
fn vertex_jump_code() -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xefd9_ff80_0007_ff00 | attr << 20 | d;
    vec![
        0xefd8_7f80_0007_ff00 | 0x2fc << 20 | 8,
        // The lowest of the number and one.
        0x3820 << 48 | 7 << 39 | 1 << 20 | 7 << 16 | 8 << 8 | 8,
        0x3848 << 48 | 2 << 20 | 7 << 16 | 8 << 8 | 8,
        0xef94 << 48 | 2 << 36 | u64::from(VERTEX_TABLE) << 20 | 7 << 16 | 8 << 8 | 9,
        0xe250 << 48 | 7 << 16 | 9 << 8 | 0xf,
        // Two ways to the same instructions.
        0x50b0_0000_0007_0f00,
        load(0x80, 0),
        0xeff1_ff80_0707_ff00,
        load(0x90, 4),
        0xeff1_ff80_0807_ff04,
        0xe300_0000_0007_000f,
    ]
}
/// A vertex program that takes the slice to draw to from a bank, and a bank for
/// each slice right behind it.
const SLICE_VERTEX_PROGRAM: u32 = 0x9000;
fn slice_vertex_code() -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xefd9_ff80_0007_ff00 | attr << 20 | d;
    vec![
        load(0x80, 0),
        0xeff1_ff80_0707_ff00,
        load(0x90, 4),
        0xeff1_ff80_0807_ff04,
        0x4c98_0780_0007_0000 | 2 << 34 | 8,
        0xeff0_7f80_0007_ff00 | 0x64 << 20 | 8,
        0xe300_0000_0007_000f,
    ]
}
/// Vertex programs that fetch their own vertices by a pointer in bank 2: by
/// number, by an attribute, and by what they loaded from a place of their own.
const FETCH_PROGRAMS: [u32; 3] = [0x9800, 0x9a00, 0x9c00];
/// The pointer, to the second of [`SLOPE_CORNERS`].
const FETCH_BANK: u32 = 0x9e00;
/// The usual two triangles as a strip, with a seam of triangles without area.
const STRIP: [u8; 11] = [0, 1, 2, 2, 2, 3, 3, 3, 3, 4, 5];
const STRIP_INDICES: u32 = FETCH_BANK + 8;
/// The triangles of a strip of six vertices, and of a list of nine.
const OF_STRIP: [u8; 12] = [0, 1, 2, 1, 3, 2, 2, 3, 4, 3, 5, 4];
const OF_LIST: [u8; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 8];
/// The usual six vertices of 32 bytes, and the first three again.
const NINE_CORNERS: u32 = FETCH_BANK + 0x40;
/// Vertex programs whose colours come from textures: with a sampler, from a
/// layer of an array, and from a view with integers.
const TEXTURE_VERTEX_PROGRAMS: [u32; 3] = [0xa000, 0xa200, 0xa400];
fn texture_vertex_code(way: usize) -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xefd9_ff80_0007_ff00 | attr << 20 | d;
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | PT_GUARD | d;
    let texs = |kind: u64, handle: u64, a: u64| {
        0xd8 << 56
            | kind << 53
            | 4 << 50
            | handle << 36
            | 10 << 28
            | 5 << 20
            | PT_GUARD
            | a << 8
            | 8
    };
    let mut code = vec![load(0x80, 0), 0xeff1_ff80_0707_ff00, load(0x90, 4)];
    match way {
        0 => code.push(texs(1, 0, 4)),
        1 => code.extend([mov32i(3, 1), texs(7, 2, 3)]),
        _ => code.extend([
            mov32i(4, 3),
            mov32i(5, 6),
            0xda40 << 48 | 2 << 36 | 10 << 28 | 5 << 20 | PT_GUARD | 4 << 8 | 8,
            // The integer as a number, and then as a fraction.
            0x5cb8 << 48 | 9 << 20 | PT_GUARD | 0xa << 8 | 9,
            0x1e00 << 48 | u64::from((1f32 / 255.).to_bits()) << 20 | PT_GUARD | 9 << 8 | 9,
            mov32i(10, 0.5f32.to_bits()),
            mov32i(11, 1f32.to_bits()),
        ]),
    }
    code.extend([0xeff1_ff80_0807_ff08, 0xe300_0000_0007_000f]);
    code
}
/// Vertex programs that do more than write a position and varyings. Each has
/// the depth 0 and the W 1, which the first two write themselves.
const OUTPUT_PROGRAMS: [u32; 5] = [0xa700, 0xa800, 0xa900, 0xaa00, 0xab00];
fn output_code(way: usize) -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xefd9_ff80_0007_ff00 | attr << 20 | d;
    let store =
        |attr: u64, count: u64, d: u64| 0xeff0_7f80_0007_ff00 | (count - 1) << 47 | attr << 20 | d;
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | PT_GUARD | d;
    let zw = store(0x78, 2, 2);
    let mut code = vec![load(0x80, 0), mov32i(2, 0), mov32i(3, 1f32.to_bits())];
    code.push(store(0x70, 2, 0));
    match way {
        0 => code.push(zw),
        // Two clip distances, which are positive on one side only.
        1 => code.extend([zw, store(0x2c0, 2, 0)]),
        // Never written.
        2 => code.push(zw | 8 << 16),
        // A layer and a size of points that the header does not tell of.
        3 => code.extend([zw, store(0x64, 1, 3), store(0x6c, 1, 3)]),
        // A layer that is declared, but never written.
        _ => code.extend([zw, store(0x64, 1, 3) | 8 << 16]),
    }
    code.extend([load(0x90, 4), store(0x80, 4, 4), 0xe300_0000_0007_000f]);
    code
}
/// Shows the first varying as it is.
const VARYING_PROGRAM: u32 = 0xa600;
fn varying_code() -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let mut code: Vec<_> = (0..4).map(|i| ipa(0x80 + 4 * i, i)).collect();
    code.push(0xe300_0000_0007_000f);
    code
}
fn fetch_code(way: usize) -> Vec<u64> {
    let load = |kind: u64, at: u64, a: u64, d: u64| {
        (0xeed0 | kind) << 48 | 1 << 45 | at << 20 | PT_GUARD | a << 8 | d
    };
    let word = |at: u64, d: u64| 0x4c98 << 48 | 0xf << 39 | 2 << 34 | at << 20 | PT_GUARD | d;
    let shl = |d: u64, a: u64, by: u64| 0x3848 << 48 | by << 20 | PT_GUARD | a << 8 | d;
    let add = |d: u64, a: u64, b: u64| 0x5c10 << 48 | b << 20 | PT_GUARD | a << 8 | d;
    let f2i = |d: u64| 0x5cb0 << 48 | 3 << 39 | d << 20 | PT_GUARD | 0xa00 | d;
    let mut code = match way {
        1 => vec![
            0xefd8_ff80_0007_ff00 | 0x90 << 20 | 8,
            f2i(8),
            f2i(9),
            shl(9, 9, 1),
            add(8, 8, 9),
        ],
        _ => vec![0xefd8_7f80_0007_ff00 | 0x2fc << 20 | 8],
    };
    let point = [
        // With a carry from one half to the other.
        1 << 47 | add(2, 2, 8),
        1 << 43 | add(3, 3, 0xff),
    ];
    code.extend([shl(8, 8, 5), word(0, 2), word(1, 3)]);
    code.extend(point);
    if way == 2 {
        // This is zero, but only the vertex knows.
        code.push(load(4, 24, 2, 8));
        code.extend(point);
    }
    code.extend([
        load(6, 0, 2, 4),
        0xeff1_ff80_0707_ff04,
        load(6, 16, 2, 4),
        // The upper half of the last number.
        load(2, 30, 2, 7),
        shl(7, 7, 16),
        0xeff1_ff80_0807_ff04,
        0xe300_0000_0007_000f,
    ]);
    code
}
fn integer_code(array: bool, sampled: bool) -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let f2i = |d: u64, src: u64| 0x5cb0 << 48 | 3 << 39 | src << 20 | 7 << 16 | 0xa00 | d;
    let i2f = |d: u64, b: u64| 0x5cb8 << 48 | b << 20 | 7 << 16 | 0xa << 8 | d;
    let and = |d: u64, a: u64, imm: u32| 0x0400 << 48 | u64::from(imm) << 20 | 7 << 16 | a << 8 | d;
    let fmul_i = |d: u64, a: u64, imm: f32| {
        0x1e00 << 48 | u64::from(imm.to_bits()) << 20 | 7 << 16 | a << 8 | d
    };
    let mut code = vec![
        ipa(0x70, 4),
        ipa(0x74, 5),
        f2i(4, 4),
        f2i(5, 5),
        // Red and green in the first two registers, blue in the third.
        match array {
            false => 0xda40 << 48 | 2 << 36 | 2 << 28 | 5 << 20 | 7 << 16 | 4 << 8,
            true => 0xdb00 << 48 | 2 << 36 | 2 << 28 | 4 << 20 | 7 << 16 | 0xff << 8,
        },
        // The lowest bits only survive if the whole number does.
        and(1, 1, 255),
        i2f(1, 1),
        fmul_i(1, 1, 1. / 255.),
        i2f(2, 2),
        fmul_i(2, 2, 0.25),
        0x010 << 52 | 0x3f80_0000 << 20 | 0xf << 12 | 7 << 16 | 3,
        0xe300_0000_0007_000f,
    ];
    if sampled {
        code[2] = fmul_i(4, 4, 1. / WIDTH as f32);
        code[3] = fmul_i(5, 5, 1. / HEIGHT as f32);
        code[4] = 0xd840 << 48 | 2 << 36 | 2 << 28 | 5 << 20 | 7 << 16 | 4 << 8;
    }
    if array {
        let red = [and(0, 0, 255), i2f(0, 0), fmul_i(0, 0, 1. / 255.)];
        code.splice(5..5, red);
    }
    code
}
/// Reads the depth and the stencil of a pixel, by one handle each.
const BOTH_PROGRAM: u32 = 0x9600;
fn both_code() -> Vec<u64> {
    let mut code = integer_code(false, false);
    let read = 0xda40 << 48 | 4 << 36 | 8 << 28 | 5 << 20 | 7 << 16 | 4 << 8 | 6;
    code.insert(5, read);
    // The stencil instead of blue.
    let to = code.len() - 4;
    code[to] = 0x5cb8 << 48 | 7 << 20 | 7 << 16 | 0xa << 8 | 2;
    code[to + 1] = 0x1e00 << 48 | u64::from((1f32 / 255.).to_bits()) << 20 | 7 << 16 | 2 << 8 | 2;
    code
}
/// Programs that read an array with more layers than a device gets: never, on
/// some pixels, and on all of them.
const GUARDED_PROGRAMS: [u32; 3] = [0x3b00, 0x3c80, 0x3e00];
const GUARDED_BANK: u32 = 0x360;
fn guarded_code(i: usize) -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | 7 << 16 | d;
    let (limit, guard) = [(8f32, 0), (0.5, 0), (8., 7)][i];
    let limit = u64::from(limit.to_bits() >> 12);
    vec![
        ipa(0x80, 10),
        ipa(0x80, 5),
        ipa(0x84, 6),
        mov32i(4, 3),
        ipa(0x84, 0),
        mov32i(1, 0.25f32.to_bits()),
        mov32i(2, 0.5f32.to_bits()),
        mov32i(3, 1f32.to_bits()),
        // P0 = register 10 is greater than the limit.
        0x36b4 << 48 | 7 << 39 | limit << 20 | 7 << 16 | 10 << 8 | 7,
        // Red from the third layer, without derivatives.
        0xc038 << 48 | 1 << 55 | 2 << 36 | 1 << 31 | 3 << 28 | 0xff << 20 | guard << 16 | 4 << 8,
        0xe300_0000_0007_000f,
    ]
}
/// Vertices of rectangles that reach beyond the depths that are visible: Z and
/// W of their corners. The last ones reach behind the viewer.
const SLOPES: u32 = 0x4000;
const SLOPE_CORNERS: [[[f32; 2]; 4]; 4] = [
    [[-0.5, 1.], [1.5, 1.], [-0.3, 1.], [1.6, 1.]],
    [[0.1, 1.], [0.8, 1.], [0.9, 1.], [0.2, 1.]],
    [[-0.5, 0.5], [2.5, 2.], [0.1, 1.], [1.5, 1.2]],
    [[-0.4, -0.2], [1., 2.], [0.5, 1.], [0.9, 1.5]],
];
/// Stores to two images, one after the other.
const STORAGE_PAIR_PROGRAM: u32 = 0x3700;
/// Read colours from global memory by a pointer to a pointer in bank 2. The
/// second chooses the address by the column.
const GLOBAL_PROGRAMS: [u32; 2] = [0x4900, 0x4b00];
const GLOBAL_BANK: u32 = 0x780;
const PT_GUARD: u64 = 7 << 16;
fn global_code(by_column: bool) -> Vec<u64> {
    let load = |kind: u64, at: u64, guard: u64, a: u64, d: u64| {
        (0xeed0 | kind) << 48 | 1 << 45 | at << 20 | guard << 16 | a << 8 | d
    };
    let word = |at: u64, d: u64| 0x4c98 << 48 | 0xf << 39 | 2 << 34 | at << 20 | PT_GUARD | d;
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let mov32i =
        |d: u64, v: i32| 0x010 << 52 | u64::from(v as u32) << 20 | PT_GUARD | 0xf << 12 | d;
    let half = u64::from(0.5f32.to_bits() >> 12);
    let mut code = vec![
        word(0, 4),
        word(1, 5),
        // Eight less, as a sum of two words with a carry between them.
        mov32i(11, -8),
        mov32i(12, -1),
        0x5c10_8000_00b7_0404,
        0x5c10_0800_00c7_0505,
        load(5, 16, 7, 4, 6),
        // Four words into the colour.
        load(6, 0, 7, 6, 0),
        ipa(0x80, 10),
        // P0 = register 10 is greater than a half. Then green is another word.
        0x36b4 << 48 | 7 << 39 | half << 20 | PT_GUARD | 10 << 8 | 7,
        load(4, 16, 0, 6, 1),
    ];
    if by_column {
        code.extend([
            ipa(0x70, 8),
            0x5cb0 << 48 | 3 << 39 | 8 << 20 | PT_GUARD | 0xa00 | 8,
            0x0400 << 48 | 4 << 20 | PT_GUARD | 8 << 8 | 8,
            0x5c10 << 48 | 8 << 20 | PT_GUARD | 6 << 8 | 6,
            load(4, 16, 7, 6, 2),
        ]);
    }
    code.push(0xe300_0000_0007_000f);
    code
}
/// Red from a varying that the vertices do not have: never, for some pixels,
/// for all of them.
/// Programs that make one level of a chain from the one before, which their
/// bank names: by texel, and with the sampler.
const CHAIN_PROGRAMS: [u32; 2] = [0x8b00, 0x8c00];
/// Samples the chain at level zero on the left up to four on the right.
const CHAIN_READ_PROGRAM: u32 = 0x8d00;
/// One bank for each level but the first, and for both programs.
const CHAIN_BANKS: u32 = 0xd800;
const CHAIN_TEXTURE: u32 = 28;
/// For a texture of a single texel, which comes after the chain.
const TEXEL_BANK: u32 = 0xd700;
/// Where each level is from the first surface on, and its GOBs in height.
const CHAIN: [(u64, u32); 5] = [(0, 1), (0x2000, 1), (0x2800, 0), (0x2a00, 0), (0x2c00, 0)];
fn chain_read_code() -> Vec<u64> {
    let mut code = chain_code(true);
    let twice = |from: u64| 0x5c58 << 48 | from << 20 | 7 << 16 | from << 8 | 8;
    code.splice(2..3, [twice(4), twice(8)]);
    code
}
fn chain_code(sampled: bool) -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let f2i = |d: u64| 0x5cb0 << 48 | 3 << 39 | d << 20 | 7 << 16 | 0xa00 | d;
    let twice = |d: u64| 0x5c10 << 48 | d << 20 | 7 << 16 | d << 8 | d;
    let level = 0x4c98 << 48 | 0xf << 39 | 2 << 34 | 3 << 20 | 7 << 16 | 8;
    let read = |op: u64, kind: u64| {
        op << 56 | kind << 53 | 4 << 50 | 2 << 36 | 2 << 28 | 8 << 20 | 7 << 16 | 4 << 8
    };
    let end = 0xe300_0000_0007_000f;
    if sampled {
        return vec![ipa(0x80, 4), ipa(0x84, 5), level, read(0xd8, 3), end];
    }
    vec![
        ipa(0x70, 4),
        ipa(0x74, 5),
        f2i(4),
        f2i(5),
        twice(4),
        twice(5),
        level,
        read(0xda, 5),
        end,
    ]
}
const ABSENT_PROGRAMS: [u32; 3] = [0x4600, 0x4700, 0x4800];
fn absent_code(i: usize) -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff0_ff00 | attr << 28 | d;
    let value =
        |d: u64, v: f32| 0x010 << 52 | u64::from(v.to_bits()) << 20 | 0xf << 12 | PT_GUARD | d;
    let (limit, guard) = [(8f32, 0), (0.5, 0), (8., 7)][i];
    let limit = u64::from(limit.to_bits() >> 12);
    vec![
        ipa(0x80, 10) | PT_GUARD,
        ipa(0x84, 1) | PT_GUARD,
        value(0, 0.75),
        value(2, 0.5),
        value(3, 1.),
        0x36b4 << 48 | 7 << 39 | limit << 20 | PT_GUARD | 10 << 8 | 7,
        ipa(0x98, 0) | guard << 16,
        0xe300_0000_0007_000f,
    ]
}
fn storage_pair_code() -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let f2i = |d: u64, src: u64| 0x5cb0 << 48 | 3 << 39 | src << 20 | 7 << 16 | 0xa00 | d;
    let iadd_i =
        |d: u64, a: u64, imm: u32| 0x1c00 << 48 | u64::from(imm) << 20 | 7 << 16 | a << 8 | d;
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | 7 << 16 | d;
    let store = 0xeb20 << 48 | 15 << 39 | 4 << 33 | 15 << 20 | 7 << 16 | 8 << 8;
    let guarded = |word: u64| word & !(7 << 16);
    vec![
        ipa(0x70, 4),
        ipa(0x74, 5),
        f2i(8, 4),
        f2i(9, 5),
        iadd_i(8, 8, 1),
        mov32i(10, 0),
        mov32i(15, 13),
        iadd_i(0, 9, 0x100),
        store,
        // Every other column, with the handle set under the same guard.
        mov32i(13, 1),
        0x5c40_2000_00d7_08ff,
        guarded(mov32i(15, 14)),
        iadd_i(0, 8, 0x2000),
        guarded(store),
        0xe300_0000_0007_000f,
    ]
}
fn tlds_array_code() -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let f2i = |d: u64, src: u64| 0x5cb0 << 48 | 3 << 39 | src << 20 | 7 << 16 | 0xa00 | d;
    let iadd = |d: u64, a: u64, b: u64| 0x5c10 << 48 | b << 20 | 7 << 16 | a << 8 | d;
    let fadd = |d: u64, a: u64, b: u64| 0x5c58 << 48 | b << 20 | 7 << 16 | a << 8 | d;
    let lop_and =
        |d: u64, a: u64, imm: u32| 0x0400 << 48 | u64::from(imm) << 20 | 7 << 16 | a << 8 | d;
    let tlds = |d0: u64, d1: u64, a: u64, b: u64, handle: u64| {
        0xdb00 << 48 | handle << 36 | d1 << 28 | b << 20 | 7 << 16 | a << 8 | d0
    };
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | 7 << 16 | d;
    vec![
        ipa(0x70, 4),
        ipa(0x74, 5),
        f2i(6, 5),
        f2i(5, 4),
        iadd(7, 5, 6),
        lop_and(4, 7, 1),
        lop_and(5, 5, 15),
        lop_and(6, 6, 15),
        tlds(0, 2, 4, 5, 2),
        tlds(7, 0xff, 4, 5, 2),
        fadd(0, 0, 7),
        mov32i(3, 1.0f32.to_bits()),
        0xe300_0000_0007_000f,
    ]
}
fn storage_rgb11_code() -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let f2i = |d: u64, src: u64| 0x5cb0 << 48 | 3 << 39 | src << 20 | 7 << 16 | 0xa00 | d;
    let iadd_i =
        |d: u64, a: u64, imm: u32| 0x1c00 << 48 | u64::from(imm) << 20 | 7 << 16 | a << 8 | d;
    let lop_and =
        |d: u64, a: u64, imm: u32| 0x0400 << 48 | u64::from(imm) << 20 | 7 << 16 | a << 8 | d;
    let fmul_i = |d: u64, a: u64, imm: f32| {
        0x1e << 56 | u64::from(imm.to_bits()) << 20 | 7 << 16 | a << 8 | d
    };
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | 7 << 16 | d;
    let store = 0xeb20 << 48 | 12 << 39 | 4 << 33 | 15 << 20 | 7 << 16 | 8 << 8 | 0;
    vec![
        ipa(0x70, 4),
        ipa(0x74, 5),
        f2i(8, 4),
        f2i(9, 5),
        iadd_i(8, 8, 1),   // Non-pixel X and out-of-bounds on right edge.
        lop_and(10, 9, 1), // Dynamic layer 0 or 1.
        mov32i(12, 8),
        fmul_i(0, 4, 0.5 / WIDTH as f32),
        mov32i(1, 0.5f32.to_bits()),
        mov32i(2, 0.75f32.to_bits()),
        store,
        0xe300_0000_0007_000f,
    ]
}
fn storage_r32_max_code() -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let f2i = |d: u64, src: u64| 0x5cb0 << 48 | 3 << 39 | src << 20 | 7 << 16 | 0xa00 | d;
    let iadd = |d: u64, a: u64, b: u64| 0x5c10 << 48 | b << 20 | 7 << 16 | a << 8 | d;
    let iadd_i =
        |d: u64, a: u64, imm: u32| 0x1c00 << 48 | u64::from(imm) << 20 | 7 << 16 | a << 8 | d;
    let lop_and =
        |d: u64, a: u64, imm: u32| 0x0400 << 48 | u64::from(imm) << 20 | 7 << 16 | a << 8 | d;
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | 7 << 16 | d;
    let store = 0xeb20 << 48 | 15 << 39 | 4 << 33 | 15 << 20 | 7 << 16 | 8 << 8 | 0;
    let max = 0xeb50 << 48 | 15 << 39 | 4 << 33 | 2 << 24 | 7 << 16 | 11 << 8 | 1;
    vec![
        ipa(0x70, 4),
        ipa(0x74, 5),
        f2i(8, 4),
        f2i(9, 5),
        mov32i(10, 0),
        mov32i(15, 13),
        iadd(0, 8, 9),
        iadd_i(0, 0, 0x1000_0001),
        store,
        lop_and(11, 8, !1),
        iadd_i(12, 9, 0),
        mov32i(13, 1),
        iadd(1, 8, 8),
        iadd(1, 1, 9),
        iadd_i(1, 1, 100),
        max,
        0xe300_0000_0007_000f,
    ]
}
fn shfl_code() -> Vec<u64> {
    let ipa = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let shfl = |d: u64, a: u64, lane: u64| {
        0xef17 << 48 | 0x1c03 << 34 | 15 << 28 | lane << 20 | 7 << 16 | a << 8 | d
    };
    let fmul_i = |d: u64, a: u64, imm: f32| {
        0x1e << 56 | u64::from(imm.to_bits()) << 20 | 7 << 16 | a << 8 | d
    };
    let fmul = |d: u64, a: u64, b: u64| 0x5c68 << 48 | b << 20 | 7 << 16 | a << 8 | d;
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | 7 << 16 | d;
    vec![
        ipa(0x70, 4),
        ipa(0x74, 5),
        0xf0c8 << 48 | 0x12 << 20 | 7 << 16 | 6,
        shfl(0, 4, 1),
        shfl(1, 5, 2),
        shfl(2, 4, 3),
        fmul_i(0, 0, 1.0 / WIDTH as f32),
        fmul_i(1, 1, 1.0 / HEIGHT as f32),
        fmul_i(2, 2, 1.0 / WIDTH as f32),
        fmul(2, 2, 6),
        mov32i(3, 1.0f32.to_bits()),
        0xe300_0000_0007_000f,
    ]
}
fn difference_code() -> Vec<u64> {
    let fmul = |d: u64, a: u64, b: u64| 0x5c68 << 48 | b << 20 | 7 << 16 | a << 8 | d;
    let scale = |d: u64, by: f32| 0x1e << 56 | u64::from(by.to_bits()) << 20 | 7 << 16 | d << 8 | d;
    let difference = |d: u64, a: u64, swizzle: u64| {
        0x50f8 << 48 | swizzle << 28 | 6 << 20 | 7 << 16 | a << 8 | d
    };
    let shfl = |d: u64, lane: u64| {
        0xef17 << 48 | 0x1c03 << 34 | 15 << 28 | lane << 20 | 7 << 16 | 6 << 8 | d
    };
    let mut code = shfl_code();
    // The coordinates as they are read there.
    code.truncate(2);
    code.extend([
        fmul(6, 4, 5),
        shfl(8, 1),
        shfl(9, 2),
        shfl(10, 3),
        difference(0, 8, 0x99),
        difference(1, 9, 0xa5),
        difference(2, 10, 0x99),
        scale(0, 1.0 / HEIGHT as f32),
        scale(1, 1.0 / WIDTH as f32),
        scale(2, 1.0 / (WIDTH + HEIGHT) as f32),
        0x010 << 52 | u64::from(1f32.to_bits()) << 20 | 0xf << 12 | 7 << 16 | 3,
        0xe300_0000_0007_000f,
    ]);
    code
}
fn mixed_array_code() -> Vec<u64> {
    let ipa = |attr: u64, mode: u64, d: u64| 0xe003_ff80_0ff7_ff00 | mode << 54 | attr << 28 | d;
    let i2f = |d: u64, b: u64| 0x5cb8 << 48 | b << 20 | 7 << 16 | 0xa << 8 | d;
    let mov32i = |d: u64, imm: u32| 0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | 7 << 16 | d;
    let ldc = |d: u64, offset: u64| 0xef94 << 48 | 2 << 36 | offset << 20 | 7 << 16 | 0xff << 8 | d;
    let tex = |tex_type: u64, blod: u64, a: u64, b: u64| {
        0xc038 << 48 | blod << 55 | 2 << 36 | 1 << 31 | tex_type << 28 | b << 20 | 7 << 16 | a << 8
    };
    vec![
        ipa(0x60, 2, 8),
        ipa(0x64, 2, 9),
        i2f(1, 8),
        i2f(2, 9),
        mov32i(3, 1.0f32.to_bits()),
        ldc(10, 0),
        ipa(0x80, 0, 4),
        ipa(0x84, 0, 5),
        0x36b4 << 48 | 7 << 39 | 0x3f000 << 20 | 7 << 16 | 10 << 8 | 7,
        0xe240 << 48 | ((jump_at(12) - jump_at(9) - 8) as u64) << 20 | 0 << 16 | 0xf,
        tex(2, 1, 4, 0xff),
        0xe240 << 48 | ((jump_at(17) - jump_at(11) - 8) as u64) << 20 | 7 << 16 | 0xf,
        mov32i(4, 1),
        ipa(0x80, 0, 5),
        ipa(0x84, 0, 6),
        mov32i(7, 0.0f32.to_bits()),
        tex(3, 2, 4, 7),
        0xe300_0000_0007_000f,
    ]
}
fn depth_code() -> Vec<u64> {
    let load = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    vec![
        load(0x70, 8),
        0x5cb0 << 48 | 3 << 39 | 8 << 20 | 7 << 16 | 0xa00 | 8,
        0x010 << 52 | 1 << 20 | 0xf << 12 | 7 << 16 | 13,
        0x5c40_2000_00d7_08ff,
        0xe330_0000_0008_000f,
        load(0x70, 4),
        0x1e << 56 | u64::from((0.4 / WIDTH as f32).to_bits()) << 20 | 7 << 16 | 4 << 8 | 4,
        0x010 << 52 | u64::from(0.1f32.to_bits()) << 20 | 0xf << 12 | 7 << 16 | 6,
        // Differences that depend on the column and then on the row.
        0x50f8 << 48 | 0x99 << 28 | 6 << 20 | 7 << 16 | 4 << 8 | 4,
        0x50f8 << 48 | 0xa5 << 28 | 6 << 20 | 7 << 16 | 4 << 8 | 4,
        // The depth is in register 5, after four of colors and one for samples.
        0x3858 << 48 | 0x3f000 << 20 | 7 << 16 | 4 << 8 | 5,
        0xe300_0000_0007_000f,
    ]
}
/// Code after a texture sample in registers 0 to 3.
fn store_code(some: bool) -> Vec<u64> {
    const ALWAYS: u64 = 7;
    let position = |attr: u64, d: u64| 0xe003_ff80_0ff7_ff00 | attr << 28 | d;
    let integer = |r: u64| 0x5cb0 << 48 | 3 << 39 | r << 20 | 7 << 16 | 0xa00 | r;
    let value = |d: u64, v: u64| 0x010 << 52 | v << 20 | 0xf << 12 | 7 << 16 | d;
    let store = |guard: u64, from: u64| {
        0xeb20 << 48 | 12 << 39 | 4 << 33 | 15 << 20 | guard << 16 | 8 << 8 | from
    };
    let mut code = vec![
        position(0x70, 8),
        position(0x74, 9),
        integer(8),
        integer(9),
        // The handle from the second word of bank 2.
        0x4c98 << 48 | 0xf << 39 | 2 << 34 | 1 << 20 | 7 << 16 | 12,
        value(10, 0),
        store(ALWAYS, 0),
        value(10, 1),
    ];
    if some {
        // Odd columns skip the second layer, even ones the third.
        code.extend([
            value(13, 1),
            0x5c40_2000_00d7_08ff,
            0xe240 << 48 | 8 << 20 | 8 << 16 | 0xf,
        ]);
        // The position of the branch in its group decides how far it goes.
        assert_eq!((code.len() + 1) % 3, 0);
    }
    code.push(store(ALWAYS, 1));
    code.push(value(10, 2));
    code.push(store(if some { 8 } else { ALWAYS }, 0));
    code.push(0xe300_0000_0007_000f);
    code
}
fn overlap(a: usize, b: usize) -> bool {
    let place = |i: usize| SURFACES[i] & 0xffff_ffff;
    place(a) < place(b) + SURFACE && place(b) < place(a) + SURFACE
}
struct Random(u32);
impl Random {
    fn below(&mut self, n: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 >> 8) % n
    }
    fn range(&mut self, size: u32, step: u32) -> [u32; 2] {
        let n = size / step;
        let a = self.below(n);
        [a * step, (a + 1 + self.below(n - a)) * step]
    }
}
fn words(offset: u32, data: &[u32]) -> impl Iterator<Item = (u8, u32, u32)> + '_ {
    data.iter()
        .enumerate()
        .map(move |(i, &d)| (0, offset + 4 * i as u32, d))
}
/// State that all submissions start with.
fn preamble(tiled: bool) -> Vec<(u8, u32, u32)> {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/gpu/");
    let file = std::fs::read(format!("{folder}texture-rgba-commands.bin")).unwrap();
    let mut out: Vec<(u8, u32, u32)> = file
        .chunks_exact(8)
        .map(|pair| {
            let word = |at: usize| u32::from_le_bytes(pair[at..at + 4].try_into().unwrap());
            (0, (word(0) & 0x1fff) * 4, word(4))
        })
        .take_while(|w| w.1 != 0x1214)
        .filter(|w| w.1 != 0x19d0)
        .collect();
    let layout = if tiled { 0x10 } else { 0x1000 };
    let pitch = if tiled { WIDTH } else { 4 * WIDTH };
    out.extend(words(0x808, &[pitch, HEIGHT]));
    out.push((0, 0x814, layout));
    for (offset, data) in [
        (0xff4, WIDTH << 16),
        (0xff8, HEIGHT << 16),
        (0xc00, WIDTH << 16),
        (0xc04, HEIGHT << 16),
        (0x15cc, 0x10000),
        (0x1438, 0),
        (0x1434, 0),
        (0x1234, 0),
        (0x2608, 2),
        (0x1574, 2),
        (0x1578, 0),
        (0x157c, 8),
        (0x17c8, 1),
        (0x17cc, 0xf00),
        (0x17d0, 1),
        (0x17d4, 0xf05),
        // One depth attachment of the size of a surface.
        (0x1228, WIDTH),
        (0x122c, HEIGHT),
        (0x1230, 1),
        (0xfec, 0x10),
        (0xff0, SURFACE as u32 / 4),
        (0x1538, 1),
        (0x19bc, 0),
        (0x7f8, 0),
        (0x1208, 0),
        (0x179c, 0),
        // Clears follow the scissor.
        (0x10f8, 0x100),
    ] {
        out.push((0, offset, data));
    }
    out.push((1, 0, crate::MAXWELL_DMA_COPY_A));
    out
}
fn methods(all: Vec<(u8, u32, u32)>) -> Vec<MethodWrite> {
    all.into_iter()
        .map(|(subchannel, offset, data)| MethodWrite {
            subchannel,
            method_word: (offset / 4) as u16,
            data,
        })
        .collect()
}
/// A stencil operation by its number in the registers.
fn operate(code: u32, old: u32, reference: u32) -> u32 {
    match code {
        1 => old,
        2 => 0,
        3 => reference,
        4 => (old + 1).min(255),
        5 => old.max(1) - 1,
        6 => 255 - old,
        7 => (old + 1) % 256,
        _ => (old + 255) % 256,
    }
}
/// A random stencil test: operations, comparison, reference value and masks.
fn stencil(random: &mut Random) -> [u32; 7] {
    let mask = |random: &mut Random| match random.below(3) {
        0 => random.below(256),
        _ => 255,
    };
    let op = |random: &mut Random| 1 + random.below(8);
    [
        op(random),
        op(random),
        op(random),
        1 + random.below(8),
        random.below(256),
        mask(random),
        mask(random),
    ]
}
/// Methods of one submission.
///
/// One submission never uses memory both as depths and as something else,
/// which is refused. `shared` is the surface that has depths in this one.
fn commands(seed: u32, scene: Scene, steps: usize, shared: Option<usize>) -> Vec<MethodWrite> {
    let taken = |i: usize| i < 6 && shared.is_some_and(|s| overlap(i, s));
    let Scene {
        tiled,
        stores,
        depth,
    } = scene;
    let mut out = preamble(tiled);
    let mut random = Random(seed);
    let mut counting = Random(seed ^ 0x5a5a_5a5a);
    for step in 0..steps {
        match counting.below(8) {
            0 => out.push((0, 0x1530, 1)),
            1 => out.push((0, 0x1514, 0)),
            2..=4 => out.push((0, 0x1514, 1)),
            5 => {
                let at = REPORTS + 4 * step as u64;
                let report = [(at >> 32) as u32, at as u32, 0, 0x1100_0002];
                out.extend(words(0x1b00, &report));
            }
            _ => {}
        }
        // The only surface that can show all stored layers.
        let mut target = match stores && random.below(4) == 0 {
            true => 3,
            false => random.below(6) as usize,
        };
        while taken(target) {
            target = random.below(6) as usize;
        }
        let address = SURFACES[target];
        let kind = random.below(20);
        let attach = |out: &mut Vec<_>, random: &mut Random| {
            let packed = [0x14, 0x16][random.below(8) as usize / 7];
            let (address, format) = match (random.below(3), shared) {
                (0, _) => (FLOAT_DEPTH, 0xa),
                (1, Some(i)) => (SURFACES[i], packed),
                _ => (PACKED_DEPTH, packed),
            };
            let base = [(address >> 32) as u32, address as u32, format];
            out.extend(words(0xfe0, &base));
            format != 0xa
        };
        let scissor = |out: &mut Vec<_>, [x0, x1]: [u32; 2], [y0, y1]: [u32; 2]| {
            out.extend(words(0xe04, &[x1 << 16 | x0, y1 << 16 | y0]));
        };
        if kind < 15 {
            // Draw, most often over whole tiles or everything.
            let store = stores && random.below(3) == 0;
            let mut source = random.below(8) as usize;
            while source < 6 && (overlap(source, target) || taken(source) || store && source != 3) {
                source = random.below(8) as usize;
            }
            let layers = stores && !store && target == 3 && random.below(3) != 0;
            let program = match (store, layers) {
                (true, _) => STORE_PROGRAMS[random.below(2) as usize],
                (_, true) => LAYER_PROGRAM,
                _ => 0xb00,
            };
            out.push((0, 0x2144, program));
            out.push((0, 0x1a00, if store { 0 } else { 0x1111 }));
            let (x, y) = match random.below(4) {
                0 => ([0, WIDTH], [0, HEIGHT]),
                1 | 2 => (random.range(WIDTH, 16), random.range(HEIGHT, 8)),
                _ => (random.range(WIDTH, 1), random.range(HEIGHT, 1)),
            };
            // A little off, so that no pixel samples exactly between texels.
            let half = |[a, b]: [u32; 2]| {
                let middle = (a + b) as f32 / 2. + 1. / 64.;
                [(b - a) as f32 / 2., middle]
            };
            let ([sx, ox], [sy, oy]) = (half(x), half(y));
            out.extend(words(0x800, &[(address >> 32) as u32, address as u32]));
            let format = [crate::RGBA8_UNORM, crate::BGRA8_UNORM][random.below(5) as usize / 4];
            out.push((0, 0x810, format));
            out.extend(words(0xa00, &[sx.to_bits(), sy.to_bits()]));
            out.extend(words(0xa0c, &[ox.to_bits(), oy.to_bits()]));
            if random.below(3) == 0 {
                scissor(&mut out, random.range(WIDTH, 1), random.range(HEIGHT, 1));
            } else {
                scissor(&mut out, [0, WIDTH], [0, HEIGHT]);
            }
            let bank = match layers {
                true => LAYER_BANK,
                false => 0x800 + 256 * source.min(7) as u32,
            };
            out.extend(words(0x2380, &[256, 2, bank]));
            out.push((0, 0x2490, 0x21));
            let deep = depth && !store && random.below(2) == 0;
            // Without colors there is nothing to blend.
            let alone = deep && random.below(4) == 0;
            let blend = random.below(3) == 0 && !store && !alone;
            out.push((0, 0x12cc, deep.into()));
            if deep {
                attach(&mut out, &mut random);
                out.push((0, 0xa14, (random.below(5) as f32 / 4.).to_bits()));
                out.push((0, 0x12e8, (random.below(3) != 0).into()));
                // All of them, though most often not the one that never passes.
                let function = (1 + random.below(8)).max(1 + random.below(3));
                out.push((0, 0x130c, function));
                if alone {
                    out.push((0, 0x1a00, 0));
                }
            }
            let stencilled = deep && random.below(6) == 0;
            out.push((0, 0x1380, stencilled.into()));
            if stencilled {
                out.extend(words(0x1384, &stencil(&mut random)));
            }
            out.push((0, 0x12e4, 1));
            out.push((0, 0x1360, blend.into()));
            out.extend(words(
                0x1e00,
                &[0, 0x8006, 0x4302, 0x4303, 0x8006, 0x4302, 0x4303],
            ));
            out.push((0, 0x17ec, 0x4006_0000));
        } else if kind < 17 && depth && random.below(2) == 0 {
            let packed = attach(&mut out, &mut random);
            let parts = if packed { 1 + random.below(3) } else { 1 };
            out.push((0, 0xd90, (random.below(9) as f32 / 8.).to_bits()));
            out.push((0, 0xda0, random.below(256)));
            out.push((0, 0x139c, random.below(256)));
            scissor(&mut out, random.range(WIDTH, 1), random.range(HEIGHT, 1));
            out.push((0, 0x19d0, parts));
        } else if kind < 17 {
            out.extend(words(0x800, &[(address >> 32) as u32, address as u32]));
            out.push((0, 0x810, crate::RGBA8_UNORM));
            let color =
                [0; 4].map(|_| ((random.below(256) & FINITE & 255) as f32 / 255.).to_bits());
            out.extend(words(0xd80, &color));
            scissor(&mut out, random.range(WIDTH, 1), random.range(HEIGHT, 1));
            out.push((0, 0x19d0, 0x3c));
        } else if kind < 19 {
            let mut source = random.below(6) as usize;
            while overlap(source, target) || taken(source) {
                source = random.below(6) as usize;
            }
            let [a, b] = random.range(SURFACE as u32, 4);
            let from = SURFACES[source] + u64::from(a);
            let to = address + u64::from(a);
            for (offset, data) in [
                (0x400, (from >> 32) as u32),
                (0x404, from as u32),
                (0x408, (to >> 32) as u32),
                (0x40c, to as u32),
                (0x418, b - a),
                (0x300, crate::LINEAR_DMA_LAUNCH),
            ] {
                out.push((1, offset, data));
            }
        } else {
            let at = 4 * random.below(SURFACE as u32 / 4 - 8);
            out.extend(words(
                0x2380,
                &[SURFACE as u32, (address >> 32) as u32, address as u32, at],
            ));
            for i in 0..8 {
                out.push((0, 0x2390 + 4 * i, step as u32 * 0x0101_0101 + i));
            }
        }
    }
    methods(out)
}
type Stats = BTreeMap<&'static str, usize>;
/// Submissions that follow each other. The surface with depths changes, so
/// that depths become colors and colors become depths.
fn submissions(seed: u32, scene: Scene, steps: usize) -> Vec<Vec<MethodWrite>> {
    let part = |shared| commands(seed, scene, steps, shared);
    match scene {
        // Stores need all surfaces.
        Scene {
            depth: true,
            stores: false,
            ..
        } => {
            let shared = seed as usize % 4;
            vec![part(Some(shared)), part(Some((shared + 1) % 4))]
        }
        _ => vec![part(None); 2],
    }
}
thread_local! {
    static LIMITS: std::cell::Cell<Option<ExecutionLimits>> = const { std::cell::Cell::new(None) };
    /// What the guest does to its memory after each submission.
    static BETWEEN: std::cell::Cell<fn(&mut AddressSpace, usize)> =
        const { std::cell::Cell::new(|_, _| {}) };
}
/// Memory after all submissions.
fn run(
    submissions: &[Vec<MethodWrite>],
    scene: Scene,
    mode: Mode,
    device: Option<Box<dyn Accelerator>>,
) -> (Vec<u8>, Stats) {
    let folder = concat!(env!("CARGO_MANIFEST_DIR"), "/../../examples/gpu/");
    let mut page = std::fs::read(format!("{folder}texture-rgba-page.bin")).unwrap();
    page[0x700] = 0x92;
    page[0x704..0x708].copy_from_slice(&0x51u32.to_le_bytes());
    let coordinate = |register: u64, at: u64| 0xe003_ff80_0ff7_ff00 | (at << 28) | register;
    let texs = (0xd8 << 56) | (1 << 53) | (4 << 50) | (2 << 28) | (5 << 20) | (7 << 16) | (4 << 8);
    let scale = (0x1e << 56) | (0x3f40_0000 << 20) | (7 << 16) | (3 << 8) | 3;
    for (at, word) in [
        (88, coordinate(4, 0x80)),
        (96, coordinate(5, 0x84)),
        (104, texs),
        (120, scale),
        (128, 0xe300_0000_0007_000fu64),
    ] {
        page[0xb00 + at..0xb08 + at].copy_from_slice(&word.to_le_bytes());
    }
    for (at, index) in (0u8..6).enumerate() {
        page[0xf00 + at] = index;
    }
    for (program, some) in STORE_PROGRAMS.into_iter().zip([false, true]) {
        // The header, which allows writes to memory, and the texture sample.
        let mut bytes = page[0xb00..0xb70].to_vec();
        bytes[2] |= 1;
        for group in store_code(some).chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        page.resize(program as usize, 0);
        page.extend(bytes);
    }
    let mut bytes = page[0xb00..0xb50].to_vec();
    for group in layer_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    page.resize(LAYER_PROGRAM as usize, 0);
    page.extend(bytes);
    let mut bytes = page[0xb00..0xb50].to_vec();
    // It can discard pixels.
    bytes[1] |= 0x80;
    for group in odd_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    page.resize(ODD_PROGRAM as usize, 0);
    page.extend(bytes);
    let mut bytes = page[0xb00..0xb50].to_vec();
    for group in side_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    page.resize(SIDE_PROGRAM as usize, 0);
    page.extend(bytes);
    let mut bytes = page[0xb00..0xb50].to_vec();
    for group in volume_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    page.resize(VOLUME_PROGRAM as usize, 0);
    page.extend(bytes);
    for (program, code) in [
        (CUBE_PROGRAM, cube_code()),
        (JUMP_PROGRAM, jump_code()),
        (CUBE_LEVEL_PROGRAM, cube_level_code()),
    ] {
        let mut bytes = page[0xb00..0xb50].to_vec();
        for group in code.chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= program as usize);
        page.resize(program as usize, 0);
        page.extend(bytes);
    }
    let mut bytes = page[0xb00..0xb50].to_vec();
    bytes[1] |= 0x80;
    bytes[76] |= 2;
    for group in depth_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    assert!(page.len() <= DEPTH_PROGRAM as usize);
    page.resize(DEPTH_PROGRAM as usize, 0);
    page.extend(bytes);
    let mut bytes = page[0xb00..0xb50].to_vec();
    for group in mixed_array_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    assert!(page.len() <= MIXED_ARRAY_PROGRAM as usize);
    page.resize(MIXED_ARRAY_PROGRAM as usize, 0);
    page.extend(bytes);
    let mut bytes = page[0xb00..0xb50].to_vec();
    for group in shfl_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    assert!(page.len() <= SHFL_PROGRAM as usize);
    page.resize(SHFL_PROGRAM as usize, 0);
    page.extend(bytes);
    for (at, code, store) in [
        (TLDS_ARRAY_PROGRAM, tlds_array_code(), false),
        (STORAGE_RGB11_PROGRAM, storage_rgb11_code(), true),
        (STORAGE_R32_MAX_PROGRAM, storage_r32_max_code(), true),
    ] {
        let mut bytes = page[0xb00..0xb50].to_vec();
        if store {
            bytes[2] |= 1;
        }
        for group in code.chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    let mut bytes = page[0xb00..0xb90].to_vec();
    bytes[72] = 0xff;
    assert!(page.len() <= WIDE_PROGRAM as usize);
    page.resize(WIDE_PROGRAM as usize, 0);
    page.extend(bytes);
    for (i, at) in TARGET_PROGRAMS.into_iter().enumerate() {
        let mut bytes = page[0xb00..0xb50].to_vec();
        let one = [i as u64];
        let outputs: &[u64] = if i == 4 { &[0, 1, 2, 3] } else { &one };
        if i == 4 {
            bytes[72..74].fill(0xff);
        }
        for group in target_code(outputs).chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    let mut bytes = page[0xb00..0xb50].to_vec();
    bytes[2] |= 1;
    for group in storage_pair_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    assert!(page.len() <= STORAGE_PAIR_PROGRAM as usize);
    page.resize(STORAGE_PAIR_PROGRAM as usize, 0);
    page.extend(bytes);
    for (at, array) in [(INTEGER_PROGRAM, false), (WIDE_INTEGER_PROGRAM, true)] {
        let mut bytes = page[0xb00..0xb50].to_vec();
        for group in integer_code(array, false).chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    for (i, at) in GUARDED_PROGRAMS.into_iter().enumerate() {
        let mut bytes = page[0xb00..0xb50].to_vec();
        for group in guarded_code(i).chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    assert!(page.len() <= SLOPES as usize);
    page.resize(SLOPES as usize, 0);
    for corners in SLOPE_CORNERS {
        // The corners of both triangles, each with its place in the texture.
        for i in [0, 1, 2, 2, 1, 3] {
            let (x, y) = ([0., 1.][i % 2], [0., 1.][i / 2]);
            let [z, w] = corners[i];
            for v in [(2. * x - 1.) * w, (2. * y - 1.) * w, z, w, x, y, 0., 1.] {
                page.extend(f32::to_le_bytes(v));
            }
        }
    }
    let more = (ABSENT_PROGRAMS.into_iter())
        .zip([0, 1, 2].map(absent_code))
        .chain((GLOBAL_PROGRAMS.into_iter()).zip([false, true].map(global_code)))
        .chain([(DIFFERENCE_PROGRAM, difference_code())]);
    for (at, code) in more {
        let mut bytes = page[0xb00..0xb50].to_vec();
        if ABSENT_PROGRAMS.contains(&at) {
            // Declares the third component of the second varying.
            bytes[25] |= 2 << 4;
        }
        for group in code.chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    // Reads position and place in the texture like the first program.
    let mut bytes = page[0xa00..0xa50].to_vec();
    for group in vertex_jump_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    bytes.resize(VERTEX_TABLE as usize, 0);
    for to in [5, 6] {
        bytes.extend((jump_at(to) as i32 - (jump_at(4) as i32 + 8)).to_le_bytes());
    }
    assert!(page.len() <= VERTEX_JUMP_PROGRAM as usize);
    page.resize(VERTEX_JUMP_PROGRAM as usize, 0);
    page.extend(bytes);
    // Many triangles of a single corner, and then the usual two.
    page.resize((MANY_INDICES + MANY - 6) as usize, 0);
    page.extend(0u8..6);
    let codes = [
        chain_code(false),
        chain_code(true),
        chain_read_code(),
        integer_code(false, true),
    ];
    let places = (CHAIN_PROGRAMS.into_iter()).chain([CHAIN_READ_PROGRAM, BYTE_PROGRAM]);
    for (at, code) in places.zip(codes) {
        let mut bytes = page[0xb00..0xb50].to_vec();
        for group in code.chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    let mut bytes = page[0xa00..0xa50].to_vec();
    // It says which slice it draws to.
    bytes[13 * 4 + 1] |= 2;
    for group in slice_vertex_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    for slice in 0..VOLUME[2] {
        bytes.resize(256 * (slice as usize + 1), 0);
        bytes.extend(slice.to_le_bytes());
    }
    assert!(page.len() <= SLICE_VERTEX_PROGRAM as usize);
    page.resize(SLICE_VERTEX_PROGRAM as usize, 0);
    page.extend(bytes);
    let mut bytes = page[0xb00..0xb50].to_vec();
    for group in both_code().chunks(3) {
        bytes.extend(0u64.to_le_bytes());
        bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
    }
    assert!(page.len() <= BOTH_PROGRAM as usize);
    page.resize(BOTH_PROGRAM as usize, 0);
    page.extend(bytes);
    for (at, way) in FETCH_PROGRAMS.into_iter().zip(0..) {
        let mut bytes = page[0xa00..0xa50].to_vec();
        for group in fetch_code(way).chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    assert!(page.len() <= FETCH_BANK as usize);
    page.resize(FETCH_BANK as usize, 0);
    page.extend((1u64 << 32 | u64::from(SLOPES + 0xc0)).to_le_bytes());
    page.extend(STRIP);
    page.extend(OF_STRIP);
    page.extend(OF_LIST);
    assert!(page.len() <= NINE_CORNERS as usize);
    page.resize(NINE_CORNERS as usize, 0);
    page.extend_from_within(0xd00..0xdc0);
    page.extend_from_within(0xd00..0xd60);
    let codes = [0, 1, 2].map(|way| (0xa00, texture_vertex_code(way)));
    let codes = codes.into_iter().chain([(0xb00, varying_code())]);
    let places = TEXTURE_VERTEX_PROGRAMS.into_iter().chain([VARYING_PROGRAM]);
    for (at, (header, code)) in places.zip(codes) {
        let mut bytes = page[header..][..0x50].to_vec();
        if at == VARYING_PROGRAM {
            // All four components, in perspective.
            bytes[24] = 0xaa;
        }
        for group in code.chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    for (way, at) in OUTPUT_PROGRAMS.into_iter().enumerate() {
        let mut bytes = page[0xa00..0xa50].to_vec();
        bytes[18 * 4] |= if way == 1 { 3 } else { 0 };
        bytes[13 * 4 + 1] |= if way == 4 { 2 } else { 0 };
        for group in output_code(way).chunks(3) {
            bytes.extend(0u64.to_le_bytes());
            bytes.extend(group.iter().flat_map(|w| w.to_le_bytes()));
        }
        assert!(page.len() <= at as usize);
        page.resize(at as usize, 0);
        page.extend(bytes);
    }
    assert!(page.len() <= 0xb000);
    page.resize(0xb000, 0);
    let mut memory: Vec<u8> = (0..MEMORY).map(|i| (i * 7 + i / 251) as u8).collect();
    if scene.stores {
        // As finite numbers, which stores ask for.
        memory.iter_mut().for_each(|b| *b &= FINITE as u8);
    }
    memory[..0x1000].fill(0);
    let float = FLOAT_DEPTH as u32 as usize;
    for (i, word) in memory[float..].chunks_exact_mut(4).enumerate() {
        word.copy_from_slice(&((i % 97) as f32 / 96.).to_le_bytes());
    }
    for i in 0..8 {
        let word = |at: usize| u32::from_le_bytes(page[at..at + 4].try_into().unwrap());
        let mut tic: [u32; 8] = std::array::from_fn(|w| word(0x600 + 4 * w));
        if let Some(address) = SURFACES.get(i) {
            tic[1] = *address as u32;
            tic[2] = tic[2] & !0xffff | (address >> 32) as u32;
            tic[3] = tic[3] & !0xffff | (4 * WIDTH) >> 5;
            if scene.tiled {
                // Block linear, two GOBs high.
                tic[2] = tic[2] & !(7 << 21) | 3 << 21;
                tic[3] = tic[3] & !0xffff | 1 << 3;
            }
            tic[4] = tic[4] & !0xffff | (WIDTH - 1);
            tic[5] = tic[5] & !0xffff | (HEIGHT - 1);
        }
        for (w, v) in tic.into_iter().enumerate() {
            memory[32 * i + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
        }
        memory[0x800 + 256 * i] = i as u8;
        memory[0x804 + 256 * i] = 8;
        // The second sampler with the image after the volume.
        memory[0x810 + 256 * i..][..4].copy_from_slice(&(1u32 << 20 | 10).to_le_bytes());
        // The third sampler with the same image and all of its levels.
        memory[0x814 + 256 * i..][..4].copy_from_slice(&(2u32 << 20 | 11).to_le_bytes());
        memory[0x818 + 256 * i..][..4].copy_from_slice(&(0.71 * i as f32 - 0.33).to_le_bytes());
        for (n, v) in cube_middle(i).into_iter().enumerate() {
            memory[0x820 + 256 * i + 4 * n..][..4].copy_from_slice(&v.to_le_bytes());
        }
        for (n, to) in JUMPS.into_iter().enumerate() {
            // The start of a group is as good as its first instruction.
            let to = if to % 3 == 0 {
                jump_at(to) - 8
            } else {
                jump_at(to)
            };
            let entry = to as i32 - (jump_at(10) as i32 + 8);
            let at = 0x800 + 256 * i + 4 * (JUMP_TABLE as usize + n);
            memory[at..][..4].copy_from_slice(&entry.to_le_bytes());
        }
    }
    memory[LAYER_BANK as usize] = 8;
    // The image for stores: three layers of the shape of a tiled surface.
    let layered = [
        0x21 | 0x1fff << 7 & 0x7ff80 | 0xf1a << 19,
        SURFACES[0] as u32,
        3 << 21 | (SURFACES[0] >> 32) as u32,
        1 << 3,
        5 << 23 | (WIDTH - 1),
        1 << 31 | 2 << 16 | (HEIGHT - 1),
        0,
        0,
    ];
    for (w, v) in layered.into_iter().enumerate() {
        memory[256 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    // Format 0x0f (R32_UINT) 3 layers at TIC 13 (offset 416) over the same memory.
    let mut r32_layered = layered;
    r32_layered[0] = 0x0f | 3 << 7 | 3 << 10 | 3 << 13 | 3 << 16 | 0xf1a << 19;
    for (w, v) in r32_layered.into_iter().enumerate() {
        memory[416 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    // One more layer of those at TIC 14, in the fourth surface.
    let mut single = r32_layered;
    single[1] = SURFACES[3] as u32;
    single[5] &= !(0x3fff << 16);
    for (w, v) in single.into_iter().enumerate() {
        memory[448 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    // A volume in blocks of two by two, over surfaces the test does not draw to.
    let [w, h, d] = VOLUME;
    let volume = [
        8 | 0o2222 << 7 | 0o5432 << 19,
        SURFACES[1] as u32,
        3 << 21 | (SURFACES[1] >> 32) as u32,
        1 << 3 | 1 << 6,
        7 << 29 | 2 << 23 | (w - 1),
        1 << 31 | (d - 1) << 16 | (h - 1),
        0,
        0,
    ];
    for (w, v) in volume.into_iter().enumerate() {
        memory[288 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    memory[VOLUME_BANK as usize + 8] = 9;
    let cube = [
        volume[0],
        volume[1],
        volume[2],
        1 << 3,
        7 << 29 | 3 << 23 | (CUBE - 1),
        1 << 31 | (CUBE - 1),
        0,
        0,
    ];
    let mut levels = cube;
    levels[3] |= 4 << 28;
    levels[7] = 4 << 4;
    for (w, v) in cube.into_iter().chain(levels).enumerate() {
        memory[320 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    for (i, (filter, edges)) in CUBE_SAMPLERS.into_iter().enumerate() {
        let words: [u32; 2] = [0, filter | filter << 4 | 1 << 6 | edges << 8];
        for (w, v) in words.into_iter().enumerate() {
            memory[VOLUME_SAMPLERS as usize + 256 * i + 32 + 4 * w..][..4]
                .copy_from_slice(&v.to_le_bytes());
        }
        // Between levels or not, and not from the first or to the last of them.
        let bounds = [(0, 15), (1, 15), (0, 2), (0, 15)][i];
        let words = [
            0,
            filter | filter << 4 | (3 - i as u32 % 2) << 6 | edges << 8,
            bounds.0 * 256 | bounds.1 * 256 << 12,
        ];
        for (w, v) in words.into_iter().enumerate() {
            memory[VOLUME_SAMPLERS as usize + 256 * i + 64 + 4 * w..][..4]
                .copy_from_slice(&v.to_le_bytes());
        }
    }
    // Clamp, repeat, mirror and borders of zeros, of black and of white.
    let samplers = [
        ([0, 2, 1], 2, [0.; 4]),
        ([2, 1, 3], 2, [0.; 4]),
        ([1, 0, 3], 1, [1f32; 4]),
        ([3, 3, 3], 2, [0., 0., 0., 1.]),
    ];
    for (i, ([s, t, r], filter, border)) in samplers.into_iter().enumerate() {
        for (w, v) in border.into_iter().enumerate() {
            memory[VOLUME_SAMPLERS as usize + 256 * i + 16 + 4 * w..][..4]
                .copy_from_slice(&v.to_le_bytes());
        }
        let words: [u32; 2] = [s | t << 3 | r << 6, filter | filter << 4 | 1 << 6];
        for (w, v) in words.into_iter().enumerate() {
            memory[VOLUME_SAMPLERS as usize + 256 * i + 4 * w..][..4]
                .copy_from_slice(&v.to_le_bytes());
        }
    }
    // Plain R8_UNORM with [Red, Zero, Zero, One] swizzle at TIC 12 (offset 384),
    // and 2-layer RGBA8_UNORM array at TIC 12 of pool base TABLES + 256 (offset 640).
    let r8_plain = [
        0x1d | (2 << 7) | (2 << 19) | (7 << 28),
        SURFACES[2] as u32,
        3 << 21 | (SURFACES[2] >> 32) as u32,
        1 << 3,
        7 << 29 | 1 << 23 | (WIDTH - 1),
        1 << 31 | (HEIGHT - 1),
        0,
        0,
    ];
    for (w, v) in r8_plain.into_iter().enumerate() {
        memory[384 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    let rgba_array = [
        8 | 0o2222 << 7 | 0o5432 << 19,
        SURFACES[2] as u32,
        3 << 21 | (SURFACES[2] >> 32) as u32,
        1 << 3,
        7 << 29 | 5 << 23 | 15,
        1 << 31 | 1 << 16 | 15,
        0,
        0,
    ];
    for (w, v) in rgba_array.into_iter().enumerate() {
        memory[640 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    // The same with six layers at TIC 26.
    let mut deep = rgba_array;
    deep[5] = 1 << 31 | 5 << 16 | 15;
    for (w, v) in deep.into_iter().enumerate() {
        memory[32 * 26 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    let at = GLOBAL_BANK as usize;
    assert!(memory[at..][..64].iter().all(|b| *b == 0));
    memory[at..][..8].copy_from_slice(&(TABLES + u64::from(GLOBAL_BANK) + 8).to_le_bytes());
    memory[at + 16..][..8].copy_from_slice(&(TABLES + u64::from(GLOBAL_BANK) + 32).to_le_bytes());
    for (i, v) in [0.25f32, 0.5, 0.75, 1., 0.9, 0.1].into_iter().enumerate() {
        memory[at + 32 + 4 * i..][..4].copy_from_slice(&v.to_le_bytes());
    }
    memory[GUARDED_BANK as usize + 8..][..4].copy_from_slice(&(26u32 | 20 << 20).to_le_bytes());
    // WhiteBorder [1,1,1,1] with MIN (1) and MAX (2) reduction at VOLUME_SAMPLERS + 128 and + 384.
    for (slot, reduction) in [(128usize, 1u32), (384, 2)] {
        let words = [
            3 | (3 << 3) | (3 << 6),
            2 | (2 << 4) | (1 << 6) | (reduction << 10),
            0,
            0,
            1.0f32.to_bits(),
            1.0f32.to_bits(),
            1.0f32.to_bits(),
            1.0f32.to_bits(),
        ];
        for (w, v) in words.into_iter().enumerate() {
            memory[VOLUME_SAMPLERS as usize + slot + 4 * w..][..4]
                .copy_from_slice(&v.to_le_bytes());
        }
    }
    // Clamp sampler for the 2D array test at VOLUME_SAMPLERS + 640.
    let array_tsc: [u32; 2] = [2 | (2 << 3) | (2 << 6), 2 | (2 << 4) | (1 << 6)];
    for (w, v) in array_tsc.into_iter().enumerate() {
        memory[VOLUME_SAMPLERS as usize + 640 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    // Packed words over the third surface at TIC 21 and 22: red normalized,
    // green an integer of 8 or 24 bits, and blue the integer one.
    let kinds = 2 << 7 | 4 << 10;
    for i in 0..2 {
        let mut view = r8_plain;
        view[0] = (0x0d + i as u32) | kinds | 0o7632 << 19;
        for (w, v) in view.into_iter().enumerate() {
            memory[32 * (21 + i) + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
        }
        memory[INTEGER_BANKS[i] as usize + 8] = 21 + i as u8;
    }
    // One layer of 32-bit integers at TIC 23: red, zero and the integer one.
    let mut whole = single;
    whole[0] = 0x0f | 0o4444 << 7 | 0o7602 << 19;
    for (w, v) in whole.into_iter().enumerate() {
        memory[32 * 23 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    memory[INTEGER_BANKS[2] as usize + 8] = 23;
    // Whole bytes of the third surface: zero, red and the integer one.
    let mut bytes = r8_plain;
    bytes[0] = 0x1d | 0o4444 << 7 | 0o7620 << 19;
    let at = 32 * BYTE_TEXTURE as usize;
    assert!(memory[at..][..32].iter().all(|b| *b == 0));
    for (w, v) in bytes.into_iter().enumerate() {
        memory[at + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    memory[BYTE_BANK as usize + 8..][..4].copy_from_slice(&BYTE_TEXTURE.to_le_bytes());
    memory[0x240..0x244].copy_from_slice(&0.0f32.to_le_bytes());
    memory[0x248..0x24c].copy_from_slice(&(12u32 | (4 << 20)).to_le_bytes());
    memory[0x250..0x254].copy_from_slice(&0.0f32.to_le_bytes());
    memory[0x258..0x25c].copy_from_slice(&(12u32 | (12 << 20)).to_le_bytes());
    memory[0x260..0x264].copy_from_slice(&1.0f32.to_le_bytes());
    memory[0x268..0x26c].copy_from_slice(&(12u32 | (20 << 20)).to_le_bytes());
    // A chain of levels from the first surface on.
    let chain = [
        8 | 0o2222 << 7 | 0o5432 << 19,
        SURFACES[0] as u32,
        3 << 21 | (SURFACES[0] >> 32) as u32,
        1 << 3 | 4 << 28,
        7 << 29 | 1 << 23 | (WIDTH - 1),
        1 << 31 | (HEIGHT - 1),
        0,
        4 << 4,
    ];
    let at = 32 * CHAIN_TEXTURE as usize;
    assert!(memory[at..][..32].iter().all(|b| *b == 0));
    for (w, v) in chain.into_iter().enumerate() {
        memory[at + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    for i in 0..8u32 {
        let level = i % 4;
        let words = match i / 4 {
            0 => [CHAIN_TEXTURE | 2 << 20, level],
            _ => [CHAIN_TEXTURE | 2 << 20, (level as f32).to_bits()],
        };
        for (w, v) in words.into_iter().enumerate() {
            memory[(CHAIN_BANKS + 256 * i) as usize + 8 + 4 * w..][..4]
                .copy_from_slice(&v.to_le_bytes());
        }
    }
    // A single texel at the second surface, and its bank.
    let mut single = chain;
    single[1] = SURFACES[1] as u32;
    single[3] = 0;
    single[4] = 7 << 29 | 1 << 23;
    single[5] = 1 << 31;
    single[7] = 0;
    assert!(memory[at + 32..][..32].iter().all(|b| *b == 0));
    for (w, v) in single.into_iter().enumerate() {
        memory[at + 32 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    for (w, v) in [(CHAIN_TEXTURE + 1) | 2 << 20, 0].into_iter().enumerate() {
        memory[(TEXEL_BANK) as usize + 8 + 4 * w..][..4].copy_from_slice(&v.to_le_bytes());
    }
    let mut cpu = AddressSpace::default();
    let size = page.len();
    cpu.map(0x10000, page, Permissions::READ_WRITE).unwrap();
    cpu.map(0x20000, memory, Permissions::READ_WRITE).unwrap();
    let mut space = GpuAddressSpace::new(1 << 20).unwrap();
    for (to, from, size) in [
        (1 << 32, 0x10000, size),
        (TABLES, 0x20000, MEMORY),
        (ALIAS, 0x20000, MEMORY),
    ] {
        let pin = cpu.pin(from, size, Permissions::READ_WRITE).unwrap();
        space.map(GpuVa(to), pin).unwrap();
    }
    set_accelerator(device);
    let before = MODE.replace(mode);
    let stats = experimental_layered(|| {
        let mut state = MethodState::default();
        for (i, commands) in submissions.iter().enumerate() {
            let work = state
                .prepare(&space, commands, LIMITS.get().unwrap_or_default())
                .unwrap_or_else(|e| panic!("{e:?} {:?}", layered_stats()));
            state = work.commit().0;
            BETWEEN.get()(&mut cpu, i);
        }
        layered_stats()
    });
    MODE.set(before);
    set_accelerator(None);
    let mut out = vec![0; MEMORY];
    cpu.read(0x20000, &mut out).unwrap();
    (out, stats)
}
fn count(stats: &Stats, key: &str) -> usize {
    stats.get(key).copied().unwrap_or(0)
}
fn differing(a: &[u8], b: &[u8]) -> usize {
    a.iter().zip(b).filter(|(a, b)| a != b).count()
}
fn keeping_results_never_shows(scene: Scene, seeds: std::ops::RangeInclusive<u32>) {
    let mut kept = 0;
    let mut sampled = 0;
    let mut stored = 0;
    let mut layers = 0;
    let mut cleared = 0;
    let mut extended = 0;
    let mut joined = 0;
    let mut depths = [0; 2];
    let mut skipped = 0;
    let mut counts = 0;
    for seed in seeds {
        for refuse in [None, Some(5)] {
            let commands = submissions(seed, scene, 40);
            let run = |mode| {
                let log = Rc::default();
                let device = Software {
                    refuse,
                    log: Rc::clone(&log),
                    ..Software::default()
                };
                let result = run(&commands, scene, mode, Some(Box::new(device)));
                (result.0, result.1, log.take())
            };
            let (expected, eager, all) = run(Mode::Eager);
            let (found, lazy, same) = run(Mode::Lazy);
            // A kept image is loaded up to the box around old and new pixels.
            // An infinity there leaves the draw to the reference, which does
            // not draw what this device draws.
            let refused = |s| count(s, "accel-refused-store-over-nonfinite");
            if refused(&eager) + refused(&lazy) > 0 && all != same {
                skipped += 1;
                continue;
            }
            let n = differing(&expected, &found);
            assert_eq!(n, 0, "seed {seed} {refuse:?} {lazy:?}");
            let reports = &found[(REPORTS - TABLES) as usize..];
            let reports = reports.chunks_exact(4).filter(|c| *c != [0; 4]);
            counts += reports.count();
            let draws = |s| count(s, "accelerated-draw");
            assert_eq!(draws(&eager), draws(&lazy));
            assert!(draws(&lazy) > 20, "{lazy:?}");
            for (targets, depth, _) in &same {
                depths[usize::from(*targets == 0)] += usize::from(*depth);
            }
            kept += count(&lazy, "device-superseded");
            sampled += count(&lazy, "device-sampled");
            stored += count(&lazy, "accelerated-stores");
            layers += count(&lazy, "device-sampled-layers");
            cleared += count(&lazy, "device-cleared");
            extended += count(&lazy, "device-extended");
            joined += count(&lazy, "device-clear-joined");
        }
    }
    assert!(kept > 60 && sampled > 100, "{kept} {sampled}");
    assert!(cleared > 60, "{cleared}");
    assert!(counts > 40, "{counts}");
    assert!(extended > 60 && joined > 5, "{extended} {joined}");
    let enough = depths[0] > 100 && depths[1] > 20;
    assert_eq!(enough, scene.depth, "{depths:?}");
    assert_eq!(stored > 100, scene.stores, "{stored}");
    assert_eq!(layers > 20, scene.stores, "{layers}");
    assert!(skipped <= 4 * usize::from(scene.stores), "{skipped}");
}
/// Nothing is fetched or loaded again for a later submission.
#[test]
fn images_outlive_their_submission() {
    // Blended, so that the old pixels matter.
    let mut blend = vec![(0, 0x12e4, 1), (0, 0x1360, 1)];
    let factors = [1, 0x8006, 0x4302, 0x4303, 0x8006, 0x4001, 0x4303];
    blend.extend(words(0x1e00, &factors));
    let draw = full_draw(0xb00, 0x800 + 256 * 7, &blend);
    let commands = vec![draw; 4];
    let reference = |mode, device| run(&commands, TILES, mode, device);
    let run = |between| {
        let moves = Rc::default();
        let device = Software {
            moves: Rc::clone(&moves),
            ..Software::default()
        };
        BETWEEN.set(between);
        let found = run(&commands, TILES, Mode::Lazy, Some(Box::new(device)));
        let device = Some(Box::new(Software::default()) as Box<dyn Accelerator>);
        let expected = reference(Mode::Eager, device).0;
        BETWEEN.set(|_, _| {});
        assert_eq!(count(&found.1, "accelerated-draw"), 4, "{:?}", found.1);
        assert_eq!(differing(&expected, &found.0), 0);
        moves.take()
    };
    // The last read is for the end of the test.
    assert_eq!(run(|_, _| {}), "ucccr");
    // A look at the pixels needs them, but the image stays good.
    assert_eq!(
        run(|cpu, i| {
            let mut pixel = [0; 4];
            if i == 1 {
                cpu.read(0x20000 + SURFACES[0] - TABLES, &mut pixel)
                    .unwrap();
            }
        }),
        "ucrccr"
    );
    // A written pixel is loaded again, with what memory still waited for.
    assert_eq!(
        run(|cpu, i| {
            if i == 1 {
                cpu.write(0x20000 + SURFACES[0] - TABLES, &[200, 100, 50, 25])
                    .unwrap();
            }
        }),
        "ucrucr"
    );
}
/// A survey reads images between the draws, which must not show.
#[test]
fn a_survey_changes_nothing_and_tells_what_draws_leave() {
    let draw = full_draw(0xb00, 0x800 + 256 * 7, &[]);
    let commands = vec![draw; 3];
    let device = || Some(Box::new(Software::default()) as Box<dyn Accelerator>);
    let (expected, _) = run(&commands, TILES, Mode::Lazy, device());
    crate::take_survey();
    crate::set_survey(Some(std::time::Duration::ZERO), 1);
    let (found, stats) = run(&commands, TILES, Mode::Lazy, device());
    crate::survey::submission();
    let lines = crate::take_survey();
    crate::set_survey(None, 0);
    assert!(expected == found);
    assert_eq!(count(&stats, "accelerated-draw"), 3, "{stats:?}");
    // The last submission: one draw that reads a texture from memory.
    assert_eq!(lines.len(), 4, "{lines:#?}");
    assert_eq!(lines[0], "begin");
    for part in [
        "draw 1 p=",
        "; out0=#0 Rgba8 changed=0% region(lit=",
        "; in0=mem Rgba8 4x4 lit=100%",
    ] {
        assert!(lines[1].contains(part), "{part} {lines:#?}");
    }
    assert!(!lines[1].contains("region(lit=0%"), "{lines:#?}");
    // The colors of this device are not those of the program.
    for part in [
        "exact 1 at=0,20,64,24 passed=256; out0 wrong=256 of=256 ",
        "; pixel 16,20 0e0=Texs.h0(",
    ] {
        assert!(lines[2].contains(part), "{part} {lines:#?}");
    }
    assert!(lines[3].starts_with("end draws=1 ms="), "{lines:#?}");
    assert!(crate::take_survey().is_empty());

    let Some(device) = crate::accel::tests::external_device() else {
        return;
    };
    crate::set_survey(Some(std::time::Duration::ZERO), 1);
    run(&commands, TILES, Mode::Lazy, Some(device));
    crate::survey::submission();
    let lines = crate::take_survey();
    crate::set_survey(None, 0);
    let exact = lines.iter().find(|l| l.starts_with("exact 1 "));
    let exact = exact.unwrap_or_else(|| panic!("{lines:#?}"));
    assert!(exact.contains(" passed=256; out0 wrong=0 of="), "{exact}");
}
/// A comparison runs the reference path besides, without consequences for
/// pixels, for what is drawn and for what is counted.
#[test]
fn comparing_draws_has_no_consequences() {
    let mut compared = 0;
    for scene in [ROWS, TILES, STORES, DEPTHS] {
        for seed in 1..=6 {
            let commands = submissions(seed, scene, 12);
            let run = || {
                let log = Rc::default();
                let device = Software {
                    log: Rc::clone(&log),
                    ..Software::default()
                };
                let (found, stats) = run(&commands, scene, Mode::Lazy, Some(Box::new(device)));
                (found, stats, log.take())
            };
            let expected = run();
            crate::take_survey();
            crate::set_survey(Some(std::time::Duration::ZERO), 1);
            let found = run();
            crate::survey::submission();
            let lines = crate::take_survey();
            crate::set_survey(None, 0);
            assert!(!lines.iter().any(|l| l.contains("refused=")), "{lines:#?}");
            compared += lines.iter().filter(|l| l.starts_with("exact ")).count();
            assert_eq!(differing(&expected.0, &found.0), 0, "seed {seed} {scene:?}");
            assert_eq!(expected.2, found.2, "seed {seed} {scene:?}");
            let names = expected.1.keys().chain(found.1.keys());
            // A survey reads images, and no two runs take the same time.
            for name in names {
                // What a comparison found in memory is not counted again.
                let other = ["ms-", "device-", "input-pieces"];
                if other.iter().any(|p| name.starts_with(p)) {
                    continue;
                }
                let [a, b] = [&expected.1, &found.1].map(|s| count(s, name));
                assert!(a == b, "{name} {a} {b} seed {seed} {scene:?}");
            }
        }
    }
    assert!(compared > 20, "{compared}");
}
/// A frame that starts with a clear needs nothing from memory, and memory
/// needs nothing from it.
#[test]
fn a_cleared_image_stays_on_the_device() {
    let mut blend = vec![(0, 0x12e4, 1), (0, 0x1360, 1)];
    blend.extend(words(
        0x1e00,
        &[1, 0x8006, 0x4302, 0x4303, 0x8006, 0x4001, 0x4303],
    ));
    let clear = |[x0, y0, x1, y1]: [u32; 4]| {
        let mut out = preamble(true);
        out.extend(words(
            0x800,
            &[(SURFACES[0] >> 32) as u32, SURFACES[0] as u32],
        ));
        out.push((0, 0x810, crate::RGBA8_UNORM));
        out.extend(words(0xd80, &[1f32.to_bits(), 0, 0, 1f32.to_bits()]));
        out.extend(words(0xe04, &[x1 << 16 | x0, y1 << 16 | y0]));
        out.push((0, 0x19d0, 0x3c));
        methods(out)
    };
    // The same in one submission, and with a clear of a part at the end.
    let whole = clear([0, 0, WIDTH, HEIGHT]);
    let draw = full_draw(0xb00, 0x800 + 256 * 7, &blend);
    let part = clear([16, 8, 48, 24]);
    let together = [whole.clone(), draw.clone()].concat();
    for (commands, wanted) in [
        (
            vec![whole.clone(), draw.clone(), whole, draw.clone()],
            "ccr",
        ),
        (vec![together.clone(), together.clone()], "r"),
        (vec![together, part, draw], "ccr"),
    ] {
        let moves = Rc::default();
        let device = Software {
            moves: Rc::clone(&moves),
            ..Software::default()
        };
        let (found, stats) = run(&commands, TILES, Mode::Lazy, Some(Box::new(device)));
        let device = Some(Box::new(Software::default()) as Box<dyn Accelerator>);
        let (expected, _) = run(&commands, TILES, Mode::Eager, device);
        assert_eq!(differing(&expected, &found), 0, "{stats:?}");
        assert_eq!(moves.take(), wanted, "{stats:?}");
    }
}
/// The guest reads and writes here and there between submissions.
#[test]
fn what_the_guest_does_in_between_is_seen() {
    BETWEEN.set(|cpu, i| {
        let mut random = Random(i as u32 * 77 + 5);
        for _ in 0..3 {
            let surface = SURFACES[random.below(SURFACES.len() as u32) as usize];
            let at = 0x20000
                + (surface - TABLES) % (1 << 32)
                + u64::from(random.below(SURFACE as u32 / 4 - 8) * 4);
            let value = random.below(200) as u8;
            if value % 3 == 0 {
                cpu.write(at, &[value; 32]).unwrap();
            } else {
                cpu.read(at, &mut [0; 32]).unwrap();
            }
        }
    });
    let mut resumed = 0;
    let mut copied = 0;
    for (scene, seeds) in [
        (ROWS, 1..=6),
        (TILES, 1..=6),
        (STORES, 1..=3),
        (DEPTHS, 1..=4),
    ] {
        for seed in seeds {
            let mut commands = submissions(seed, scene, 12);
            commands.extend(submissions(seed + 50, scene, 12));
            commands.extend(submissions(seed + 90, scene, 12));
            let run = |mode| {
                let log = Rc::default();
                let device = Software {
                    log: Rc::clone(&log),
                    ..Software::default()
                };
                let (found, stats) = run(&commands, scene, mode, Some(Box::new(device)));
                (found, stats, log.take())
            };
            let (expected, eager, all) = run(Mode::Eager);
            let (found, lazy, same) = run(Mode::Lazy);
            // As in `keeping_results_never_shows`.
            let refused = |s| count(s, "accel-refused-store-over-nonfinite");
            if refused(&eager) + refused(&lazy) > 0 && all != same {
                continue;
            }
            assert_eq!(
                differing(&expected, &found),
                0,
                "seed {seed} {scene:?} {lazy:?}"
            );
            resumed += count(&lazy, "device-resumed");
            copied += count(&lazy, "device-copied");
        }
    }
    BETWEEN.set(|_, _| {});
    assert!(resumed > 60 && copied > 30, "{resumed} {copied}");
}
#[test]
fn a_filled_region_has_the_bits_of_its_texel() {
    use HostFormat::*;
    let Some(mut device) = crate::accel::tests::external_device() else {
        return;
    };
    // Larger than what is staged for a fill, in both directions.
    let size = [530, 150];
    let whole = [0, 0, size[0], size[1]];
    let mut filled = 0;
    for (id, format) in (1 << 40..).zip([
        R8,
        Rgba8,
        Rgba8Srgb,
        Bgra8,
        Rgb10a2,
        Rgb11f,
        R16f,
        Rgba32f,
        Depth24Stencil8,
        Depth32f,
    ]) {
        let image = HostImage { id, format, size };
        let n = format.bytes();
        let value = |seed: usize| -> Vec<u8> {
            if format == Depth32f {
                return (seed as f32 / 7.).to_le_bytes().to_vec();
            }
            (0..n)
                .map(|i| (seed * 41 + i * 23 + 5) as u8 & 0x5b)
                .collect()
        };
        let mut expected = value(1).repeat((size[0] * size[1]) as usize);
        match device.upload(&image, whole, &expected) {
            Err("device-format") => continue,
            result => result.unwrap(),
        }
        for (seed, region) in [
            (2, [0, 0, 300, 150]),
            (3, [3, 5, 530, 134]),
            (4, [529, 149, 530, 150]),
            (5, [256, 64, 512, 128]),
        ] {
            let texel = value(seed);
            // Of packed depths also one part without the other.
            let mask = match (format, seed) {
                (Depth24Stencil8, 3) => 0xff_ffffu32,
                (Depth24Stencil8, 4 | 5) => 0xff00_0000,
                _ => u32::MAX,
            };
            device.fill(&image, region, &texel, mask).unwrap();
            let mask = mask.to_le_bytes();
            for y in region[1]..region[3] {
                for x in region[0]..region[2] {
                    let at = (y * size[0] + x) as usize * n;
                    for (i, byte) in expected[at..at + n].iter_mut().enumerate() {
                        let mask = mask[i % 4];
                        *byte = *byte & !mask | texel[i] & mask;
                    }
                }
            }
            let mut found = vec![0; expected.len()];
            device.read(&image, whole, &mut found).unwrap();
            assert!(expected == found, "{format:?} {region:?}");
        }
        filled += 1;
    }
    assert!(filled >= 9, "{filled}");
}
#[test]
fn a_cleared_image_has_the_bits_of_its_texel() {
    use HostFormat::*;
    let Some(mut device) = crate::accel::tests::external_device() else {
        return;
    };
    let size = [20, 10];
    let whole = [0, 0, size[0], size[1]];
    let bytes = || (0..=255u8).map(|b| [b, 255 - b, b ^ 0x5a, b.wrapping_mul(3)]);
    // Numbers, zeros of both signs, denormals, infinities and others.
    let halves = [
        0u16, 0x3c00, 0x3801, 0x0400, 0x7bff, 0x8000, 0xbc00, 0x0001, 0x03ff, 0x7c00, 0xfc00,
        0x7e01,
    ];
    let floats = [
        0f32,
        1.,
        0.1,
        0.7,
        1. - f32::EPSILON / 2.,
        f32::MIN_POSITIVE,
        1e30,
        -0.,
        -2.5,
        1e-40,
        f32::INFINITY,
        f32::from_bits(0x7fc0_1234),
    ];
    let mut cleared = 0;
    for (id, format) in (1 << 41..).zip([
        R8,
        Rg8,
        Rgba8,
        Rgba8Srgb,
        Bgra8,
        Rgb10a2,
        Rgb11f,
        R16f,
        Rg16f,
        Rgba16f,
        R32f,
        Rg32f,
        Rgba32f,
        Depth24Stencil8,
        Depth32f,
    ]) {
        let n = format.bytes();
        let image = HostImage { id, format, size };
        let texels: Vec<Vec<u8>> = match format {
            R16f | Rg16f | Rgba16f => (0..halves.len())
                .map(|i| {
                    let all = halves.iter().cycle().skip(i);
                    all.flat_map(|h| h.to_le_bytes()).take(n).collect()
                })
                .collect(),
            R32f | Rg32f | Rgba32f => (0..floats.len())
                .map(|i| {
                    let all = floats.iter().cycle().skip(i);
                    all.flat_map(|f| f.to_le_bytes()).take(n).collect()
                })
                .collect(),
            Depth32f => (floats[..6].iter())
                .map(|f| f.to_le_bytes().to_vec())
                .collect(),
            Depth24Stencil8 => [
                0,
                0xff_ffff,
                0xabff_ffff,
                0x1200_0000,
                0x3480_0001,
                0x56ff_fffe,
            ]
            .map(|w: u32| w.to_le_bytes().to_vec())
            .to_vec(),
            // Every number of ten bits, and floats of few bits.
            Rgb10a2 => (0..1024u32)
                .map(|i| (i | (1023 - i) << 10 | (i ^ 341) << 20 | i << 30).to_le_bytes())
                .map(Vec::from)
                .collect(),
            Rgb11f => [
                0u32,
                0x3c0,
                0x3c0 << 11,
                0x1e0 << 22,
                0x781e_03c1,
                1,
                0x7c0,
                u32::MAX,
            ]
            .map(|w| w.to_le_bytes().to_vec())
            .to_vec(),
            _ => bytes()
                .chain([[0; 4], [255; 4], [0, 255, 0, 77]])
                .map(|b| b[..n].to_vec())
                .collect(),
        };
        let count = (size[0] * size[1]) as usize;
        let mut expected = vec![0x11u8; n * count];
        if format == Depth32f {
            expected = 0.5f32.to_le_bytes().repeat(count);
        }
        match device.upload(&image, whole, &expected) {
            Err("device-format") => continue,
            result => result.unwrap(),
        }
        for (i, texel) in texels.iter().enumerate() {
            let mask = match (format, i % 3) {
                (Depth24Stencil8, 1) => 0xff_ffffu32,
                (Depth24Stencil8, 2) => 0xff00_0000,
                _ => u32::MAX,
            };
            device.fill(&image, whole, texel, mask).unwrap();
            let mask = mask.to_le_bytes();
            for (at, byte) in expected.iter_mut().enumerate() {
                let mask = mask[at % 4];
                *byte = *byte & !mask | texel[at % n] & mask;
            }
            let mut found = vec![0; expected.len()];
            device.read(&image, whole, &mut found).unwrap();
            assert_eq!(expected[..n], found[..n], "{format:?} {texel:x?}");
            assert!(expected == found, "{format:?} {texel:x?}");
        }
        cleared += 1;
    }
    assert!(cleared >= 14, "{cleared}");
}
/// More shapes than are kept for later, while earlier commands still use them.
#[test]
fn letting_go_of_many_images_disturbs_none() {
    let Some(mut device) = crate::accel::tests::external_device() else {
        return;
    };
    let shape = |i: u64| [8 + i as u32 % 400, 8];
    let named = |i: u64| HostImage {
        id: 1 << 42 | i,
        format: HostFormat::Rgba8,
        size: shape(i),
    };
    let mut last: Option<(HostImage, [u8; 4])> = None;
    for i in 0..900 {
        let image = named(i);
        let [w, h] = image.size;
        let texel = [i as u8, (i >> 8) as u8, 3, 4];
        (device.fill(&image, [0, 0, w, h], &texel, u32::MAX)).unwrap();
        if i % 90 == 89 {
            let (image, texel) = last.take().unwrap();
            let [w, h] = image.size;
            let mut found = vec![0; (w * h * 4) as usize];
            (device.read(&image, [0, 0, w, h], &mut found)).unwrap();
            assert!(found == texel.repeat((w * h) as usize), "{i}");
        }
        // Dropping the one before lets go of it.
        last = Some((image, texel));
    }
}
#[test]
fn keeping_results_on_a_device_never_shows_in_rows() {
    keeping_results_never_shows(ROWS, 1..=24);
}
#[test]
fn keeping_results_on_a_device_never_shows_in_tiles() {
    keeping_results_never_shows(TILES, 1..=12);
}
#[test]
fn keeping_results_on_a_device_never_shows_in_more_tiles() {
    keeping_results_never_shows(TILES, 13..=24);
}
#[test]
fn keeping_stored_layers_on_a_device_never_shows() {
    keeping_results_never_shows(STORES, 1..=12);
}
#[test]
fn keeping_more_stored_layers_on_a_device_never_shows() {
    keeping_results_never_shows(STORES, 13..=24);
}
#[test]
fn keeping_depths_on_a_device_never_shows() {
    keeping_results_never_shows(DEPTHS, 1..=12);
}
#[test]
fn keeping_more_depths_on_a_device_never_shows() {
    keeping_results_never_shows(DEPTHS, 13..=24);
}
#[test]
fn keeping_depths_and_layers_on_a_device_never_shows() {
    keeping_results_never_shows(EVERYTHING, 1..=12);
}
/// The pixels of one draw over all of a surface, for both windings of front
/// faces and with the triangles as they are or mirrored.
#[test]
fn programs_see_the_side_of_a_triangle() {
    for case in 0..8 {
        let [mirrored, clockwise, parallel] = [1, 2, 4].map(|bit| case & bit != 0);
        let mut out = preamble(true);
        let target = [(SURFACES[0] >> 32) as u32, SURFACES[0] as u32];
        out.extend(words(0x800, &target));
        out.push((0, 0x810, crate::RGBA8_UNORM));
        out.push((0, 0x2144, SIDE_PROGRAM));
        out.push((0, 0x1a00, 0x1111));
        let half = [WIDTH, HEIGHT].map(|n| n as f32 / 2.);
        let height = if mirrored { -half[1] } else { half[1] };
        out.extend(words(0xa00, &[half[0].to_bits(), height.to_bits()]));
        out.extend(words(0xa0c, &half.map(|n| (n + 1. / 64.).to_bits())));
        out.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
        out.push((0, 0x191c, if clockwise { 0x900 } else { 0x901 }));
        out.push((0, 0x17ec, 0x4006_0000));
        let threads = if parallel { 3 } else { 1 };
        let (memory, stats) = crate::shade::with_shading_threads(threads, || {
            run(
                &[methods(out)],
                TILES,
                Mode::Lazy,
                crate::accel::tests::external_device(),
            )
        });
        if crate::accel::tests::external_device().is_some() {
            assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
        }
        let place = (SURFACES[0] - TABLES) as usize;
        // Mirroring once turns one winding into the other.
        let red = if mirrored != clockwise { 255 } else { 0 };
        let mut greens = std::collections::BTreeSet::new();
        for (x, y) in (0..HEIGHT).flat_map(|y| (0..WIDTH).map(move |x| (x, y))) {
            let block = (y / 16 * 256 + x / 16 * 64) * 16 + y % 16 / 8 * 512;
            let at = block as usize + crate::depth::offset((x % 16) as usize, (y % 8) as usize);
            let pixel = &memory[place + at..][..4];
            assert_eq!(
                [pixel[0], pixel[2], pixel[3]],
                [red, 0, 255],
                "{case} {x} {y}"
            );
            greens.insert(pixel[1]);
        }
        assert!(greens.len() > 8);
    }
}
/// A device has a volume of its own to filter, with a few bits of weight.
#[test]
fn volumes_look_the_same_on_a_device() {
    let mut seen = 0;
    for sampler in 0..4 {
        let mut out = preamble(true);
        out.extend(words(
            0x800,
            &[(SURFACES[0] >> 32) as u32, SURFACES[0] as u32],
        ));
        out.push((0, 0x810, crate::RGBA8_UNORM));
        out.push((0, 0x2144, VOLUME_PROGRAM));
        out.push((0, 0x1a00, 0x1111));
        let half = [WIDTH, HEIGHT].map(|n| n as f32 / 2.);
        out.extend(words(0xa00, &half.map(f32::to_bits)));
        // Away from the places where two texels are equally near.
        out.extend(words(0xa0c, &half.map(|n| (n + 1. / 37.).to_bits())));
        out.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
        out.push((0, 0x1578, 0));
        out.push((0, 0x157c, 9));
        out.extend(words(0x155c, &[2, VOLUME_SAMPLERS + 256 * sampler, 0]));
        out.extend(words(0x2380, &[256, 2, VOLUME_BANK]));
        out.push((0, 0x2490, 0x21));
        out.push((0, 0x17ec, 0x4006_0000));
        let out = methods(out);
        let commands = std::slice::from_ref(&out);
        let (expected, _) = run(commands, TILES, Mode::Lazy, None);
        let Some(device) = crate::accel::tests::external_device() else {
            continue;
        };
        let (found, stats) = run(commands, TILES, Mode::Lazy, Some(device));
        assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
        for (at, (a, b)) in expected.iter().zip(&found).enumerate() {
            assert!(a.abs_diff(*b) <= 3, "sampler {sampler} at {at}: {a} {b}");
            seen += usize::from(*a != 0);
        }
    }
    let device = crate::accel::tests::external_device().is_some();
    assert_eq!(seen > 0, device);
}
/// A colour table is drawn slice by slice and then sampled as a volume, again
/// after one of its slices changed.
#[test]
fn a_volume_is_sampled_from_its_drawn_slices() {
    use crate::accel::tests::external_device;
    let [w, h, d] = VOLUME;
    let at = SURFACES[1];
    let target = || {
        // In blocks of two by two.
        let mut out: Vec<_> = words(0x800, &[(at >> 32) as u32, at as u32, 32, h]).collect();
        out.extend([(0, 0x810, crate::RGBA8_UNORM), (0, 0x814, 0x10110)]);
        out.extend([(0, 0x818, d), (0, 0x81c, 0), (0, 0x820, 0)]);
        out.extend(words(0xff4, &[w << 16, h << 16]));
        out.extend(words(0xc00, &[w << 16, h << 16]));
        out.extend(words(0xe04, &[w << 16, h << 16]));
        out
    };
    let drawn = |slice: u32, scale: f32, [program, source]: [u32; 2]| {
        let half = [w, h].map(|n| n as f32 / 2.);
        let mut more = target();
        more.push((0, 0x2044, SLICE_VERTEX_PROGRAM));
        let bank = SLICE_VERTEX_PROGRAM + 256 * (slice + 1);
        more.extend(words(0x2380, &[256, 1, bank]));
        more.push((0, 0x2410, 0x21));
        more.extend(words(0xa00, &half.map(|n| (n * scale).to_bits())));
        more.extend(words(0xa0c, &half.map(|n| (n + 1. / 37.).to_bits())));
        full_draw(program, source, &more)
    };
    let mut clears = preamble(true);
    clears.extend(target());
    for slice in 0..d {
        let color = [0.2 * slice as f32, 1. - 0.2 * slice as f32, 0.4, 1.];
        clears.extend(words(0xd80, &color.map(f32::to_bits)));
        clears.push((0, 0x19d0, slice << 10 | 0x3c));
    }
    let mut more = vec![(0, 0x1578, 0), (0, 0x157c, 9)];
    more.extend(words(0x155c, &[2, VOLUME_SAMPLERS + 256, 0]));
    let read = full_draw(VOLUME_PROGRAM, VOLUME_BANK, &more);
    let mut all = vec![methods(clears)];
    all.extend((0..d).map(|slice| drawn(slice, 1. + slice as f32 / 4., [SHFL_PROGRAM, 0x270])));
    all.extend([read.clone(), drawn(2, 1., [0xb00, 0x800 + 256 * 3]), read]);
    let together = vec![all.concat()];
    let once = run(&all[..d as usize + 2], TILES, Mode::Lazy, None).0;
    for commands in [&all, &together] {
        let (expected, _) = run(commands, TILES, Mode::Lazy, None);
        let out = (SURFACES[0] - TABLES) as usize;
        let changed = differing(
            &expected[out..][..SURFACE as usize],
            &once[out..][..SURFACE as usize],
        );
        assert!(changed > 20, "the second draw has to see another slice");
        for mode in [Mode::Lazy, Mode::Eager] {
            let Some(device) = external_device() else {
                continue;
            };
            let (found, stats) = run(commands, TILES, mode, Some(device));
            let draws = d as usize + 3;
            assert_eq!(count(&stats, "accelerated-draw"), draws, "{stats:?}");
            // The reference mode never keeps an image.
            let wanted = if mode == Mode::Lazy { 2 } else { 0 };
            assert_eq!(count(&stats, "device-sampled-slices"), wanted, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 4);
            assert_eq!(far.count(), 0, "{stats:?}");
        }
    }
}
/// One draw over all of the first surface.
fn full_draw(program: u32, bank: u32, more: &[(u8, u32, u32)]) -> Vec<MethodWrite> {
    let mut out = preamble(true);
    out.extend(words(
        0x800,
        &[(SURFACES[0] >> 32) as u32, SURFACES[0] as u32],
    ));
    out.push((0, 0x810, crate::RGBA8_UNORM));
    out.push((0, 0x2144, program));
    out.push((0, 0x1a00, 0x1111));
    let half = [WIDTH, HEIGHT].map(|n| n as f32 / 2.);
    out.extend(words(0xa00, &half.map(f32::to_bits)));
    out.extend(words(0xa0c, &half.map(|n| (n + 1. / 37.).to_bits())));
    out.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
    out.extend(words(0x2380, &[256, 2, bank]));
    out.push((0, 0x2490, 0x21));
    out.extend(more);
    out.push((0, 0x17ec, 0x4006_0000));
    methods(out)
}
#[test]
fn cubes_look_the_same_on_a_device() {
    use crate::accel::tests::external_device;
    for (i, (_, edges)) in CUBE_SAMPLERS.into_iter().enumerate() {
        for case in 0..16 {
            let (program, bank) = (
                [CUBE_PROGRAM, CUBE_LEVEL_PROGRAM][case / 8],
                case as u32 % 8,
            );
            let sampler = VOLUME_SAMPLERS + 256 * i as u32;
            let mut more = vec![(0, 0x1578, 0), (0, 0x157c, 11)];
            more.extend(words(0x155c, &[2, sampler, 2]));
            let out = full_draw(program, 0x800 + 256 * bank, &more);
            let commands = std::slice::from_ref(&out);
            let shaded = |threads| {
                crate::shade::with_shading_threads(threads, || {
                    run(commands, TILES, Mode::Lazy, None).0
                })
            };
            let expected = shaded(1);
            assert!(expected == shaded(3));
            let blank = run(&[], TILES, Mode::Lazy, None).0;
            assert!(differing(&expected, &blank) > 1000);
            if external_device().is_none() {
                continue;
            }
            let (found, stats) = run(commands, TILES, Mode::Lazy, external_device());
            // Without the texels of other faces only the reference can do it.
            let drawn = usize::from(edges > 1);
            assert_eq!(count(&stats, "accelerated-draw"), drawn, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
            assert_eq!(far.count(), 0, "sampler {i} case {case}");
        }
    }
}
/// Draws that change rows nothing fetched yet leave their writes where they
/// are, so a clear in between must not come to stand after them.
#[test]
fn a_clear_between_draws_keeps_its_place() {
    let draw = |[x0, y0, x1, y1]: [u32; 4]| {
        let mut out: Vec<(u8, u32, u32)> = vec![];
        out.extend(words(0xe04, &[x1 << 16 | x0, y1 << 16 | y0]));
        out.push((0, 0x17ec, 0x4006_0000));
        out
    };
    let clear = |[x0, y0, x1, y1]: [u32; 4]| {
        let mut out: Vec<(u8, u32, u32)> = vec![];
        out.extend(words(0xd80, &[1f32.to_bits(), 0, 0, 1f32.to_bits()]));
        out.extend(words(0xe04, &[x1 << 16 | x0, y1 << 16 | y0]));
        out.push((0, 0x19d0, 0x3c));
        out
    };
    let inner = [16, 8, 48, 24];
    let all = [0, 0, WIDTH, HEIGHT];
    // The first draw covers everything or only the upper part.
    for (first, joined) in [(all, 1), ([0, 0, WIDTH, 16], 0)] {
        for last in [[24, 12, 32, 16], [20, 10, 44, 14], first] {
            let mut more: Vec<(u8, u32, u32)> = vec![];
            more.extend(words(0xe04, &[first[2] << 16, first[3] << 16]));
            more.push((0, 0x17ec, 0x4006_0000));
            more.extend(clear(inner));
            more.extend(draw(last)[..2].iter());
            let commands = [full_draw(0xb00, 0x800 + 256 * 7, &more)];
            let device = || -> Option<Box<dyn Accelerator>> { Some(Box::new(Software::default())) };
            let (expected, eager) = run(&commands, TILES, Mode::Eager, device());
            let (found, lazy) = run(&commands, TILES, Mode::Lazy, device());
            assert_eq!(count(&lazy, "accelerated-draw"), 2, "{lazy:?}");
            assert_eq!(count(&eager, "accelerated-draw"), 2, "{eager:?}");
            assert_eq!(count(&lazy, "device-clear-joined"), joined, "{lazy:?}");
            assert_eq!(differing(&expected, &found), 0, "{first:?} {last:?}");
        }
    }
}
/// With both kinds of depths and every comparison.
#[test]
fn exported_depths_are_the_same_on_a_device() {
    use crate::accel::tests::external_device;
    let mut changed = [0; 2];
    for case in 0..16u32 {
        let (address, format) = [(FLOAT_DEPTH, 0xa), (PACKED_DEPTH, 0x14)][case as usize % 2];
        let function = 1 + case / 2;
        let mut more = vec![
            (0, 0x810, 0),
            (0, 0x1a00, 0),
            (0, 0x12cc, 1),
            (0, 0x12e8, 1),
            (0, 0x130c, function),
        ];
        more.extend(words(
            0xfe0,
            &[(address >> 32) as u32, address as u32, format],
        ));
        let out = full_draw(DEPTH_PROGRAM, 0x800 + 256 * 7, &more);
        let commands = std::slice::from_ref(&out);
        let before = run(&[], TILES, Mode::Lazy, None).0;
        let shaded = |threads, device| {
            crate::shade::with_shading_threads(threads, || run(commands, TILES, Mode::Lazy, device))
        };
        let (expected, _) = shaded(1, None);
        assert!(expected == shaded(3, None).0);
        let place = (address - TABLES) as usize;
        changed[case as usize % 2] += differing(&expected, &before);
        assert_eq!(expected[..place], before[..place]);
        if external_device().is_none() {
            continue;
        }
        let (found, stats) = shaded(1, external_device());
        // Not every device has the packed format.
        if format != 0x14 || count(&stats, "accel-refused-device-format") == 0 {
            assert_eq!(count(&stats, "accelerated-draw"), 1, "{case} {stats:?}");
        }
        let value = |bytes: &[u8]| {
            let word = u32::from_le_bytes(bytes.try_into().unwrap());
            match format {
                0xa => (f32::from_bits(word), 0),
                _ => ((word >> 8) as f32 / 16_777_215., word & 255),
            }
        };
        let far = (expected.chunks_exact(4).zip(found.chunks_exact(4))).filter(|(a, b)| {
            a != b && {
                let ((a, s), (b, t)) = (value(a), value(b));
                (a - b).abs() > 1e-6 || s != t
            }
        });
        assert_eq!(far.count(), 0, "{case}");
    }
    assert!(changed.iter().all(|&n| n > 5000), "{changed:?}");
}
/// Vertices run together although their number decides where they go on.
#[test]
fn vertices_follow_jump_tables_together() {
    let draw = |bank: Option<[u32; 2]>, program: u32| {
        let mut more = vec![(0, 0x2044, program)];
        if let Some([high, low]) = bank {
            more.extend(words(0x2380, &[256, high, low]));
            more.push((0, 0x2410, 0x21));
        }
        let out = full_draw(0xb00, 0x800 + 256 * 7, &more);
        run(&[out], TILES, Mode::Lazy, None)
    };
    let (expected, _) = draw(None, 0xa00);
    let blank = run(&[], TILES, Mode::Lazy, None).0;
    assert!(differing(&expected, &blank) > 1000);
    // The table lies behind the program, in the memory of programs.
    let (found, stats) = draw(Some([1, VERTEX_JUMP_PROGRAM]), VERTEX_JUMP_PROGRAM);
    assert!(found == expected, "{stats:?}");
    assert!(count(&stats, "jump-table") > 0, "{stats:?}");
    let alone = |stats: &Stats| stats.keys().any(|k| k.starts_with("vertices-alone"));
    assert!(!alone(&stats), "{stats:?}");
    // Entries that lead nowhere refuse the draw.
    let nowhere = [(SURFACES[2] >> 32) as u32, SURFACES[2] as u32];
    let (found, stats) =
        crate::layered::skip_refused_draws(|| draw(Some(nowhere), VERTEX_JUMP_PROGRAM));
    assert!(found == blank, "{stats:?}");
    assert!(count(&stats, "jump-table-unknown") > 0, "{stats:?}");
    assert!(count(&stats, "vertex-no-exit") > 0, "{stats:?}");
}
/// The second triangle of a draw follows the first to a device.
#[test]
fn triangles_that_go_along_look_the_same() {
    use crate::accel::tests::external_device;
    if external_device().is_none() {
        return;
    }
    for (program, bank, more) in [
        (0xb00, 0x800 + 256 * 7, vec![]),
        // Faces turned away are not drawn, with either winding as the front.
        (
            0xb00,
            0x800 + 256 * 7,
            vec![(0, 0x1918, 1), (0, 0x191c, 0x900), (0, 0x1920, 0x405)],
        ),
        (
            0xb00,
            0x800 + 256 * 7,
            vec![(0, 0x1918, 1), (0, 0x191c, 0x901), (0, 0x1920, 0x405)],
        ),
        (JUMP_PROGRAM, 0x800 + 256 * 7, vec![]),
    ] {
        let out = full_draw(program, bank, &more);
        let commands = std::slice::from_ref(&out);
        let (expected, _) = run(commands, TILES, Mode::Lazy, None);
        let (found, stats) = run(commands, TILES, Mode::Lazy, external_device());
        assert!((expected.iter().zip(&found)).all(|(a, b)| a.abs_diff(*b) <= 1));
        let drawn = count(&stats, "accelerated-draw");
        assert_eq!(count(&stats, "alike-triangle"), drawn, "{stats:?}");
        assert_eq!(drawn + count(&stats, "culled") / 2, 1, "{stats:?}");
    }
}
#[test]
fn draws_of_many_triangles_go_to_the_device() {
    use crate::accel::tests::external_device;
    let page = 1u32;
    let many = [
        (0, 0x17c8, page),
        (0, 0x17cc, MANY_INDICES),
        (0, 0x17d0, page),
        (0, 0x17d4, MANY_INDICES + MANY - 1),
        (0, 0x17d8, 0),
        (0, 0x17dc, 0),
        (0, 0x1618, 4),
        (0, 0x17e0, MANY),
        (0, 0x1614, 0),
    ];
    let mut out = full_draw(0xb00, 0x800 + 256 * 7, &[]);
    let (expected, _) = run(std::slice::from_ref(&out), TILES, Mode::Lazy, None);
    out.pop();
    out.extend(methods(many.to_vec()));
    let commands = std::slice::from_ref(&out);
    assert!(expected == run(commands, TILES, Mode::Lazy, None).0);
    if external_device().is_some() {
        let (found, stats) = run(commands, TILES, Mode::Lazy, external_device());
        assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
        assert!((expected.iter().zip(&found)).all(|(a, b)| a.abs_diff(*b) <= 1));
    }
}
/// A strip between BEGIN and END draws what the list of its triangles does.
#[test]
fn strips_draw_like_lists() {
    use crate::accel::tests::external_device;
    let draw = |begins: &[u32]| {
        let mut out = full_draw(0xb00, 0x800 + 256 * 7, &clip_depths());
        out.pop();
        let count = STRIP.len() as u32;
        out.extend(methods(vec![
            (0, 0x17c8, 1),
            (0, 0x17cc, STRIP_INDICES),
            (0, 0x17d0, 1),
            (0, 0x17d4, STRIP_INDICES + count - 1),
            (0, 0x17d8, 0),
            (0, 0x17dc, 0),
        ]));
        for &begin in begins {
            out.extend(methods(vec![
                (0, 0x1618, begin),
                (0, 0x17e0, count),
                (0, 0x1614, 0),
            ]));
        }
        out
    };
    let usual = full_draw(0xb00, 0x800 + 256 * 7, &clip_depths());
    let (expected, _) = run(&[usual], TILES, Mode::Lazy, None);
    let blank = run(&[], TILES, Mode::Lazy, None).0;
    assert!(differing(&expected, &blank) > 1000);
    for begins in [&[5][..], &[5, 0x0400_0005]] {
        let commands = [draw(begins)];
        let (found, stats) = run(&commands, TILES, Mode::Lazy, None);
        assert!(expected == found, "{begins:x?} {stats:?}");
        if external_device().is_some() {
            let (found, stats) =
                with_device_vertices(|| run(&commands, TILES, Mode::Lazy, external_device()));
            assert!(count(&stats, "device-vertices") >= 1, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
            assert_eq!(far.count(), 0, "{begins:x?} {stats:?}");
        }
    }
}
/// Without indices, strips and longer lists draw what their triangles do.
#[test]
fn arrays_draw_like_index_lists() {
    use crate::accel::tests::external_device;
    let draw = |more: Vec<(u8, u32, u32)>| {
        let mut setup = clip_depths();
        setup.extend([
            (0, 0x1c08, NINE_CORNERS),
            (0, 0x1f04, NINE_CORNERS + 9 * 32 - 1),
        ]);
        let mut out = full_draw(0xb00, 0x800 + 256 * 7, &setup);
        out.pop();
        out.extend(methods(more));
        out
    };
    let strip = STRIP_INDICES + STRIP.len() as u32;
    let list = strip + OF_STRIP.len() as u32;
    let cases = [
        (5, 6, strip, OF_STRIP.len() as u32),
        (4, 9, list, OF_LIST.len() as u32),
    ];
    for (topology, vertices, indices, count_indices) in cases {
        let indexed = draw(vec![
            (0, 0x17c8, 1),
            (0, 0x17cc, indices),
            (0, 0x17d0, 1),
            (0, 0x17d4, indices + count_indices - 1),
            (0, 0x17d8, 0),
            (0, 0x17dc, 0),
            (0, 0x1618, 4),
            (0, 0x17e0, count_indices),
            (0, 0x1614, 0),
        ]);
        let array = draw(vec![
            (0, 0xd74, 0),
            (0, 0x1618, topology),
            (0, 0xd78, vertices),
            (0, 0x1614, 0),
        ]);
        let (expected, _) = run(&[indexed], TILES, Mode::Lazy, None);
        let blank = run(&[], TILES, Mode::Lazy, None).0;
        assert!(differing(&expected, &blank) > 1000);
        let commands = [array];
        let (found, stats) = run(&commands, TILES, Mode::Lazy, None);
        assert!(expected == found, "{topology} {stats:?}");
        if external_device().is_some() {
            let (found, stats) =
                with_device_vertices(|| run(&commands, TILES, Mode::Lazy, external_device()));
            assert!(count(&stats, "device-vertices") >= 1, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
            assert_eq!(far.count(), 0, "{topology} {stats:?}");
        }
    }
}
/// Every component X would be a picture of nothing, so zero counts as unset.
#[test]
fn a_viewport_swizzle_of_zero_is_like_none() {
    let draw = |more: &[(u8, u32, u32)]| {
        let mut all = clip_depths();
        all.extend(more);
        let out = full_draw(0xb00, 0x800 + 256 * 7, &all);
        run(&[out], TILES, Mode::Lazy, None)
    };
    let (usual, _) = draw(&[]);
    let (found, stats) = draw(&[(0, 0xa18, 0)]);
    assert!(usual == found, "{stats:?}");
    assert!(count(&stats, "assumed-swizzle-unset") > 0, "{stats:?}");
    // Others are refused.
    let other = std::panic::catch_unwind(|| draw(&[(0, 0xa18, 0x6421)]));
    assert!(other.is_err());
}
/// Streams that advance with the instances, the first one among them, give
/// each instance what a stream that never advances would.
#[test]
fn instances_read_their_own_elements() {
    use crate::accel::tests::external_device;
    let usual = preamble(true);
    let value = |offset: u32| usual.iter().rev().find(|w| w.1 == offset).unwrap().2;
    let (format, corners) = (value(0x1c00), value(0x1c08));
    let stride = format & 4095;
    let (left, right) = ((WIDTH / 2) << 16, WIDTH << 16 | WIDTH / 2);
    // Positions come from the second stream, the other attribute stays.
    let setup = |more: &[(u8, u32, u32)]| {
        let mut all = clip_depths();
        all.extend([(0, 0x1160, value(0x1160) | 1), (0, 0x1c10, format)]);
        all.extend(words(0x1c14, &[value(0x1c04), corners, 0]));
        all.extend(words(0x1f08, &[value(0x1f00), value(0x1f04)]));
        all.extend([(0, 0x17d8, 0), (0, 0x17dc, 0)]);
        all.extend(more);
        let mut out = full_draw(0xb00, 0x800 + 256 * 7, &all);
        out.pop();
        out
    };
    let launch = |begin: u32, scissor: u32| {
        methods(vec![
            (0, 0xe04, scissor),
            (0, 0x1618, begin),
            (0, 0x17e0, 6),
            (0, 0x1614, 0),
        ])
    };
    let blank = run(&[], TILES, Mode::Lazy, None).0;
    let mut pictures = vec![];
    // How many instances share an element, the first instance, and what the
    // three instances then read. Elements 1 to 4 look the same.
    for (every, base, elements) in [
        (1, 0, [0, 1, 2]),
        (2, 0, [0, 0, 1]),
        (1, 3, [3, 4, 5]),
        (3, 5, [5, 5, 5]),
    ] {
        let mut instanced = setup(&[(0, 0x1880, 1), (0, 0x1c0c, every), (0, 0x1438, base)]);
        let mut fixed = setup(&[(0, 0x1c00, format & !4095), (0, 0x1c0c, 0)]);
        for (i, scissor) in [left, right, left].into_iter().enumerate() {
            let next = if i == 0 { 4 } else { 0x0400_0004 };
            instanced.extend(launch(next, scissor));
            fixed.extend(methods(vec![(0, 0x1c08, corners + stride * elements[i])]));
            fixed.extend(launch(4, scissor));
        }
        let (expected, stats) = run(&[fixed], TILES, Mode::Lazy, None);
        assert!(differing(&expected, &blank) > 1000, "{stats:?}");
        let commands = [instanced];
        let (found, stats) = run(&commands, TILES, Mode::Lazy, None);
        assert!(expected == found, "{every} {base} {stats:?}");
        if external_device().is_some() {
            let (found, stats) =
                with_device_vertices(|| run(&commands, TILES, Mode::Lazy, external_device()));
            assert!(count(&stats, "device-vertices") >= 1, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
            assert_eq!(far.count(), 0, "{every} {base} {stats:?}");
        }
        pictures.push(expected);
    }
    for (i, one) in pictures.iter().enumerate() {
        for other in &pictures[..i] {
            assert!(differing(one, other) > 500, "{i}");
        }
    }
}
/// A bank may be bound with more bytes than there are.
#[test]
fn banks_may_end_before_their_bound_size() {
    use crate::accel::tests::external_device;
    let usual = full_draw(JUMP_PROGRAM, 0x800 + 256 * 7, &[]);
    // The same bank where the memory nearly ends, behind all that is drawn.
    // The program reads it at offsets that the device gets all bytes for.
    let end = REPORTS as u32;
    let mut more = words(0x2380, &[65536, 2, end]).collect::<Vec<_>>();
    more.push((0, 0x2490, 0x21));
    let large = [vec![], full_draw(JUMP_PROGRAM, end, &more)];
    let draw = |device| {
        let before = BETWEEN.replace(|cpu, i| {
            if i == 0 {
                let mut bank = [0; 256];
                cpu.read(0x20000 + 0x800 + 256 * 7, &mut bank).unwrap();
                cpu.write(0x20000 + u64::from(REPORTS as u32), &bank)
                    .unwrap();
            }
        });
        let out = run(&large, TILES, Mode::Lazy, device);
        BETWEEN.set(before);
        out
    };
    let surface = (SURFACES[0] - TABLES) as usize..(SURFACES[0] - TABLES + SURFACE) as usize;
    let (expected, _) = run(&[usual], TILES, Mode::Lazy, None);
    let blank = run(&[], TILES, Mode::Lazy, None).0;
    assert!(differing(&expected, &blank) > 1000);
    let (found, stats) = draw(None);
    assert!(
        expected[surface.clone()] == found[surface.clone()],
        "{stats:?}"
    );
    if external_device().is_some() {
        let (found, stats) = draw(external_device());
        assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
        assert!(count(&stats, "bank-partly-mapped") >= 1, "{stats:?}");
        let pixels = expected[surface.clone()].iter().zip(&found[surface]);
        let far = pixels.filter(|(a, b)| a.abs_diff(**b) > 3);
        assert_eq!(far.count(), 0, "{stats:?}");
    }
}
/// Removes what is outside of the depths 0 to 1, as the device does.
fn clip_depths() -> Vec<(u8, u32, u32)> {
    let mut out = vec![(0, 0x193c, 0x1801)];
    out.extend(words(0xc08, &[0f32, 1.].map(f32::to_bits)));
    out
}
/// Runs with vertex programs on the device, if there is one.
fn with_device_vertices<T>(f: impl FnOnce() -> T) -> T {
    let before = crate::accel::VERTICES.replace(true);
    let out = f();
    crate::accel::VERTICES.set(before);
    out
}
#[test]
fn vertex_programs_on_a_device_agree() {
    use crate::accel::tests::external_device;
    if external_device().is_none() {
        return;
    }
    let cull = |front: u32, mode: u32| vec![(0, 0x1918, 1), (0, 0x191c, front), (0, 0x1920, mode)];
    let table = |program: u32| {
        let mut more = vec![(0, 0x2044, program)];
        more.extend(words(0x2380, &[256, 1, VERTEX_JUMP_PROGRAM]));
        more.push((0, 0x2410, 0x21));
        more
    };
    // Part of the target, upside down.
    let mut part: Vec<(u8, u32, u32)> = vec![];
    part.extend(words(0xa00, &[20f32, -9.].map(f32::to_bits)));
    part.extend(words(0xa0c, &[30f32, 15.].map(f32::to_bits)));
    let mut drawn = 0;
    // All that is wrong, so that one run tells it.
    let mut wrong = vec![];
    for (case, more) in [
        vec![],
        part,
        cull(0x900, 0x404),
        cull(0x900, 0x405),
        cull(0x901, 0x404),
        cull(0x901, 0x405),
        table(VERTEX_JUMP_PROGRAM),
    ]
    .into_iter()
    .enumerate()
    {
        for program in [0xb00, SIDE_PROGRAM, JUMP_PROGRAM] {
            let front = vec![(0, 0x191c, 0x900)];
            let more = [clip_depths(), front, more.clone()].concat();
            let out = full_draw(program, 0x800 + 256 * 7, &more);
            let commands = std::slice::from_ref(&out);
            let (expected, _) = run(commands, TILES, Mode::Lazy, None);
            let (found, stats) =
                with_device_vertices(|| run(commands, TILES, Mode::Lazy, external_device()));
            let name = format!("case {case} program {program:#x} {stats:?}");
            let on_device = count(&stats, "device-vertices");
            // What the device does not take is drawn all the same.
            if on_device + count(&stats, "vertices-on-cpu") != 1
                || (program == 0xb00 && case < 6 && on_device != 1)
            {
                wrong.push(format!("path: {name}"));
            }
            drawn += on_device;
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
            let far = far.count();
            // Edges of a part may fall on either side of a center.
            let allowed = if case == 1 { 4 * WIDTH as usize } else { 0 };
            if far > allowed {
                wrong.push(format!("{far} bytes differ: {name}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(drawn >= 6, "{drawn}");
}
/// Vertices take colours from textures: from memory, from what was drawn just
/// before, from a layer, and from integers, which stay here.
#[test]
fn vertices_read_textures_on_a_device() {
    use crate::accel::tests::external_device;
    let colored = |way: usize, bank: u32, more: &[(u8, u32, u32)]| {
        let mut all = [clip_depths(), more.to_vec()].concat();
        all.push((0, 0x2044, TEXTURE_VERTEX_PROGRAMS[way]));
        all.extend(words(0x2380, &[256, 2, bank]));
        all.push((0, 0x2410, 0x21));
        full_draw(VARYING_PROGRAM, bank, &all)
    };
    let bank = |i: u32| 0x800 + 256 * i;
    // Another picture in the second surface, which the vertices read.
    let to = SURFACES[1];
    let mut target = clip_depths();
    target.extend(words(0x800, &[(to >> 32) as u32, to as u32]));
    let before = full_draw(0xb00, bank(2), &target);
    let array = [
        (0, 0x1574, (TABLES >> 32) as u32),
        (0, 0x1578, TABLES as u32 + 256),
        (0, 0x157c, 12),
        (0, 0x155c, 2),
        (0, 0x1560, VOLUME_SAMPLERS),
        (0, 0x1564, 20),
    ];
    let from_drawn = colored(0, bank(1), &[]);
    let cases = [
        ("memory", vec![colored(0, bank(1), &[])], 1),
        ("drawn", vec![before.clone(), from_drawn.clone()], 1),
        ("drawn-together", vec![[before, from_drawn].concat()], 1),
        ("layer", vec![colored(1, 0x260, &array)], 1),
        (
            "integers",
            vec![colored(2, INTEGER_BANKS[0], &[(0, 0x157c, 23)])],
            0,
        ),
    ];
    let surface = (SURFACES[0] - TABLES) as usize..(SURFACES[0] - TABLES + SURFACE) as usize;
    let blank = run(&[], TILES, Mode::Lazy, None).0;
    let mut pictures = vec![];
    let mut wrong = vec![];
    for (name, commands, on_device) in &cases {
        let (expected, stats) = run(commands, TILES, Mode::Lazy, None);
        let picture = expected[surface.clone()].to_vec();
        assert!(
            differing(&picture, &blank[surface.clone()]) > 1000,
            "{name} {stats:?}"
        );
        pictures.push(picture);
        if external_device().is_none() {
            continue;
        }
        for mode in [Mode::Lazy, Mode::Eager] {
            let (found, stats) =
                with_device_vertices(|| run(commands, TILES, mode, external_device()));
            let reading = count(&stats, "vertices-read-textures");
            let others = usize::from(name.starts_with("drawn"));
            let here = count(&stats, "device-vertices");
            if reading != *on_device || here != on_device + others {
                wrong.push(format!("path: {name} {stats:?}"));
            }
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
            let far = far.count();
            if far > 0 {
                wrong.push(format!("{far} bytes differ: {name} {stats:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    // What was drawn before matters, and the order of submission does not.
    assert!(differing(&pictures[0], &pictures[1]) > 1000);
    assert!(pictures[1] == pictures[2]);
}
/// Other outputs of a vertex program do not keep a draw from being made, and
/// what is assumed about them is told.
#[test]
fn further_vertex_outputs_do_not_refuse_a_draw() {
    use crate::accel::tests::external_device;
    let draw = |way: usize, clip: Option<u32>| {
        let mut more = clip_depths();
        more.push((0, 0x2044, OUTPUT_PROGRAMS[way]));
        more.extend(clip.map(|on| (0, 0x1510, on)));
        full_draw(0xb00, 0x800 + 256 * 7, &more)
    };
    let (expected, stats) = run(&[draw(0, None)], TILES, Mode::Lazy, None);
    let blank = run(&[], TILES, Mode::Lazy, None).0;
    assert!(differing(&expected, &blank) > 1000, "{stats:?}");
    assert!(!stats.keys().any(|k| k.starts_with("assumed-unclipped")));
    for (way, clip, assumed, on_device) in [
        // Distances that are turned off have no effect.
        (1, Some(0), None, 1),
        (1, Some(0xfc), None, 1),
        (1, Some(2), Some("assumed-unclipped"), 1),
        (1, None, Some("assumed-unclipped"), 1),
        (2, None, Some("assumed-position-default"), 1),
        (3, None, Some("assumed-undeclared-dropped"), 1),
        (4, None, Some("assumed-layer-default"), 0),
    ] {
        let commands = [draw(way, clip)];
        let told = |stats: &Stats| {
            let all = [
                "assumed-unclipped",
                "assumed-position-default",
                "assumed-undeclared-dropped",
                "assumed-layer-default",
            ];
            let found: Vec<_> = all.into_iter().filter(|n| count(stats, n) > 0).collect();
            assert_eq!(found, Vec::from_iter(assumed), "{way} {clip:?} {stats:?}");
        };
        let (found, stats) = run(&commands, TILES, Mode::Lazy, None);
        told(&stats);
        assert!(found == expected, "{way} {clip:?} {stats:?}");
        if external_device().is_none() {
            continue;
        }
        let (found, stats) =
            with_device_vertices(|| run(&commands, TILES, Mode::Lazy, external_device()));
        told(&stats);
        let here = count(&stats, "device-vertices");
        assert_eq!(here, on_device, "{way} {clip:?} {stats:?}");
        let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
        assert_eq!(far.count(), 0, "{way} {clip:?} {stats:?}");
    }
}
/// A device gets the memory that vertices may load from, if that has limits.
#[test]
fn vertices_load_from_addresses_of_their_own() {
    use crate::accel::tests::external_device;
    let slope = [
        (0, 0x1c08, SLOPES + 0xc0),
        (0, 0x1f04, SLOPES + 0xc0 + 0xbf),
    ];
    let usual = full_draw(
        0xb00,
        0x800 + 256 * 7,
        &[clip_depths(), slope.into()].concat(),
    );
    let (usual, _) = run(&[usual], TILES, Mode::Lazy, None);
    let blank = run(&[], TILES, Mode::Lazy, None).0;
    for (way, program) in FETCH_PROGRAMS.into_iter().enumerate() {
        let mut more = [clip_depths(), slope.into()].concat();
        more.push((0, 0x2044, program));
        more.extend(words(0x2380, &[256, 1, FETCH_BANK]));
        more.push((0, 0x2410, 0x21));
        let out = full_draw(0xb00, 0x800 + 256 * 7, &more);
        let commands = [out.clone(), out];
        let (expected, stats) = run(&commands, TILES, Mode::Lazy, None);
        assert!(differing(&expected, &blank) > 1000, "{way} {stats:?}");
        if way != 1 {
            assert!(expected == usual, "{way} {stats:?}");
        }
        if external_device().is_none() {
            continue;
        }
        let (found, stats) =
            with_device_vertices(|| run(&commands, TILES, Mode::Lazy, external_device()));
        let name = format!("{way} {stats:?}");
        let windows = count(&stats, "vertices-load-windows");
        assert_eq!(windows, 1, "{name}");
        match way {
            2 => {
                assert_eq!(count(&stats, "device-vertices"), 0, "{name}");
                assert_eq!(count(&stats, "vertices-here-refused-before"), 1, "{name}");
            }
            _ => {
                assert_eq!(count(&stats, "device-vertices"), 2, "{name}");
                assert_eq!(count(&stats, "vertex-windows-known"), 1, "{name}");
            }
        }
        let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
        assert_eq!(far.count(), 0, "{name}");
    }
}
/// Depths beyond the range become its ends, and only the viewer cuts.
#[test]
fn clamped_vertices_on_a_device_agree() {
    use crate::accel::tests::external_device;
    for case in 0..8u32 {
        let (slope, tested) = (case % 4, case / 4);
        let at = SLOPES + 0xc0 * slope;
        let depths = [(FLOAT_DEPTH >> 32) as u32, FLOAT_DEPTH as u32, 0xa];
        let mut more = vec![
            (0, 0x1c08, at),
            (0, 0x1f04, at + 0xbf),
            (0, 0x12cc, tested),
            (0, 0x12e8, 1),
            (0, 0x130c, 2),
        ];
        more.extend(clip_depths());
        more.push((0, 0x193c, 0x1019));
        more.extend(words(0xfe0, &depths));
        let out = full_draw(0xb00, 0x800 + 256 * 7, &more);
        let mut clear = preamble(true);
        clear.extend(words(0xfe0, &depths));
        clear.push((0, 0xd90, 1f32.to_bits()));
        clear.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
        clear.push((0, 0x19d0, 1));
        let commands = [methods(clear), out];
        let before = run(&commands[..1], TILES, Mode::Lazy, None).0;
        let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
        assert!(differing(&before, &expected) > 1000, "case {case}");
        if external_device().is_none() {
            continue;
        }
        let (found, stats) =
            with_device_vertices(|| run(&commands, TILES, Mode::Lazy, external_device()));
        assert_eq!(count(&stats, "device-vertices"), 1, "case {case} {stats:?}");
        assert_eq!(
            count(&stats, "accelerated-draw"),
            1,
            "case {case} {stats:?}"
        );
        let pixels = |bytes: &[u8], from: u64| -> Vec<[u8; 4]> {
            let bytes = &bytes[(from - TABLES) as usize..][..4 * (WIDTH * HEIGHT) as usize];
            bytes.chunks(4).map(|c| c.try_into().unwrap()).collect()
        };
        let far = |from: u64, same: &dyn Fn(&[u8; 4], &[u8; 4]) -> bool| {
            let pairs = pixels(&expected, from)
                .into_iter()
                .zip(pixels(&found, from));
            pairs.filter(|(a, b)| !same(a, b)).count()
        };
        let depths = far(FLOAT_DEPTH, &|a, b| {
            (f32::from_le_bytes(*a) - f32::from_le_bytes(*b)).abs() <= 2e-6
        });
        let colors = far(SURFACES[0], &|a, b| {
            a.iter().zip(b).all(|(a, b)| a.abs_diff(*b) <= 3)
        });
        // Where the viewer cuts, pixels may fall on either side.
        assert!(depths <= 4 && colors <= 4, "case {case}: {depths} {colors}");
    }
}
#[test]
fn vertices_stay_here_if_the_device_fails() {
    let out = full_draw(0xb00, 0x800 + 256 * 7, &clip_depths());
    let commands = std::slice::from_ref(&out);
    let (expected, _) = run(commands, TILES, Mode::Lazy, None);
    let device = Software {
        refuse: Some(1),
        ..Default::default()
    };
    let (found, stats) =
        with_device_vertices(|| run(commands, TILES, Mode::Lazy, Some(Box::new(device))));
    assert!(found == expected, "{stats:?}");
    assert_eq!(count(&stats, "accelerated-draw"), 0, "{stats:?}");
    assert_eq!(count(&stats, "vertices-on-cpu"), 1, "{stats:?}");
}
/// Also finds the texture that only code behind the table samples.
#[test]
fn jump_tables_lead_every_pixel_to_its_code() {
    use crate::accel::tests::external_device;
    let out = full_draw(JUMP_PROGRAM, 0x800 + 256 * 7, &[]);
    let commands = std::slice::from_ref(&out);
    let shaded = |threads, device| {
        crate::shade::with_shading_threads(threads, || run(commands, TILES, Mode::Lazy, device))
    };
    let (expected, stats) = shaded(1, None);
    assert!(count(&stats, "jump-table") > 0, "{stats:?}");
    assert_eq!(count(&stats, "jump-table-unknown"), 0);
    assert!(expected == shaded(3, None).0);
    if external_device().is_some() {
        let (found, stats) = shaded(1, external_device());
        assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
        assert!((expected.iter().zip(&found)).all(|(a, b)| a.abs_diff(*b) <= 1));
    }
    let place = (SURFACES[0] - TABLES) as usize;
    let mut sampled = std::collections::BTreeSet::new();
    for (x, y) in (0..HEIGHT).flat_map(|y| (0..WIDTH).map(move |x| (x, y))) {
        let block = (y / 16 * 256 + x / 16 * 64) * 16 + y % 16 / 8 * 512;
        let at = block as usize + crate::depth::offset((x % 16) as usize, (y % 8) as usize);
        let pixel = &expected[place + at..][..4];
        match x % 8 {
            1 => assert_eq!(pixel, [51, 0, 255, 255]),
            2 => assert_eq!(pixel, [102, 0, 255, 255]),
            3 => _ = sampled.insert(pixel.to_vec()),
            _ => assert_eq!(pixel, [255, 0, 255, 255], "{x} {y}"),
        }
    }
    assert!(sampled.len() > 1, "{sampled:?}");
}
/// Every pixel against a separate account of the tests, for one draw over all
/// of a surface with other depths and stencils in each pixel.
#[test]
fn stencils_and_depths_follow_a_separate_model() {
    let compare = |code: u32, a: u32, b: u32| match code {
        1 => false,
        2 => a < b,
        3 => a == b,
        4 => a <= b,
        5 => a > b,
        6 => a != b,
        7 => a >= b,
        _ => true,
    };
    let mut random = Random(5);
    let mut seen = [0u32; 4];
    for case in 0..144 {
        // The last third has no target zero, but others that stay bound.
        let colorless = case >= 96;
        let packed = [0x14, 0x16][case % 2];
        let threads = [1, 3][case / 2 % 2];
        // Colors for a second target go nowhere if it takes none.
        let first = if colorless { WIDE_PROGRAM } else { 0xb00 };
        let program = [first, ODD_PROGRAM][case / 4 % 2];
        let format = [crate::RGBA8_UNORM, 0][case / 8 % 2];
        let deep = random.below(4) != 0;
        let write = random.below(3) != 0;
        let function = 1 + random.below(8);
        let value = random.below(5);
        // Seen from the front or behind, with one test or two.
        let (behind, sides) = (random.below(2) != 0, random.below(2) != 0);
        let tests = [stencil(&mut random), stencil(&mut random)];
        let draw = |tested: bool, second_mask: u32| {
            let mut out = preamble(true);
            let target = [(SURFACES[0] >> 32) as u32, SURFACES[0] as u32];
            out.extend(words(0x800, &target));
            if colorless {
                out.push((0, 0x810, 0));
                out.push((0, 0x850, format));
                out.push((0, 0x1a04, second_mask));
                out.push((0, 0x890, crate::RGB11_FLOAT));
                out.push((0, 0x121c, 3 | 1 << 7 | 2 << 10));
            } else {
                out.push((0, 0x810, crate::RGBA8_UNORM));
            }
            out.push((0, 0x2144, program));
            out.push((0, 0x1a00, 0x1111));
            let half = [WIDTH, HEIGHT].map(|n| n as f32 / 2.);
            // Mirrored triangles are seen from the other side.
            let height = if behind { -half[1] } else { half[1] };
            out.extend(words(0xa00, &[half[0].to_bits(), height.to_bits()]));
            let middle = half.map(|n| (n + 1. / 64.).to_bits());
            out.extend(words(0xa0c, &middle));
            out.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
            out.extend(words(0x2380, &[256, 2, 0x800 + 256 * 7]));
            out.push((0, 0x2490, 0x21));
            let depths = [(PACKED_DEPTH >> 32) as u32, PACKED_DEPTH as u32, packed];
            out.extend(words(0xfe0, &depths));
            out.push((0, 0xa14, (value as f32 / 4.).to_bits()));
            out.push((0, 0x12cc, (tested && deep).into()));
            out.push((0, 0x12e8, write.into()));
            out.push((0, 0x130c, function));
            out.push((0, 0x1380, tested.into()));
            out.extend(words(0x1384, &tests[0]));
            out.push((0, 0x1594, sides.into()));
            let [ops @ .., reference, compare, mask] = tests[1];
            out.extend(words(0x1598, &ops));
            out.extend(words(0xf54, &[reference, mask, compare]));
            out.push((0, 0x191c, 0x900));
            out.push((0, 0x1360, 0));
            out.push((0, 0x17ec, 0x4006_0000));
            vec![methods(out)]
        };
        let shaded = |commands: &[Vec<MethodWrite>]| {
            crate::shade::with_shading_threads(threads, || {
                run(commands, DEPTHS, Mode::Lazy, None).0
            })
        };
        let before = shaded(&[]);
        // Without a target and tests there is nothing to draw.
        let plain = match colorless {
            true => before.clone(),
            false => shaded(&draw(false, 0)),
        };
        // Without a format the mask makes no difference.
        let second_mask = if format == 0 { 0x1111 } else { 0 };
        let after = shaded(&draw(true, second_mask));
        if program == WIDE_PROGRAM && format != 0 && case < 104 {
            let live = std::panic::catch_unwind(|| shaded(&draw(true, 0x1111)));
            assert!(live.is_err(), "lost the colors of a second target");
        }
        let word =
            |memory: &[u8], at: usize| u32::from_le_bytes(memory[at..at + 4].try_into().unwrap());
        let [fail, depth_fail, pass, comparison, reference, mask, writes] =
            tests[usize::from(sides && behind)];
        let (depth_at, stencil_at) = if packed == 0x14 { (8, 0) } else { (0, 24) };
        let mut expected = before.clone();
        let incoming = (f64::from(value) / 4. * 16_777_215.).round_ties_even() as u32;
        for (x, y) in (0..HEIGHT).flat_map(|y| (0..WIDTH).map(move |x| (x, y))) {
            if program == ODD_PROGRAM && x % 2 != 0 {
                continue;
            }
            let block = (y / 16 * 256 + x / 16 * 64) * 16 + y % 16 / 8 * 512;
            let at = block as usize + crate::depth::offset((x % 16) as usize, (y % 8) as usize);
            let place = (PACKED_DEPTH - TABLES) as usize + at;
            let old = word(&before, place);
            let [depth, stencil] = [old >> depth_at & 0xff_ffff, old >> stencil_at & 255];
            let (op, passed) = if !compare(comparison, reference & mask, stencil & mask) {
                (fail, false)
            } else if deep && !compare(function, incoming, depth) {
                (depth_fail, false)
            } else {
                (pass, true)
            };
            seen[usize::from(op == fail) + 2 * usize::from(passed)] += 1;
            let stencil = stencil & !writes | operate(op, stencil, reference) & writes;
            let depth = match passed && deep && write {
                true => incoming,
                false => depth,
            };
            let new = depth << depth_at | stencil << stencil_at;
            expected[place..place + 4].copy_from_slice(&new.to_le_bytes());
            if passed && !colorless {
                let place = (SURFACES[0] - TABLES) as usize + at;
                expected[place..place + 4].copy_from_slice(&plain[place..place + 4]);
            }
        }
        assert_eq!(before == plain, colorless);
        if let Some(device) = crate::accel::tests::external_device() {
            let device = Some(device);
            let (found, _) = run(&draw(true, second_mask), DEPTHS, Mode::Lazy, device);
            assert_eq!(differing(&found, &expected), 0, "device, case {case}");
        }
        let wrong = after.iter().zip(&expected).position(|(a, b)| a != b);
        let n = differing(&after, &expected);
        assert_eq!(wrong, None, "case {case}: {n} {behind} {sides} {tests:?}");
    }
    assert!(seen.iter().all(|&n| n > 1000), "{seen:?}");
}
/// One draw for up to four targets leaves in each of them what a draw for only
/// that target would, whether or not there is a first one.
#[test]
fn several_targets_get_what_each_would_alone() {
    use crate::accel::tests::external_device;
    const FORMATS: [u32; 12] = [
        crate::RGBA8_UNORM,
        crate::RGBA8_SRGB,
        crate::BGRA8_UNORM,
        crate::RGB11_FLOAT,
        crate::R16_FLOAT,
        crate::RG16_FLOAT,
        crate::R32_FLOAT,
        crate::R8_UNORM,
        crate::RG8_UNORM,
        crate::RGB10A2_UNORM,
        crate::RGBA16_FLOAT,
        crate::RG32_FLOAT,
    ];
    // Of these a surface takes the place of the next one, too.
    let wide = |format| matches!(format, crate::RGBA16_FLOAT | crate::RG32_FLOAT);
    let mut used = std::collections::BTreeSet::new();
    let mut random = Random(9);
    let mut changed = 0;
    for case in 0..96 {
        // Bit by bit which targets there are, at least one after the first.
        let present = [0b1111, 0b1110, 0b0110, 0b1011, 0b1010, 0b0011][case % 6];
        let formats: [u32; 4] = std::array::from_fn(|i| {
            let room = present >> (i + 1) & 1 == 0;
            let count = FORMATS.len() - if room { 0 } else { 2 };
            FORMATS[random.below(count as u32) as usize]
        });
        let blended: [bool; 4] = std::array::from_fn(|_| random.below(2) != 0);
        let size = |i: usize| SURFACE as usize * if wide(formats[i]) { 2 } else { 1 };
        used.extend(
            (0..4)
                .filter(|i| present >> i & 1 != 0)
                .map(|i| (formats[i], blended[i])),
        );
        let tested = random.below(3) != 0;
        let write = random.below(2) != 0;
        let function = 2 + random.below(7);
        // In every other round only some channels.
        let masks: [u32; 4] = std::array::from_fn(|i| {
            let some = 1 + random.below(15);
            match i {
                _ if case / 6 % 2 == 0 => 0x1111,
                _ => (0..4).fold(0, |all, c| all | (some >> c & 1) << (4 * c)),
            }
        });
        let packed = [0x14, 0x16][case / 6 % 2];
        let threads = [1, 3][case / 2 % 2];
        let draw = |program: usize, targets: &[(usize, usize)]| {
            let mut more = vec![(0, 0x214c, 20), (0, 0x810, 0), (0, 0x1a00, 0)];
            more.push((0, 0x12e4, 1));
            if program == 4 {
                more.push((0, 0x121c, 4 | 1 << 7 | 2 << 10 | 3 << 13));
                more.push((0, 0x1a00, 0x1111));
                for slot in 1..4 {
                    more.push((0, 0x810 + 0x40 * slot, 0));
                    more.push((0, 0x1a00 + 4 * slot, 0x1111));
                    more.push((0, 0x1360 + 4 * slot, 0));
                }
            }
            for &(slot, i) in targets {
                let at = SURFACES[i];
                let to = slot as u32;
                more.extend(words(
                    0x800 + 0x40 * to,
                    &[
                        (at >> 32) as u32,
                        at as u32,
                        WIDTH,
                        HEIGHT,
                        formats[i],
                        0x10,
                        1,
                        0,
                        0,
                    ],
                ));
                more.push((0, 0x1a00 + 4 * to, masks[i]));
                more.push((0, 0x1360 + 4 * to, blended[i].into()));
                // In some cases any of the ten factors in all four places.
                let factor = |usual: u32, n: usize| match case % 4 {
                    3 => match (case / 4 + i * 3 + n * 7) % 10 {
                        color @ 0..8 => 0x4300 + color as u32,
                        plain => 0x3ff8 + plain as u32,
                    },
                    _ => usual,
                };
                let factors = [
                    1,
                    0x8006,
                    factor(0x4302, 0),
                    factor([0x4303, 0x4001][i % 2], 1),
                    0x8006,
                    factor(0x4001, 2),
                    factor(0x4303, 3),
                ];
                more.extend(words(0x1e00 + 32 * to, &factors));
            }
            let depths = [(PACKED_DEPTH >> 32) as u32, PACKED_DEPTH as u32, packed];
            more.extend(words(0xfe0, &depths));
            more.push((0, 0xa14, 0.5f32.to_bits()));
            more.push((0, 0x12cc, tested.into()));
            more.push((0, 0x12e8, write.into()));
            more.push((0, 0x130c, function));
            vec![full_draw(TARGET_PROGRAMS[program], 0x800 + 256 * 7, &more)]
        };
        let targets: Vec<_> = (0..4).filter(|i| present >> i & 1 != 0).collect();
        let all: Vec<_> = targets.iter().map(|&i| (i, i)).collect();
        let shaded = |commands: &[Vec<MethodWrite>], mode, device| {
            crate::shade::with_shading_threads(threads, || run(commands, EVERYTHING, mode, device))
        };
        let before = shaded(&[], Mode::Lazy, None).0;
        for on_device in [false, true] {
            if on_device && external_device().is_none() {
                continue;
            }
            let device = || on_device.then(external_device).flatten();
            let mut expected = before.clone();
            for &i in &targets {
                let (alone, _) = shaded(&draw(i, &[(0, i)]), Mode::Lazy, device());
                let place = (SURFACES[i] - TABLES) as usize;
                let place = place..place + size(i);
                expected[place.clone()].copy_from_slice(&alone[place]);
                // Each leaves the same depths.
                let place = (PACKED_DEPTH - TABLES) as usize;
                expected[place..].copy_from_slice(&alone[place..]);
            }
            let (found, stats) = shaded(&draw(4, &all), Mode::Lazy, device());
            let accelerated = count(&stats, "accelerated-draw");
            // Not every device has packed depths.
            let refused = count(&stats, "accel-refused-device-format");
            assert!(tested || refused == 0, "case {case} {stats:?}");
            assert_eq!(
                accelerated + refused,
                usize::from(on_device),
                "case {case} {stats:?}"
            );
            assert_eq!(
                differing(&found, &expected),
                0,
                "case {case} {formats:x?} {on_device}"
            );
            changed += differing(&found, &before);
            if on_device {
                // Compared with the reference.
                shaded(&draw(4, &all), Mode::Checked, device());
            }
        }
    }
    assert!(changed > 100_000, "{changed}");
    assert_eq!(used.len(), 2 * FORMATS.len(), "{used:x?}");
}
#[test]
fn a_lost_device_costs_only_time() {
    for scene in [ROWS, TILES, STORES, DEPTHS, EVERYTHING] {
        let commands = &submissions(77, scene, 30)[..1];
        let (expected, _) = run(commands, scene, Mode::Lazy, None);
        let mut failures = 0;
        for fail in (1..).step_by(4) {
            let device = Software {
                fail: Some(fail),
                ..Software::default()
            };
            let (found, stats) = run(commands, scene, Mode::Lazy, Some(Box::new(device)));
            if count(&stats, "prepared-again") == 0 {
                break; // It has no more calls than that.
            }
            assert_eq!(differing(&expected, &found), 0, "{fail}");
            failures += 1;
        }
        assert!(failures > 8, "{failures}");
    }
}
fn a_real_device_agrees(scene: Scene) {
    use crate::accel::tests::external_device;
    if external_device().is_none() {
        return;
    }
    for seed in 1..=12 {
        let commands = submissions(seed, scene, 40);
        let run = |mode, device| run(&commands, scene, mode, device).0;
        let eager = run(Mode::Eager, external_device());
        let lazy = run(Mode::Lazy, external_device());
        let first = eager.iter().zip(&lazy).position(|(a, b)| a != b);
        let n = differing(&eager, &lazy);
        assert_eq!(first, None, "seed {seed} {scene:?}: {n}");
        // Compared draw by draw.
        run(Mode::Checked, external_device());
    }
}
#[test]
fn a_real_device_agrees_with_itself_and_the_reference() {
    a_real_device_agrees(ROWS);
}
#[test]
fn a_real_device_agrees_in_tiles() {
    a_real_device_agrees(TILES);
}
#[test]
fn a_real_device_agrees_with_stores() {
    a_real_device_agrees(STORES);
}
#[test]
fn a_real_device_agrees_with_depths() {
    a_real_device_agrees(DEPTHS);
}
#[test]
fn a_real_device_agrees_with_everything() {
    a_real_device_agrees(EVERYTHING);
}
#[test]
fn array_samples_reduction_and_indices_agree_with_a_device() {
    use crate::accel::tests::external_device;
    // Plain R8 + [R, 0, 0, 1] + WhiteBorder + MIN/MAX reduction, and 2D array
    // TEX (type 3, LB), both sharing handle 12 in one program with 0x60/0x64.
    for (case, bank, tic_off) in [(0, 0x240, 0), (1, 0x250, 0), (2, 0x260, 256)] {
        let mut more = vec![
            (0, 0x1538, 0),
            (0, 0x1574, (TABLES >> 32) as u32),
            (0, 0x1578, TABLES as u32 + tic_off),
            (0, 0x157c, 12),
        ];
        more.extend(words(0x155c, &[2, VOLUME_SAMPLERS, 20]));
        let out = full_draw(MIXED_ARRAY_PROGRAM, bank, &more);
        let commands = std::slice::from_ref(&out);
        let shaded = |threads, device| {
            crate::shade::with_shading_threads(threads, || run(commands, TILES, Mode::Lazy, device))
        };
        let (expected, _) = shaded(1, None);
        assert!(expected == shaded(3, None).0);
        if external_device().is_none() {
            continue;
        }
        let (found, stats) = shaded(1, external_device());
        assert_eq!(count(&stats, "accelerated-draw"), 1, "{case} {stats:?}");
        // In the last case one of the two views cannot be read at all, and
        // the constants keep every pixel from the branch that would.
        let unreached = count(&stats, "texture-unreached") > 0;
        assert_eq!(unreached, case == 2, "{case} {stats:?}");
        let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
        assert_eq!(far.count(), 0, "case {case}");
    }
}
#[test]
fn quad_shuffles_and_y_direction_agree_with_a_device() {
    use crate::accel::tests::external_device;
    for program in [SHFL_PROGRAM, DIFFERENCE_PROGRAM] {
        let out = full_draw(program, 0x270, &[]);
        let commands = std::slice::from_ref(&out);
        let shaded = |threads, device| {
            crate::shade::with_shading_threads(threads, || run(commands, TILES, Mode::Lazy, device))
        };
        let (expected, _) = shaded(2, None);
        assert!(expected == shaded(3, None).0);
        // Neither all black nor of one colour.
        assert!((expected.chunks(4)).any(|p| p != &expected[..4]));
        if external_device().is_some() {
            let (found, stats) = shaded(2, external_device());
            assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 2);
            assert_eq!(far.count(), 0, "{program:#x}");
        }
    }
}
#[test]
fn tlds_array_mask_zero_agrees_with_a_device() {
    use crate::accel::tests::external_device;
    let mut more = vec![
        (0, 0x1538, 0),
        (0, 0x1574, (TABLES >> 32) as u32),
        (0, 0x1578, TABLES as u32 + 256),
        (0, 0x157c, 12),
    ];
    more.extend(words(0x155c, &[2, VOLUME_SAMPLERS, 20]));
    let out = full_draw(TLDS_ARRAY_PROGRAM, 0x260, &more);
    let commands = std::slice::from_ref(&out);
    let shaded = |threads, device| {
        crate::shade::with_shading_threads(threads, || run(commands, TILES, Mode::Lazy, device))
    };
    let (expected, _) = shaded(1, None);
    assert!(expected == shaded(3, None).0);
    if external_device().is_some() {
        let (found, stats) = shaded(1, external_device());
        assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
        let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 2);
        assert_eq!(far.count(), 0);
    }
}
/// Draw one level of the chain from the one before.
fn chain_draw(i: usize, level: u32) -> Vec<MethodWrite> {
    let [w, h] = [WIDTH, HEIGHT].map(|n| n >> level);
    let (at, gobs) = CHAIN[level as usize];
    let at = SURFACES[0] + at;
    let half = [w, h].map(|n| n as f32 / 2.);
    let mut more = vec![(0, 0x157c, CHAIN_TEXTURE), (0, 0x814, gobs << 4)];
    more.extend(words(0x155c, &[2, VOLUME_SAMPLERS, 20]));
    let target = [(at >> 32) as u32, at as u32, w.next_multiple_of(16), h];
    more.extend(words(0x800, &target));
    more.extend(words(0xff4, &[w << 16, h << 16]));
    more.extend(words(0xc00, &[w << 16, h << 16]));
    more.extend(words(0xa00, &half.map(f32::to_bits)));
    more.extend(words(0xa0c, &half.map(|n| (n + 1. / 37.).to_bits())));
    more.extend(words(0xe04, &[w << 16, h << 16]));
    full_draw(
        CHAIN_PROGRAMS[i],
        CHAIN_BANKS + 256 * (4 * i as u32 + level - 1),
        &more,
    )
}
/// Every level is drawn from the one before while all of them are bound, and
/// the smallest targets are wider than their levels.
#[test]
fn a_chain_of_levels_is_made_on_the_device() {
    use crate::accel::tests::external_device;
    for i in 0..CHAIN_PROGRAMS.len() {
        let all: Vec<_> = (1..5).map(|level| chain_draw(i, level)).collect();
        let together = vec![all.concat()];
        for commands in [&all, &together] {
            let shaded = |threads, mode, device| {
                crate::shade::with_shading_threads(threads, || run(commands, TILES, mode, device))
            };
            let (expected, _) = shaded(1, Mode::Lazy, None);
            assert!(expected == shaded(3, Mode::Lazy, None).0);
            let before = run(&[], TILES, Mode::Lazy, None).0;
            for (level, (at, _)) in CHAIN.into_iter().enumerate() {
                let at = (SURFACES[0] - TABLES + at) as usize;
                let changed = differing(&before[at..][..32], &expected[at..][..32]);
                assert_eq!(changed > 4, level > 0, "{i} {level}");
            }
            if external_device().is_none() {
                continue;
            }
            for mode in [Mode::Lazy, Mode::Eager] {
                let (found, stats) = shaded(1, mode, external_device());
                assert_eq!(count(&stats, "accelerated-draw"), 4, "{i} {stats:?}");
                assert_eq!(count(&stats, "texture-one-level"), 4, "{i} {stats:?}");
                let far = (expected.iter().zip(&found))
                    .filter(|(a, b)| a.abs_diff(**b) > 1 + 3 * i as u8);
                assert_eq!(far.count(), 0, "{i} {stats:?}");
            }
        }
    }
}
/// A draw that reads all levels gets them from the images they were drawn to,
/// again after only one of them changed.
#[test]
fn a_chain_on_the_device_is_sampled_there() {
    use crate::accel::tests::external_device;
    let mut more = vec![(0, 0x157c, CHAIN_TEXTURE)];
    more.extend(words(0x155c, &[2, VOLUME_SAMPLERS, 20]));
    let target = [(SURFACES[3] >> 32) as u32, SURFACES[3] as u32];
    more.extend(words(0x800, &target));
    let read = full_draw(CHAIN_READ_PROGRAM, CHAIN_BANKS, &more);
    // Without a draw the level only is in memory.
    for absent in [None, Some(2)] {
        let first = full_draw(SHFL_PROGRAM, 0x270, &[]);
        let chain = (1..5)
            .filter(|level| Some(*level) != absent)
            .map(|level| chain_draw(1, level));
        let mut all: Vec<_> = [first].into_iter().chain(chain).collect();
        all.push(read.clone());
        all.push(chain_draw(0, if absent.is_some() { 3 } else { 2 }));
        all.push(read.clone());
        let together = vec![all.concat()];
        for commands in [&all, &together] {
            let (expected, _) = run(commands, TILES, Mode::Lazy, None);
            let at = (SURFACES[3] - TABLES) as usize;
            let once = run(
                &commands[..commands.len().min(all.len() - 2)],
                TILES,
                Mode::Lazy,
                None,
            )
            .0;
            let same = commands.len() > 1 && expected[at..][..0x2000] == once[at..][..0x2000];
            assert!(!same, "the second draw has to see another level");
            if external_device().is_none() {
                continue;
            }
            for mode in [Mode::Lazy, Mode::Eager] {
                let (found, stats) = run(commands, TILES, mode, external_device());
                assert_eq!(count(&stats, "accelerated-draw"), all.len(), "{stats:?}");
                // The reference mode never keeps an image.
                let wanted = if mode == Mode::Lazy { 2 } else { 0 };
                assert_eq!(count(&stats, "device-sampled-levels"), wanted, "{stats:?}");
                let mixed = if absent.is_some() { wanted } else { 0 };
                assert_eq!(count(&stats, "device-sampled-mixed"), mixed, "{stats:?}");
                // Once for both draws.
                let loaded = count(&stats, "device-loaded-level");
                assert_eq!(loaded, mixed.min(1), "{stats:?}");
                let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 4);
                assert_eq!(far.count(), 0, "{stats:?}");
            }
        }
    }
}
/// A view of depths, set up before the draws of a test.
const DEPTH_VIEW: u32 = CHAIN_TEXTURE + 2;
const DEPTH_VIEW_BANK: u32 = 0xd600;
const STENCIL_VIEW: u32 = 0x100;
fn view_depths(cpu: &mut AddressSpace, at: u64, format: u32, size: [u32; 2], sampler: u32) {
    // Programs differ in where they have it.
    view_at(cpu, (at, format, size, sampler), DEPTH_VIEW, &[0, 8]);
}
fn view_at(
    cpu: &mut AddressSpace,
    (at, format, size, sampler): (u64, u32, [u32; 2], u32),
    index: u32,
    places: &[u64],
) {
    // The depth in every channel but the last, which is one.
    let single = if matches!(format, 0x29 | 0x0e) { 3 } else { 2 };
    // The stencil is in the other channel.
    let single = if format & STENCIL_VIEW == 0 {
        single
    } else {
        3 - u32::from(format & 127 == 0x0e)
    };
    let format = format & 127;
    let kinds = match format {
        0x2f => 0o7777,
        0x0d | 0x0e => 0o4444,
        _ => 0o2222,
    };
    let swizzle = match format {
        // One, the depth as an integer, and the integer one.
        0x0d | 0x0e => 0o0607 | single << 3,
        _ => 0o7000 | single * 0o111,
    };
    let view = [
        format | kinds << 7 | swizzle << 19,
        at as u32,
        3 << 21 | (at >> 32) as u32,
        1 << 3,
        7 << 29 | 1 << 23 | (size[0] - 1),
        1 << 31 | (size[1] - 1),
        0,
        0,
    ];
    let bytes: Vec<u8> = view.into_iter().flat_map(u32::to_le_bytes).collect();
    cpu.write(0x20000 + 32 * u64::from(index), &bytes).unwrap();
    let handle = index | sampler << 20;
    for place in places {
        let place = 0x20000 + u64::from(DEPTH_VIEW_BANK) + place;
        cpu.write(place, &handle.to_le_bytes()).unwrap();
    }
}
#[test]
fn depths_are_sampled_where_they_are() {
    use crate::accel::tests::external_device;
    thread_local! {
        static VIEW: std::cell::Cell<(u64, u32, [u32; 2], u32)> = const { std::cell::Cell::new((0, 0, [0; 2], 0)) };
    }
    BETWEEN.set(|cpu, i| {
        if i == 0 {
            let (at, format, size, sampler) = VIEW.get();
            view_depths(cpu, at, format, size, sampler);
        }
    });
    let mut pictures = std::collections::BTreeSet::new();
    for case in 0..24u32 {
        let (address, format, view) = [
            (FLOAT_DEPTH, 0xa, 0x2f),
            (PACKED_DEPTH, 0x14, 0x29),
            (PACKED_DEPTH, 0x16, 0x2a),
        ][case as usize % 3];
        let filtered = case / 3 % 2 == 0;
        // All of it, or a part that has to be copied out.
        let size = [[WIDTH, HEIGHT], [WIDTH - 12, HEIGHT - 8]][case as usize / 6 % 2];
        let attached = case >= 12;
        VIEW.set((address, view, size, if filtered { 1 } else { 9 }));
        let depths = [(address >> 32) as u32, address as u32, format];
        let mut more = vec![
            (0, 0x810, 0),
            (0, 0x1a00, 0),
            (0, 0x12cc, 1),
            (0, 0x12e8, 1),
            (0, 0x130c, 8),
        ];
        more.extend(words(0xfe0, &depths));
        let first = full_draw(DEPTH_PROGRAM, 0x800 + 256 * 7, &more);
        let mut more = vec![(0, 0x157c, DEPTH_VIEW)];
        more.extend(words(0x155c, &[2, VOLUME_SAMPLERS, 20]));
        // The same depths can also hide pixels, if nothing writes them.
        more.extend([(0, 0x12cc, attached.into()), (0, 0x12e8, 0), (0, 0x130c, 8)]);
        more.extend(words(0xfe0, &depths));
        let second = full_draw(0xb00, DEPTH_VIEW_BANK, &more);
        for commands in [
            vec![methods(preamble(true)), first.clone(), second.clone()],
            vec![
                methods(preamble(true)),
                [first.clone(), second.clone()].concat(),
            ],
        ] {
            let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
            let at = (SURFACES[0] - TABLES) as usize;
            let colors = at..at + SURFACE as usize;
            pictures.insert(expected[colors.clone()].to_vec());
            let software = || Some(Box::new(Software::default()) as Box<dyn Accelerator>);
            let (eager, _) = run(&commands, TILES, Mode::Eager, software());
            let (lazy, stats) = run(&commands, TILES, Mode::Lazy, software());
            assert_eq!(differing(&eager, &lazy), 0, "{case} {stats:?}");
            for (kept, mode) in [(true, Mode::Lazy), (false, Mode::Eager)] {
                let Some(device) = external_device() else {
                    continue;
                };
                let (found, stats) = run(&commands, TILES, mode, Some(device));
                // Not every device has the packed format.
                if format == 0xa || count(&stats, "accel-refused-device-format") == 0 {
                    assert_eq!(count(&stats, "accelerated-draw"), 2, "{case} {stats:?}");
                    let sampled = count(&stats, "device-sampled-depth");
                    // The reference mode never keeps an image.
                    let wanted = usize::from(kept);
                    assert_eq!(
                        sampled,
                        wanted,
                        "{case} {kept} {} {stats:?}",
                        commands.len()
                    );
                }
                let far = (expected[colors.clone()].iter().zip(&found[colors.clone()]))
                    .filter(|(a, b)| a.abs_diff(**b) > 1 + u8::from(filtered));
                assert_eq!(far.count(), 0, "{case} {stats:?}");
            }
        }
    }
    BETWEEN.set(|_, _| {});
    // Two formats of depths, filtered or not, of two sizes, at least.
    assert!(pictures.len() >= 8, "{}", pictures.len());
}
/// Programs also read depths and stencils as the integers that memory has. Only
/// the stencils have to be the same to the last bit.
/// As the passes that light a picture do: depth and material of one image,
/// which also hides pixels.
#[test]
fn depths_and_stencils_are_read_in_one_draw() {
    use crate::accel::tests::external_device;
    for (format, view) in [(0x14, 0x0e), (0x16, 0x0d)] {
        BETWEEN.set(match view {
            0x0e => |cpu, i| {
                if i == 0 {
                    both_views(cpu, 0x0e);
                }
            },
            _ => |cpu, i| {
                if i == 0 {
                    both_views(cpu, 0x0d);
                }
            },
        });
        let address = [(PACKED_DEPTH >> 32) as u32, PACKED_DEPTH as u32, format];
        let mut clears = preamble(true);
        clears.push((0, 0x12cc, 1));
        clears.extend(words(0xfe0, &address));
        clears.push((0, 0x139c, 255));
        for column in 0..WIDTH / 2 {
            let depth = (column as f32 * 0.618_034).fract();
            let rows = [(2 * column + 2) << 16 | 2 * column, HEIGHT << 16];
            // The first covers everything.
            let rows = if column == 0 {
                [WIDTH << 16, rows[1]]
            } else {
                rows
            };
            clears.extend(words(0xe04, &rows));
            clears.extend([(0, 0xd90, depth.to_bits()), (0, 0xda0, 255 - 7 * column)]);
            clears.push((0, 0x19d0, 3));
        }
        let clears = methods(clears);
        // Not tested, not equal, less or equal, and greater.
        for function in [0, 6, 4, 5] {
            let mut more = vec![(0, 0x157c, DEPTH_VIEW + 1)];
            if function != 0 {
                more.extend([(0, 0x12cc, 1), (0, 0x12e8, 0), (0, 0x130c, function)]);
                more.extend(words(0xfe0, &address));
            }
            let read = full_draw(BOTH_PROGRAM, DEPTH_VIEW_BANK, &more);
            let start = methods(preamble(true));
            for commands in [
                vec![start.clone(), clears.clone(), read.clone()],
                vec![start, [clears.clone(), read].concat()],
            ] {
                let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
                let at = (SURFACES[0] - TABLES) as usize;
                let expected = &expected[at..][..SURFACE as usize];
                let stencils: std::collections::BTreeSet<_> =
                    expected.chunks(4).map(|c| c[2]).collect();
                assert!(stencils.len() > 5, "{function} {stencils:?}");
                for mode in [Mode::Lazy, Mode::Eager] {
                    let Some(device) = external_device() else {
                        continue;
                    };
                    let (found, stats) = run(&commands, TILES, mode, Some(device));
                    assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
                    if mode == Mode::Lazy && count(&stats, "device-clear-device-format") == 0 {
                        for part in ["device-sampled-depth", "device-sampled-stencil"] {
                            assert_eq!(count(&stats, part), 1, "{stats:?}");
                        }
                    }
                    let found = &found[at..][..SURFACE as usize];
                    let far = expected.iter().zip(found).enumerate();
                    // Only depths may be one unit off, of which these are the lowest bits.
                    let near = |i: usize, a: u8, b: u8| match i % 4 {
                        1 => matches!(a.wrapping_sub(b), 0 | 1 | 255),
                        _ => a == b,
                    };
                    let far = far.filter(|(i, (a, b))| !near(*i, **a, **b));
                    let far: Vec<_> = far.take(12).collect();
                    assert!(far.is_empty(), "{view:x} {function} {far:?} {stats:?}");
                }
            }
        }
    }
    BETWEEN.set(|_, _| {});
}
fn both_views(cpu: &mut AddressSpace, format: u32) {
    let view = |format| (PACKED_DEPTH, format, [WIDTH, HEIGHT], 9);
    view_at(cpu, view(format), DEPTH_VIEW, &[8]);
    view_at(cpu, view(format | STENCIL_VIEW), DEPTH_VIEW + 1, &[16]);
}
#[test]
fn depths_are_integers_where_they_are() {
    use crate::accel::tests::external_device;
    for (format, view) in [(0x14, 0x0e), (0x16, 0x0d), (0x14, 0x10e), (0x16, 0x10d)] {
        BETWEEN.set(match view {
            0x10e => |cpu, i| {
                if i == 0 {
                    let view = 0x0e | STENCIL_VIEW;
                    view_depths(cpu, PACKED_DEPTH, view, [WIDTH, HEIGHT], 9);
                }
            },
            0x10d => |cpu, i| {
                if i == 0 {
                    let view = 0x0d | STENCIL_VIEW;
                    view_depths(cpu, PACKED_DEPTH, view, [WIDTH, HEIGHT], 9);
                }
            },
            0x0e => |cpu, i| {
                if i == 0 {
                    view_depths(cpu, PACKED_DEPTH, 0x0e, [WIDTH, HEIGHT], 9);
                }
            },
            _ => |cpu, i| {
                if i == 0 {
                    view_depths(cpu, PACKED_DEPTH, 0x0d, [WIDTH, HEIGHT], 9);
                }
            },
        });
        let address = [(PACKED_DEPTH >> 32) as u32, PACKED_DEPTH as u32, format];
        let mut clears = preamble(true);
        clears.push((0, 0x12cc, 1));
        clears.extend(words(0xfe0, &address));
        clears.push((0, 0x139c, 255));
        // All of it, so that the device has one image of known contents.
        clears.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
        clears.extend([(0, 0xd90, 0), (0, 0xda0, 0), (0, 0x19d0, 3)]);
        // Columns of many depths, near both ends and between them.
        for column in 0..WIDTH / 2 {
            let depth = match column % 4 {
                0 => column as f32 / 16777215.,
                1 => 1. - column as f32 / 16777215.,
                _ => (column as f32 * 0.618_034).fract(),
            };
            let rows = [(2 * column + 2) << 16 | 2 * column, HEIGHT << 16];
            clears.extend(words(0xe04, &rows));
            // Of the stencils too.
            let stencil = 255 - 7 * column;
            clears.extend([(0, 0xd90, depth.to_bits()), (0, 0xda0, stencil)]);
            clears.push((0, 0x19d0, 3));
        }
        // The same image can also hide pixels, like that of a lighting pass.
        let read = |function: u32| {
            let mut more = vec![(0, 0x157c, DEPTH_VIEW)];
            if function != 0 {
                more.extend([(0, 0x12cc, 1), (0, 0x12e8, 0), (0, 0x130c, function)]);
                more.extend(words(0xfe0, &address));
            }
            full_draw(INTEGER_PROGRAM, DEPTH_VIEW_BANK, &more)
        };
        let clears = methods(clears);
        // Not tested, not equal, less or equal, and greater.
        for (commands, hidden) in [0, 6, 4, 5].into_iter().flat_map(|function| {
            let (start, clears, read) = (methods(preamble(true)), clears.clone(), read(function));
            [
                (vec![start.clone(), clears.clone(), read.clone()], function),
                (vec![start, [clears, read].concat()], function),
            ]
        }) {
            let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
            let at = (SURFACES[0] - TABLES) as usize;
            let mut colors = std::collections::BTreeSet::new();
            colors.extend(expected[at..][..SURFACE as usize].chunks(4));
            let least = if matches!(hidden, 0 | 6) { 20 } else { 5 };
            assert!(colors.len() > least, "{view:x} {hidden} {}", colors.len());
            for mode in [Mode::Lazy, Mode::Eager] {
                let Some(device) = external_device() else {
                    continue;
                };
                let (found, stats) = run(&commands, TILES, mode, Some(device));
                assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
                assert_eq!(count(&stats, "texture-integers"), 1, "{stats:?}");
                // Not every device has the packed format.
                if mode == Mode::Lazy && count(&stats, "device-clear-device-format") == 0 {
                    let part = match view & STENCIL_VIEW {
                        0 => "device-sampled-depth",
                        _ => "device-sampled-stencil",
                    };
                    assert_eq!(count(&stats, part), 1, "{stats:?}");
                }
                // Devices may divide by 2^24 - 1 with an error of one unit.
                let unit = u8::from(view & STENCIL_VIEW == 0);
                let far = (expected[at..].iter().zip(&found[at..]))
                    .take(SURFACE as usize)
                    .filter(|(a, b)| a.abs_diff(**b) > unit);
                assert_eq!(far.count(), 0, "{view:x} {stats:?}");
            }
        }
    }
    BETWEEN.set(|_, _| {});
}
/// Clears of only the depth or only the stencil need the other from nowhere.
#[test]
fn clears_of_one_part_keep_the_other_on_the_device() {
    use crate::accel::tests::external_device;
    for format in [0x14, 0x16] {
        let clear = |parts, depth: f32, stencil, [x0, y0, x1, y1]: [u32; 4]| {
            let mut out = vec![(0, 0x12cc, 1)];
            let address = [(PACKED_DEPTH >> 32) as u32, PACKED_DEPTH as u32, format];
            out.extend(words(0xfe0, &address));
            out.extend([(0, 0xd90, depth.to_bits()), (0, 0xda0, stencil)]);
            out.extend([(0, 0x139c, 255), (0, 0x19d0, parts)]);
            out.splice(1..1, words(0xe04, &[x1 << 16 | x0, y1 << 16 | y0]));
            out
        };
        let all = [0, 0, WIDTH, HEIGHT];
        let steps = [
            clear(3, 0.25, 0x5a, all),
            clear(1, 0.75, 0x11, [3, 2, 50, 31]),
            clear(2, 0.5, 0x33, [16, 8, 64, 24]),
            clear(1, 1., 0x77, all),
        ];
        let alone = steps.iter().map(|step| {
            let mut out = preamble(true);
            out.extend(step);
            methods(out)
        });
        let mut together = preamble(true);
        together.extend(steps.iter().flatten());
        for commands in [alone.clone().collect(), vec![methods(together)]] {
            let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
            let mut words = std::collections::BTreeSet::new();
            let at = (PACKED_DEPTH - TABLES) as usize;
            words.extend(expected[at..][..SURFACE as usize].chunks(4));
            assert_eq!(words.len(), 2, "{format:x}");
            let software = || Some(Box::new(Software::default()) as Box<dyn Accelerator>);
            let devices = [software(), external_device(), external_device()];
            let modes = [Mode::Lazy, Mode::Lazy, Mode::Eager];
            for (device, mode) in devices.into_iter().zip(modes) {
                if device.is_some() {
                    let lazy = matches!(mode, Mode::Lazy);
                    let (found, stats) = run(&commands, TILES, mode, device);
                    assert_eq!(differing(&expected, &found), 0, "{format:x} {stats:?}");
                    if lazy && count(&stats, "device-clear-device-format") == 0 {
                        assert_eq!(count(&stats, "device-cleared-part"), 3, "{stats:?}");
                    }
                }
            }
        }
    }
}
/// The only pixel of a target adds what the program reads from it.
#[test]
fn a_single_pixel_can_read_its_own_target() {
    use crate::accel::tests::external_device;
    let mut more = vec![(0, 0x157c, CHAIN_TEXTURE + 1), (0, 0x814, 0)];
    let target = [(SURFACES[1] >> 32) as u32, SURFACES[1] as u32, 16, 1];
    more.extend(words(0x800, &target));
    for at in [0xff4, 0xc00, 0xe04] {
        more.extend(words(at, &[1 << 16, 1 << 16]));
    }
    more.extend(words(0xa00, &[0.5f32.to_bits(); 2]));
    more.extend(words(0xa0c, &[(0.5f32 + 1. / 37.).to_bits(); 2]));
    more.extend([(0, 0x12e4, 1), (0, 0x1360, 1)]);
    let factors = [1, 0x8006, 0x4001, 0x4001, 0x8006, 0x4001, 0x4001];
    more.extend(words(0x1e00, &factors));
    let draw = full_draw(CHAIN_PROGRAMS[0], TEXEL_BANK, &more);
    let at = (SURFACES[1] - TABLES) as usize;
    let before = run(&[], TILES, Mode::Lazy, None).0;
    for commands in [
        vec![draw.clone(); 2],
        vec![[draw.clone(), draw.clone()].concat()],
    ] {
        let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
        let four: Vec<u8> = before[at..][..4]
            .iter()
            .map(|b| b.saturating_mul(4))
            .collect();
        assert_eq!(expected[at..][..4], four);
        assert_eq!(
            differing(&before, &expected),
            differing(&before[at..][..4], &four)
        );
        for mode in [Mode::Lazy, Mode::Eager] {
            if let Some(device) = external_device() {
                let (found, stats) = run(&commands, TILES, mode, Some(device));
                assert_eq!(count(&stats, "accelerated-draw"), 2, "{stats:?}");
                assert_eq!(count(&stats, "device-own-texel"), 2, "{stats:?}");
                assert_eq!(differing(&expected, &found), 0);
            }
        }
    }
}
#[test]
fn integer_channels_agree_with_a_device() {
    use crate::accel::tests::external_device;
    for (i, bank) in INTEGER_BANKS.into_iter().enumerate() {
        let program = [INTEGER_PROGRAM, WIDE_INTEGER_PROGRAM][i / 2];
        let out = full_draw(program, bank, &[(0, 0x157c, 23)]);
        let commands = std::slice::from_ref(&out);
        let shaded = |threads, device| {
            crate::shade::with_shading_threads(threads, || run(commands, TILES, Mode::Lazy, device))
        };
        let (expected, _) = shaded(1, None);
        assert!(expected == shaded(3, None).0);
        assert!(differing(&run(&[], TILES, Mode::Lazy, None).0, &expected) > 1000);
        if external_device().is_some() {
            let (found, stats) = shaded(1, external_device());
            assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
            assert_eq!(count(&stats, "texture-integers"), 1, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 1);
            assert_eq!(far.count(), 0);
        }
    }
}
/// Also if the device drew them, which then has them as fractions.
#[test]
fn whole_bytes_agree_with_a_device() {
    use crate::accel::tests::external_device;
    for (case, program) in [INTEGER_PROGRAM, BYTE_PROGRAM, INTEGER_PROGRAM, BYTE_PROGRAM]
        .into_iter()
        .enumerate()
    {
        let mut more = vec![(0, 0x157c, BYTE_TEXTURE)];
        more.extend(words(0x155c, &[2, VOLUME_SAMPLERS + 512, 20]));
        let read = full_draw(program, BYTE_BANK, &more);
        let drawn = case > 1;
        let target = [(SURFACES[2] >> 32) as u32, SURFACES[2] as u32];
        let mut bytes: Vec<_> = words(0x800, &target).collect();
        bytes.extend([(0, 0x808, WIDTH), (0, 0x810, crate::R8_UINT)]);
        let draw = full_draw(0xb00, 0x800 + 256 * 7, &bytes);
        let commands = if drawn { vec![draw, read] } else { vec![read] };
        let shaded = |threads, device| {
            crate::shade::with_shading_threads(threads, || {
                run(&commands, TILES, Mode::Lazy, device)
            })
        };
        let (expected, _) = shaded(1, None);
        assert!(expected == shaded(3, None).0);
        let before = run(&commands[..commands.len() - 1], TILES, Mode::Lazy, None).0;
        assert!(differing(&before, &expected) > 1000, "{case}");
        if external_device().is_none() {
            continue;
        }
        let (found, stats) = shaded(1, external_device());
        let name = format!("{case} {stats:?}");
        let draws = commands.len() as u64;
        assert_eq!(count(&stats, "accelerated-draw"), draws as _, "{name}");
        assert_eq!(count(&stats, "texture-integers"), 1, "{name}");
        assert_eq!(
            count(&stats, "target-integers"),
            usize::from(drawn) as _,
            "{name}"
        );
        let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 1);
        assert_eq!(far.count(), 0, "{name}");
    }
}
#[test]
fn a_texture_the_device_lacks_only_matters_if_a_pixel_reads_it() {
    use crate::accel::tests::external_device;
    for (i, program) in GUARDED_PROGRAMS.into_iter().enumerate() {
        let mut more = vec![(0, 0x157c, 26)];
        more.extend(words(0x155c, &[2, VOLUME_SAMPLERS, 20]));
        let out = full_draw(program, GUARDED_BANK, &more);
        // The second time it is known whether they do.
        let commands = [out.clone(), out];
        let shaded = |threads, mode, device| {
            crate::shade::with_shading_threads(threads, || run(&commands, TILES, mode, device))
        };
        let (expected, _) = shaded(1, Mode::Lazy, None);
        assert!(expected == shaded(3, Mode::Lazy, None).0);
        assert!(differing(&run(&[], TILES, Mode::Lazy, None).0, &expected) > 1000);
        if external_device().is_none() {
            continue;
        }
        for mode in [Mode::Lazy, Mode::Eager] {
            let (found, stats) = shaded(1, mode, external_device());
            // The program is remembered from the first of these runs.
            let wanted = match (i, mode == Mode::Lazy) {
                (0, _) => [2, 2, 0, 0],
                (1, true) => [1, 1, 1, 1],
                _ => [0; 4],
            };
            let counts = [
                "texture-marked",
                "accelerated-draw",
                "unresolved-read",
                "prepared-again",
            ]
            .map(|key| count(&stats, key));
            assert_eq!(counts, wanted, "{i} {stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 1);
            assert_eq!(far.count(), 0, "{i}");
        }
    }
}
#[test]
fn global_memory_at_known_addresses_agrees_with_a_device() {
    use crate::accel::tests::external_device;
    for (program, key) in GLOBAL_PROGRAMS
        .into_iter()
        .zip(["accelerated-draw", "accel-declined-load-address"])
    {
        let out = full_draw(program, GLOBAL_BANK, &[]);
        let commands = std::slice::from_ref(&out);
        let (expected, stats) = run(commands, TILES, Mode::Lazy, None);
        assert!(count(&stats, "global-load") >= 3, "{stats:?}");
        assert!(differing(&run(&[], TILES, Mode::Lazy, None).0, &expected) > 1000);
        if external_device().is_none() {
            continue;
        }
        // A checked draw reads all of it a second time.
        for mode in [Mode::Lazy, Mode::Checked] {
            let (found, stats) = run(commands, TILES, mode, external_device());
            assert_eq!(count(&stats, key), 1, "{stats:?}");
            let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 1);
            assert_eq!(far.count(), 0, "{program:x}");
        }
    }
}
#[test]
fn a_varying_the_vertices_lack_only_matters_if_a_pixel_reads_it() {
    use crate::accel::tests::external_device;
    let depths = [(FLOAT_DEPTH >> 32) as u32, FLOAT_DEPTH as u32, 0xa];
    let mut hidden: Vec<_> = words(0xfe0, &depths).collect();
    // Equal, but all depths are the farthest.
    hidden.extend([(0, 0x12cc, 1), (0, 0x12e8, 0), (0, 0x130c, 3)]);
    hidden.push((0, 0xa14, 0.5f32.to_bits()));
    let mut clear = preamble(true);
    clear.extend(words(0xfe0, &depths));
    clear.push((0, 0xd90, 1f32.to_bits()));
    clear.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
    clear.push((0, 0x19d0, 1));
    let clear = methods(clear);
    let marks = |stats: &Stats| {
        let keys = ["varying-marked", "accelerated-draw", "unresolved-read"];
        keys.map(|key| count(stats, key))
    };
    // Nothing reads it, first by a comparison and then by the depth test.
    for (program, more) in [(ABSENT_PROGRAMS[0], &[][..]), (ABSENT_PROGRAMS[2], &hidden)] {
        let commands = [clear.clone(), full_draw(program, 0x800, more)];
        let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
        let changed = differing(&run(&commands[..1], TILES, Mode::Lazy, None).0, &expected);
        assert_eq!(changed > 1000, more.is_empty(), "{changed}");
        if external_device().is_none() {
            continue;
        }
        let (found, stats) = run(&commands, TILES, Mode::Lazy, external_device());
        assert_eq!(marks(&stats), [0, 1, 0], "{stats:?}");
        let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 1);
        assert_eq!(far.count(), 0, "{program:x}");
    }
    // A pixel does, and gets the default: 0, as it is a third component.
    let blank = run(std::slice::from_ref(&clear), TILES, Mode::Lazy, None).0;
    for program in &ABSENT_PROGRAMS[1..] {
        let out = [clear.clone(), full_draw(*program, 0x800, &[])];
        let (expected, stats) = run(&out, TILES, Mode::Lazy, None);
        assert_ne!(count(&stats, "assumed-varying-default"), 0, "{stats:?}");
        assert!(differing(&blank, &expected) > 1000);
        if external_device().is_none() {
            continue;
        }
        let (found, stats) = run(&out, TILES, Mode::Lazy, external_device());
        assert_eq!(count(&stats, "unresolved-read"), 0, "{stats:?}");
        assert_eq!(count(&stats, "accelerated-draw"), 1, "{stats:?}");
        let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 1);
        assert_eq!(far.count(), 0, "{program:x}");
    }
}
#[test]
fn a_draw_that_cannot_run_is_named_for_the_report() {
    // No program is there.
    let out = full_draw(0x7f_0000, 0x800, &[]);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(std::slice::from_ref(&out), TILES, Mode::Lazy, None)
    }));
    MODE.set(Mode::Lazy);
    let error = result.err().expect("refused");
    let error = error.downcast_ref::<String>().unwrap();
    let named = crate::refused_draws();
    assert_eq!(named.len(), 1, "{named:?} {error}");
    let reason = named[0].0.split(' ').next().unwrap();
    assert!(
        error.contains(&format!("\"{reason}\"")),
        "{named:?} {error}"
    );
}
#[test]
fn skipped_draws_leave_the_rest_as_if_they_were_not_there() {
    use crate::accel::tests::external_device;
    use crate::{refused_draws, skip_refused_draws, skipped_draws};
    let good = full_draw(ABSENT_PROGRAMS[0], 0x800, &[]);
    let missing = full_draw(0x7f_0000, 0x800, &[]);
    // A clear after a state that no model knows.
    let unknown = methods(vec![(0, 0x11fc, 2), (0, 0x19d0, 0x3c)]);
    // A clear of a layer the depth planner does not have.
    let clear = methods(vec![(0, 0x19d0, 0x401)]);
    let join = |parts: &[&Vec<MethodWrite>]| -> Vec<MethodWrite> {
        parts.iter().flat_map(|p| p.iter().copied()).collect()
    };
    let shifted = full_draw(
        ABSENT_PROGRAMS[0],
        0x800,
        &words(0xa0c, &[0; 2]).collect::<Vec<_>>(),
    );
    for device in [false, true] {
        let device = || device.then(external_device).flatten();
        let (expected, _) = run(&[join(&[&good, &shifted])], TILES, Mode::Lazy, device());
        for (bad, n) in [
            (&missing, 1),
            (&clear, 1),
            (&join(&[&missing, &missing]), 2),
        ] {
            let commands = [join(&[&good, bad, &shifted])];
            let (found, stats) = skip_refused_draws(|| run(&commands, TILES, Mode::Lazy, device()));
            assert_eq!(differing(&expected, &found), 0, "{stats:?}");
            assert_eq!(count(&stats, "skipped-draw"), n, "{stats:?}");
            assert_eq!(skipped_draws(), n as u64);
            assert_eq!(refused_draws().iter().map(|r| r.1).sum::<u64>(), n as u64);
        }
        let commands = [join(&[&good, &unknown, &shifted])];
        let (found, _) = skip_refused_draws(|| run(&commands, TILES, Mode::Lazy, device()));
        assert_eq!(differing(&expected, &found), 0);
        assert_eq!(skipped_draws(), 1);
        let named = refused_draws();
        assert!(named[0].0.contains("refused-unmodelled-11fc"), "{named:?}");
    }
}
#[test]
fn draws_into_one_image_need_the_memory_of_one() {
    let draw = full_draw(ABSENT_PROGRAMS[0], 0x800, &[]);
    let again: Vec<_> = (0..40).flat_map(|_| draw.iter().copied()).collect();
    let device = || Some(Box::new(Software::default()) as Box<dyn Accelerator>);
    let (expected, stats) = run(&[again.clone()], TILES, Mode::Lazy, device());
    assert_eq!(
        count(&stats, "device-superseded") + count(&stats, "device-extended"),
        39
    );
    LIMITS.set(Some(ExecutionLimits {
        bytes: 4 * SURFACE as usize,
        launches: 100,
    }));
    let (found, stats) = run(&[again], TILES, Mode::Lazy, device());
    LIMITS.set(None);
    assert!(expected == found, "{stats:?}");
    assert_eq!(count(&stats, "layered-bytes"), 0);
}
#[test]
fn a_submission_ends_without_what_does_not_fit_or_is_unknown() {
    use crate::{refused_draws, skip_refused_draws};
    let draw = full_draw(ABSENT_PROGRAMS[0], 0x800, &[]);
    let mut again: Vec<_> = (0..40).flat_map(|_| draw.iter().copied()).collect();
    let (expected, _) = run(&[draw.clone()], TILES, Mode::Lazy, None);
    // The end of a submission: a release to the reports, by the host methods.
    let release = methods(vec![
        (0, 0x10, (REPORTS >> 32) as u32),
        (0, 0x14, REPORTS as u32),
        (0, 0x18, 0x1234_5678),
        (0, 0x1c, 2 | 1 << 24),
    ]);
    again.extend(release.iter().copied());
    let at = (REPORTS - TABLES) as usize;
    let released = |memory: &[u8]| memory[at..at + 4] == 0x1234_5678u32.to_le_bytes();
    LIMITS.set(Some(ExecutionLimits {
        bytes: 4 * SURFACE as usize,
        launches: 100,
    }));
    let strict = std::panic::catch_unwind(|| run(&[again.clone()], TILES, Mode::Lazy, None));
    let (found, stats) = skip_refused_draws(|| run(&[again.clone()], TILES, Mode::Lazy, None));
    LIMITS.set(None);
    assert!(strict.is_err());
    assert!(released(&found), "{stats:?}");
    assert_eq!(differing(&expected[..at], &found[..at]), 0, "{stats:?}");
    let mut names: Vec<_> = refused_draws().into_iter().map(|r| r.0).collect();
    // The strict run named the draw it stopped at.
    names.retain(|name| name.starts_with("without-"));
    names.sort();
    assert_eq!(names, ["without-half-of-draws", "without-rest-of-draws"]);
    // A class that no engine has.
    let odd = [&draw[..], &methods(vec![(5, 0, 0xdead)]), &release[..]].concat();
    let (found, stats) = skip_refused_draws(|| run(&[odd], TILES, Mode::Lazy, None));
    assert!(released(&found), "{stats:?}");
    assert_eq!(differing(&expected[..at], &found[..at]), 0, "{stats:?}");
    assert_eq!(refused_draws(), [("without-method".into(), 1)]);
    assert_eq!(count(&stats, "prepared"), 2, "{stats:?}");
}
#[test]
fn refused_methods_are_left_out_without_starting_again() {
    use crate::{refused_draws, skip_refused_draws};
    let draw = full_draw(ABSENT_PROGRAMS[0], 0x800, &[]);
    let (expected, _) = run(&[draw.clone()], TILES, Mode::Lazy, None);
    let release = methods(vec![
        (0, 0x10, (REPORTS >> 32) as u32),
        (0, 0x14, REPORTS as u32),
        (0, 0x18, 0x1234_5678),
        (0, 0x1c, 2 | 1 << 24),
    ]);
    // A report that wakes the host, one without an address and an unknown
    // launch, before and after a draw.
    let compute = crate::MAXWELL_COMPUTE_B;
    let odd = methods(vec![
        (5, 0, compute),
        (5, 0x1b0c, 0),
        (5, 0x2bc, 0),
        (5, 0x1b00, (REPORTS >> 32) as u32),
        (5, 0x1b04, REPORTS as u32 + 16),
        (5, 0x1b08, 7),
        (5, 0x1b0c, 1 << 20),
        (5, 0x1b0c, 1 << 28),
    ]);
    let all = [&odd[..], &draw[..], &odd[..], &release[..]].concat();
    let strict = std::panic::catch_unwind(|| run(&[all.clone()], TILES, Mode::Lazy, None));
    assert!(strict.is_err());
    let (found, stats) = skip_refused_draws(|| run(&[all], TILES, Mode::Lazy, None));
    let at = (REPORTS - TABLES) as usize;
    assert_eq!(differing(&expected[..at], &found[..at]), 0, "{stats:?}");
    assert_eq!(found[at..at + 4], 0x1234_5678u32.to_le_bytes());
    assert_eq!(found[at + 16..at + 20], 7u32.to_le_bytes());
    assert_eq!(count(&stats, "prepared"), 1, "{stats:?}");
    let mut names = refused_draws();
    names.sort();
    // Binding the class again forgets the address.
    let missing = "method-1b0c-operation-before-address/payload";
    assert_eq!(
        names,
        [
            ("method-1b0c-mode-00100000".into(), 2),
            (missing.into(), 2),
            ("method-2bc-compute-launch-0".into(), 2),
        ]
    );
}
/// What a BEGIN that is not known would have drawn is left out with it.
#[test]
fn draws_of_an_unknown_topology_do_not_start_again() {
    use crate::{refused_draws, skip_refused_draws};
    let draw = full_draw(ABSENT_PROGRAMS[0], 0x800, &[]);
    let (expected, _) = run(&[draw.clone()], TILES, Mode::Lazy, None);
    let release = methods(vec![
        (0, 0x10, (REPORTS >> 32) as u32),
        (0, 0x14, REPORTS as u32),
        (0, 0x18, 0x1234_5678),
        (0, 0x1c, 2 | 1 << 24),
    ]);
    let odd = methods(vec![
        (0, 0x1618, 0xe),
        (0, 0x17dc, 0),
        (0, 0x17e0, 6),
        (0, 0x1614, 0),
    ]);
    // More than may be left out one by one.
    let mut all: Vec<_> = (0..40).flat_map(|_| odd.iter().copied()).collect();
    all.splice(0..0, draw);
    all.extend(release);
    let (found, stats) = skip_refused_draws(|| run(&[all], TILES, Mode::Lazy, None));
    let at = (REPORTS - TABLES) as usize;
    assert_eq!(differing(&expected[..at], &found[..at]), 0, "{stats:?}");
    assert_eq!(found[at..at + 4], 0x1234_5678u32.to_le_bytes());
    assert_eq!(count(&stats, "prepared"), 1, "{stats:?}");
    let named = refused_draws();
    let topology = ("method-1618-topology-0000000e".to_owned(), 40);
    assert!(named.contains(&topology), "{named:?}");
}
/// The same mesh again is not read again, unless something wrote to it.
#[test]
fn kept_vertices_follow_their_memory() {
    use crate::accel::tests::external_device;
    if external_device().is_none() {
        return;
    }
    let program = 0xb00;
    let bank = 0x800 + 256 * 7;
    let slope = |n: u32| {
        vec![
            (0, 0x1c08, SLOPES + 0xc0 * n),
            (0, 0x1f04, SLOPES + 0xc0 * n + 0xbf),
        ]
    };
    let more = |upload: bool| {
        let mut more = vec![];
        if upload {
            // The first corner has another place in the texture.
            more.extend(words(0x2380, &[256, 1, SLOPES + 0xc0]));
            more.extend([(0, 0x238c, 16), (0, 0x2390, 3f32.to_bits())]);
        }
        more.extend([slope(1), clip_depths()].concat());
        more
    };
    let same = full_draw(program, bank, &more(false));
    let moved = full_draw(program, bank, &more(true));
    // Within a submission and across them, before and after the write.
    let twice = [&same[..], &same[..]].concat();
    let commands = [twice, same.clone(), [&same[..], &moved[..]].concat(), same];
    let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
    let before = run(&commands[..1], TILES, Mode::Lazy, None).0;
    assert!(differing(&before, &expected) > 1000);
    let (found, stats) =
        with_device_vertices(|| run(&commands, TILES, Mode::Lazy, external_device()));
    assert_eq!(count(&stats, "device-vertices"), 6, "{stats:?}");
    assert!(count(&stats, "vertices-kept") >= 3, "{stats:?}");
    assert!(count(&stats, "mesh-kept") >= 3, "{stats:?}");
    let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 3);
    let far = far.count();
    assert!(far <= 4 * WIDTH as usize, "{far} {stats:?}");
}
#[test]
fn storage_images_store_and_max_agree_with_a_device() {
    use crate::accel::tests::external_device;
    for (program, rgb11) in [
        (STORAGE_RGB11_PROGRAM, true),
        (STORAGE_R32_MAX_PROGRAM, false),
        (STORAGE_PAIR_PROGRAM, false),
    ] {
        let mut out = preamble(true);
        out.extend(words(
            0x800,
            &[(SURFACES[0] >> 32) as u32, SURFACES[0] as u32],
        ));
        out.push((0, 0x810, crate::RGBA8_UNORM));
        out.push((0, 0x157c, 15));
        out.push((0, 0x2144, program));
        out.push((0, 0x1a00, 0));
        let half = [WIDTH, HEIGHT].map(|n| n as f32 / 2.);
        out.extend(words(0xa00, &half.map(f32::to_bits)));
        out.extend(words(0xa0c, &half.map(|n| (n + 1. / 37.).to_bits())));
        out.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
        out.push((0, 0x17ec, 0x4006_0000));
        let commands = [methods(out)];
        let shaded = |threads, mode, device| {
            crate::shade::with_shading_threads(threads, || run(&commands, TILES, mode, device))
        };
        let (expected, _) = shaded(1, Mode::Lazy, None);
        assert!(expected == shaded(3, Mode::Lazy, None).0);
        let before = run(&[], TILES, Mode::Lazy, None).0;
        let last = (SURFACES[3] - TABLES) as usize;
        let last = last..last + SURFACE as usize;
        let second = differing(&before[last.clone()], &expected[last]);
        assert_eq!(second > 1000, program == STORAGE_PAIR_PROGRAM, "{second}");
        if external_device().is_some() {
            let (found, stats) = shaded(1, Mode::Lazy, external_device());
            assert_eq!(
                count(&stats, "accelerated-stores"),
                1,
                "{program:x} {stats:?}"
            );
            let (_, checked) = shaded(1, Mode::Checked, external_device());
            assert_eq!(
                count(&checked, "accelerated-stores"),
                1,
                "{program:x} {checked:?}"
            );
            if rgb11 {
                let far = (expected.iter().zip(&found)).filter(|(a, b)| a.abs_diff(**b) > 2);
                assert_eq!(far.count(), 0);
            } else {
                assert_eq!(differing(&expected, &found), 0);
            }
        }
    }
}

/// Whatever is left between the depth planes, with the depths beyond them
/// removed or clamped and with a polygon offset.
#[test]
fn clipped_triangles_agree_with_a_device() {
    use crate::accel::tests::external_device;
    let (mut seen, mut taken) = (0, 0);
    for case in 0..128u32 {
        let slope = case % 4;
        let control = [0x1801, 0x1019, 0x1009, 0x1011][case as usize / 4 % 4];
        let range = [[0f32, 1.], [0.25, 0.75]][case as usize / 16 % 2];
        let offset = case / 32 % 2 != 0;
        let tested = case / 64 != 0;
        let at = SLOPES + 0xc0 * slope;
        let mut more = vec![
            (0, 0x1c08, at),
            (0, 0x1f04, at + 0xbf),
            (0, 0x193c, control),
            (0, 0x12cc, tested.into()),
            (0, 0x12e8, 1),
            (0, 0x130c, 2),
            (0, 0x156c, 0.5f32.to_bits()),
            (0, 0x15bc, 4f32.to_bits()),
            (0, 0x187c, 0),
            (0, 0xdc8, offset.into()),
        ];
        more.extend(words(0xc08, &range.map(f32::to_bits)));
        let depths = [(FLOAT_DEPTH >> 32) as u32, FLOAT_DEPTH as u32, 0xa];
        more.extend(words(0xfe0, &depths));
        let out = full_draw(0xb00, 0x800 + 256 * 7, &more);
        // All depths start at the farthest.
        let mut clear = preamble(true);
        clear.extend(words(0xfe0, &depths));
        clear.push((0, 0xd90, 1f32.to_bits()));
        clear.extend(words(0xe04, &[WIDTH << 16, HEIGHT << 16]));
        clear.push((0, 0x19d0, 1));
        let commands = [methods(clear), out];
        let before = run(&commands[..1], TILES, Mode::Lazy, None).0;
        let (expected, _) = run(&commands, TILES, Mode::Lazy, None);
        let drawn = differing(&before, &expected);
        seen += drawn;
        if external_device().is_none() {
            continue;
        }
        let (found, stats) = run(&commands, TILES, Mode::Lazy, external_device());
        // Equal depths at the farthest limit are not certain in perspective.
        let refused = count(&stats, "accel-declined-depth-limit");
        assert!(refused == 0 || tested && slope > 1, "case {case} {stats:?}");
        assert_eq!(
            count(&stats, "accelerated-draw") + refused,
            1,
            "case {case} {stats:?}"
        );
        taken += 1 - refused;
        // A pixel right at a plane may fall on either side of it, and there is
        // at most one in each row.
        let place = (FLOAT_DEPTH - TABLES) as usize;
        let pixels = |bytes: &[u8]| -> Vec<f32> {
            let chunks = bytes[place..][..4 * (WIDTH * HEIGHT) as usize].chunks(4);
            chunks
                .map(|c| f32::from_le_bytes(c.try_into().unwrap()))
                .collect()
        };
        let mut far = 0;
        let mut worst = 0f32;
        for (a, b) in pixels(&expected).into_iter().zip(pixels(&found)) {
            if (a - b).abs() > 2e-6 {
                far += 1;
                worst = worst.max((a - b).abs());
            }
        }
        assert!(far <= 4, "case {case}: {far} depths, {worst}");
        let place = (SURFACES[0] - TABLES) as usize;
        let colors = expected[place..].chunks(4).zip(found[place..].chunks(4));
        let far = colors
            .take((WIDTH * HEIGHT) as usize)
            .filter(|(a, b)| a.iter().zip(*b).any(|(a, b)| a.abs_diff(*b) > 2))
            .count();
        assert!(far <= 4, "case {case}: {far} colors");
    }
    assert!(seen > 100_000, "{seen}");
    assert!(external_device().is_none() || taken > 100, "{taken}");
}
