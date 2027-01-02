//! Maxwell -> SPIR-V translation: every program the executor runs must
//! translate to a module `spirv-val` accepts for Vulkan 1.1.
use emulator_shader::cfg::build;
use emulator_shader::maxwell::list;
use emulator_shader::sph::Header;
use emulator_shader::translate::{translate_fragment, ImageKind, TranslateError};

const EXIT: u64 = 0xe30000000007000f;
const PT_GUARD: u64 = 7 << 16;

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
fn pixel(omap: u32, depth: bool) -> Header {
    let mut words = [0u32; 20];
    words[0] = 2 | (3 << 5);
    words[18] = omap;
    words[19] = if depth { 2 } else { 0 };
    Header { words }
}
fn translate(words: &[u64], sph: &Header) -> Result<Vec<u32>, TranslateError> {
    let l = list(&code(words));
    let g = build(&l).expect("cfg");
    translate_fragment(&l, &g, sph)
}

/// Run spirv-val when installed (the test still checks translation without it).
fn validate(module: &[u32], name: &str) {
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("emu-spv-{}-{name}-{seq}", std::process::id()));
    let bytes: Vec<u8> = module.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::write(&dir, bytes).expect("write");
    let out = std::process::Command::new("spirv-val")
        .args(["--target-env", "vulkan1.1"])
        .arg(&dir)
        .output();
    let _ = std::fs::remove_file(&dir);
    match out {
        Ok(o) => assert!(
            o.status.success(),
            "{name}: {}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        ),
        Err(e) => eprintln!("spirv-val unavailable ({e}); skipped validation of {name}"),
    }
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
fn xmad(d: u64, a: u64, b: u64, c: u64, flags: u64) -> u64 {
    (0x5b00u64 << 48) | flags | c << 39 | b << 20 | PT_GUARD | a << 8 | d
}

#[test]
fn alu_branches_attributes_and_constants_validate() {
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
    let ffma_cbuf = (0x4980u64 << 48) | (1 << 39) | (1 << 34) | (1 << 20) | PT_GUARD | (1 << 8) | 5;
    let module = translate(
        &[
            mov32i(0, 2.0f32.to_bits(), 7),
            fadd_imm,
            fsetp_gt,
            bra_p0,
            mov32i(2, 5, 7),
            mov32i(3, 7, 0), // guarded by P0
            ipa,
            ffma_cbuf,
            xmad(6, 0, 1, 2, 2 << 50),
            // Second bank: c[3][0x10] (shared block type, distinct binding).
            (0x4c98u64 << 48) | (3 << 34) | (4 << 20) | PT_GUARD | 8,
            EXIT,
        ],
        &pixel(0xf, false),
    )
    .expect("translates");
    validate(&module, "alu");
}

#[test]
fn textures_mrt_and_depth_validate() {
    let za_tex = 0xc0f8008120770407u64; // TEX.LZ.AOFFI R7, R4, R7, handle 8
    let module = translate(
        &[
            mov32i(4, 1.0f32.to_bits(), 7),
            mov32i(5, 3.0f32.to_bits(), 7),
            texs(10, 20, 4, 5, 8, 4, 2),
            za_tex,
            EXIT,
        ],
        // rt0.xyzw, rt1.x, depth.
        &pixel(0x1f, true),
    )
    .expect("translates");
    validate(&module, "tex");
}

#[test]
fn rejections_match_the_executor() {
    // XMAD.CSFU with carry input, non-pixel header, sample-mask output.
    let csfu = (0x5b00u64 << 48) | (3 << 50) | (1 << 38) | PT_GUARD;
    assert!(matches!(
        translate(&[csfu, EXIT], &pixel(0xf, false)),
        Err(TranslateError::Unsupported { .. })
    ));
    let mut vertex = pixel(0xf, false);
    vertex.words[0] = 1;
    assert_eq!(translate(&[EXIT], &vertex), Err(TranslateError::NotPixel));
    let mut mask = pixel(0xf, false);
    mask.words[19] = 1;
    assert_eq!(translate(&[EXIT], &mask), Err(TranslateError::Outputs));
}

// ---------------------------------------------------------------------------
// Differential check: the translated shader rendered on a Vulkan device must
// give the same rt0 bits as the reference executor. Runs only when
// EMU_FRAG_RUN names a built `tools/spirv-run/frag_run` (lavapipe works).
// The layer test additionally needs VK_EXT_shader_viewport_index_layer, multiViewport and geometryShader.

use emulator_shader::exec::{run, Environment, State};

const BANK: u8 = 1;
const HANDLE: u16 = 8;
const VARYING: [f32; 4] = [0.25, -1.5, 3.0, 0.0];

fn cbuf() -> Vec<u8> {
    let mut data = vec![0u8; 65536];
    for i in 0..16384u32 {
        let v = (i as f32) * 0.5 - 7.0;
        data[i as usize * 4..i as usize * 4 + 4].copy_from_slice(&v.to_bits().to_le_bytes());
    }
    data
}
fn texel(x: i32, y: i32) -> [f32; 4] {
    [x as f32, y as f32 + 10.0, 0.5, 0.25]
}

struct HostEnv(Vec<u8>);
impl Environment for HostEnv {
    fn texel_2d(&self, handle: u16, [x, y]: [i32; 2]) -> Option<[f32; 4]> {
        (handle == HANDLE && (0..4).contains(&x) && (0..4).contains(&y)).then(|| texel(x, y))
    }
    fn quad_place(&self) -> Option<[u32; 2]> {
        Some([0; 2])
    }
    // The harness draws a constant varying on a single-sample target.
    fn interpolation(&self, attr: u16, _: bool, _: bool) -> Option<u32> {
        self.attribute(attr)
    }
    fn texture_size_2d(&self, handle: u16, lod: u32) -> Option<[u32; 2]> {
        (handle == HANDLE && lod == 0).then_some([4, 4])
    }
    fn constant(&self, bank: u8, offset: u32) -> Option<u32> {
        let o = offset as usize;
        (bank == BANK && o + 4 <= self.0.len())
            .then(|| u32::from_le_bytes(self.0[o..o + 4].try_into().expect("4")))
    }
    fn attribute(&self, attr: u16) -> Option<u32> {
        // One pixel at (0.5, 0.5), w = 1, so linear attr/w = attr.
        Some(match attr {
            0x60 => 1, // second overlapping triangle
            0x64 => 2, // third framebuffer layer
            0x70 | 0x74 => 0.5f32.to_bits(),
            0x78 => 0.0f32.to_bits(),
            0x7c => 1.0f32.to_bits(),
            0x80..=0x8c => VARYING[(attr as usize - 0x80) / 4].to_bits(),
            _ => return None,
        })
    }
    fn texture_2d(&self, handle: u16, x: f32, y: f32, lod: f32, o: [i32; 2]) -> Option<[f32; 4]> {
        // Nearest, clamp to edge, 4x4.
        if handle != HANDLE || lod != 0.0 {
            return None;
        }
        let ix = ((x * 4.0).floor() as i32 + o[0]).clamp(0, 3);
        let iy = ((y * 4.0).floor() as i32 + o[1]).clamp(0, 3);
        Some(texel(ix, iy))
    }
    fn gather_2d(&self, handle: u16, [x, y]: [f32; 2], component: u8) -> Option<[f32; 4]> {
        let at = |v: f32| (v * 4.0 - 0.5).floor() as i32;
        let read = |dx: i32, dy: i32| {
            texel((at(x) + dx).clamp(0, 3), (at(y) + dy).clamp(0, 3))[usize::from(component)]
        };
        (handle == HANDLE).then(|| [read(0, 1), read(1, 1), read(1, 0), read(0, 0)])
    }
    fn texture_2d_bias(&self, h: u16, x: f32, y: f32, _bias: f32, o: [i32; 2]) -> Option<[f32; 4]> {
        // Single-level texture: any implicit level resolves to level 0.
        self.texture_2d(h, x, y, 0.0, o)
    }
}

fn differential(words: &[u64], name: &str) {
    let Ok(harness) = std::env::var("EMU_FRAG_RUN") else {
        eprintln!("EMU_FRAG_RUN unset; skipped device check of {name}");
        return;
    };
    let l = list(&code(words));
    let g = build(&l).expect("cfg");
    let sph = pixel(0xf, false);
    let module = translate_fragment(&l, &g, &sph).expect("translates");
    validate(&module, name);
    let env = HostEnv(cbuf());
    let state = run(&l, &g, &env, State::default(), 10_000).expect("exec");
    let expected: Vec<u32> = (0..4).map(|i| state.registers[i]).collect();

    compare_device(&module, &expected, name, &harness, &env);
}

/// The device's own sine may be too coarse for noise made from its digits.
#[test]
fn device_sines_are_exact_to_the_last_digits() {
    let Ok(harness) = std::env::var("EMU_FRAG_RUN") else {
        return;
    };
    let mufu = |d: u64, a: u64, op: u64| 0x5080 << 48 | op << 20 | PT_GUARD | a << 8 | d;
    use std::f32::consts::{FRAC_PI_2, PI, TAU};
    let mut arguments = vec![0f32, 1e-5, 0.5, 0.785, 0.786, 1.55, 3.1, 6.3];
    arguments.extend([2.4, 4.7, 12.9898, 78.233, 311.7, 1234.567, 4371.25, 9999.5]);
    arguments.extend([7.1, 100.3, 21.99115, 63.7, FRAC_PI_2, PI, TAU, -PI]);
    for (i, pair) in arguments.chunks(2).enumerate() {
        let sign = if i % 2 == 0 { 1. } else { -1. };
        let words = [
            mov32i(4, (sign * pair[0]).to_bits(), 7),
            mov32i(5, (sign * pair[1]).to_bits(), 7),
            mufu(0, 4, 1),
            mufu(1, 4, 0),
            mufu(2, 5, 1),
            mufu(3, 5, 0),
            EXIT,
        ];
        let l = list(&code(&words));
        let g = build(&l).expect("cfg");
        let module = translate_fragment(&l, &g, &pixel(0xf, false)).expect("translates");
        validate(&module, "sines");
        let env = HostEnv(cbuf());
        let state = run(&l, &g, &env, State::default(), 100).expect("exec");
        let expected: Vec<u32> = (0..4).map(|i| state.registers[i]).collect();
        compare_device(&module, &expected, "sines", &harness, &env);
    }
}

fn compare_device(module: &[u32], expected: &[u32], name: &str, harness: &str, env: &HostEnv) {
    let dir = std::env::temp_dir().join(format!("emu-diff-{}-{name}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    // Use guest ALD/AST for actual clip-space positions and a constant varying.
    let mut vertex = Header { words: [0; 20] };
    vertex.words[0] = 0x461;
    let load = 0xefd8_7f80_0007_ff00u64 | (0x80 << 20) | (3 << 47);
    let store = 0xeff0_7f80_0007_ff00u64 | (3 << 47);
    let mut ops = vec![load, store | (0x70 << 20)];
    for (i, c) in VARYING.iter().enumerate() {
        ops.push(mov32i(i as u64, c.to_bits(), 7));
    }
    if name == "fragment-indices" {
        vertex.words[13] = 0xf200;
        ops.extend([mov32i(4, 2, 7), 0xeff0_7f80_0007_ff04u64 | (0x64 << 20)]);
    }
    ops.extend([store | (0x80 << 20), EXIT]);
    let listing = list(&code(&ops));
    let vs =
        emulator_shader::translate::translate_vertex(&listing, &build(&listing).unwrap(), &vertex)
            .unwrap();
    validate(&vs, "guest-vertex");
    let bytes: Vec<u8> = vs.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::write(dir.join("v.spv"), bytes).expect("vert");
    let bytes: Vec<u8> = module.iter().flat_map(|w| w.to_le_bytes()).collect();
    std::fs::write(dir.join("f.spv"), bytes).expect("frag");
    let mut input = Vec::new();
    input.extend_from_slice(&u32::from(BANK).to_le_bytes());
    input.extend_from_slice(&u32::from(HANDLE).to_le_bytes());
    input.extend_from_slice(&env.0);
    for y in 0..4 {
        for x in 0..4 {
            for c in texel(x, y) {
                input.extend_from_slice(&c.to_le_bytes());
            }
        }
    }
    std::fs::write(dir.join("in.bin"), input).expect("input");
    let mut command = std::process::Command::new(&harness);
    command.env_remove("EMU_TEST_FRAGMENT_INDICES");
    if name == "fragment-indices" {
        command.env("EMU_TEST_FRAGMENT_INDICES", "1");
    }
    let out = command
        .arg(dir.join("v.spv"))
        .arg(dir.join("f.spv"))
        .arg(dir.join("in.bin"))
        .output()
        .expect("harness");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let got: Vec<u32> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .map(|w| u32::from_str_radix(w, 16).expect("hex"))
        .collect();
    if name == "sines" {
        for (a, b) in got.iter().zip(expected) {
            let [a, b] = [a, b].map(|v| f32::from_bits(*v));
            assert!((a - b).abs() <= 1.2e-7, "{a:e} {b:e}");
        }
        return;
    }
    assert_eq!(
        got,
        expected,
        "{name}: device vs exec (as f32: {:?} vs {:?})",
        got.iter().map(|b| f32::from_bits(*b)).collect::<Vec<_>>(),
        expected
            .iter()
            .map(|b| f32::from_bits(*b))
            .collect::<Vec<_>>()
    );
}

fn fadd_imm(d: u64, a: u64, imm20: u64) -> u64 {
    (0x3858u64 << 48) | (imm20 << 20) | PT_GUARD | a << 8 | d
}

/// Every test of the condition codes, by branches and by predicates.
#[test]
fn device_matches_executor_condition_codes() {
    const MIN: u32 = 1 << 31;
    let pairs = [
        (0, 0),
        (5, 5),
        (3, 9),
        (9, 3),
        (MIN, 1),
        (MIN - 1, u32::MAX),
        (MIN, MIN),
        (1, u32::MAX),
        (0, MIN),
        (u32::MAX, 0),
    ];
    let floats = [
        (1f32, -1f32),
        (1., -2.),
        (1., 2.),
        (0., -0.),
        (f32::NAN, 1.),
        (f32::INFINITY, f32::NEG_INFINITY),
        (0.5, -0.25),
        (-1., -1.),
    ];
    let mut seen = std::collections::BTreeSet::new();
    let floats = floats.map(|(x, y)| (x.to_bits(), y.to_bits()));
    for (n, (x, y)) in pairs.into_iter().chain(floats).chain(floats).enumerate() {
        // R0 to R2 hold results after a sum, a difference and a conversion of
        // integers, or after a sum, a product and both of floats, or after
        // comparisons of those.
        let mut words = vec![mov32i(4, x, 7), mov32i(5, y, 7)];
        let add = (0x5c10u64 << 48) | 1 << 47 | 5 << 20 | PT_GUARD | 4 << 8;
        let extend = 0x5ce0_0000_0000_0000u64 | (1 << 47) | (5 << 20) | PT_GUARD | (0x2a << 8);
        let float = |top: u64| top << 48 | 1 << 47 | 5 << 20 | PT_GUARD | 4 << 8 | 6;
        // The last one is a saturated product plus the second operand.
        let mut setters = [add | 6, add | 1 << 48 | 6, extend | 6];
        if n >= pairs.len() {
            setters = [float(0x5c58), float(0x5c68), float(0x5984) | 5 << 39];
        }
        // Comparisons that leave one or zero.
        if n >= pairs.len() + floats.len() {
            setters = [0x5814, 0x5812, 0x581c].map(|top| float(top) | 7 << 39);
        }
        for (out, setter) in setters.into_iter().enumerate() {
            words.extend([mov32i(7, 0, 7), setter]);
            for test in 0..16u64 {
                // Skips the next instruction, over a control word or not.
                let after = words.len() + 1;
                let at = |i: usize| (i / 3 * 32 + 8 + i % 3 * 8) as u64;
                let offset = at(after + 1) - (at(after - 1) + 8);
                words.push(0xe240_0000_0007_0000 | offset << 20 | test);
                words.push(iadd32i(7, 7, 1 << test));
            }
            for (i, test) in [2u64, 5, 9, 17, 22].into_iter().enumerate() {
                words.push(0x50a0 << 48 | 7 << 39 | PT_GUARD | test << 8 | 1 << 3 | 7);
                words.push(iadd32i(7, 7, 1 << (16 + i)) & !(7 << 16) | 1 << 16);
            }
            words.push(i2f(out as u64, 7, false));
        }
        words.extend([mov32i(3, 0, 7), EXIT]);
        let l = list(&code(&words));
        let state = run(
            &l,
            &build(&l).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            1000,
        )
        .unwrap();
        seen.extend(state.registers[..3].iter().copied());
        differential(&words, &format!("conditions-{n}"));
    }
    assert!(seen.len() > 7, "{seen:?}");
    // Without flags on every path, neither has a result.
    let eq = 0xe240_0000_0087_0002;
    let set = 0x5c10_8000_0050_0406u64;
    for (first, fails) in [
        (set | PT_GUARD, false),
        (set, true),
        (0x50b0_0000_0007_0f00, true),
    ] {
        let words = [first, eq, EXIT, EXIT];
        let l = list(&code(&words));
        let g = build(&l).unwrap();
        assert_eq!(
            run(&l, &g, &HostEnv(cbuf()), State::default(), 9).is_err(),
            fails
        );
        assert_eq!(translate(&words, &pixel(0xf, false)).is_err(), fails);
    }
}
#[test]
fn device_matches_executor_quad_difference() {
    let difference = |swizzle: u64, d: u64| 0x50f8 << 48 | swizzle << 28 | 1 << 20 | PT_GUARD | d;
    let start = [mov32i(0, 2.5f32.to_bits(), 7), mov32i(1, 7f32.to_bits(), 7)];
    let mut words = start.to_vec();
    words.extend([difference(0x99, 2), difference(0xa5, 3), EXIT]);
    differential(&words, "quad");
    // Other places of the quad take the difference the other way round.
    struct Place([u32; 2]);
    impl Environment for Place {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn quad_place(&self) -> Option<[u32; 2]> {
            Some(self.0)
        }
    }
    let l = list(&code(&words));
    let g = build(&l).unwrap();
    for place in [[0, 0], [1, 0], [0, 1], [1, 1]] {
        let state = run(&l, &g, &Place(place), State::default(), 9).unwrap();
        let expected = place.map(|p| if p == 0 { -4.5f32 } else { 4.5 }.to_bits());
        assert_eq!(state.registers[2..4], expected);
    }
    // Neither other swizzles nor modifiers.
    for word in [
        difference(0xc0, 2),
        difference(0x99, 2) | 1 << 38,
        difference(0x99, 2) | 1 << 44,
    ] {
        assert_eq!(list(&code(&[word, EXIT])).unsupported_count, 1);
    }
}
#[test]
fn device_matches_executor_alu_flow() {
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
    // FFMA R5, R1, c[1][0x40], R1
    let ffma_cbuf =
        (0x4980u64 << 48) | (1 << 39) | (0x10 << 20) | (1 << 34) | PT_GUARD | (1 << 8) | 5;
    differential(
        &[
            mov32i(0, 2.0f32.to_bits(), 7),
            fadd_imm(1, 0, 0x3f800), // R1 = 3
            fsetp_gt,                // P0 = R1 > 2.5
            bra_p0,
            mov32i(2, 5, 7), // skipped
            mov32i(3, 7, 0), // P0 guard
            ipa,             // R4 = 0.25
            ffma_cbuf,       // R5 = 3 * c + 3
            fadd_imm(0, 5, 0),
            fadd_imm(1, 4, 0),
            xmad(2, 3, 3, 3, 0), // 7*7+7
            EXIT,
        ],
        "alu",
    );
}

#[test]
fn device_matches_executor_textures() {
    let x = 1.5f32 / 4.0;
    let y = 2.5f32 / 4.0;
    let za_tex = 0xc0f8008120770407u64; // TEX.LZ.AOFFI R7, R4, R7, handle 8, mask G
    let tex_to_r3 = (za_tex & !0xff) | 3;
    differential(
        &[
            mov32i(4, x.to_bits(), 7),
            mov32i(5, y.to_bits(), 7),
            mov32i(7, 0x1f, 7),        // offset x = -1, y = 1
            texs(0, 2, 4, 5, 8, 4, 2), // RGBA -> R0, R1, R2, R3
            tex_to_r3,                 // G of texel (0, 3) -> R3
            EXIT,
        ],
        "tex",
    );
}

const PT: u64 = PT_GUARD;
fn i2f(d: u64, b: u64, signed: bool) -> u64 {
    (0x5cb8u64 << 48) | b << 20 | (0xa | u64::from(signed) << 5) << 8 | PT | d
}
fn f2i(d: u64, b: u64, signed: bool, round: u64) -> u64 {
    (0x5cb0u64 << 48) | round << 39 | b << 20 | (0xa | u64::from(signed) << 4) << 8 | PT | d
}
fn iadd32i(d: u64, a: u64, imm: u32) -> u64 {
    (0x1c00u64 << 48) | (imm as u64) << 20 | PT | a << 8 | d
}
fn fadd32i(d: u64, a: u64, imm: f32) -> u64 {
    (0x02u64 << 58) | (imm.to_bits() as u64) << 20 | PT | a << 8 | d
}
fn lop32i(d: u64, a: u64, imm: u32, op: u64) -> u64 {
    (0x01u64 << 58) | op << 53 | (imm as u64) << 20 | PT | a << 8 | d
}
fn shift(d: u64, a: u64, b: u64, top: u64, wrap: bool) -> u64 {
    (top << 48) | u64::from(wrap) << 39 | b << 20 | PT | a << 8 | d
}

#[test]
fn integer_conversion_forms_decode() {
    for w in [
        i2f(0, 1, true),
        f2i(0, 1, true, 3),
        iadd32i(0, 1, 5),
        fadd32i(0, 1, 1.5),
        lop32i(0, 1, 3, 2),
        shift(0, 1, 2, 0x5c29, false),
    ] {
        let l = list(&code(&[w, EXIT]));
        assert!(l.unsupported.is_none(), "{w:#018x}");
    }
    // Z-A's observed words decode too.
    for w in [
        0x5cb8000000172a07u64,
        0x5cb0118000070a00,
        0x1c00000000170007,
        0x088b727c5ac70305,
    ] {
        assert!(list(&code(&[w, EXIT])).unsupported.is_none(), "{w:#018x}");
    }
}

#[test]
fn device_matches_executor_conversions() {
    differential(
        &[
            mov32i(4, (-7i32) as u32, 7),
            mov32i(5, (-2.5f32).to_bits(), 7),
            mov32i(6, 3e10f32.to_bits(), 7),
            i2f(0, 4, true),     // -7.0
            f2i(1, 5, true, 0),  // round-even(-2.5) = -2
            f2i(2, 6, true, 3),  // saturates to i32::MAX
            f2i(3, 5, false, 1), // unsigned floor(-2.5) -> 0
            EXIT,
        ],
        "conv",
    );
}

#[test]
fn device_matches_executor_integer_ops() {
    differential(
        &[
            mov32i(4, 0x8000_00f0, 7),
            mov32i(5, 36, 7),
            mov32i(6, 4, 7),
            iadd32i(0, 4, 0x10),
            lop32i(1, 4, 0xff, 2),
            shift(2, 4, 6, 0x5c29, false), // SHR.S32 by 4
            shift(3, 4, 5, 0x5c29, false), // SHR.S32 by 36 -> sign fill
            EXIT,
        ],
        "int",
    );
    differential(
        &[
            mov32i(4, 0x8000_00f0, 7),
            mov32i(5, 36, 7),
            shift(0, 4, 5, 0x5c48, false), // SHL by 36 -> 0
            shift(1, 4, 5, 0x5c48, true),  // SHL.W by 36 & 31 = 4
            mov32i(2, 1.25f32.to_bits(), 7),
            fadd32i(3, 2, -0.5),
            EXIT,
        ],
        "shift",
    );
}

/// d = (c cmp 0) ? a : b
#[test]
fn device_matches_executor_integer_choice() {
    let icmp = |d: u64, c: u64, cmp: u64, signed: bool| {
        (0x5b40 << 48 | u64::from(signed) << 48 | cmp << 49)
            | (c << 39 | 7 << 20 | PT_GUARD | 6 << 8 | d)
    };
    for cmp in 0..8 {
        let mut words = vec![
            mov32i(4, 0x8000_0001, 7),
            mov32i(5, 0, 7),
            mov32i(6, 1.5f32.to_bits(), 7),
            mov32i(7, 2.5f32.to_bits(), 7),
        ];
        words.extend([
            icmp(0, 4, cmp, true),
            icmp(1, 4, cmp, false),
            icmp(2, 5, cmp, true),
            icmp(3, 6, cmp, true),
            EXIT,
        ]);
        let l = list(&code(&words));
        let env = HostEnv(cbuf());
        let state = run(&l, &build(&l).unwrap(), &env, State::default(), 100).unwrap();
        let holds = |x: i64| match cmp {
            0 => false,
            1 => x < 0,
            2 => x == 0,
            3 => x <= 0,
            4 => x > 0,
            5 => x != 0,
            6 => x >= 0,
            _ => true,
        };
        for (i, x) in [-5, 5, 0, 5].into_iter().enumerate() {
            let expected = if holds(x) { 1.5f32 } else { 2.5 };
            assert_eq!(state.registers[i], expected.to_bits(), "{cmp} {i}");
        }
        differential(&words, "icmp");
    }
}

#[test]
fn device_matches_executor_tex_bias() {
    let za_tex = 0xc0f8008120770407u64;
    // TEX.LB R0, R4, R7 (bias), mask RGBA, no AOFFI.
    let lb =
        (za_tex & !(7u64 << 55) & !(1u64 << 54) & !(0xf << 31) & !0xff) | (2 << 55) | (0xf << 31);
    differential(
        &[
            mov32i(4, (2.5f32 / 4.0).to_bits(), 7),
            mov32i(5, (0.5f32 / 4.0).to_bits(), 7),
            mov32i(7, 0.0f32.to_bits(), 7),
            lb,
            EXIT,
        ],
        "texlb",
    );
}

#[test]
fn three_words_add_as_in_the_reference() {
    for signs in [0u64, 1, 2, 4, 7] {
        let words = [
            mov32i(0, 0x1000_0000, 7),
            mov32i(1, 0x0080_0000, 7),
            mov32i(2, 0x2000_0000, 7),
            0x5cc0 << 48 | signs << 49 | 2 << 39 | 1 << 20 | PT_GUARD,
            EXIT,
        ];
        let name = format!("iadd3-{signs}");
        validate(&translate(&words, &pixel(15, false)).unwrap(), &name);
        differential(&words, &name);
    }
    // Halves of each word, and the first sum moved to either side.
    for (signs, halves, shift) in [
        (1u64, 0b10_01_00u64, 0u64),
        (4, 0b01_10_01, 2),
        (1, 0b00_00_10, 1),
    ] {
        let words = [
            mov32i(0, 0xf000_0123, 7),
            mov32i(1, 0x1f80_4567, 7),
            mov32i(2, 0x3000_89ab, 7),
            0x5cc0 << 48 | signs << 49 | shift << 37 | halves << 31 | 2 << 39 | 1 << 20 | PT_GUARD,
            EXIT,
        ];
        let name = format!("iadd3-{signs}-{halves}-{shift}");
        validate(&translate(&words, &pixel(15, false)).unwrap(), &name);
        differential(&words, &name);
    }
}

#[test]
fn scaled_add_validates_and_matches_reference() {
    let op = 0x5c18_0000_0007_0000u64 | (1 << 20) | (2 << 39);
    let words = [
        mov32i(0, 0x10000000, 7),
        mov32i(1, 0x00800000, 7),
        op | (1 << 48),
        EXIT,
    ];
    validate(&translate(&words, &pixel(15, false)).unwrap(), "iscadd");
    differential(&words, "iscadd");
}

/// The address of an array element, whose lower word leaves a carry.
#[test]
fn scaled_add_carries_into_the_upper_word() {
    for (index, base) in [
        (3u32, 0x5_0000_0100u64),
        (0x40, 0x5_ffff_ff00),
        (0x3fff_ffff, 0x1_0000_0004),
        (0, 0),
    ] {
        let low = 0x5c18u64 << 48 | 1 << 47 | 2 << 39 | 5 << 20 | PT_GUARD | 4 << 8;
        let high = 0x5c10u64 << 48 | 1 << 43 | 6 << 20 | PT_GUARD | 0xff << 8 | 1;
        let words = [
            mov32i(4, index, 7),
            mov32i(5, base as u32, 7),
            mov32i(6, (base >> 32) as u32, 7),
            low,
            high,
            EXIT,
        ];
        let l = list(&code(&words));
        let s = run(
            &l,
            &build(&l).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            9,
        )
        .unwrap();
        let sum = base + (u64::from(index) << 2);
        assert_eq!(s.registers[..2], [sum as u32, (sum >> 32) as u32]);
        validate(&translate(&words, &pixel(0xf, false)).unwrap(), "iscadd-cc");
        differential(&words, "iscadd-cc");
    }
}

#[test]
fn vertex_attributes_require_complete_position_and_correct_stage() {
    use emulator_shader::translate::translate_vertex;
    let load = 0xefd8_7f80_0007_ff00u64 | (0x80 << 20) | (3 << 47);
    let position = 0xeff0_7f80_0007_ff00u64 | (0x70 << 20) | (3 << 47);
    let varying = 0xeff0_7f80_0007_ff00u64 | (0x90 << 20) | (3 << 47);
    let mut vertex = Header { words: [0; 20] };
    vertex.words[0] = 0x461;
    let run = |words: &[u64], h: &Header| {
        let l = list(&code(words));
        translate_vertex(&l, &build(&l).unwrap(), h)
    };
    let words = [load, position, varying, EXIT];
    validate(&run(&words, &vertex).unwrap(), "vertex");
    let ids = 0xefd8_7f80_0007_ff00u64 | (0x2f8 << 20) | (1 << 47);
    validate(
        &run(&[ids, ids, position, EXIT], &vertex).unwrap(),
        "vertex-indices",
    );
    assert!(run(&[ids | (2 << 47), position, EXIT], &vertex).is_err());
    let branch = 0xe240_0000_0000_000fu64 | 8 << 20;
    validate(
        &run(&[branch, load, position, EXIT], &vertex).unwrap(),
        "vertex-join",
    );
    assert_eq!(
        run(&[branch, position, EXIT], &vertex),
        Err(TranslateError::Outputs)
    );
    assert_eq!(
        run(&[EXIT & !PT_GUARD, position, EXIT], &vertex),
        Err(TranslateError::Outputs)
    );
    assert_eq!(
        run(&words, &pixel(15, false)),
        Err(TranslateError::NotVertex)
    );
    assert!(translate(&words, &pixel(15, false)).is_err());
    for store in [varying, position & !PT_GUARD, position & !(3 << 47)] {
        assert_eq!(run(&[store, EXIT], &vertex), Err(TranslateError::Outputs));
    }
    assert!(run(&[load & !(0x80 << 20), position, EXIT], &vertex).is_err());
}

/// Location, binding and similar numbers that a module gives its variables.
fn decorations(module: &[u32], kind: u32) -> Vec<u32> {
    let mut found = Vec::new();
    let mut i = 5;
    while i < module.len() {
        let len = (module[i] >> 16) as usize;
        if module[i] & 0xffff == 71 && module[i + 2] == kind {
            found.push(module.get(i + 3).copied().unwrap_or(0));
        }
        i += len.max(1);
    }
    found.sort_unstable();
    found
}

#[test]
fn bound_vertex_programs_describe_their_inputs_and_validate() {
    use emulator_shader::translate::{translate_vertex_bound, VertexForm, VERTEX_SPECIALS_BANK};
    let load = |a: u64| 0xefd8_7f80_0007_ff00u64 | (a << 20) | (3 << 47);
    let store = |a: u64| 0xeff0_7f80_0007_ff00u64 | (a << 20) | (3 << 47);
    let ids = 0xefd8_7f80_0007_ff04u64 | (0x2f8 << 20) | (1 << 47);
    let mut vertex = Header { words: [0; 20] };
    vertex.words[0] = 0x461;
    let run = |words: &[u64], h: &Header, form: &VertexForm| {
        let l = list(&code(words));
        translate_vertex_bound(&l, &build(&l).unwrap(), h, form)
    };
    let form = VertexForm {
        // The program writes 1 and 3; 2 stays (0, 0, 0, 1) and 3 is not read.
        varyings: [1, 2].into(),
        front: Some(8),
        layer: Some(9),
        first_binding: 5,
        first_texture: 3,
        windows: false,
    };
    let words = [
        load(0x80),
        store(0x70),
        ids,
        store(0x90),
        load(0xa0),
        store(0xb0),
        // All four lanes of the zero register.
        store(0x90) | 0xff,
        EXIT,
    ];
    let (module, interface) = run(&words, &vertex, &form).unwrap();
    validate(&module, "vertex-bound");
    assert_eq!(interface.inputs, [0, 2]);
    assert_eq!(interface.vertex_id, Some(2));
    assert_eq!(interface.banks, [VERTEX_SPECIALS_BANK]);
    assert_eq!(interface.written, [1, 3].into());
    assert!(interface.loads.is_empty());
    assert_eq!(decorations(&module, 33), [5]);
    // Three inputs, then outputs 1, 2, 8 and 9.
    assert_eq!(decorations(&module, 30), [0, 1, 1, 2, 2, 8, 9]);
    // Position is the only built-in; the ids come from the renderer.
    assert_eq!(decorations(&module, 11), [0]);
    assert_eq!(decorations(&module, 14).len(), 2);

    // Clip distances, sizes of points and undeclared layers go nowhere.
    let mut clips = vertex.clone();
    clips.words[18] = 15;
    let scalar = |a: u64| 0xeff0_7f80_0007_ff00u64 | a << 20;
    let more = [
        load(0x80),
        store(0x70) | 8 << 16,
        store(0x2c0),
        scalar(0x64),
        scalar(0x6c),
        store(0x90),
        EXIT,
    ];
    let (module, interface) = run(&more, &clips, &form).unwrap();
    validate(&module, "vertex-bound-more-outputs");
    assert_eq!(interface.written, [1].into());
    let listed = list(&code(&more));
    let graph = build(&listed).unwrap();
    let found = emulator_shader::translate::vertex_exports(&listed, &graph, &clips).unwrap();
    assert_eq!((found.position, found.clip, found.missing), (15, 15, 15));
    assert!(found.undeclared && !found.is_plain());
    // A layer that counts is not for one draw to one layer.
    clips.words[13] |= 1 << 9;
    assert_eq!(run(&more, &clips, &form), Err(TranslateError::Outputs));

    // A program without ids or varyings needs neither.
    let plain = [load(0x80), store(0x70), EXIT];
    let (module, interface) = run(&plain, &vertex, &VertexForm::default()).unwrap();
    validate(&module, "vertex-bound-plain");
    assert_eq!(interface.vertex_id, None);
    assert_eq!(decorations(&module, 33), [0]);
    assert_eq!(decorations(&module, 30), [0]);

    // Every size of a load from an address that differs between vertices.
    for kind in 0..8u64 {
        let memory = (0xeed0 | kind) << 48 | 1 << 45 | 16 << 20 | 7 << 16 | 2 << 8 | 4;
        let words = [load(0x80), store(0x70), memory, store(0x90), EXIT];
        let windows = VertexForm {
            windows: true,
            ..form.clone()
        };
        let (module, interface) = run(&words, &vertex, &windows).unwrap();
        validate(&module, &format!("vertex-bound-window-{kind}"));
        assert_eq!(interface.banks, [253, VERTEX_SPECIALS_BANK, 255]);
        assert_eq!(interface.loads.len(), 1);
    }

    // Two textures behind those of the fragment program, at level zero.
    let flat = texs(0, 2, 0, 1, HANDLE.into(), 4, 1);
    let layer = texs(0, 2, 0, 3, u64::from(HANDLE) + 1, 4, 7);
    let words = [load(0x80), store(0x70), flat, layer, store(0x90), EXIT];
    let (module, interface) = run(&words, &vertex, &form).unwrap();
    validate(&module, "vertex-bound-textures");
    let views = [(HANDLE, ImageKind::Plain), (HANDLE + 1, ImageKind::Array)];
    assert_eq!(interface.textures, views);
    assert_eq!(interface.texture_masks, [15, 15]);
    assert_eq!(decorations(&module, 33), [3, 4, 5]);
    // Levels from derivatives do not exist for vertices.
    let mut at = 5;
    while at < module.len() {
        assert_ne!(module[at] & 0xffff, 87, "sampled with derivatives");
        at += (module[at] >> 16) as usize;
    }

    let gather = 0xdf00 << 48 | u64::from(HANDLE) << 36 | 2 << 28 | 1 << 20 | PT_GUARD;
    let words = [load(0x80), store(0x70), gather, store(0x90), EXIT];
    assert!(matches!(
        run(&words, &vertex, &form),
        Err(TranslateError::Unsupported { at: 24, .. })
    ));

    // Written on one path only: the other keeps the starting value.
    let branch = 0xe240_0000_0000_000fu64 | 8 << 20;
    let (module, _) = run(&[branch, load(0x80), store(0x70), EXIT], &vertex, &form).unwrap();
    validate(&module, "vertex-bound-join");

    // So does a position, on one path or on all. Whether such a program may
    // draw is up to the caller, and the strict form still refuses it.
    for words in [vec![branch, store(0x70), EXIT], vec![store(0x90), EXIT]] {
        let (module, _) = run(&words, &vertex, &form).unwrap();
        validate(&module, "vertex-bound-no-position");
        let l = list(&code(&words));
        let graph = build(&l).unwrap();
        let found = emulator_shader::translate::vertex_exports(&l, &graph, &vertex).unwrap();
        assert_eq!((found.position, found.missing), (15, 15));
        assert_eq!(
            emulator_shader::translate::validate_vertex_exports(&l, &graph, &vertex),
            Err(TranslateError::Outputs)
        );
    }

    for (words, header, form) in [
        // Two meanings for one location.
        (
            plain.to_vec(),
            &vertex,
            VertexForm {
                front: Some(1),
                ..form.clone()
            },
        ),
        (
            plain.to_vec(),
            &vertex,
            VertexForm {
                layer: Some(8),
                ..form.clone()
            },
        ),
    ] {
        assert_eq!(
            run(&words, header, &form).unwrap_err(),
            TranslateError::Outputs
        );
    }
    assert_eq!(
        run(&plain, &pixel(15, false), &form).unwrap_err(),
        TranslateError::NotVertex
    );
}

#[test]
fn query_dimensions_and_wait_for_scoreboard() {
    let query = 0xdf48_0000_0047_ff04u64 | (u64::from(HANDLE) << 36) | (3 << 31);
    let wait = 0xf0f0_0000_2007_0000u64;
    let words = [query, wait, i2f(0, 4, true), i2f(1, 5, true), EXIT];
    validate(&translate(&words, &pixel(15, false)).unwrap(), "txq");
    differential(&words, "query");
    let from_reg = (query & !(255 << 8)) | (4 << 8);
    differential(
        &[
            mov32i(4, 0, 7),
            from_reg,
            i2f(0, 4, true),
            i2f(1, 5, true),
            EXIT,
        ],
        "query-lod",
    );
    for invalid in [
        query | (4 << 31),
        query | (1 << 35),
        query | (1 << 23),
        wait | (1 << 40),
        wait | (7 << 26),
    ] {
        let l = list(&code(&[invalid, EXIT]));
        if let Ok(g) = build(&l) {
            assert!(translate_fragment(&l, &g, &pixel(15, false)).is_err());
        }
    }
}

#[test]
fn logical_register_forms_validate_and_match_device() {
    let lop = 0x5c47_0000_0057_0400u64;
    let words = [
        mov32i(4, 0x3f000000, 7),
        mov32i(5, 0x00800000, 7),
        lop,
        lop | (1 << 41) | 1,
        lop | (2 << 41) | (1 << 39) | 2,
        lop | (3 << 41) | (1 << 40) | 3,
        EXIT,
    ];
    validate(&translate(&words, &pixel(15, false)).unwrap(), "lop");
    differential(&words, "lop");
    for modifier in [1 << 43, 1 << 47, 1 << 48] {
        assert!(build(&list(&code(&[lop ^ modifier, EXIT]))).is_err());
    }
}

#[test]
fn float_rounding_and_modifiers_match_device() {
    let round = 0x5ca8_0400_0057_0a00u64;
    let words = [
        mov32i(5, (-2.5f32).to_bits(), 7),
        round,
        round | (1 << 39) | 1,
        round | (2 << 39) | 2,
        round | (3 << 39) | (1 << 49) | 3,
        EXIT,
    ];
    let l = list(&code(&words));
    let state = run(
        &l,
        &build(&l).unwrap(),
        &HostEnv(cbuf()),
        State::default(),
        64,
    )
    .unwrap();
    assert_eq!(
        state.registers[..4],
        [-2f32, -3., -2., 2.].map(f32::to_bits)
    );
    differential(&words, "float-round");
    let pass = round & !(1 << 42);
    let words = [
        mov32i(5, 0x80000001, 7),
        pass | (1 << 44),
        mov32i(5, (-3f32).to_bits(), 7),
        pass | (1 << 45) | (1 << 50) | 1,
        EXIT,
    ];
    differential(&words, "float-ftz");
    for bad in [pass | (1 << 47), pass | (1 << 39), pass ^ (1 << 10)] {
        assert!(build(&list(&code(&[bad, EXIT]))).is_err());
    }
}

#[test]
fn flat_and_centroid_inputs_require_consistent_interpolation() {
    let ipa = 0xe000_0000_0007_ff00u64 | (0xff << 39) | (7 << 47) | (0x80 << 28) | (0xff << 20);
    let flat = ipa | (2 << 54);
    let centroid = ipa | (1 << 52);
    for (word, name) in [(flat, "flat"), (centroid, "centroid")] {
        let words = [word, EXIT];
        validate(&translate(&words, &pixel(15, false)).unwrap(), name);
        differential(&words, name);
    }
    for words in [
        [flat, ipa, EXIT],
        [centroid, flat, EXIT],
        [ipa | (2 << 52), ipa, EXIT],
    ] {
        assert!(translate(&words, &pixel(15, false)).is_err());
    }
}

#[test]
fn flat_fragment_system_indices_validate_and_reuse_declarations() {
    let flat = 0xe080_0000_0007_ff00u64 | (0xff << 39) | (7 << 47) | (0xff << 20);
    let read = |a: u64| flat | (a << 28);
    let words = [
        read(0x60),
        read(0x64) | 1,
        read(0x64) | 2,
        read(0x60) | 3,
        EXIT,
    ];
    validate(
        &translate(&words, &pixel(15, false)).unwrap(),
        "fragment-indices",
    );
    differential(&words, "fragment-indices");
    for bad in [
        read(0x60) & !(2 << 54),
        read(0x64) | (1 << 52),
        read(0x68),
        read(0x6c),
    ] {
        assert!(translate(&[bad, EXIT], &pixel(15, false)).is_err());
    }
}

#[test]
fn layer_export_must_be_declared_and_written_on_every_path() {
    let pos = 0xeff0_7f80_0007_ff00u64 | (0x70 << 20) | (3 << 47);
    let layer = 0xeff0_7f80_0007_ff04u64 | (0x64 << 20);
    let check = |declared, words: &[u64]| {
        let mut h = Header { words: [0; 20] };
        h.words[0] = 0x461;
        h.words[13] = if declared { 0xf200 } else { 0xf000 };
        let l = list(&code(words));
        emulator_shader::translate::translate_vertex(&l, &build(&l).unwrap(), &h)
    };
    validate(&check(true, &[layer, pos, EXIT]).unwrap(), "layer");
    for (declared, words) in [
        (true, [pos, layer & !PT_GUARD, EXIT]),
        (false, [pos, layer, EXIT]),
        (true, [layer, layer, EXIT]),
        (true, [pos, pos, EXIT]),
    ] {
        assert_eq!(check(declared, &words), Err(TranslateError::Outputs));
    }
}

#[test]
fn overwritten_reciprocal_w_does_not_require_a_fragment_coordinate() {
    let read = 0xe000_0000_0007_ff00u64 | (0xff << 39) | (7 << 47) | (0xff << 20) | (0x7c << 28);
    let h = pixel(1, false);
    let overwrite = mov32i(0, 0.5f32.to_bits(), 7);
    let reduced = translate(&[read, overwrite, EXIT], &h).unwrap();
    assert_eq!(reduced, translate(&[overwrite, EXIT], &h).unwrap());
    validate(&reduced, "dead-fragcoord");
    let live = translate(&[read, EXIT], &h).unwrap();
    validate(&live, "live-fragcoord");
    assert_ne!(live, translate(&[EXIT], &h).unwrap());
    let unknown = (read & !(0x3ff << 28)) | (0x68 << 28);
    assert!(translate(&[unknown, overwrite, EXIT], &h).is_err());
}

#[test]
fn direct_bank_move_never_substitutes_zero_for_missing_data() {
    use emulator_shader::{decode, emit, Error, Stage};
    let mov = 0x4c98_0780_0007_0000u64 | (31 << 34) | (0x3fff << 20);
    let program = |first| {
        decode(
            &code(&[
                first,
                mov32i(1, 0, 7),
                mov32i(2, 0, 7),
                mov32i(3, 1f32.to_bits(), 7),
                EXIT,
                0x50b0000000070f00,
            ]),
            Stage::Fragment,
        )
    };
    let shader = program(mov).unwrap();
    assert_eq!(shader.evaluate([0; 4]), Err(Error::ConstantBinding));
    assert_eq!(emit(&shader), Err(Error::ConstantBinding));
    let bits = 0.625f32.to_bits();
    let resolved = shader
        .resolve_constants(|bank, offset| {
            assert_eq!((bank, offset), (31, 65532));
            Ok::<_, ()>(bits)
        })
        .unwrap();
    assert_eq!(resolved.evaluate([0; 4]).unwrap()[0], bits);
    let module = emit(&resolved).unwrap();
    assert_eq!(module, emit(&program(mov32i(0, bits, 7)).unwrap()).unwrap());
    validate(&module, "resolved-direct-move");
    for bad in [
        mov ^ (1 << 39),
        mov ^ (1 << 16),
        0xef90000000070000,
        0x50b8000000070000,
    ] {
        assert!(matches!(program(bad), Err(Error::Unsupported { .. })));
    }
}

#[test]
fn direct_constant_arithmetic_matches_register_operands() {
    use emulator_shader::{decode, emit, Stage};
    for (opcode, expected) in [(0x58u64, 5f32), (0x68, 6.)] {
        let result = |operand| {
            let words = [
                mov32i(0, 2f32.to_bits(), 7),
                mov32i(1, 3f32.to_bits(), 7),
                operand | (opcode << 48) | PT_GUARD,
                mov32i(2, 0, 7),
                mov32i(3, 1f32.to_bits(), 7),
                EXIT,
            ];
            let program = decode(&code(&words), Stage::Fragment)
                .unwrap()
                .resolve_constants(|bank, offset| {
                    assert_eq!((bank, offset), (2, 16));
                    Ok::<_, ()>(3f32.to_bits())
                })
                .unwrap();
            assert_eq!(program.evaluate([0; 4]).unwrap()[0], expected.to_bits());
            validate(&emit(&program).unwrap(), "direct-bank-alu");
        };
        result((0x5c << 56) | (1 << 20));
        result((0x4c << 56) | (2 << 34) | (4 << 20));
    }
}

#[test]
fn layered_xy_exports_are_valid_without_manufacturing_depth_or_w() {
    use emulator_shader::translate::{translate_vertex, validate_vertex_exports};
    let xy = 0xeff0_7f80_0007_ff00u64 | (0x70 << 20) | (1 << 47);
    let layer = 0xeff0_7f80_0007_ff04u64 | (0x64 << 20);
    let mut h = Header { words: [0; 20] };
    h.words[0] = 0x461;
    h.words[13] = 0x3200;
    let l = list(&code(&[xy, layer, EXIT]));
    let g = build(&l).unwrap();
    assert_eq!(validate_vertex_exports(&l, &g, &h), Ok(3));
    assert_eq!(translate_vertex(&l, &g, &h), Err(TranslateError::Outputs));
    for bad in [xy & !PT_GUARD, xy & !(1 << 47), xy | (2 << 47)] {
        let l = list(&code(&[bad, layer, EXIT]));
        assert_eq!(
            validate_vertex_exports(&l, &build(&l).unwrap(), &h),
            Err(TranslateError::Outputs)
        );
    }
    h.words[18] = 1;
    assert_eq!(
        validate_vertex_exports(&l, &g, &h),
        Err(TranslateError::Outputs)
    );
}

#[test]
fn scalar_fragment_coordinates_use_builtin_even_without_varyings() {
    use emulator_shader::{decode, emit, Stage};
    for mixed in [false, true] {
        let ipa = |attr: u64, r: u64| 0xe003ff800ff7ff00u64 | attr << 28 | r;
        let words = [
            0,
            ipa(if mixed { 0x80 } else { 0x70 }, 0),
            ipa(0x74, 1),
            ipa(0x78, 2),
            0,
            ipa(0x7c, 3),
            EXIT,
            0x50b0000000070f00u64,
        ];
        let bytes: Vec<_> = words.into_iter().flat_map(u64::to_le_bytes).collect();
        let p = decode(&bytes, Stage::Fragment).unwrap();
        assert!(p.evaluate([0; 4]).is_err());
        let out = p.invoke([[9; 4], [1, 2, 3, 4]], None).unwrap();
        assert_eq!(out.output, [if mixed { 9 } else { 1 }, 2, 3, 4]);
        let module = emit(&p).unwrap();
        validate(&module, "coord");
        if let Ok(harness) = std::env::var("EMU_FRAG_RUN") {
            let x = if mixed { VARYING[0] } else { 0.5 };
            compare_device(
                &module,
                &[x, 0.5, 0., 1.].map(f32::to_bits),
                "bounded-coord",
                &harness,
                &HostEnv(cbuf()),
            );
        }
    }
}

#[test]
fn logical_result_predicate_zero_and_nonzero() {
    let and_z = 0x5c40_2000_0057_04ff;
    let or_nz = and_z | (1 << 41) | (1 << 44) | (1 << 48);
    let words = [
        mov32i(4, 1, 7),
        mov32i(5, 2, 7),
        and_z,
        or_nz,
        mov32i(0, 1f32.to_bits(), 0),
        mov32i(1, 2f32.to_bits(), 1),
        and_z | (1 << 41),
        or_nz ^ (1 << 41),
        mov32i(2, 3f32.to_bits(), 0),
        mov32i(3, 4f32.to_bits(), 1),
        EXIT,
    ];
    let l = list(&code(&words));
    let state = run(
        &l,
        &build(&l).unwrap(),
        &HostEnv(cbuf()),
        State::default(),
        64,
    )
    .unwrap();
    assert_eq!(state.registers[..4], [1f32, 2., 0., 0.].map(f32::to_bits));
    differential(&words, "lop-predicate");
    for modifier in [1 << 43, 1 << 46, 1 << 47] {
        assert!(build(&list(&code(&[and_z | modifier, EXIT]))).is_err());
    }
}

#[test]
fn fragment_budget_is_shared_and_charges_guarded_instructions() {
    let l = list(&code(&[mov32i(0, 1, 0), EXIT]));
    let g = build(&l).unwrap();
    let mut budget = 3;
    let invoke = |n: &mut usize| {
        emulator_shader::exec::run_metered(&l, &g, &HostEnv(cbuf()), State::default(), 64, n)
    };
    assert_eq!(invoke(&mut budget).unwrap().registers[0], 0);
    assert_eq!(budget, 1);
    assert!(matches!(
        invoke(&mut budget),
        Err(emulator_shader::exec::ExecError::StepBudget)
    ));
    assert_eq!(budget, 0);
}

#[test]
fn csfu_accounts_for_both_signed_factors_unless_either_is_zero() {
    let flags = (3 << 50) | (3 << 48);
    let words = [
        mov32i(4, 0xffff, 7),
        mov32i(5, 2, 7),
        mov32i(6, 0x3f800000, 7),
        xmad(0, 4, 5, 6, flags),
        xmad(1, 4, 4, 6, flags),
        xmad(2, 4, 255, 6, flags),
        xmad(3, 5, 4, 6, flags & !(1 << 49)),
        EXIT,
    ];
    let l = list(&code(&words));
    let state = run(
        &l,
        &build(&l).unwrap(),
        &HostEnv(cbuf()),
        State::default(),
        64,
    )
    .unwrap();
    assert_eq!(
        state.registers[..4],
        [0x3f7efffe, 0x3f7e0001, 0x3f800000, 0x3f81fffe]
    );
    differential(&words, "csfu");
}

#[test]
fn scalar_2d_texel_and_implicit_sampling_match_vulkan() {
    let tlds = texs(0, 2, 4, 5, 8, 4, 2) | (2 << 56);
    let words = [mov32i(4, 3, 7), mov32i(5, 1, 7), tlds, EXIT];
    let l = list(&code(&words));
    let g = build(&l).unwrap();
    let state = run(&l, &g, &HostEnv(cbuf()), State::default(), 32).unwrap();
    assert_eq!(state.registers[..4], texel(3, 1).map(f32::to_bits));
    differential(&words, "scalar-fetch");
    let bad = list(&code(&[mov32i(4, 4, 7), tlds, EXIT]));
    assert!(matches!(
        run(
            &bad,
            &build(&bad).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            32
        ),
        Err(emulator_shader::exec::ExecError::Texture { .. })
    ));
    differential(
        &[
            mov32i(4, 0.625f32.to_bits(), 7),
            mov32i(5, 0.375f32.to_bits(), 7),
            texs(0, 2, 4, 5, 8, 4, 1),
            EXIT,
        ],
        "scalar-implicit",
    );
}

#[test]
fn explicit_lod_scalar_instructions_use_xy_pair_and_separate_level() {
    for (kind, op, x, y, name) in [
        (5, 2, 3, 1, "load-lod"),
        (3, 0, 0.875f32.to_bits(), 0.375f32.to_bits(), "sample-lod"),
    ] {
        let word = texs(0, 2, 4, 8, 8, 4, kind) | (op << 56);
        let words = [
            mov32i(4, x, 7),
            mov32i(5, y, 7),
            mov32i(8, 0, 7),
            word,
            EXIT,
        ];
        let l = list(&code(&words));
        let state = run(
            &l,
            &build(&l).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            64,
        )
        .unwrap();
        assert_eq!(state.registers[..4], texel(3, 1).map(f32::to_bits));
        differential(&words, name);
    }
}

#[test]
fn narrow_integer_sources_select_bytes_and_halfwords_before_conversion() {
    let op = |base: u64, d: u64, format: u64, lane: u64| {
        (base << 48) | (lane << 41) | (4 << 20) | PT | (format << 8) | d
    };
    let words = [
        mov32i(4, 0x80ff_017f, 7),
        op(0x5ce0, 0, 0x32, 3),
        op(0x5ce0, 1, 6, 2),
        op(0x5cb8, 2, 0x22, 2),
        op(0x5cb8, 3, 6, 0),
        EXIT,
    ];
    let l = list(&code(&words));
    let g = build(&l).unwrap();
    let state = run(&l, &g, &HostEnv(cbuf()), State::default(), 100).unwrap();
    assert_eq!(
        &state.registers[..4],
        &[
            (-128i32) as u32,
            0x80ff,
            (-1f32).to_bits(),
            383f32.to_bits()
        ]
    );
    differential(&words, "narrow-conversions");
    for w in [
        op(0x5ce0, 0, 6, 1),
        op(0x5cb8, 0, 10, 2),
        op(0x5ce0, 0, 14, 0),
        op(0x5ce0, 0, 2, 0) | (1 << 47),
    ] {
        assert!(list(&code(&[w, EXIT])).unsupported.is_some());
    }
}

#[test]
fn integer_comparisons_select_signed_and_unsigned_extrema() {
    let set = |cmp: u64, signed: bool| {
        ((0x5b60u64 | (cmp << 1) | signed as u64) << 48) | (7 << 39) | (5 << 20) | PT | (4 << 8) | 1
    };
    let minmax = |d: u64, signed: bool, p: u64| {
        ((0x5c20u64 | signed as u64) << 48) | (p << 39) | (5 << 20) | PT | (4 << 8) | d
    };
    for signed in [false, true] {
        for cmp in 0..8 {
            let words = [
                mov32i(4, u32::MAX, 7),
                mov32i(5, 1, 7),
                set(cmp, signed),
                minmax(0, true, 0),
                minmax(1, true, 1),
                minmax(2, false, 0),
                minmax(3, false, 1),
                EXIT,
            ];
            let l = list(&code(&words));
            let g = build(&l).unwrap();
            let state = run(&l, &g, &HostEnv(cbuf()), State::default(), 100).unwrap();
            let yes = if signed {
                matches!(cmp, 1 | 3 | 5 | 7)
            } else {
                matches!(cmp, 4 | 5 | 6 | 7)
            };
            let (x, y) = if yes { (u32::MAX, 1) } else { (1, u32::MAX) };
            assert_eq!(&state.registers[..4], &[x, y, y, x]);
            if cmp == 1 || cmp == 6 {
                differential(&words, &format!("icmp-{signed}-{cmp}"));
            }
        }
    }
    for bad in [set(2, false) | (1 << 43), minmax(1, true, 7) | (1 << 47)] {
        assert!(list(&code(&[bad, EXIT])).unsupported.is_some());
    }
}

#[test]
fn packed_extract_handles_signed_and_outside_fields() {
    let extract = |d: u64, ctrl: u64, sign: bool, reverse: bool| {
        ((0x3800u64 | sign as u64) << 48)
            | ((reverse as u64) << 40)
            | (ctrl << 20)
            | PT
            | (4 << 8)
            | d
    };
    for (controls, expect) in [
        (
            [0x0808, 0x041c, 0x100, 0x2000],
            [0xab, 0xfffffff8, 1, 0x8000ab01],
        ),
        ([0xff20, 0xff20, 0x0020, 0xff1c], [0, u32::MAX, 0, 8]),
    ] {
        let words = [
            mov32i(4, 0x8000ab01, 7),
            extract(0, controls[0], false, false),
            extract(1, controls[1], true, false),
            extract(2, controls[2], false, true),
            extract(3, controls[3], false, false),
            EXIT,
        ];
        let l = list(&code(&words));
        let state = run(
            &l,
            &build(&l).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            100,
        )
        .unwrap();
        assert_eq!(&state.registers[..4], &expect);
        differential(&words, &format!("bfe-{}", controls[0]));
    }
}

#[test]
fn lut_orders_all_eight_input_combinations() {
    let reg = 0x5be7_0000_0000_0000 | (6 << 39) | (5 << 20) | PT | (4 << 8);
    let words = [
        mov32i(4, 0xf0, 7),
        mov32i(5, 0xcc, 7),
        mov32i(6, 0xaa, 7),
        reg | (0x96 << 28),
        reg | (0xd8 << 28) | 1,
        0x3c96_0000_0000_0000 | (6 << 39) | (0xcc << 20) | PT | (4 << 8) | 2,
        reg | (0xff << 28) | 3,
        EXIT,
    ];
    let l = list(&code(&words));
    let state = run(
        &l,
        &build(&l).unwrap(),
        &HostEnv(cbuf()),
        State::default(),
        100,
    )
    .unwrap();
    assert_eq!(&state.registers[..4], &[0x96, 0xd8, 0x96, u32::MAX]);
    differential(&words, "lop3");
    for mask in [1 << 38, 1 << 47, 1 << 48] {
        assert!(emulator_shader::maxwell::decode_word(reg ^ mask).is_none());
    }
}

#[test]
fn narrow_unsigned_conversions_clamp_or_truncate() {
    let int = 0x5ce0_0000_0000_0900 | PT | (4 << 20);
    let float = 0x5cb0_0000_0000_0900 | PT | (5 << 20);
    for (i, (x, y, expected)) in [
        (65536, 65536.0f32, [0, 65535, 65535, 65535]),
        (0xffff0001, -1.0, [1, 65535, 0, 0]),
        (65534, 4.5, [65534, 65534, 4, 5]),
        (0, 5.5, [0, 0, 6, 6]),
    ]
    .into_iter()
    .enumerate()
    {
        let words = [
            mov32i(4, x, 7),
            mov32i(5, y.to_bits(), 7),
            int,
            int | (1 << 50) | 1,
            float | 2,
            float | (2 << 39) | 3,
            EXIT,
        ];
        let l = list(&code(&words));
        let state = run(
            &l,
            &build(&l).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            100,
        )
        .unwrap();
        assert_eq!(&state.registers[..4], &expected);
        differential(&words, &format!("narrow-{i}"));
    }
    for mask in [1 << 47, 1 << 45, 1 << 49, 1 << 13] {
        assert!(emulator_shader::maxwell::decode_word(int | mask).is_none());
    }
}

#[test]
fn scalar_fetch_signed_offsets_with_and_without_level() {
    for kind in [4, 12] {
        let instr = texs(0, 2, 4, 8, 8, 4, kind) | (2 << 56);
        let words = [
            mov32i(4, 2, 7),
            mov32i(5, 2, 7),
            mov32i(8, if kind == 4 { 0xf1 } else { 0 }, 7),
            mov32i(9, 0xf1, 7),
            instr,
            EXIT,
        ];
        let l = list(&code(&words));
        let state = run(
            &l,
            &build(&l).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            64,
        )
        .unwrap();
        assert_eq!(state.registers[..4], texel(3, 1).map(f32::to_bits));
        differential(&words, &format!("offset-fetch-{kind}"));
    }
}

#[test]
fn add_full_immediate_negation_preserves_wrapping() {
    let add = |d: u64, a: u64, v: u32| (0x1d00u64 << 48) | ((v as u64) << 20) | PT | (a << 8) | d;
    let words = [
        mov32i(4, 0x80000000, 7),
        mov32i(5, 1, 7),
        add(0, 4, 0),
        add(1, 5, 0),
        add(2, 4, 0x80000002),
        add(3, 5, 12),
        EXIT,
    ];
    let l = list(&code(&words));
    let state = run(
        &l,
        &build(&l).unwrap(),
        &HostEnv(cbuf()),
        State::default(),
        64,
    )
    .unwrap();
    assert_eq!(state.registers[..4], [0x80000000, u32::MAX, 2, 11]);
    differential(&words, "add32-neg");
    for bit in 52..56 {
        assert!(emulator_shader::maxwell::decode_word(words[2] | (1 << bit)).is_none());
    }
}

#[test]
fn device_matches_executor_doubles_of_integers() {
    let convert = |d: u64, signed: bool| 0x5cb8_0000_0047_0f00 | u64::from(signed) << 13 | d;
    let narrow = |d: u64| 0x5ca8_0000_0047_0e00 | d;
    let mut all = vec![0, 1, 2, 3, u64::MAX, u64::MAX - 1, 1 << 63, (1 << 63) - 1];
    // Ties of the double and of the float, to both sides, and carries out of
    // the last place, at every position of the first bit.
    for top in 1..64 {
        for below in [24, 25, 53, 54] {
            let Some(last) = (top + 1u32).checked_sub(below) else {
                continue;
            };
            let (top, half) = (1u64 << top, 1u64 << last);
            let full = top | (top - 1);
            all.extend([top | half, top | half << 1 | half, full - half + 1, full]);
            all.extend([top | half | 1, (top | half << 1 | half) - 1]);
        }
    }
    let negative: Vec<u64> = all.iter().map(|n| n.wrapping_neg()).collect();
    all.extend(negative);
    all.sort_unstable();
    all.dedup();
    // All values in one program: every difference from the expected double and
    // float sets bits in one of the results.
    let lop = |d: u64, a: u64, b: u64, op: u64| {
        0x5c47_0000_0000_0000 | 7 << 16 | 7 << 48 | b << 20 | op << 41 | a << 8 | d
    };
    let program = |values: &[u64], wrong: u32| {
        let mut words: Vec<_> = (0..4).map(|d| mov32i(d, 0, 7)).collect();
        for &n in values {
            for signed in [false, true] {
                let wide = if signed { n as i64 as f64 } else { n as f64 };
                let bits = wide.to_bits();
                words.extend([
                    mov32i(4, n as u32, 7),
                    mov32i(5, (n >> 32) as u32, 7),
                    convert(4, signed),
                    narrow(6),
                ]);
                let wanted = [bits as u32, (bits >> 32) as u32, (wide as f32).to_bits()];
                for (i, wanted) in (0..).zip(wanted) {
                    words.push(lop32i(7, 4 + i, wanted ^ wrong, 2));
                    words.push(lop(i, i, 7, 1));
                }
            }
        }
        words.push(EXIT);
        words
    };
    let results = |words: &[u64]| {
        let l = list(&code(words));
        let g = build(&l).unwrap();
        let state = run(&l, &g, &HostEnv(cbuf()), State::default(), 10_000).unwrap();
        [0, 1, 2].map(|i| state.registers[i])
    };
    assert_eq!(results(&program(&all[..2], 64)), [64; 3]);
    for (part, chunk) in all.chunks(40).enumerate() {
        let words = program(chunk, 0);
        assert_eq!(results(&words), [0; 3]);
        differential(&words, &format!("doubles-{part}"));
    }
}
/// A double of unknown origin may be a NaN, which the executor refuses.
#[test]
fn only_doubles_of_integers_are_narrowed() {
    let convert = 0x5cb8_0000_0047_0f04u64;
    let narrow = 0x5ca8_0000_0047_0e00u64;
    let refused = |words: &[u64]| translate(words, &pixel(0xf, false)).is_err();
    let set = |d| mov32i(d, 1, 7);
    let other = (1..4).map(set).collect::<Vec<_>>();
    let program = |parts: &[u64]| [&other[..], &[set(4), set(5)], parts, &[EXIT]].concat();
    assert!(!refused(&program(&[convert, narrow])));
    assert!(!refused(&program(&[convert, set(6), narrow])));
    assert!(refused(&program(&[narrow])));
    assert!(refused(&program(&[convert, set(5), narrow])));
    assert!(refused(&program(&[convert, set(4), narrow])));
    let sometimes = convert & !(7 << 16);
    assert!(refused(&program(&[sometimes, narrow])));
}
#[test]
fn double_register_conversions_round_between_instructions() {
    let convert = 0x5cb8_0000_0047_0f04u64;
    let narrow = 0x5ca8_0000_0047_0e00u64;
    // Just above a binary32 midpoint. Rounding to binary64 first
    // lands on the tie, then rounds down to the even binary32.
    for (n, signed, expected) in [
        ((1u64 << 60) + (1 << 36) + 1, false, (1u64 << 60) as f32),
        (u64::MAX, false, 2f32.powi(64)),
        (u64::MAX, true, -1.0),
        (1u64 << 63, true, -2f32.powi(63)),
    ] {
        let words = [
            mov32i(4, n as u32, 7),
            mov32i(5, (n >> 32) as u32, 7),
            convert | (u64::from(signed) << 13),
            narrow,
            EXIT,
        ];
        let l = list(&code(&words));
        let g = build(&l).unwrap();
        let state = run(&l, &g, &HostEnv(cbuf()), State::default(), 100).unwrap();
        let wide = if signed { n as i64 as f64 } else { n as f64 };
        assert_eq!(state.registers[4], wide.to_bits() as u32);
        assert_eq!(state.registers[5], (wide.to_bits() >> 32) as u32);
        assert_eq!(state.registers[0], expected.to_bits());
    }
    for op in [
        convert | 1,
        convert | (1 << 20),
        convert | (1 << 39),
        narrow | (1 << 20),
        narrow | (1 << 47),
    ] {
        assert!(list(&code(&[op, EXIT])).unsupported.is_some());
    }
}

#[test]
fn extended_global_loads_preserve_pairs_and_validate_addresses() {
    struct Memory;
    impl Environment for Memory {
        fn constant(&self, _: u8, _: u32) -> Option<u32> {
            None
        }
        fn attribute(&self, _: u16) -> Option<u32> {
            None
        }
        fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
            if address != 0x1_0000_0100 || !matches!(size, 1 | 2 | 4 | 8 | 16) {
                return None;
            }
            Some([0x81, 0x82, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16])
        }
    }
    let execute = |kind: u64, base: u32, hi: u32, d: u64| {
        let load = ((0xeed0 | kind) << 48) | (1 << 45) | (0xfffff0 << 20) | PT | (4 << 8) | d;
        let l = list(&code(&[mov32i(4, base, 7), mov32i(5, hi, 7), load, EXIT]));
        run(&l, &build(&l).unwrap(), &Memory, State::default(), 20)
    };
    for (kind, expected) in [
        0x81, 0xffffff81, 0x8281, 0xffff8281, 0x04038281, 0x04038281, 0x04038281, 0x04038281,
    ]
    .into_iter()
    .enumerate()
    {
        let result = execute(kind as u64, 0x110, 1, 4).unwrap();
        assert_eq!(result.registers[4], expected);
        if kind >= 5 {
            assert_eq!(result.registers[5], 0x08070605);
        }
        if kind >= 6 {
            assert_eq!(result.registers[6..8], [0x0c0b0a09, 0x100f0e0d]);
        }
    }
    assert!(execute(4, 0x110, 0, 4).is_err());
    assert!(execute(4, 0x111, 1, 4).is_err());
    assert!(execute(6, 0x110, 1, 2).is_err());
    assert!(execute(7, 0x110, 1, 2).is_err());
    assert!(execute(7, 0x118, 1, 4).is_err());
    assert!(execute(5, 0x110, 1, 254).is_err());
    assert!(execute(4, 0, 0, 4).is_err());
}

#[test]
fn extended_add_chains_carry_and_no_borrow_per_invocation() {
    for (x, y) in [
        (0u64, 1u64),
        (0x1_fffffffe, 0x2_00000002),
        (u64::MAX, 1),
        (55, 0),
        (43, 12),
    ] {
        for subtract in [false, true] {
            let add = (0x5c10u64 << 48) | (u64::from(subtract) << 48) | PT;
            let low = add | (1 << 47) | (2 << 20);
            let high = add | (1 << 43) | (3 << 20) | (1 << 8) | 1;
            let l = list(&code(&[
                mov32i(0, x as u32, 7),
                mov32i(1, (x >> 32) as u32, 7),
                mov32i(2, y as u32, 7),
                mov32i(3, (y >> 32) as u32, 7),
                low,
                high,
                EXIT,
            ]));
            let result = run(
                &l,
                &build(&l).unwrap(),
                &HostEnv(cbuf()),
                State::default(),
                20,
            )
            .unwrap();
            let bits = u64::from(result.registers[0]) | (u64::from(result.registers[1]) << 32);
            assert_eq!(
                bits,
                if subtract {
                    x.wrapping_sub(y)
                } else {
                    x.wrapping_add(y)
                }
            );
            let no_producer = list(&code(&[low & !PT, high, EXIT]));
            assert!(run(
                &no_producer,
                &build(&no_producer).unwrap(),
                &HostEnv(cbuf()),
                State::default(),
                20
            )
            .is_err());
        }
    }
}

#[test]
fn device_matches_executor_sums_with_a_carry() {
    let values = [
        (0u64, 1u64),
        (0x1_ffff_fffe, 0x2_0000_0002),
        (u64::MAX, 1),
        (55, 0),
        (12, 43),
        (0x7fff_ffff_ffff_ffff, 1),
        (0x8000_0000_0000_0000, 0x8000_0000_0000_0000),
    ];
    let mut seen = std::collections::BTreeSet::new();
    for (n, (x, y)) in values.into_iter().enumerate() {
        for negated in 0..3u64 {
            let add = 0x5c10u64 << 48 | negated << 48 | PT_GUARD;
            let half = |v: u64, n: u32| (v >> (32 * n)) as u32;
            let mut words = vec![
                mov32i(4, half(x, 0), 7),
                mov32i(5, half(x, 1), 7),
                mov32i(6, half(y, 0), 7),
                mov32i(7, half(y, 1), 7),
                add | 1 << 47 | 6 << 20 | 4 << 8 | 8,
                // The upper word sets the condition codes again for a third.
                add | 1 << 47 | 1 << 43 | 7 << 20 | 5 << 8 | 9,
                add | 1 << 43 | 0xff << 20 | 0xff << 8 | 10,
            ];
            // Without a not a number among the results.
            words.extend((0..3).map(|i| i2f(i, 8 + i, false)));
            words.extend([mov32i(3, 0, 7), EXIT]);
            let l = list(&code(&words));
            let g = build(&l).unwrap();
            let s = run(&l, &g, &HostEnv(cbuf()), State::default(), 64).unwrap();
            let expected = match negated {
                0 => x.wrapping_add(y),
                1 => x.wrapping_sub(y),
                _ => y.wrapping_sub(x),
            };
            assert_eq!(
                [s.registers[8], s.registers[9]],
                [0, 1].map(|n| half(expected, n))
            );
            seen.insert(s.registers[10]);
            differential(&words, &format!("carry-{n}-{negated}"));
        }
    }
    assert!(seen.len() > 1, "{seen:?}");
    // The carry must be known on every path, and to be one.
    let high = 0x5c10u64 << 48 | 1 << 43 | PT_GUARD | 5 << 8;
    let low = 0x5c10u64 << 48 | 1 << 47 | 4 << 8;
    let float = 0x5c58u64 << 48 | 1 << 47 | 5 << 20 | PT_GUARD | 4 << 8 | 6;
    for (first, fails) in [
        (vec![low | PT_GUARD], false),
        (vec![low], true),
        (vec![], true),
        (vec![float], true),
        (vec![low | PT_GUARD, float], true),
    ] {
        let words: Vec<_> = first.into_iter().chain([high, EXIT]).collect();
        let l = list(&code(&words));
        let g = build(&l).unwrap();
        let reference = run(&l, &g, &HostEnv(cbuf()), State::default(), 9);
        assert_eq!(reference.is_err(), fails);
        assert_eq!(translate(&words, &pixel(0xf, false)).is_err(), fails);
    }
}

#[test]
fn fmz_products_validate() {
    let module = translate(
        &[
            mov32i(0, 0, 7),
            mov32i(1, f32::INFINITY.to_bits(), 7),
            (0x5c68u64 << 48) | 2 << 44 | (1 << 20) | PT_GUARD | 2,
            (0x1eu64 << 56) | 2 << 53 | (0x3f80_0000u64 << 20) | PT_GUARD | 3,
            (0x5980u64 << 48) | 2 << 53 | (2 << 39) | (1 << 20) | PT_GUARD | 1,
            EXIT,
        ],
        &pixel(0xf, false),
    )
    .expect("translates");
    validate(&module, "fmz");
}

/// Every BFI form and the XMAD form whose addend is a constant.
#[test]
fn bit_field_insert_and_constant_addend_forms() {
    use emulator_shader::maxwell::{Instr, Source, XmadMode};
    let bfi = |top: u64, low: u64, r39: u64| top << 48 | r39 << 39 | low << 20 | PT | (4 << 8);
    let words = [
        mov32i(4, 0xffff_ffa5, 7),
        mov32i(5, 0x0808, 7),
        mov32i(6, 0x1234_5678, 7),
        bfi(0x5bf0, 5, 6),
        bfi(0x36f0, 0x041e, 6) | 1, // crosses the end
        bfi(0x36f0, 0x0820, 6) | 2, // starts past the end
        bfi(0x36f0, 0x0004, 6) | 3, // empty
        bfi(0x36f0, 0xff00, 6) | 7, // everything
        EXIT,
    ];
    let l = list(&code(&words));
    let graph = build(&l).unwrap();
    let state = run(&l, &graph, &HostEnv(cbuf()), State::default(), 100).unwrap();
    let expect = [0x1234_a578, 0x5234_5678, 0x1234_5678, 0x1234_5678];
    assert_eq!(state.registers[..4], expect);
    assert_eq!(state.registers[7], 0xffff_ffa5);
    differential(&words, "bfi");

    let constant = 2 << 34 | 3 << 20;
    let source = Source::Cbuf {
        bank: 2,
        offset: 12,
    };
    let form = |word| list(&code(&[word, EXIT])).instructions[0].1.instr.clone();
    let field = |top: u64| top << 48 | constant | 9 << 39 | PT | 4 << 8;
    let (d, a, r9) = (0, 4, Source::Reg(9));
    assert_eq!(
        form(field(0x4bf0)),
        Instr::Bfi {
            d,
            a,
            b: source,
            c: r9
        }
    );
    assert_eq!(
        form(field(0x53f0)),
        Instr::Bfi {
            d,
            a,
            b: r9,
            c: source
        }
    );
    let flags = list(&code(&[field(0x53f0) | 1 << 47, EXIT]));
    assert_eq!(flags.undecoded_offsets.len(), 1);
    // Signed B, both high halves, addend taken from the high half.
    let word = field(0x5100) | 1 << 49 | 2 << 50 | 1 << 52 | 1 << 53;
    assert_eq!(
        form(word),
        Instr::Xmad {
            d,
            a,
            b: r9,
            c: source,
            sign_a: false,
            sign_b: true,
            high_a: true,
            high_b: true,
            psl: false,
            mrg: false,
            x: false,
            cc: false,
            mode: XmadMode::Hi,
        }
    );
}

/// Packed binary16 values that every step below represents exactly.
#[test]
fn packed_half_gather_and_indexed_constants_match_device() {
    let pack = |lo: u32, hi: u32| lo | hi << 16;
    // 1.0, 2.0 and 0.5, -3.0 as binary16 pairs.
    let (x, y) = (pack(0x3c00, 0x4000), pack(0x3800, 0xc200));
    let hadd = |d: u64, a: u64, b: u64, out: u64, sat: u64| {
        0x5d10u64 << 48 | sat << 32 | out << 49 | b << 20 | PT_GUARD | a << 8 | d
    };
    // HFMA2 d = a * b + c, all register operands.
    let hfma = |d: u64, a: u64, b: u64, c: u64, out: u64| {
        0x5d00u64 << 48 | out << 49 | c << 39 | b << 20 | PT_GUARD | a << 8 | d
    };
    differential(
        &[
            mov32i(4, x, 7),
            mov32i(5, y, 7),
            mov32i(2, 0x1234_5678, 7),
            mov32i(3, 0x1234_5678, 7),
            hadd(0, 4, 5, 0, 0),    // both lanes: 1.5, -1.0
            hadd(1, 4, 5, 1, 0),    // low lane as binary32
            hfma(2, 4, 5, 4, 2),    // low half replaced: 1*0.5+1
            hfma(3, 4, 5, 4, 3),    // high half replaced: 2*-3+2
            hfma(3, 3, 5, 0xff, 0), // chained, no addend
            EXIT,
        ],
        "half",
    );
    differential(
        &[
            mov32i(4, x, 7),
            mov32i(5, y, 7),
            hadd(0, 4, 5, 0, 1), // saturated: 1.0, 0.0
            // P1 = low > low, P2 = high > high
            0x5d20u64 << 48 | 4 << 35 | 7 << 39 | 5 << 20 | PT_GUARD | 4 << 8 | 1 << 3 | 2,
            mov32i(1, 11, 1),
            mov32i(2, 12, 2),
            mov32i(3, 13, 7),
            EXIT,
        ],
        "half-compare",
    );
    let at = |v: f32| (v / 4.0).to_bits();
    // TLD4S R0, R2 from (2.0, 2.0): texels 1 and 2 on both axes.
    let tld4s = |component: u64| {
        0xdf00u64 << 48 | component << 52 | 8 << 36 | 2 << 28 | 5 << 20 | PT_GUARD | 4 << 8
    };
    for component in 0..2 {
        differential(
            &[
                mov32i(4, at(2.0), 7),
                mov32i(5, at(2.0), 7),
                tld4s(component),
                EXIT,
            ],
            "gather-scalar",
        );
    }
    let tld4 = 0xc838u64 << 48 | 1 << 56 | 0b1101 << 31 | 2 << 28 | 8 << 36 | PT_GUARD | 4 << 8;
    differential(
        &[mov32i(4, at(2.0), 7), mov32i(5, at(1.0), 7), tld4, EXIT],
        "gather",
    );
    let load = |d: u64, a: u64, offset: u64, size: u64| {
        0xef90u64 << 48 | size << 48 | 1 << 36 | offset << 20 | PT_GUARD | a << 8 | d
    };
    differential(
        &[
            mov32i(4, 0x20, 7),
            load(0, 4, 0x10, 5), // R0, R1
            load(2, 4, 0x12, 2),
            load(3, 4, 0x13, 1),
            EXIT,
        ],
        "indexed-constant",
    );
}

#[test]
fn compact_array_and_volume_samples_choose_their_level() {
    for (kind, view, implicit) in [
        (7, ImageKind::Array, true),
        (8, ImageKind::Array, false),
        (10, ImageKind::Volume, false),
        (11, ImageKind::Volume, false),
    ] {
        let words = [
            mov32i(4, 0, 7),
            mov32i(5, 0, 7),
            mov32i(6, 0, 7),
            texs(0, 2, 4, 6, 12, 4, kind),
            EXIT,
        ];
        let l = list(&code(&words));
        let g = build(&l).expect("cfg");
        let (module, interface) =
            emulator_shader::translate::translate_fragment_bound(&l, &g, &pixel(0xf, false))
                .expect("translates");
        validate(&module, "compact-sample");
        assert_eq!(interface.textures, [(12, view)]);
        // OpImageSampleImplicitLod and OpImageSampleExplicitLod.
        let (mut at, mut found) = (5usize, Vec::<u32>::new());
        while at < module.len() {
            found.extend([87, 88].into_iter().filter(|op| *op == module[at] & 0xffff));
            at += (module[at] >> 16) as usize;
        }
        assert_eq!(found, [if implicit { 87 } else { 88 }], "{kind}");
    }
}

#[test]
fn discard_and_array_samples_validate_with_compact_bindings() {
    let kill = 0xe330_0000_0000_000fu64;
    let words = [
        mov32i(4, 1, 7),
        mov32i(5, 0, 7),
        mov32i(6, 0, 7),
        texs(0, 2, 4, 6, 77, 4, 7),
        texs(8, 10, 5, 6, 12, 4, 2),
        kill, // P0
        EXIT,
    ];
    let l = list(&code(&words));
    let g = build(&l).expect("cfg");
    let (module, interface) =
        emulator_shader::translate::translate_fragment_bound(&l, &g, &pixel(0xf, false))
            .expect("translates");
    validate(&module, "discard");
    assert_eq!(
        interface.textures,
        [(12, ImageKind::Plain), (77, ImageKind::Array)]
    );
    assert_eq!(interface.texture_masks, [0b1111, 0b1111]);
    assert_eq!(interface.targets, [0]);
    // Bound translation separates views of the same handle and records masks,
    // while unbound translation still refuses mixed kinds on one handle.
    let mixed = [
        texs(0, 2, 4, 6, 12, 4, 7),
        texs(8, 10, 5, 6, 12, 1, 2),
        EXIT,
    ];
    assert!(matches!(
        translate(&mixed, &pixel(0xf, false)),
        Err(TranslateError::TextureView { handle: 12, .. })
    ));
    let l_mixed = list(&code(&mixed));
    let g_mixed = build(&l_mixed).expect("cfg");
    let (m_mixed, i_mixed) = emulator_shader::translate::translate_fragment_bound(
        &l_mixed,
        &g_mixed,
        &pixel(0xf, false),
    )
    .expect("bound mixed views");
    validate(&m_mixed, "mixed-views");
    assert_eq!(
        i_mixed.textures,
        [(12, ImageKind::Plain), (12, ImageKind::Array)]
    );
    assert_eq!(i_mixed.texture_masks, [0b1011, 0b1111]);

    // Array TEX (type 3) with LZ and LB, TXQ matching a cube handle, and flat
    // primitive/layer inputs without Geometry capability.
    let ipa_flat = |attr: u64, d: u64| 0xe083_ff80_0ff7_ff00 | attr << 28 | d;
    let tex_op = |tex_type: u64, blod: u64, mask: u64, handle: u64, d: u64| {
        0xc038u64 << 48
            | blod << 55
            | handle << 36
            | mask << 31
            | tex_type << 28
            | 6 << 20
            | PT_GUARD
            | 4 << 8
            | d
    };
    let txq = 0xdf48u64 << 48 | 9 << 36 | 3 << 31 | 4 << 20 | PT_GUARD | 6 << 8 | 12;
    let bound_only = [
        ipa_flat(0x60, 0),
        ipa_flat(0x64, 1),
        mov32i(4, 1, 7),
        mov32i(5, 0.25f32.to_bits(), 7),
        mov32i(6, 0.5f32.to_bits(), 7),
        tex_op(3, 1, 0b0001, 7, 2),
        tex_op(3, 2, 0b0010, 7, 3),
        tex_op(6, 1, 0b0100, 9, 8),
        txq,
        EXIT,
    ];
    let l_b = list(&code(&bound_only));
    let g_b = build(&l_b).expect("cfg");
    let (m_b, i_b) =
        emulator_shader::translate::translate_fragment_bound(&l_b, &g_b, &pixel(0xf, false))
            .expect("bound array tex and indices");
    validate(&m_b, "array-tex-and-indices");
    assert!(!i_b.indices);
    assert!(i_b.primitive.is_some() && i_b.layer.is_some());
    assert_ne!(i_b.primitive, i_b.layer);
    assert_eq!(i_b.textures, [(7, ImageKind::Array), (9, ImageKind::Cube)]);
    assert_eq!(i_b.texture_masks, [0b0011, 0b0100]);
}

mod pixel_store {
    use super::*;
    use emulator_shader::pixel_store::{pixel_stores, PixelStores, StoreHandle, StoreTarget};
    use emulator_shader::translate::translate_fragment_bound;

    fn position(attr: u64, d: u64) -> u64 {
        0xe003_ff80_0ff7_ff00 | attr << 28 | d
    }
    fn integer(d: u64, b: u64, round: u64) -> u64 {
        0x5cb0 << 48 | round << 39 | b << 20 | PT_GUARD | 0xa00 | d
    }
    /// Handle in register 12, position from register 8.
    fn store(value: u64, guard: u64) -> u64 {
        0xeb20 << 48 | 12 << 39 | 4 << 33 | 15 << 20 | guard << 16 | 8 << 8 | value
    }
    const HANDLE_C2: u64 = 0x4c98 << 48 | 0xf << 39 | 2 << 34 | 4 << 20 | PT_GUARD | 12;
    const IS_EVEN: u64 = 0x5c40_2000_00d7_08ff;
    fn setup() -> Vec<u64> {
        vec![
            position(0x70, 8),
            position(0x74, 9),
            integer(8, 8, 3),
            integer(9, 9, 1),
            HANDLE_C2,
        ]
    }
    fn find(words: &[u64]) -> Result<PixelStores, &'static str> {
        let l = list(&code(words));
        pixel_stores(&l, &build(&l).expect("cfg"))
    }
    fn after_setup(words: &[u64]) -> Result<PixelStores, &'static str> {
        find(&[&setup()[..], words, &[EXIT]].concat())
    }
    fn target(layer: u32) -> StoreTarget {
        let handle = StoreHandle::Constant {
            bank: 2,
            offset: 16,
        };
        StoreTarget { handle, layer }
    }
    fn module(words: &[u64], name: &str) -> (Vec<u32>, bool) {
        let l = list(&code(words));
        let g = build(&l).unwrap();
        let stores = pixel_stores(&l, &g).unwrap();
        let (module, interface) = translate_fragment_bound(&l, &g, &pixel(0, false)).unwrap();
        assert_eq!(interface.stores, stores.targets);
        assert_eq!(interface.stores_complete, stores.complete);
        validate(&module, name);
        (module, stores.complete)
    }

    #[test]
    fn unconditional_stores_to_layers_are_complete_outputs() {
        let body = [
            mov32i(10, 0, 7),
            store(0, 7),
            mov32i(10, 1, 7),
            store(1, 7),
            mov32i(10, 0, 7),
            store(2, 7),
        ];
        let found = after_setup(&body).unwrap();
        assert_eq!(found.targets, [target(0), target(1)]);
        assert_eq!(
            found.stores.values().copied().collect::<Vec<_>>(),
            [0, 1, 0]
        );
        assert!(found.complete);
        assert!(module(&[&setup()[..], &body, &[EXIT]].concat(), "stores").1);
    }
    #[test]
    fn stores_that_some_fragments_skip_are_not_complete() {
        // A branch over the second store, whose position is from before it.
        let branch = 0xe240 << 48 | 8 << 20 | 0xf;
        let words = [
            &setup()[..],
            &[
                mov32i(10, 0, 7),
                store(0, 7),
                mov32i(10, 1, 7),
                mov32i(13, 1, 7),
            ],
            &[
                IS_EVEN,
                branch,
                store(1, 7),
                mov32i(10, 2, 7),
                store(0, 8),
                EXIT,
            ],
        ]
        .concat();
        let l = list(&code(&words));
        assert!(build(&l).unwrap().blocks.len() > 1);
        let found = find(&words).unwrap();
        assert_eq!(found.targets, [target(0), target(1), target(2)]);
        assert!(!found.complete);
        assert!(!module(&words, "some-stores").1);
        // A guard alone is enough.
        let guarded = after_setup(&[mov32i(10, 0, 7), store(0, 0)]).unwrap();
        assert!(!guarded.complete);
    }
    #[test]
    fn operands_set_under_the_guard_of_a_store_are_known_to_it() {
        // Guards: 0 is the predicate that IS_EVEN sets, 8 its opposite.
        let handle = |guard: u64| HANDLE_C2 & !PT_GUARD | guard << 16;
        let pair = [
            IS_EVEN,
            mov32i(12, 5, 7),
            handle(0),
            mov32i(10, 1, 0),
            mov32i(10, 2, 8),
            handle(8),
        ];
        let stores = |tail: &[u64]| after_setup(&[&pair[..], tail].concat());
        let found = stores(&[store(0, 0), store(1, 8)]).unwrap();
        assert_eq!(found.targets, [target(1), target(2)]);
        assert!(!found.complete);
        let words = [&setup()[..], &pair, &[store(0, 0), store(1, 8), EXIT]].concat();
        module(&words, "guarded-stores");
        // Under no guard or another one, either may be there.
        assert_eq!(stores(&[store(0, 7)]).unwrap_err(), "store-layer");
        assert_eq!(stores(&[store(0, 1)]).unwrap_err(), "store-layer");
        // The predicate is not the one that guarded the operands any more.
        assert_eq!(stores(&[IS_EVEN, store(0, 0)]).unwrap_err(), "store-layer");
        // An operand changes for some of the fragments that store.
        assert_eq!(
            stores(&[mov32i(10, 3, 1), store(0, 0)]).unwrap_err(),
            "store-layer"
        );
        // Setting what is there already changes nothing.
        let same = [mov32i(10, 0, 7), handle(1), mov32i(10, 0, 0), store(0, 7)];
        assert_eq!(after_setup(&same).unwrap().targets, [target(0)]);
    }
    #[test]
    fn a_handle_survives_what_does_not_write_it() {
        use emulator_shader::pixel_store::storage_stores;
        let max = 0xeb50 << 48 | 12 << 39 | 4 << 33 | 2 << 24 | PT_GUARD | 8 << 8;
        let branch = 0xe240 << 48 | 8 << 20 | 0xf;
        // Later blocks see the state after a maximum in the first.
        let words = [
            &setup()[..],
            &[mov32i(10, 0, 7), max, IS_EVEN, branch, max, max, EXIT],
        ]
        .concat();
        let l = list(&code(&words));
        let g = build(&l).unwrap();
        assert!(g.blocks.len() > 1);
        let found = storage_stores(&l, &g).unwrap().unwrap();
        assert_eq!(found.handles, [target(0).handle]);
        assert_eq!((found.targets.len(), found.max_mask), (3, 1));
    }
    #[test]
    fn stores_that_are_not_outputs_are_refused_by_reason() {
        let layer = mov32i(10, 0, 7);
        let refused = |words: &[u64]| after_setup(words).unwrap_err();
        // Another pixel, or one that only some fragments compute.
        assert_eq!(
            refused(&[layer, mov32i(8, 3, 7), store(0, 7)]),
            "store-coordinate"
        );
        assert_eq!(
            refused(&[layer, integer(8, 9, 3) & !PT_GUARD, store(0, 7)]),
            "store-coordinate"
        );
        // Rounding up or to even is a different pixel.
        for round in [0, 2] {
            let words = [position(0x70, 8), integer(8, 8, round), layer, store(0, 7)];
            assert_eq!(refused(&words), "store-coordinate");
        }
        assert_eq!(refused(&[store(0, 7)]), "store-layer");
        assert_eq!(
            refused(&[layer, mov32i(10, 1, 0), store(0, 7)]),
            "store-layer"
        );
        assert_eq!(
            refused(&[layer, mov32i(12, 1, 0), store(0, 7)]),
            "store-handle"
        );
        let many: Vec<u64> = (0..5)
            .flat_map(|i| [mov32i(10, i, 7), store(0, 7)])
            .collect();
        assert_eq!(after_setup(&many[..8]).unwrap().targets.len(), 4);
        assert_eq!(refused(&many), "store-targets");
        let kill = 0xe330_0000_0000_000f;
        assert_eq!(refused(&[layer, store(0, 7), kill]), "store-discard");
        // Fewer channels, and the maximum of integers.
        assert_eq!(refused(&[layer, store(0, 7) & !(8 << 20)]), "store-form");
        let max = 0xeb50 << 48 | 12 << 39 | 4 << 33 | 2 << 24 | PT_GUARD | 8 << 8;
        assert_eq!(refused(&[layer, max]), "store-form");
        assert_eq!(after_setup(&[kill]).unwrap().targets, []);
    }
}

