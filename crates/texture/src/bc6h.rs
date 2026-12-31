//! BC6H (BPTC float) blocks, all fourteen modes, from the Khronos Data Format
//! Specification 1.3, section "BC6H".

use crate::bc7::{weight, Bits, ANCHOR_TWO, TWO};

/// What a mode stores (tables "Endpoint and partition parameters for BPTC
/// block modes" and "Interpretation of lower/upper bits").
struct Mode {
    number: u32,
    /// Two subsets, with a partition number; one otherwise.
    two: bool,
    /// Bits of an endpoint.
    bits: u32,
    /// Bits of the offsets from the first endpoint, unless all are absolute.
    delta: Option<[u32; 3]>,
    /// Endpoint channel, its lowest bit and the number of bits, in the order
    /// in which the block stores them.
    runs: &'static [(usize, u32, u32)],
}
const R0: usize = 0;
const G0: usize = 1;
const B0: usize = 2;
const R1: usize = 3;
const G1: usize = 4;
const B1: usize = 5;
const R2: usize = 6;
const G2: usize = 7;
const B2: usize = 8;
const R3: usize = 9;
const G3: usize = 10;
const B3: usize = 11;
#[rustfmt::skip]
const MODES: [Mode; 14] = [
    Mode { number: 0, two: true, bits: 10, delta: Some([5, 5, 5]), runs: &[
        (G2, 4, 1), (B2, 4, 1), (B3, 4, 1), (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 5), (G3, 4, 1),
        (G2, 0, 4), (G1, 0, 5), (B3, 0, 1), (G3, 0, 4), (B1, 0, 5), (B3, 1, 1), (B2, 0, 4), (R2, 0, 5),
        (B3, 2, 1), (R3, 0, 5), (B3, 3, 1),
    ] },
    Mode { number: 1, two: true, bits: 7, delta: Some([6, 6, 6]), runs: &[
        (G2, 5, 1), (G3, 4, 2), (R0, 0, 7), (B3, 0, 2), (B2, 4, 1), (G0, 0, 7), (B2, 5, 1), (B3, 2, 1),
        (G2, 4, 1), (B0, 0, 7), (B3, 3, 1), (B3, 5, 1), (B3, 4, 1), (R1, 0, 6), (G2, 0, 4), (G1, 0, 6),
        (G3, 0, 4), (B1, 0, 6), (B2, 0, 4), (R2, 0, 6), (R3, 0, 6),
    ] },
    Mode { number: 2, two: true, bits: 11, delta: Some([5, 4, 4]), runs: &[
        (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 5), (R0, 10, 1), (G2, 0, 4), (G1, 0, 4), (G0, 10, 1),
        (B3, 0, 1), (G3, 0, 4), (B1, 0, 4), (B0, 10, 1), (B3, 1, 1), (B2, 0, 4), (R2, 0, 5), (B3, 2, 1),
        (R3, 0, 5), (B3, 3, 1),
    ] },
    Mode { number: 6, two: true, bits: 11, delta: Some([4, 5, 4]), runs: &[
        (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 4), (R0, 10, 1), (G3, 4, 1), (G2, 0, 4), (G1, 0, 5),
        (G0, 10, 1), (G3, 0, 4), (B1, 0, 4), (B0, 10, 1), (B3, 1, 1), (B2, 0, 4), (R2, 0, 4), (B3, 0, 1),
        (B3, 2, 1), (R3, 0, 4), (G2, 4, 1), (B3, 3, 1),
    ] },
    Mode { number: 10, two: true, bits: 11, delta: Some([4, 4, 5]), runs: &[
        (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 4), (R0, 10, 1), (B2, 4, 1), (G2, 0, 4), (G1, 0, 4),
        (G0, 10, 1), (B3, 0, 1), (G3, 0, 4), (B1, 0, 5), (B0, 10, 1), (B2, 0, 4), (R2, 0, 4), (B3, 1, 2),
        (R3, 0, 4), (B3, 4, 1), (B3, 3, 1),
    ] },
    Mode { number: 14, two: true, bits: 9, delta: Some([5, 5, 5]), runs: &[
        (R0, 0, 9), (B2, 4, 1), (G0, 0, 9), (G2, 4, 1), (B0, 0, 9), (B3, 4, 1), (R1, 0, 5), (G3, 4, 1),
        (G2, 0, 4), (G1, 0, 5), (B3, 0, 1), (G3, 0, 4), (B1, 0, 5), (B3, 1, 1), (B2, 0, 4), (R2, 0, 5),
        (B3, 2, 1), (R3, 0, 5), (B3, 3, 1),
    ] },
    Mode { number: 18, two: true, bits: 8, delta: Some([6, 5, 5]), runs: &[
        (R0, 0, 8), (G3, 4, 1), (B2, 4, 1), (G0, 0, 8), (B3, 2, 1), (G2, 4, 1), (B0, 0, 8), (B3, 3, 2),
        (R1, 0, 6), (G2, 0, 4), (G1, 0, 5), (B3, 0, 1), (G3, 0, 4), (B1, 0, 5), (B3, 1, 1), (B2, 0, 4),
        (R2, 0, 6), (R3, 0, 6),
    ] },
    Mode { number: 22, two: true, bits: 8, delta: Some([5, 6, 5]), runs: &[
        (R0, 0, 8), (B3, 0, 1), (B2, 4, 1), (G0, 0, 8), (G2, 5, 1), (G2, 4, 1), (B0, 0, 8), (G3, 5, 1),
        (B3, 4, 1), (R1, 0, 5), (G3, 4, 1), (G2, 0, 4), (G1, 0, 6), (G3, 0, 4), (B1, 0, 5), (B3, 1, 1),
        (B2, 0, 4), (R2, 0, 5), (B3, 2, 1), (R3, 0, 5), (B3, 3, 1),
    ] },
    Mode { number: 26, two: true, bits: 8, delta: Some([5, 5, 6]), runs: &[
        (R0, 0, 8), (B3, 1, 1), (B2, 4, 1), (G0, 0, 8), (B2, 5, 1), (G2, 4, 1), (B0, 0, 8), (B3, 5, 1),
        (B3, 4, 1), (R1, 0, 5), (G3, 4, 1), (G2, 0, 4), (G1, 0, 5), (B3, 0, 1), (G3, 0, 4), (B1, 0, 6),
        (B2, 0, 4), (R2, 0, 5), (B3, 2, 1), (R3, 0, 5), (B3, 3, 1),
    ] },
    Mode { number: 30, two: true, bits: 6, delta: None, runs: &[
        (R0, 0, 6), (G3, 4, 1), (B3, 0, 2), (B2, 4, 1), (G0, 0, 6), (G2, 5, 1), (B2, 5, 1), (B3, 2, 1),
        (G2, 4, 1), (B0, 0, 6), (G3, 5, 1), (B3, 3, 1), (B3, 5, 1), (B3, 4, 1), (R1, 0, 6), (G2, 0, 4),
        (G1, 0, 6), (G3, 0, 4), (B1, 0, 6), (B2, 0, 4), (R2, 0, 6), (R3, 0, 6),
    ] },
    Mode { number: 3, two: false, bits: 10, delta: None, runs: &[
        (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 10), (G1, 0, 10), (B1, 0, 10),
    ] },
    Mode { number: 7, two: false, bits: 11, delta: Some([9, 9, 9]), runs: &[
        (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 9), (R0, 10, 1), (G1, 0, 9), (G0, 10, 1), (B1, 0, 9),
        (B0, 10, 1),
    ] },
    Mode { number: 11, two: false, bits: 12, delta: Some([8, 8, 8]), runs: &[
        (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 8), (R0, 11, 1), (R0, 10, 1), (G1, 0, 8), (G0, 11, 1),
        (G0, 10, 1), (B1, 0, 8), (B0, 11, 1), (B0, 10, 1),
    ] },
    Mode { number: 15, two: false, bits: 16, delta: Some([4, 4, 4]), runs: &[
        (R0, 0, 10), (G0, 0, 10), (B0, 0, 10), (R1, 0, 4), (R0, 15, 1), (R0, 14, 1), (R0, 13, 1), (R0, 12, 1),
        (R0, 11, 1), (R0, 10, 1), (G1, 0, 4), (G0, 15, 1), (G0, 14, 1), (G0, 13, 1), (G0, 12, 1), (G0, 11, 1),
        (G0, 10, 1), (B1, 0, 4), (B0, 15, 1), (B0, 14, 1), (B0, 13, 1), (B0, 12, 1), (B0, 11, 1), (B0, 10, 1),
    ] },
];

