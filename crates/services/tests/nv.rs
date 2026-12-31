use emulator_a64::Cpu;
use emulator_ipc::Request;
use emulator_kernel::{
    service::{Service, ServiceContext, ServiceError, ServiceReply},
    Kernel, KernelError, CURRENT_PROCESS_HANDLE, SVC_CLOSE_HANDLE, SVC_CONNECT_TO_NAMED_PORT,
    SVC_CREATE_TRANSFER_MEMORY, SVC_SEND_SYNC_REQUEST,
};
use emulator_memory::{AddressSpace, Permissions};
use emulator_services::NvDriver;
struct Rig {
    k: Kernel,
    c: Cpu,
    m: AddressSpace,
    tmem: u32,
    session: u32,
}
impl Rig {
    fn new(permission: u64, service: Box<dyn Service>) -> Self {
        let mut k = Kernel::default();
        let mut c = Cpu::new(0, 0);
        let mut m = AddressSpace::default();
        m.map(0x1000, b"nv:\0".to_vec(), Permissions::READ).unwrap();
        m.map(0x2000, vec![0; 256], Permissions::READ_WRITE)
            .unwrap();
        m.map(0x4000, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        m.write_u64(0x4000, 42).unwrap();
        c.x[1] = 0x4000;
        c.x[2] = 4096;
        c.x[3] = permission;
        k.dispatch(SVC_CREATE_TRANSFER_MEMORY, &mut c, &mut m)
            .unwrap();
        let tmem = c.x[1] as u32;
        k.register_named_port("nv:", service).unwrap();
        c.tpidrro_el0 = 0x2000;
        c.x[1] = 0x1000;
        k.dispatch(SVC_CONNECT_TO_NAMED_PORT, &mut c, &mut m)
            .unwrap();
        let session = c.x[1] as u32;
        Self {
            k,
            c,
            m,
            tmem,
            session,
        }
    }
    fn request(
        &mut self,
        command: u32,
        size: u32,
        process: u32,
        tmem: u32,
    ) -> Result<(), KernelError> {
        let mut b = [0; 256];
        b[..4].copy_from_slice(&4_u32.to_le_bytes());
        b[4..8].copy_from_slice(&0x80000009_u32.to_le_bytes());
        b[8..12].copy_from_slice(&4_u32.to_le_bytes());
        b[12..16].copy_from_slice(&process.to_le_bytes());
        b[16..20].copy_from_slice(&tmem.to_le_bytes());
        b[32..36].copy_from_slice(b"SFCI");
        b[40..44].copy_from_slice(&command.to_le_bytes());
        b[48..52].copy_from_slice(&size.to_le_bytes());
        self.call(&b)
    }
    fn call(&mut self, b: &[u8]) -> Result<(), KernelError> {
        self.m.write(0x2000, b).unwrap();
        self.c.x[0] = self.session as u64;
        self.k
            .dispatch(SVC_SEND_SYNC_REQUEST, &mut self.c, &mut self.m)
            .map(|_| ())
    }
    fn close(&mut self, handle: u32) {
        self.c.x[0] = handle as u64;
        self.k
            .dispatch(SVC_CLOSE_HANDLE, &mut self.c, &mut self.m)
            .unwrap();
        assert_eq!(self.c.x[0], 0);
    }
    fn initialize(&mut self) -> Result<(), KernelError> {
        self.request(3, 4096, CURRENT_PROCESS_HANDLE, self.tmem)
    }
}
#[test]
fn initialized_nv_client_retains_copied_memory_through_guest_close_and_session_clone() {
    let mut r = Rig::new(0, Box::new(NvDriver::default()));
    r.initialize().unwrap();
    assert_eq!(r.k.ipc_records()[0].copy_handles, 2);
    assert_eq!(r.m.read_u32(0x2018).unwrap(), 0);
    r.close(r.tmem);
    assert_eq!(r.k.live_transfer_memory_count(), 1);
    assert!(r.m.read_u64(0x4000).is_err());
    let mut b = [0; 256];
    b[..4].copy_from_slice(&5_u32.to_le_bytes());
    b[4..8].copy_from_slice(&8_u32.to_le_bytes());
    b[16..20].copy_from_slice(b"SFCI");
    b[24..28].copy_from_slice(&2_u32.to_le_bytes());
    r.call(&b).unwrap();
    let clone = r.m.read_u32(0x200c).unwrap();
    r.close(r.session);
    assert!(r.m.read_u64(0x4000).is_err());
    r.close(clone);
    assert_eq!(r.k.live_transfer_memory_count(), 0);
    assert_eq!(r.m.lent_bytes(), 0);
    assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
}
#[test]
fn invalid_copy_ids_types_order_and_size_never_adopt_a_transfer_arena() {
    for case in 0..5 {
        let mut r = Rig::new(0, Box::new(NvDriver::default()));
        let result = match case {
            0 => r.request(3, 8192, CURRENT_PROCESS_HANDLE, r.tmem),
            1 => r.request(3, 4096, 0xdead, r.tmem),
            2 => r.request(3, 4096, r.tmem, CURRENT_PROCESS_HANDLE),
            3 => r.request(3, 4096, r.session, r.tmem),
            _ => r.request(3, 4096, CURRENT_PROCESS_HANDLE, 0xffff8000),
        };
        assert!(result.is_err());
        assert!(r.k.ipc_records().is_empty());
        r.close(r.tmem);
        assert_eq!(r.k.live_transfer_memory_count(), 0);
        assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
        if case == 1 {
            assert!(matches!(result, Err(KernelError::Handle(_))));
        }
        if case == 3 {
            assert!(matches!(result, Err(KernelError::UnsupportedCopyHandle(_))));
        }
    }
}
#[test]
fn unsupported_permissions_duplicate_initialization_and_device_calls_fail_explicitly() {
    let mut r = Rig::new(1, Box::new(NvDriver::default()));
    assert_eq!(
        r.initialize(),
        Err(KernelError::Service(ServiceError::InvalidTransferMemory))
    );
    r.close(r.tmem);
    assert_eq!(
        r.m.query(0x4000).unwrap().permissions,
        Permissions::READ_WRITE
    );
    let mut r = Rig::new(0, Box::new(NvDriver::default()));
    r.initialize().unwrap();
    assert_eq!(
        r.initialize(),
        Err(KernelError::Service(ServiceError::AlreadyInitialized))
    );
    assert!(r.request(4, 4096, CURRENT_PROCESS_HANDLE, r.tmem).is_err());
}
#[derive(Clone, Debug, Default)]
struct Oversized {
    nv: NvDriver,
}
impl Service for Oversized {
    fn clone_for_request(&self) -> Box<dyn Service> {
        Box::new(self.clone())
    }
    fn dispatch(&mut self, r: &Request) -> Result<ServiceReply, ServiceError> {
        self.nv.dispatch(r)
    }
    fn prepare(
        &mut self,
        r: &Request,
        c: &ServiceContext<'_>,
    ) -> Result<ServiceReply, ServiceError> {
        let mut request = r.clone();
        request.command_id = 3;
        let mut reply = self.nv.prepare(&request, c)?;
        if r.command_id == 99 {
            reply.data = vec![0; 300];
        }
        Ok(reply)
    }
}
#[test]
fn rejected_reply_releases_candidate_copied_objects_without_initializing_live_state() {
    let mut r = Rig::new(0, Box::new(Oversized::default()));
    assert!(matches!(
        r.request(99, 4096, CURRENT_PROCESS_HANDLE, r.tmem),
        Err(KernelError::Ipc(_))
    ));
    assert!(r.k.ipc_records().is_empty());
    r.initialize().unwrap();
    r.close(r.tmem);
    assert!(r.m.read_u64(0x4000).is_err());
    r.close(r.session);
    assert_eq!(r.k.live_transfer_memory_count(), 0);
    assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
}
#[test]
fn unwritable_reply_and_unhandled_copies_do_not_retain_service_references() {
    let mut r = Rig::new(0, Box::new(NvDriver::default()));
    let mut b = [0; 256];
    b[..4].copy_from_slice(&4_u32.to_le_bytes());
    b[4..8].copy_from_slice(&0x80000009_u32.to_le_bytes());
    b[8..12].copy_from_slice(&4_u32.to_le_bytes());
    b[12..16].copy_from_slice(&CURRENT_PROCESS_HANDLE.to_le_bytes());
    b[16..20].copy_from_slice(&r.tmem.to_le_bytes());
    b[32..36].copy_from_slice(b"SFCI");
    b[40..44].copy_from_slice(&3_u32.to_le_bytes());
    b[48..52].copy_from_slice(&4096_u32.to_le_bytes());
    r.m.write(0x2000, &b).unwrap();
    r.m.protect(0x2000, 256, Permissions::READ).unwrap();
    r.c.x[0] = r.session as u64;
    assert!(r
        .k
        .dispatch(SVC_SEND_SYNC_REQUEST, &mut r.c, &mut r.m)
        .is_err());
    r.close(r.tmem);
    assert_eq!(r.k.live_transfer_memory_count(), 0);
    assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
}

#[test]
fn services_without_copy_handle_contracts_reject_them_before_mutation() {
    let mut r = Rig::new(0, Box::new(emulator_services::DiagnosticCounter::default()));
    assert_eq!(
        r.request(4, 4096, CURRENT_PROCESS_HANDLE, r.tmem),
        Err(KernelError::Service(ServiceError::InvalidCopyHandleCount(
            2
        )))
    );
    r.close(r.tmem);
    assert_eq!(r.k.live_transfer_memory_count(), 0);
    assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
}

fn words(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| v.to_le_bytes()).collect()
}
fn message(
    command: u32,
    data: &[u32],
    input: Option<(u32, u32)>,
    output: Option<(u32, u32)>,
) -> [u8; 256] {
    let mut b = [0; 256];
    b[..4].copy_from_slice(
        &(4 | (u32::from(input.is_some()) << 20) | (u32::from(output.is_some()) << 24))
            .to_le_bytes(),
    );
    b[4..8].copy_from_slice(&(8 + data.len() as u32).to_le_bytes());
    let mut cursor = 8;
    for (address, size) in [input, output].into_iter().flatten() {
        b[cursor..cursor + 4].copy_from_slice(&size.to_le_bytes());
        b[cursor + 4..cursor + 8].copy_from_slice(&address.to_le_bytes());
        cursor += 12;
    }
    let cmif = (cursor + 15) & !15;
    b[cmif..cmif + 4].copy_from_slice(b"SFCI");
    b[cmif + 8..cmif + 12].copy_from_slice(&command.to_le_bytes());
    b[cmif + 16..cmif + 16 + data.len() * 4].copy_from_slice(&words(data));
    b
}
impl Rig {
    fn device_rig(service: Box<dyn Service>) -> Self {
        let mut r = Self::new(0, service);
        r.m.map(0x6000, vec![0; 4096], Permissions::READ_WRITE)
            .unwrap();
        r.initialize().unwrap();
        r
    }
    fn open_device(&mut self, path: &[u8], command: u32) -> (u32, u32) {
        self.m.write(0x6000, path).unwrap();
        self.call(&message(
            command,
            &[],
            Some((0x6000, path.len() as u32)),
            None,
        ))
        .unwrap();
        (
            self.m.read_u32(0x2020).unwrap(),
            self.m.read_u32(0x2024).unwrap(),
        )
    }
    fn ioctl(&mut self, fd: u32, code: u32, args: &[u32], command: u32) -> u32 {
        self.m.write(0x6000, &words(args)).unwrap();
        let size = args.len() as u32 * 4;
        self.call(&message(
            command,
            &[fd, code],
            Some((0x6000, size)),
            Some((0x6000, size)),
        ))
        .unwrap();
        self.m.read_u32(0x2020).unwrap()
    }
    fn close_fd(&mut self, fd: u32) -> u32 {
        self.call(&message(2, &[fd], None, None)).unwrap();
        self.m.read_u32(0x2020).unwrap()
    }
}
#[test]
fn nvmap_client_shares_fds_through_clone_and_lends_until_last_receiver_close() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let (fd, error) = r.open_device(b"/dev/nvmap", 0);
    assert_eq!((fd, error), (1, 0));
    let mut clone = message(2, &[], None, None);
    clone[..4].copy_from_slice(&5_u32.to_le_bytes());
    r.call(&clone).unwrap();
    let cloned = r.m.read_u32(0x200c).unwrap();
    r.close(r.session);
    r.session = cloned;
    r.close(r.tmem);
    assert_eq!(r.ioctl(fd, 0xc0080101, &[8192, 0], 1), 0);
    let handle = r.m.read_u32(0x6004).unwrap();
    assert_eq!(handle, 1);
    assert_eq!(r.ioctl(fd, 0xc00c0109, &[handle, 1, 99], 1), 0);
    assert_eq!(r.m.read_u32(0x6008).unwrap(), 8192);
    assert_eq!(r.ioctl(fd, 0xc0180105, &[handle, 0, 99, 99, 99, 99], 1), 0);
    assert_eq!(r.m.read_u64(0x6008).unwrap(), 0);
    assert_eq!(r.m.read_u32(0x6010).unwrap(), 8192);
    assert_eq!(r.m.read_u32(0x6014).unwrap(), 0);
    assert_eq!(r.ioctl(fd, 0xc00c0109, &[handle, 1, 99], 1), 4);
    assert_eq!(r.m.read_u32(0x6008).unwrap(), 99);
    assert_eq!(r.close_fd(fd), 0);
    assert_eq!(r.close_fd(fd), 4);
    assert!(r.m.read_u64(0x4000).is_err());
    r.close(r.session);
    assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
    assert_eq!(r.k.live_transfer_memory_count(), 0);
}
#[test]
fn nvmap_rejects_unknown_devices_ioctls_handles_sizes_and_malformed_buffers() {
    let mut r = Rig::new(0, Box::new(NvDriver::default()));
    r.m.map(0x6000, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    assert_eq!(r.open_device(b"/dev/nvmap", 0), (0, 3));
    r.initialize().unwrap();
    for path in [b"/dev/nvhost-unknown".as_slice(), b"/dev/nvmap\0", b"\xff"] {
        let result = r.open_device(path, 0);
        assert_eq!(result.0, 0);
        assert_eq!(result.1, if path == b"/dev/nvhost-unknown" { 2 } else { 4 });
    }
    assert!(r.call(&message(0, &[], Some((0x6000, 0)), None)).is_err());
    let fd = r.open_device(b"/dev/nvmap", 0).0;
    // Zero is rejected; other sizes are rounded up to whole pages (below).
    assert_eq!(r.ioctl(fd, 0xc0080101, &[0, 77], 1), 4);
    assert_eq!(r.m.read_u32(0x6004).unwrap(), 77);
    assert_eq!(r.ioctl(999, 0xc0080101, &[4096, 77], 1), 4);
    assert_eq!(r.ioctl(fd, 0xc008010d, &[1, 2, 3, 4, 5, 6, 7, 8], 1), 2);
    assert_eq!(r.m.read_u32(0x601c).unwrap(), 8);
    // GET_ID / FROM_ID of an unknown handle.
    assert_eq!(r.ioctl(fd, 0xc008010e, &[0, 1], 1), 4);
    assert_eq!(r.ioctl(fd, 0xc0080103, &[1, 0], 1), 4);
    assert_eq!(r.ioctl(fd, 0xc0080101, &[4096, 77], 1), 0);
    let handle = r.m.read_u32(0x6004).unwrap();
    assert_eq!(handle, 1);
    assert_eq!(r.ioctl(fd, 0xc00c0109, &[handle, 3, 77], 1), 2);
    assert_eq!(r.m.read_u32(0x6008).unwrap(), 77);
    assert_eq!(r.ioctl(fd, 0xc0180105, &[handle, 1, 0, 0, 0, 0], 1), 4);
    assert_eq!(r.ioctl(fd, 0xc00c0109, &[handle, 1, 77], 1), 0);
    assert_eq!(r.m.read_u32(0x6008).unwrap(), 4096);
    // A readable input cannot grant an output write, nor can B alias the reply.
    for output in [(0x2000, 8), (0x7000, 8)] {
        assert!(r
            .call(&message(
                1,
                &[fd, 0xc0080101],
                Some((0x6000, 8)),
                Some(output)
            ))
            .is_err());
    }
    r.m.protect(0x6000, 4096, Permissions::READ).unwrap();
    assert!(r
        .call(&message(
            1,
            &[fd, 0xc0080101],
            Some((0x6000, 8)),
            Some((0x6000, 8))
        ))
        .is_err());
    r.m.protect(0x6000, 4096, Permissions::READ_WRITE).unwrap();
    assert_eq!(r.ioctl(fd, 0xc0080101, &[4096], 1), 4);
    assert_eq!(r.ioctl(fd, 0xc0080101, &[4096, 0], 1), 0);
    assert_eq!(r.m.read_u32(0x6004).unwrap(), 2);
}
#[derive(Clone, Debug, Default)]
struct FailedDeviceReply(NvDriver);
impl Service for FailedDeviceReply {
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
        let mut adjusted = r.clone();
        if r.command_id >= 100 {
            adjusted.command_id -= 100;
        }
        let mut reply = self.0.prepare(&adjusted, c)?;
        if r.command_id >= 100 {
            reply.data = vec![0; 300];
        }
        Ok(reply)
    }
}
#[test]
fn failed_nvmap_replies_rollback_fds_objects_free_and_output_bytes() {
    let mut r = Rig::device_rig(Box::new(FailedDeviceReply::default()));
    r.m.write(0x6000, b"/dev/nvmap").unwrap();
    assert!(matches!(
        r.call(&message(100, &[], Some((0x6000, 10)), None)),
        Err(KernelError::Ipc(_))
    ));
    let fd = r.open_device(b"/dev/nvmap", 0).0;
    assert_eq!(fd, 1);
    r.m.write(0x6000, &words(&[4096, 77])).unwrap();
    assert!(matches!(
        r.call(&message(
            101,
            &[fd, 0xc0080101],
            Some((0x6000, 8)),
            Some((0x6000, 8))
        )),
        Err(KernelError::Ipc(_))
    ));
    assert_eq!(r.m.read_u32(0x6004).unwrap(), 77);
    assert_eq!(r.ioctl(fd, 0xc0080101, &[4096, 0], 1), 0);
    assert_eq!(r.m.read_u32(0x6004).unwrap(), 1);
    r.m.write(0x6000, &words(&[1, 0, 77, 77, 77, 77])).unwrap();
    assert!(matches!(
        r.call(&message(
            101,
            &[fd, 0xc0180105],
            Some((0x6000, 24)),
            Some((0x6000, 24))
        )),
        Err(KernelError::Ipc(_))
    ));
    assert_eq!(r.m.read_u64(0x6008).unwrap(), 0x4d0000004d);
    assert_eq!(r.ioctl(fd, 0xc00c0109, &[1, 1, 0], 1), 0);
    assert_eq!(r.m.read_u32(0x6008).unwrap(), 4096);
    assert!(matches!(
        r.call(&message(102, &[fd], None, None)),
        Err(KernelError::Ipc(_))
    ));
    assert_eq!(r.close_fd(fd), 0);
}
#[test]
fn nvmap_fd_and_object_quotas_release_without_reusing_stale_ids() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    for fd in 1..=16 {
        assert_eq!(r.open_device(b"/dev/nvmap", 0), (fd, 0));
    }
    assert_eq!(r.open_device(b"/dev/nvmap", 0), (0, 6));
    assert_eq!(r.close_fd(1), 0);
    assert_eq!(r.open_device(b"/dev/nvmap", 0), (17, 0));
    assert_eq!(r.ioctl(1, 0xc0080101, &[4096, 0], 1), 4);
    // Per-fd object cap: 4096 (NVN allocates one object per memory pool).
    for handle in 1..=4096 {
        assert_eq!(r.ioctl(17, 0xc0080101, &[4096, 0], 1), 0);
        assert_eq!(r.m.read_u32(0x6004).unwrap(), handle);
    }
    assert_eq!(r.ioctl(17, 0xc0080101, &[4096, 0], 1), 6);
    assert_eq!(r.ioctl(17, 0xc0180105, &[1, 0, 0, 0, 0, 0], 1), 0);
    assert_eq!(r.ioctl(17, 0xc0080101, &[4096, 0], 1), 0);
    assert_eq!(r.m.read_u32(0x6004).unwrap(), 4097);
    // A separate device descriptor cannot use another descriptor's object.
    assert_eq!(r.ioctl(2, 0xc00c0109, &[4097, 1, 0], 1), 4);
    assert_eq!(r.close_fd(17), 0);
    assert_eq!(r.ioctl(17, 0xc00c0109, &[4097, 1, 0], 1), 4);
}