#[test]
fn integer_set_results_match_the_executor() {
    // R0..R3 from comparisons of -7 and 5, with and without `.BF` and sign.
    let iset = |d: u64, cmp: u64, signed: u64, float: u64, bop: u64, c: u64| {
        0x5b50u64 << 48
            | cmp << 49
            | signed << 48
            | bop << 45
            | float << 44
            | c << 39
            | 5 << 20
            | PT_GUARD
            | 4 << 8
            | d
    };
    let one = 1f32.to_bits();
    for cmp in 0..8 {
        let words = [
            mov32i(4, -7i32 as u32, 7),
            mov32i(5, 5, 7),
            iset(0, cmp, 1, 1, 0, 7),
            iset(1, cmp, 0, 1, 0, 7),
            iset(2, cmp, 1, 0, 1, 15),
            iset(3, cmp, 0, 0, 2, 7),
            EXIT,
        ];
        let l = list(&code(&words));
        let g = build(&l).unwrap();
        let s = run(&l, &g, &HostEnv(cbuf()), State::default(), 64).unwrap();
        // Less, equal, greater in each bit of the comparison.
        let (signed, unsigned) = (cmp & 1 != 0, cmp & 4 != 0);
        let expected = [
            if signed { one } else { 0 },
            if unsigned { one } else { 0 },
            if signed { !0 } else { 0 },
            if unsigned { 0 } else { !0 },
        ];
        assert_eq!(s.registers[..4], expected, "{cmp}");
        differential(&words, &format!("iset-{cmp}"));
    }
    // The forms with a carry input or flags as output stay refused.
    for bit in [43, 47] {
        let l = list(&code(&[iset(0, 1, 1, 1, 0, 7) | 1 << bit, EXIT]));
        assert!(build(&l).is_err());
    }
}