fn sign_extend(value: i32, bits: u32) -> i32 {
    value << (32 - bits) >> (32 - bits)
}

/// Spread an endpoint over sixteen bits.
fn unquantize(value: i32, bits: u32, signed: bool) -> i32 {
    if !signed {
        return match value {
            _ if bits >= 15 => value,
            0 => 0,
            _ if value == (1 << bits) - 1 => 0xffff,
            _ => ((value << 15) + 0x4000) >> (bits - 1),
        };
    }
    if bits >= 16 {
        return value;
    }
    let size = match value.abs() {
        0 => 0,
        size if size >= (1 << (bits - 1)) - 1 => 0x7fff,
        size => ((size << 15) + 0x4000) >> (bits - 1),
    };
    size * value.signum()
}

/// Decode one little-endian 16-byte BC6H block into the bits of 16 RGB half
/// floats. The reserved modes decode to zero.
pub fn decode_bc6h_block(block: &[u8; 16], signed: bool) -> [[u16; 3]; 16] {
    let low = u32::from(block[0]);
    let short = low & 3 < 2;
    let number = if short { low & 3 } else { low & 31 };
    let Some(m) = MODES.iter().find(|m| m.number == number) else {
        return [[0; 3]; 16];
    };
    let mut bits = Bits(u128::from_le_bytes(*block));
    bits.take(if short { 2 } else { 5 });
    let mut ends = [0i32; 12];
    for &(end, from, count) in m.runs {
        ends[end] |= (bits.take(count) << from) as i32;
    }
    let partition = bits.take(if m.two { 5 } else { 0 }) as usize;

    let used = if m.two { 12 } else { 6 };
    for i in 0..used {
        let first = ends[i % 3];
        if let (3.., Some(delta)) = (i, m.delta) {
            let moved = first + sign_extend(ends[i], delta[i % 3]);
            ends[i] = moved & ((1 << m.bits) - 1);
        }
        if signed {
            ends[i] = sign_extend(ends[i], m.bits);
        }
    }
    for end in &mut ends[..used] {
        *end = unquantize(*end, m.bits, signed);
    }
    let width = if m.two { 3 } else { 4 };
    std::array::from_fn(|texel| {
        let second = m.two && TWO[partition] >> texel & 1 != 0;
        let anchor = texel == 0 || m.two && texel == usize::from(ANCHOR_TWO[partition]);
        let w = weight(bits.take(width - u32::from(anchor)), width) as i32;
        std::array::from_fn(|channel| {
            let at = channel + 6 * usize::from(second);
            let value = ((64 - w) * ends[at] + w * ends[at + 3] + 32) >> 6;
            // Scale to the bits of a finite half float.
            (match (signed, value < 0) {
                (false, _) => (value * 31) >> 6,
                (true, false) => (value * 31) >> 5,
                (true, true) => ((-value * 31) >> 5) | 0x8000,
            }) as u16
        })
    })
}
