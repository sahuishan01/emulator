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
    fn texture_3d(&self, handle: u16, [x, y, z]: [f32; 3], bias: Option<f32>) -> Option<[f32; 4]> {
        (handle == 8).then_some([x, y, z, bias.unwrap_or(-9.0)])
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
fn tex_3d_reads_three_coordinates_and_the_bias() {
    let volume =
        (0xc0f8008120770407u64 & !(7 << 28) & !(0xf << 31) & !(0xf << 54)) | 4 << 28 | 15 << 31;
    let run = |word| {
        let s = execute(&[
            mov32i(4, 1.0f32.to_bits(), 7),
            mov32i(5, 2.0f32.to_bits(), 7),
            mov32i(6, 3.0f32.to_bits(), 7),
            mov32i(7, 0.5f32.to_bits(), 7),
            word,
            EXIT,
        ])?;
        Ok::<_, ExecError>([7, 8, 9, 10].map(|r| f32::from_bits(s.registers[r])))
    };
    assert_eq!(run(volume | 1 << 55).unwrap(), [1., 2., 3., -9.]);
    assert_eq!(run(volume | 2 << 55).unwrap(), [1., 2., 3., 0.5]);
    // Offsets, depth compare and explicit levels are not implemented for 3D.
    for word in [
        volume | 1 << 55 | 1 << 54,
        volume | 1 << 55 | 1 << 50,
        volume | 3 << 55,
        volume,
    ] {
        assert!(matches!(run(word), Err(ExecError::Unsupported { .. })));
    }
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
        // Two lanes from register 254 on.
        store | 0xfe,
        load | (1 << 20),
        store | (0x3ff << 20),
        load & !(1 << 8),
    ] {
        assert!(emulator_shader::maxwell::decode_word(bad).is_none());
        let form = emulator_shader::maxwell::attribute_form(bad);
        assert_eq!(form.iter().flatten().count(), 1, "{form:?}");
    }
    // Every lane of the zero register is zero, and a load drops its values.
    let zero = 0xeff0_7f80_0007_ff00u64 | (0x80 << 20) | 0xff | (3 << 47);
    let s = execute(&[zero, load | 0xff, EXIT]).unwrap();
    let written: Vec<_> = (0x80..0x90)
        .step_by(4)
        .map(|a| s.vertex_outputs[&a])
        .collect();
    assert_eq!(written, [0; 4]);
    assert_eq!(s.registers[0], 0);
}