#[test]
fn indirect_branches_translate_only_with_all_their_targets() {
    let at = |i: usize| 8 + i / 3 * 32 + i % 3 * 8;
    let one = |i: u32| (i as f32).to_bits();
    for behind in [0u64, 64] {
        for index in [0, 1, 2, 3, 4, 5, 1000, u32::MAX] {
            let brx = 0xe250 << 48 | behind << 20 | PT | 6 << 8 | 0xf;
            let words = [
                mov32i(5, index, 7),
                iadd32i(5, 5, u32::MAX),
                0x3820 << 48 | 7 << 39 | 3 << 20 | PT | 5 << 8 | 5,
                shift(5, 5, 2, 0x3848, false),
                0xef94 << 48 | u64::from(BANK) << 36 | 16 << 20 | PT | 5 << 8 | 6,
                brx,
                mov32i(0, one(1), 7),
                mov32i(1, one(2), 7), // the second case is part of the first
                mov32i(2, one(3), 7),
                EXIT,
                mov32i(3, one(4), 7),
                EXIT,
            ];
            let base = at(5) as i64 + 8 + behind as i64;
            let mut data = cbuf();
            // Before the first instruction of a group is its control word.
            let targets = [at(7), at(6) - 8, at(10), at(6)];
            for (i, to) in targets.into_iter().enumerate() {
                let entry = (to as i64 - base) as i32;
                data[16 + 4 * i..][..4].copy_from_slice(&entry.to_le_bytes());
            }
            let env = HostEnv(data);
            let (l, sph) = (list(&code(&words)), pixel(0xf, false));
            let g = build(&l).unwrap();
            let refused = translate_fragment(&l, &g, &sph);
            assert!(matches!(refused, Err(TranslateError::Unsupported { .. })));
            // One target that was seen says nothing about the others.
            let seen = g.with_target(&l, at(5), at(6)).unwrap();
            let refused = translate_fragment(&l, &seen, &sph);
            assert!(matches!(refused, Err(TranslateError::Unsupported { .. })));
            let g = g.resolved(&l, &mut |b, o| env.constant(b, o)).unwrap();
            let module = translate_fragment(&l, &g, &sph).unwrap();
            validate(&module, "jump-table");
            let state = run(&l, &g, &env, State::default(), 10_000).unwrap();
            let expected: Vec<u32> = (0..4).map(|i| state.registers[i]).collect();
            let model = match index {
                1 => [0, one(2), one(3), 0],
                3 => [0, 0, 0, one(4)],
                _ => [one(1), one(2), one(3), 0],
            };
            assert_eq!(expected, model, "{index}");
            if let Ok(harness) = std::env::var("EMU_FRAG_RUN") {
                compare_device(&module, &expected, "jump-table", &harness, &env);
            }
        }
    }
}
#[test]
fn device_matches_executor_codes_of_a_mask() {
    for (x, y) in [(1f32, 2f32), (2., 1.), (1., 1.), (f32::NAN, 1.)] {
        let mut words = vec![
            mov32i(4, x.to_bits(), 7),
            mov32i(5, y.to_bits(), 7),
            mov32i(7, 0, 7),
        ];
        // FSET.LT.CC R6, R4, R5
        words.push(0x5801 << 48 | 1 << 47 | 7 << 39 | 5 << 20 | PT_GUARD | 4 << 8 | 6);
        for test in [0u64, 2, 5, 10, 13, 15] {
            let after = words.len() + 1;
            let at = |i: usize| (i / 3 * 32 + 8 + i % 3 * 8) as u64;
            let offset = at(after + 1) - (at(after - 1) + 8);
            words.push(0xe240_0000_0007_0000 | offset << 20 | test);
            words.push(iadd32i(7, 7, 1 << test));
        }
        words.extend([
            i2f(0, 7, false),
            mov32i(1, 0, 7),
            mov32i(2, 0, 7),
            mov32i(3, 0, 7),
            EXIT,
        ]);
        let l = list(&code(&words));
        let state = run(
            &l,
            &build(&l).unwrap(),
            &HostEnv(cbuf()),
            State::default(),
            100,
        )
        .unwrap();
        // Which tests did not skip their instruction.
        let expected = if x < y {
            1 | 1 << 2 | 1 << 10
        } else {
            1 | 1 << 5 | 1 << 13
        };
        assert_eq!(state.registers[7], expected, "{x} {y}");
        differential(&words, "mask-codes");
    }
}

