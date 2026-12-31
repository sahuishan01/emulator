//! Integrated protocol cases run the actual kernel/NV stack with owned fixtures.
//! These are host API regressions, separate from the A64 guest suite.
use crate::{
    nvas::BIND_CHANNEL,
    nvchannel::{ALLOC_CONTEXT, ALLOC_FIFO, SET_ERROR_NOTIFIER, SET_NVMAP, SYNC_READ, SYNC_WAIT},
    NvDriver,
};
use emulator_a64::Cpu;
use emulator_ipc::Request;
use emulator_kernel::{
    service::{Service, ServiceContext, ServiceError, ServiceReply},
    Kernel, KernelError, CURRENT_PROCESS_HANDLE, SVC_CLOSE_HANDLE, SVC_CONNECT_TO_NAMED_PORT,
    SVC_CREATE_TRANSFER_MEMORY, SVC_EXIT_PROCESS, SVC_SEND_SYNC_REQUEST,
};
use emulator_memory::{AddressSpace, Permissions};
use std::panic::{catch_unwind, AssertUnwindSafe};

const INIT: u32 = 0x40284109;
const MAP: u32 = 0xc0284106;
const SUBMIT: u32 = 0xc0204808;
/// Ioctl2 SUBMIT_GPFIFO: 24-byte argument, entries in the inline buffer.
const SUBMIT_INLINE: u32 = 0xc018481b;
fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}
fn packet(command: u32, data: &[u32], a: Option<(u32, u32)>, b: Option<(u32, u32)>) -> [u8; 256] {
    let mut bytes = [0; 256];
    bytes[..4].copy_from_slice(
        &(4 | (u32::from(a.is_some()) << 20) | (u32::from(b.is_some()) << 24)).to_le_bytes(),
    );
    bytes[4..8].copy_from_slice(&(8 + data.len() as u32).to_le_bytes());
    let mut at = 8;
    for (address, size) in [a, b].into_iter().flatten() {
        bytes[at..at + 4].copy_from_slice(&size.to_le_bytes());
        bytes[at + 4..at + 8].copy_from_slice(&address.to_le_bytes());
        at += 12
    }
    let cmif = (at + 15) & !15;
    bytes[cmif..cmif + 4].copy_from_slice(b"SFCI");
    bytes[cmif + 8..cmif + 12].copy_from_slice(&command.to_le_bytes());
    bytes[cmif + 16..cmif + 16 + data.len() * 4].copy_from_slice(&words(data));
    bytes
}
#[derive(Clone, Debug, Default)]
struct ReviewDriver(NvDriver);
impl Service for ReviewDriver {
    fn clone_for_request(&self) -> Box<dyn Service> {
        Box::new(self.clone())
    }
    fn dispatch(&mut self, r: &Request) -> Result<ServiceReply, ServiceError> {
        self.0.dispatch(r)
    }
    fn prepare(
        &mut self,
        r: &Request,
        c: &ServiceContext<'_>,
    ) -> Result<ServiceReply, ServiceError> {
        let mut request = r.clone();
        if request.command_id >= 100 {
            request.command_id -= 100
        }
        let mut reply = self.0.prepare(&request, c)?;
        if r.command_id >= 100 {
            reply.data = vec![0; 300]
        }
        Ok(reply)
    }
}
struct Rig {
    k: Kernel,
    c: Cpu,
    m: AddressSpace,
    session: u32,
    nv: u32,
    asfd: u32,
    channel: u32,
    ctrl: u32,
    point: u32,
    verified: usize,
}
impl Rig {
    fn new() -> Self {
        Self::with_graphics(None)
    }
    fn with_graphics(graphics: Option<std::rc::Rc<dyn emulator_gpu::GraphicsBackend>>) -> Self {
        let (mut k, mut c, mut m) = (Kernel::default(), Cpu::new(0, 0), AddressSpace::default());
        for (address, bytes, perm) in [
            (0x1000, b"nv:\0".to_vec(), Permissions::READ),
            (0x2000, vec![0; 4096], Permissions::READ_WRITE),
            (0x4000, vec![0; 4096], Permissions::READ_WRITE),
            (0x6000, vec![0; 4096], Permissions::READ_WRITE),
            (0x8000, vec![0; 4096], Permissions::READ_WRITE),
        ] {
            m.map(address, bytes, perm).unwrap()
        }
        m.write_u64(0x4000, 42).unwrap();
        c.x[1] = 0x4000;
        c.x[2] = 4096;
        c.x[3] = 0;
        k.dispatch(SVC_CREATE_TRANSFER_MEMORY, &mut c, &mut m)
            .unwrap();
        let tmem = c.x[1] as u32;
        k.register_named_port(
            "nv:",
            Box::new(ReviewDriver(NvDriver::with_graphics(graphics))),
        )
        .unwrap();
        c.tpidrro_el0 = 0x2000;
        c.x[1] = 0x1000;
        k.dispatch(SVC_CONNECT_TO_NAMED_PORT, &mut c, &mut m)
            .unwrap();
        let session = c.x[1] as u32;
        let mut r = Self {
            k,
            c,
            m,
            session,
            nv: 0,
            asfd: 0,
            channel: 0,
            ctrl: 0,
            point: 0,
            verified: 0,
        };
        let mut init = [0; 256];
        init[..4].copy_from_slice(&4_u32.to_le_bytes());
        init[4..8].copy_from_slice(&0x80000009_u32.to_le_bytes());
        init[8..12].copy_from_slice(&4_u32.to_le_bytes());
        init[12..16].copy_from_slice(&CURRENT_PROCESS_HANDLE.to_le_bytes());
        init[16..20].copy_from_slice(&tmem.to_le_bytes());
        init[32..36].copy_from_slice(b"SFCI");
        init[40..44].copy_from_slice(&3_u32.to_le_bytes());
        init[48..52].copy_from_slice(&4096_u32.to_le_bytes());
        r.call(&init).unwrap();
        r.close_handle(tmem);
        r
    }
    fn call(&mut self, bytes: &[u8]) -> Result<(), KernelError> {
        self.m.write(0x2000, bytes).unwrap();
        self.c.x[0] = u64::from(self.session);
        self.k
            .dispatch(SVC_SEND_SYNC_REQUEST, &mut self.c, &mut self.m)
            .map(|_| ())
    }
    fn close_handle(&mut self, handle: u32) {
        self.c.x[0] = u64::from(handle);
        self.k
            .dispatch(SVC_CLOSE_HANDLE, &mut self.c, &mut self.m)
            .unwrap();
    }
    fn open_at(&mut self, path: &[u8], command: u32) -> Result<(u32, u32), KernelError> {
        self.m.write(0x6000, path).unwrap();
        self.call(&packet(
            command,
            &[],
            Some((0x6000, path.len() as u32)),
            None,
        ))?;
        Ok((
            self.m.read_u32(0x2020).unwrap(),
            self.m.read_u32(0x2024).unwrap(),
        ))
    }
    fn open(&mut self, path: &[u8]) -> u32 {
        let (fd, error) = self.open_at(path, 0).unwrap();
        assert_eq!(error, 0);
        assert_ne!(fd, 0);
        fd
    }
    fn io_at(
        &mut self,
        fd: u32,
        code: u32,
        args: &[u32],
        command: u32,
        b_address: u32,
    ) -> Result<u32, KernelError> {
        let n = args.len() as u32 * 4;
        self.m.write(0x6000, &words(args)).unwrap();
        self.call(&packet(
            command,
            &[fd, code],
            if code & (1 << 30) != 0 {
                Some((0x6000, n))
            } else {
                None
            },
            if code & (1 << 31) != 0 {
                Some((b_address, n))
            } else {
                None
            },
        ))?;
        Ok(self.m.read_u32(0x2020).unwrap())
    }
    fn io(&mut self, fd: u32, code: u32, args: &[u32]) -> u32 {
        self.io_at(fd, code, args, 1, 0x6000).unwrap()
    }
    fn close(&mut self, fd: u32) -> u32 {
        self.call(&packet(2, &[fd], None, None)).unwrap();
        self.m.read_u32(0x2020).unwrap()
    }
    fn read(&mut self, point: u32) -> u32 {
        assert_eq!(self.io(self.ctrl, SYNC_READ, &[point, 0]), 0);
        self.m.read_u32(0x6004).unwrap()
    }
    fn program(&mut self, data: &[u32]) {
        self.m.write(0x8000, &words(data)).unwrap()
    }
    fn full_program(&mut self) {
        self.program(&[
            0x20010000, 0xb0b5, 0x20010100, 1, 0x20010101, 0x100, 0x20010102, 1, 0x20010103, 0x108,
            0x20010106, 8, 0x200100c0, 0x182,
        ]);
    }
    fn submit(&mut self, flags: u32, id: u32, value: u32, entry: u32, length: u32) -> u32 {
        self.io(
            self.channel,
            SUBMIT,
            &[0, 0, 1, flags, id, value, entry, (length << 10) | 1],
        )
    }
    /// Ioctl2 (11) GPFIFO submit: 24-byte argument in A0/B, `entries` in
    /// the inline A1 buffer at 0x6100.
    fn submit_inline(&mut self, flags: u32, entries: &[u32], announced: u32) -> u32 {
        let args = [0, 0, announced, flags, 0, 0];
        self.m.write(0x6000, &words(&args)).unwrap();
        self.m.write(0x6100, &words(entries)).unwrap();
        let mut bytes = [0u8; 256];
        bytes[..4].copy_from_slice(&(4_u32 | (2 << 20) | (1 << 24)).to_le_bytes());
        bytes[4..8].copy_from_slice(&10_u32.to_le_bytes());
        let mut at = 8;
        for (address, size) in [
            (0x6000, 24),
            (0x6100, entries.len() as u32 * 4),
            (0x6000, 24),
        ] {
            bytes[at..at + 4].copy_from_slice(&size.to_le_bytes());
            bytes[at + 4..at + 8].copy_from_slice(&(address as u32).to_le_bytes());
            at += 12
        }
        let cmif = (at + 15) & !15;
        bytes[cmif..cmif + 4].copy_from_slice(b"SFCI");
        bytes[cmif + 8..cmif + 12].copy_from_slice(&11_u32.to_le_bytes());
        bytes[cmif + 16..cmif + 24].copy_from_slice(&words(&[self.channel, SUBMIT_INLINE]));
        self.call(&bytes).unwrap();
        self.m.read_u32(0x2020).unwrap()
    }
    fn verify(&mut self, address: u64, value: u64) {
        let actual = self.m.read_u64(address).unwrap();
        assert_eq!(actual, value);
        self.verified += 8
    }
    fn prepare(&mut self, write: bool, context: bool) {
        self.nv = self.open(b"/dev/nvmap");
        assert_eq!(self.io(self.nv, 0xc0080101, &[4096, 0]), 0);
        let handle = self.m.read_u32(0x6004).unwrap();
        // GPU access follows the guest pages at import: a read-only import is
        // made from read-only pages (flags are only cache attributes). The
        // CPU regains write access afterwards; the object stays read-only.
        if !write {
            self.m.protect(0x8000, 4096, Permissions::READ).unwrap();
        }
        assert_eq!(
            self.io(self.nv, 0xc0200104, &[handle, 0, 1, 4096, 0, 0, 0x8000, 0]),
            0
        );
        if !write {
            self.m
                .protect(0x8000, 4096, Permissions::READ_WRITE)
                .unwrap();
        }
        self.asfd = self.open(b"/dev/nvhost-as-gpu");
        assert_eq!(self.io(self.asfd, INIT, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 0);
        assert_eq!(
            self.io(self.asfd, MAP, &[0, 0, handle, 0, 0, 0, 0, 0, 0, 0]),
            0
        );
        assert_eq!(self.m.read_u64(0x6020).unwrap(), 1 << 32);
        self.channel = self.open(b"/dev/nvhost-gpu");
        assert_eq!(self.io(self.channel, SET_NVMAP, &[self.nv]), 0);
        assert_eq!(self.io(self.asfd, BIND_CHANNEL, &[self.channel]), 0);
        if context {
            assert_eq!(self.io(self.channel, ALLOC_CONTEXT, &[0xb0b5, 0, 0, 0]), 0)
        }
        assert_eq!(
            self.io(self.channel, ALLOC_FIFO, &[8, 0, 1, 0, 0, 0, 0, 0]),
            0
        );
        self.point = self.m.read_u32(0x600c).unwrap();
        assert_ne!(self.point, 0);
        assert_eq!(self.m.read_u32(0x6010).unwrap(), 0);
        self.ctrl = self.open(b"/dev/nvhost-ctrl");
        self.m.write_u64(0x8100, 42).unwrap();
        self.m.write_u64(0x8108, 99).unwrap();
        self.m.write(0x8080, &words(&[0x200100c0, 0x182])).unwrap();
        self.full_program();
    }
    fn prepare_color(&mut self, write: bool) {
        self.prepare(write, false);
        assert_eq!(self.io(self.channel, ALLOC_CONTEXT, &[0xb197, 0, 0, 0]), 0);
        self.m.write(0x8800, &[0x55; 512]).unwrap();
    }
    fn color_program(&mut self, format: u32, extras: &[(u32, u32)]) -> u32 {
        let mut methods = vec![
            (0, 0xb197),
            (0x800, 1),
            (0x804, 0x800),
            (0x808, 64),
            (0x80c, 8),
            (0x810, format),
            (0x814, 0x1000),
            (0x818, 1),
            (0x81c, 0),
            (0x820, 0),
            (0xff4, 16 << 16),
            (0xff8, 8 << 16),
            (0x10f8, 0),
            (0xd80, 1.0_f32.to_bits()),
            (0xd84, 0),
            (0xd88, 0),
            (0xd8c, 1.0_f32.to_bits()),
        ];
        methods.extend_from_slice(extras);
        let words: Vec<_> = methods
            .iter()
            .flat_map(|(offset, data)| [0x20010000 | (offset / 4), *data])
            .collect();
        self.program(&words);
        words.len() as u32
    }
    fn prepare_draw(&mut self, write: bool, index: usize) {
        self.prepare_color(write);
        let page = [
            include_bytes!("../../../examples/gpu/draw-rgba-page.bin"),
            include_bytes!("../../../examples/gpu/draw-bgra-page.bin"),
            include_bytes!("../../../examples/gpu/draw-scissor-page.bin"),
        ][index];
        self.m.write(0x8000, page).unwrap();
    }
    fn draw_program(&mut self, extras: &[(u32, u32)]) -> u32 {
        let mut bytes = include_bytes!("../../../examples/gpu/draw-rgba-commands.bin").to_vec();
        for (offset, data) in extras {
            bytes.extend(words(&[0x20010000 | (offset / 4), *data]));
        }
        self.m.write(0x8000, &bytes).unwrap();
        (bytes.len() / 4) as u32
    }
    fn verify_draw(&mut self, index: usize) {
        self.verify_image(|x, y| {
            let mut p = if (4..12).contains(&x) && (2..6).contains(&y) && (index != 2 || x < 8) {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            };
            if index == 1 {
                p.swap(0, 2);
            }
            p
        });
    }
    fn verify_image(&mut self, expected: impl Fn(u32, u32) -> [u8; 4]) {
        let mut actual = [0; 512];
        self.m.read(0x8800, &mut actual).unwrap();
        for y in 0..8 {
            for x in 0..16 {
                assert_eq!(
                    &actual[((y * 16 + x) * 4) as usize..((y * 16 + x) * 4 + 4) as usize],
                    &expected(x, y),
                    "pixel {x},{y}"
                );
            }
        }
        self.verified += actual.len();
    }
    fn clone_client(&mut self) {
        let mut message = packet(2, &[], None, None);
        message[..4].copy_from_slice(&5_u32.to_le_bytes());
        self.call(&message).unwrap();
        let clone = self.m.read_u32(0x200c).unwrap();
        self.close_handle(self.session);
        self.session = clone;
    }
    fn finish(&mut self) {
        self.k
            .dispatch(SVC_EXIT_PROCESS, &mut self.c, &mut self.m)
            .unwrap();
        assert_eq!(self.k.live_handle_count(), 0);
        assert_eq!(self.k.live_transfer_memory_count(), 0);
        assert_eq!(self.m.lent_bytes(), 0);
        assert_eq!(self.m.read_u64(0x4000).unwrap(), 42);
    }
}
/// Actual case outcomes; no external inputs or commercial content are loaded.
#[derive(Debug)]
pub struct CaseResult {
    pub name: &'static str,
    pub passed: bool,
    pub ipc_calls: usize,
    pub verified_bytes: usize,
    pub handles_after_exit: Option<usize>,
    pub error: String,
}
/// Run independent protocol scenarios, including deliberately rejected requests.
pub fn run() -> Vec<CaseResult> {
    type Case = (&'static str, fn(&mut Rig));
    let cases: &[Case] = &[
        ("channel-setup-and-binding", |r| {
            r.prepare(true, true);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.io(r.asfd, BIND_CHANNEL, &[r.channel]), 8);
            assert_eq!(r.io(r.channel, SET_NVMAP, &[r.nv]), 8);
            assert_eq!(r.io(r.channel, ALLOC_FIFO, &[8, 0, 1, 0, 0, 0, 0, 0]), 8);
        }),
        ("dma-submit-and-fence-read", |r| {
            r.prepare(true, true);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.m.read_u32(0x6014).unwrap(), 1);
            assert_eq!(r.read(r.point), 1);
        }),
        ("cloned-client-preserves-channel-state", |r| {
            r.prepare(true, true);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            r.clone_client();
            r.m.write_u64(0x8100, 43).unwrap();
            assert_eq!(r.submit(2, 0, 0, 0x80, 2), 0);
            r.verify(0x8108, 43);
            assert_eq!(r.read(r.point), 2);
        }),
        ("rejected-commands-are-atomic", |r| {
            r.prepare(true, true);
            r.m.write(0x8038, &words(&[0x20010011, 0])).unwrap();
            assert_eq!(r.submit(2, 0, 0, 0, 16), 4);
            r.verify(0x8108, 99);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.read(r.point), 1);
        }),
        ("readonly-destination-rejected", |r| {
            r.prepare(false, true);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 4);
            r.verify(0x8108, 99);
            assert_eq!(r.read(r.point), 0);
        }),
        ("malformed-entries-and-capacity", |r| {
            r.prepare(true, true);
            assert_eq!(
                r.io(r.channel, SUBMIT, &[0, 0, 2, 2, 0, 0, 0, (14 << 10) | 1]),
                4
            );
            assert_eq!(
                r.io(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (14 << 10) | 0x101]
                ),
                4
            );
            let mut args = vec![0, 0, 9, 2, 0, 0];
            args.extend([0, 0].repeat(9));
            assert_eq!(r.io(r.channel, 0xc0604808, &args), 4);
            // Sync-fence (bit 3) and unknown flags are not supported.
            assert_eq!(r.submit(8, 0, 0, 0, 14), 2);
            assert_eq!(r.submit(0x200, 0, 0, 0, 14), 2);
            // Increment-by-value with a non-zero value is not modelled.
            assert_eq!(r.submit(0x102, 0, 1, 0, 14), 2);
            r.verify(0x8108, 99);
            assert_eq!(r.read(r.point), 0);
        }),
        ("hw-format-suppress-wfi-and-zero-increment-flags", |r| {
            r.prepare(true, true);
            r.full_program();
            // NVN's form: hardware entries, increment by zero, no fence get.
            assert_eq!(r.submit_inline(0x104, &[0, (14 << 10) | 1], 1), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.m.read_u32(0x6014).unwrap(), 0);
            // A NOP control entry and a SYNC=wait fetch in one submit.
            r.m.write_u64(0x8108, 99).unwrap();
            assert_eq!(
                r.submit_inline(0x104, &[0, 0, 0, 0x8000_0000 | (14 << 10) | 1], 2),
                0
            );
            r.verify(0x8108, 42);
            // Subroutine segments split at a packet boundary.
            r.m.write_u64(0x8108, 99).unwrap();
            assert_eq!(
                r.submit_inline(
                    0x104,
                    &[0, 0x200 | (6 << 10) | 1, 24, 0x200 | (8 << 10) | 1],
                    2
                ),
                0
            );
            r.verify(0x8108, 42);
            // A packet left open by the last segment is truncated: no effect.
            r.m.write_u64(0x8108, 99).unwrap();
            assert_eq!(
                r.submit_inline(
                    0x104,
                    &[0, 0x200 | (6 << 10) | 1, 24, 0x200 | (7 << 10) | 1],
                    2
                ),
                4
            );
            r.verify(0x8108, 99);
            // A packet split across segments continues, whatever their level.
            for (first, second) in [(0, 0), (0x200, 0x200), (0, 0x200), (0x200, 0)] {
                r.m.write_u64(0x8108, 99).unwrap();
                assert_eq!(
                    r.submit_inline(
                        0x104,
                        &[0, first | (5 << 10) | 1, 20, second | (9 << 10) | 1],
                        2
                    ),
                    0
                );
                r.verify(0x8108, 42);
            }
            // Other control opcodes are still rejected without effects.
            r.m.write_u64(0x8108, 99).unwrap();
            assert_eq!(r.submit_inline(0x104, &[1, 0, 0, (14 << 10) | 1], 2), 4);
            r.verify(0x8108, 99);
            // Suppress-WFI with a fence still completes and advances it.
            r.m.write_u64(0x8108, 99).unwrap();
            assert_eq!(r.submit(0x16, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.read(r.point), 1);
        }),
        // NVN raises the channel syncpoint from the pushbuffer (SYNCPOINTB
        // increments) and declares the count as an increment-by-value fence.
        (
            "increment-by-value-matches-pushbuffer-syncpoint-increments",
            |r| {
                r.prepare(true, true);
                let incr = (r.point << 8) | 1;
                r.program(&[
                    0x20010000, 0xb0b5, 0x20010100, 1, 0x20010101, 0x100, 0x20010102, 1,
                    0x20010103, 0x108, 0x20010106, 8, 0x200100c0, 0x182, 0x2001001d, incr,
                    0x2001001d, incr,
                ]);
                // Declared 1 but the pushbuffer increments twice: refused, no effect.
                assert_eq!(r.submit(0x102, 0, 1, 0, 18), 2);
                r.verify(0x8108, 99);
                assert_eq!(r.read(r.point), 0);
                // Declared 2 plus fence get: two pushbuffer increments + one.
                assert_eq!(r.submit(0x102, 0, 2, 0, 18), 0);
                r.verify(0x8108, 42);
                assert_eq!(r.read(r.point), 3);
                assert_eq!(r.m.read_u32(0x6014).unwrap(), 3);
                // Increments of a syncpoint the channel does not own are refused.
                let other = ((r.point + 1) << 8) | 1;
                r.program(&[0x2001001d, other]);
                assert_eq!(r.submit(0, 0, 0, 0, 2), 2);
                assert_eq!(r.read(r.point), 3);
            },
        ),
        ("ioctl2-inline-entries", |r| {
            r.prepare(true, true);
            r.full_program();
            // Entry count must match the inline buffer exactly.
            assert_eq!(r.submit_inline(2, &[0, (14 << 10) | 1], 2), 4);
            assert_eq!(r.submit_inline(2, &[0, (14 << 10) | 1, 0, 0], 1), 4);
            r.verify(0x8108, 99);
            assert_eq!(r.read(r.point), 0);
            r.m.write(0x6018, &[0xaa; 8]).unwrap();
            assert_eq!(r.submit_inline(2, &[0, (14 << 10) | 1], 1), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.read(r.point), 1);
            // Reply: the argument with the fence; nothing past 24 bytes.
            assert_eq!(r.m.read_u32(0x6010).unwrap(), r.point);
            assert_eq!(r.m.read_u32(0x6014).unwrap(), 1);
            assert_eq!(r.m.read_u64(0x6018).unwrap(), 0xaaaa_aaaa_aaaa_aaaa);
        }),
        ("unsupported-context-and-recovery", |r| {
            r.prepare(true, false);
            assert_eq!(r.io(r.channel, ALLOC_CONTEXT, &[0xc197, 0, 0, 0]), 2);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 8);
            assert_eq!(r.io(r.channel, ALLOC_CONTEXT, &[0xb0b5, 0, 0, 0]), 0);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
        }),
        ("fence-wait-and-poll-thresholds", |r| {
            r.prepare(true, true);
            assert_eq!(r.submit(3, r.point, 1, 0, 14), 5);
            assert_eq!(r.io(r.ctrl, SYNC_WAIT, &[r.point, 1, 0, 99]), 5);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            assert_eq!(r.io(r.ctrl, SYNC_WAIT, &[r.point, 1, 0, 99]), 0);
            assert_eq!(r.m.read_u32(0x600c).unwrap(), 1);
            assert_eq!(r.io(r.ctrl, SYNC_WAIT, &[r.point, 2, 10, 99]), 2);
            assert_eq!(r.submit(3, r.point, 1, 0x80, 2), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.read(r.point), 2);
        }),
        ("failed-reply-rolls-back-job-state-and-fence", |r| {
            r.prepare(true, true);
            let args = [0, 0, 1, 2, 0, 0, 0, (14 << 10) | 1];
            assert!(r.io_at(r.channel, SUBMIT, &args, 101, 0x6000).is_err());
            r.verify(0x8108, 99);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.submit(2, 0, 0, 0x80, 2), 4);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.read(r.point), 1);
        }),
        ("ioctl-output-dma-alias-rejected", |r| {
            r.prepare(true, true);
            let before = r.m.read_u64(0x8108).unwrap();
            assert_eq!(
                r.io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (14 << 10) | 1],
                    1,
                    0x8108
                )
                .unwrap(),
                4
            );
            r.verify(0x8108, before);
            assert_eq!(r.read(r.point), 0);
        }),
        ("dma-tls-alias-rejected-before-commit", |r| {
            r.prepare(true, true);
            assert_eq!(r.io(r.nv, 0xc0080101, &[4096, 0]), 0);
            let h = r.m.read_u32(0x6004).unwrap();
            assert_eq!(r.io(r.nv, 0xc0200104, &[h, 0, 1, 4096, 0, 0, 0x2000, 0]), 0);
            assert_eq!(r.io(r.asfd, MAP, &[0, 0, h, 0, 0, 0, 0, 0, 0, 0]), 0);
            r.m.write_u32(0x8024, 0x1000).unwrap();
            assert!(r
                .io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (14 << 10) | 1],
                    1,
                    0x6000
                )
                .is_err());
            assert_eq!(r.read(r.point), 0);
            r.verify(0x8108, 99);
        }),
        ("detached-address-space-still-submits", |r| {
            r.prepare(true, true);
            assert_eq!(r.close(r.nv), 0);
            assert_eq!(r.close(r.asfd), 0);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.read(r.point), 1);
        }),
        ("cpu-reuse-does-not-redirect-channel", |r| {
            r.prepare(true, true);
            let view = r.m.pin(0x8000, 4096, Permissions::READ_WRITE).unwrap();
            r.m.map_alias(0xa000, &view, Permissions::READ_WRITE)
                .unwrap();
            drop(view);
            assert_eq!(r.close(r.nv), 0);
            assert_eq!(r.close(r.asfd), 0);
            r.m.unmap(0x8000, 4096).unwrap();
            r.m.map(0x8000, vec![99; 4096], Permissions::READ_WRITE)
                .unwrap();
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0xa108, 42);
            r.verify(0x8108, 0x6363636363636363);
            r.m.unmap(0xa000, 4096).unwrap();
            let resident = r.m.resident_bytes();
            assert_eq!(r.close(r.channel), 0);
            assert_eq!(r.m.resident_bytes(), resident - 4096);
            assert_eq!(r.read(r.point), 1);
        }),
        ("final-channel-close-releases-backing", |r| {
            r.prepare(true, true);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            assert_eq!(r.close(r.nv), 0);
            assert_eq!(r.close(r.asfd), 0);
            let before = r.m.resident_bytes();
            r.m.unmap(0x8000, 4096).unwrap();
            assert_eq!(r.m.resident_bytes(), before);
            assert_eq!(r.close(r.channel), 0);
            assert_eq!(r.m.resident_bytes(), before - 4096);
            assert_eq!(r.read(r.point), 1);
        }),
        ("channel-state-and-syncpoints-isolated", |r| {
            r.prepare(true, true);
            let first = r.channel;
            let second = r.open(b"/dev/nvhost-gpu");
            assert_eq!(r.io(second, SET_NVMAP, &[r.nv]), 0);
            assert_eq!(r.io(r.asfd, BIND_CHANNEL, &[second]), 0);
            assert_eq!(r.io(second, ALLOC_CONTEXT, &[0xb0b5, 0, 0, 0]), 0);
            assert_eq!(r.io(second, ALLOC_FIFO, &[8, 0, 1, 0, 0, 0, 0, 0]), 0);
            let point2 = r.m.read_u32(0x600c).unwrap();
            assert_ne!(point2, r.point);
            r.channel = second;
            assert_eq!(r.submit(2, 0, 0, 0x80, 2), 4);
            r.channel = first;
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 42);
            r.m.write_u64(0x8100, 43).unwrap();
            r.channel = second;
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            r.verify(0x8108, 43);
            assert_eq!(r.read(r.point), 1);
            assert_eq!(r.read(point2), 1);
        }),
        ("syncpoint-lifetime-quota-and-stale-fds", |r| {
            r.prepare(true, true);
            for _ in 1..32 {
                let fd = r.open(b"/dev/nvhost-gpu");
                assert_eq!(r.close(fd), 0);
            }
            assert_eq!(r.open_at(b"/dev/nvhost-gpu", 0).unwrap(), (0, 6));
            assert_eq!(r.close(r.channel), 0);
            assert_eq!(r.submit(2, 0, 0, 0, 14), 4);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.io(r.ctrl, SYNC_READ, &[33, 0]), 4);
        }),
        ("prerequisites-and-rebinding-errors", |r| {
            r.nv = r.open(b"/dev/nvmap");
            r.asfd = r.open(b"/dev/nvhost-as-gpu");
            r.channel = r.open(b"/dev/nvhost-gpu");
            assert_eq!(r.io(r.channel, ALLOC_FIFO, &[8, 0, 1, 0, 0, 0, 0, 0]), 3);
            assert_eq!(r.io(r.asfd, INIT, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 0);
            // Binding may precede SET_NVMAP; a second bind is refused.
            assert_eq!(r.io(r.asfd, BIND_CHANNEL, &[r.channel]), 0);
            assert_eq!(r.io(r.channel, SET_NVMAP, &[r.asfd]), 4);
            assert_eq!(r.io(r.channel, SET_NVMAP, &[r.nv]), 0);
            assert_eq!(r.io(r.asfd, BIND_CHANNEL, &[r.nv]), 4);
            assert_eq!(r.io(r.asfd, BIND_CHANNEL, &[r.channel]), 8);
            assert_eq!(r.io(r.channel, ALLOC_FIFO, &[3, 0, 1, 0, 0, 0, 0, 0]), 4);
            // Up to 64K entries; flags and the unknown word may be 0 or 1.
            assert_eq!(
                r.io(r.channel, ALLOC_FIFO, &[0x20000, 1, 0, 0, 0, 0, 0, 0]),
                4
            );
            assert_eq!(
                r.io(r.channel, ALLOC_FIFO, &[0x10000, 2, 0, 0, 0, 0, 0, 0]),
                2
            );
            assert_eq!(
                r.io(r.channel, ALLOC_FIFO, &[0x10000, 1, 2, 0, 0, 0, 0, 0]),
                2
            );
            assert_eq!(
                r.io(r.channel, ALLOC_FIFO, &[0x10000, 1, 0, 0, 0, 0, 0, 0]),
                0,
                "NVN's request"
            );
            assert_eq!(
                r.io(r.channel, ALLOC_FIFO, &[0x10000, 1, 0, 0, 0, 0, 0, 0]),
                8,
                "only once"
            );
        }),
        ("error-notifier-must-lie-in-allocated-memory", |r| {
            r.nv = r.open(b"/dev/nvmap");
            assert_eq!(r.io(r.nv, 0xc0080101, &[4096, 0]), 0);
            let handle = r.m.read_u32(0x6004).unwrap();
            r.channel = r.open(b"/dev/nvhost-gpu");
            let notifier = |offset: u32, size: u32, handle: u32| [offset, 0, size, 0, handle, 0];
            // Created but not yet allocated.
            assert_eq!(
                r.io(r.channel, SET_ERROR_NOTIFIER, &notifier(0, 0x1000, handle)),
                8
            );
            assert_eq!(
                r.io(r.nv, 0xc0200104, &[handle, 0, 1, 4096, 0, 0, 0x8000, 0]),
                0
            );
            assert_eq!(
                r.io(r.channel, SET_ERROR_NOTIFIER, &notifier(0, 0x1000, handle)),
                0
            );
            assert_eq!(
                r.io(
                    r.channel,
                    SET_ERROR_NOTIFIER,
                    &notifier(0x800, 0x1000, handle)
                ),
                4
            );
            assert_eq!(
                r.io(r.channel, SET_ERROR_NOTIFIER, &notifier(0, 0x1000, 99)),
                4
            );
            // Size 0 clears it, whatever the handle.
            assert_eq!(r.io(r.channel, SET_ERROR_NOTIFIER, &notifier(0, 0, 99)), 0);
            // User data round-trips (SET_USER_DATA / GET_USER_DATA).
            assert_eq!(r.io(r.channel, 0x40084714, &[0x3be4_5560, 0x23]), 0);
            assert_eq!(r.io(r.channel, 0x80084715, &[0, 0]), 0);
            assert_eq!(r.m.read_u64(0x6000).unwrap(), 0x23_3be4_5560);
            // Job timeout in milliseconds; zero is invalid.
            assert_eq!(r.io(r.channel, 0x40044803, &[0x266]), 0);
            assert_eq!(r.io(r.channel, 0x40044803, &[0]), 4);
            // Z-cull binding: separate-buffer mode needs a buffer address.
            assert_eq!(r.io(r.channel, 0xc010480b, &[0x7f23_9000, 4, 2, 0]), 0);
            assert_eq!(r.io(r.channel, 0xc010480b, &[0, 0, 2, 0]), 4);
            assert_eq!(r.io(r.channel, 0xc010480b, &[0x1000, 0, 4, 0]), 4);
            assert_eq!(r.io(r.channel, 0xc010480b, &[0, 0, 0, 0]), 0);
        }),
        ("open-and-setup-reply-rollback", |r| {
            assert!(r.open_at(b"/dev/nvhost-gpu", 100).is_err());
            r.nv = r.open(b"/dev/nvmap");
            assert_eq!(r.nv, 1);
            r.asfd = r.open(b"/dev/nvhost-as-gpu");
            assert_eq!(r.io(r.asfd, INIT, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 0);
            r.channel = r.open(b"/dev/nvhost-gpu");
            assert!(r.io_at(r.channel, SET_NVMAP, &[r.nv], 101, 0x6000).is_err());
            assert_eq!(r.io(r.channel, ALLOC_FIFO, &[8, 0, 1, 0, 0, 0, 0, 0]), 3);
            assert_eq!(r.io(r.channel, SET_NVMAP, &[r.nv]), 0);
            assert!(r
                .io_at(r.asfd, BIND_CHANNEL, &[r.channel], 101, 0x6000)
                .is_err());
            assert_eq!(r.io(r.asfd, BIND_CHANNEL, &[r.channel]), 0);
            assert!(r
                .io_at(
                    r.channel,
                    ALLOC_FIFO,
                    &[8, 0, 1, 0, 0, 0, 0, 0],
                    101,
                    0x6000
                )
                .is_err());
            assert_eq!(r.io(r.channel, ALLOC_FIFO, &[8, 0, 1, 0, 0, 0, 0, 0]), 0);
            assert_eq!(r.m.read_u32(0x600c).unwrap(), 1);
        }),
        ("color-rgba-completion-and-readback", |r| {
            r.prepare_color(true);
            let n = r.color_program(0xd5, &[(0x19d0, 0x3c)]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|_, _| [255, 0, 0, 255]);
            assert_eq!(r.read(r.point), 1);
        }),
        ("color-bgra-storage-order", |r| {
            r.prepare_color(true);
            let n = r.color_program(0xcf, &[(0x19d0, 0x3c)]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|_, _| [0, 0, 255, 255]);
        }),
        ("color-scissor-preserves-outside", |r| {
            r.prepare_color(true);
            let n = r.color_program(
                0xd5,
                &[
                    (0xe00, 1),
                    (0xe04, (12 << 16) | 4),
                    (0xe08, (6 << 16) | 2),
                    (0x10f8, 0x100),
                    (0x19d0, 0x3c),
                ],
            );
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|x, y| {
                if (4..12).contains(&x) && (2..6).contains(&y) {
                    [255, 0, 0, 255]
                } else {
                    [0x55; 4]
                }
            });
        }),
        ("color-clear-rect-and-scissor-intersection", |r| {
            r.prepare_color(true);
            let n = r.color_program(
                0xd5,
                &[
                    (0xd6c, (10 << 16) | 2),
                    (0xd70, (5 << 16) | 1),
                    (0xe00, 1),
                    (0xe04, (15 << 16) | 7),
                    (0xe08, (8 << 16) | 3),
                    (0x10f8, 0x110),
                    (0x19d0, 0x3c),
                ],
            );
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|x, y| {
                if (7..10).contains(&x) && (3..5).contains(&y) {
                    [255, 0, 0, 255]
                } else {
                    [0x55; 4]
                }
            });
        }),
        ("color-component-mask-and-ordered-overwrite", |r| {
            r.prepare_color(true);
            let n = r.color_program(
                0xcf,
                &[
                    (0x19d0, 0x3c),
                    (0xd84, 1.0_f32.to_bits()),
                    (0xd80, 0),
                    (0x19d0, 0x08),
                ],
            );
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|_, _| [0, 255, 255, 255]);
            assert_eq!(r.read(r.point), 1);
        }),
        ("color-finite-unorm-clamp", |r| {
            r.prepare_color(true);
            let n = r.color_program(
                0xd5,
                &[
                    (0xd80, (-1.0_f32).to_bits()),
                    (0xd84, 2.0_f32.to_bits()),
                    (0xd88, 0.25_f32.to_bits()),
                    (0x19d0, 0x3c),
                ],
            );
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|_, _| [0, 255, 64, 255]);
        }),
        ("color-readonly-destination-rejected", |r| {
            r.prepare_color(false);
            let n = r.color_program(0xd5, &[(0x19d0, 0x3c)]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 4);
            r.verify_image(|_, _| [0x55; 4]);
            assert_eq!(r.read(r.point), 0);
        }),
        ("color-unsupported-state-is-atomic", |r| {
            r.prepare_color(true);
            for invalid in [
                (0x810, 0xd6),
                (0x814, 1), // Unsupported block width.
                (0x818, 2),
                (0x820, 1),
                (0x800, 256),
                (0x804, 0x801),
                (0x808, 60),
                (0x80c, 0),
                (0xd80, f32::NAN.to_bits()),
                (0x10f8, 2),
                (0x19d0, 1),
                (0x19d0, 0x7c),
                (0xe00, 2),
            ] {
                let mut extras = vec![invalid];
                if invalid == (0x810, 0xd6) {
                    // Intermediate sRGB values need an explicit write mode.
                    extras.push((0xd80, 0.5f32.to_bits()));
                }
                if invalid.0 == 0xe00 {
                    extras.push((0x10f8, 0x100));
                }
                if invalid.0 != 0x19d0 {
                    extras.push((0x19d0, 0x3c));
                }
                let n = r.color_program(0xd5, &extras);
                assert_eq!(r.submit(2, 0, 0, 0, n), 4, "{invalid:?}");
                r.verify_image(|_, _| [0x55; 4]);
                assert_eq!(r.read(r.point), 0);
            }
        }),
        ("color-late-error-rolls-back-state-and-pixels", |r| {
            r.prepare_color(true);
            let n = r.color_program(0xd5, &[(0x19d0, 0x3c), (0x32fc, 0)]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 4);
            r.verify_image(|_, _| [0x55; 4]);
            r.program(&[0x20010000 | (0x19d0 / 4), 0x3c]);
            assert_eq!(r.submit(2, 0, 0, 0, 2), 4);
            assert_eq!(r.read(r.point), 0);
        }),
        ("color-failed-reply-cancels-write-and-fence", |r| {
            r.prepare_color(true);
            let n = r.color_program(0xd5, &[(0x19d0, 0x3c)]);
            assert!(r
                .io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (n << 10) | 1],
                    101,
                    0x6000
                )
                .is_err());
            r.verify_image(|_, _| [0x55; 4]);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|_, _| [255, 0, 0, 255]);
        }),
        ("color-output-alias-rejected-before-commit", |r| {
            r.prepare_color(true);
            let n = r.color_program(0xd5, &[(0x19d0, 0x3c)]);
            assert_eq!(
                r.io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (n << 10) | 1],
                    1,
                    0x8800
                )
                .unwrap(),
                4
            );
            r.verify_image(|_, _| [0x55; 4]);
            assert_eq!(r.read(r.point), 0);
        }),
        ("color-closed-owners-and-cloned-client-retained", |r| {
            r.prepare_color(true);
            let n = r.color_program(0xd5, &[(0x19d0, 0x3c)]);
            assert_eq!(r.close(r.nv), 0);
            assert_eq!(r.close(r.asfd), 0);
            r.clone_client();
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|_, _| [255, 0, 0, 255]);
            assert_eq!(r.close(r.channel), 0);
            assert_eq!(r.read(r.point), 1);
        }),
        ("color-active-tls-alias-rejected-before-effects", |r| {
            r.prepare_color(true);
            assert_eq!(r.io(r.nv, 0xc0080101, &[4096, 0]), 0);
            let object = r.m.read_u32(0x6004).unwrap();
            assert_eq!(
                r.io(r.nv, 0xc0200104, &[object, 0, 1, 4096, 0, 0, 0x2000, 0]),
                0
            );
            assert_eq!(r.io(r.asfd, MAP, &[0, 0, object, 0, 0, 0, 0, 0, 0, 0]), 0);
            assert_eq!(r.m.read_u64(0x6020).unwrap(), (1 << 32) + 4096);
            let n = r.color_program(0xd5, &[(0x804, 0x1000), (0x19d0, 0x3c)]);
            assert!(r
                .io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (n << 10) | 1],
                    1,
                    0x6000
                )
                .is_err());
            r.verify_image(|_, _| [0x55; 4]);
            assert_eq!(r.read(r.point), 0);
        }),
        ("color-padded-pitch-preserves-row-padding", |r| {
            r.prepare_color(true);
            r.m.write(0x8800, &[0x55; 640]).unwrap();
            let n = r.color_program(0xd5, &[(0x808, 80), (0x19d0, 0x3c)]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            let mut image = [0; 640];
            r.m.read(0x8800, &mut image).unwrap();
            for row in image.chunks_exact(80) {
                for p in row[..64].chunks_exact(4) {
                    assert_eq!(p, &[255, 0, 0, 255]);
                }
                assert_eq!(&row[64..], &[0x55; 16]);
            }
            r.verified += 640;
        }),
        // Z-A binds the copy engine on subchannel 4 of its 3D channel.
        ("color-context-binds-copy-engine", |r| {
            r.prepare_color(true);
            r.full_program();
            assert_eq!(r.submit(2, 0, 0, 0, 14), 0);
            assert_eq!(r.read(r.point), 1);
        }),
        ("copy-context-class-mismatch-rejected", |r| {
            r.prepare(true, false);
            assert_eq!(r.io(r.channel, ALLOC_CONTEXT, &[0xb0b5, 0, 0, 0]), 0);
            r.program(&[0x20010000, 0xb197]);
            assert_eq!(r.submit(2, 0, 0, 0, 2), 4);
            assert_eq!(r.read(r.point), 0);
        }),
        ("color-empty-rect-completes-without-writes", |r| {
            r.prepare_color(true);
            let n = r.color_program(
                0xd5,
                &[
                    (0xd6c, (32 << 16) | 20),
                    (0xd70, (8 << 16) | 2),
                    (0x10f8, 0x10),
                    (0x19d0, 0x3c),
                ],
            );
            assert_eq!(r.submit(2, 0, 0, 0, n), 0);
            r.verify_image(|_, _| [0x55; 4]);
            assert_eq!(r.read(r.point), 1);
        }),
        ("draw-command-headers-shaders-and-completion", |r| {
            r.prepare_draw(true, 0);
            assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
            r.verify_draw(0);
            assert_eq!(r.read(r.point), 1);
            assert_eq!(r.submit(3, r.point, 1, 0x400, 2), 0);
            r.verify_draw(0);
            assert_eq!(r.read(r.point), 2);
            // Fetch only the second triangle using a nonzero first vertex.
            r.m.write(0x8800, &[0; 512]).unwrap();
            r.m.write_u32(0x8404, 0x40030003).unwrap();
            assert_eq!(r.submit(2, 0, 0, 0x400, 2), 0);
            r.verify_image(|x, y| {
                if (4..12).contains(&x) && (2..6).contains(&y) && x + 2 * y >= 15 {
                    [255, 0, 0, 255]
                } else {
                    [0; 4]
                }
            });
            assert_eq!(r.read(r.point), 3);
        }),
        ("draw-bgra-storage-order", |r| {
            r.prepare_draw(true, 1);
            assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
            r.verify_draw(1);
        }),
        ("draw-scissor-and-overlapping-triangles", |r| {
            r.prepare_draw(true, 2);
            assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
            r.verify_draw(2);
        }),
        ("draw-invalid-headers-rollback-and-recovery", |r| {
            r.prepare_draw(true, 0);
            for (address, bad) in [
                (0x8a00, 0),
                (0x8a18, 0),
                (0x8a34, 0),
                (0x8b00, 0),
                (0x8b48, 0),
            ] {
                let saved = r.m.read_u32(address).unwrap();
                r.m.write_u32(address, bad).unwrap();
                assert_eq!(r.submit(2, 0, 0, 0, 126), 4);
                r.verify_image(|_, _| [0; 4]);
                assert_eq!(r.read(r.point), 0);
                r.m.write_u32(address, saved).unwrap();
            }
            assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
            r.verify_draw(0);
        }),
        ("draw-invalid-shader-and-register-allocation", |r| {
            r.prepare_draw(true, 0);
            let saved = r.m.read_u64(0x8a58).unwrap();
            r.m.write_u64(0x8a58, 0).unwrap();
            assert_eq!(r.submit(2, 0, 0, 0, 126), 4);
            r.verify_image(|_, _| [0; 4]);
            r.m.write_u64(0x8a58, saved).unwrap();
            let n = r.draw_program(&[(0x214c, 1), (0x1214, 0x40060000)]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 4);
            r.verify_image(|_, _| [0; 4]);
        }),
        ("draw-invalid-format-range-domain-and-state", |r| {
            r.prepare_draw(true, 0);
            for bad in [
                (0x1160, 0),
                (0x1c00, 0x1020),
                (0x1f04, 0xd10),
                (0x12cc, 1),
                (0x1360, 1),
                (0x1918, 1),
                (0x1380, 1),
                (0x1a00, 1),
                (0x121c, 2),
                (0x13ac, 1),
                (0xa00, 0),
                (0x2040, 1),
                (0x2000, 1),
                (0x2044, 0xa01),
            ] {
                let n = r.draw_program(&[bad, (0x1214, 0x40060000)]);
                assert_eq!(r.submit(2, 0, 0, 0, n), 4, "{bad:?}");
                r.verify_image(|_, _| [0; 4]);
            }
            r.draw_program(&[]);
            r.m.write_u32(0x8d0c, 0).unwrap();
            assert_eq!(r.submit(2, 0, 0, 0, 126), 4);
            r.m.write_u32(0x8d0c, 1f32.to_bits()).unwrap();
            r.m.write_u32(0x8d00, f32::MIN_POSITIVE.to_bits()).unwrap();
            assert_eq!(r.submit(2, 0, 0, 0, 126), 4);
            assert_eq!(r.read(r.point), 0);
        }),
        ("draw-readonly-target-rejected", |r| {
            r.prepare_draw(false, 0);
            // Disable the clear launch so this rejection reaches draw writes.
            r.m.write_u32(0x8000 + 17 * 8, 0x20010040).unwrap();
            assert_eq!(r.submit(2, 0, 0, 0, 126), 4);
            r.verify_image(|_, _| [0; 4]);
        }),
        ("draw-late-error-cancels-pixels-state-and-fence", |r| {
            r.prepare_draw(true, 0);
            assert_eq!(r.submit(2, 0, 0, 0, 128), 4);
            r.verify_image(|_, _| [0; 4]);
            assert_eq!(r.submit(2, 0, 0, 0x400, 2), 4);
            assert_eq!(r.read(r.point), 0);
        }),
        ("draw-failed-reply-cancels-pixels-and-fence", |r| {
            r.prepare_draw(true, 0);
            assert!(r
                .io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (126 << 10) | 1],
                    101,
                    0x6000
                )
                .is_err());
            r.verify_image(|_, _| [0; 4]);
            assert_eq!(r.read(r.point), 0);
            assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
            r.verify_draw(0);
        }),
        ("draw-output-alias-rejected-before-effects", |r| {
            r.prepare_draw(true, 0);
            assert_eq!(
                r.io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (126 << 10) | 1],
                    1,
                    0x8800
                )
                .unwrap(),
                4
            );
            r.verify_image(|_, _| [0; 4]);
            assert_eq!(r.read(r.point), 0);
        }),
        ("draw-active-tls-alias-rejected-before-effects", |r| {
            r.prepare_draw(true, 0);
            assert_eq!(r.io(r.nv, 0xc0080101, &[4096, 0]), 0);
            let obj = r.m.read_u32(0x6004).unwrap();
            assert_eq!(
                r.io(r.nv, 0xc0200104, &[obj, 0, 1, 4096, 0, 0, 0x2000, 0]),
                0
            );
            assert_eq!(r.io(r.asfd, MAP, &[0, 0, obj, 0, 0, 0, 0, 0, 0, 0]), 0);
            let n = r.draw_program(&[(0x804, 0x1000), (0x1214, 0x40060000)]);
            assert!(r
                .io_at(
                    r.channel,
                    SUBMIT,
                    &[0, 0, 1, 2, 0, 0, 0, (n << 10) | 1],
                    1,
                    0x6000
                )
                .is_err());
            r.verify_image(|_, _| [0; 4]);
            assert_eq!(r.read(r.point), 0);
        }),
        ("draw-closed-owners-and-cloned-client-retained", |r| {
            r.prepare_draw(true, 0);
            assert_eq!(r.close(r.nv), 0);
            assert_eq!(r.close(r.asfd), 0);
            r.clone_client();
            assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
            r.verify_draw(0);
            assert_eq!(r.close(r.channel), 0);
            assert_eq!(r.read(r.point), 1);
        }),
        ("draw-cpu-reuse-does-not-redirect-inputs-or-target", |r| {
            r.prepare_draw(true, 0);
            let old = r.m.pin(0x8000, 4096, Permissions::READ_WRITE).unwrap();
            r.m.map_alias(0xa000, &old, Permissions::READ_WRITE)
                .unwrap();
            drop(old);
            r.m.unmap(0x8000, 4096).unwrap();
            r.m.map(0x8000, vec![0x55; 4096], Permissions::READ_WRITE)
                .unwrap();
            assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
            r.verify_image(|_, _| [0x55; 4]);
            r.verify(0xa800, 0xff00ff00ff00ff00);
        }),
        ("draw-input-output-feedback-rejected", |r| {
            r.prepare_draw(true, 0);
            let n = r.draw_program(&[(0x804, 0xa00), (0x1214, 0x40060000)]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 4);
            r.verify_image(|_, _| [0; 4]);
            assert_eq!(r.read(r.point), 0);
        }),
        (
            "draw-degenerate-triangles-complete-without-fragments",
            |r| {
                r.prepare_draw(true, 0);
                for vertex in 0..6 {
                    r.m.write(0x8d00 + vertex * 16, &words(&[0, 0, 0, 0x3f800000]))
                        .unwrap();
                }
                assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
                r.verify_image(|_, _| [0, 0, 0, 255]);
                assert_eq!(r.read(r.point), 1);
            },
        ),
        ("draw-shared-operation-budget-is-atomic", |r| {
            r.prepare_draw(true, 0);
            let n = r.draw_program(&vec![(0x1214, 0x40060000); 64]);
            assert_eq!(r.submit(2, 0, 0, 0, n), 4);
            r.verify_image(|_, _| [0; 4]);
            assert_eq!(r.read(r.point), 0);
        }),
    ];
    cases
        .iter()
        .map(|(name, test)| {
            let setup = catch_unwind(Rig::new);
            let mut r = match setup {
                Ok(r) => r,
                Err(error) => {
                    return CaseResult {
                        name,
                        passed: false,
                        ipc_calls: 0,
                        verified_bytes: 0,
                        handles_after_exit: None,
                        error: panic_text(error),
                    }
                }
            };
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                test(&mut r);
                r.finish();
            }));
            let passed = outcome.is_ok();
            let error = outcome.err().map(panic_text).unwrap_or_default();
            CaseResult {
                name,
                passed,
                ipc_calls: r.k.ipc_records().len(),
                verified_bytes: r.verified,
                handles_after_exit: passed.then(|| r.k.live_handle_count()),
                error,
            }
        })
        .collect()
}

