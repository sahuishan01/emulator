use emulator_gpu::*;
use emulator_memory::{Access, AddressSpace, Permissions};
const COMMAND: u64 = 0x1_0000_1000;
const DATA: u64 = 0x2_0000_0000;
const ALIAS: u64 = 0x4_0000_0000;
struct Rig {
    cpu: AddressSpace,
    gpu: GpuAddressSpace,
    queue: SubmissionQueue,
}
impl Rig {
    fn new() -> Self {
        let mut cpu = AddressSpace::with_limit(8192);
        cpu.map(0x1000, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        cpu.map(0x3000, (0..64).collect(), Permissions::READ_WRITE)
            .unwrap();
        let mut gpu = GpuAddressSpace::new(8192).unwrap();
        gpu.map(
            GpuVa(COMMAND),
            cpu.pin(0x1000, 4096, Permissions::READ).unwrap(),
        )
        .unwrap();
        gpu.map(
            GpuVa(DATA),
            cpu.pin(0x3000, 64, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
        let queue = SubmissionQueue::new(&gpu, QueueLimits::default()).unwrap();
        Self { cpu, gpu, queue }
    }
    fn submit(&mut self, methods: &[(u8, u32, u32)]) -> SubmissionId {
        let entry = self.entry(methods);
        self.queue.submit(&self.gpu, &entry).unwrap()
    }
    /// Write methods to command memory and return their GP entry bytes.
    fn entry(&mut self, methods: &[(u8, u32, u32)]) -> Vec<u8> {
        let words: Vec<u32> = methods
            .iter()
            .flat_map(|&(sub, offset, data)| {
                [0x2001_0000 | (u32::from(sub) << 13) | (offset / 4), data]
            })
            .collect();
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.cpu.write(0x1000, &bytes).unwrap();
        let entry: Vec<u8> = [
            COMMAND as u32,
            ((COMMAND >> 32) as u32) | ((words.len() as u32) << 10),
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        entry
    }
    fn execute(&mut self, id: SubmissionId) -> Result<ExecutionStats, ExecutionError> {
        self.queue
            .execute_front(&self.gpu, id, ExecutionLimits::default())
    }
    fn bytes(&self) -> Vec<u8> {
        let mut bytes = vec![0; 64];
        self.cpu.read(0x3000, &mut bytes).unwrap();
        bytes
    }
}
fn registers(sub: u8, source: u64, target: u64, length: u32) -> Vec<(u8, u32, u32)> {
    vec![
        (sub, 0, MAXWELL_DMA_COPY_A),
        (sub, 0x400, (source >> 32) as u32),
        (sub, 0x404, source as u32),
        (sub, 0x408, (target >> 32) as u32),
        (sub, 0x40c, target as u32),
        (sub, 0x418, length),
    ]
}
fn copy(sub: u8, source: u64, target: u64, length: u32) -> Vec<(u8, u32, u32)> {
    let mut methods = registers(sub, source, target, length);
    methods.push((sub, 0x300, LINEAR_DMA_LAUNCH));
    methods
}
#[test]
fn real_copy_is_cpu_visible_and_consumed_once_with_execution_time_data() {
    let mut rig = Rig::new();
    let id = rig.submit(&copy(7, DATA, DATA + 16, 8));
    // Commands are immutable snapshots; data is resolved/read when executing.
    rig.cpu.write(0x1000, &[0xff; 56]).unwrap();
    rig.cpu.write(0x3000, &[99; 8]).unwrap();
    assert_eq!(
        rig.execute(id).unwrap(),
        ExecutionStats {
            methods: 7,
            copy_launches: 1,
            copied_bytes: 8,
            ..ExecutionStats::default()
        }
    );
    assert_eq!(&rig.bytes()[16..24], &[99; 8]);
    assert_eq!(rig.queue.stats(), QueueStats::default());
    assert_eq!(rig.execute(id), Err(ExecutionError::NotFront));
}
#[test]
fn dependent_launches_observe_prior_writes_through_aliases() {
    let mut rig = Rig::new();
    rig.gpu
        .map(
            GpuVa(ALIAS),
            rig.cpu.pin(0x3000, 64, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    let mut methods = copy(0, DATA, DATA + 16, 8);
    methods.extend(copy(1, ALIAS + 16, DATA + 32, 8));
    let id = rig.submit(&methods);
    let stats = rig.execute(id).unwrap();
    assert_eq!((stats.copy_launches, stats.copied_bytes), (2, 16));
    assert_eq!(&rig.bytes()[32..40], &(0..8).collect::<Vec<_>>());
}
#[test]
fn subchannel_registers_persist_independently_and_rebind_resets() {
    let mut rig = Rig::new();
    let mut methods = registers(0, DATA, DATA + 16, 4);
    methods.extend(registers(1, DATA + 4, DATA + 32, 8));
    let id = rig.submit(&methods);
    assert_eq!(rig.execute(id).unwrap().copy_launches, 0);
    let id = rig.submit(&[(0, 0x300, LINEAR_DMA_LAUNCH), (1, 0x300, LINEAR_DMA_LAUNCH)]);
    assert_eq!(rig.execute(id).unwrap().copied_bytes, 12);
    assert_eq!(&rig.bytes()[16..20], &[0, 1, 2, 3]);
    assert_eq!(&rig.bytes()[32..40], &[4, 5, 6, 7, 8, 9, 10, 11]);
    let id = rig.submit(&[(0, 0, MAXWELL_DMA_COPY_A)]);
    rig.execute(id).unwrap();
    let id = rig.submit(&[(0, 0x300, LINEAR_DMA_LAUNCH)]);
    assert_eq!(rig.execute(id), Err(ExecutionError::UninitializedRegister));
}
#[test]
fn late_error_rolls_back_copies_binding_and_queue() {
    let mut rig = Rig::new();
    let mut methods = copy(0, DATA, DATA + 16, 8);
    methods.push((0, 0x900, 0));
    let id = rig.submit(&methods);
    let before = (rig.bytes(), rig.queue.stats());
    assert!(matches!(
        rig.execute(id),
        Err(ExecutionError::UnsupportedMethod { offset: 0x900, .. })
    ));
    assert_eq!((rig.bytes(), rig.queue.stats()), before);
    assert!(rig.execute(id).is_err());
    rig.queue.release_front(id).unwrap();
    let id = rig.submit(&[(0, 0x300, LINEAR_DMA_LAUNCH)]);
    assert_eq!(rig.execute(id), Err(ExecutionError::UnboundSubchannel(0)));
}
#[test]
fn unsupported_classes_methods_launch_flags_and_uninitialized_data_are_errors() {
    for (methods, expected) in [
        (
            vec![(0, 0, 0xc197)],
            ExecutionError::UnsupportedClass(0xc197),
        ),
        (
            vec![(0, 0, 0x1_0000 | MAXWELL_DMA_COPY_A)],
            ExecutionError::UnsupportedClass(0x1_b0b5),
        ),
        (
            vec![(0, 0, MAXWELL_DMA_COPY_A), (0, 0x400, 256)],
            ExecutionError::InvalidAddressUpper(256),
        ),
        (copy(0, DATA, DATA + 16, 0), ExecutionError::EmptyCopy),
        (
            vec![(0, 0, MAXWELL_DMA_COPY_A), (0, 0x300, LINEAR_DMA_LAUNCH)],
            ExecutionError::UninitializedRegister,
        ),
        (
            vec![(0, 0, MAXWELL_DMA_COPY_A), (0, 0x410, 8)],
            ExecutionError::UnsupportedMethod {
                subchannel: 0,
                offset: 0x410,
            },
        ),
    ] {
        let mut rig = Rig::new();
        let id = rig.submit(&methods);
        let before = (rig.bytes(), rig.queue.stats());
        assert_eq!(rig.execute(id), Err(expected));
        assert_eq!((rig.bytes(), rig.queue.stats()), before);
    }
    // Reject each unsupported field, including flush, multiline, remap,
    // physical addressing and semaphore/interrupt/cache controls.
    for flags in [
        0,
        0x181,
        0x183,
        0x102,
        0x82,
        0x182 | 4,
        0x182 | 8,
        0x182 | 32,
        0x182 | 512,
        0x182 | 1024,
        0x182 | 2048,
        0x182 | 4096,
        0x182 | 8192,
        0x182 | (1 << 20),
        0x8000_0182,
    ] {
        let mut rig = Rig::new();
        let mut methods = copy(0, DATA, DATA + 16, 8);
        methods.last_mut().unwrap().2 = flags;
        let id = rig.submit(&methods);
        assert_eq!(
            rig.execute(id),
            Err(ExecutionError::UnsupportedLaunch(flags))
        );
        assert_eq!(rig.bytes(), (0..64).collect::<Vec<_>>());
    }
}
#[test]
fn permission_gaps_and_address_overflow_fail_before_any_write() {
    for (source, target, length, access) in [
        (DATA, ALIAS, 8, Some(Access::Write)),
        (ALIAS, DATA + 16, 8, Some(Access::Read)),
        (DATA, DATA + 60, 8, None),
        ((1 << 40) - 4, DATA + 16, 8, None),
    ] {
        let mut rig = Rig::new();
        if let Some(access) = access {
            let permissions = if access == Access::Write {
                Permissions::READ
            } else {
                Permissions::NONE
            };
            rig.gpu
                .map(GpuVa(ALIAS), rig.cpu.pin(0x3000, 8, permissions).unwrap())
                .unwrap();
        }
        let id = rig.submit(&copy(0, source, target, length));
        let before = (rig.bytes(), rig.queue.stats());
        assert!(matches!(rig.execute(id), Err(ExecutionError::Memory(_))));
        assert_eq!((rig.bytes(), rig.queue.stats()), before);
    }
}
#[test]
fn overlapping_backing_is_rejected_even_across_distinct_virtual_aliases() {
    let mut rig = Rig::new();
    rig.gpu
        .map(
            GpuVa(ALIAS),
            rig.cpu.pin(0x3000, 64, Permissions::READ_WRITE).unwrap(),
        )
        .unwrap();
    for target in [DATA, DATA + 4, ALIAS, ALIAS + 4] {
        let id = rig.submit(&copy(0, DATA, target, 8));
        assert_eq!(rig.execute(id), Err(ExecutionError::OverlappingCopy));
        assert_eq!(rig.bytes(), (0..64).collect::<Vec<_>>());
        rig.queue.release_front(id).unwrap();
    }
    let id = rig.submit(&copy(0, DATA, ALIAS + 8, 8));
    rig.execute(id).unwrap();
    assert_eq!(&rig.bytes()[8..16], &[0, 1, 2, 3, 4, 5, 6, 7]);
}
#[test]
fn limits_fifo_and_address_space_ownership_prevent_execution() {
    let mut rig = Rig::new();
    let mut methods = copy(0, DATA, DATA + 16, 8);
    methods.extend(copy(1, DATA, DATA + 32, 8));
    let first = rig.submit(&methods);
    let second = rig.submit(&copy(0, DATA, DATA + 16, 8));
    let stats = rig.queue.stats();
    assert_eq!(rig.execute(second), Err(ExecutionError::NotFront));
    let other = GpuAddressSpace::new(0).unwrap();
    assert_eq!(
        rig.queue
            .execute_front(&other, first, ExecutionLimits::default()),
        Err(ExecutionError::WrongAddressSpace)
    );
    for limits in [
        ExecutionLimits {
            bytes: 15,
            launches: 2,
        },
        ExecutionLimits {
            bytes: 16,
            launches: 1,
        },
    ] {
        assert_eq!(
            rig.queue.execute_front(&rig.gpu, first, limits),
            Err(ExecutionError::Capacity)
        );
        assert_eq!(rig.queue.stats(), stats);
        assert_eq!(rig.bytes(), (0..64).collect::<Vec<_>>());
    }
    for limits in [
        ExecutionLimits {
            bytes: 0,
            launches: 1,
        },
        ExecutionLimits {
            bytes: 1,
            launches: 65,
        },
        ExecutionLimits {
            bytes: 4 * 1024 * 1024 + 1,
            launches: 1,
        },
    ] {
        assert_eq!(
            rig.queue.execute_front(&rig.gpu, first, limits),
            Err(ExecutionError::InvalidLimits)
        );
    }
    assert_eq!(rig.execute(first).unwrap().copy_launches, 2);
    rig.execute(second).unwrap();
}
#[test]
fn owned_preparation_can_cancel_or_commit_once_without_early_writes() {
    let mut rig = Rig::new();
    let id = rig.submit(&copy(0, DATA, DATA + 16, 8));
    let prepared = rig
        .queue
        .prepare_front(&rig.gpu, id, ExecutionLimits::default())
        .unwrap();
    let mut before = [0; 8];
    rig.cpu.read(0x3010, &mut before).unwrap();
    assert_eq!(before, [16, 17, 18, 19, 20, 21, 22, 23]);
    assert_eq!(prepared.stats().copied_bytes, 8);
    assert_eq!(prepared.write_ranges().map(|r| r.length).sum::<usize>(), 8);
    drop(prepared);
    rig.cpu.read(0x3010, &mut before).unwrap();
    assert_eq!(before, [16, 17, 18, 19, 20, 21, 22, 23]);
    let mut rig = Rig::new();
    let id = rig.submit(&copy(0, DATA, DATA + 16, 8));
    let prepared = rig
        .queue
        .prepare_front(&rig.gpu, id, ExecutionLimits::default())
        .unwrap();
    rig.cpu.write(0x3000, &[55; 8]).unwrap();
    let (mut queue, stats) = prepared.commit();
    assert_eq!(stats.copied_bytes, 8);
    assert_eq!(queue.stats(), QueueStats::default());
    assert_eq!(
        queue.execute_front(&rig.gpu, id, ExecutionLimits::default()),
        Err(ExecutionError::NotFront)
    );
    rig.cpu.read(0x3010, &mut before).unwrap();
    assert_eq!(before, [55; 8]);
}
#[test]
fn host_methods_run_on_any_subchannel_without_a_bound_class() {
    let mut rig = Rig::new();
    // NOP with a marker payload, L2 maintenance, FB flush and WFI on an unbound
    // subchannel, then a copy on subchannel 0 that still executes.
    let mut methods = vec![
        (6, 0x2c, 0x8000_0000),
        (6, 0x2c, 0x7000_0000),
        (0, 0x08, 0x110e),
        (3, 0x24, 0),
        (5, 0x78, 0),
        (6, 0x50, 0x1234), // SET_REFERENCE
    ];
    methods.extend(copy(0, DATA, DATA + 16, 8));
    let id = rig.submit(&methods);
    rig.execute(id).unwrap();
    assert_eq!(&rig.bytes()[16..24], &(0..8).collect::<Vec<u8>>()[..]);
}
#[test]
fn unmodelled_host_methods_fail_explicitly_and_roll_back() {
    for (sub, offset, data) in [
        (6, 0x2c, 0x4800_0000), // MEM_OP_B MMU TLB invalidate
        (2, 0x20, 0),           // non-stall interrupt
    ] {
        let mut rig = Rig::new();
        let mut methods = copy(0, DATA, DATA + 16, 8);
        methods.push((sub, offset, data));
        let id = rig.submit(&methods);
        let before = rig.bytes();
        assert_eq!(
            rig.execute(id),
            Err(ExecutionError::UnsupportedMethod {
                subchannel: sub,
                offset
            })
        );
        assert_eq!(rig.bytes(), before);
    }
}
#[test]
fn graphics_engine_classes_bind_but_unimplemented_methods_fail() {
    for class in [FERMI_TWOD_A] {
        let mut rig = Rig::new();
        let (config, trigger) = if class == FERMI_TWOD_A {
            (0x2ac, 0x8fc)
        } else {
            (0x180, 0x1b0)
        };
        let id = rig.submit(&[(2, 0, class), (2, 0x08, 0), (2, config, 1)]);
        rig.execute(id).unwrap();
        let extra = if class == FERMI_TWOD_A { 0x884 } else { 0x1ac };
        let id = rig.submit(&[(2, extra, 1)]);
        rig.execute(id).unwrap();
        let id = rig.submit(&[(2, trigger, 1)]);
        assert_eq!(
            rig.execute(id),
            Err(ExecutionError::UnsupportedMethod {
                subchannel: 2,
                offset: trigger
            })
        );
    }
}
#[test]
fn graphics_context_binds_graphics_and_copy_classes() {
    for class in [
        MAXWELL_B,
        MAXWELL_COMPUTE_B,
        KEPLER_INLINE_TO_MEMORY_B,
        FERMI_TWOD_A,
    ] {
        assert!(class_allowed(MAXWELL_B, class));
    }
    assert!(class_allowed(MAXWELL_B, MAXWELL_DMA_COPY_A));
    assert!(!class_allowed(MAXWELL_DMA_COPY_A, MAXWELL_B));
    assert!(class_allowed(MAXWELL_DMA_COPY_A, MAXWELL_DMA_COPY_A));
}
fn cb_setup(size: u32, pos: u32) -> Vec<(u8, u32, u32)> {
    vec![
        (0, 0, MAXWELL_B),
        (0, 0x2380, size),
        (0, 0x2384, (DATA >> 32) as u32),
        (0, 0x2388, DATA as u32),
        (0, 0x238c, pos),
    ]
}
#[test]
fn constant_buffer_uploads_write_memory_in_order() {
    let mut rig = Rig::new();
    let mut methods = cb_setup(64, 8);
    methods.extend([
        (0, 0x2390, 0x0403_0201),
        (0, 0x2394, 0x0807_0605),
        (0, 0x238c, 32), // non-contiguous: new run
        (0, 0x2390, 0xdead_beef),
    ]);
    let id = rig.submit(&methods);
    let stats = rig.execute(id).unwrap();
    assert_eq!(stats.constant_bytes, 12);
    let bytes = rig.bytes();
    assert_eq!(&bytes[8..16], &[1, 2, 3, 4, 5, 6, 7, 8]);
    assert_eq!(&bytes[32..36], &0xdead_beef_u32.to_le_bytes());
    assert_eq!(bytes[16], 16, "untouched bytes keep their value");
}
#[test]
fn constant_buffer_upload_errors_roll_back() {
    for (methods, expected) in [
        (
            {
                let mut m = cb_setup(8, 4);
                m.extend([(0, 0x2390, 1), (0, 0x2390, 2)]); // second word past size
                m
            },
            ExecutionError::ConstantBuffer("upload outside the constant buffer"),
        ),
        (
            vec![(0, 0, MAXWELL_B), (0, 0x2390, 1)],
            ExecutionError::ConstantBuffer("upload before CB_SIZE/ADDRESS/POS"),
        ),
    ] {
        let mut rig = Rig::new();
        let id = rig.submit(&methods);
        let before = rig.bytes();
        assert_eq!(rig.execute(id), Err(expected));
        assert_eq!(rig.bytes(), before);
    }
}
#[test]
fn unmodelled_threed_state_is_recorded_but_blocks_draws_and_clears() {
    let mut rig = Rig::new();
    let id = rig.submit(&[
        (0, 0, MAXWELL_B),
        (0, 0x32fc, 2),
        (0, 0x32f8, 7),
        (0, 0x32f8, 8),
        (0, 0x0e04, 1),
    ]);
    rig.execute(id).unwrap();
    // The state persists: a later clear trigger in another submit is refused.
    let id = rig.submit(&[(0, 0x19d0, 0x3c)]);
    assert_eq!(
        rig.execute(id),
        Err(ExecutionError::UnmodelledState {
            first: 0x32fc,
            operation: "color-clear",
            offsets: vec![0x32f8, 0x32fc],
        })
    );
}
#[test]
fn threed_action_methods_fail_explicitly() {
    for offset in [0x1b0c, 0x1614, 0x1618] {
        let mut rig = Rig::new();
        let id = rig.submit(&[(0, 0, MAXWELL_B), (0, offset, 0)]);
        assert_eq!(
            rig.execute(id),
            Err(ExecutionError::UnsupportedMethod {
                subchannel: 0,
                offset
            })
        );
    }
    // Compute records setup state (it never feeds 3D draws) and refuses a
    // LAUNCH that does not schedule anything.
    let mut rig = Rig::new();
    let id = rig.submit(&[(1, 0, MAXWELL_COMPUTE_B), (1, 0x1528, 5), (1, 0x1214, 3)]);
    rig.execute(id).unwrap();
    let id = rig.submit(&[(0, 0, MAXWELL_B), (0, 0x0e04, 1)]);
    rig.execute(id).unwrap();
    let id = rig.submit(&[(1, 0x2bc, 0)]);
    assert_eq!(
        rig.execute(id),
        Err(ExecutionError::Compute("launch-0".into()))
    );
}

fn i2m_setup(sub: u8, length: u32, count: u32, pitch: u32, offset: u64) -> Vec<(u8, u32, u32)> {
    let address = DATA + offset;
    vec![
        (sub, 0x180, length),
        (sub, 0x184, count),
        (sub, 0x188, (address >> 32) as u32),
        (sub, 0x18c, address as u32),
        (sub, 0x190, pitch),
    ]
}
#[test]
fn inline_to_memory_writes_pitch_lines_from_3d_and_i2m_classes() {
    // 3D class: two 3-byte lines, pitch 8, at DATA+4.
    let mut rig = Rig::new();
    let mut methods = vec![(0, 0, MAXWELL_B)];
    methods.extend(i2m_setup(0, 3, 2, 8, 4));
    methods.extend([
        (0, 0x1b0, 1),
        (0, 0x1b4, 0x0403_0201),
        (0, 0x1b4, 0x0000_0605),
    ]);
    let id = rig.submit(&methods);
    let stats = rig.execute(id).unwrap();
    assert_eq!(stats.inline_bytes, 6);
    let bytes = rig.bytes();
    assert_eq!(&bytes[4..8], &[1, 2, 3, 7]);
    assert_eq!(&bytes[12..16], &[4, 5, 6, 15]);
    // I2M class, flush-only completion, one partial-word line.
    let mut rig = Rig::new();
    let mut methods = vec![(2, 0, KEPLER_INLINE_TO_MEMORY_B)];
    // Single line: PITCH_OUT never written.
    methods.extend(
        i2m_setup(2, 5, 1, 0, 32)
            .into_iter()
            .filter(|m| m.1 != 0x190),
    );
    methods.extend([
        (2, 0x1b0, 0x1051),
        (2, 0x1b4, 0xaabb_ccdd),
        (2, 0x1b4, 0xee),
    ]);
    let id = rig.submit(&methods);
    rig.execute(id).unwrap();
    assert_eq!(&rig.bytes()[32..38], &[0xdd, 0xcc, 0xbb, 0xaa, 0xee, 37]);
}
#[test]
fn inline_to_memory_failures_are_explicit() {
    let cases: Vec<(Vec<(u8, u32, u32)>, ExecutionError)> = vec![
        (
            [i2m_setup(2, 4, 1, 0, 0), vec![(2, 0x1b0, 0)]].concat(),
            ExecutionError::InlineToMemory("block-linear destination"),
        ),
        (
            [i2m_setup(2, 4, 1, 0, 0), vec![(2, 0x1b0, 0x21)]].concat(),
            ExecutionError::InlineToMemory("semaphore completion"),
        ),
        (
            [i2m_setup(2, 8, 1, 0, 0), vec![(2, 0x1b0, 1), (2, 0x1b4, 1)]].concat(),
            ExecutionError::InlineToMemory("launch data incomplete"),
        ),
        (
            [i2m_setup(2, 4, 1, 0, 0), vec![(2, 0x1b0, 0x3)]].concat(),
            ExecutionError::InlineToMemoryLaunch(0x3),
        ),
        (
            vec![(2, 0x1b4, 1)],
            ExecutionError::InlineToMemory("data without launch"),
        ),
        (
            [i2m_setup(2, 8, 1, 0, 0), vec![(2, 0x1b0, 1), (2, 0x18c, 0)]].concat(),
            ExecutionError::InlineToMemory("launch data incomplete"),
        ),
    ];
    for (methods, expected) in cases {
        let mut rig = Rig::new();
        let mut all = vec![(2, 0, KEPLER_INLINE_TO_MEMORY_B)];
        all.extend(methods);
        let id = rig.submit(&all);
        let before = rig.bytes();
        assert_eq!(rig.execute(id), Err(expected));
        assert_eq!(rig.bytes(), before);
    }
}

fn semaphore(offset: u64, payload: u32, operation: u32) -> Vec<(u8, u32, u32)> {
    let address = DATA + offset;
    vec![
        (6, 0x10, (address >> 32) as u32),
        (6, 0x14, address as u32),
        (6, 0x18, payload),
        (6, 0x1c, operation),
    ]
}
#[test]
fn host_semaphore_release_then_acquire_in_order() {
    let mut rig = Rig::new();
    let mut methods = semaphore(8, 0x1234_5678, 2 | 1 << 24 | 1 << 20);
    methods.extend(semaphore(8, 0x1234_5678, 1)); // equal
    methods.extend(semaphore(8, 0x1234_0000, 4)); // geq
    methods.extend(semaphore(8, 0x8, 8 | 1 << 12)); // and
    let id = rig.submit(&methods);
    let stats = rig.execute(id).unwrap();
    assert_eq!((stats.semaphore_releases, stats.semaphore_acquires), (1, 3));
    assert_eq!(&rig.bytes()[8..12], &0x1234_5678_u32.to_le_bytes());
}
#[test]
fn host_semaphore_failures_are_explicit_and_roll_back() {
    let cases = [
        (
            semaphore(0, 0, 2),
            ExecutionError::Semaphore("16-byte release needs a GPU timestamp"),
        ),
        (
            semaphore(0, 99, 1),
            ExecutionError::SemaphoreAcquire {
                address: DATA,
                value: 0x0302_0100,
                payload: 99,
            },
        ),
        (
            semaphore(0, 0, 16 | 1 << 24),
            ExecutionError::SemaphoreOperation(16 | 1 << 24),
        ),
        (
            semaphore(0, 0, 2 | 1 << 2 << 24),
            ExecutionError::SemaphoreOperation(2 | 1 << 26),
        ),
    ];
    for (tail, expected) in cases {
        let mut rig = Rig::new();
        let mut methods = semaphore(16, 7, 2 | 1 << 24); // earlier release is rolled back
        methods.extend(tail);
        let id = rig.submit(&methods);
        let before = rig.bytes();
        assert_eq!(rig.execute(id), Err(expected));
        assert_eq!(rig.bytes(), before);
    }
}
#[test]
fn host_semaphore_operation_needs_address_and_payload() {
    let mut rig = Rig::new();
    let id = rig.submit(&[(6, 0x1c, 2)]);
    assert_eq!(
        rig.execute(id),
        Err(ExecutionError::Semaphore(
            "operation before address/payload"
        ))
    );
}
#[test]
fn syncpoint_increments_are_reported_and_waits_fail() {
    let mut rig = Rig::new();
    let entry = rig.entry(&[
        (0, 0x70, 0),
        (0, 0x74, 0x0501),
        (3, 0x74, 0x0511), // wait switch bit with increment
        (0, 0x74, 0x0701),
    ]);
    let (_, work) = ChannelProcessor::default()
        .prepare(&rig.gpu, &entry)
        .unwrap();
    assert_eq!(work.syncpoint_increments(), &[5, 5, 7]);
    for (data, expected) in [
        (0x0500, ExecutionError::SyncpointOperation(0x0500)), // wait
        (
            0x2_0001 << 12,
            ExecutionError::SyncpointOperation(0x2_0001 << 12),
        ),
        (0x0503, ExecutionError::SyncpointOperation(0x0503)),
    ] {
        let mut rig = Rig::new();
        let id = rig.submit(&[(0, 0x74, data)]);
        assert_eq!(rig.execute(id), Err(expected));
    }
}
#[test]
fn timestamped_semaphore_release_writes_payload_and_gpu_time() {
    let mut rig = Rig::new();
    let entry = rig.entry(&semaphore(16, 0xabcd, 2));
    let (_, work) = ChannelProcessor::default()
        .prepare_at(&rig.gpu, &entry, None, Some(0x1122_3344_5566_7788))
        .unwrap();
    work.commit();
    let bytes = rig.bytes();
    assert_eq!(&bytes[16..20], &0xabcd_u32.to_le_bytes());
    assert_eq!(&bytes[20..24], &[0; 4]);
    assert_eq!(&bytes[24..32], &0x1122_3344_5566_7788_u64.to_le_bytes());
    // Misaligned 16-byte releases fail.
    let entry = rig.entry(&semaphore(8, 1, 2));
    let error = ChannelProcessor::default()
        .prepare_at(&rig.gpu, &entry, None, Some(1))
        .unwrap_err();
    assert!(error.contains("16-byte release misaligned"), "{error}");
}

#[test]
fn report_release_is_transactional_and_respects_structure_size() {
    let mut rig = Rig::new();
    let mut m = vec![
        (0, 0, MAXWELL_B),
        (0, 0x1b00, 2),
        (0, 0x1b04, 16),
        (0, 0x1b08, 99),
        (0, 0x1b0c, 0x1000f010),
    ];
    let before = rig.bytes();
    let processor = ChannelProcessor::default();
    for unsupported in [1, 2, 3, 8, 1 << 20, 1 << 23, 0x3000] {
        let mut bad = m.clone();
        bad.push((0, 0x1b0c, unsupported));
        let entry = rig.entry(&bad);
        assert!(processor
            .prepare_at(&rig.gpu, &entry, None, Some(42))
            .is_err());
        assert_eq!(rig.bytes(), before);
    }
    m.extend([(0, 0x1b04, 32), (0, 0x1b08, 88), (0, 0x1b0c, 0x10)]);
    let entry = rig.entry(&m);
    let (_, work) = processor
        .prepare_at(&rig.gpu, &entry, None, Some(42))
        .unwrap();
    assert_eq!(work.stats().semaphore_releases, 2);
    assert_eq!(rig.bytes(), before);
    work.commit();
    let mut expected = before;
    expected[16..20].copy_from_slice(&99u32.to_le_bytes());
    expected[32..40].copy_from_slice(&88u64.to_le_bytes());
    expected[40..48].copy_from_slice(&42u64.to_le_bytes());
    assert_eq!(rig.bytes(), expected);

    // A report without a counter stamps the time, in experiments only.
    m.push((0, 0x1b0c, 0xf002));
    let entry = rig.entry(&m);
    let prepare = |time| processor.prepare_at(&rig.gpu, &entry, None, time);
    assert!(prepare(Some(43)).is_err());
    experimental_layered(|| {
        assert!(prepare(None).is_err());
        prepare(Some(43)).unwrap().1.commit();
    });
    expected[32..40].fill(0);
    expected[40..48].copy_from_slice(&43u64.to_le_bytes());
    assert_eq!(rig.bytes(), expected);
    // The one-word form carries no timestamp, so it stays refused.
    m.push((0, 0x1b0c, 0x1000_f002));
    let entry = rig.entry(&m);
    experimental_layered(|| {
        assert!(processor
            .prepare_at(&rig.gpu, &entry, None, Some(44))
            .is_err());
    });
    assert_eq!(rig.bytes(), expected);
}

#[test]
fn compute_reports_release_in_order_and_refuse_what_is_not_modelled() {
    let mut rig = Rig::new();
    let mut m = vec![
        (1, 0, MAXWELL_COMPUTE_B),
        (1, 0x1b00, 2),
        (1, 0x1b04, 16),
        (1, 0x1b08, 99),
        (1, 0x1b0c, 1 << 28 | 4),
    ];
    let before = rig.bytes();
    let processor = ChannelProcessor::default();
    // Operations, a reduction, waking the host and unknown bits.
    for unsupported in [1, 2, 3, 8, 1 << 9, 1 << 17, 1 << 20, 1 << 29] {
        let mut bad = m.clone();
        bad.push((1, 0x1b0c, unsupported));
        let entry = rig.entry(&bad);
        let prepared = processor.prepare_at(&rig.gpu, &entry, None, Some(42));
        assert!(prepared.is_err());
        assert_eq!(rig.bytes(), before);
    }
    for (offset, bad) in [(0x1b00, 256), (0x1b04, 18), (0x1b04, 20)] {
        let mut bad_address = m.clone();
        bad_address.extend([(1, offset, bad), (1, 0x1b0c, 0)]);
        let entry = rig.entry(&bad_address);
        let prepared = processor.prepare_at(&rig.gpu, &entry, None, Some(42));
        assert!(prepared.is_err(), "{offset:x} {bad}");
    }
    // Each engine has registers of its own.
    let other = [
        (0, 0, MAXWELL_B),
        (0, 0x1b00, 2),
        (0, 0x1b04, 16),
        (0, 0x1b08, 1),
        (1, 0, MAXWELL_COMPUTE_B),
        (1, 0x1b0c, 0),
    ];
    let entry = rig.entry(&other);
    let prepared = processor.prepare_at(&rig.gpu, &entry, None, Some(42));
    assert!(prepared.is_err());

    m.extend([(1, 0x1b04, 32), (1, 0x1b08, 88), (1, 0x1b0c, 0)]);
    let entry = rig.entry(&m);
    assert!(processor.prepare_at(&rig.gpu, &entry, None, None).is_err());
    let (_, work) = processor
        .prepare_at(&rig.gpu, &entry, None, Some(42))
        .unwrap();
    assert_eq!(work.stats().semaphore_releases, 2);
    assert_eq!(rig.bytes(), before);
    work.commit();
    let mut expected = before;
    expected[16..20].copy_from_slice(&99u32.to_le_bytes());
    expected[32..40].copy_from_slice(&88u64.to_le_bytes());
    expected[40..48].copy_from_slice(&42u64.to_le_bytes());
    assert_eq!(rig.bytes(), expected);
}

#[test]
fn surface_decompression_changes_nothing_and_checks_its_fields() {
    for (offset, data, plain) in [
        (0x2e0, 0, true),
        (0x2e0, 0x000f_fff7, true),
        (0x2e0, 8, false),
        (0x2e0, 1 << 20, false),
        (0x11fc, 0x11, true),
        (0x11fc, 2, false),
    ] {
        let mut rig = Rig::new();
        let before = rig.bytes();
        let id = rig.submit(&[(0, 0, MAXWELL_B), (0, offset, data)]);
        rig.execute(id).unwrap();
        assert_eq!(rig.bytes(), before);
        // Reserved bits stay recorded as state the clear cannot honour.
        let id = rig.submit(&[(0, 0x19d0, 0x3c)]);
        let refused = matches!(
            rig.execute(id),
            Err(ExecutionError::UnmodelledState { first, .. }) if first == offset
        );
        assert_eq!(refused, !plain, "{offset:#x}={data:#x}");
    }
}

#[test]
fn depth_bias_values_are_inert_until_the_offset_is_enabled() {
    let values = [
        (0, 0, MAXWELL_B),
        (0, 0x156c, 1f32.to_bits()),
        (0, 0x15bc, 2f32.to_bits()),
        (0, 0x187c, 0),
    ];
    let mut rig = Rig::new();
    let id = rig.submit(&values);
    rig.execute(id).unwrap();
    // Neither a clear nor a draw reports them as state it cannot honour.
    for trigger in [(0, 0x19d0, 0x3c), (0, 0x1214, 0x4003_0000)] {
        for enabled in [false, true] {
            let mut rig = Rig::new();
            let mut m = values.to_vec();
            m.push((0, 0xdc8, u32::from(enabled)));
            m.push(trigger);
            let id = rig.submit(&m);
            let error = format!("{:?}", rig.execute(id).unwrap_err());
            assert!(
                !error.contains("5488") && !error.contains("5564"),
                "{error}"
            );
            assert_eq!(
                error.contains(&0xdc8.to_string()),
                enabled && trigger.1 == 0x1214,
                "{error}"
            );
        }
    }
}

#[test]
fn headless_channel_budget_remains_bounded_and_atomic() {
    let mut rig = Rig::new();
    let mut stream = registers(0, DATA, DATA + 16, 8);
    stream.extend([(0, 0x300, LINEAR_DMA_LAUNCH); 65]);
    let entry = rig.entry(&stream);
    let processor = ChannelProcessor::default();
    assert!(processor.prepare(&rig.gpu, &entry).is_err());
    experimental_layered(|| {
        let (_, work) = processor.prepare(&rig.gpu, &entry).unwrap();
        assert_eq!(work.stats().copy_launches, 65);
        drop(work);
        let too_many = entry.repeat(127);
        assert!(processor.prepare(&rig.gpu, &too_many).is_err());
        assert_eq!(rig.bytes(), (0..64).collect::<Vec<_>>());
    });
    let entry = rig.entry(&stream[..71]);
    assert!(processor.prepare(&rig.gpu, &entry).is_err());
}

#[test]
fn b197_completion_points_keep_channel_order_and_reject_reserved_bits() {
    let mut rig = Rig::new();
    let entry = rig.entry(&[
        (0, 0, MAXWELL_B),
        (0, 0x2c8, 0xfff),
        (0, 0x74, 0x501),
        (0, 0x2c8, 0x110009),
    ]);
    let (_, work) = ChannelProcessor::default()
        .prepare(&rig.gpu, &entry)
        .unwrap();
    assert_eq!(work.syncpoint_increments(), &[4095, 5, 9]);
    for bit in 12..32 {
        if matches!(bit, 16 | 20) {
            continue;
        }
        let mut rig = Rig::new();
        let data = 1 << bit;
        let id = rig.submit(&[(0, 0, MAXWELL_B), (0, 0x2c8, 1), (0, 0x2c8, data)]);
        assert_eq!(
            rig.execute(id),
            Err(ExecutionError::SyncpointOperation(data))
        );
    }
}

#[cfg(feature = "replay-submit")]
#[test]
fn replay_prepares_but_only_the_original_commits() {
    // A chain where prematurely committing a trial would change the next
    // trial's source. On commit the original first block is copied exactly once.
    let mut rig = Rig::new();
    let mut writes = copy(0, DATA + 8, DATA + 16, 8);
    writes.extend(copy(0, DATA, DATA + 8, 8));
    let id = rig.submit(&writes);
    let before = rig.bytes();
    let starts = || render_times().get("prepare-submit").map_or(0, |v| v.1);
    let first = starts();
    replay::arm(0);
    let work = rig
        .queue
        .prepare_front(&rig.gpu, id, ExecutionLimits::default())
        .unwrap();
    let report = replay::finish().unwrap().unwrap();
    assert_eq!(report.draws, 0);
    assert!(report.median <= report.slowest);
    assert!(replay::finish().is_none());
    assert_eq!(starts() - first, 1);
    let mut bytes = [0; 24];
    rig.cpu.read(0x3000, &mut bytes).unwrap();
    assert_eq!(bytes, before[..24]);
    let (mut queue, stats) = work.commit();
    assert_eq!(stats.copy_launches, 2);
    rig.cpu.read(0x3000, &mut bytes).unwrap();
    assert_eq!(bytes[8..], before[..16]);
    assert_eq!(
        queue.execute_front(&rig.gpu, id, ExecutionLimits::default()),
        Err(ExecutionError::NotFront)
    );
}

#[cfg(feature = "replay-submit")]
#[test]
fn replay_ignores_small_and_rejected_batches() {
    replay::arm(1);
    let mut rig = Rig::new();
    let id = rig.submit(&copy(0, DATA, DATA + 16, 8));
    let before = rig.bytes();
    drop(
        rig.queue
            .prepare_front(&rig.gpu, id, ExecutionLimits::default())
            .unwrap(),
    );
    assert!(replay::finish().is_none());
    let mut actual = [0; 24];
    rig.cpu.read(0x3000, &mut actual).unwrap();
    assert_eq!(actual, before[..24]);
    replay::arm(0);
    let mut bad = Rig::new();
    let id = bad.submit(&copy(0, DATA, DATA + 16, 8));
    let limits = ExecutionLimits {
        bytes: 4,
        launches: 1,
    };
    assert!(bad.queue.prepare_front(&bad.gpu, id, limits).is_err());
    assert!(replay::finish().is_none());
}