/// Differences to neighbours need no quad operations, other uses do.
#[test]
fn device_takes_quad_differences_by_derivatives() {
    let shfl = |d: u64, a: u64, lane: u64| {
        0xef17 << 48 | 0x1c03 << 34 | 15 << 28 | lane << 20 | PT_GUARD | a << 8 | d
    };
    let ipa = |d: u64, attr: u64| {
        (0xe000u64 << 48)
            | (0xffu64 << 39)
            | (0b0111u64 << 47)
            | (attr << 28)
            | (0xff << 20)
            | PT_GUARD
            | 0xff << 8
            | d
    };
    let fadd = |d: u64, a: u64, b: u64| 0x5c58 << 48 | b << 20 | PT_GUARD | a << 8 | d;
    let difference = |d: u64, a: u64, b: u64, swizzle: u64| {
        0x50f8 << 48 | swizzle << 28 | b << 20 | PT_GUARD | a << 8 | d
    };
    let start = [
        ipa(4, 0x70),
        ipa(5, 0x74),
        // Twice the column plus the row.
        fadd(6, 4, 4),
        fadd(6, 6, 5),
        shfl(8, 6, 1),
        shfl(9, 6, 2),
        shfl(10, 6, 3),
        mov32i(3, 1f32.to_bits(), 7),
        difference(0, 8, 6, 0x99),
        difference(1, 9, 6, 0xa5),
        difference(2, 10, 6, 0x99),
    ];
    let translated = |more: &[u64]| {
        let words = [&start[..], more, &[EXIT]].concat();
        let l = list(&code(&words));
        assert_eq!(l.unsupported_count, 0);
        let g = build(&l).expect("cfg");
        translate_fragment(&l, &g, &pixel(0xf, false)).expect("translates")
    };
    let capability =
        |module: &[u32], n: u32| module.windows(2).take(20).any(|w| w == [2 << 16 | 17, n]);
    let module = translated(&[]);
    validate(&module, "quad-derivatives");
    assert_eq!(module[1], 0x0001_0000);
    assert!(capability(&module, 51) && !capability(&module, 68));
    if let Ok(harness) = std::env::var("EMU_FRAG_RUN") {
        let expected = [2f32, 1., 3., 1.].map(f32::to_bits);
        compare_device(
            &module,
            &expected,
            "quad-derivatives",
            &harness,
            &HostEnv(cbuf()),
        );
    }
    // Shown as it is, or read by something else, also after an overwrite that
    // may not happen.
    for more in [
        vec![shfl(1, 6, 1)],
        vec![fadd(1, 8, 8)],
        vec![mov32i(9, 0, 0), fadd(1, 9, 9)],
    ] {
        let module = translated(&more);
        validate(&module, "quad-swap");
        assert!(capability(&module, 68), "{more:x?}");
    }
    // An overwrite that does happen ends it.
    assert!(!capability(
        &translated(&[mov32i(9, 0, 7), fadd(1, 9, 9)]),
        68
    ));
}

