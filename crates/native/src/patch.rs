//! Instructions that mean something else in a host process, and the stubs that
//! take their place. This is plain code generation and runs on any host.
use crate::context::offset;

/// Why guest code was left. The low half is the detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    /// `SVC` with its immediate.
    Call(u16),
    /// `MRS` of the counter into this register.
    Counter(u8),
    /// An instruction with no replacement. The guest reached it.
    Refused(u32),
    /// The turn is over.
    Turn,
    /// An access to [`crate::context::Context::fault`] failed. True if it was
    /// a write.
    Fault(bool),
    /// Another signal, for instance for an undefined instruction.
    Signal(u8),
}
impl Exit {
    pub fn code(self) -> u64 {
        match self {
            Self::Call(n) => 1 << 32 | u64::from(n),
            Self::Counter(t) => 2 << 32 | u64::from(t),
            Self::Refused(word) => 3 << 32 | u64::from(word),
            Self::Turn => 4 << 32,
            Self::Fault(write) => 5 << 32 | u64::from(write),
            Self::Signal(n) => 6 << 32 | u64::from(n),
        }
    }
    pub fn from_code(code: u64) -> Option<Self> {
        let detail = code as u32;
        match code >> 32 {
            1 => u16::try_from(detail).ok().map(Self::Call),
            2 => u8::try_from(detail).ok().map(Self::Counter),
            3 => Some(Self::Refused(detail)),
            4 => Some(Self::Turn),
            5 => Some(Self::Fault(detail != 0)),
            6 => u8::try_from(detail).ok().map(Self::Signal),
            _ => None,
        }
    }
}
/// What to do with an instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Patch {
    Leave(Exit),
    /// Read a constant or a field of the context into a register.
    Constant(u8, u32),
    Field(u8, usize),
    /// Write `TPIDR_EL0` from a register.
    SetThread(u8),
}
const fn register(op1: u32, crn: u32, crm: u32, op2: u32) -> u32 {
    1 << 14 | op1 << 11 | crn << 7 | crm << 3 | op2
}
const CTR: u32 = register(3, 0, 0, 1);
const DCZID: u32 = register(3, 0, 0, 7);
const NZCV: u32 = register(3, 4, 2, 0);
const FPCR: u32 = register(3, 4, 4, 0);
const FPSR: u32 = register(3, 4, 4, 1);
const TPIDR: u32 = register(3, 13, 0, 2);
const TPIDRRO: u32 = register(3, 13, 0, 3);
const CNTFRQ: u32 = register(3, 14, 0, 0);
const CNTPCT: u32 = register(3, 14, 0, 1);
const CNTVCT: u32 = register(3, 14, 0, 2);
/// The same values as the interpreter shows.
const CTR_VALUE: u32 = 0x8444_c004;
const DCZID_VALUE: u32 = 4;
const COUNTER_HZ: u32 = 19_200_000;

/// None if the host may run this word as it is.
pub fn classify(word: u32) -> Option<Patch> {
    let t = (word & 31) as u8;
    let refused = Some(Patch::Leave(Exit::Refused(word)));
    match word & 0xffe0_001f {
        0xd400_0001 => return Some(Patch::Leave(Exit::Call((word >> 5) as u16))),
        // HVC and SMC.
        0xd400_0002 | 0xd400_0003 => return refused,
        _ => {}
    }
    match (word >> 20, word >> 5 & 0x7fff) {
        (0xd53 | 0xd51, NZCV | FPCR | FPSR) => None,
        (0xd53, CTR) => Some(Patch::Constant(t, CTR_VALUE)),
        (0xd53, DCZID) => Some(Patch::Constant(t, DCZID_VALUE)),
        (0xd53, CNTFRQ) => Some(Patch::Constant(t, COUNTER_HZ)),
        (0xd53, TPIDR) => Some(Patch::Field(t, offset::TPIDR_EL0)),
        (0xd53, TPIDRRO) => Some(Patch::Field(t, offset::TPIDRRO_EL0)),
        (0xd53, CNTPCT | CNTVCT) => Some(Patch::Leave(Exit::Counter(t))),
        (0xd51, TPIDR) => Some(Patch::SetThread(t)),
        (0xd53 | 0xd51, _) => refused,
        _ => None,
    }
}

