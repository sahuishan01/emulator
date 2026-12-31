//! svcMapSharedMemory keeps host updates visible without letting the guest write.
use super::*;
use std::cell::RefCell;
use std::rc::Rc;

const AT: u64 = 0x10_0000;

fn call(kernel: &mut Kernel, memory: &mut AddressSpace, svc: u16, args: [u64; 4]) -> u64 {
    let mut cpu = Cpu::new(0, 0);
    cpu.x[..4].copy_from_slice(&args);
    kernel.dispatch(svc, &mut cpu, memory).unwrap();
    cpu.x[0]
}

#[test]
fn host_updates_reach_every_live_mapping_and_permissions_hold() {
    let (mut kernel, mut memory) = (Kernel::default(), AddressSpace::default());
    let object = Rc::new(RefCell::new(vec![1u8; 0x2000]));
    let other = Rc::new(RefCell::new(vec![5u8; 0x1000]));
    let pending = kernel
        .handles
        .stage(vec![Object::SharedMemory(object.clone())])
        .unwrap();
    let handle = u64::from(pending.ids[0]);
    kernel.handles.commit(pending);
    let map = SVC_MAP_SHARED_MEMORY;
    assert_eq!(
        call(&mut kernel, &mut memory, map, [handle, AT, 0x2000, 1]),
        0
    );
    // A second, writable and larger mapping: the part past the object is zero.
    let second = AT + 0x10000;
    assert_eq!(
        call(&mut kernel, &mut memory, map, [handle, second, 0x3000, 3]),
        0
    );
    assert_eq!(kernel.shared_mapping_count(&object), 2);
    assert_eq!(memory.read_u8(second + 0x2fff), Ok(0));
    assert_eq!(memory.query_memory(AT).state, 0x0D);

    // Refused calls leave no mapping behind.
    assert_ne!(
        call(&mut kernel, &mut memory, map, [handle, AT, 0x2000, 1]),
        0
    );
    assert_ne!(
        call(
            &mut kernel,
            &mut memory,
            map,
            [0xdead, AT + 0x20000, 0x1000, 1]
        ),
        0
    );
    assert_eq!(kernel.shared_mapping_count(&object), 2);

    object.borrow_mut()[0x1000..0x1004].copy_from_slice(&[7, 8, 9, 10]);
    assert_eq!(memory.read_u8(AT + 0x1000), Ok(1), "not published yet");
    kernel
        .refresh_shared_memory(&object, &[0x1000..0x1004, 0x1fff..0x9000, 0x9000..0x9001])
        .unwrap();
    kernel
        .refresh_shared_memory(&other, &[0..0x800, 0x800..0x1000])
        .unwrap();
    for base in [AT, second] {
        assert_eq!(memory.read_u32(base + 0x1000), Ok(0x0a09_0807));
        assert_eq!(memory.read_u8(base), Ok(1));
    }
    assert!(
        memory.write_u8(AT, 3).is_err(),
        "guest mapping is read-only"
    );
    assert!(memory.write_u8(second, 3).is_ok());

    // After unmapping, the address may be reused and must stay untouched.
    let unmap = SVC_UNMAP_SHARED_MEMORY;
    assert_eq!(
        call(&mut kernel, &mut memory, unmap, [handle, AT, 0x2000, 0]),
        0
    );
    assert_eq!(kernel.shared_mapping_count(&object), 1);
    memory
        .map(AT, vec![4; 0x2000], Permissions::READ_WRITE)
        .unwrap();
    kernel
        .refresh_shared_memory(&object, &[0..0x800, 0x800..0x2000])
        .unwrap();
    assert_eq!(memory.read_u8(AT + 0x1000), Ok(4));
    let before = memory.resident_bytes();
    call(&mut kernel, &mut memory, unmap, [handle, second, 0x3000, 0]);
    assert_eq!(memory.resident_bytes(), before - 0x3000, "nothing leaks");
}
