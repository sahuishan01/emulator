use emulator_a64::Cpu;
use emulator_kernel::*;
use emulator_memory::{AddressSpace, Permissions};

fn setup() -> (Kernel, Cpu, AddressSpace) {
    let mut m = AddressSpace::default();
    m.map(0x1000, vec![0; 4096], Permissions::READ_EXECUTE)
        .unwrap();
    m.map(0x4000, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    (Kernel::default(), Cpu::new(0x1000, 0x5000), m)
}
fn create(k: &mut Kernel, c: &mut Cpu, m: &mut AddressSpace, priority: u64) -> u32 {
    c.x[1] = 0x1000;
    c.x[2] = 42;
    c.x[3] = 0x5000;
    c.x[4] = priority;
    c.x[5] = 0;
    k.dispatch(SVC_CREATE_THREAD, c, m).unwrap();
    assert_eq!(c.x[0], 0);
    c.x[1] as u32
}
fn call(k: &mut Kernel, c: &mut Cpu, m: &mut AddressSpace, svc: u16, argument: u64) {
    c.x[0] = argument;
    k.dispatch(svc, c, m).unwrap();
}

#[test]
fn threads_validate_entry_stack_priority_core_and_publish_atomically() {
    let (mut k, mut c, mut m) = setup();
    for (register, bad) in [
        (1, 0x1001),
        (1, 0x4000),
        (3, 0x5001),
        (3, 0x1000),
        (4, 64),
        (5, 3), // Core 3 is reserved for the system.
        (5, 0xffff_fffd),
    ] {
        c.x[1] = 0x1000;
        c.x[2] = 42;
        c.x[3] = 0x5000;
        c.x[4] = 44;
        c.x[5] = 0;
        c.x[register] = bad;
        let before = c.clone();
        let bytes = m.mapped_bytes();
        assert!(k.dispatch(SVC_CREATE_THREAD, &mut c, &mut m).is_err());
        assert_eq!(c, before);
        assert_eq!(m.mapped_bytes(), bytes);
        assert_eq!(k.live_handle_count(), 1);
        assert_eq!(k.scheduler_stats().threads_created, 1);
    }
    m.map(
        THREAD_TLS_ARENA + 4096,
        vec![0; 4096],
        Permissions::READ_WRITE,
    )
    .unwrap();
    c.x[1] = 0x1000;
    c.x[2] = 42;
    c.x[3] = 0x5000;
    c.x[4] = 44;
    c.x[5] = 0;
    assert!(matches!(
        k.dispatch(SVC_CREATE_THREAD, &mut c, &mut m),
        Err(KernelError::Memory(_))
    ));
    assert_eq!(k.live_handle_count(), 1);
    assert_eq!(k.scheduler_stats().threads_created, 1);
    m.unmap(THREAD_TLS_ARENA + 4096, 4096).unwrap();
    let handle = create(&mut k, &mut c, &mut m, 44);
    assert_eq!(handle, 0x101);
    for _ in 2..MAX_THREADS {
        create(&mut k, &mut c, &mut m, 44);
    }
    assert_eq!(k.scheduler_stats().threads_created, MAX_THREADS);
    assert!(matches!(
        k.dispatch(SVC_CREATE_THREAD, &mut c, &mut m),
        Err(KernelError::Scheduler(SchedulerError::ThreadLimit))
    ));
}

#[test]
fn priority_preemption_preserves_registers_flags_stack_and_guest_tls() {
    let (mut k, mut c, mut m) = setup();
    let child = create(&mut k, &mut c, &mut m, 10);
    c.x[19] = 77;
    c.nzcv.zero = true;
    c.tpidrro_el0 = THREAD_TLS_ARENA + 0x200;
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, child.into());
    let main = c.clone();
    assert_eq!(k.prepare_execution(&mut c), ScheduleOutcome::Ready);
    assert_eq!(k.current_thread_id(), 1);
    assert_eq!(c.x[0], 42);
    assert_eq!(c.pc, 0x1000);
    assert_eq!(c.sp, 0x5000);
    assert_eq!(c.tpidrro_el0, THREAD_TLS_ARENA + 0x1200);
    assert_eq!(c.x[19], 0);
    assert!(!c.nzcv.zero);
    c.x[19] = 999;
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 100);
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 0);
    assert_eq!(c, main);
    assert_eq!(k.scheduler_stats().virtual_time_ns, 0);
}