/// Addresses that every stub knows.
#[derive(Clone, Copy, Debug)]
pub struct Link {
    /// The [`crate::context::Context`] of the running thread.
    pub context: u64,
    /// Continues with the emulator. It finds the context in `x16`, and the
    /// guest's `x16` and `x17` on top of the guest's stack.
    pub exit: u64,
}
/// Bytes of a stub.
pub const STUB: usize = 80;
/// How far a branch reaches.
const REACH: i64 = 1 << 27;

fn branch(from: u64, to: u64) -> Option<u32> {
    let distance = to.wrapping_sub(from) as i64;
    let near = (-REACH..REACH).contains(&distance) && distance % 4 == 0;
    near.then(|| 0x1400_0000 | (distance >> 2) as u32 & 0x03ff_ffff)
}
/// `LDR Xt, [Xn, #offset]`.
fn load(t: u8, n: u8, offset: usize) -> u32 {
    0xf940_0000 | (offset as u32 / 8) << 10 | u32::from(n) << 5 | u32::from(t)
}
/// `STR Xt, [Xn, #offset]`.
fn store(t: u8, n: u8, offset: usize) -> u32 {
    0xf900_0000 | (offset as u32 / 8) << 10 | u32::from(n) << 5 | u32::from(t)
}
const ZERO: u8 = 31;
/// `STP X16, X17, [SP, #-16]!`.
const PUSH_TWO: u32 = 0xa9bf_47f0;
/// `LDP X16, X17, [X16, #offset::X16]`.
const TAKE_TWO: u32 = 0xa940_0000 | (offset::X16 as u32 / 8) << 15 | 17 << 10 | 16 << 5 | 16;
const BRANCH_X17: u32 = 0xd61f_0220;

