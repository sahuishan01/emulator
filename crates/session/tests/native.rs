//! Guest programs on the host's processor, against the interpreter.
use emulator_services::ServiceManager;
use emulator_session::{Machine, RunOutcome, Session, Setup, GUEST_MEMORY};

#[cfg(not(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
)))]
#[test]
fn other_processors_say_that_they_cannot() {
    assert!(Machine::native(GUEST_MEMORY).is_err());
    let setup = Setup::from(ServiceManager::default());
    let hello = include_bytes!("../../../examples/homebrew/hello.nro");
    let mut session = Session::from_nro_with_services(hello, setup).unwrap();
    assert_eq!(session.run(10_000).unwrap(), RunOutcome::Exited);
    assert_eq!(session.machine(), "interpreter");
}

#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
#[test]
fn programs_do_the_same_on_the_hosts_processor() {
    macro_rules! programs {
        ($($name:literal),*) => {
            [$(($name, include_bytes!(concat!("../../../examples/homebrew/", $name, ".nro")).as_slice())),*]
        };
    }
    fn finish(session: &mut Session, name: &str) {
        // Instructions or nanoseconds: more than enough of either.
        for _ in 0..1000 {
            match session.run(1_000_000) {
                Ok(RunOutcome::Exited) => return,
                Ok(RunOutcome::BudgetExhausted) => {}
                other => panic!("{name}: {other:?}, {}", session.machine()),
            }
        }
        panic!("{name} does not end, {}", session.machine());
    }
    // One after the other, as there can be one window in a process.
    for (name, bytes) in programs![
        "hello",
        "ipc-counter",
        "ipc-clone",
        "events",
        "threads",
        "cancellation",
        "gpu-dma",
        "gpu-buffers",
        "nvmap",
        "nvmap-alloc",
        "nv-gpu-map",
        "nv-draw"
    ] {
        let mut reference = Session::from_nro(bytes).unwrap();
        finish(&mut reference, name);
        let setup = Setup {
            services: ServiceManager::default(),
            machine: Machine::native(GUEST_MEMORY).unwrap(),
        };
        let mut native = Session::from_nro_with_services(bytes, setup).unwrap();
        finish(&mut native, name);
        assert_eq!(native.debug_records(), reference.debug_records(), "{name}");
        assert_eq!(
            native.kernel().live_handle_count(),
            reference.kernel().live_handle_count(),
            "{name}"
        );
        let how = native.machine();
        assert!(how.starts_with("native"), "{name}: {how}");
        assert!(how.ends_with("interpreted=0"), "{name}: {how}");
    }
}