#[test]
fn nvmap_ioctl_writes_only_granted_b_and_rejects_mismatched_sizes_without_allocating() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let fd = r.open_device(b"/dev/nvmap", 0).0;
    let original = words(&[4096, 77]);
    r.m.write(0x6000, &original).unwrap();
    r.m.write(0x6100, &[0xaa; 12]).unwrap();
    r.call(&message(
        1,
        &[fd, 0xc0080101],
        Some((0x6000, 8)),
        Some((0x6100, 12)),
    ))
    .unwrap();
    assert_eq!(r.m.read_u32(0x2020).unwrap(), 4);
    let mut output = [0; 12];
    r.m.read(0x6100, &mut output).unwrap();
    assert_eq!(output, [0xaa; 12]);
    r.call(&message(
        1,
        &[fd, 0xc0080101],
        Some((0x6000, 8)),
        Some((0x6100, 8)),
    ))
    .unwrap();
    assert_eq!(r.m.read_u32(0x2020).unwrap(), 0);
    r.m.read(0x6100, &mut output).unwrap();
    assert_eq!(&output[..8], words(&[4096, 1]));
    assert_eq!(&output[8..], &[0xaa; 4]);
    let mut input = [0; 8];
    r.m.read(0x6000, &mut input).unwrap();
    assert_eq!(input.as_slice(), original);
}