/// A stub in the making: code from the front, constants at the end.
struct Stub {
    at: u64,
    words: Vec<u32>,
    constants: Vec<u64>,
}
impl Stub {
    fn here(&self) -> u64 {
        self.at + 4 * self.words.len() as u64
    }
    /// `LDR Xt, =value`.
    fn constant(&mut self, t: u8, value: u64) {
        self.constants.push(value);
        let place = self.at + (STUB - 8 * self.constants.len()) as u64;
        let distance = (place - self.here()) as u32 / 4;
        self.words.push(0x5800_0000 | distance << 5 | u32::from(t));
    }
    fn finish(self) -> [u8; STUB] {
        let mut bytes = [0; STUB];
        let code = 4 * self.words.len();
        assert!(code + 8 * self.constants.len() <= STUB, "stub too long");
        for (to, word) in bytes.chunks_exact_mut(4).zip(&self.words) {
            to.copy_from_slice(&word.to_le_bytes());
        }
        for (to, value) in bytes.rchunks_exact_mut(8).zip(&self.constants) {
            to.copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }
}
/// The branch that replaces the instruction at `address`, and its stub for
/// `at`. None if they are too far apart or not aligned.
pub fn build(patch: Patch, address: u64, at: u64, link: Link) -> Option<(u32, [u8; STUB])> {
    if at % 8 != 0 {
        return None;
    }
    let there = branch(address, at)?;
    let next = address.checked_add(4)?;
    let mut stub = Stub {
        at,
        words: vec![],
        constants: vec![],
    };
    match patch {
        Patch::Constant(ZERO, _) | Patch::Field(ZERO, _) => {}
        Patch::Constant(t, value) => stub.constant(t, value.into()),
        Patch::Field(t, field) => {
            stub.constant(t, link.context);
            stub.words.push(load(t, t, field));
        }
        Patch::SetThread(t) => {
            let other = if t == 16 { 17 } else { 16 };
            // `STR Xn, [SP, #-16]!` and `LDR Xn, [SP], #16`.
            stub.words.push(0xf81f_0fe0 | u32::from(other));
            stub.constant(other, link.context);
            stub.words.push(store(t, other, offset::TPIDR_EL0));
            stub.words.push(0xf841_07e0 | u32::from(other));
        }
        Patch::Leave(exit) => {
            stub.words.push(PUSH_TWO);
            stub.constant(16, link.context);
            stub.constant(17, exit.code());
            stub.words.push(store(17, 16, offset::EXIT));
            // A refused instruction is where the guest stays.
            let pc = if matches!(exit, Exit::Refused(_)) {
                address
            } else {
                next
            };
            stub.constant(17, pc);
            stub.words.push(store(17, 16, offset::PC));
            // The instruction after the branch below.
            let resume = stub.here() + 4 * 4;
            let distance = (resume - stub.here()) as u32;
            stub.words
                .push(0x1000_0000 | (distance & 3) << 29 | distance >> 2 << 5 | 17);
            stub.words.push(store(17, 16, offset::RESUME));
            stub.constant(17, link.exit);
            stub.words.push(BRANCH_X17);
            debug_assert_eq!(stub.here(), resume);
            stub.words.push(TAKE_TWO);
        }
    }
    let back = branch(stub.here(), next)?;
    stub.words.push(back);
    Some((there, stub.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use emulator_a64::{Cpu, StepEvent};
    use emulator_memory::{AddressSpace, Permissions};
    const CODE: u64 = 0x10_0000;
    const STUBS: u64 = 0x20_0000;
    const DATA: u64 = 0x30_0000;
    const STACK: u64 = 0x40_0000;
    const EXIT: u64 = 0x50_0000;
    /// Stands for the end of a test.
    const END: u32 = 0xd400_0001 | 0x77 << 5;

    fn space(word: u32) -> AddressSpace {
        let patch = classify(word).expect("patched");
        let link = Link {
            context: DATA,
            exit: EXIT,
        };
        let (branch, stub) = build(patch, CODE, STUBS + 8, link).expect("near");
        let mut memory = AddressSpace::default();
        let code: Vec<u8> = [branch, END].iter().flat_map(|w| w.to_le_bytes()).collect();
        let mut stubs = vec![0; 8];
        stubs.extend(stub);
        for (at, bytes, rights) in [
            (CODE, code, Permissions::READ_EXECUTE),
            (STUBS, stubs, Permissions::READ_EXECUTE),
            (EXIT, END.to_le_bytes().to_vec(), Permissions::READ_EXECUTE),
            (DATA, vec![0; 4096], Permissions::READ_WRITE),
            (STACK, vec![0; 4096], Permissions::READ_WRITE),
        ] {
            memory.map(at, bytes, rights).unwrap();
        }
        memory
    }
    fn start() -> Cpu {
        let mut cpu = Cpu::new(CODE, STACK + 4096);
        for (i, x) in cpu.x.iter_mut().enumerate() {
            *x = 0x1000 + i as u64;
        }
        cpu.nzcv.carry = true;
        cpu
    }
    fn run(cpu: &mut Cpu, memory: &mut AddressSpace) {
        for _ in 0..64 {
            if let StepEvent::SupervisorCall { immediate } = cpu.step(memory).expect("step") {
                assert_eq!(immediate, 0x77);
                return;
            }
        }
        panic!("no end");
    }
    fn mrs(register: u32, t: u32) -> u32 {
        0xd530_0000 | register << 5 | t
    }

    #[test]
    fn reads_change_only_their_register() {
        for t in [0, 16, 17, 18, 30, 31] {
            for (register, expected) in [
                (TPIDR, 0xaaaa),
                (TPIDRRO, 0xbbbb),
                (CNTFRQ, 19_200_000),
                (CTR, 0x8444_c004),
                (DCZID, 4),
            ] {
                let mut memory = space(mrs(register, t));
                for (field, value) in [
                    (offset::TPIDR_EL0, 0xaaaa_u64),
                    (offset::TPIDRRO_EL0, 0xbbbb),
                ] {
                    memory
                        .write(DATA + field as u64, &value.to_le_bytes())
                        .unwrap();
                }
                let mut cpu = start();
                run(&mut cpu, &mut memory);
                let mut wanted = start();
                wanted.pc = cpu.pc;
                if t != 31 {
                    wanted.x[t as usize] = expected;
                }
                assert_eq!(cpu, wanted, "register {register:x} into {t}");
                assert_eq!(cpu.pc & !4095, CODE);
            }
        }
    }
    #[test]
    fn the_thread_pointer_is_set_in_the_context_only() {
        for t in [0, 16, 17, 31] {
            let mut memory = space(0xd510_0000 | TPIDR << 5 | t);
            memory.write(DATA + offset::TPIDR_EL0 as u64, &[9]).unwrap();
            let mut cpu = start();
            run(&mut cpu, &mut memory);
            let mut wanted = start();
            wanted.pc = cpu.pc;
            assert_eq!(cpu, wanted);
            let value = wanted.x.get(t as usize).copied().unwrap_or(0);
            let set = memory.read_u64(DATA + offset::TPIDR_EL0 as u64).unwrap();
            assert_eq!(set, value);
        }
    }
    #[test]
    fn leaving_and_resuming_keeps_every_register() {
        let counter = mrs(CNTVCT, 5);
        let refused = mrs(register(0, 0, 0, 0), 5);
        for (word, exit, pc) in [
            (0xd400_0001 | 0x21 << 5, Exit::Call(0x21), CODE + 4),
            (counter, Exit::Counter(5), CODE + 4),
            (refused, Exit::Refused(refused), CODE),
        ] {
            let mut memory = space(word);
            let mut cpu = start();
            run(&mut cpu, &mut memory);
            assert_eq!(cpu.pc & !4095, EXIT);
            let field = |memory: &AddressSpace, at: usize| memory.read_u64(DATA + at as u64);
            let code = field(&memory, offset::EXIT).unwrap();
            assert_eq!(Exit::from_code(code), Some(exit));
            assert_eq!(field(&memory, offset::PC), Ok(pc));
            assert_eq!(cpu.x[16], DATA);
            // What the exit does, and what the entry does afterwards.
            let mut two = [0; 16];
            memory.read(cpu.sp, &mut two).unwrap();
            memory.write(DATA + offset::X16 as u64, &two).unwrap();
            cpu.sp += 16;
            cpu.x[17] = 0xdead;
            cpu.pc = field(&memory, offset::RESUME).unwrap();
            run(&mut cpu, &mut memory);
            let mut wanted = start();
            wanted.pc = cpu.pc;
            assert_eq!(cpu, wanted);
            assert_eq!(cpu.pc & !4095, CODE);
        }
    }
    #[test]
    fn other_words_are_left_alone() {
        for word in [
            0xd503_201f, // nop
            0xd503_3bbf, // dmb ish
            0xd50b_7420, // dc zva, x0
            0xd420_0000, // brk
            0xd53b_4400, // mrs x0, fpcr
            0xd51b_4420, // msr fpsr, x0
            0xd65f_03c0, // ret
            0x0000_0000,
        ] {
            assert_eq!(classify(word), None, "{word:08x}");
        }
        for word in [0xd400_0002, 0xd400_0003, 0xd538_0000] {
            let refused = Patch::Leave(Exit::Refused(word));
            assert_eq!(classify(word), Some(refused));
        }
    }
    #[test]
    fn stubs_out_of_reach_are_not_built() {
        let link = Link {
            context: 0,
            exit: 0,
        };
        let build = |at| build(Patch::Constant(0, 0), 1 << 30, at, link);
        assert!(build((1 << 30) + (1 << 27) - 8).is_some());
        assert!(build((1 << 30) + (1 << 27)).is_none());
        assert!(build((1 << 30) - (1 << 27) + 8).is_some());
        // Only the way there is short enough.
        assert!(build((1 << 30) - (1 << 27)).is_none());
        assert!(build((1 << 30) + 4).is_none());
    }
}
