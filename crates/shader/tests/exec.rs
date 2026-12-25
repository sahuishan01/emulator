use emulator_shader::cfg::build;
use emulator_shader::exec::{compare, run, Environment, ExecError, State};
use emulator_shader::maxwell::{list, Instr};

const EXIT: u64 = 0xe30000000007000f;
const PT_GUARD: u64 = 7 << 16;

struct Env;
impl Environment for Env {
    fn texture_size_2d(&self, handle: u16, lod: u32) -> Option<[u32; 2]> {
        match (handle, lod) {
            (8, 0) => Some([13, 7]),
            (8, 1) => Some([6, 3]),
            _ => None,
        }
    }
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        (bank == 1 && offset == 4).then_some(0.5f32.to_bits())
    }
    fn attribute(&self, attr: u16) -> Option<u32> {
        (attr == 0x80).then_some(0.25f32.to_bits())
    }
    fn texture_2d(&self, handle: u16, x: f32, y: f32, lod: f32, o: [i32; 2]) -> Option<[f32; 4]> {
        (handle == 8 && lod == 0.0).then_some([x + o[0] as f32, y + o[1] as f32, 0.5, 0.75])
    }
}

fn code(words: &[u64]) -> Vec<u8> {
    let mut out = Vec::new();
    for chunk in words.chunks(3) {
        out.extend_from_slice(&0u64.to_le_bytes());
        for i in 0..3 {
            out.extend_from_slice(&chunk.get(i).copied().unwrap_or(0).to_le_bytes());
        }
    }
    out
}
fn mov32i(d: u64, imm: u32, guard: u64) -> u64 {
    (0x010u64 << 52) | (imm as u64) << 20 | 0xf << 12 | guard << 16 | d
}
fn execute(words: &[u64]) -> Result<State, ExecError> {
    let l = list(&code(words));
    let g = build(&l).expect("cfg");
    run(&l, &g, &Env, State::default(), 1000)
}

#[test]
fn float_alu_predicates_and_branch() {
    let fadd_imm = (0x3858u64 << 48) | (0x3f800 << 20) | PT_GUARD | 1;
    let fsetp_gt = (0x36b4u64 << 48) | (7 << 39) | (0x40200 << 20) | PT_GUARD | (1 << 8) | 7;
    let bra_p0 = 0xe240_0000_0000_000fu64 | 8 << 20;
    let ipa = (0xe000u64 << 48)
        | (0xffu64 << 39)
        | (0b0111u64 << 47)
        | (0x80 << 28)
        | (0xff << 20)
        | PT_GUARD
        | (0xff << 8)
        | 4;
    // FFMA R5, R1, c[1][4], R1  -> 3 * 0.5 + 3
    let ffma_cbuf = (0x4980u64 << 48) | (1 << 39) | (1 << 34) | (1 << 20) | PT_GUARD | (1 << 8) | 5;
    let s = execute(&[
        mov32i(0, 2.0f32.to_bits(), 7),
        fadd_imm,
        fsetp_gt,
        bra_p0,
        mov32i(2, 5, 7),
        mov32i(3, 7, 0),
        ipa,
        ffma_cbuf,
        EXIT,
    ])
    .expect("runs");
    assert_eq!(f32::from_bits(s.registers[1]), 3.0);
    assert!(s.predicates[0]);
    assert_eq!(s.registers[2], 0, "skipped by the branch");
    assert_eq!(s.registers[3], 7);
    assert_eq!(f32::from_bits(s.registers[4]), 0.25);
    assert_eq!(f32::from_bits(s.registers[5]), 4.5);
}