#[test]
fn equal_priority_threads_preempt_after_quantum_and_yield_without_host_sleeps() {
    let (mut k, mut c, mut m) = setup();
    let child = create(&mut k, &mut c, &mut m, 44);
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, child.into());
    for _ in 0..THREAD_QUANTUM - 1 {
        k.instruction_completed().unwrap();
        k.prepare_execution(&mut c);
    }
    assert_eq!(k.current_thread_id(), 0);
    // Quanta rotate over the three simulated cores; main (any-core mask) may
    // keep running on an idle core, but the child must run within one round.
    let mut child_ran = false;
    for _ in 0..THREAD_QUANTUM * 3 {
        k.instruction_completed().unwrap();
        k.prepare_execution(&mut c);
        if k.current_thread_id() == 1 {
            child_ran = true;
            break;
        }
    }
    assert!(child_ran);
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 0);
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 0);
    let before = k.scheduler_stats();
    // -1 / -2 are the migrating yield variants; anything below is rejected.
    c.x[0] = (-3i64) as u64;
    assert!(matches!(
        k.dispatch(SVC_SLEEP_THREAD, &mut c, &mut m),
        Err(KernelError::Scheduler(SchedulerError::UnsupportedSleep(-3)))
    ));
    assert_eq!(k.scheduler_stats(), before);
}

#[test]
fn blocked_wait_retains_object_when_another_thread_closes_its_handle() {
    let (mut k, mut c, mut m) = setup();
    let child = create(&mut k, &mut c, &mut m, 44);
    k.dispatch(SVC_CREATE_EVENT, &mut c, &mut m).unwrap();
    let write = c.x[1];
    let read = c.x[2];
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, child.into());
    m.write_u32(0x4000, read as u32).unwrap();
    c.x[1] = 0x4000;
    c.x[2] = 1;
    c.x[3] = u64::MAX;
    k.dispatch(SVC_WAIT_SYNCHRONIZATION, &mut c, &mut m)
        .unwrap();
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 1);
    call(&mut k, &mut c, &mut m, SVC_CLOSE_HANDLE, read);
    m.write_u32(0x4000, 0xffff).unwrap(); // Never re-read guest handle arrays while blocked.
    call(&mut k, &mut c, &mut m, SVC_SIGNAL_EVENT, write);
    k.prepare_execution(&mut c);
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 0);
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 0);
    assert_eq!(c.x[0], 0);
    assert_eq!(c.x[1], 0);
    assert_eq!(k.scheduler_stats().blocking_waits, 1);
}

#[test]
fn finite_wait_expires_while_another_thread_is_running_and_preserves_index() {
    let (mut k, mut c, mut m) = setup();
    let child = create(&mut k, &mut c, &mut m, 44);
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, child.into());
    c.x[1] = u64::MAX;
    c.x[2] = 0;
    c.x[3] = 3;
    k.dispatch(SVC_WAIT_SYNCHRONIZATION, &mut c, &mut m)
        .unwrap();
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 1);
    for _ in 0..3 {
        k.instruction_completed().unwrap();
        k.prepare_execution(&mut c);
    }
    assert_eq!(k.scheduler_stats().timeouts, 1);
    assert_eq!(k.scheduler_stats().virtual_time_ns, 3);
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 0);
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 0);
    assert_eq!(c.x[0], RESULT_TIMEOUT);
    assert_eq!(c.x[1], u64::MAX);
}

