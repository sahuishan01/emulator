//! Compute programs written by hand, one instruction word at a time.
use emulator_shader::cfg::CfgError;
use emulator_shader::compute::{decode, run_group, Failure, Group, Program};
use emulator_shader::exec::{Environment, ExecError};
use emulator_shader::maxwell::decode_word;
use std::cell::RefCell;
use std::collections::BTreeMap;

const PT: u64 = 7 << 16;
const EXIT: u64 = 0xe300_0000_0007_000f;
const RZ: u64 = 255;

/// Bytes from address zero. Everything past the end is refused.
struct Memory(RefCell<Vec<u8>>);
impl Memory {
    fn new(size: usize) -> Self {
        Self(RefCell::new(vec![0; size]))
    }
    fn word(&self, index: usize) -> u32 {
        let bytes = self.0.borrow();
        u32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap())
    }
    fn words(&self, count: usize) -> Vec<u32> {
        (0..count).map(|i| self.word(i)).collect()
    }
}
impl Environment for Memory {
    fn global_load(&self, address: u64, size: usize) -> Option<[u8; 16]> {
        let mut out = [0; 16];
        let at = usize::try_from(address).ok()?;
        out[..size].copy_from_slice(self.0.borrow().get(at..at + size)?);
        Some(out)
    }
    fn global_store(&self, address: u64, bytes: &[u8]) -> bool {
        let at = address as usize;
        let mut memory = self.0.borrow_mut();
        let Some(target) = memory.get_mut(at..at + bytes.len()) else {
            return false;
        };
        target.copy_from_slice(bytes);
        true
    }
    fn constant(&self, _: u8, _: u32) -> Option<u32> {
        None
    }
    fn attribute(&self, _: u16) -> Option<u32> {
        None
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
fn run(words: &[u64], memory: &Memory, group: Group, steps: usize) -> Result<usize, Failure> {
    let mut program = Program::new(&code(words)).map_err(Failure::Program)?;
    let mut remaining = steps;
    run_group(&mut program, memory, group, &mut remaining)?;
    Ok(steps - remaining)
}
fn line(threads: u32) -> Group {
    Group {
        at: [0; 3],
        size: [threads, 1, 1],
    }
}

fn mov(d: u64, imm: u32) -> u64 {
    0x010 << 52 | u64::from(imm) << 20 | 0xf << 12 | PT | d
}
fn s2r(d: u64, register: u64) -> u64 {
    0xf0c8 << 48 | register << 20 | PT | d
}
/// d = (a << shift) + immediate
fn scaled(d: u64, a: u64, shift: u64, imm: u64) -> u64 {
    0x3818 << 48 | shift << 39 | imm << 20 | PT | a << 8 | d
}
/// d = (a << shift) + b
fn scaled_reg(d: u64, a: u64, shift: u64, b: u64) -> u64 {
    0x5c18 << 48 | shift << 39 | b << 20 | PT | a << 8 | d
}
/// 32-bit store at the 64-bit address in a and a + 1.
fn store(value: u64, a: u64, displacement: u64) -> u64 {
    0xeedc << 48 | 1 << 45 | displacement << 20 | PT | a << 8 | value
}
fn atomic(d: u64, a: u64, value: u64, op: u64, kind: u64) -> u64 {
    0xed00 << 48 | op << 52 | kind << 49 | 1 << 48 | value << 20 | PT | a << 8 | d
}

#[test]
fn every_thread_of_a_group_knows_its_place() {
    // Threads of a 5x3x3 group, more than one warp and not a multiple of it.
    let words = [
        s2r(0, 0x21),
        s2r(1, 0x22),
        s2r(2, 0x23),
        s2r(3, 0x25),
        // index = x + 5 * (y + 3 * z), from shifted sums
        scaled_reg(4, 2, 1, 2),
        scaled_reg(4, 4, 0, 1),
        scaled_reg(5, 4, 2, 4),
        scaled_reg(5, 5, 0, 0),
        scaled(6, 5, 2, 0),
        mov(7, 0),
        // x + 16 y + 256 z + 4096 * group
        scaled_reg(8, 1, 4, 0),
        scaled_reg(8, 2, 8, 8),
        scaled_reg(8, 3, 12, 8),
        store(8, 6, 0),
        EXIT,
    ];
    let memory = Memory::new(45 * 4);
    let group = Group {
        at: [6, 0, 0],
        size: [5, 3, 3],
    };
    let steps = run(&words, &memory, group, 10_000).unwrap();
    assert_eq!(steps, 45 * words.len());
    let mut expected = vec![];
    for z in 0..3 {
        for y in 0..3 {
            for x in 0..5 {
                expected.push(x + 16 * y + 256 * z + 4096 * 6);
            }
        }
    }
    assert_eq!(memory.words(45), expected);
}

#[test]
fn atomics_order_all_threads() {
    // old = counter++ (as +1); slot[thread] = old, and max / signed min.
    let words = [
        s2r(0, 0x21),
        mov(2, 0),
        mov(3, 0),
        mov(4, 1),
        atomic(5, 2, 4, 0, 0),
        scaled(6, 0, 2, 64),
        mov(7, 0),
        store(5, 6, 0),
        mov(8, 4),
        mov(9, 0),
        atomic(RZ, 8, 0, 2, 0),
        mov(8, 8),
        scaled(10, 0, 0, 0x7_fff0) | 1 << 56, // thread - 16
        atomic(RZ, 8, 10, 1, 1),
        EXIT,
    ];
    let memory = Memory::new(64 + 40 * 4);
    run(&words, &memory, line(40), 10_000).unwrap();
    assert_eq!(memory.word(0), 40);
    assert_eq!(memory.word(1), 39);
    assert_eq!(memory.word(2) as i32, -16);
    let mut old = memory.words(16 + 40)[16..].to_vec();
    old.sort_unstable();
    assert_eq!(old, (0..40).collect::<Vec<_>>());
}

#[test]
fn atomics_of_either_width_and_sign() {
    // (op, type, before, value) -> after
    let cases: [(u64, u64, u64, u64, u64); 13] = [
        (0, 0, 0xffff_ffff, 2, 1),
        (0, 2, 0xffff_ffff, 2, 0x1_0000_0001),
        (1, 0, 5, 0xffff_ffff, 5),
        (1, 1, 5, 0xffff_ffff, 0xffff_ffff),
        (2, 1, 5, 0xffff_ffff, 5),
        (2, 5, 1, u64::MAX, 1),
        (2, 2, 1, u64::MAX, u64::MAX),
        (3, 0, 7, 7, 0),
        (4, 0, 0, 7, 7),
        (5, 0, 0b1100, 0b1010, 0b1000),
        (6, 0, 0b1100, 0b1010, 0b1110),
        (7, 0, 0b1100, 0b1010, 0b0110),
        (8, 2, 3, 0x9_0000_0004, 0x9_0000_0004),
    ];
    for (op, kind, before, value, after) in cases {
        let words = [
            mov(0, value as u32),
            mov(1, (value >> 32) as u32),
            mov(2, 0),
            mov(3, 0),
            atomic(4, 2, 0, op, kind),
            store(4, 2, 8),
            EXIT,
        ];
        let memory = Memory::new(16);
        memory.0.borrow_mut()[..8].copy_from_slice(&before.to_le_bytes());
        run(&words, &memory, line(1), 100).unwrap();
        let result = u64::from(memory.word(0)) | u64::from(memory.word(1)) << 32;
        assert_eq!(result, after, "operation {op} type {kind}");
        assert_eq!(memory.word(2), before as u32, "what was there before");
    }
}

#[test]
fn votes_and_shuffles_see_only_threads_that_run() {
    // Threads below three skip a part, in which the others vote.
    let less = 0x3662u64 << 48 | 7 << 39 | 3 << 20 | PT | 7; // P0 = R0 < 3
    let branch = 0xe240_0000_0000_000fu64 | 16 << 20; // over two words, if P0
    let vote = 0x50d8u64 << 48 | 1 << 48 | 1 << 45 | 7 << 39 | PT | 1;
    // R2 = R0 of lane 4, P2 = valid
    let shuffle = 0xef10u64 << 48 | 2 << 48 | 31 << 34 | 1 << 29 | 1 << 28 | 4 << 20 | PT | 2;
    let words = [
        s2r(0, 0x21),
        mov(1, 0),
        shuffle,
        less,
        branch,
        vote,
        // The word after a scheduling word, so the target skips that too.
        scaled(1, 1, 0, 0),
        scaled(4, 0, 3, 0),
        mov(5, 0),
        store(1, 4, 0),
        store(2, 4, 4),
        EXIT,
    ];
    let memory = Memory::new(5 * 8);
    run(&words, &memory, line(5), 1000).unwrap();
    assert_eq!(memory.words(10), [0, 4, 0, 4, 0, 4, 0b11000, 4, 0b11000, 4]);
}

#[test]
fn integer_operations_of_compute_programs() {
    let run_one = |instruction: u64, inputs: [u32; 3]| {
        let words = [
            mov(0, inputs[0]),
            mov(1, inputs[1]),
            mov(2, inputs[2]),
            instruction,
            mov(4, 0),
            mov(5, 0),
            store(3, 4, 0),
            EXIT,
        ];
        let memory = Memory::new(4);
        run(&words, &memory, line(1), 100).unwrap();
        memory.word(0)
    };
    // IADD3 R3 = R0 - R1 + R2
    let add3 = 0x5cc0u64 << 48 | 1 << 50 | 2 << 39 | 1 << 20 | PT | 3;
    assert_eq!(run_one(add3, [10, 3, 100]), 107);
    // LEA R3 = (R0 << 5) + R1
    let lea = 0x5bd7u64 << 48 | 5 << 39 | 1 << 20 | PT | 3;
    assert_eq!(run_one(lea, [3, 7, 0]), 103);
    // FLO of R1: unsigned, signed, from the top
    let highest = 0x5c30u64 << 48 | 1 << 20 | PT | 3;
    assert_eq!(run_one(highest, [0, 0x140, 0]), 8);
    assert_eq!(run_one(highest, [0, 0, 0]), u32::MAX);
    assert_eq!(run_one(highest | 1 << 48, [0, !0x140, 0]), 8);
    assert_eq!(run_one(highest | 1 << 41, [0, 0x140, 0]), 23);
    let ones = 0x5c08u64 << 48 | 1 << 20 | PT | 3;
    assert_eq!(run_one(ones, [0, 0x8000_0101, 0]), 3);
    assert_eq!(run_one(ones | 1 << 40, [0, 0x8000_0101, 0]), 29);
    // Smallest of the largest of two words and a third one, as signed.
    let word = 6u64;
    let clamp = 0x3a00u64 << 48
        | 1 << 56
        | 1 << 54
        | 5 << 51
        | 1 << 50
        | 3 << 48
        | 2 << 39
        | word << 36
        | word << 28
        | 1 << 20
        | PT
        | 3;
    assert_eq!(run_one(clamp, [(-5i32) as u32, 4, 100]), 4);
    assert_eq!(run_one(clamp, [500, 4, 100]), 100);
    assert_eq!(
        run_one(clamp, [(-5i32) as u32, (-9i32) as u32, 1]) as i32,
        -5
    );
}

#[test]
fn failures_are_explicit() {
    let memory = Memory::new(64);
    let unsupported = |result| {
        matches!(
            result,
            Err(Failure::Execution(ExecError::Unsupported { .. }))
        )
    };
    let at = |address| [mov(0, address), mov(1, 0), store(RZ, 0, 0), EXIT];
    assert!(run(&at(60), &memory, line(1), 100).is_ok());
    assert!(unsupported(run(&at(2), &memory, line(1), 100)), "unaligned");
    assert!(unsupported(run(&at(64), &memory, line(1), 100)), "unmapped");
    let endless = 0xe240_0fff_ff07_000f;
    assert_eq!(
        run(&[endless], &memory, line(64), 1000),
        Err(Failure::Execution(ExecError::StepBudget))
    );
    // A barrier and shared memory are not modelled.
    for word in [0xf0a8u64 << 48 | PT, 0xef5cu64 << 48 | PT] {
        let result = run(&[word, EXIT], &memory, line(64), 1000);
        assert!(
            matches!(
                result,
                Err(Failure::Program(CfgError::Undecoded { .. }))
                    | Err(Failure::Execution(ExecError::Unsupported { .. }))
            ),
            "{result:?}"
        );
    }
}

#[test]
fn graphics_programs_never_get_these_operations() {
    let words = BTreeMap::from([
        ("store", store(1, 2, 0)),
        ("atomic", atomic(1, 2, 3, 0, 0)),
        ("vote", 0x50d8u64 << 48 | 1 << 45 | 7 << 39 | PT),
    ]);
    for (name, word) in words {
        let compute = decode(word).expect(name);
        assert_ne!(decode_word(word), Some(compute), "{name}");
    }
}