#[test]
fn explicit_failures() {
    // XMAD.CSFU with carry input remains unsupported.
    let xmad = (0x5b00u64 << 48) | (3 << 50) | (1 << 38) | PT_GUARD;
    assert!(matches!(
        execute(&[xmad, EXIT]),
        Err(ExecError::Unsupported {
            at: 8,
            instr: Instr::Xmad { .. }
        })
    ));
    // Unbound constant buffer.
    let mov_cbuf = (0x4c98u64 << 48) | (3 << 34) | PT_GUARD;
    assert_eq!(
        execute(&[mov_cbuf, EXIT]),
        Err(ExecError::Constant {
            at: 8,
            bank: 3,
            offset: 0
        })
    );
    // Infinite loop hits the step budget.
    let self_loop = 0xe2400fffff07000fu64;
    assert_eq!(execute(&[self_loop]), Err(ExecError::StepBudget));
}

#[test]
fn compare_codes() {
    let nan = f32::NAN;
    assert_eq!(compare(1, 1.0, 2.0), Some(true));
    assert_eq!(compare(1, nan, 2.0), Some(false));
    assert_eq!(compare(9, nan, 2.0), Some(true));
    assert_eq!(compare(5, nan, 2.0), Some(false));
    assert_eq!(compare(13, nan, 2.0), Some(true));
    assert_eq!(compare(8, nan, 0.0), Some(true));
    assert_eq!(compare(16, 0.0, 0.0), None);
}

fn xmad(d: u64, a: u64, b: u64, c: u64, flags: u64) -> u64 {
    (0x5b00u64 << 48) | flags | c << 39 | b << 20 | PT_GUARD | a << 8 | d
}

#[test]
fn xmad_three_instruction_multiply() {
    // The usual 32-bit IMUL lowering: lo*lo, merged lo*hi, then hi*lo << 16 + CBCC.
    const HIGH_A: u64 = 1 << 53;
    const HIGH_B: u64 = 1 << 35;
    const PSL: u64 = 1 << 36;
    const MRG: u64 = 1 << 37;
    const BCC: u64 = 4 << 50;
    for (x, y) in [
        (3u32, 5u32),
        (0x1234_5678, 0x9abc_def1),
        (u32::MAX, 7),
        (0x10000, 0x10000),
    ] {
        let s = execute(&[
            mov32i(0, x, 7),
            mov32i(1, y, 7),
            xmad(2, 0, 1, 255, 0),
            xmad(3, 0, 1, 255, MRG | HIGH_B),
            xmad(0, 0, 3, 2, HIGH_A | HIGH_B | PSL | BCC),
            EXIT,
        ])
        .expect("runs");
        assert_eq!(s.registers[0], x.wrapping_mul(y), "{x:#x} * {y:#x}");
    }
}

#[test]
fn xmad_signed_halves_and_modes() {
    const SIGN_A: u64 = 1 << 48;
    const CHI: u64 = 2 << 50;
    const CLO: u64 = 1 << 50;
    // (-2) * 3 + (c >> 16)
    let s = execute(&[
        mov32i(0, 0xfffe, 7),
        mov32i(1, 3, 7),
        mov32i(2, 0x0005_0009, 7),
        xmad(3, 0, 1, 2, SIGN_A | CHI),
        xmad(4, 0, 1, 2, CLO),
        EXIT,
    ])
    .expect("runs");
    assert_eq!(s.registers[3] as i32, -6 + 5);
    assert_eq!(s.registers[4], 0xfffe * 3 + 9);
}

fn texs(d0: u64, d1: u64, a: u64, b: u64, handle: u64, mask: u64, kind: u64) -> u64 {
    (0xd8u64 << 56)
        | kind << 53
        | mask << 50
        | handle << 36
        | d1 << 28
        | b << 20
        | PT_GUARD
        | a << 8
        | d0
}