#[test]
fn nvmap_import_and_free_rejected_replies_preserve_pin_lifetimes_and_output() {
    let mut r = Rig::device_rig(Box::new(FailedDeviceReply::default()));
    let fd = r.open_device(b"/dev/nvmap", 0).0;
    r.m.map(0x8000, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    assert_eq!(r.ioctl(fd, 0xc0080101, &[4096, 0], 1), 0);
    let args = words(&[1, 0, 1, 0, 0, 0, 0x8000, 0]);
    r.m.write(0x6000, &args).unwrap();
    assert!(matches!(
        r.call(&message(
            101,
            &[fd, 0xc0200104],
            Some((0x6000, 32)),
            Some((0x6000, 32))
        )),
        Err(KernelError::Ipc(_))
    ));
    let mut actual = [0; 32];
    r.m.read(0x6000, &mut actual).unwrap();
    assert_eq!(actual.as_slice(), args);
    let lease = r.m.lend(0x8000, 4096, Permissions::NONE).unwrap();
    drop(lease);
    assert_eq!(
        r.ioctl(fd, 0xc0200104, &[1, 0, 1, 0, 0, 0, 0x8000, 0], 1),
        0
    );
    assert!(r.m.lend(0x8000, 4096, Permissions::NONE).is_err());
    r.m.write(0x6000, &words(&[1, 0, 77, 77, 77, 77])).unwrap();
    assert!(matches!(
        r.call(&message(
            101,
            &[fd, 0xc0180105],
            Some((0x6000, 24)),
            Some((0x6000, 24))
        )),
        Err(KernelError::Ipc(_))
    ));
    assert_eq!(r.m.read_u64(0x6008).unwrap(), 0x4d0000004d);
    assert!(r.m.lend(0x8000, 4096, Permissions::NONE).is_err());
    assert!(matches!(
        r.call(&message(102, &[fd], None, None)),
        Err(KernelError::Ipc(_))
    ));
    assert!(r.m.lend(0x8000, 4096, Permissions::NONE).is_err());
    assert_eq!(r.ioctl(fd, 0xc0180105, &[1, 0, 0, 0, 0, 0], 1), 0);
    assert_eq!(r.m.read_u64(0x6008).unwrap(), 0x8000);
    let lease = r.m.lend(0x8000, 4096, Permissions::NONE).unwrap();
    drop(lease);
    assert_eq!(r.ioctl(fd, 0xc0080101, &[4097, 77], 1), 0);
    assert_eq!(r.m.read_u32(0x6004).unwrap(), 2);
    // The id of handle 2 resolves back to handle 2.
    assert_eq!(r.ioctl(fd, 0xc008010e, &[0, 2], 1), 0);
    let id = r.m.read_u32(0x6000).unwrap();
    assert_eq!(r.ioctl(fd, 0xc0080103, &[id, 0], 1), 0);
    assert_eq!(r.m.read_u32(0x6004).unwrap(), 2);
}
/// 32 objects of this size fill the 4 GiB import cap.
const QUOTA_OBJECT: usize = 128 * 1024 * 1024;
#[test]
fn nvmap_client_import_quota_counts_all_devices_and_free_and_close_reclaim_it() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let fd1 = r.open_device(b"/dev/nvmap", 0).0;
    let fd2 = r.open_device(b"/dev/nvmap", 0).0;
    r.m.map(0x100000, vec![0; QUOTA_OBJECT], Permissions::READ_WRITE)
        .unwrap();
    for handle in 1..=32 {
        assert_eq!(r.ioctl(fd1, 0xc0080101, &[QUOTA_OBJECT as u32, 0], 1), 0);
        assert_eq!(
            r.ioctl(fd1, 0xc0200104, &[handle, 0, 1, 4096, 0, 0, 0x100000, 0], 1),
            0
        );
    }
    assert_eq!(r.ioctl(fd2, 0xc0080101, &[QUOTA_OBJECT as u32, 0], 1), 0);
    assert_eq!(
        r.ioctl(fd2, 0xc0200104, &[33, 0, 1, 4096, 0, 0, 0x100000, 0], 1),
        6
    );
    assert_eq!(r.ioctl(fd1, 0xc0180105, &[1, 0, 0, 0, 0, 0], 1), 0);
    assert_eq!(
        r.ioctl(fd2, 0xc0200104, &[33, 0, 1, 4096, 0, 0, 0x100000, 0], 1),
        0
    );
    let baseline = r.m.resident_bytes();
    r.m.unmap(0x100000, QUOTA_OBJECT).unwrap();
    assert_eq!(r.m.resident_bytes(), baseline);
    assert_eq!(r.close_fd(fd1), 0);
    assert_eq!(r.m.resident_bytes(), baseline);
    assert_eq!(r.close_fd(fd2), 0);
    assert_eq!(r.m.resident_bytes(), baseline - QUOTA_OBJECT);
}

