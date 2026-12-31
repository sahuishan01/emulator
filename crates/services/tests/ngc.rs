//! `ngc:u` with no word list installed, over a real A buffer.
mod common;
use common::Rig;
use emulator_memory::Permissions;
use emulator_services::ngc::TextFilterService;

#[test]
fn text_passes_a_filter_without_a_list() {
    let mut rig = Rig::new("ngc:u", Box::new(TextFilterService));
    let mut text = b"Ace\0".to_vec();
    text.resize(0x20000, 0);
    rig.m.map(0x30000, text, Permissions::READ_WRITE).unwrap();
    let mut options = [0u8; 24];
    options[..2].fill(0xff);
    options[16] = 2;

    rig.call(0, &[], &[], None, &[]);
    assert_eq!((rig.result(), rig.out(4)), (0, vec![0; 4]));
    rig.call(1, &[(0x30000, 4)], &[], None, &options);
    assert_eq!((rig.result(), rig.out(4)), (0, vec![0; 4]));
    let mut after = [0; 4];
    rig.m.read(0x30000, &mut after).unwrap();
    assert_eq!(&after, b"Ace\0");

    // Other shapes are refused, not guessed at.
    let text = (0x30000, 4);
    assert!(rig.try_call(0, &[text], &[], None, &[]).is_err());
    assert!(rig.try_call(1, &[], &[], None, &options).is_err());
    assert!(rig.try_call(1, &[text, text], &[], None, &options).is_err());
    assert!(rig.try_call(1, &[text], &[text], None, &options).is_err());
    assert!(rig.try_call(1, &[text], &[], None, &options[..16]).is_err());
    let long = (0x30000, 0x10001);
    assert!(rig.try_call(1, &[long], &[], None, &options).is_err());
    let unmapped = (0x90000, 4);
    assert!(rig.try_call(1, &[unmapped], &[], None, &options).is_err());
    for command in 2..=5 {
        assert!(rig.try_call(command, &[text], &[], None, &options).is_err());
    }
}