#[test]
fn quad_shuffle_and_y_direction_validate() {
    for lane in 1..=3u64 {
        let shfl = 0xef17 << 48 | 0x1c03 << 34 | 15 << 28 | lane << 20 | PT_GUARD | 4 << 8 | 1;
        let s2r = 0xf0c8 << 48 | 0x12 << 20 | PT_GUARD | 2;
        let words = [
            mov32i(4, 0.25f32.to_bits(), 7),
            shfl,
            s2r,
            mov32i(0, 1.0f32.to_bits(), 7),
            mov32i(3, 1.0f32.to_bits(), 7),
            EXIT,
        ];
        let l = list(&code(&words));
        let g = build(&l).expect("cfg");
        let (module, _) =
            emulator_shader::translate::translate_fragment_bound(&l, &g, &pixel(0xf, false))
                .expect("translates");
        validate(&module, "quad-shfl");
        assert_eq!(module[1], 0x0001_0300);
        // Vertex stage still refuses SHFL.
        assert!(
            emulator_shader::translate::translate_vertex(&l, &g, &Header { words: [0; 20] })
                .is_err()
        );
    }
}

#[test]
fn tlds_array_validates_and_matches_execution() {
    for mask in [0u64, 4] {
        // TLDS.LZ array from handle 3: A=R4 (layer), B=R5 (x,y in R5,R6), d0=R0, d1=R2.
        let tlds = 0xdb00 << 48 | mask << 50 | 3 << 36 | 2 << 28 | 5 << 20 | PT_GUARD | 4 << 8 | 0;
        let words = [
            mov32i(4, 1, 7),
            mov32i(5, 0, 7),
            mov32i(6, 0, 7),
            tlds,
            mov32i(3, 1.0f32.to_bits(), 7),
            EXIT,
        ];
        let l = list(&code(&words));
        let g = build(&l).expect("cfg");
        let (module, iface) =
            emulator_shader::translate::translate_fragment_bound(&l, &g, &pixel(0xf, false))
                .expect("translates");
        validate(&module, "tlds-array");
        assert_eq!(
            iface.textures,
            vec![(3, emulator_shader::translate::ImageKind::Array)]
        );
        assert!(
            emulator_shader::translate::translate_vertex(&l, &g, &Header { words: [0; 20] })
                .is_err()
        );
    }
}

