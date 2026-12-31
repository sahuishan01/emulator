use emulator_texture::decode_bc7_block;

/// Reproducible blocks: 4096 of each mode, every bit after the mode random.
fn blocks() -> Vec<[u8; 16]> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    (0..8 * 4096)
        .map(|i| {
            let mode = i % 8;
            let random = u128::from(next()) << 64 | u128::from(next());
            (random >> (mode + 1) << (mode + 1) | 1 << mode).to_le_bytes()
        })
        .collect()
}

/// `BC7_REFERENCE` names a directory for `tools/bc7-reference/bc7_ref.c`:
/// this test writes `blocks.bin` there and compares `texels.bin` if present.
#[test]
fn random_blocks_of_every_mode_match_the_vulkan_reference() {
    let blocks = blocks();
    let texels: Vec<u8> = blocks
        .iter()
        .flat_map(|b| decode_bc7_block(b).concat())
        .collect();
    if let Some(dir) = std::env::var_os("BC7_REFERENCE").map(std::path::PathBuf::from) {
        std::fs::write(dir.join("blocks.bin"), blocks.concat()).unwrap();
        if let Ok(reference) = std::fs::read(dir.join("texels.bin")) {
            assert_eq!(reference.len(), texels.len());
            for (i, (a, b)) in texels.chunks(64).zip(reference.chunks(64)).enumerate() {
                assert_eq!(a, b, "block {i}, mode {}", i % 8);
            }
            println!("compared {} blocks", blocks.len());
        }
    }
    // FNV-1a of the texels that matched the reference.
    let hash = texels.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
    });
    assert_eq!(hash, 0x9b1a_40c8_5624_9c10, "{hash:#018x}");
}

#[test]
fn the_reserved_mode_is_zero() {
    let mut block = [0xff; 16];
    block[0] = 0;
    assert_eq!(decode_bc7_block(&block), [[0; 4]; 16]);
}
