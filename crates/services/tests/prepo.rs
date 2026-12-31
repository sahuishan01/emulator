//! `prepo:u`: reports are checked and dropped, never answered with data.
mod common;
use common::Rig;
use emulator_memory::Permissions;
use emulator_services::prepo::PlayReportService;

const EVENT: (u64, u64) = (0x30000, 0x20);
const REPORT: (u64, u64) = (0x31000, 0x123);

fn rig() -> Rig {
    let mut rig = Rig::new("prepo:u", Box::new(PlayReportService));
    let mut data = vec![0; 0x20000];
    data[..5].copy_from_slice(b"event");
    rig.m.map(0x30000, data, Permissions::READ_WRITE).unwrap();
    rig
}

#[test]
fn reports_are_accepted_and_dropped() {
    let mut rig = rig();
    let program = 0x0100_0000_0000_1000u64.to_le_bytes();
    let user = [[7; 16].as_slice(), &program].concat();
    for command in [10100, 10102, 10104, 10106] {
        for (x, a) in [
            (vec![EVENT], vec![REPORT]),
            (vec![EVENT, REPORT], vec![]),
            // Pairs with an unused half.
            (vec![EVENT, (0, 0)], vec![REPORT]),
            (vec![EVENT, REPORT], vec![(0, 0)]),
        ] {
            rig.try_request(command, &x, &a, &[], None, &program)
                .unwrap();
            assert_eq!(rig.result(), 0);
            rig.try_request(command + 1, &x, &a, &[], None, &user)
                .unwrap();
            assert_eq!(rig.result(), 0);
        }
    }
    let mut after = [0; 6];
    rig.m.read(0x30000, &mut after).unwrap();
    assert_eq!(&after, b"event\0");
}

#[test]
fn malformed_reports_and_unknown_commands_fail() {
    let mut rig = rig();
    let mut fails = |command, x: &[_], a: &[_], b: &[_], data: &[u8]| {
        assert!(rig.try_request(command, x, a, b, None, data).is_err());
    };
    fails(10104, &[EVENT], &[REPORT], &[], &[0; 4]);
    fails(10104, &[EVENT], &[REPORT], &[], &[0; 68]);
    fails(10104, &[], &[], &[], &[0; 8]);
    fails(10104, &[(0x30000, 0x21)], &[REPORT], &[], &[0; 8]);
    fails(10104, &[EVENT], &[(0x30000, 0x10001)], &[], &[0; 8]);
    fails(10104, &[EVENT], &[REPORT, REPORT], &[], &[0; 8]);
    fails(10104, &[EVENT], &[REPORT], &[REPORT], &[0; 8]);
    fails(10104, &[EVENT], &[(0x90000, 8)], &[], &[0; 8]);
    // Nobody is not a user, and a user needs room.
    fails(10105, &[EVENT], &[REPORT], &[], &[0; 24]);
    fails(10105, &[EVENT], &[REPORT], &[], &[1; 8]);
    fails(10200, &[], &[REPORT], &[], &[]);
    for command in [0, 10099, 10108, 10300, 10500, 20100, 30100] {
        fails(command, &[EVENT], &[REPORT], &[], &[1; 24]);
    }
}

#[test]
fn one_run_has_one_session_and_nothing_to_send() {
    let mut rig = rig();
    rig.call(10200, &[], &[], None, &[]);
    assert_eq!(rig.result(), 0);
    rig.call(10400, &[], &[], None, &[]);
    let first = rig.out(8);
    rig.call(10400, &[], &[], None, &[]);
    assert_eq!((rig.result(), rig.out(8)), (0, first.clone()));
    assert_ne!(first, [0; 8]);
}
