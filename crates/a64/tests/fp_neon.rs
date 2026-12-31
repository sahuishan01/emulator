use emulator_a64::{Cpu, Nzcv, StepEvent};
use emulator_memory::{AddressSpace, Permissions};

fn setup_cpu_with_code(code: &[u32]) -> (Cpu, AddressSpace) {
    let mut memory = AddressSpace::default();
    let code_base = 0x10_0000u64;
    let stack_base = 0x8000_0000u64;
    let stack_size = 0x1_0000usize;

    let mut code_bytes = Vec::new();
    for &instruction in code {
        code_bytes.extend_from_slice(&instruction.to_le_bytes());
    }
    // Pad to 4096
    while code_bytes.len() % 4096 != 0 {
        code_bytes.extend_from_slice(&0xd503201fu32.to_le_bytes()); // NOP
    }

    memory
        .map(code_base, code_bytes, Permissions::READ_EXECUTE)
        .expect("code map");
    memory
        .map(0x2000, vec![0; 4096], Permissions::READ_WRITE)
        .expect("data map");
    memory
        .map(stack_base, vec![0; stack_size], Permissions::READ_WRITE)
        .expect("stack map");

    let cpu = Cpu::new(code_base, stack_base + stack_size as u64);
    (cpu, memory)
}

#[test]
fn test_scalar_f32_arithmetic() {
    // Test FADD, FSUB, FMUL, FDIV, FABS, FNEG on single-precision floats (S registers)
    // S0 = 12.5, S1 = 2.5
    // FADD S2, S0, S1 -> 15.0
    // FSUB S3, S0, S1 -> 10.0
    // FMUL S4, S0, S1 -> 31.25
    // FDIV S5, S0, S1 -> 5.0
    // FNEG S6, S0 -> -12.5
    // FABS S7, S6 -> 12.5
    // SVC #0x42

    let mut cpu = Cpu::new(0x10_0000, 0x8001_0000);
    cpu.write_v_f32(0, 12.5);
    cpu.write_v_f32(1, 2.5);

    let code = [
        // FADD S2, S0, S1: 0x1e202800 | (1 << 16) | (0 << 5) | 2
        0x1e212802, // FSUB S3, S0, S1: 0x1e203800 | (1 << 16) | (0 << 5) | 3
        0x1e213803, // FMUL S4, S0, S1: 0x1e200800 | (1 << 16) | (0 << 5) | 4
        0x1e210804, // FDIV S5, S0, S1: 0x1e201800 | (1 << 16) | (0 << 5) | 5
        0x1e211805,
        // FNEG S6, S0: 0x1e204000 with op=2 (0x1e214000) | (0 << 5) | 6
        0x1e214006, // FABS S7, S6: op=1 (0x1e20c000) | (6 << 5) | 7
        0x1e20c0c7, // SVC #0x42
        0xd4000841,
    ];

    let (_, mut memory) = setup_cpu_with_code(&code);
    for _ in 0..10 {
        if let StepEvent::SupervisorCall { immediate } = cpu.step(&mut memory).unwrap() {
            assert_eq!(immediate, 0x42);
            break;
        }
    }

    assert_eq!(cpu.read_v_f32(2), 15.0);
    assert_eq!(cpu.read_v_f32(3), 10.0);
    assert_eq!(cpu.read_v_f32(4), 31.25);
    assert_eq!(cpu.read_v_f32(5), 5.0);
    assert_eq!(cpu.read_v_f32(6), -12.5);
    assert_eq!(cpu.read_v_f32(7), 12.5);
}

#[test]
fn test_scalar_f64_arithmetic_and_fma() {
    // D0 = 10.0, D1 = 3.0, D2 = 5.0
    // FMADD D3, D0, D1, D2 -> D2 + D0 * D1 = 5.0 + 30.0 = 35.0
    // FMSUB D4, D0, D1, D2 -> D2 - D0 * D1 = 5.0 - 30.0 = -25.0
    // FSQRT D5, D0 -> sqrt(10.0)
    let mut cpu = Cpu::new(0x10_0000, 0x8001_0000);
    cpu.write_v_f64(0, 10.0);
    cpu.write_v_f64(1, 3.0);
    cpu.write_v_f64(2, 5.0);

    let code = [
        // FMADD D3, D0, D1, D2: type=1 (bit 22), sub=0, neg=0 -> 0x1f400000 | (1 << 16) | (2 << 10) | (0 << 5) | 3
        0x1f410803, // FMSUB D4, D0, D1, D2: bit 15 -> 0x1f418804
        0x1f418804, // FSQRT D5, D0: 1-source double (0x1e61c000) | (0 << 5) | 5
        0x1e61c005, // SVC #1
        0xd4000021,
    ];

    let (_, mut memory) = setup_cpu_with_code(&code);
    for _ in 0..10 {
        if let StepEvent::SupervisorCall { immediate } = cpu.step(&mut memory).unwrap() {
            assert_eq!(immediate, 1);
            break;
        }
    }

    assert_eq!(cpu.read_v_f64(3), 35.0);
    assert_eq!(cpu.read_v_f64(4), -25.0);
    assert!((cpu.read_v_f64(5) - 10.0f64.sqrt()).abs() < 1e-12);
}

