use emulator_texture::{decode_bc4_rgba8, decode_bc5_rgba8, DecodeError};

/// Index of texel i is i % 8, so both rows of every ramp entry are visited.
fn block(a: u8, b: u8) -> [u8; 8] {
    let bits = (0..16u64).fold(0, |w, i| w | (i % 8) << (3 * i));
    let mut out = [0; 8];
    out[0] = a;
    out[1] = b;
    out[2..].copy_from_slice(&bits.to_le_bytes()[..6]);
    out
}

#[test]
fn bc4_covers_both_ramps_and_crops_edges() {
    let red = |raw: &[u8]| -> Vec<u8> { raw.chunks_exact(4).map(|p| p[0]).collect() };
    let eight = decode_bc4_rgba8(&block(70, 0), 4, 4).unwrap();
    let ramp = [70, 0, 60, 50, 40, 30, 20, 10];
    assert_eq!(red(&eight), [ramp, ramp].concat());
    assert!(eight.chunks_exact(4).all(|p| p[1..] == [0, 0, 255]));
    let six = decode_bc4_rgba8(&block(0, 50), 4, 4).unwrap();
    let ramp = [0, 50, 10, 20, 30, 40, 0, 255];
    assert_eq!(red(&six), [ramp, ramp].concat());
    // 5x1: the second block contributes only its first texel.
    let two = [block(70, 0), block(9, 200)].concat();
    assert_eq!(
        red(&decode_bc4_rgba8(&two, 5, 1).unwrap()),
        [70, 0, 60, 50, 9]
    );
}

#[test]
fn bc5_keeps_channels_apart_and_checks_length() {
    let two = [block(70, 0), block(0, 50)].concat();
    let out = decode_bc5_rgba8(&two, 4, 4).unwrap();
    assert_eq!(out[..12], [70, 0, 0, 255, 0, 50, 0, 255, 60, 10, 0, 255]);
    assert_eq!(
        decode_bc5_rgba8(&two[..8], 4, 4),
        Err(DecodeError::InputLength {
            expected: 16,
            actual: 8
        })
    );
    assert_eq!(
        decode_bc4_rgba8(&[], 0, 4),
        Err(DecodeError::InvalidDimensions)
    );
}