#[test]
fn final_nv_receiver_close_releases_imports_after_caller_close_and_session_clone() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let fd = r.open_device(b"/dev/nvmap", 0).0;
    r.m.map(0x8000, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    assert_eq!(r.ioctl(fd, 0xc0080101, &[4096, 0], 1), 0);
    assert_eq!(
        r.ioctl(fd, 0xc0200104, &[1, 0, 1, 4096, 0, 0, 0x8000, 0], 1),
        0
    );
    let mut clone = message(2, &[], None, None);
    clone[..4].copy_from_slice(&5_u32.to_le_bytes());
    r.call(&clone).unwrap();
    let alias = r.m.read_u32(0x200c).unwrap();
    r.close(r.tmem);
    r.close(r.session);
    assert!(r.m.read_u64(0x4000).is_err());
    let resident = r.m.resident_bytes();
    r.m.unmap(0x8000, 4096).unwrap();
    assert_eq!(r.m.resident_bytes(), resident);
    r.close(alias);
    assert_eq!(r.m.resident_bytes(), resident - 4096);
    assert_eq!(r.k.live_transfer_memory_count(), 0);
    assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
}

const AS_INIT: u32 = 0x40284109;
const AS_MAP: u32 = 0xc0284106;
const AS_UNMAP: u32 = 0xc0084105;
impl Rig {
    fn initialize_as(&mut self, fd: u32, command: u32) -> Result<u32, KernelError> {
        self.m
            .write(0x6000, &words(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]))
            .unwrap();
        self.call(&message(command, &[fd, AS_INIT], Some((0x6000, 40)), None))?;
        Ok(self.m.read_u32(0x2020).unwrap())
    }
    fn import_object(&mut self, fd: u32, address: u32, size: u32) -> u32 {
        assert_eq!(self.ioctl(fd, 0xc0080101, &[size, 0], 1), 0);
        let handle = self.m.read_u32(0x6004).unwrap();
        assert_eq!(
            self.ioctl(fd, 0xc0200104, &[handle, 0, 1, 4096, 0, 0, address, 0], 1),
            0
        );
        handle
    }
    fn map_object(&mut self, fd: u32, handle: u32) -> (u32, u64) {
        let error = self.ioctl(fd, AS_MAP, &[0, u32::MAX, handle, 0, 0, 0, 0, 0, 0, 0], 1);
        (error, self.m.read_u64(0x6020).unwrap())
    }
}
#[test]
fn nv_address_space_rejected_initialization_map_and_unmap_replies_roll_back_state_and_bytes() {
    let mut r = Rig::device_rig(Box::new(FailedDeviceReply::default()));
    let nv = r.open_device(b"/dev/nvmap", 0).0;
    let asfd = r.open_device(b"/dev/nvhost-as-gpu", 0).0;
    r.m.map(0x8000, vec![42; 4096], Permissions::READ_WRITE)
        .unwrap();
    let handle = r.import_object(nv, 0x8000, 4096);
    assert!(matches!(
        r.initialize_as(asfd, 101),
        Err(KernelError::Ipc(_))
    ));
    assert_eq!(r.map_object(asfd, handle).0, 3);
    assert_eq!(r.initialize_as(asfd, 1).unwrap(), 0);
    assert_eq!(r.initialize_as(asfd, 1).unwrap(), 8);
    let args = words(&[0, u32::MAX, handle, 0, 0, 0, 0, 0, 0, 0]);
    r.m.write(0x6000, &args).unwrap();
    assert!(matches!(
        r.call(&message(
            101,
            &[asfd, AS_MAP],
            Some((0x6000, 40)),
            Some((0x6000, 40))
        )),
        Err(KernelError::Ipc(_))
    ));
    let mut actual = [0; 40];
    r.m.read(0x6000, &mut actual).unwrap();
    assert_eq!(actual.as_slice(), args);
    assert_eq!(r.map_object(asfd, handle), (0, 1 << 32));
    assert_eq!(r.ioctl(nv, 0xc0180105, &[handle, 0, 0, 0, 0, 0], 1), 0);
    assert_eq!(r.m.read_u64(0x6008).unwrap(), 0);
    assert_eq!(r.close_fd(nv), 0);
    let resident = r.m.resident_bytes();
    r.m.unmap(0x8000, 4096).unwrap();
    assert_eq!(r.m.resident_bytes(), resident);
    r.m.write(0x6000, &(1_u64 << 32).to_le_bytes()).unwrap();
    assert!(matches!(
        r.call(&message(
            101,
            &[asfd, AS_UNMAP],
            Some((0x6000, 8)),
            Some((0x6000, 8))
        )),
        Err(KernelError::Ipc(_))
    ));
    assert_eq!(r.m.resident_bytes(), resident);
    assert_eq!(r.m.read_u64(0x6000).unwrap(), 1 << 32);
    assert_eq!(r.ioctl(asfd, AS_UNMAP, &[0, 1], 1), 0);
    assert_eq!(r.m.resident_bytes(), resident - 4096);
    assert_eq!(r.ioctl(asfd, AS_UNMAP, &[0, 1], 1), 4);
}
#[test]
fn nvmap_handles_are_unique_across_fds_but_device_ownership_and_gpu_pins_are_retained() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let fd1 = r.open_device(b"/dev/nvmap", 0).0;
    let fd2 = r.open_device(b"/dev/nvmap", 0).0;
    let asfd = r.open_device(b"/dev/nvhost-as-gpu", 0).0;
    assert_eq!(r.initialize_as(asfd, 1).unwrap(), 0);
    r.m.map(0x8000, vec![42; 4096], Permissions::READ_WRITE)
        .unwrap();
    r.m.map(0xa000, vec![77; 4096], Permissions::READ_WRITE)
        .unwrap();
    let h1 = r.import_object(fd1, 0x8000, 4096);
    let h2 = r.import_object(fd2, 0xa000, 4096);
    assert_eq!((h1, h2), (1, 2));
    assert_eq!(r.ioctl(fd1, 0xc00c0109, &[h2, 1, 0], 1), 4);
    assert_eq!(r.map_object(asfd, h1), (0, 1 << 32));
    assert_eq!(r.map_object(asfd, h2), (0, (1 << 32) + 4096));
    assert_eq!(r.close_fd(fd1), 0);
    assert_eq!(r.map_object(asfd, h1).0, 4);
    let h3 = r.import_object(fd2, 0xa000, 4096);
    assert_eq!(h3, 3);
    let resident = r.m.resident_bytes();
    r.m.unmap(0x8000, 4096).unwrap();
    assert_eq!(r.m.resident_bytes(), resident);
    assert_eq!(r.ioctl(asfd, AS_UNMAP, &[0, 1], 1), 0);
    assert_eq!(r.m.resident_bytes(), resident - 4096);
}
#[test]
fn gpu_mapping_quota_is_shared_by_address_space_devices_and_unmap_reclaims_it() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let nv = r.open_device(b"/dev/nvmap", 0).0;
    let as1 = r.open_device(b"/dev/nvhost-as-gpu", 0).0;
    let as2 = r.open_device(b"/dev/nvhost-as-gpu", 0).0;
    assert_eq!(r.initialize_as(as1, 1).unwrap(), 0);
    assert_eq!(r.initialize_as(as2, 1).unwrap(), 0);
    r.m.map(0x100000, vec![0; QUOTA_OBJECT], Permissions::READ_WRITE)
        .unwrap();
    let h = r.import_object(nv, 0x100000, QUOTA_OBJECT as u32);
    for n in 0..32 {
        assert_eq!(
            r.map_object(as1, h),
            (0, (1 << 32) + n * QUOTA_OBJECT as u64)
        );
    }
    assert_eq!(r.map_object(as2, h).0, 6);
    assert_eq!(r.ioctl(as1, AS_UNMAP, &[0, 1], 1), 0);
    assert_eq!(r.map_object(as2, h), (0, 1 << 32));
    assert_eq!(r.close_fd(as1), 0);
    assert_eq!(r.map_object(as2, h), (0, (1 << 32) + QUOTA_OBJECT as u64));
}
#[test]
fn cloned_receiver_and_rejected_close_keep_gpu_backing_until_final_receiver_close() {
    let mut r = Rig::device_rig(Box::new(FailedDeviceReply::default()));
    let nv = r.open_device(b"/dev/nvmap", 0).0;
    let asfd = r.open_device(b"/dev/nvhost-as-gpu", 0).0;
    assert_eq!(r.initialize_as(asfd, 1).unwrap(), 0);
    r.m.map(0x8000, vec![42; 4096], Permissions::READ_WRITE)
        .unwrap();
    let h = r.import_object(nv, 0x8000, 4096);
    assert_eq!(r.map_object(asfd, h), (0, 1 << 32));
    assert_eq!(r.close_fd(nv), 0);
    let resident = r.m.resident_bytes();
    r.m.unmap(0x8000, 4096).unwrap();
    assert!(matches!(
        r.call(&message(102, &[asfd], None, None)),
        Err(KernelError::Ipc(_))
    ));
    assert_eq!(r.m.resident_bytes(), resident);
    let mut clone = message(2, &[], None, None);
    clone[..4].copy_from_slice(&5_u32.to_le_bytes());
    r.call(&clone).unwrap();
    let alias = r.m.read_u32(0x200c).unwrap();
    r.close(r.tmem);
    r.close(r.session);
    assert_eq!(r.m.resident_bytes(), resident);
    assert!(r.m.read_u64(0x4000).is_err());
    r.close(alias);
    assert_eq!(r.m.resident_bytes(), resident - 4096);
    assert_eq!(r.m.read_u64(0x4000).unwrap(), 42);
    assert_eq!(r.k.live_transfer_memory_count(), 0);
}
#[test]
fn nv_address_space_initialization_requires_input_only_and_rejects_extra_receive_grants() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let asfd = r.open_device(b"/dev/nvhost-as-gpu", 0).0;
    r.m.write(0x6000, &[0; 40]).unwrap();
    assert!(r
        .call(&message(
            1,
            &[asfd, AS_INIT],
            Some((0x6000, 40)),
            Some((0x6000, 40))
        ))
        .is_err());
    assert_eq!(r.initialize_as(asfd, 1).unwrap(), 0);
    assert_eq!(r.ioctl(asfd, 0xc0080101, &[4096, 0], 1), 2);
}