#[test]
fn joining_thread_exit_and_closing_active_handle_preserve_thread_lifetime() {
    let (mut k, mut c, mut m) = setup();
    let child = create(&mut k, &mut c, &mut m, 44);
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, child.into());
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, child.into());
    assert_eq!(c.x[0], RESULT_INVALID_STATE);
    m.write_u32(0x4000, child).unwrap();
    c.x[1] = 0x4000;
    c.x[2] = 1;
    c.x[3] = u64::MAX;
    k.dispatch(SVC_WAIT_SYNCHRONIZATION, &mut c, &mut m)
        .unwrap();
    k.prepare_execution(&mut c);
    call(&mut k, &mut c, &mut m, SVC_CLOSE_HANDLE, child.into());
    assert_eq!(
        k.dispatch(SVC_EXIT_THREAD, &mut c, &mut m).unwrap(),
        KernelEvent::Continue
    );
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 0);
    assert_eq!(c.x[0], 0);
    assert_eq!(c.x[1], 0);
    assert_eq!(
        k.dispatch(SVC_EXIT_THREAD, &mut c, &mut m).unwrap(),
        KernelEvent::ProcessExited
    );
    assert_eq!(k.live_handle_count(), 0);
}

#[test]
fn indefinite_wait_is_bounded_blocked_outcome_and_deadline_overflow_is_explicit() {
    let (mut k, mut c, mut m) = setup();
    c.x[1] = u64::MAX;
    c.x[2] = 0;
    c.x[3] = u64::MAX;
    k.dispatch(SVC_WAIT_SYNCHRONIZATION, &mut c, &mut m)
        .unwrap();
    assert_eq!(k.prepare_execution(&mut c), ScheduleOutcome::Blocked);
    assert_eq!(k.prepare_execution(&mut c), ScheduleOutcome::Blocked);
    assert_eq!(k.scheduler_stats().virtual_time_ns, 0);
    let (mut k, mut c, mut m) = setup();
    for _ in 0..2 {
        call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, i64::MAX as u64);
        assert_eq!(k.prepare_execution(&mut c), ScheduleOutcome::Ready);
    }
    let before = k.scheduler_stats();
    c.x[0] = 2;
    assert_eq!(
        k.dispatch(SVC_SLEEP_THREAD, &mut c, &mut m),
        Err(KernelError::Scheduler(SchedulerError::ClockOverflow))
    );
    assert_eq!(k.scheduler_stats(), before);
}

#[test]
fn a_manual_reset_event_wakes_every_existing_waiter_before_a_later_clear() {
    let (mut k, mut c, mut m) = setup();
    let first = create(&mut k, &mut c, &mut m, 44);
    let second = create(&mut k, &mut c, &mut m, 44);
    k.dispatch(SVC_CREATE_EVENT, &mut c, &mut m).unwrap();
    let write = c.x[1];
    let read = c.x[2];
    m.write_u32(0x4000, read as u32).unwrap();
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, first.into());
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, second.into());
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 0);
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 1);
    for id in [1, 2] {
        assert_eq!(k.current_thread_id(), id);
        c.x[1] = 0x4000;
        c.x[2] = 1;
        c.x[3] = u64::MAX;
        k.dispatch(SVC_WAIT_SYNCHRONIZATION, &mut c, &mut m)
            .unwrap();
        k.prepare_execution(&mut c);
    }
    assert_eq!(k.current_thread_id(), 0);
    call(&mut k, &mut c, &mut m, SVC_SIGNAL_EVENT, write);
    k.prepare_execution(&mut c);
    call(&mut k, &mut c, &mut m, SVC_CLEAR_EVENT, write);
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 0);
    k.prepare_execution(&mut c);
    for id in [1, 2] {
        assert_eq!(k.current_thread_id(), id);
        assert_eq!(c.x[0], 0);
        assert_eq!(c.x[1], 0);
        k.dispatch(SVC_EXIT_THREAD, &mut c, &mut m).unwrap();
        k.prepare_execution(&mut c);
    }
    assert_eq!(k.current_thread_id(), 0);
    assert_eq!(k.scheduler_stats().blocking_waits, 2);
    assert_eq!(k.scheduler_stats().timeouts, 0);
}