#[test]
fn texs_2d_lz_component_layouts() {
    let x = 0.125f32.to_bits();
    let y = 0.25f32.to_bits();
    let s = execute(&[
        mov32i(0, x, 7),
        mov32i(1, y, 7),
        texs(10, 255, 0, 1, 8, 1, 2), // G -> R10
        texs(12, 20, 0, 1, 8, 4, 2),  // RGBA -> R12,R13,R20,R21
        texs(14, 30, 0, 1, 8, 0, 2),  // RGB -> R14,R15,R30
        EXIT,
    ])
    .expect("runs");
    let r = |i: usize| f32::from_bits(s.registers[i]);
    assert_eq!(r(10), 0.25);
    assert_eq!([r(12), r(13), r(20), r(21)], [0.125, 0.25, 0.5, 0.75]);
    assert_eq!([r(14), r(15), r(30)], [0.125, 0.25, 0.5]);
    assert_eq!(s.registers[31], 0, "RGB writes only d1");
    // Unbound handle and unmodelled kind fail explicitly.
    assert!(matches!(
        execute(&[texs(10, 255, 0, 1, 9, 1, 2), EXIT]),
        Err(ExecError::Texture { handle: 9, .. })
    ));
    assert!(matches!(
        execute(&[texs(10, 255, 0, 1, 8, 1, 1), EXIT]),
        Err(ExecError::Texture { handle: 8, .. })
    ));
    assert!(matches!(
        execute(&[texs(10, 255, 0, 1, 8, 1, 4), EXIT]),
        Err(ExecError::Unsupported { .. })
    ));
}

#[test]
fn tex_2d_lz_aoffi_writes_masked_components() {
    // Z-A's word at +0xc8: TEX.LZ.AOFFI R7, R4, R7, handle 8, 2D, mask G.
    let za = 0xc0f8008120770407u64;
    let l = list(&code(&[za]));
    match l.instructions[0].1.instr {
        Instr::Tex {
            d: 7,
            a: 4,
            b: 7,
            handle: 8,
            tex_type: 2,
            mask: 0b0010,
            dc: false,
            aoffi: true,
            blod: 1,
            ..
        } => {}
        other => panic!("{other:?}"),
    }
    // offsets x = -1 (0xf), y = 2; coords (1, 3).
    let s = execute(&[
        mov32i(4, 1.0f32.to_bits(), 7),
        mov32i(5, 3.0f32.to_bits(), 7),
        mov32i(7, 0x2f, 7),
        za,
        EXIT,
    ])
    .expect("runs");
    assert_eq!(f32::from_bits(s.registers[7]), 5.0);
    // Mask R+A -> R7 = x, R8 = alpha; no AOFFI.
    let ra = (za & !(0xf << 31) & !(1 << 54)) | (0b1001 << 31);
    let s = execute(&[
        mov32i(4, 1.0f32.to_bits(), 7),
        mov32i(5, 3.0f32.to_bits(), 7),
        ra,
        EXIT,
    ])
    .expect("runs");
    assert_eq!(
        (
            f32::from_bits(s.registers[7]),
            f32::from_bits(s.registers[8])
        ),
        (1.0, 0.75)
    );
    // Depth compare stays unsupported.
    let dc = za | (1 << 50);
    assert!(matches!(
        execute(&[dc, EXIT]),
        Err(ExecError::Unsupported { .. })
    ));
}

#[test]
fn direct_vertex_transfers_preserve_raw_lanes_and_predication() {
    let load = 0xefd8_7f80_0007_ff00u64 | (0x80 << 20) | 2;
    let store = 0xeff0_7f80_0007_ff00u64 | (0x70 << 20) | 2 | (1 << 47);
    let s = execute(&[load, mov32i(3, 0xdeadbeef, 7), store, EXIT]).unwrap();
    assert_eq!(s.vertex_outputs[&0x70], 0.25f32.to_bits());
    assert_eq!(s.vertex_outputs[&0x74], 0xdeadbeef);
    assert!(execute(&[store & !PT_GUARD, EXIT])
        .unwrap()
        .vertex_outputs
        .is_empty());
    assert!(matches!(
        execute(&[load | (1 << 47), EXIT]),
        Err(ExecError::Attribute { attr: 0x84, .. })
    ));
    for bad in [
        store | 0xff,
        load | (1 << 20),
        store | (0x3ff << 20),
        load & !(1 << 8),
    ] {
        assert!(emulator_shader::maxwell::decode_word(bad).is_none());
    }
}

