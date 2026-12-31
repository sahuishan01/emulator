//! Interpreter throughput over a small synthetic loop. The mapping count
//! mimics a real guest, whose address space holds hundreds of regions.
use emulator_a64::{Cpu, DecodeCache, StepEvent};
use emulator_memory::{AddressSpace, Permissions};
use std::time::Instant;

const LOOP: [u32; 16] = [
    0xf940_0001, // ldr x1, [x0]
    0x8b02_0021, // add x1, x1, x2
    0xf900_0401, // str x1, [x0, #8]
    0xa941_1003, // ldp x3, x4, [x0, #16]
    0xb940_2005, // ldr w5, [x0, #32]
    0xeb04_007f, // cmp x3, x4
    0x9a84_0066, // csel x6, x3, x4, eq
    0xbd40_2800, // ldr s0, [x0, #40]
    0x1e20_0801, // fmul s1, s0, s0
    0x1e20_2822, // fadd s2, s1, s0
    0x4e24_d463, // fadd v3.4s, v3.4s, v4.4s
    0x1200_1ca7, // and w7, w5, #0xff
    0xd343_fc28, // lsr x8, x1, #3
    0xaa07_0109, // orr x9, x8, x7
    0xf100_054a, // subs x10, x10, #1
    0x54ff_fe21, // b.ne loop
];

fn main() {
    let mut memory = AddressSpace::default();
    for i in 0..300u64 {
        let rights = Permissions::READ_WRITE;
        memory
            .map(0x10_0000 + i * 0x2000, vec![0; 0x1000], rights)
            .unwrap();
    }
    let mut code: Vec<u8> = LOOP.iter().flat_map(|w| w.to_le_bytes()).collect();
    code.resize(0x1000, 0);
    let data = 0x10_0000 + 200 * 0x2000;
    memory
        .map(0x1000_0000, code, Permissions::READ_EXECUTE)
        .unwrap();
    memory
        .map(0x2000_0000, vec![0; 0x1000], Permissions::READ_EXECUTE)
        .unwrap();
    let steps = 20_000_000u64;
    let fresh = || {
        let mut cpu = Cpu::new(0x1000_0000, 0);
        cpu.x[0] = data;
        cpu.x[10] = u64::MAX;
        cpu
    };
    let mut stepped = fresh();
    let start = Instant::now();
    for _ in 0..steps {
        assert_eq!(stepped.step(&mut memory), Ok(StepEvent::Continue));
    }
    let slow = start.elapsed().as_secs_f64();
    memory.write(data, &[0; 0x100]).unwrap();
    let (mut cached, mut decoded) = (fresh(), DecodeCache::default());
    let start = Instant::now();
    for _ in 0..steps / 64 {
        let (done, event) = cached.run(&mut memory, &mut decoded, 64);
        assert_eq!((done, event), (64, Ok(StepEvent::Continue)));
    }
    let fast = start.elapsed().as_secs_f64();
    assert_eq!(stepped, cached);
    let mips = |t: f64| steps as f64 / t / 1e6;
    println!("step {:.1} MIPS, run {:.1} MIPS", mips(slow), mips(fast));
}