#[test]
fn test_nv_ctrl_gpu_and_characteristics() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let (ctrl_fd, res) = r.open_device(b"/dev/nvhost-ctrl-gpu", 0);
    assert_eq!(res, 0);
    assert!(ctrl_fd > 0);

    // GET_CHARACTERISTICS: 16-byte header + 0xA0-byte nvgpu struct.
    let char_code = 0xc0b04705u32;
    let mut request = [0u8; 0xb0];
    request[0..8].copy_from_slice(&0xa0u64.to_le_bytes());
    request[8..16].copy_from_slice(&0x1234_5678u64.to_le_bytes());
    r.m.write(0x6000, &request).unwrap();
    let reply = r.call(&message(
        1,
        &[ctrl_fd, char_code],
        Some((0x6000, 0xb0)),
        Some((0x6000, 0xb0)),
    ));
    assert!(reply.is_ok());
    let mut out = [0u8; 0xb0];
    r.m.read(0x6000, &mut out).unwrap();
    let word = |at: usize| u32::from_le_bytes(out[at..at + 4].try_into().unwrap());
    assert_eq!(u64::from_le_bytes(out[0..8].try_into().unwrap()), 0xa0);
    assert_eq!(
        u64::from_le_bytes(out[8..16].try_into().unwrap()),
        0x1234_5678
    );
    let c = 16;
    assert_eq!(word(c), 0x120); // arch
    assert_eq!(word(c + 4), 0x0b); // impl
    assert_eq!(word(c + 0x5c), 0xb197); // threed_class (Switch layout)
    assert_eq!(word(c + 0x50), 0x55); // flags
    assert_eq!(word(c + 0x68), 0xa140); // inline_to_memory_class
    assert_eq!(word(c + 0x3c), 0x503); // sm_arch_sm_version
    assert_eq!(word(c + 0x60), 0xb1c0); // compute_class
    assert_eq!(word(c + 0x64), 0xb06f); // gpfifo_class
    assert_eq!(word(c + 0x6c), 0xb0b5); // dma_copy_class
    assert_eq!(&out[c + 0x90..c + 0x95], b"gm20b");

    // Test GET_TPC_MASKS
    let tpc_code = 0x800c4706u32;
    r.m.write(0x6000, &[0u8; 12]).unwrap();
    let tpc_reply = r.call(&message(1, &[ctrl_fd, tpc_code], None, Some((0x6000, 12))));
    assert!(tpc_reply.is_ok());
    let mut tpc_out = [0u8; 12];
    r.m.read(0x6000, &mut tpc_out).unwrap();
    let mask = u32::from_le_bytes(tpc_out[8..12].try_into().unwrap());
    assert_eq!(mask, 0x3);

    // Open channel to allocate syncpoint 1
    let (gpu_fd, res) = r.open_device(b"/dev/nvhost-gpu", 0);
    assert_eq!(res, 0);
    assert!(gpu_fd > 0);

    // Test /dev/nvhost-ctrl SYNC_INCR
    let (ctrl_sync_fd, res) = r.open_device(b"/dev/nvhost-ctrl", 0);
    assert_eq!(res, 0);
    assert!(ctrl_sync_fd > 0);
    let sync_read_code = 0xc0080014u32;
    let sync_incr_code = 0xc0040015u32;

    // Read initial syncpoint 1 value
    r.m.write(0x6000, &[1u8, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    r.call(&message(
        1,
        &[ctrl_sync_fd, sync_read_code],
        Some((0x6000, 8)),
        Some((0x6000, 8)),
    ))
    .unwrap();
    let mut sync_buf = [0u8; 8];
    r.m.read(0x6000, &mut sync_buf).unwrap();
    let val_before = u32::from_le_bytes(sync_buf[4..8].try_into().unwrap());

    // Increment syncpoint 1
    r.m.write(0x6000, &[1u8, 0, 0, 0]).unwrap();
    r.call(&message(
        1,
        &[ctrl_sync_fd, sync_incr_code],
        Some((0x6000, 4)),
        Some((0x6000, 4)),
    ))
    .unwrap();

    // Read new syncpoint 1 value
    r.m.write(0x6000, &[1u8, 0, 0, 0, 0, 0, 0, 0]).unwrap();
    r.call(&message(
        1,
        &[ctrl_sync_fd, sync_read_code],
        Some((0x6000, 8)),
        Some((0x6000, 8)),
    ))
    .unwrap();
    r.m.read(0x6000, &mut sync_buf).unwrap();
    let val_after = u32::from_le_bytes(sync_buf[4..8].try_into().unwrap());
    assert_eq!(val_after, val_before + 1);
}

#[test]
fn test_nv_query_event_and_extended_commands() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let (gpu_fd, res) = r.open_device(b"/dev/nvhost-gpu", 0);
    assert_eq!(res, 0);
    assert!(gpu_fd > 0);

    // Command 4: QueryEvent
    let q_reply = r.call(&message(4, &[gpu_fd, 1], None, None));
    assert!(q_reply.is_ok());

    // Command 8: SetClientPID
    let pid_reply = r.call(&message(8, &[100, 0], None, None));
    assert!(pid_reply.is_ok());

    // Command 13: SetGraphicsFirmwareMemoryMarginEnabled
    let margin_reply = r.call(&message(13, &[1], None, None));
    assert!(margin_reply.is_ok());

    // Command 11 is Ioctl2: it validates its buffers like Ioctl.
    assert!(r
        .call(&message(11, &[gpu_fd, 0x8004_4801], None, None))
        .is_err());

    // Invalid FD query event should return BAD_PARAMETER
    let bad_q = r.call(&message(4, &[9999, 1], None, None));
    assert!(bad_q.is_ok());
}

