//! Maxwell -> SPIR-V translation: every program the executor runs must
//! translate to a module `spirv-val` accepts for Vulkan 1.1.
use emulator_shader::cfg::build;
use emulator_shader::maxwell::list;
use emulator_shader::sph::Header;
use emulator_shader::translate::{translate_fragment, TranslateError};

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
        0x81, 0xffffff81, 0x8281, 0xffff8281, 0x04038281, 0x04038281, 0x04038281,
    ]
    .into_iter()
    .enumerate()
    {
        let result = execute(kind as u64, 0x110, 1, 4).unwrap();
        assert_eq!(result.registers[4], expected);
        if kind >= 5 {
            assert_eq!(result.registers[5], 0x08070605);
        }
        if kind == 6 {
            assert_eq!(result.registers[6..8], [0x0c0b0a09, 0x100f0e0d]);
        }
    }
    assert!(execute(4, 0x110, 0, 4).is_err());
    assert!(execute(4, 0x111, 1, 4).is_err());
    assert!(execute(6, 0x110, 1, 2).is_err());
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