#[test]
fn three_words_add_with_a_sign_each() {
    let set = [mov32i(1, 100, 7), mov32i(2, 7, 7), mov32i(3, 30, 7)];
    let rest = 3 << 39 | PT_GUARD | 1 << 8;
    let forms = [0x5cc0 << 48 | 2 << 20 | rest, 0x38c0 << 48 | 7 << 20 | rest];
    for form in forms {
        for (signs, expected) in [(0u64, 137), (1, 77), (2, 123), (4, -63), (7, -137)] {
            let [a, b, c, d] = set
                .iter()
                .copied()
                .chain([form | signs << 49])
                .collect::<Vec<_>>()[..]
            else {
                unreachable!()
            };
            let s = execute(&[a, b, c, d, EXIT]).unwrap();
            assert_eq!(s.registers[0], expected as u32, "{form:x} {signs}");
        }
        // A carry in, condition codes.
        for bit in [48, 47] {
            assert!(emulator_shader::maxwell::decode_word(form | 1 << bit).is_none());
        }
    }
    // Halves and a shift, which only registers have.
    let set = [
        mov32i(1, 0xffff_0003, 7),
        mov32i(2, 0x0001_0005, 7),
        mov32i(3, 0x7000_0008, 7),
    ];
    let cases = [
        // (half of a, b, c, shift, signs, sum)
        ([1u64, 2, 2], 0u64, 0u64, 3 + 1 + 0x7000),
        ([2, 1, 1], 0, 4, 5 + 8 - 0xffff),
        ([0, 0, 1], 1, 0, 0x1_0000 + 8),
        ([1, 1, 0], 2, 0, 0x7008_0008),
        ([0, 0, 2], 1, 1, 0x1_0000 - 0x7000),
    ];
    for ([a, b, c], shift, signs, expected) in cases {
        let word = forms[0] | a << 35 | b << 33 | c << 31 | shift << 37 | signs << 49;
        let s = execute(&[set[0], set[1], set[2], word, EXIT]).unwrap();
        assert_eq!(s.registers[0], expected as u32, "{word:x}");
    }
    // Unknown halves and shifts, and a shift to the right of a difference.
    for bits in [3 << 31, 3 << 33, 3 << 35, 3 << 37, 1 << 37 | 2 << 49] {
        assert!(emulator_shader::maxwell::decode_word(forms[0] | bits).is_none());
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
    // Condition codes are those of the addition, and never of a negation.
    let cc = 1 << 47;
    for (a, b, zero, sign, carry, overflow) in [
        (0x8000_0003u32, 5u32, false, false, false, false),
        (0x1fff_ffff, 8, true, false, true, false),
        (0x1000_0000, 0x8000_0000, true, false, true, true),
        (0x0fff_ffff, 8, false, true, false, true),
        (0x2000_0000, 1, false, false, false, false), // shifted out, no carry
    ] {
        let s = execute(&[mov32i(0, a, 7), mov32i(1, b, 7), op | cc, EXIT]).unwrap();
        assert_eq!(s.registers[0], (a << 3).wrapping_add(b));
        let f = s.cc.unwrap();
        assert_eq!([f.zf, f.sf, f.cf, f.of], [zero, sign, carry, overflow]);
        assert_eq!(s.carry, Some(carry));
    }
    for refused in [1 << 48, 1 << 49, 3 << 48, 1 << 44, 1 << 46, 1 << 50] {
        assert!(emulator_shader::maxwell::decode_word(op | cc | refused).is_none());
    }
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
    listing.instructions[0].1.instr = Instr::TexOther { top: 0 };
    let cfg = build(&listing).unwrap();
    let mut s = State::default();
    assert!(run(&listing, &cfg, &Env, s.clone(), 4).is_ok());
    s.predicates[0] = true;
    assert!(matches!(
        run(&listing, &cfg, &Env, s, 4),
        Err(ExecError::Unsupported {
            instr: Instr::TexOther { top: 0 },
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

#[test]
fn i2i_modifiers_i2f_rounding_and_iset_match_scalar_semantics() {
    // I2I.S32.S32.ABS (0x5ce0, dst=s32, src=s32, abs=bit49)
    let i2i_abs = 0x5ce0_0000_0000_0000u64 | (1 << 49) | (1 << 20) | PT_GUARD | (0x2a << 8);
    // I2I.S32.S32.NEG.CC (neg=bit45, cc=bit47)
    let i2i_neg_cc =
        0x5ce0_0000_0000_0000u64 | (1 << 47) | (1 << 45) | (1 << 20) | PT_GUARD | (0x2a << 8) | 2;
    // I2F.F32.U32 (0x5cb8, dst=f32=2, src=u32=8, round in bits 39..41)
    let i2f_u = |dst: u64, r: u64| {
        0x5cb8_0000_0000_0000u64 | (r << 39) | (1 << 20) | PT_GUARD | (0x0a << 8) | dst
    };
    let i2f_s = |dst: u64, r: u64| {
        0x5cb8_0000_0000_0000u64 | (r << 39) | (1 << 20) | PT_GUARD | (0x2a << 8) | dst
    };
    // ISET.LT.S32 (0x5b50, cmp=1 in 49..52, signed=bit48, PT in 39..42)
    let iset_lt = 0x5b50_0000_0000_0000u64
        | (1 << 49)
        | (1 << 48)
        | (7 << 39)
        | (3 << 20)
        | PT_GUARD
        | (1 << 8)
        | 4;
    let l = list(&code(&[
        mov32i(1, (-7i32) as u32, 7),
        i2i_abs,
        i2i_neg_cc,
        mov32i(3, 5, 7),
        iset_lt,
        EXIT,
    ]));
    let g = build(&l).unwrap();
    let mut init = State::default();
    init.carry = Some(true);
    let s = run(&l, &g, &Env, init, 100).unwrap();
    assert_eq!(s.registers[0], 7);
    assert_eq!(s.registers[2], 7);
    assert_eq!(s.carry, None);
    assert_eq!(s.registers[4], u32::MAX);

    // CSETP reads CC flags written by I2I.CC and IADD.CC.
    let csetp_eq = 0x50a0_0000_0000_0000u64 | (7 << 39) | PT_GUARD | (2 << 8) | (1 << 3);
    let i2i_zero_cc = 0x5ce0_0000_0000_0000u64 | (1 << 47) | (5 << 20) | PT_GUARD | (0x2a << 8) | 6;
    let l = list(&code(&[mov32i(5, 0, 7), i2i_zero_cc, csetp_eq, EXIT]));
    let s = run(&l, &build(&l).unwrap(), &Env, State::default(), 100).unwrap();
    assert!(s.predicates[1]);
    assert!(!s.predicates[0]);
    let l = list(&code(&[mov32i(5, 3, 7), i2i_zero_cc, csetp_eq, EXIT]));
    let s = run(&l, &build(&l).unwrap(), &Env, State::default(), 100).unwrap();
    assert!(!s.predicates[1]);
    assert!(s.predicates[0]);
    let l = list(&code(&[csetp_eq, EXIT]));
    assert!(matches!(
        run(&l, &build(&l).unwrap(), &Env, State::default(), 100),
        Err(ExecError::Unsupported { .. })
    ));
    let csetp_neu = 0x50a0_0000_0000_0000u64 | (7 << 39) | PT_GUARD | (13 << 8) | (1 << 3);
    let l = list(&code(&[mov32i(5, 0, 7), i2i_zero_cc, csetp_neu, EXIT]));
    let s = run(&l, &build(&l).unwrap(), &Env, State::default(), 100).unwrap();
    assert!(!s.predicates[1]);
    assert!(s.predicates[0]);
    let l = list(&code(&[mov32i(5, 5, 7), i2i_zero_cc, csetp_neu, EXIT]));
    let s = run(&l, &build(&l).unwrap(), &Env, State::default(), 100).unwrap();
    assert!(s.predicates[1]);
    assert!(!s.predicates[0]);

    let l = list(&code(&[
        mov32i(1, u32::MAX, 7),
        i2f_u(0, 0),
        i2f_u(2, 1),
        i2f_u(3, 2),
        i2f_u(4, 3),
        EXIT,
    ]));
    let s = run(&l, &build(&l).unwrap(), &Env, State::default(), 100).unwrap();
    assert_eq!(s.registers[0], 0x4f80_0000); // RN: 2^32
    assert_eq!(s.registers[2], 0x4f7f_ffff); // RM: 4294967040.0
    assert_eq!(s.registers[3], 0x4f80_0000); // RP: 2^32
    assert_eq!(s.registers[4], 0x4f7f_ffff); // RZ: 4294967040.0

    let l = list(&code(&[
        mov32i(1, (-16_777_217i32) as u32, 7),
        i2f_s(0, 0),
        i2f_s(2, 1),
        i2f_s(3, 2),
        i2f_s(4, 3),
        EXIT,
    ]));
    let s = run(&l, &build(&l).unwrap(), &Env, State::default(), 100).unwrap();
    assert_eq!(f32::from_bits(s.registers[0]), -16_777_216.0);
    assert_eq!(f32::from_bits(s.registers[2]), -16_777_218.0);
    assert_eq!(f32::from_bits(s.registers[3]), -16_777_216.0);
    assert_eq!(f32::from_bits(s.registers[4]), -16_777_216.0);
}

/// [FMUL R2, FMUL32I R3, FFMA R4] of R0 * R1 (+ R5) with a multiply mode.
fn products(mode: u64) -> [u64; 3] {
    [
        (0x5c68u64 << 48) | mode << 44 | (1 << 20) | PT_GUARD | 2,
        (0x1eu64 << 56) | mode << 53 | (f32::INFINITY.to_bits() as u64) << 20 | PT_GUARD | 3,
        (0x5980u64 << 48) | mode << 53 | (5 << 39) | (1 << 20) | PT_GUARD | 4,
    ]
}

#[test]
fn fmz_makes_zero_times_infinity_zero() {
    let run = |mode: u64, x: f32| {
        let [a, b, c] = products(mode);
        let s = execute(&[
            mov32i(0, x.to_bits(), 7),
            mov32i(1, f32::INFINITY.to_bits(), 7),
            mov32i(5, 2.5f32.to_bits(), 7),
            a,
            b,
            c,
            EXIT,
        ])
        .expect("runs");
        [2, 3, 4].map(|r| f32::from_bits(s.registers[r]))
    };
    for x in [0.0, -0.0, 1e-40] {
        assert_eq!(run(2, x), [0.0, 0.0, 2.5]);
    }
    // IEEE rules without FMZ, and ordinary factors are unaffected by it.
    assert!(run(0, 0.0).iter().all(|v| v.is_nan()));
    assert!(run(1, 0.0).iter().all(|v| v.is_nan()));
    assert_eq!(run(2, 1.0), [f32::INFINITY; 3]);
    assert!(run(2, f32::NAN).iter().all(|v| v.is_nan()));
    // The reserved mode is not decoded as an ordinary product.
    for word in products(3) {
        assert!(!list(&code(&[word, EXIT])).undecoded_offsets.is_empty());
    }
}

#[test]
fn r2p_restores_only_the_masked_predicates() {
    let value = mov32i(1, 0b1010_0101, 7);
    let set_p1 = 0x5090_0380_0007_0000u64 | PT_GUARD | 7 << 29 | 7 << 12 | 1 << 3 | 7;
    let imm = |mask: u64| 0x38f0u64 << 48 | mask << 20 | PT_GUARD | 1 << 8;
    let s = execute(&[value, imm(0x7f), EXIT]).unwrap();
    assert_eq!(s.predicates, [true, false, true, false, false, true, false]);
    // P1 is outside the mask, so it keeps the value PSETP wrote.
    let s = execute(&[value, set_p1, imm(0x05), EXIT]).unwrap();
    assert_eq!(s.predicates, [true, true, true, false, false, false, false]);
    let register = 0x5cf0u64 << 48 | 2 << 20 | PT_GUARD | 1 << 8;
    let s = execute(&[value, mov32i(2, 0x20, 7), register, EXIT]).unwrap();
    assert_eq!(
        s.predicates,
        [false, false, false, false, false, true, false]
    );
    for byte in 0..4u64 {
        let bits = mov32i(1, 0x21 << (8 * byte), 7);
        let s = execute(&[bits, imm(0x7f) | byte << 41, EXIT]).unwrap();
        assert_eq!(
            s.predicates,
            [true, false, false, false, false, true, false]
        );
        let s = execute(&[bits, imm(0x7f) | (byte ^ 1) << 41, EXIT]).unwrap();
        assert_eq!(s.predicates, [false; 7]);
    }
    // Condition codes and unknown modifier bits are not modelled.
    for bit in [39, 40, 43, 44, 45, 46, 47] {
        let l = list(&code(&[value, imm(0x7f) | 1 << bit, EXIT]));
        assert!(build(&l).map_or(true, |g| {
            run(&l, &g, &Env, State::default(), 1000).is_err()
        }));
    }
}

#[test]
fn indirect_branches_follow_registers_and_refuse_bad_targets() {
    // The branch sits at byte 16, so a zero displacement lands on byte 24.
    let brx = |offset: i32, guard: u64| {
        0xe250_0000_0000_000fu64 | (offset as u64 & 0xff_ffff) << 20 | guard << 16 | 1 << 8
    };
    let run = |register: i32, offset: i32, guard: u64| {
        execute(&[
            mov32i(1, register as u32, 7),
            brx(offset, guard),
            mov32i(2, 1, 7), // byte 24
            EXIT,            // byte 40, after the control word at 32
            mov32i(2, 2, 7), // byte 48
            EXIT,
        ])
        .map(|s| s.registers[2])
    };
    for (register, offset, expected) in [(0, 0, 1), (24, 0, 2), (-24, 48, 2), (8, 0, 0), (16, 0, 0)]
    {
        assert_eq!(
            run(register, offset, 7),
            Ok(expected),
            "{register} {offset}"
        );
    }
    // A false guard falls through and never looks at the register.
    assert_eq!(run(4, 0, 15), Ok(1));
    for register in [4, 4096, -64, i32::MIN] {
        let refused = Err(ExecError::IndirectTarget { at: 16 });
        assert_eq!(run(register, 0, 7), refused, "{register}");
    }
    // A backward jump may loop, but stays within the step budget.
    assert_eq!(run(-8, 0, 7), Err(ExecError::StepBudget));
    // The constant and limited forms are still only recognised as unsupported.
    for bit in [0x20, 0x40] {
        let l = list(&code(&[brx(0, 7) | bit, EXIT]));
        assert!(matches!(
            l.instructions[0].1.instr,
            Instr::TexOther { top: 0xe250 }
        ));
    }
}

#[test]
fn indirect_branch_targets_must_agree_on_the_control_stack() {
    // SSY is pushed once, but the jump re-enters above it with it still held.
    let ssy = 0xe290_0000_0000_0000u64 | 16 << 20;
    let brx = 0xe250_0000_0007_000fu64 | 1 << 8;
    let words = [mov32i(1, (-16i32) as u32, 7), ssy, brx, EXIT, EXIT];
    assert_eq!(execute(&words), Err(ExecError::IndirectTarget { at: 24 }));
}

#[test]
fn texs_3d_reads_a_pair_and_then_z() {
    let go = |kind, handle, a| {
        execute(&[
            mov32i(2, 0.125f32.to_bits(), 7),
            mov32i(3, 0.25f32.to_bits(), 7),
            mov32i(6, 0.5f32.to_bits(), 7),
            texs(10, 20, a, 6, handle, 4, kind),
            EXIT,
        ])
    };
    // The environment returns the coordinates and the bias, -9 without one.
    for (kind, last) in [(10, 0.), (11, -9f32)] {
        let r = go(kind, 8, 2).unwrap().registers;
        let found = [10, 11, 20, 21].map(|i| f32::from_bits(r[i]));
        assert_eq!(found, [0.125, 0.25, 0.5, last]);
        assert!(matches!(
            go(kind, 9, 2),
            Err(ExecError::Texture { handle: 9, .. })
        ));
        assert!(matches!(
            go(kind, 8, 254),
            Err(ExecError::Unsupported { .. })
        ));
    }
}

#[test]
fn texs_array_reads_layer_then_x_then_y() {
    struct Array;
    impl Environment for Array {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn texture_array_2d(
            &self,
            h: u16,
            layer: u32,
            uv: [f32; 2],
            implicit: bool,
        ) -> Option<[f32; 4]> {
            assert_eq!((h, layer, uv), (8, 3, [0.125, 0.25]));
            Some([0., 0., 0., if implicit { 0.5 } else { 0.75 }])
        }
    }
    let go = |kind, a, env: &dyn Fn(&_, &_) -> Result<State, ExecError>| {
        let l = list(&code(&[
            mov32i(2, 3, 7),
            mov32i(3, 0.125f32.to_bits(), 7),
            mov32i(6, 0.25f32.to_bits(), 7),
            texs(10, 255, a, 6, 8, 3, kind),
            EXIT,
        ]));
        let g = build(&l).unwrap();
        env(&l, &g)
    };
    let array = |l: &_, g: &_| run(l, g, &Array, State::default(), 100);
    let plain = |l: &_, g: &_| run(l, g, &Env, State::default(), 100);
    assert_eq!(go(7, 2, &array).unwrap().registers[10], 0.5f32.to_bits());
    assert_eq!(go(8, 2, &array).unwrap().registers[10], 0.75f32.to_bits());
    // No array support, no register pair, and the shadow form all refuse.
    assert!(matches!(
        go(7, 2, &plain),
        Err(ExecError::Texture { handle: 8, .. })
    ));
    assert!(matches!(
        go(7, 254, &array),
        Err(ExecError::Unsupported { .. })
    ));
    assert!(matches!(
        go(9, 2, &array),
        Err(ExecError::Unsupported { .. })
    ));
}

#[test]
fn half_multiply_and_fused_forms() {
    // Halves: 1.0 3c00, 2.0 4000, 3.0 4200, 4.0 4400, 6.0 4600, 8.0 4800.
    let setup = [
        mov32i(1, 0x4000_3c00, 7), // (1, 2)
        mov32i(2, 0x4400_4200, 7), // (3, 4)
        mov32i(3, 0x3c00_4000, 7), // (2, 1)
        mov32i(0, 0x3c00_3c00, 7), // (1, 1)
        mov32i(4, 0x0000_7c00, 7), // (inf, 0)
    ];
    let go = |op: u64| {
        let mut words = setup.to_vec();
        words.extend([op | PT_GUARD, EXIT]);
        execute(&words).map(|s| s.registers[0])
    };
    let regs = 1 << 8 | 2 << 20;
    let mul = 0x5d08_0000_0000_0000u64 | regs;
    assert_eq!(go(mul).unwrap(), 0x4800_4200); // (3, 8)
    assert_eq!(go(mul | 1 << 31).unwrap(), 0xc800_c200); // -b
    assert_eq!(go(mul | 3 << 47 | 2 << 28).unwrap(), 0x4600_4600); // 2 * 3
    assert_eq!(go(mul | 1 << 49).unwrap(), 3f32.to_bits());
    assert_eq!(go(mul | 2 << 49).unwrap(), 0x3c00_4200);
    assert_eq!(go(mul | 3 << 49).unwrap(), 0x4800_3c00);
    assert_eq!(go(mul | 1 << 32).unwrap(), 0x3c00_3c00); // saturated
                                                         // Unlisted negate bit and reserved zero mode do not decode.
    for bad in [mul | 1 << 43, mul | 3 << 39] {
        assert!(build(&list(&code(&[bad | PT_GUARD, EXIT]))).is_err());
    }

    let fma = 0x5d00_0000_0000_0000u64 | regs | 3 << 39;
    assert_eq!(go(fma).unwrap(), 0x4880_4500); // (3 + 2, 8 + 1)
    assert_eq!(go(fma | 1 << 30).unwrap(), 0x4700_3c00); // (3 - 2, 8 - 1)
    assert_eq!(go(fma | 3 << 35).unwrap(), 0x4880_4400); // c = (1, 1)

    // Immediates: low (2.0), high (-2.0), then a constant-free FMA.
    let pair = 1 << 8 | 0x100 << 20 | 0x100 << 30 | 1 << 56;
    assert_eq!(go(0x7800 << 48 | pair).unwrap(), 0xc400_4000);
    assert_eq!(go(0x7000 << 48 | pair | 3 << 39).unwrap(), 0xc200_4400);
    let wide = 1 << 8 | 0x4200_4000 << 20; // (2, 3)
    assert_eq!(go(0x2a00 << 48 | wide).unwrap(), 0x4600_4000);
    assert_eq!(go(0x2c00 << 48 | wide).unwrap(), 0x4500_4200);
    assert_eq!(go(0x2800 << 48 | wide).unwrap(), 0x4700_4200); // + d

    // Infinity times zero is NaN, except under FMZ.
    let zero = 0x5d08_0000_0000_0000u64 | 4 << 8 | 255 << 20;
    assert_eq!(go(zero).unwrap() & 0x7fff, 0x7fff);
    assert_eq!(go(zero | 2 << 39).unwrap(), 0);
}

#[test]
fn half_forms_read_constants_as_binary32() {
    struct Half;
    impl Environment for Half {
        fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
            ((bank, offset) == (2, 8)).then_some(4f32.to_bits())
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
    }
    let c = 2u64 << 34 | 2 << 20 | 1 << 8 | 3 << 39 | PT_GUARD;
    for (op, expected) in [
        (0x7880u64, 0x4800_4400u32), // (1, 2) * 4
        (0x7080, 0x4880_4600),       // (1, 2) * 4 + (2, 1)
        (0x6080, 0x4600_4600),       // (1, 2) * (2, 1) + 4
    ] {
        let c = if op == 0x7880 { c & !(0xff << 39) } else { c };
        let l = list(&code(&[
            mov32i(1, 0x4000_3c00, 7),
            mov32i(3, 0x3c00_4000, 7),
            op << 48 | c,
            EXIT,
        ]));
        let s = run(&l, &build(&l).unwrap(), &Half, State::default(), 100).unwrap();
        assert_eq!(s.registers[0], expected, "{op:x}");
    }
}

#[test]
fn tld4_gathers_one_component_into_masked_registers() {
    struct Gather;
    impl Environment for Gather {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn gather_2d(&self, h: u16, uv: [f32; 2], component: u8) -> Option<[f32; 4]> {
            assert_eq!((h, uv, component), (8, [0.125, 0.25], 2));
            Some([1., 2., 3., 4.])
        }
    }
    let op = 0xca38u64 << 48 | 8 << 36 | 2 << 28 | 255 << 20 | PT_GUARD | 2 << 8 | 10;
    let go = |op: u64, env: &dyn Fn(&_, &_) -> Result<State, ExecError>| {
        let l = list(&code(&[
            mov32i(2, 0.125f32.to_bits(), 7),
            mov32i(3, 0.25f32.to_bits(), 7),
            op,
            EXIT,
        ]));
        let g = build(&l).unwrap();
        env(&l, &g)
    };
    let gather = |l: &_, g: &_| run(l, g, &Gather, State::default(), 100);
    let plain = |l: &_, g: &_| run(l, g, &Env, State::default(), 100);
    let regs = |mask: u64| {
        let s = go(op | mask << 31, &gather).unwrap();
        [10, 11, 12, 13].map(|r| f32::from_bits(s.registers[r]))
    };
    assert_eq!(regs(15), [1., 2., 3., 4.]);
    assert_eq!(regs(0b1010), [2., 4., 0., 0.]);
    assert!(matches!(
        go(op | 15 << 31, &plain),
        Err(ExecError::Texture { handle: 8, .. })
    ));
    // Array, NDV, depth compare, one offset and four offsets all refuse.
    for bit in [28, 35, 50, 54, 55] {
        assert!(matches!(
            go(op | 15 << 31 | 1 << bit, &gather),
            Err(ExecError::Unsupported { .. })
        ));
    }
}

#[test]
fn tld4s_gathers_into_two_register_pairs() {
    struct Gather;
    impl Environment for Gather {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn gather_2d(&self, h: u16, uv: [f32; 2], component: u8) -> Option<[f32; 4]> {
            assert_eq!((h, uv, component), (8, [0.125, 0.25], 1));
            Some([1., 2., 3., 4.])
        }
    }
    let op = |d1: u64| 0xdf10u64 << 48 | 8 << 36 | d1 << 28 | 5 << 20 | PT_GUARD | 2 << 8 | 10;
    let go = |op: u64| {
        let l = list(&code(&[
            mov32i(2, 0.125f32.to_bits(), 7),
            mov32i(5, 0.25f32.to_bits(), 7),
            op,
            EXIT,
        ]));
        run(&l, &build(&l).unwrap(), &Gather, State::default(), 100)
    };
    let regs = |s: State| [10, 11, 20, 21].map(|r| f32::from_bits(s.registers[r]));
    assert_eq!(regs(go(op(20)).unwrap()), [1., 2., 3., 4.]);
    assert_eq!(regs(go(op(255)).unwrap()), [1., 2., 0., 0.]);
    // Depth compare, offset and half results refuse.
    for bit in [50, 51, 55] {
        assert!(matches!(
            go(op(20) | 1 << bit),
            Err(ExecError::Unsupported { .. })
        ));
    }
}

#[test]
fn tex_array_reads_layer_u_v_and_optional_bias() {
    struct Array;
    impl Environment for Array {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn texture_array_2d(
            &self,
            h: u16,
            layer: u32,
            uv: [f32; 2],
            implicit: bool,
        ) -> Option<[f32; 4]> {
            assert_eq!((h, layer, uv, implicit), (8, 2, [0.25, 0.5], false));
            Some([1., 2., 3., 4.])
        }
        fn texture_array_2d_bias(
            &self,
            h: u16,
            layer: u32,
            uv: [f32; 2],
            bias: f32,
        ) -> Option<[f32; 4]> {
            assert_eq!((h, layer, uv, bias), (8, 2, [0.25, 0.5], 0.75));
            Some([5., 6., 7., 8.])
        }
    }
    let tex_array = |blod: u64, mask: u64| {
        0xc038u64 << 48
            | blod << 55
            | 8 << 36
            | mask << 31
            | 3 << 28
            | 6 << 20
            | PT_GUARD
            | 2 << 8
            | 10
    };
    let run_case = |op: u64| {
        let l = list(&code(&[
            mov32i(2, 2, 7),
            mov32i(3, 0.25f32.to_bits(), 7),
            mov32i(4, 0.5f32.to_bits(), 7),
            mov32i(6, 0.75f32.to_bits(), 7),
            op,
            EXIT,
        ]));
        run(&l, &build(&l).unwrap(), &Array, State::default(), 100)
    };
    let lz = run_case(tex_array(1, 0b1010)).unwrap();
    assert_eq!(
        [lz.registers[10], lz.registers[11]],
        [2.0f32.to_bits(), 4.0f32.to_bits()]
    );
    let lb = run_case(tex_array(2, 0b0101)).unwrap();
    assert_eq!(
        [lb.registers[10], lb.registers[11]],
        [5.0f32.to_bits(), 7.0f32.to_bits()]
    );
    // Out-of-range coordinate triple or unsupported LOD mode refuses.
    assert!(matches!(
        run_case(tex_array(3, 0b1111)),
        Err(ExecError::Unsupported { .. })
    ));
}