#[test]
fn failed_opens_and_ioctls_are_tallied_for_diagnostics() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    assert_eq!(r.open_device(b"/dev/nvhost-prof-gpu", 0).1, 2);
    let fd = r.open_device(b"/dev/nvmap", 0).0;
    assert_eq!(r.ioctl(fd, 0xc0080101, &[0, 77], 1), 4);
    assert_eq!(r.ioctl(fd, 0xc0080101, &[0, 77], 1), 4);
    let failures = emulator_services::nv_failures();
    assert!(failures.contains(&(("open /dev/nvhost-prof-gpu".to_owned(), 0, 2), (1, vec![]))));
    assert!(failures.contains(&(("nvmap".to_owned(), 0xc0080101, 4), (2, vec![0, 77]))));
}

#[test]
fn ctrl_gpu_time_reads_the_guest_clock() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let fd = r.open_device(b"/dev/nvhost-ctrl-gpu", 0).0;
    r.m.write(0x6000, &[0xee; 8]).unwrap();
    // _IOR: output-only argument buffer.
    r.call(&message(1, &[fd, 0x80084714], None, Some((0x6000, 8))))
        .unwrap();
    assert_eq!(r.m.read_u32(0x2020).unwrap(), 0);
    let time = r.m.read_u64(0x6000).unwrap();
    assert_ne!(time, 0xeeee_eeee_eeee_eeee, "timestamp written");
    // A wrong-sized argument is rejected.
    r.call(&message(1, &[fd, 0x80044714], None, Some((0x6000, 4))))
        .unwrap();
    assert_ne!(r.m.read_u32(0x2020).unwrap(), 0);
}

#[test]
fn timeslice_groups_bind_each_channel_once() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let tsg = r.open_device(b"/dev/nvhost-tsg-gpu", 0).0;
    let other = r.open_device(b"/dev/nvhost-tsg-gpu", 0).0;
    let channel = r.open_device(b"/dev/nvhost-gpu", 0).0;
    let map = r.open_device(b"/dev/nvmap", 0).0;
    let no_arg = |r: &mut Rig, fd: u32, code: u32| {
        r.call(&message(1, &[fd, code], None, None)).unwrap();
        r.m.read_u32(0x2020).unwrap()
    };
    let bind = |r: &mut Rig, group: u32, fd: u32| {
        r.m.write(0x6000, &fd.to_le_bytes()).unwrap();
        r.call(&message(1, &[group, 0x40045401], Some((0x6000, 4)), None))
            .unwrap();
        r.m.read_u32(0x2020).unwrap()
    };
    let set = |r: &mut Rig, code: u32, value: u32| {
        r.m.write(0x6000, &words(&[value, 0])).unwrap();
        r.call(&message(1, &[tsg, code], Some((0x6000, 8)), None))
            .unwrap();
        r.m.read_u32(0x2020).unwrap()
    };
    assert_eq!(bind(&mut r, tsg, channel), 0);
    assert_eq!(bind(&mut r, tsg, channel), 4, "already bound");
    assert_eq!(bind(&mut r, other, channel), 4, "bound to another group");
    assert_eq!(bind(&mut r, tsg, map), 4, "not a channel");
    assert_eq!(bind(&mut r, tsg, 999), 4);
    assert_eq!(set(&mut r, 0x40085409, 2000), 0, "timeslice");
    assert_eq!(set(&mut r, 0x40085409, 0), 4);
    assert_eq!(set(&mut r, 0x40085408, 2), 0, "interleave high");
    assert_eq!(set(&mut r, 0x40085408, 3), 4);
    for code in [0x5403, 0x5404, 0x5405] {
        assert_eq!(no_arg(&mut r, tsg, code), 0, "{code:#x}");
    }
    assert_eq!(no_arg(&mut r, tsg, 0x5406), 2, "unknown TSG ioctl");
    // Closing the channel leaves its group; a new channel binds anywhere.
    assert_eq!(r.close_fd(channel), 0);
    let channel = r.open_device(b"/dev/nvhost-gpu", 0).0;
    assert_eq!(bind(&mut r, other, channel), 0);
    r.m.write(0x6000, &channel.to_le_bytes()).unwrap();
    r.call(&message(1, &[other, 0x40045402], Some((0x6000, 4)), None))
        .unwrap();
    assert_eq!(r.m.read_u32(0x2020).unwrap(), 0, "unbind");
    assert_eq!(bind(&mut r, tsg, channel), 0);
}

#[test]
fn vsms_mapping_fills_the_ioctl3_inline_buffer() {
    let mut r = Rig::device_rig(Box::new(NvDriver::default()));
    let fd = r.open_device(b"/dev/nvhost-ctrl-gpu", 0).0;
    // Ioctl3 (12): A = argument in, B0 = argument out, B1 = inline output.
    let ioctl3 = |r: &mut Rig, inline_size: u32| {
        r.m.write(0x6000, &[0u8; 8]).unwrap();
        r.m.write(0x6100, &[0xee; 8]).unwrap();
        r.m.write(0x6200, &[0xee; 8]).unwrap();
        let mut b = [0u8; 256];
        b[..4].copy_from_slice(&(4u32 | (1 << 20) | (2 << 24)).to_le_bytes());
        b[4..8].copy_from_slice(&(8u32 + 2).to_le_bytes());
        let mut at = 8;
        for (address, size) in [(0x6000u32, 8u32), (0x6100, 8), (0x6200, inline_size)] {
            b[at..at + 4].copy_from_slice(&size.to_le_bytes());
            b[at + 4..at + 8].copy_from_slice(&address.to_le_bytes());
            at += 12;
        }
        let cmif = (at + 15) & !15;
        b[cmif..cmif + 4].copy_from_slice(b"SFCI");
        b[cmif + 8..cmif + 12].copy_from_slice(&12u32.to_le_bytes());
        b[cmif + 16..cmif + 24].copy_from_slice(&words(&[fd, 0xc0084713]));
        r.call(&b).unwrap();
        r.m.read_u32(0x2020).unwrap()
    };
    assert_eq!(ioctl3(&mut r, 8), 0);
    let mut inline = [0u8; 8];
    r.m.read(0x6200, &mut inline).unwrap();
    assert_eq!(
        inline,
        [0, 0, 0, 1, 0xee, 0xee, 0xee, 0xee],
        "one (gpc, tpc) pair per SM"
    );
    assert_eq!(r.m.read_u64(0x6100).unwrap(), 0, "argument echoed");
    // A short inline buffer gets a prefix.
    assert_eq!(ioctl3(&mut r, 2), 0);
    r.m.read(0x6200, &mut inline).unwrap();
    assert_eq!(inline[..3], [0, 0, 0xee]);
    // Plain Ioctl would need a write through the guest pointer: refused.
    assert_eq!(r.ioctl(fd, 0xc0084713, &[0, 0], 1), 2);
}

#[derive(Default, Debug)]
struct Capture {
    images: std::cell::RefCell<Vec<emulator_services::DisplayImage>>,
    reject: std::cell::Cell<bool>,
}
impl emulator_services::DisplayBackend for Capture {
    fn present(
        &self,
        image: Result<emulator_services::DisplayImage, &'static str>,
    ) -> Result<(), String> {
        let image = image?;
        if self.reject.get() {
            return Err("injected presentation fault".into());
        }
        self.images.borrow_mut().push(image);
        Ok(())
    }
}

impl Rig {
    fn child(&mut self, command: u32, data: &[u32]) -> u32 {
        self.call(&message(command, data, None, None)).unwrap();
        self.m.read_u32(0x200c).unwrap()
    }
    fn producer(&mut self, code: u32, parcel: &[u8], capacity: u32) -> Result<(), KernelError> {
        self.m.write(0x6000, parcel).unwrap();
        self.call(&message(
            0,
            &[1, code, 0],
            Some((0x6000, parcel.len() as u32)),
            Some((0x6400, capacity)),
        ))
    }
}

