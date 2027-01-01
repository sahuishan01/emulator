//! Guest code on a real Arm processor against the interpreter.
#![cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
use emulator_a64::{Cpu, StepEvent};
use emulator_host_memory::{Block, File};
use emulator_memory::{AddressSpace, Permissions};
use emulator_native::{
    engine::Engine,
    patch::Exit,
    window::{Rights, Window, WindowError},
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};

const BASE: u64 = 0x10_0000_0000;
const CODE: u64 = BASE;
const STUBS: u64 = BASE + 0x100_0000;
const DATA: u64 = BASE + 0x200_0000;
const STACK: u64 = BASE + 0x300_0000;
const END: u64 = BASE + 0x400_0000;
const LONG: u64 = 1_000_000_000;

/// Engine and window exist once in a process.
fn turn() -> MutexGuard<'static, ()> {
    static ONE: Mutex<()> = Mutex::new(());
    ONE.lock().unwrap_or_else(|e| e.into_inner())
}
struct Guest {
    engine: Engine,
    window: Window,
    data: Block,
    _stack: Block,
    _one: MutexGuard<'static, ()>,
}
fn bytes(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}
impl Guest {
    fn new(words: &[u32]) -> Self {
        let one = turn();
        let engine = Engine::new().unwrap();
        #[allow(clippy::single_range_in_vec_init)]
        let mut window = Window::reserve(&[BASE..END]).unwrap();
        let file = File::new(1 << 20).unwrap();
        let data = Block::file(&file, vec![0; 8192]).unwrap();
        let stack = Block::file(&file, vec![0; 4096]).unwrap();
        for (at, block) in [(DATA, &data), (STACK, &stack)] {
            let place = block.place().unwrap();
            let range = at..at + block.len() as u64;
            window
                .map(range, Rights::ReadWrite, place.descriptor, place.offset)
                .unwrap();
        }
        let mut guest = Self {
            engine,
            window,
            data,
            _stack: stack,
            _one: one,
        };
        guest.code(words);
        guest
    }
    fn code(&mut self, words: &[u32]) {
        let link = self.engine.link();
        self.window
            .map_code(CODE, &bytes(words), STUBS..STUBS + 0x10_0000, link)
            .unwrap();
    }
    fn run(&mut self, cpu: &mut Cpu, time: u64) -> Exit {
        self.left(cpu, time).0
    }
    fn left(&mut self, cpu: &mut Cpu, time: u64) -> (Exit, u64) {
        // SAFETY: the code of these tests only touches its own memory.
        let left = unsafe { self.engine.run(cpu, &self.window, time) };
        (left.exit, left.fault)
    }
}
fn start() -> Cpu {
    let mut cpu = Cpu::new(CODE, STACK + 4096);
    for (i, x) in cpu.x.iter_mut().enumerate() {
        *x = 0x0123_4567_89ab_cdef_u64.rotate_left(i as u32 * 7);
    }
    for (i, v) in cpu.v.iter_mut().enumerate() {
        *v = 0x3ff8_0000_4049_0fdb_c000_0000_3f80_0000_u128.rotate_left(i as u32 * 8);
    }
    (cpu.tpidr_el0, cpu.tpidrro_el0) = (0x1111, 0x2222);
    cpu
}
const fn svc(n: u32) -> u32 {
    0xd400_0001 | n << 5
}
const MRS_TPIDR_X1: u32 = 0xd53b_d041;
const MSR_TPIDR_X2: u32 = 0xd51b_d042;
const MRS_TPIDRRO_X3: u32 = 0xd53b_d063;
const MRS_CNTPCT_X4: u32 = 0xd53b_e024;
/// `ADD X0, X0, #1`.
const COUNT: u32 = 0x9100_0400;