#[test]
fn test_fcmp_and_nzcv_flags() {
    let mut cpu = Cpu::new(0x10_0000, 0x8001_0000);

    // FCMP S0, S1:
    // Case 1: 5.0 == 5.0 -> N=0, Z=1, C=1, V=0
    cpu.write_v_f32(0, 5.0);
    cpu.write_v_f32(1, 5.0);
    let code1 = [0x1e212000]; // FCMP S0, S1
    let (_, mut memory1) = setup_cpu_with_code(&code1);
    cpu.step(&mut memory1).unwrap();
    assert_eq!(
        cpu.nzcv,
        Nzcv {
            negative: false,
            zero: true,
            carry: true,
            overflow: false
        }
    );

    // Case 2: 3.0 < 7.0 -> N=1, Z=0, C=0, V=0
    cpu.write_v_f32(0, 3.0);
    cpu.write_v_f32(1, 7.0);
    cpu.pc = 0x10_0000;
    cpu.step(&mut memory1).unwrap();
    assert_eq!(
        cpu.nzcv,
        Nzcv {
            negative: true,
            zero: false,
            carry: false,
            overflow: false
        }
    );

    // Case 3: 9.0 > 2.0 -> N=0, Z=0, C=1, V=0
    cpu.write_v_f32(0, 9.0);
    cpu.write_v_f32(1, 2.0);
    cpu.pc = 0x10_0000;
    cpu.step(&mut memory1).unwrap();
    assert_eq!(
        cpu.nzcv,
        Nzcv {
            negative: false,
            zero: false,
            carry: true,
            overflow: false
        }
    );

    // Case 4: NaN unordered -> N=0, Z=0, C=1, V=1
    cpu.write_v_f32(0, f32::NAN);
    cpu.write_v_f32(1, 1.0);
    cpu.pc = 0x10_0000;
    cpu.step(&mut memory1).unwrap();
    assert_eq!(
        cpu.nzcv,
        Nzcv {
            negative: false,
            zero: false,
            carry: true,
            overflow: true
        }
    );
}

#[test]
fn test_conversions_and_fmov() {
    let mut cpu = Cpu::new(0x10_0000, 0x8001_0000);
    // W0 = 42
    cpu.x[0] = 42;

    let code = [
        // SCVTF S0, W0: 0x1e220000 | (0 << 5) | 0
        0x1e220000, // FCVT D1, S0 (single to double): 0x1e22c000 | (0 << 5) | 1
        0x1e22c001,
        // FCVTZS W2, D1 (double to signed int): 0x1e780000 | (1 << 5) | 2
        0x1e780022,
        // FMOV W3, S0: 0x1e260000 | (0 << 5) | 3 (0x1e27.... is the reverse FMOV Sd, Wn)
        0x1e260003, // SVC #99
        0xd4000c61,
    ];

    let (_, mut memory) = setup_cpu_with_code(&code);
    for _ in 0..10 {
        if let StepEvent::SupervisorCall { immediate } = cpu.step(&mut memory).unwrap() {
            assert_eq!(immediate, 99);
            break;
        }
    }

    assert_eq!(cpu.read_v_f32(0), 42.0);
    assert_eq!(cpu.read_v_f64(1), 42.0);
    assert_eq!(cpu.x[2], 42);
    assert_eq!(cpu.x[3], 42.0f32.to_bits() as u64);
}