#[test]
fn thread_creation_at_handle_capacity_does_not_map_tls_or_consume_identity() {
    let (mut k, mut c, mut m) = setup();
    // Main handle plus 127 two-handle events plus one named-port session = 256.
    #[derive(Clone, Debug)]
    struct Empty;
    impl emulator_kernel::service::Service for Empty {
        fn clone_for_request(&self) -> Box<dyn emulator_kernel::service::Service> {
            Box::new(self.clone())
        }
        fn dispatch(
            &mut self,
            _: &emulator_ipc::Request,
        ) -> Result<emulator_kernel::service::ServiceReply, emulator_kernel::service::ServiceError>
        {
            Ok(Default::default())
        }
    }
    k.register_named_port("test", Box::new(Empty)).unwrap();
    for _ in 0..127 {
        k.dispatch(SVC_CREATE_EVENT, &mut c, &mut m).unwrap();
    }
    m.write(0x4000, b"test\0").unwrap();
    c.x[1] = 0x4000;
    k.dispatch(SVC_CONNECT_TO_NAMED_PORT, &mut c, &mut m)
        .unwrap();
    let handle = c.x[1];
    let bytes = m.mapped_bytes();
    c.x[1] = 0x1000;
    c.x[2] = 42;
    c.x[3] = 0x5000;
    c.x[4] = 44;
    c.x[5] = 0;
    assert!(matches!(
        k.dispatch(SVC_CREATE_THREAD, &mut c, &mut m),
        Err(KernelError::Handle(HandleError::Limit))
    ));
    assert_eq!(m.mapped_bytes(), bytes);
    assert_eq!(k.scheduler_stats().threads_created, 1);
    assert!(m.query(THREAD_TLS_ARENA + 4096).is_none());
    call(&mut k, &mut c, &mut m, SVC_CLOSE_HANDLE, handle);
    create(&mut k, &mut c, &mut m, 44);
    assert_eq!(k.scheduler_stats().threads_created, 2);
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, 0xffff);
    assert_eq!(c.x[0], RESULT_INVALID_HANDLE);
}

fn arbiter(k: &mut Kernel, c: &mut Cpu, m: &mut AddressSpace, svc: u16, args: [u64; 4]) -> u64 {
    c.x[..4].copy_from_slice(&args);
    k.dispatch(svc, c, m).unwrap();
    c.x[0]
}

#[test]
fn address_arbiter_rejects_bad_arguments_and_unmet_conditions_without_blocking() {
    let (mut k, mut c, mut m) = setup();
    let w = SVC_WAIT_FOR_ADDRESS;
    let s = SVC_SIGNAL_TO_ADDRESS;
    m.write_u32(0x4100, 5).unwrap();
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, w, [0x4102, 2, 5, u64::MAX]),
        RESULT_INVALID_ADDRESS
    );
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, w, [0x4100, 3, 5, u64::MAX]),
        RESULT_INVALID_ENUM_VALUE
    );
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, w, [0x9000_0000, 2, 0, u64::MAX]),
        RESULT_INVALID_CURRENT_MEMORY
    );
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, w, [0x4100, 2, 4, u64::MAX]),
        RESULT_INVALID_STATE
    );
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, w, [0x4100, 0, 5, u64::MAX]),
        RESULT_INVALID_STATE
    );
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, w, [0x4100, 2, 5, 0]),
        RESULT_TIMEOUT
    );
    // DecrementAndWaitIfLessThan decrements before the (zero) timeout fires.
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, w, [0x4100, 1, 6, 0]),
        RESULT_TIMEOUT
    );
    assert_eq!(m.read_u32(0x4100).unwrap(), 4);
    // Signal variants that compare leave memory untouched on mismatch.
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, s, [0x4100, 1, 9, 1]),
        RESULT_INVALID_STATE
    );
    assert_eq!(
        arbiter(&mut k, &mut c, &mut m, s, [0x4100, 4, 1, 1]),
        RESULT_INVALID_ENUM_VALUE
    );
    assert_eq!(m.read_u32(0x4100).unwrap(), 4);
    // With no waiters: IncrementIfEqual and ModifyByWaitingCount both add one.
    assert_eq!(arbiter(&mut k, &mut c, &mut m, s, [0x4100, 1, 4, 1]), 0);
    assert_eq!(arbiter(&mut k, &mut c, &mut m, s, [0x4100, 2, 5, 1]), 0);
    assert_eq!(m.read_u32(0x4100).unwrap(), 6);
    assert_eq!(k.scheduler_stats().blocking_waits, 0);
}