fn display_rig() -> (
    Rig,
    std::rc::Rc<Capture>,
    emulator_services::DisplayPump,
    u32,
    u32,
    u32,
) {
    use emulator_services::binder::{code::*, producer_request};
    let sink = std::rc::Rc::new(Capture::default());
    let manager = emulator_services::ServiceManager::with_display(sink.clone());
    let pump = manager.display_pump().unwrap();
    let mut r = Rig::new(0, Box::new(manager));
    let mut init = [0; 256];
    init[..12].copy_from_slice(&words(&[4, 0x8000000a, 1]));
    init[32..36].copy_from_slice(b"SFCI");
    r.call(&init).unwrap();
    let nv = r.child(1, &[u32::from_le_bytes(*b"nvdr"), b'v' as u32]);
    let vi = r.child(1, &[u32::from_le_bytes(*b"vi:u"), 0]);
    r.session = nv;
    r.initialize().unwrap();
    r.m.map(0x6000, vec![0; 4096], Permissions::READ_WRITE)
        .unwrap();
    r.m.map(0x8000, vec![0xaa; 4096], Permissions::READ_WRITE)
        .unwrap();
    let fd = r.open_device(b"/dev/nvmap", 0).0;
    let id = r.import_object(fd, 0x8000, 4096);
    r.session = vi;
    r.session = r.child(0, &[]);
    r.session = r.child(100, &[]);
    let binder = r.session;
    r.producer(
        CONNECT,
        &producer_request(|p| {
            p.i32(0).i32(2).i32(0);
        }),
        256,
    )
    .unwrap();
    for slot in 0..2 {
        let mut raw = [0u32; 91];
        raw[..10].copy_from_slice(&[0x47424652, 2, 2, 4, 1, 0, 42, 0, 0, 81]);
        raw[11] = id;
        raw[13] = 0xdaffcaff;
        raw[17..22].copy_from_slice(&[1, 1, 4, 32, 1]);
        raw[23..31].copy_from_slice(&[2, 2, 0x00532120, 1, 1, 16, 0, 64 + slot * 32]);
        raw[37] = 32;
        r.producer(
            SET_PREALLOCATED_BUFFER,
            &producer_request(|p| {
                p.u32(slot).i32(1).flattenable(&words(&raw));
            }),
            256,
        )
        .unwrap();
        r.producer(
            DEQUEUE_BUFFER,
            &producer_request(|p| {
                p.i32(0).u32(2).u32(2).u32(1).u32(0);
            }),
            256,
        )
        .unwrap();
        assert_eq!(r.m.read_u32(0x6410).unwrap(), slot);
    }
    (r, sink, pump, nv, binder, fd)
}

#[test]
fn vi_presents_committed_nvmap_pixels_only_after_preflight() {
    use emulator_services::binder::{code::*, producer_request};
    let (mut r, sink, _, nv, binder, fd) = display_rig();
    let queue = |slot| {
        producer_request(|p| {
            p.u32(slot).flattenable(&[0; 84]);
        })
    };
    // Write after import. Padding must never reach the consumer.
    for (n, v) in [1u64, 2, 3, 4].iter().enumerate() {
        r.m.write_u64(0x8040 + n as u64 * 16, *v).unwrap();
    }
    r.producer(QUEUE_BUFFER, &queue(0), 4).unwrap();
    assert_ne!(r.m.read_u32(0x2018).unwrap(), 0);
    assert!(sink.images.borrow().is_empty());
    sink.reject.set(true);
    assert!(r.producer(QUEUE_BUFFER, &queue(0), 256).is_err());
    sink.reject.set(false);
    for slot in [1, 0] {
        r.producer(QUEUE_BUFFER, &queue(slot), 256).unwrap();
    }
    let images = sink.images.borrow();
    assert_eq!(images.len(), 2);
    assert_eq!(images[0].pixels, words(&[3, 0, 4, 0]));
    assert_eq!(images[1].pixels, words(&[1, 0, 2, 0]));
    drop(images);
    r.session = nv;
    assert_eq!(r.close_fd(fd), 0);
    r.session = binder;
    r.producer(
        DEQUEUE_BUFFER,
        &producer_request(|p| {
            p.i32(0).u32(2).u32(2).u32(1).u32(0);
        }),
        256,
    )
    .unwrap();
    assert!(r.producer(QUEUE_BUFFER, &queue(0), 256).is_err());
    assert_eq!(sink.images.borrow().len(), 2);
}

#[test]
fn vi_holds_slots_and_reads_committed_pixels_in_fifo_order() {
    use emulator_services::binder::{code::*, producer_request};
    let (mut r, sink, pump, nv, binder, _) = display_rig();
    r.session = nv;
    assert_eq!(r.open_device(b"/dev/nvhost-gpu", 0).1, 0);
    let (ctrl, status) = r.open_device(b"/dev/nvhost-ctrl", 0);
    assert_eq!(status, 0);
    r.session = binder;
    let queue = |slot, point| {
        producer_request(|p| {
            let mut input = [0u32; 21];
            input[12..15].copy_from_slice(&[1, point, 2]);
            p.u32(slot).flattenable(&words(&input));
        })
    };
    let dequeue = producer_request(|p| {
        p.i32(0).u32(2).u32(2).u32(1).u32(0);
    });
    // Truncated output preflight and an unknown point cannot create a hold.
    r.producer(QUEUE_BUFFER, &queue(0, 1), 4).unwrap();
    assert!(r.producer(QUEUE_BUFFER, &queue(0, 2), 256).is_err());
    assert_eq!(pump.waiting(), 0);
    r.producer(QUEUE_BUFFER, &queue(0, 1), 256).unwrap();
    r.producer(
        QUEUE_BUFFER,
        &producer_request(|p| {
            p.u32(1).flattenable(&[0; 84]);
        }),
        256,
    )
    .unwrap();
    assert_eq!(pump.waiting(), 2);
    let asynchronous = producer_request(|p| {
        p.i32(1).u32(2).u32(2).u32(1).u32(0);
    });
    r.producer(DEQUEUE_BUFFER, &asynchronous, 256).unwrap();
    assert_eq!(r.m.read_u32(0x6410).unwrap(), u32::MAX);
    assert_eq!(
        r.m.read_u32(0x6418).unwrap() as i32,
        emulator_services::binder::STATUS_WOULD_BLOCK
    );
    assert_eq!(pump.blocked_dequeues(), 0);
    r.producer(
        SET_PREALLOCATED_BUFFER,
        &producer_request(|p| {
            p.i32(0).i32(0);
        }),
        256,
    )
    .unwrap();
    assert_ne!(r.m.read_u32(0x6410).unwrap(), 0);
    r.session = nv;
    assert_ne!(r.ioctl(ctrl, 0xc0040015, &[2], 1), 0);
    assert_eq!(r.ioctl(ctrl, 0xc0040015, &[1], 1), 0);
    pump.drain_ready(&r.k.timers(), 0).unwrap();
    assert!(sink.images.borrow().is_empty());
    // Memory changes while queued must be visible at scanout.
    r.m.write_u32(0x8040, 7).unwrap();
    r.m.write_u32(0x8060, 13).unwrap();
    assert_eq!(r.ioctl(ctrl, 0xc0040015, &[1], 1), 0);
    pump.drain_ready(&r.k.timers(), 0).unwrap();
    pump.drain_ready(&r.k.timers(), 0).unwrap();
    assert_eq!(pump.waiting(), 0);
    let images = sink.images.borrow();
    assert_eq!(images.len(), 2);
    assert_eq!(&images[0].pixels[..4], &7u32.to_le_bytes());
    assert_eq!(&images[1].pixels[..4], &13u32.to_le_bytes());
    drop(images);
    r.session = binder;
    r.producer(DEQUEUE_BUFFER, &dequeue, 256).unwrap();
    assert_eq!(r.m.read_u32(0x6410).unwrap(), 0);
}

#[test]
fn vi_deferred_backend_failure_is_reported_once() {
    use emulator_services::binder::{code::QUEUE_BUFFER, producer_request};
    let (mut r, sink, pump, nv, binder, _) = display_rig();
    r.session = nv;
    assert_eq!(r.open_device(b"/dev/nvhost-gpu", 0).1, 0);
    let ctrl = r.open_device(b"/dev/nvhost-ctrl", 0).0;
    r.session = binder;
    let mut input = [0u32; 21];
    input[12..15].copy_from_slice(&[1, 1, 1]);
    r.producer(
        QUEUE_BUFFER,
        &producer_request(|p| {
            p.u32(0).flattenable(&words(&input));
        }),
        256,
    )
    .unwrap();
    r.session = nv;
    assert_eq!(r.ioctl(ctrl, 0xc0040015, &[1], 1), 0);
    sink.reject.set(true);
    assert_eq!(
        pump.drain_ready(&r.k.timers(), 0).unwrap_err(),
        "injected presentation fault"
    );
    assert_eq!(pump.waiting(), 0);
    pump.drain_ready(&r.k.timers(), 0).unwrap();
    assert!(sink.images.borrow().is_empty());
}

