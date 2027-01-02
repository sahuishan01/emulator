//! Compute launches through the command stream, with programs written by hand.
use emulator_gpu::*;
use emulator_memory::{AddressSpace, Permissions};

const COMMAND: u64 = 0x1_0000_0000;
const DATA: u64 = 0x2_0000_0000;
const ALIAS: u64 = 0x4_0000_0000;
const CPU_DATA: u64 = 0x10000;
const SIZE: usize = 0x5000;
// Places in the data mapping.
const PROGRAM: usize = 0x1000;
const DESCRIPTOR: usize = 0x2000;
const CONSTANTS: usize = 0x3000;
const SOURCE: usize = 0x4000;

const PT: u64 = 7 << 16;
const EXIT: u64 = 0xe300_0000_0007_000f;
const COMPUTE: u32 = 0xb1c0;

struct Rig {
    cpu: AddressSpace,
    gpu: GpuAddressSpace,
    queue: SubmissionQueue,
}
impl Rig {
    fn new() -> Self {
        let mut cpu = AddressSpace::with_limit(1 << 20);
        cpu.map(0x1000, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        cpu.map(CPU_DATA, vec![0; SIZE], Permissions::READ_WRITE)
            .unwrap();
        let mut gpu = GpuAddressSpace::new(1 << 20).unwrap();
        let command = cpu.pin(0x1000, 4096, Permissions::READ).unwrap();
        gpu.map(GpuVa(COMMAND), command).unwrap();
        for at in [DATA, ALIAS] {
            let data = cpu.pin(CPU_DATA, SIZE, Permissions::READ_WRITE).unwrap();
            gpu.map(GpuVa(at), data).unwrap();
        }
        let queue = SubmissionQueue::new(&gpu, QueueLimits::default()).unwrap();
        let mut rig = Self { cpu, gpu, queue };
        rig.words(DESCRIPTOR, &descriptor());
        rig.program(&fill());
        // Where the program writes, and what it adds.
        rig.words(CONSTANTS, &[DATA as u32, (DATA >> 32) as u32, 100]);
        rig
    }
    fn words(&mut self, at: usize, words: &[u32]) {
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.cpu.write(CPU_DATA + at as u64, &bytes).unwrap();
    }
    fn program(&mut self, words: &[u64]) {
        let mut out: Vec<u32> = vec![];
        for chunk in words.chunks(3) {
            out.extend([0, 0]);
            for i in 0..3 {
                let word = chunk.get(i).copied().unwrap_or(0);
                out.extend([word as u32, (word >> 32) as u32]);
            }
        }
        self.words(PROGRAM, &out);
    }
    fn read(&self, at: usize, count: usize) -> Vec<u32> {
        let mut bytes = vec![0; count * 4];
        self.cpu.read(CPU_DATA + at as u64, &mut bytes).unwrap();
        bytes
            .chunks_exact(4)
            .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
            .collect()
    }
    fn execute(&mut self, methods: &[(u32, u32)]) -> Result<ExecutionStats, ExecutionError> {
        let words: Vec<u32> = methods
            .iter()
            .flat_map(|&(offset, data)| [0x2001_0000 | 1 << 13 | offset / 4, data])
            .collect();
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        self.cpu.write(0x1000, &bytes).unwrap();
        let entry: Vec<u8> = [
            COMMAND as u32,
            (COMMAND >> 32) as u32 | (words.len() as u32) << 10,
        ]
        .into_iter()
        .flat_map(u32::to_le_bytes)
        .collect();
        let id = self.queue.submit(&self.gpu, &entry).unwrap();
        self.queue
            .execute_front(&self.gpu, id, ExecutionLimits::default())
    }
    fn refusal(&mut self, methods: &[(u32, u32)]) -> String {
        let before = self.read(0, SIZE / 4);
        let result = self.execute(methods);
        assert_eq!(self.read(0, SIZE / 4), before, "a refusal changes nothing");
        match result {
            Err(ExecutionError::Compute(reason)) => reason,
            other => panic!("not a refused launch: {other:?}"),
        }
    }
}

/// Two groups of 40 threads, a program at 0x1000 of the region, constants in
/// bank 0.
fn descriptor() -> [u32; 64] {
    let mut w = [0; 64];
    w[8] = PROGRAM as u32;
    w[12] = 2;
    w[13] = 1 | 1 << 16;
    w[18] = 0x17 | 40 << 16;
    w[19] = 1 | 1 << 16;
    w[20] = 1;
    let constants = DATA + CONSTANTS as u64;
    w[29] = constants as u32;
    w[30] = (constants >> 32) as u32 | 256 << 15;
    w
}
fn launch() -> Vec<(u32, u32)> {
    vec![
        (0, COMPUTE),
        (0x1608, (DATA >> 32) as u32),
        (0x160c, DATA as u32),
        (0x2b4, ((DATA + DESCRIPTOR as u64) >> 8) as u32),
        (0x2bc, 3),
    ]
}
fn s2r(d: u64, register: u64) -> u64 {
    0xf0c8 << 48 | register << 20 | PT | d
}
fn constant(d: u64, word: u64) -> u64 {
    0x4c98 << 48 | 0xf << 39 | word << 20 | PT | d
}
/// d = (a << shift) + b
fn scaled(d: u64, a: u64, shift: u64, b: u64) -> u64 {
    0x5c18 << 48 | shift << 39 | b << 20 | PT | a << 8 | d
}
fn store(value: u64, a: u64) -> u64 {
    0xeedc << 48 | 1 << 45 | PT | a << 8 | value
}
fn load(d: u64, a: u64) -> u64 {
    0xeed4 << 48 | 1 << 45 | PT | a << 8 | d
}
fn atomic_add(a: u64, value: u64) -> u64 {
    0xed00 << 48 | 1 << 48 | value << 20 | PT | a << 8 | 255
}
/// Word n = n + constant 2, for n = thread + 40 * group.
fn fill() -> Vec<u64> {
    vec![
        s2r(0, 0x21),
        s2r(1, 0x25),
        scaled(0, 1, 3, 0),
        scaled(0, 1, 5, 0),
        constant(2, 0),
        constant(3, 1),
        constant(4, 2),
        scaled(2, 0, 2, 2),
        scaled(4, 0, 0, 4),
        store(4, 2),
        EXIT,
    ]
}
/// Every thread adds constant 2 to the word at constant 0.
fn count() -> Vec<u64> {
    vec![
        constant(2, 0),
        constant(3, 1),
        constant(4, 2),
        atomic_add(2, 4),
        EXIT,
    ]
}

#[test]
fn a_launch_runs_all_groups_and_writes_only_what_they_store() {
    let mut rig = Rig::new();
    rig.words(80 * 4, &[7; 4]);
    let stats = rig.execute(&launch()).unwrap();
    assert_eq!(stats.compute_launches, 1);
    assert_eq!(stats.inline_bytes, 320);
    let expected: Vec<u32> = (100..180).chain([7; 4]).collect();
    assert_eq!(rig.read(0, 84), expected);
}

#[test]
fn launches_see_each_other_and_earlier_commands() {
    let mut rig = Rig::new();
    rig.program(&count());
    // An upload in the same submission changes the constant first.
    let mut methods = launch();
    let upload = DATA + CONSTANTS as u64 + 8;
    methods.splice(
        1..1,
        [
            (0x180, 4),
            (0x184, 1),
            (0x188, (upload >> 32) as u32),
            (0x18c, upload as u32),
            (0x190, 4),
            (0x1b0, 0x11),
            (0x1b4, 5),
        ],
    );
    methods.push((0x2bc, 3));
    let stats = rig.execute(&methods).unwrap();
    assert_eq!(stats.compute_launches, 2);
    assert_eq!(rig.read(0, 2), [2 * 80 * 5, 0]);
    // Registers stay for the next submission.
    rig.execute(&[(0x2bc, 3)]).unwrap();
    assert_eq!(rig.read(0, 1), [3 * 80 * 5]);
}

#[test]
fn a_changed_program_at_the_same_place_is_noticed() {
    let mut rig = Rig::new();
    rig.execute(&launch()).unwrap();
    rig.words(0, &[0]);
    rig.program(&count());
    rig.execute(&[(0x2bc, 3)]).unwrap();
    assert_eq!(rig.read(0, 1), [80 * 100]);
}

#[test]
fn an_empty_grid_does_nothing() {
    let mut rig = Rig::new();
    let mut w = descriptor();
    w[12] = 0;
    rig.words(DESCRIPTOR, &w);
    let stats = rig.execute(&launch()).unwrap();
    assert_eq!((stats.compute_launches, stats.inline_bytes), (1, 0));
}

#[test]
fn unmodelled_descriptors_are_refused() {
    let cases: [(usize, u32, &str); 8] = [
        (6, 1 << 8, "descriptor-chain-100"),
        (6, 1 << 10, "descriptor-chain-400"),
        (6, 1 << 13, "descriptor-chain-2000"),
        (11, 1 << 27, "descriptor-mode-8000000"),
        (12, 1 << 17, "grid-size"),
        (18, 0x16 | 1 << 16, "descriptor-version-16"),
        (18, 0x17, "group-size"),
        (18, 0x17 | 2000 << 16, "group-size"),
    ];
    for (word, value, reason) in cases {
        let mut rig = Rig::new();
        let mut w = descriptor();
        w[word] = value;
        rig.words(DESCRIPTOR, &w);
        assert_eq!(rig.refusal(&launch()), reason);
    }
    for (index, reason) in [(3, "no-descriptor"), (1, "program-region")] {
        let mut methods = launch();
        methods.remove(index);
        assert_eq!(Rig::new().refusal(&methods), reason);
    }
    let mut methods = launch();
    methods[4].1 = 1;
    assert_eq!(Rig::new().refusal(&methods), "launch-1");
}

#[test]
fn a_failing_thread_takes_back_the_whole_submission() {
    // The second launch leaves the mapping with its last thread.
    let mut rig = Rig::new();
    let mut methods = launch();
    let upload = DATA + CONSTANTS as u64;
    methods.extend([
        (0x180, 4),
        (0x184, 1),
        (0x188, (upload >> 32) as u32),
        (0x18c, upload as u32),
        (0x190, 4),
        (0x1b0, 0x11),
        (0x1b4, SIZE as u32 - 79 * 4),
        (0x2bc, 3),
    ]);
    let reason = rig.refusal(&methods);
    assert!(reason.starts_with("memory Unmapped"), "{reason}");
    // A bank that the descriptor does not bind.
    let mut rig = Rig::new();
    let mut w = descriptor();
    w[20] = 0;
    rig.words(DESCRIPTOR, &w);
    let reason = rig.refusal(&launch());
    assert!(reason.contains("Constant"), "{reason}");
}

#[test]
fn memory_without_a_defined_order_is_refused() {
    // The program overwrites its own constants.
    let mut rig = Rig::new();
    rig.words(CONSTANTS, &[(DATA as usize + CONSTANTS) as u32]);
    assert_eq!(rig.refusal(&launch()), "input-overwritten");
    // Next to them, in the same page, is fine.
    let mut rig = Rig::new();
    rig.words(CONSTANTS, &[(DATA as usize + CONSTANTS + 256) as u32]);
    rig.execute(&launch()).unwrap();
    assert_eq!(rig.read(CONSTANTS + 256, 2), [100, 101]);
    // It stores at one address what it loads at another.
    let mut rig = Rig::new();
    rig.words(CONSTANTS, &[DATA as u32 + SOURCE as u32]);
    let alias = (ALIAS >> 32) as u32;
    rig.words(CONSTANTS + 12, &[SOURCE as u32, alias]);
    rig.program(&[
        constant(2, 0),
        constant(3, 1),
        constant(4, 3),
        constant(5, 4),
        load(6, 4),
        store(6, 2),
        EXIT,
    ]);
    assert_eq!(rig.refusal(&launch()), "global-alias");
}

/// One thread stores the red it samples at level zero. Every slice, layer or
/// face is a single block of eight by eight texels with a red of its own.
#[test]
fn launches_sample_volumes_arrays_and_cubes() {
    const IMAGE: usize = 0x4000;
    const HEADERS: usize = 0x3800;
    const SAMPLERS: usize = 0x3900;
    let tex = |kind: u64| {
        0xc038 << 48 | 1 << 55 | 5 << 36 | 1 << 31 | kind << 28 | 0xff << 20 | PT | 4 << 8
    };
    // The third component of four texels, of which the first is kept.
    let gather = 0xc838 << 48 | 2 << 56 | 5 << 36 | 1 << 31 | 2 << 28 | 0xff << 20 | PT | 4 << 8;
    let layer = f32::from_bits;
    // Kind of view, instruction, place, slices, slice that is found.
    let cases = [
        (2, tex(4), [0.5, 0.5, 0.25], 2, Some(0)),
        (2, tex(4), [0.5, 0.5, 0.75], 2, Some(1)),
        // With a bias, which has no other level to choose.
        (
            2,
            tex(4) ^ 3 << 55 ^ 0xfa << 20,
            [0.5, 0.5, 0.75],
            2,
            Some(1),
        ),
        (5, tex(3), [layer(0), 0.5, 0.5], 3, Some(0)),
        (5, tex(3), [layer(2), 0.5, 0.5], 3, Some(2)),
        (3, tex(6), [1., 0.1, 0.1], 1, Some(0)),
        (3, tex(6), [0.1, -1., 0.1], 1, Some(3)),
        (3, tex(6), [0.1, 0.1, -1.], 1, Some(5)),
        (1, gather, [0.5, 0.5, 0.], 1, Some(0)),
        // Not a volume.
        (1, tex(4), [0.5, 0.5, 0.25], 1, None),
    ];
    for (kind, sample, place, slices, found) in cases {
        let mut rig = Rig::new();
        let image = DATA + IMAGE as u64;
        let header = [
            8 | 0o2222 << 7 | 0o5432 << 19,
            image as u32,
            3 << 21 | (image >> 32) as u32,
            0,
            7 << 29 | kind << 23 | 7,
            1 << 31 | (slices - 1) << 16 | 7,
            0,
            0,
        ];
        rig.words(HEADERS, &header);
        rig.words(SAMPLERS, &[2 | 2 << 3 | 2 << 6, 1 | 1 << 4 | 1 << 6]);
        for slice in 0..6 {
            let value = 40 * (slice as u32 + 1);
            rig.words(
                IMAGE + 512 * slice,
                &[0xff00_0000 | value << 16 | value; 128],
            );
        }
        let [u, v, w] = place.map(f32::to_bits);
        rig.words(CONSTANTS, &[DATA as u32, (DATA >> 32) as u32, u, v, w, 0]);
        let mut code = vec![constant(2, 0), constant(3, 1)];
        code.extend((0..3).map(|i| constant(4 + i, 2 + i)));
        code.extend([sample, store(0, 2), EXIT]);
        rig.program(&code);
        let mut w = descriptor();
        w[12] = 1;
        w[13] = 1 | 1 << 16;
        w[18] = 0x17 | 1 << 16;
        rig.words(DESCRIPTOR, &w);
        let mut methods = launch();
        let [headers, samplers] = [HEADERS, SAMPLERS].map(|at| (DATA + at as u64) as u32);
        let high = (DATA >> 32) as u32;
        let registers = [
            (0x155c, high),
            (0x1560, samplers),
            (0x1564, 0),
            (0x1574, high),
            (0x1578, headers),
            (0x157c, 0),
            (0x2608, 0),
        ];
        methods.splice(1..1, registers);
        let Some(slice) = found else {
            let why = rig.refusal(&methods);
            assert!(why.starts_with("sample-volume: execution Texture"), "{why}");
            continue;
        };
        rig.execute(&methods).unwrap();
        let red = f32::from_bits(rig.read(0, 1)[0]);
        let expected = 40. * (slice as f32 + 1.) / 255.;
        assert!((red - expected).abs() < 1e-3, "{kind} {place:?}: {red}");
    }
}