#[test]
fn scaled_add_wraps_and_preserves_source_signs() {
    let op = 0x5c18_0000_0007_0000u64 | (1 << 20) | (3 << 39);
    for (flags, expected) in [
        (0, 29),
        (1 << 48, 19),
        (1 << 49, (-19i32) as u32),
        (3 << 48, (-29i32) as u32),
    ] {
        let s = execute(&[mov32i(0, 0x80000003, 7), mov32i(1, 5, 7), op | flags, EXIT]).unwrap();
        assert_eq!(s.registers[0], expected);
    }
    let imm = 0x3918_0000_0007_0000u64 | (0x7ffff << 20) | (31 << 39);
    let cb = 0x4c18_0000_0007_0000u64 | (1 << 34) | (1 << 20) | 1;
    let s = execute(&[mov32i(0, 1, 7), imm, cb, EXIT]).unwrap();
    assert_eq!(s.registers[0], 0x7fffffff);
    assert_eq!(s.registers[1], 0xbeffffff);
    assert!(emulator_shader::maxwell::decode_word(op | (1 << 47)).is_none());
}

#[test]
fn query_packs_selected_dimensions_and_rejects_missing_binding() {
    let query = 0xdf48_0000_0047_ff00u64 | (8 << 36);
    for (mask, expected) in [(1u64, [13, 0]), (2, [7, 0]), (3, [13, 7])] {
        let state = execute(&[query | (mask << 31), 0xf0f0_0000_2007_0000, EXIT]).unwrap();
        assert_eq!(state.registers[..2], expected);
    }
    assert!(matches!(
        execute(&[query | (1 << 31) | (1 << 36), EXIT]),
        Err(ExecError::Texture { .. })
    ));
}

#[test]
fn query_reads_lod_before_overwriting_its_register() {
    let query = 0xdf48_0000_0047_0000u64 | (8 << 36) | (3 << 31);
    let state = execute(&[mov32i(0, 1, 7), query, EXIT]).unwrap();
    assert_eq!(state.registers[..2], [6, 3]);
    assert!(matches!(
        execute(&[mov32i(0, 2, 7), query, EXIT]),
        Err(ExecError::Texture { .. })
    ));
}

#[test]
fn dynamic_constant_access_and_guarded_failure_are_strict() {
    let load = |size: u64, off: i16| {
        ((0xef90 + size) << 48) | (1 << 36) | ((off as u16 as u64) << 20) | PT_GUARD | (2 << 8)
    };
    for (size, off, expected) in [(4, -4, 0.5f32.to_bits()), (0, -1, 63), (2, -2, 0x3f00)] {
        let s = execute(&[mov32i(2, 8, 7), load(size, off), EXIT]).unwrap();
        assert_eq!(s.registers[0], expected);
    }
    for (size, off) in [(4, 1), (2, 3), (0, -1), (5, 0)] {
        assert!(matches!(
            execute(&[load(size, off), EXIT]),
            Err(ExecError::Constant { .. })
        ));
    }
    let mut listing = list(&code(&[mov32i(0, 1, 0), EXIT]));
    listing.instructions[0].1.instr = Instr::GuardedFault;
    let cfg = build(&listing).unwrap();
    let mut s = State::default();
    assert!(run(&listing, &cfg, &Env, s.clone(), 4).is_ok());
    s.predicates[0] = true;
    assert!(matches!(
        run(&listing, &cfg, &Env, s, 4),
        Err(ExecError::Unsupported {
            instr: Instr::GuardedFault,
            ..
        })
    ));
}

#[test]
fn discard_ends_only_the_predicated_invocation() {
    let kill = 0xe330_0000_0000_000f;
    let mov = mov32i(0, 42, 7);
    assert_eq!(execute(&[kill, mov, EXIT]).unwrap().registers[0], 42);
    for guard in [7, 8] {
        assert_eq!(
            execute(&[kill | (guard << 16), mov, EXIT]),
            Err(ExecError::Discarded)
        );
    }
    assert!(matches!(
        execute(&[(kill ^ 1) | PT_GUARD, EXIT]),
        Err(ExecError::Unsupported { .. })
    ));
}