#[test]
fn synchronous_dequeue_parks_without_publishing_a_negative_slot() {
    use emulator_kernel::ScheduleOutcome;
    use emulator_services::binder::{code::*, producer_request};
    let (mut r, sink, pump, nv, binder, _) = display_rig();
    r.session = nv;
    assert_eq!(r.open_device(b"/dev/nvhost-gpu", 0).1, 0);
    let (ctrl, status) = r.open_device(b"/dev/nvhost-ctrl", 0);
    assert_eq!(status, 0);
    r.session = binder;
    // The other allocated buffer is still dequeued by the application.
    let queue = producer_request(|p| {
        let mut input = [0u32; 21];
        input[12..15].copy_from_slice(&[1, 1, 1]);
        p.u32(0).flattenable(&words(&input));
    });
    r.producer(QUEUE_BUFFER, &queue, 256).unwrap();
    r.m.write_u32(0x6410, 42).unwrap();
    // Another guest thread will complete the fence using separate TLS and buffers.
    r.m.map(0x9000, vec![0; 4096], Permissions::READ_EXECUTE)
        .unwrap();
    r.c.x[1..6].copy_from_slice(&[0x9000, 0, 0x7000, 50, 0]);
    r.k.dispatch(emulator_kernel::SVC_CREATE_THREAD, &mut r.c, &mut r.m)
        .unwrap();
    r.c.x[0] = r.c.x[1];
    r.k.dispatch(emulator_kernel::SVC_START_THREAD, &mut r.c, &mut r.m)
        .unwrap();
    r.c.pc = 0x9004;
    r.c.x[1] = 123;
    let dequeue = producer_request(|p| {
        p.i32(0).u32(2).u32(2).u32(1).u32(0);
    });
    r.producer(DEQUEUE_BUFFER, &dequeue, 4).unwrap();
    assert_eq!(pump.blocked_dequeues(), 0);
    assert_eq!(r.c.pc, 0x9004);
    r.producer(DEQUEUE_BUFFER, &dequeue, 256).unwrap();
    assert_eq!(pump.blocked_dequeues(), 1);
    assert_eq!(r.c.pc, 0x9000);
    assert_eq!(&r.c.x[..2], &[u64::from(binder), 123]);
    assert_eq!(r.m.read_u32(0x6410).unwrap(), 42);
    assert!(sink.images.borrow().is_empty());
    assert_eq!(pump.waiting(), 1);
    assert_eq!(r.k.prepare_execution(&mut r.c), ScheduleOutcome::Ready);
    assert_ne!(r.c.tpidrro_el0, 0x2000);
    r.m.write_u32(0x6800, 1).unwrap();
    let arg = Some((0x6800, 4));
    r.m.write(r.c.tpidrro_el0, &message(1, &[ctrl, 0xc0040015], arg, arg))
        .unwrap();
    r.c.x[0] = nv.into();
    r.k.dispatch(SVC_SEND_SYNC_REQUEST, &mut r.c, &mut r.m)
        .unwrap();
    pump.drain_ready(&r.k.timers(), 0).unwrap();
    assert_eq!(sink.images.borrow().len(), 1);
    assert_eq!(r.k.prepare_execution(&mut r.c), ScheduleOutcome::Ready);
    assert_eq!(r.c.tpidrro_el0, 0x2000);
    assert_eq!(&r.c.x[..2], &[u64::from(binder), 123]);
    assert_eq!(r.c.pc, 0x9000);
    r.c.pc += 4;
    r.k.dispatch(SVC_SEND_SYNC_REQUEST, &mut r.c, &mut r.m)
        .unwrap();
    assert_eq!(r.c.x[0], 0);
    assert_eq!(r.m.read_u32(0x6410).unwrap(), 0);
    assert_eq!(pump.blocked_dequeues(), 1);
}

#[test]
fn a_blocked_dequeue_wakes_when_the_frame_on_screen_has_had_its_interval() {
    use emulator_kernel::ScheduleOutcome;
    use emulator_services::binder::{code::*, producer_request, STATUS_WOULD_BLOCK};
    use emulator_services::vi::VSYNC_PERIOD_NS;
    let (mut r, sink, pump, _, _, _) = display_rig();
    let queue = |slot| {
        producer_request(|p| {
            let mut input = [0u32; 21];
            input[11] = 2;
            p.u32(slot).flattenable(&words(&input));
        })
    };
    let dequeue = |is_async| {
        producer_request(|p| {
            p.i32(is_async).u32(2).u32(2).u32(1).u32(0);
        })
    };
    let now = |r: &Rig| r.k.scheduler_stats().virtual_time_ns;
    r.producer(QUEUE_BUFFER, &queue(0), 256).unwrap();
    r.producer(QUEUE_BUFFER, &queue(1), 256).unwrap();
    // Both pictures are out, but the guest gets neither buffer back yet.
    assert_eq!((sink.images.borrow().len(), pump.waiting()), (2, 0));
    r.producer(DEQUEUE_BUFFER, &dequeue(1), 256).unwrap();
    assert_eq!(r.m.read_u32(0x6418).unwrap() as i32, STATUS_WOULD_BLOCK);
    let start = now(&r).div_ceil(VSYNC_PERIOD_NS) * VSYNC_PERIOD_NS;
    for (slot, refreshes) in [(0, 2), (1, 4)] {
        r.c.pc = 0x9004;
        r.producer(DEQUEUE_BUFFER, &dequeue(0), 256).unwrap();
        assert_eq!(r.c.pc, 0x9000, "the call is repeated");
        assert_eq!(r.k.prepare_execution(&mut r.c), ScheduleOutcome::Ready);
        assert_eq!(now(&r), start + refreshes * VSYNC_PERIOD_NS);
        r.producer(DEQUEUE_BUFFER, &dequeue(0), 256).unwrap();
        assert_eq!(r.m.read_u32(0x6410).unwrap(), slot);
    }
    assert_eq!(pump.blocked_dequeues(), 2);
    // Buffers on screen can be replaced: their pixels were already copied.
    r.producer(QUEUE_BUFFER, &queue(0), 256).unwrap();
    r.producer(
        SET_PREALLOCATED_BUFFER,
        &producer_request(|p| {
            p.i32(0).i32(0);
        }),
        256,
    )
    .unwrap();
    assert_eq!(r.m.read_u32(0x6410).unwrap(), 0);
}

#[test]
fn the_buffer_event_sleeps_an_asynchronous_producer_until_a_buffer_returns() {
    use emulator_kernel::{ScheduleOutcome, SVC_WAIT_SYNCHRONIZATION};
    use emulator_services::binder::{code::*, producer_request, STATUS_WOULD_BLOCK};
    use emulator_services::vi::VSYNC_PERIOD_NS;
    let (mut r, _, _, _, _, _) = display_rig();
    let now = |r: &Rig| r.k.scheduler_stats().virtual_time_ns;
    r.call(&message(2, &[1, 15], None, None)).unwrap();
    let event = r.m.read_u32(0x200c).unwrap();
    // Waits up to a tenth of a second; 0 when the event was set.
    let wait = |r: &mut Rig, timeout: u64| {
        r.m.write_u32(0x6800, event).unwrap();
        r.c.x[1..4].copy_from_slice(&[0x6800, 1, timeout]);
        r.k.dispatch(SVC_WAIT_SYNCHRONIZATION, &mut r.c, &mut r.m)
            .unwrap();
        assert_eq!(r.k.prepare_execution(&mut r.c), ScheduleOutcome::Ready);
        r.c.x[0]
    };
    let dequeue = |r: &mut Rig| {
        let request = producer_request(|p| {
            p.i32(1).u32(2).u32(2).u32(1).u32(0);
        });
        r.producer(DEQUEUE_BUFFER, &request, 256).unwrap();
        r.m.read_u32(0x6410).unwrap()
    };
    let queue = |r: &mut Rig, slot| {
        let request = producer_request(|p| {
            let mut input = [0u32; 21];
            input[11] = 1;
            p.u32(slot).flattenable(&words(&input));
        });
        r.producer(QUEUE_BUFFER, &request, 256).unwrap();
    };
    // The producer took both buffers, so there is nothing to wake for.
    assert_ne!(wait(&mut r, 0), 0);
    queue(&mut r, 0);
    queue(&mut r, 1);
    assert_eq!(dequeue(&mut r), u32::MAX);
    assert_eq!(r.m.read_u32(0x6418).unwrap() as i32, STATUS_WOULD_BLOCK);
    let start = now(&r).div_ceil(VSYNC_PERIOD_NS) * VSYNC_PERIOD_NS;
    for (slot, refresh) in [(0, 1), (1, 2)] {
        assert_eq!(wait(&mut r, 100_000_000), 0);
        assert_eq!(now(&r), start + refresh * VSYNC_PERIOD_NS);
        assert_eq!(dequeue(&mut r), slot);
        assert_ne!(wait(&mut r, 0), 0, "that was the last one");
    }
    // Giving a buffer back unused makes it available at once.
    r.producer(
        CANCEL_BUFFER,
        &producer_request(|p| {
            p.u32(1).flattenable(&[0; 0x24]);
        }),
        256,
    )
    .unwrap();
    assert_eq!(wait(&mut r, 0), 0);
}