#[test]
fn address_arbiter_blocks_until_signalled_and_forgets_timed_out_waiters() {
    let (mut k, mut c, mut m) = setup();
    let child = create(&mut k, &mut c, &mut m, 44);
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, child.into());

    // Main waits for 0x4100 == 0; the child runs and signals with a count of 1.
    assert_eq!(
        arbiter(
            &mut k,
            &mut c,
            &mut m,
            SVC_WAIT_FOR_ADDRESS,
            [0x4100, 2, 0, u64::MAX]
        ),
        0
    );
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 1);
    // One waiter and count 1: SignalAndModifyByWaitingCountIfEqual stores value - 1.
    assert_eq!(
        arbiter(
            &mut k,
            &mut c,
            &mut m,
            SVC_SIGNAL_TO_ADDRESS,
            [0x4100, 2, 0, 1]
        ),
        0
    );
    assert_eq!(m.read_u32(0x4100).unwrap() as i32, -1);
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 0);
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 0);
    assert_eq!(c.x[0], 0);

    // A finite wait that expires must not count as a waiter afterwards.
    m.write_u32(0x4200, 7).unwrap();
    assert_eq!(
        arbiter(
            &mut k,
            &mut c,
            &mut m,
            SVC_WAIT_FOR_ADDRESS,
            [0x4200, 0, 8, 3]
        ),
        0
    );
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 1);
    for _ in 0..3 {
        k.instruction_completed().unwrap();
        k.prepare_execution(&mut c);
    }
    assert_eq!(k.scheduler_stats().timeouts, 1);
    assert_eq!(
        arbiter(
            &mut k,
            &mut c,
            &mut m,
            SVC_SIGNAL_TO_ADDRESS,
            [0x4200, 2, 7, 1]
        ),
        0
    );
    assert_eq!(m.read_u32(0x4200).unwrap(), 8, "no live waiters: value + 1");
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, 0);
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 0);
    assert_eq!(c.x[0], RESULT_TIMEOUT);
}

#[test]
fn busy_thread_on_one_core_does_not_starve_thread_pinned_to_another_core() {
    let (mut k, mut c, mut m) = setup();
    // Higher-priority thread pinned to core 1 while main (ideal core 0) spins.
    c.x[1] = 0x1000;
    c.x[2] = 7;
    c.x[3] = 0x5000;
    c.x[4] = 28;
    c.x[5] = 1;
    k.dispatch(SVC_CREATE_THREAD, &mut c, &mut m).unwrap();
    assert_eq!(c.x[0], 0);
    let pinned = c.x[1];
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, pinned);
    let mut ran = false;
    for _ in 0..THREAD_QUANTUM * 4 {
        k.instruction_completed().unwrap();
        k.prepare_execution(&mut c);
        if k.current_thread_id() == 1 {
            ran = true;
            break;
        }
    }
    assert!(
        ran,
        "thread pinned to core 1 never ran while core 0 was busy"
    );
}

