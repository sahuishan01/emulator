//! BC7 (BPTC) blocks, all eight modes, from the Khronos Data Format
//! Specification 1.3, section "BPTC Compressed Texture Image Formats".

/// What a mode stores (table "Mode-dependent BPTC parameters").
struct Mode {
    subsets: usize,
    partition: u32,
    rotation: u32,
    selection: u32,
    color: u32,
    alpha: u32,
    /// P-bits per endpoint, then per subset.
    p: [bool; 2],
    index: [u32; 2],
}
#[rustfmt::skip]
const MODES: [Mode; 8] = [
    Mode { subsets: 3, partition: 4, rotation: 0, selection: 0, color: 4, alpha: 0, p: [true, false], index: [3, 0] },
    Mode { subsets: 2, partition: 6, rotation: 0, selection: 0, color: 6, alpha: 0, p: [false, true], index: [3, 0] },
    Mode { subsets: 3, partition: 6, rotation: 0, selection: 0, color: 5, alpha: 0, p: [false, false], index: [2, 0] },
    Mode { subsets: 2, partition: 6, rotation: 0, selection: 0, color: 7, alpha: 0, p: [true, false], index: [2, 0] },
    Mode { subsets: 1, partition: 0, rotation: 2, selection: 1, color: 5, alpha: 6, p: [false, false], index: [2, 3] },
    Mode { subsets: 1, partition: 0, rotation: 2, selection: 0, color: 7, alpha: 8, p: [false, false], index: [2, 2] },
    Mode { subsets: 1, partition: 0, rotation: 0, selection: 0, color: 7, alpha: 7, p: [true, false], index: [4, 0] },
    Mode { subsets: 2, partition: 6, rotation: 0, selection: 0, color: 5, alpha: 5, p: [true, false], index: [2, 0] },
];
/// Subset of each texel, one bit per texel from the first one up.
pub(crate) const TWO: [u16; 64] = [
    0xcccc, 0x8888, 0xeeee, 0xecc8, 0xc880, 0xfeec, 0xfec8, 0xec80, 0xc800, 0xffec, 0xfe80, 0xe800,
    0xffe8, 0xff00, 0xfff0, 0xf000, 0xf710, 0x008e, 0x7100, 0x08ce, 0x008c, 0x7310, 0x3100, 0x8cce,
    0x088c, 0x3110, 0x6666, 0x366c, 0x17e8, 0x0ff0, 0x718e, 0x399c, 0xaaaa, 0xf0f0, 0x5a5a, 0x33cc,
    0x3c3c, 0x55aa, 0x9696, 0xa55a, 0x73ce, 0x13c8, 0x324c, 0x3bdc, 0x6996, 0xc33c, 0x9966, 0x0660,
    0x0272, 0x04e4, 0x4e40, 0x2720, 0xc936, 0x936c, 0x39c6, 0x639c, 0x9336, 0x9cc6, 0x817e, 0xe718,
    0xccf0, 0x0fcc, 0x7744, 0xee22,
];
/// Subset of each texel, two bits per texel from the first one up.
const THREE: [u32; 64] = [
    0xaa685050, 0x6a5a5040, 0x5a5a4200, 0x5450a0a8, 0xa5a50000, 0xa0a05050, 0x5555a0a0, 0x5a5a5050,
    0xaa550000, 0xaa555500, 0xaaaa5500, 0x90909090, 0x94949494, 0xa4a4a4a4, 0xa9a59450, 0x2a0a4250,
    0xa5945040, 0x0a425054, 0xa5a5a500, 0x55a0a0a0, 0xa8a85454, 0x6a6a4040, 0xa4a45000, 0x1a1a0500,
    0x0050a4a4, 0xaaa59090, 0x14696914, 0x69691400, 0xa08585a0, 0xaa821414, 0x50a4a450, 0x6a5a0200,
    0xa9a58000, 0x5090a0a8, 0xa8a09050, 0x24242424, 0x00aa5500, 0x24924924, 0x24499224, 0x50a50a50,
    0x500aa550, 0xaaaa4444, 0x66660000, 0xa5a0a5a0, 0x50a050a0, 0x69286928, 0x44aaaa44, 0x66666600,
    0xaa444444, 0x54a854a8, 0x95809580, 0x96969600, 0xa85454a8, 0x80959580, 0xaa141414, 0x96960000,
    0xaaaa1414, 0xa05050a0, 0xa0a5a5a0, 0x96000000, 0x40804080, 0xa9a8a9a8, 0xaaaaaa44, 0x2a4a5254,
];
/// Texels whose index is stored without its top (zero) bit.
pub(crate) const ANCHOR_TWO: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];
const ANCHOR_THREE_SECOND: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];
const ANCHOR_THREE_THIRD: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

