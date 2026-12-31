//! `set` and `set:sys` commands that answer through a buffer.
mod common;
use common::Rig;
use emulator_kernel::service::Service;
use emulator_memory::Permissions;
use emulator_services::{SetSysService, SettingsService};

const BUFFER: u64 = 0x30000;

fn rig(port: &str, service: Box<dyn Service>) -> Rig {
    let mut rig = Rig::new(port, service);
    rig.m
        .map(BUFFER, vec![0xee; 0x1000], Permissions::READ_WRITE)
        .unwrap();
    rig
}

fn bytes(rig: &Rig, length: usize) -> Vec<u8> {
    let mut bytes = vec![0; length];
    rig.m.read(BUFFER, &mut bytes).unwrap();
    bytes
}

#[test]
fn language_lists_hold_whole_codes_and_stay_inside_the_buffer() {
    let mut rig = rig("set", Box::new(SettingsService));
    rig.call(1, &[], &[], Some((BUFFER, 0x200)), &[]);
    assert_eq!(rig.result(), 0);
    let list = bytes(&rig, 0x200);
    assert_eq!(&list[..16], b"ja\0\0\0\0\0\0en-US\0\0\0");
    assert_eq!(&list[14 * 8..15 * 8], b"es-419\0\0");
    assert!(list[15 * 8..].iter().all(|&b| b == 0xee));

    rig.call(5, &[], &[(BUFFER, 0x200)], None, &[]);
    assert_eq!(&bytes(&rig, 0x200)[17 * 8..18 * 8], b"pt-BR\0\0\0");
    assert_eq!(bytes(&rig, 0x200)[18 * 8], 0xee);
}

#[test]
fn a_short_list_buffer_is_not_overrun() {
    let mut rig = rig("set", Box::new(SettingsService));
    rig.call(5, &[], &[(BUFFER, 20)], None, &[]);
    assert_eq!(rig.result(), 0);
    let list = bytes(&rig, 24);
    assert_eq!(&list[8..16], b"en-US\0\0\0");
    assert!(list[16..].iter().all(|&b| b == 0xee));
    assert!(rig.try_call(5, &[], &[], None, &[]).is_err());
}

#[test]
fn fixed_structures_need_room_for_all_of_it() {
    let mut set = rig("set", Box::new(SettingsService));
    set.call(11, &[], &[], Some((BUFFER, 0x80)), &[]);
    assert_eq!(&bytes(&set, 7), b"Switch\0");
    assert!(set
        .try_call(11, &[], &[], Some((BUFFER, 0x7f)), &[])
        .is_err());

    let mut sys = rig("set:sys", Box::new(SetSysService));
    for command in [3, 4] {
        sys.call(command, &[], &[], Some((BUFFER, 0x100)), &[]);
        let version = bytes(&sys, 0x101);
        assert_eq!(&version[..4], [18, 1, 0, 0]);
        assert_eq!(&version[0x08..0x0b], b"NX\0");
        assert_eq!(&version[0x68..0x6f], b"18.1.0\0");
        assert_eq!(version[0x100], 0xee);
    }
    sys.call(77, &[], &[], Some((BUFFER, 0x80)), &[]);
    assert_eq!(&bytes(&sys, 7), b"Switch\0");
    assert!(sys.try_call(77, &[], &[], None, &[]).is_err());
}