#[test]
fn lower_priority_any_core_thread_runs_on_a_free_simulated_core() {
    let (mut k, mut c, mut m) = setup();
    // Two any-core threads; main (core 0) then blocks forever, leaving cores
    // for both. The lower-priority one must still be scheduled.
    let spawn = |k: &mut Kernel, c: &mut Cpu, m: &mut AddressSpace, prio: u64| {
        c.x[1] = 0x1000;
        c.x[2] = prio;
        c.x[3] = 0x5000;
        c.x[4] = prio;
        c.x[5] = (-2i64) as u64;
        k.dispatch(SVC_CREATE_THREAD, c, m).unwrap();
        assert_eq!(c.x[0], 0);
        let h = c.x[1];
        call(k, c, m, SVC_START_THREAD, h);
    };
    spawn(&mut k, &mut c, &mut m, 44);
    spawn(&mut k, &mut c, &mut m, 46);
    call(&mut k, &mut c, &mut m, SVC_SLEEP_THREAD, i64::MAX as u64);
    let mut seen = [false; 3];
    for _ in 0..THREAD_QUANTUM * 6 {
        k.prepare_execution(&mut c);
        seen[k.current_thread_id()] = true;
        k.instruction_completed().unwrap();
    }
    assert!(seen[1] && seen[2], "seen={seen:?}");
}

#[test]
fn a_thread_in_a_critical_section_keeps_its_core_until_it_reports_the_end() {
    let (mut k, mut c, mut m) = setup();
    c.x[1] = 0x1000;
    c.x[3] = 0x5000;
    c.x[4] = 20; // more urgent than main, on the same core
    c.x[5] = 0;
    k.dispatch(SVC_CREATE_THREAD, &mut c, &mut m).unwrap();
    let handle = c.x[1];
    let area = 0x4000;
    c.tpidrro_el0 = area;
    let turns = |k: &mut Kernel, c: &mut Cpu, m: &mut AddressSpace| {
        for _ in 0..THREAD_QUANTUM * 4 {
            k.hold_critical_thread(c, m);
            k.prepare_execution(c);
            k.instruction_completed().unwrap();
        }
        k.current_thread_id()
    };
    m.write_u16(area + 0x100, 1).unwrap();
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, handle);
    assert_eq!(turns(&mut k, &mut c, &mut m), 0);
    assert_eq!(
        m.read_u16(area + 0x102).unwrap(),
        1,
        "told that it was held"
    );
    // Leaving the section is not enough: the thread says so itself.
    m.write_u16(area + 0x100, 0).unwrap();
    assert_eq!(turns(&mut k, &mut c, &mut m), 0);
    call(&mut k, &mut c, &mut m, SVC_SYNCHRONIZE_PREEMPTION_STATE, 0);
    assert_eq!(m.read_u16(area + 0x102).unwrap(), 0);
    assert_eq!(turns(&mut k, &mut c, &mut m), 1);
}

#[test]
fn the_main_threads_handle_names_it_from_any_thread() {
    let (mut k, mut c, mut m) = setup();
    c.tpidrro_el0 = 0x4000;
    let handle = create(&mut k, &mut c, &mut m, 30);
    call(&mut k, &mut c, &mut m, SVC_START_THREAD, u64::from(handle));
    k.prepare_execution(&mut c);
    assert_eq!(k.current_thread_id(), 1);

    c.x[1] = 50;
    call(
        &mut k,
        &mut c,
        &mut m,
        SVC_SET_THREAD_PRIORITY,
        MAIN_THREAD_HANDLE,
    );
    assert_eq!(c.x[0], 0);
    for (named, expected) in [
        (MAIN_THREAD_HANDLE, 50),
        (u64::from(handle), 30),
        (u64::from(CURRENT_THREAD_HANDLE), 30),
    ] {
        c.x[1] = named;
        call(&mut k, &mut c, &mut m, SVC_GET_THREAD_PRIORITY, 0);
        assert_eq!((c.x[0], c.x[1]), (0, expected));
    }
}