pub(crate) struct Bits(pub u128);
impl Bits {
    pub fn take(&mut self, count: u32) -> u32 {
        let value = (self.0 & ((1 << count) - 1)) as u32;
        self.0 >>= count;
        value
    }
}

pub(crate) fn weight(index: u32, bits: u32) -> u32 {
    const FOUR: [u8; 16] = [0, 4, 9, 13, 17, 21, 26, 30, 34, 38, 43, 47, 51, 55, 60, 64];
    match bits {
        2 => [0, 21, 43, 64][index as usize],
        3 => [0, 9, 18, 27, 37, 46, 55, 64][index as usize],
        _ => u32::from(FOUR[index as usize]),
    }
}

/// Decode one little-endian 16-byte BC7 (BPTC) block into 16 RGBA8 texels.
/// The reserved mode (first byte zero) decodes to zero in every channel.
pub fn decode_bc7_block(block: &[u8; 16]) -> [[u8; 4]; 16] {
    let Some(m) = MODES.get(block[0].trailing_zeros() as usize) else {
        return [[0; 4]; 16];
    };
    let mut bits = Bits(u128::from_le_bytes(*block));
    bits.take(block[0].trailing_zeros() + 1);
    let partition = bits.take(m.partition) as usize;
    let rotation = bits.take(m.rotation) as usize;
    let swapped = bits.take(m.selection) != 0;

    // Endpoints by subset and side, stored channel by channel.
    let ends = 2 * m.subsets;
    let mut raw = [[0u32; 4]; 6];
    for channel in 0..4 {
        let width = if channel < 3 { m.color } else { m.alpha };
        for end in &mut raw[..ends] {
            end[channel] = bits.take(width);
        }
    }
    let mut p = [0u32; 6];
    if m.p[0] {
        p[..ends].fill_with(|| bits.take(1));
    } else if m.p[1] {
        for pair in p[..ends].chunks_exact_mut(2) {
            pair.fill(bits.take(1));
        }
    }
    let extra = u32::from(m.p[0] || m.p[1]);
    for (end, p) in raw[..ends].iter_mut().zip(p) {
        for (channel, value) in end.iter_mut().enumerate() {
            let stored = if channel < 3 { m.color } else { m.alpha };
            if stored == 0 {
                *value = 255;
                continue;
            }
            let width = stored + extra;
            let high = (*value << extra | p) << (8 - width);
            *value = high | high >> width;
        }
    }

    let subset = |texel: usize| match m.subsets {
        1 => 0,
        2 => usize::from(TWO[partition] >> texel & 1),
        _ => (THREE[partition] >> (2 * texel) & 3) as usize,
    };
    let anchors = match m.subsets {
        1 => [0; 3],
        2 => [0, ANCHOR_TWO[partition], 0],
        _ => [
            0,
            ANCHOR_THREE_SECOND[partition],
            ANCHOR_THREE_THIRD[partition],
        ],
    };
    let mut indices = |width: u32| -> [u32; 16] {
        std::array::from_fn(|texel| {
            let anchor = width != 0 && anchors.contains(&(texel as u8));
            bits.take(width - u32::from(anchor))
        })
    };
    let first = indices(m.index[0]);
    let second = indices(m.index[1]);
    let mut sets = [(first, m.index[0]), (second, m.index[1])];
    if m.index[1] == 0 {
        sets[1] = sets[0];
    }
    if swapped {
        sets.swap(0, 1);
    }
    std::array::from_fn(|texel| {
        let [a, b] = [0, 1].map(|side| raw[2 * subset(texel) + side]);
        let [color, alpha] = [0, 1].map(|set| weight(sets[set].0[texel], sets[set].1));
        let mut out: [u8; 4] = std::array::from_fn(|channel| {
            let w = if channel < 3 { color } else { alpha };
            (((64 - w) * a[channel] + w * b[channel] + 32) >> 6) as u8
        });
        if rotation != 0 {
            out.swap(3, rotation - 1);
        }
        out
    })
}
