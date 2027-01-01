//! Whole turns of a guest, on a real Arm processor.
#![cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
use emulator_a64::Cpu;
use emulator_host_memory::File;
use emulator_memory::{AddressSpace, Permissions, Watch};
use emulator_native::guest::{Event, Guest, Places};

const BASE: u64 = 0x14_0000_0000;
const DATA: u64 = BASE + 0x10_0000;
const STACK: u64 = BASE + 0x20_0000;
const STUBS: u64 = BASE + 0x80_0000;
const END: u64 = BASE + 0x100_0000;
const LONG: u64 = 1_000_000_000;

/// One test, as there can be one guest in a process.
#[test]
fn turns_end_with_what_the_emulator_has_to_do() {
    let mut places = Places {
        window: std::iter::once(BASE..END).collect(),
        stubs: END..END + 4096,
    };
    assert!(Guest::new(&places).is_err());
    places.stubs = STUBS..END;
    let mut guest = Guest::new(&places).unwrap();
    let mut memory = AddressSpace::with_file(1 << 22, File::new(1 << 22).unwrap());
    let words: [u32; 8] = [
        0xd53b_e024, // mrs x4, cntpct_el0
        0xf900_0024, // str x4, [x1]
        0xd400_00e1, // svc #7
        0x17ff_ffff, // b .-4, to the call again
        0xd538_0000, // mrs x0, midr_el1
        0xf940_0040, // ldr x0, [x2]
        0x1400_0000, // b .
        0xd53b_e03f, // mrs xzr, cntpct_el0
    ];
    let mut code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    code.resize(4096, 0);
    memory.map(BASE, code, Permissions::READ_EXECUTE).unwrap();
    memory
        .map(DATA, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    // A stub saving registers must not count as a guest write to the watched page.
    memory
        .map(STACK, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    // The counter goes on from the guest's time, and a watched page lets the
    // store through once it knows of it.
    let view = memory.pin(DATA, 4096, Permissions::READ).unwrap();
    let watch = Watch::new([&view]);
    let mut cpu = Cpu::new(BASE, STACK + 4096);
    cpu.clock_ns = 5_000_000_000;
    cpu.x[1] = DATA;
    let (used, event) = guest.run(&mut cpu, &memory, LONG).unwrap();
    assert_eq!((event, cpu.pc), (Event::Call(7), BASE + 12));
    let first = emulator_a64::counter_ticks(5_000_000_000);
    let last = emulator_a64::counter_ticks(5_000_000_000 + used);
    assert!((first..=last).contains(&cpu.x[4]));
    assert_eq!(memory.read_u64(DATA).unwrap(), cpu.x[4]);
    assert!(watch.changed());
    let (_, event) = guest.run(&mut cpu, &memory, LONG).unwrap();
    assert_eq!((event, cpu.pc), (Event::Call(7), BASE + 12));
    // What only the interpreter can answer stays where it is.
    for (at, x2) in [(16, 0), (20, END - 8)] {
        (cpu.pc, cpu.x[2]) = (BASE + at, x2);
        let (_, event) = guest.run(&mut cpu, &memory, LONG).unwrap();
        assert_eq!((event, cpu.pc), (Event::Interpret, BASE + at));
    }
    cpu.pc = BASE + 24;
    let (used, event) = guest.run(&mut cpu, &memory, 300_000).unwrap();
    assert_eq!((event, cpu.pc), (Event::Turn, BASE + 24));
    assert!(used >= 200_000, "{used}");
    // Turns with next to no time end too, and still get somewhere.
    for limit in [1, 100, 1_000, 5_000] {
        for _ in 0..200 {
            let (_, event) = guest.run(&mut cpu, &memory, limit).unwrap();
            assert_eq!((event, cpu.pc), (Event::Turn, BASE + 24));
        }
        cpu.pc = BASE;
        let calls = (0..200).any(|_| {
            let (_, event) = guest.run(&mut cpu, &memory, limit).unwrap();
            event == Event::Call(7)
        });
        assert!(calls, "no progress in turns of {limit} ns");
        cpu.pc = BASE + 24;
    }
}