#[test]
fn typed_array_store_is_predicated_and_rejects_unhandled_forms() {
    #[derive(Default)]
    struct Capture(std::cell::Cell<usize>);
    impl Environment for Capture {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn store_array_2d(&self, h: u32, c: [u32; 3], v: [u32; 4]) -> bool {
            assert_eq!((h, c, v), (18, [14, 15, 16], [10, 11, 12, 13]));
            self.0.set(self.0.get() + 1);
            true
        }
    }
    let op = 0xeb20_0000_0000_0000u64 | 8 << 39 | 4 << 33 | 15 << 20 | PT_GUARD | 4 << 8;
    let capture = Capture::default();
    let issue = |word| {
        let l = list(&code(&[word, EXIT]));
        let g = build(&l).unwrap();
        let mut s = State::default();
        s.registers = std::array::from_fn(|i| 10 + i as u32);
        run(&l, &g, &capture, s, 100)
    };
    issue(op).unwrap();
    issue(op ^ PT_GUARD).unwrap();
    for word in [
        op | 1 << 49,
        op | 1 << 51,
        op | 1 << 52,
        op ^ 1 << 20,
        op | 252,
        op | 253 << 8,
    ] {
        assert!(issue(word).is_err());
    }
    assert!(execute(&[op, EXIT]).is_err());
    assert_eq!(capture.0.get(), 1);
}

#[test]
fn half_pair_add_and_compare_lanes() {
    let add = 0x7a00_0000_0000_0000u64 | PT_GUARD | (0xf0 << 20) | (0x100 << 30) | 1;
    let cmp = 0x7e00_0000_0000_0000u64
        | PT_GUARD
        | (4 << 49)
        | (7 << 39)
        | (0xf0 << 20)
        | (0xf0 << 30)
        | (1 << 8)
        | 1;
    let s = execute(&[add, cmp, EXIT]).unwrap();
    assert_eq!(s.registers[1], 0x40003c00);
    assert_eq!(&s.predicates[..2], &[false, true]);
    let reg = 0x5d10_0000_0000_0000u64 | PT_GUARD | 1 << 8 | 1 << 20 | 2;
    let s = execute(&[add, reg, cmp | (1 << 53), EXIT]).unwrap();
    assert_eq!(s.registers[2], 0x44004000);
    assert_eq!(&s.predicates[..2], &[false, true]);
    let s = execute(&[add, reg | 2 << 47 | 3 << 28, EXIT]).unwrap();
    assert_eq!(s.registers[2], 0x42004200);
    let s = execute(&[add, reg | 2 << 49, EXIT]).unwrap();
    assert_eq!(s.registers[2], 0x4000);
}

#[test]
fn tlds_array_separates_layer_xy_and_keeps_integer_payloads() {
    struct Array;
    impl Environment for Array {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn texel_array_2d(&self, h: u16, layer: u32, xy: [i32; 2]) -> Option<[f32; 4]> {
            assert_eq!((h, layer, xy), (9, 2, [18, 5]));
            Some([f32::from_bits(0xff812345), 0., 0., 0.])
        }
    }
    // Synthetic sm_52 tex.a2d.v4.u32.s32 with independent parameter
    // loads puts the layer in A and the XY pair in B, B+1. Poison A+1.
    let op = 0xdb00_0000_0000_0000u64 | 9 << 36 | 255 << 28 | 4 << 20 | PT_GUARD | 2 << 8;
    let l = list(&code(&[
        mov32i(2, 2, 7),
        mov32i(3, 999, 7),
        mov32i(4, 18, 7),
        mov32i(5, 5, 7),
        op,
        EXIT,
    ]));
    let g = build(&l).unwrap();
    let s = run(&l, &g, &Array, State::default(), 100).unwrap();
    assert_eq!(s.registers[0], 0xff812345);
    assert!(matches!(
        run(&l, &g, &Env, State::default(), 100),
        Err(ExecError::Texture { .. })
    ));
}
