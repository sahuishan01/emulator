//! What a second mapping of the memory file has to know.
use emulator_host_memory::File;
use emulator_memory::{owe, AddressSpace, Elsewhere, Held, Permissions, Watch};
use std::rc::Rc;

fn space() -> AddressSpace {
    AddressSpace::with_file(1 << 20, File::new(0x8000).expect("memory file"))
}
#[test]
fn regions_tell_where_their_bytes_are() {
    let mut memory = space();
    memory
        .map(0x1000, vec![7; 0x3000], Permissions::READ_WRITE)
        .unwrap();
    memory.protect(0x2000, 0x1000, Permissions::READ).unwrap();
    memory.reserve(0x9000, 0x1000).unwrap();
    let view = memory.pin(0x3000, 0x1000, Permissions::READ).unwrap();
    memory.map_alias(0xa000, &view, Permissions::READ).unwrap();
    let all: Vec<_> = memory.placed().collect();
    let base = all[0].place.unwrap();
    let told: Vec<_> = all
        .iter()
        .map(|p| {
            let place = p.place.unwrap();
            assert_eq!(place.descriptor, base.descriptor);
            (p.start, p.end, p.permissions, place.offset - base.offset)
        })
        .collect();
    assert_eq!(
        told,
        [
            (0x1000, 0x2000, Permissions::READ_WRITE, 0),
            (0x2000, 0x3000, Permissions::READ, 0x1000),
            (0x3000, 0x4000, Permissions::READ_WRITE, 0x2000),
            (0xa000, 0xb000, Permissions::READ, 0x2000),
        ]
    );
}
#[test]
fn bytes_without_room_in_the_file_still_work() {
    let mut memory = space();
    memory
        .map(0x1000, vec![1; 0x9000], Permissions::READ_WRITE)
        .unwrap();
    assert_eq!(memory.placed().next().unwrap().place, None);
    memory.write_u64(0x1ffc, 5).unwrap();
    assert_eq!(memory.read_u64(0x1ffc).unwrap(), 5);
}
#[test]
fn every_change_of_rights_gives_a_new_layout() {
    let mut memory = space();
    let mut last = memory.layout();
    let mut changed = |memory: &AddressSpace| {
        let now = memory.layout();
        std::mem::replace(&mut last, now) != now
    };
    memory
        .map(0x1000, vec![0; 0x2000], Permissions::READ_WRITE)
        .unwrap();
    assert!(changed(&memory));
    memory.write_u8(0x1000, 1).unwrap();
    memory.read_u8(0x1000).unwrap();
    assert!(!changed(&memory));
    let lease = memory.lend(0x1000, 0x1000, Permissions::NONE).unwrap();
    assert!(changed(&memory));
    assert_eq!(
        memory.placed().next().unwrap().permissions,
        Permissions::NONE
    );
    drop(lease.clone());
    assert!(!changed(&memory));
    drop(lease);
    assert!(changed(&memory));
    assert_eq!(
        memory.placed().next().unwrap().permissions,
        Permissions::READ_WRITE
    );
    memory.protect(0x1000, 0x1000, Permissions::READ).unwrap();
    assert!(changed(&memory));
    memory.unmap(0x1000, 0x1000).unwrap();
    assert!(changed(&memory));
}

struct Kept([u8; 8]);
impl Elsewhere for Kept {
    fn bytes(&self) -> Option<&[u8]> {
        Some(&self.0)
    }
}
#[test]
fn held_pages_and_their_changes_are_told() {
    let mut memory = space();
    let all = Permissions::READ_WRITE;
    memory.map(0x1000, vec![0; 0x4000], all).unwrap();
    memory.protect(0x3000, 0x1000, Permissions::READ).unwrap();
    let id = memory.placed().next().unwrap().backing.id;
    let view = memory.pin(0x1000, 0x4000, Permissions::READ).unwrap();
    // Nobody asked yet.
    let mut watch = Watch::new([&view]);
    assert_eq!(memory.held_changes(), []);
    memory.follow_held();
    watch.renew();
    assert_eq!(memory.held_changes(), []);
    // A region ends the answer, and the pages go on in the next one.
    let held = memory.held(0x1800, 0x4000);
    assert_eq!(held, [(0x1800..0x3000, Held::Writes)]);

    memory.write_u8(0x2000, 1).unwrap();
    assert_eq!(memory.held_changes(), [(id, 0x1000..0x2000)]);
    let source: Rc<dyn Elsewhere> = Rc::new(Kept([9; 8]));
    let part = memory.pin(0x2ffc, 4, all).unwrap();
    let other = memory.pin(0x4000, 4, all).unwrap();
    owe([(&part, 0), (&other, 4)], &source);
    assert_eq!(
        memory.held_changes(),
        [(id, 0x1000..0x2000), (id, 0x3000..0x4000)]
    );
    assert_eq!(memory.held_changes(), []);
    assert_eq!(
        memory.held(0x1000, 0x2000),
        [
            (0x1000..0x2000, Held::Writes),
            (0x2000..0x3000, Held::Everything)
        ]
    );
    assert_eq!(
        memory.held(0x3000, 0x1000),
        [(0x3000..0x4000, Held::Writes)]
    );

    // Reads of watched memory were never held, the others come now.
    assert!(!memory.let_through(0x1000, 0x1000, false));
    assert!(!memory.let_through(0x8000, 0x1000, true));
    assert!(memory.let_through(0x2000, 0x1000, false));
    assert!(!memory.let_through(0x4000, 0x1000, false));
    assert_eq!(
        memory.held(0x2000, 0x1000),
        [(0x2000..0x3000, Held::Nothing)]
    );
    assert_eq!(memory.read_u32(0x2ffc).unwrap(), 0x0909_0909);
    watch.renew();
    assert!(memory.let_through(0x1000, 0x1000, true));
    assert!(watch.changed());
}