#[test]
fn storage_image_stores_and_max_validate() {
    // Store at arbitrary coord (R8, R9, R10) and SurfaceMax at (R8, R9, R10), both on R12=7.
    let mov_handle = |r: u64, h: u32| mov32i(r, h, 7);
    let store = 0xeb20 << 48 | 12 << 39 | 4 << 33 | 15 << 20 | PT_GUARD | 8 << 8 | 0;
    let max = 0xeb50 << 48 | 12 << 39 | 4 << 33 | 2 << 24 | PT_GUARD | 8 << 8 | 0;
    let words = [
        mov_handle(12, 7),
        mov32i(8, 2, 7),
        mov32i(9, 3, 7),
        mov32i(10, 1, 7),
        mov32i(0, 0.25f32.to_bits(), 7),
        mov32i(1, 0.5f32.to_bits(), 7),
        mov32i(2, 0.75f32.to_bits(), 7),
        store,
        max,
        EXIT,
    ];
    let l = list(&code(&words));
    let g = build(&l).expect("cfg");
    for r32_mask in [0u32, 1] {
        let (module, iface) = emulator_shader::translate::translate_fragment_storage(
            &l,
            &g,
            &pixel(0, false),
            r32_mask,
            false,
        )
        .expect("translates");
        validate(&module, "storage-stores");
        assert_eq!(iface.storage_handles.len(), 1);
        assert!(iface.storage_has_store);
        assert!(iface.targets.is_empty());
    }
}
