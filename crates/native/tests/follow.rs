//! A window that follows an address space, on a real Arm processor.
#![cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
use emulator_a64::Cpu;
use emulator_host_memory::File;
use emulator_memory::{owe, AddressSpace, Elsewhere, Permissions, Watch};
use emulator_native::{
    engine::{Engine, Left},
    follow::{FollowError, Follower},
    patch::Exit,
    window::Window,
};
use std::rc::Rc;

const BASE: u64 = 0x14_0000_0000;
const DATA: u64 = BASE + 0x10_0000;
const ALIAS: u64 = BASE + 0x20_0000;
/// Stubs put registers on the guest's stack.
const STACK: u64 = BASE + 0x40_0000;
const ARENA: u64 = BASE + 0x80_0000;
const END: u64 = BASE + 0x100_0000;
/// `LDR X0, [X1]`, `ADD X0, X0, #1`, `STR X0, [X1]`, `SVC #5`.
const CODE: [u32; 4] = [0xf940_0020, 0x9100_0400, 0xf900_0020, 0xd400_00a1];

struct Guest {
    memory: AddressSpace,
    follower: Follower,
    engine: Engine,
}
struct Kept([u8; 8]);
impl Elsewhere for Kept {
    fn bytes(&self) -> Option<&[u8]> {
        Some(&self.0)
    }
}
impl Guest {
    fn let_through(&self, address: u64, write: bool) -> bool {
        self.follower.let_through(&self.memory, address, write)
    }
    fn run(&mut self, x1: u64) -> Left {
        self.follower.update(&self.memory).unwrap();
        let mut cpu = Cpu::new(BASE, STACK + 4096);
        cpu.x[1] = x1;
        // SAFETY: the code of these tests only touches its own memory.
        unsafe {
            self.engine
                .run(&mut cpu, self.follower.window(), 1_000_000_000)
        }
    }
}
fn code(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}
/// One test, as there can be one engine in a process.
#[test]
fn guest_code_sees_every_change_of_the_address_space() {
    let engine = Engine::new().unwrap();
    #[allow(clippy::single_range_in_vec_init)]
    let window = Window::reserve(&[BASE..END]).unwrap();
    let link = engine.link();
    let mut guest = Guest {
        memory: AddressSpace::with_file(1 << 22, File::new(1 << 22).unwrap()),
        follower: Follower::new(window, ARENA..END, link),
        engine,
    };
    let call = Left {
        exit: Exit::Call(5),
        fault: 0,
    };
    let denied = |write, fault| Left {
        exit: Exit::Fault(write),
        fault,
    };
    let memory = &mut guest.memory;
    let mut text = code(&CODE);
    text.resize(4096, 0);
    memory.map(BASE, text, Permissions::READ_EXECUTE).unwrap();
    memory
        .map(DATA, vec![0; 8192], Permissions::READ_WRITE)
        .unwrap();
    memory
        .map(STACK, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    memory.write_u64(DATA + 4096, 41).unwrap();
    let view = memory.pin(DATA + 4096, 4096, Permissions::READ).unwrap();
    memory.map_alias(ALIAS, &view, Permissions::READ).unwrap();
    drop(view);

    // Both sides see what the other one wrote, through every address.
    assert_eq!(guest.run(DATA + 4096), call);
    assert_eq!(guest.memory.read_u64(ALIAS).unwrap(), 42);
    guest.memory.write_u64(DATA + 4096, 50).unwrap();
    assert_eq!(guest.run(DATA + 4096), call);
    assert_eq!(guest.memory.read_u64(DATA + 4096).unwrap(), 51);
    assert_eq!(guest.run(ALIAS), denied(true, ALIAS));
    assert_eq!(guest.follower.patched().calls, 1);

    // Pages that are watched or whose bytes are elsewhere.
    let view = (guest.memory)
        .pin(DATA, 8192, Permissions::READ_WRITE)
        .unwrap();
    let watch = Watch::new([&view]);
    assert_eq!(guest.run(DATA + 4096), denied(true, DATA + 4096));
    assert!(!watch.changed());
    assert!(!guest.let_through(ALIAS, true));
    assert!(guest.let_through(DATA + 4096, true));
    assert_eq!(guest.run(DATA + 4096), call);
    assert!(watch.changed());
    assert_eq!(guest.run(DATA), denied(true, DATA));
    assert!(guest.let_through(DATA, true));
    assert!(!guest.let_through(DATA, true));
    let source: Rc<dyn Elsewhere> = Rc::new(Kept(70u64.to_le_bytes()));
    let part = (guest.memory)
        .pin(DATA + 4096, 8, Permissions::READ_WRITE)
        .unwrap();
    owe([(&part, 0)], &source);
    drop((view, part));
    assert_eq!(guest.run(DATA), call);
    assert_eq!(guest.run(ALIAS), denied(false, ALIAS));
    assert!(guest.let_through(ALIAS, false));
    assert_eq!(guest.run(DATA + 4096), call);
    assert_eq!(guest.memory.read_u64(ALIAS).unwrap(), 71);

    // Rights of a part, loans and their end.
    guest.memory.protect(DATA, 4096, Permissions::READ).unwrap();
    assert_eq!(guest.run(DATA), denied(true, DATA));
    assert_eq!(guest.run(DATA + 4096), call);
    guest
        .memory
        .protect(DATA, 4096, Permissions::READ_WRITE)
        .unwrap();
    let lease = guest.memory.lend(DATA, 4096, Permissions::NONE).unwrap();
    assert_eq!(guest.run(DATA), denied(false, DATA));
    drop(lease);
    assert_eq!(guest.run(DATA), call);

    // Nothing is left of what was unmapped.
    guest.memory.unmap(ALIAS, 4096).unwrap();
    assert_eq!(guest.run(ALIAS), denied(false, ALIAS));
    guest.memory.unmap(BASE, 4096).unwrap();
    assert_eq!(guest.run(DATA), denied(false, BASE));

    // Other code at the same place.
    let mut text = code(&[0xd400_00e1]);
    text.resize(4096, 0);
    guest
        .memory
        .map(BASE, text, Permissions::READ_EXECUTE)
        .unwrap();
    assert_eq!(guest.run(0).exit, Exit::Call(7));

    // What cannot be shown is refused, and works again once it is gone.
    let other = BASE + 0x30_0000;
    guest
        .memory
        .map(other, vec![0; 100], Permissions::READ)
        .unwrap();
    let refused = guest.follower.update(&guest.memory);
    assert!(matches!(refused, Err(FollowError::Place(_))), "{refused:?}");
    guest.memory.unmap(other, 100).unwrap();
    guest
        .memory
        .map(other, vec![0; 4096], Permissions::READ_WRITE_EXECUTE)
        .unwrap();
    let refused = guest.follower.update(&guest.memory);
    assert!(
        matches!(refused, Err(FollowError::WritableCode(_))),
        "{refused:?}"
    );
    guest.memory.unmap(other, 4096).unwrap();
    assert_eq!(guest.run(0).exit, Exit::Call(7));
}