#[test]
fn test_simd_fp_load_store_and_vector_ops() {
    let (mut cpu, _memory) = setup_cpu_with_code(&[0xd503201f]); // NOP
    let data_addr = 0x2000u64;

    // Store 128-bit Q0 to memory, load into Q1
    cpu.write_v_u128(0, 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128);
    cpu.x[10] = data_addr;

    let code = [
        // STR Q0, [X10]: 0x3d800000 | (10 << 5) | 0
        0x3d800140, // LDR Q1, [X10]: 0x3dc00000 | (10 << 5) | 1
        0x3dc00141,
        // EOR V2.16B, V0.16B, V1.16B -> should be all zeros: 0x6e201c00 | (1 << 16) | (0 << 5) | 2
        0x6e211c02,
        // ORR V3.16B, V0.16B, V1.16B -> should equal Q0: 0x4ea01c00 | (1 << 16) | (0 << 5) | 3
        0x4ea11c03, // SVC #7
        0xd40000e1,
    ];

    let (_, mut memory) = setup_cpu_with_code(&code);
    cpu.x[10] = data_addr;
    cpu.pc = 0x10_0000;
    for _ in 0..10 {
        if let StepEvent::SupervisorCall { immediate } = cpu.step(&mut memory).unwrap() {
            assert_eq!(immediate, 7);
            break;
        }
    }

    assert_eq!(
        cpu.read_v_u128(1),
        0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128
    );
    assert_eq!(cpu.read_v_u128(2), 0);
    assert_eq!(
        cpu.read_v_u128(3),
        0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128
    );
}

#[test]
fn test_simd_fp_single_pre_post_index_and_register_offset() {
    let mut cpu = Cpu::new(0x10_0000, 0x8001_0000);
    let q_val = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210u128;
    cpu.write_v_u128(0, q_val);
    cpu.write_v_u64(1, 0xbeef_cafe_face_feed);
    cpu.write_v_u32(2, 0x1234_5678);

    let code = [
        // 0: str q0, [sp, #-16]! (0x3c9f0fe0)
        0x3c9f0fe0, // 4: ldr q3, [sp], #16 (0x3cc107e3)
        0x3cc107e3, // 8: str d1, [sp, #-8]! (0xfc1f8fe1)
        0xfc1f8fe1, // 12: ldr d4, [sp], #8 (0xfc4087e4)
        0xfc4087e4, // 16: str s2, [sp, #-4]! (0xbc1fcfe2)
        0xbc1fcfe2, // 20: ldr s5, [sp], #4 (0xbc4047e5)
        0xbc4047e5, // 24: ldr q6, [x0, x1] (0x3ce16806)
        0x3ce16806, // 28: SVC #99
        0xd4000c61,
    ];

    let (_, mut memory) = setup_cpu_with_code(&code);
    let sp_init = 0x8001_0000u64;
    cpu.sp = sp_init;
    cpu.x[0] = 0x2000;
    cpu.x[1] = 0x10;
    memory.write_u64(0x2010, 0x1111_2222_3333_4444).unwrap();
    memory.write_u64(0x2018, 0x5555_6666_7777_8888).unwrap();
    cpu.pc = 0x10_0000;

    for _ in 0..10 {
        if let StepEvent::SupervisorCall { immediate } = cpu.step(&mut memory).unwrap() {
            assert_eq!(immediate, 99);
            break;
        }
    }

    assert_eq!(cpu.sp, sp_init);
    assert_eq!(cpu.read_v_u128(3), q_val);
    assert_eq!(cpu.read_v_u64(4), 0xbeef_cafe_face_feed);
    assert_eq!(cpu.read_v_u32(5), 0x1234_5678);
    assert_eq!(
        cpu.read_v_u128(6),
        (u128::from(0x5555_6666_7777_8888u64) << 64) | u128::from(0x1111_2222_3333_4444u64)
    );
}

fn lanes32(v: &[u32; 4]) -> u128 {
    v.iter()
        .enumerate()
        .fold(0u128, |acc, (i, &x)| acc | (u128::from(x) << (32 * i)))
}

