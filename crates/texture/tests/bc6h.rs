use emulator_texture::{decode_bc6h_block, decode_bc6h_rgba16f, DecodeError};

const UNSIGNED: u64 = 0xb903_f686_2638_7a3e;
const SIGNED: u64 = 0xd48f_132e_d709_67a4;

/// 4096 pseudo-random blocks; every mode and most partitions occur.
fn blocks() -> Vec<u8> {
    let mut state = 1u64;
    let next = || {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (state >> 56) as u8
    };
    std::iter::repeat_with(next).take(4096 * 16).collect()
}

#[test]
fn random_blocks_decode_like_another_implementation() {
    let input = blocks();
    let mut seen = [0; 32];
    for block in input.chunks(16) {
        let low = usize::from(block[0]);
        seen[if low & 3 < 2 { low & 3 } else { low & 31 }] += 1;
    }
    for mode in [
        0, 1, 2, 3, 6, 7, 10, 11, 14, 15, 18, 19, 22, 23, 26, 27, 30, 31,
    ] {
        assert!(seen[mode] > 50, "mode {mode}");
    }
    // Hashes of what Mesa's Vulkan driver makes of the same blocks.
    for (signed, expected) in [(false, UNSIGNED), (true, SIGNED)] {
        let out = decode_bc6h_rgba16f(&input, 256, 256, signed).unwrap();
        if let Ok(path) = std::env::var("EMU_BC6H_OUT") {
            std::fs::write(format!("{path}{}", u8::from(signed)), &out).unwrap();
        }
        let hash = out.iter().fold(0xcbf2_9ce4_8422_2325, |hash: u64, &byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        });
        assert_eq!(hash, expected, "signed {signed}: {hash:016x}");
    }
}

#[test]
fn absolute_endpoints_blend_by_their_indices() {
    // Mode 3: red from 0 to the top, green constant, blue zero.
    let mut bits = 3u128 | 0x200 << 15 | 0x3ff << 35 | 0x200 << 45;
    // Texel 15 takes the last index, all others the first.
    bits |= 15 << 124;
    let texels = decode_bc6h_block(&bits.to_le_bytes(), false);
    // 0x200 of ten bits spreads to 0x8020.
    let green = ((0x8020u32 * 31) >> 6) as u16;
    assert_eq!(texels[0], [0, green, 0]);
    assert_eq!(texels[14], [0, green, 0]);
    assert_eq!(texels[15], [0x7bff, green, 0]);
    // The same bits with signs: -1 is close to zero, 0x200 the lowest value.
    let texels = decode_bc6h_block(&bits.to_le_bytes(), true);
    assert_eq!(texels[0][1], 0xfbff);
    assert_eq!(texels[15][0], 0x8000 | (96 * 31) >> 5);
}

#[test]
fn reserved_modes_are_black_and_sizes_are_checked() {
    for mode in [19, 23, 27, 31] {
        let mut block = [0xff; 16];
        block[0] = 0xe0 | mode;
        assert_eq!(decode_bc6h_block(&block, false), [[0; 3]; 16]);
    }
    let one = [0xff; 16];
    let out = decode_bc6h_rgba16f(&one, 3, 2, true).unwrap();
    assert_eq!(out, [0, 0, 0, 0, 0, 0, 0, 0x3c].repeat(6));
    assert_eq!(
        decode_bc6h_rgba16f(&one, 5, 2, true),
        Err(DecodeError::InputLength {
            expected: 32,
            actual: 16
        })
    );
}