#[test]
fn calls_leave_and_continue_with_every_register() {
    let mut guest = Guest::new(&[svc(1), COUNT, MRS_TPIDR_X1, svc(2), svc(3)]);
    let mut cpu = start();
    let mut wanted = start();
    for (n, pc) in [(1, 4), (2, 16), (3, 20)] {
        assert_eq!(guest.run(&mut cpu, LONG), Exit::Call(n));
        if n == 2 {
            wanted.x[0] += 1;
            wanted.x[1] = 0x1111;
        }
        wanted.pc = CODE + pc;
        assert_eq!(cpu, wanted);
    }
    // Once more through the tails of the stubs, with other registers.
    for i in 0..1000 {
        cpu.pc = CODE + 4;
        cpu.x[16] = i;
        cpu.x[17] = !i;
        cpu.tpidr_el0 = i;
        let before = cpu.clone();
        assert_eq!(guest.run(&mut cpu, LONG), Exit::Call(2));
        let mut wanted = before;
        wanted.x[0] = wanted.x[0].wrapping_add(1);
        wanted.x[1] = i;
        wanted.pc = CODE + 16;
        assert_eq!(cpu, wanted);
    }
}
#[test]
fn thread_registers_and_the_counter_are_the_guests() {
    let words = [MRS_TPIDRRO_X3, MSR_TPIDR_X2, MRS_CNTPCT_X4, svc(0)];
    let mut guest = Guest::new(&words);
    let mut cpu = start();
    let x2 = cpu.x[2];
    assert_eq!(guest.run(&mut cpu, LONG), Exit::Counter(4));
    assert_eq!((cpu.x[3], cpu.tpidr_el0), (0x2222, x2));
    cpu.x[4] = 77;
    assert_eq!(guest.run(&mut cpu, LONG), Exit::Call(0));
    assert_eq!(cpu.x[4], 77);
    // This thread still has its own thread pointer.
    thread_local!(static HERE: std::cell::Cell<u32> = const { std::cell::Cell::new(5) });
    assert_eq!(HERE.replace(6), 5);
}
#[test]
fn a_loop_ends_with_its_turn() {
    // add x0, x0, #1; b .-4
    let mut guest = Guest::new(&[COUNT, 0x17ff_ffff]);
    let mut cpu = start();
    cpu.x[0] = 0;
    let mut last = 0;
    for _ in 0..50 {
        assert_eq!(guest.run(&mut cpu, 200_000), Exit::Turn);
        assert!(cpu.x[0] > last && (CODE..CODE + 8).contains(&cpu.pc));
        last = cpu.x[0];
    }
    let mut wanted = start();
    (wanted.x[0], wanted.pc) = (cpu.x[0], cpu.pc);
    assert_eq!(cpu, wanted);
}
#[test]
fn turns_can_end_anywhere() {
    // Everything that uses a stub, in a loop: the sum tells of any loss.
    let words = [
        MRS_TPIDR_X1,   // x1 = tpidr
        0x9100_0421,    // add x1, x1, #1
        0xaa01_03e2,    // mov x2, x1
        MSR_TPIDR_X2,   // tpidr = x2
        MRS_TPIDRRO_X3, // x3 = tpidrro
        0x8b03_0000,    // add x0, x0, x3
        0xf100_04a5,    // subs x5, x5, #1
        0x54ff_ff21,    // b.ne start
        svc(9),
    ];
    let mut guest = Guest::new(&words);
    for time in [1, 300, 1_000, 3_000, 7_000, 20_000] {
        let rounds = 100_000;
        let mut cpu = start();
        (cpu.x[0], cpu.x[5], cpu.tpidr_el0, cpu.tpidrro_el0) = (0, rounds, 0, 3);
        let mut turns = 0;
        loop {
            match guest.run(&mut cpu, time) {
                Exit::Turn => turns += 1,
                exit => {
                    assert_eq!(exit, Exit::Call(9));
                    break;
                }
            }
            assert!(turns < 50_000_000, "no progress");
        }
        assert_eq!(cpu.x[0], 3 * rounds);
        assert_eq!(cpu.tpidr_el0, rounds);
        assert_eq!(cpu.sp, STACK + 4096);
        assert_eq!(cpu.x[16..18], start().x[16..18]);
    }
}
#[test]
fn a_turn_ends_even_if_its_time_is_over_before_it_starts() {
    // The rest of a turn is often a few nanoseconds. Nothing but the timer
    // ends this loop, so a lost signal would hang: fail with a message then.
    let done = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&done);
    let watchdog = std::thread::spawn(move || {
        for _ in 0..600 {
            std::thread::sleep(Duration::from_millis(50));
            if seen.load(Ordering::Relaxed) {
                return;
            }
        }
        eprintln!("a guest loop was not interrupted for 30 s");
        std::process::abort();
    });
    let mut guest = Guest::new(&[COUNT, 0x17ff_ffff]);
    let mut cpu = start();
    for time in [1, 20, 50, 100, 200, 400, 800, 1_600, 5_000] {
        for _ in 0..500 {
            assert_eq!(guest.run(&mut cpu, time), Exit::Turn);
        }
    }
    done.store(true, Ordering::Relaxed);
    watchdog.join().unwrap();
}
#[test]
fn a_failed_access_can_be_tried_again() {
    // ldr x0, [x1]; str x0, [x1, #8]; svc
    let mut guest = Guest::new(&[0xf940_0020, 0xf900_0420, svc(4)]);
    let place = guest.data.place().unwrap();
    let range = DATA..DATA + 4096;
    guest.data.store(16, 42_u64.to_le_bytes());
    let mut cpu = start();
    cpu.x[1] = DATA + 16;
    guest.window.protect(range.clone(), Rights::None).unwrap();
    let fault = (Exit::Fault(false), DATA + 16);
    assert_eq!(guest.left(&mut cpu, LONG), fault);
    assert_eq!(cpu.pc, CODE);
    guest.window.protect(range.clone(), Rights::Read).unwrap();
    let fault = (Exit::Fault(true), DATA + 24);
    assert_eq!(guest.left(&mut cpu, LONG), fault);
    assert_eq!((cpu.pc, cpu.x[0]), (CODE + 4, 42));
    guest
        .window
        .protect(range.clone(), Rights::ReadWrite)
        .unwrap();
    assert_eq!(guest.run(&mut cpu, LONG), Exit::Call(4));
    assert_eq!(guest.data.load(24), 42_u64.to_le_bytes());
    // An alias of the same bytes.
    let alias = DATA + 0x10_0000;
    guest
        .window
        .map(
            alias..alias + 4096,
            Rights::Read,
            place.descriptor,
            place.offset,
        )
        .unwrap();
    (cpu.pc, cpu.x[1]) = (CODE, alias + 24);
    assert_eq!(guest.left(&mut cpu, LONG), (Exit::Fault(true), alias + 32));
    assert_eq!(cpu.x[0], 42);
    guest.window.unmap(range).unwrap();
    (cpu.pc, cpu.x[1]) = (CODE, DATA);
    assert_eq!(guest.left(&mut cpu, LONG), (Exit::Fault(false), DATA));
}
#[test]
fn what_cannot_run_is_reported() {
    let midr = 0xd538_0000;
    let mut guest = Guest::new(&[midr, 0, 0xd420_0000, svc(0)]);
    let mut cpu = start();
    assert_eq!(guest.run(&mut cpu, LONG), Exit::Refused(midr));
    assert_eq!(cpu.pc, CODE);
    cpu.pc = CODE + 4;
    assert_eq!(guest.run(&mut cpu, LONG), Exit::Signal(4));
    assert_eq!(cpu.pc, CODE + 4);
    cpu.pc = CODE + 8;
    assert_eq!(guest.run(&mut cpu, LONG), Exit::Signal(5));
    // Outside of code.
    cpu.pc = DATA;
    assert_eq!(guest.left(&mut cpu, LONG), (Exit::Fault(false), DATA));
    let mut wanted = start();
    wanted.pc = DATA;
    assert_eq!(cpu, wanted);
    // New code is seen at once.
    guest.code(&[svc(0), svc(1)]);
    cpu.pc = CODE + 4;
    assert_eq!(guest.run(&mut cpu, LONG), Exit::Call(1));
}
#[test]
fn memory_of_the_host_is_never_taken() {
    let _one = turn();
    let file = File::new(4096).unwrap();
    let block = Block::file(&file, vec![1; 4096]).unwrap();
    let here = std::ptr::from_ref(&block) as u64 & !4095;
    let taken = Window::reserve(&[BASE..END, here..here + 4096]);
    assert!(matches!(taken, Err(WindowError::Occupied(r)) if r.start == here));
    // The first part is free again.
    #[allow(clippy::single_range_in_vec_init)]
    let window = Window::reserve(&[BASE..END]).unwrap();
    drop(window);
    assert_eq!(block.load(0), [1]);
}

struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
}
/// Words that compute something, as far as the interpreter knows them.
fn computes(random: &mut Random, cpu: &Cpu) -> u32 {
    loop {
        let word = random.next() as u32;
        // No branches, system instructions or accesses to memory.
        if !matches!(
            word >> 25 & 15,
            0b1000 | 0b1001 | 0b0101 | 0b1101 | 0b0111 | 0b1111
        ) {
            continue;
        }
        let mut memory = AddressSpace::default();
        memory
            .map(cpu.pc & !4095, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        memory.write(cpu.pc, &word.to_le_bytes()).unwrap();
        memory
            .protect(cpu.pc & !4095, 4096, Permissions::READ_EXECUTE)
            .unwrap();
        let mut after = cpu.clone();
        // A stub needs a real stack pointer.
        if after.step(&mut memory).is_ok() && after.sp == cpu.sp {
            return word;
        }
    }
}
/// The interpreter does one word.
fn step(cpu: &mut Cpu, word: u32) {
    let mut memory = AddressSpace::default();
    memory
        .map(CODE, bytes(&[word]), Permissions::READ_EXECUTE)
        .unwrap();
    assert!(matches!(cpu.step(&mut memory), Ok(StepEvent::Continue)));
}
/// Which registers differ, as the processor has them and as the interpreter does.
fn difference(native: &Cpu, cpu: &Cpu) -> String {
    let mut out = vec![];
    for (i, (a, b)) in native.x.iter().zip(&cpu.x).enumerate() {
        if a != b {
            out.push(format!("x{i} {a:x} not {b:x}"));
        }
    }
    for (i, (a, b)) in native.v.iter().zip(&cpu.v).enumerate() {
        if a != b {
            out.push(format!("v{i} {a:032x} not {b:032x}"));
        }
    }
    if out.is_empty() {
        out.push(format!("{native:x?} not {cpu:x?}"));
    }
    out.join(", ")
}
#[test]
fn random_code_computes_what_the_interpreter_does() {
    let mut random = Random(0x9e37_79b9_7f4a_7c15);
    let mut guest = Guest::new(&[svc(0)]);
    let mut differences = vec![];
    for round in 0..400 {
        let mut words: Vec<u32> = vec![];
        let mut cpu = start();
        for x in &mut cpu.x {
            *x = random.next() >> (random.next() % 64);
        }
        for v in &mut cpu.v {
            *v = u128::from(random.next()) << 64 | u128::from(random.next());
        }
        let first = cpu.clone();
        // The interpreter goes ahead, so every word is known to it.
        for i in 0..32 {
            cpu.pc = CODE + 4 * i;
            words.push(computes(&mut random, &cpu));
            let mut memory = AddressSpace::default();
            memory
                .map(CODE, bytes(&words), Permissions::READ_EXECUTE)
                .unwrap();
            assert!(matches!(cpu.step(&mut memory), Ok(StepEvent::Continue)));
        }
        words.push(svc(0));
        cpu.pc += 4;
        guest.code(&words);
        let mut native = first.clone();
        let exit = guest.run(&mut native, LONG);
        // The interpreter does not collect floating-point exceptions.
        (native.fpsr, cpu.fpsr) = (0, 0);
        if exit == Exit::Call(0) && native == cpu {
            continue;
        }
        // One word after the other tells which it was.
        let (mut before, known) = (first, differences.len());
        for &word in &words[..32] {
            (before.pc, before.fpsr) = (CODE, 0);
            guest.code(&[word, svc(0)]);
            let (mut native, mut cpu) = (before.clone(), before.clone());
            let exit = guest.run(&mut native, LONG);
            step(&mut cpu, word);
            before = cpu.clone();
            cpu.pc += 4;
            (native.fpsr, cpu.fpsr) = (0, 0);
            if exit != Exit::Call(0) {
                differences.push(format!("{word:08x}: {exit:?}"));
            } else if native != cpu {
                differences.push(format!("{word:08x}: {}", difference(&native, &cpu)));
            }
        }
        assert!(differences.len() > known, "round {round}: only together");
    }
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}