#[test]
fn reciprocal_and_rsqrt_estimates_match_arm_tables() {
    let code = [
        0x4ea1_d804, // FRECPE v4.4s, v0.4s
        0x6ea1_d825, // FRSQRTE v5.4s, v1.4s
        0x4ee1_d862, // FRECPE v2.2d, v3.2d
        0x4ea1_d8c7, // FRECPE v7.4s, v6.4s
        0x4e27_fcc8, // FRECPS v8.4s, v6.4s, v7.4s (Newton step)
        0xd400_00e1, // SVC #7
    ];
    let (mut cpu, mut memory) = setup_cpu_with_code(&code);
    let one = 1.0f32.to_bits();
    cpu.write_v_u128(
        0,
        lanes32(&[one, 2.0f32.to_bits(), 0, f32::NEG_INFINITY.to_bits()]),
    );
    cpu.write_v_u128(
        1,
        lanes32(&[
            one,
            4.0f32.to_bits(),
            (-1.0f32).to_bits(),
            f32::INFINITY.to_bits(),
        ]),
    );
    cpu.write_v_u128(
        3,
        u128::from(1.0f64.to_bits()) | u128::from(0.5f64.to_bits()) << 64,
    );
    cpu.write_v_u128(
        6,
        lanes32(&[
            3.0f32.to_bits(),
            7.0f32.to_bits(),
            1.0e-3f32.to_bits(),
            (-5.0f32).to_bits(),
        ]),
    );
    loop {
        if let StepEvent::SupervisorCall { immediate } = cpu.step(&mut memory).unwrap() {
            assert_eq!(immediate, 7);
            break;
        }
    }
    assert_eq!(
        cpu.read_v_u128(4),
        lanes32(&[0x3f7f_8000, 0x3eff_8000, 0x7f80_0000, 0x8000_0000])
    );
    assert_eq!(
        cpu.read_v_u128(5),
        lanes32(&[0x3f7f_8000, 0x3eff_8000, 0x7fc0_0000, 0])
    );
    assert_eq!(
        cpu.read_v_u128(2),
        u128::from(0x3fef_f000_0000_0000u64) | u128::from(0x3fff_f000_0000_0000u64) << 64
    );
    // Estimates are accurate to 8 bits.
    let v7 = cpu.read_v_u128(7);
    for (i, x) in [3.0f32, 7.0, 1.0e-3, -5.0].iter().enumerate() {
        let e = f32::from_bits((v7 >> (32 * i)) as u32);
        assert!(((e * x) - 1.0).abs() < 1.0 / 256.0, "lane {i}: {e}");
    }
}

#[test]
fn sqxtun_saturates_signed_lanes_to_unsigned_and_keeps_upper_half_for_v2() {
    // sqxtun v1.8b, v1.8h ; sqxtun2 v2.16b, v3.8h ; sqxtun b4, h5
    let (mut cpu, mut memory) = setup_cpu_with_code(&[0x2e212821, 0x6e212862, 0x7e2128a4]);
    let halves: [i16; 8] = [-1, 0, 1, 127, 128, 255, 256, i16::MIN];
    let packed = halves.iter().enumerate().fold(0u128, |acc, (i, &h)| {
        acc | (u128::from(h as u16) << (16 * i))
    });
    cpu.v[1] = packed;
    cpu.v[3] = packed;
    cpu.v[2] = 0xaaaa_aaaa_aaaa_aaaa_1122_3344_5566_7788;
    cpu.v[5] = 0x0123; // 291 -> 255
    for _ in 0..3 {
        assert_eq!(cpu.step(&mut memory).unwrap(), StepEvent::Continue);
    }
    let expected: u64 = u64::from_le_bytes([0, 0, 1, 127, 128, 255, 255, 0]);
    assert_eq!(cpu.v[1], u128::from(expected));
    assert_eq!(
        cpu.v[2],
        (u128::from(expected) << 64) | 0x1122_3344_5566_7788
    );
    assert_eq!(cpu.v[4], 0xff);
}

#[test]
fn fused_multiply_add_forms_match_assembler_encodings() {
    // Words from an independent assembler: FMADD, FMSUB, FNMADD, FNMSUB
    // S0, S1, S2, S3, then the same with D registers. n=10, m=3, a=5.
    let expected = [35.0, -25.0, -35.0, 25.0];
    let words = [0x1f02_0c20, 0x1f02_8c20, 0x1f22_0c20, 0x1f22_8c20];
    for (word, expected) in words.into_iter().zip(expected) {
        let mut cpu = Cpu::new(0x10_0000, 0x8001_0000);
        cpu.write_v_f32(1, 10.0);
        cpu.write_v_f32(2, 3.0);
        cpu.write_v_f32(3, 5.0);
        let (_, mut memory) = setup_cpu_with_code(&[word]);
        cpu.step(&mut memory).unwrap();
        assert_eq!(cpu.read_v_f32(0), expected as f32, "{word:#x}");

        let mut cpu = Cpu::new(0x10_0000, 0x8001_0000);
        cpu.write_v_f64(1, 10.0);
        cpu.write_v_f64(2, 3.0);
        cpu.write_v_f64(3, 5.0);
        let (_, mut memory) = setup_cpu_with_code(&[word | 1 << 22]);
        cpu.step(&mut memory).unwrap();
        assert_eq!(cpu.read_v_f64(0), expected, "{word:#x} double");
    }
}
