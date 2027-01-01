//! Guest programs on the host's processor, against the interpreter.
use emulator_services::ServiceManager;
use emulator_session::{Machine, RunOutcome, Session, Setup, GUEST_MEMORY};

#[cfg(not(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
)))]
#[test]
fn other_processors_say_that_they_cannot() {
    assert!(emulator_session::bench::native_mips().is_err());
    assert!(Machine::native(GUEST_MEMORY).is_err());
    assert!(Machine::native_homebrew(GUEST_MEMORY).is_err());
    let setup = Setup::from(ServiceManager::default());
    let hello = include_bytes!("../../../examples/homebrew/hello.nro");
    let mut session = Session::from_nro_with_services(hello, setup).unwrap();
    assert_eq!(session.run(10_000).unwrap(), RunOutcome::Exited);
    assert!(!session.is_native());
    assert_eq!(session.native_ns(), 0);
    assert_eq!(session.instructions(), 5);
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
    // The benchmark must release its mapping and signal handlers before
    // starting any program. It compares all registers and both buffers.
    let rate = emulator_session::bench::native_mips().unwrap();
    assert!(rate.is_finite() && rate > 0.0);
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
            // These five fixtures store only w registers in their IPC buffer
            // descriptors. Keep testing full-width addresses for the others.
            machine: match name {
                "gpu-buffers" | "nvmap" | "nvmap-alloc" | "nv-gpu-map" | "nv-draw" => {
                    Machine::native_homebrew(GUEST_MEMORY)
                }
                _ => Machine::native(GUEST_MEMORY),
            }
            .unwrap(),
        };
        let mut native = Session::from_nro_with_services(bytes, setup).unwrap();
        finish(&mut native, name);
        assert_eq!(native.debug_records(), reference.debug_records(), "{name}");
        assert_eq!(
            native.kernel().live_handle_count(),
            reference.kernel().live_handle_count(),
            "{name}"
        );
        assert!(native.is_native(), "{name}");
        assert!(native.native_ns() > 0, "{name}");
        assert_eq!(native.instructions(), 0, "{name}");
        let how = native.machine();
        assert!(how.starts_with("native"), "{name}: {how}");
        assert!(how.ends_with("interpreted=0"), "{name}: {how}");
    }
}