fn panic_text(error: Box<dyn std::any::Any + Send>) -> String {
    error
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| error.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "NV reference panic".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn b197_completion_points_validate_ownership_and_declared_count_before_commit() {
        use super::*;
        let mut r = Rig::new();
        r.prepare(true, false);
        assert_eq!(r.io(r.channel, ALLOC_CONTEXT, &[0xb197, 0, 0, 0]), 0);
        let point = r.point;
        for (id, count, expected) in [(point + 1, 2, 2), (point, 1, 2), (point, 2, 0)] {
            r.program(&[
                0x20010000,
                0xb197,
                0x200100b2,
                point,
                0x200100b2,
                id | 0x110000,
            ]);
            assert_eq!(r.submit(0x100, 0, count, 0, 6), expected);
            assert_eq!(r.read(point), if expected == 0 { 2 } else { 0 });
        }
    }

    #[derive(Debug)]
    struct Host {
        calls: std::cell::Cell<u32>,
        fail: std::cell::Cell<bool>,
    }
    impl emulator_gpu::GraphicsBackend for Host {
        fn render(&self, f: &emulator_gpu::GraphicsFrame) -> Result<(), String> {
            self.calls.set(self.calls.get() + 1);
            assert_eq!(f.pixels.len(), 512);
            if self.fail.get() {
                Err("injected host completion failure".into())
            } else {
                Ok(())
            }
        }
    }
    #[test]
    fn live_completion_runs_after_reply_preflight_and_failed_completion_can_retry() {
        use super::*;
        let host = std::rc::Rc::new(Host {
            calls: std::cell::Cell::new(0),
            fail: std::cell::Cell::new(true),
        });
        let mut r = Rig::with_graphics(Some(host.clone()));
        r.prepare_draw(true, 0);
        let input = [0, 0, 1, 2, 0, 0, 0, (126 << 10) | 1];
        assert!(r.io_at(r.channel, SUBMIT, &input, 101, 0x6000).is_err());
        assert_eq!(host.calls.get(), 0);
        assert_eq!(r.submit(2, 0, 0, 0, 128), 4);
        assert_eq!(host.calls.get(), 0);
        assert!(r.io_at(r.channel, SUBMIT, &input, 1, 0x6000).is_err());
        assert_eq!(host.calls.get(), 1);
        r.verify_image(|_, _| [0; 4]);
        assert_eq!(r.read(r.point), 0);
        host.fail.set(false);
        assert_eq!(r.submit(2, 0, 0, 0, 126), 0);
        assert_eq!(host.calls.get(), 2);
        assert_eq!(r.read(r.point), 1);
        r.verify_draw(0);
        r.finish();
    }
    #[test]
    fn integrated_nv_protocol_cases_pass() {
        let cases = super::run();
        assert_eq!(cases.len(), 55);
        for case in cases {
            assert!(case.passed, "{}: {}", case.name, case.error)
        }
    }
}
