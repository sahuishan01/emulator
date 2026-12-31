//! Library applets, driven the way an application does it: every interface is
//! an object of one CMIF domain and storages are passed in by object id.
//! Offsets and sizes are the documented ones, not the implementation's.
mod common;
use common::{Rig, TLS};
use emulator_kernel::service::ServiceError;
use emulator_kernel::{
    KernelError, SVC_CLOSE_HANDLE, SVC_CREATE_TRANSFER_MEMORY, SVC_SEND_SYNC_REQUEST,
};
use emulator_memory::Permissions;
use emulator_services::applet::{ApplicationProxy, SharedAppletState};
use emulator_services::library_applet::{answer_keyboard, keyboard_request};

const BUFFER: u64 = 0x30000;
const WORK: u64 = 0x40000;
const CANCELED: u32 = 128 | (22 << 9);
const NO_DATA: u32 = 128 | (2 << 9);

/// One application domain. Object 1 is the application proxy.
struct App {
    rig: Rig,
    state: SharedAppletState,
}

struct Reply {
    result: u32,
    data: Vec<u8>,
    object: Option<u32>,
    handle: Option<u32>,
}

impl App {
    fn new() -> Self {
        let state = SharedAppletState::default();
        let mut rig = Rig::new(
            "appletprx",
            Box::new(ApplicationProxy::with_state(state.clone())),
        );
        for address in [BUFFER, WORK] {
            rig.m
                .map(address, vec![0; 0x1000], Permissions::READ_WRITE)
                .unwrap();
        }
        // Control command 0: ConvertCurrentObjectToDomain.
        let mut p = [0u8; 256];
        p[0] = 5;
        p[4] = 8;
        p[16..20].copy_from_slice(b"SFCI");
        rig.m.write(TLS, &p).unwrap();
        rig.c.x[0] = u64::from(rig.session);
        rig.k
            .dispatch(SVC_SEND_SYNC_REQUEST, &mut rig.c, &mut rig.m)
            .unwrap();
        assert_eq!(rig.result(), 0);
        assert_eq!(rig.out(4), [1, 0, 0, 0]);
        Self { rig, state }
    }

    /// Request on a domain object with input objects, an optional copied
    /// handle and one optional buffer (`true` = the guest sends it).
    fn request(
        &mut self,
        object: u32,
        command: u32,
        data: &[u8],
        inputs: &[u32],
        handle: Option<u32>,
        buffer: Option<(bool, u64)>,
    ) -> Result<Reply, KernelError> {
        fn put(p: &mut [u8; 256], at: usize, value: u32) {
            p[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        let rig = &mut self.rig;
        let mut p = [0u8; 256];
        let kind = match buffer {
            None => 4,
            Some((true, _)) => 4 | 1 << 20,
            Some((false, _)) => 4 | 1 << 24,
        };
        let payload = data.len().next_multiple_of(4);
        let words = (16 + 16 + 16 + payload + inputs.len() * 4) / 4;
        put(&mut p, 0, kind);
        put(
            &mut p,
            4,
            words as u32 | if handle.is_some() { 1 << 31 } else { 0 },
        );
        let mut at = 8;
        if let Some(handle) = handle {
            put(&mut p, 8, 1 << 1);
            put(&mut p, 12, handle);
            at = 16;
        }
        if let Some((_, size)) = buffer {
            put(&mut p, at, size as u32);
            put(&mut p, at + 4, BUFFER as u32);
            at += 12;
        }
        let at = (at + 15) & !15;
        let size = 16 + payload;
        put(
            &mut p,
            at,
            1 | (inputs.len() as u32) << 8 | (size as u32) << 16,
        );
        put(&mut p, at + 4, object);
        p[at + 16..at + 20].copy_from_slice(b"SFCI");
        put(&mut p, at + 24, command);
        p[at + 32..at + 32 + data.len()].copy_from_slice(data);
        for (index, id) in inputs.iter().enumerate() {
            put(&mut p, at + 16 + size + index * 4, *id);
        }
        rig.m.write(TLS, &p).unwrap();
        rig.c.x[0] = u64::from(rig.session);
        rig.k
            .dispatch(SVC_SEND_SYNC_REQUEST, &mut rig.c, &mut rig.m)?;

        let word = |at: u64| rig.m.read_u32(TLS + at).unwrap();
        let has_handle = word(4) >> 31 != 0;
        let raw = u64::from(word(4) & 0x3ff) * 4;
        let handle = has_handle.then(|| word(12));
        // Aligned the same with and without a handle.
        let domain = 16;
        let objects = u64::from(word(domain));
        let length = raw - 48 - objects * 4;
        let mut data = vec![0; length as usize];
        rig.m.read(TLS + domain + 32, &mut data).unwrap();
        Ok(Reply {
            result: word(domain + 24),
            data,
            object: (objects == 1).then(|| word(domain + 32 + length)),
            handle,
        })
    }

    fn call(&mut self, object: u32, command: u32, data: &[u8]) -> Reply {
        self.request(object, command, data, &[], None, None)
            .unwrap()
    }

    fn object(&mut self, object: u32, command: u32, data: &[u8]) -> u32 {
        let reply = self.call(object, command, data);
        assert_eq!(reply.result, 0);
        reply.object.expect("one new object")
    }

    fn push(&mut self, applet: u32, command: u32, storage: u32) {
        let reply = self.request(applet, command, &[], &[storage], None, None);
        assert_eq!(reply.unwrap().result, 0);
    }

    fn close_object(&mut self, object: u32) {
        let rig = &mut self.rig;
        let mut p = [0u8; 256];
        p[0] = 4;
        p[4] = 8;
        p[16] = 2;
        p[20..24].copy_from_slice(&object.to_le_bytes());
        rig.m.write(TLS, &p).unwrap();
        rig.c.x[0] = u64::from(rig.session);
        rig.k
            .dispatch(SVC_SEND_SYNC_REQUEST, &mut rig.c, &mut rig.m)
            .unwrap();
    }

    fn creator(&mut self) -> u32 {
        self.object(1, 11, &[])
    }

    /// CreateStorage, Open, Write.
    fn storage(&mut self, creator: u32, bytes: &[u8]) -> u32 {
        let storage = self.object(creator, 10, &(bytes.len() as i64).to_le_bytes());
        let accessor = self.object(storage, 0, &[]);
        self.rig.m.write(BUFFER, bytes).unwrap();
        let buffer = Some((true, bytes.len() as u64));
        let reply = self.request(accessor, 10, &[0; 8], &[], None, buffer);
        assert_eq!(reply.unwrap().result, 0);
        storage
    }

    /// Open, GetSize, Read.
    fn bytes(&mut self, storage: u32) -> Vec<u8> {
        let accessor = self.object(storage, 0, &[]);
        let size = self.call(accessor, 0, &[]).data;
        let size = i64::from_le_bytes(size.try_into().unwrap()) as u64;
        let reply = self.request(accessor, 11, &[0; 8], &[], None, Some((false, size)));
        assert_eq!(reply.unwrap().result, 0);
        let mut bytes = vec![0; size as usize];
        self.rig.m.read(BUFFER, &mut bytes).unwrap();
        bytes
    }

    /// Lends the work page without access, as libnx and the SDK do.
    fn lend_work(&mut self) -> u32 {
        let rig = &mut self.rig;
        rig.c.x[1] = WORK;
        rig.c.x[2] = 0x1000;
        rig.c.x[3] = 0;
        rig.k
            .dispatch(SVC_CREATE_TRANSFER_MEMORY, &mut rig.c, &mut rig.m)
            .unwrap();
        assert_eq!(rig.c.x[0], 0);
        rig.c.x[1] as u32
    }

    fn close(&mut self, handle: u32) {
        let rig = &mut self.rig;
        rig.c.x[0] = u64::from(handle);
        rig.k
            .dispatch(SVC_CLOSE_HANDLE, &mut rig.c, &mut rig.m)
            .unwrap();
        assert_eq!(rig.c.x[0], 0);
    }

    /// Creates a keyboard with its three argument storages, not started.
    fn keyboard(&mut self, config: &[u8]) -> u32 {
        let creator = self.creator();
        let applet = self.object(creator, 0, &words(&[0x11, 0]));
        let mut common = words(&[1, 0x20, 0xd0007, 0, 0, 0]);
        common.resize(0x20, 0);
        let common = self.storage(creator, &common);
        self.push(applet, 100, common);
        let config = self.storage(creator, config);
        self.push(applet, 100, config);
        let handle = self.lend_work();
        let mut data = vec![0; 8];
        data.extend(0x1000_i64.to_le_bytes());
        let work = self.request(creator, 11, &data, &[], Some(handle), None);
        let work = work.unwrap().object.unwrap();
        self.close(handle);
        self.push(applet, 100, work);
        for storage in [common, config, work] {
            self.close_object(storage);
        }
        applet
    }

    fn started(&mut self, config: &[u8]) -> u32 {
        let applet = self.keyboard(config);
        assert_eq!(self.call(applet, 10, &[]).result, 0);
        applet
    }

    fn completed(&mut self, applet: u32) -> bool {
        self.call(applet, 1, &[]).data[0] != 0
    }

    fn answer(&mut self, text: Option<&str>) -> Result<(), &'static str> {
        let id = keyboard_request(&self.state).expect("an open keyboard").id;
        answer_keyboard(&self.state, id, text)
    }

    fn signaled(&mut self, handle: u32) -> bool {
        let rig = &mut self.rig;
        rig.m.write(BUFFER, &handle.to_le_bytes()).unwrap();
        rig.c.x[1] = BUFFER;
        rig.c.x[2] = 1;
        rig.c.x[3] = 0;
        rig.k
            .dispatch(
                emulator_kernel::SVC_WAIT_SYNCHRONIZATION,
                &mut rig.c,
                &mut rig.m,
            )
            .unwrap();
        rig.c.x[0] == 0
    }
}

fn words(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn config(edit: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut config = vec![0; 0x3e0];
    edit(&mut config);
    config
}

fn set(config: &mut [u8], at: usize, bytes: &[u8]) {
    config[at..at + bytes.len()].copy_from_slice(bytes);
}

#[test]
fn a_typed_name_reaches_the_game() {
    let mut app = App::new();
    app.rig.m.write(WORK + 0x14, &utf16("Tay")).unwrap();
    let applet = app.keyboard(&config(|c| {
        set(c, 0x04, &utf16("Done"));
        set(c, 0x24, &utf16("Your name"));
        set(c, 0xa6, &utf16("Sub"));
        set(c, 0x1a8, &utf16("Guide"));
        set(c, 0x3ac, &words(&[12, 1]));
        set(c, 0x3c0, &words(&[0x14, 3]));
    }));
    let state_event = app.call(applet, 0, &[]).handle.unwrap();
    let output_event = app.call(applet, 105, &[]).handle.unwrap();
    assert!(keyboard_request(&app.state).is_none(), "not started yet");
    assert_eq!(app.call(applet, 10, &[]).result, 0);

    let request = keyboard_request(&app.state).unwrap();
    assert_eq!(request.text, "Tay");
    assert_eq!(request.config.ok_text, "Done");
    assert_eq!(request.config.header, "Your name");
    assert_eq!(request.config.sub, "Sub");
    assert_eq!(request.config.guide, "Guide");
    assert_eq!(
        (request.config.min_length, request.config.max_length),
        (1, 12)
    );
    assert!(!app.completed(applet));
    assert!(!app.signaled(state_event) && !app.signaled(output_event));
    // The game may not ask for the result early, and nothing is out yet.
    assert!(app.request(applet, 30, &[], &[], None, None).is_err());
    assert_eq!(app.call(applet, 101, &[]).result, NO_DATA);

    // Refused texts leave the question open.
    assert!(app.answer(Some("")).is_err());
    assert!(app.answer(Some("thirteen char")).is_err());
    assert!(answer_keyboard(&app.state, request.id + 1, Some("Al")).is_err());
    assert_eq!(keyboard_request(&app.state).as_ref(), Some(&request));

    app.answer(Some("Zoé")).unwrap();
    assert!(keyboard_request(&app.state).is_none());
    assert!(answer_keyboard(&app.state, request.id, Some("Al")).is_err());
    assert!(app.completed(applet));
    assert!(app.signaled(state_event) && app.signaled(output_event));
    assert_eq!(app.call(applet, 30, &[]).result, 0);
    let output = app.object(applet, 101, &[]);
    let output = app.bytes(output);
    assert_eq!(output.len(), 0x7d8);
    assert_eq!(output[..4], [0; 4]);
    assert_eq!(output[4..10], utf16("Zoé"));
    assert!(output[10..].iter().all(|&byte| byte == 0));
    assert_eq!(app.call(applet, 101, &[]).result, NO_DATA);
    assert!(!app.signaled(output_event) && app.signaled(state_event));
    // The lent page is the game's again once the keyboard is done with it.
    app.rig.m.write(WORK, &[1]).unwrap();
}

#[test]
fn closing_the_keyboard_and_ending_it_from_the_game_differ() {
    let mut app = App::new();
    let applet = app.started(&config(|_| ()));
    app.answer(None).unwrap();
    assert_eq!(app.call(applet, 30, &[]).result, 0);
    let output = app.object(applet, 101, &[]);
    assert_eq!(app.bytes(output)[..8], [1, 0, 0, 0, 0, 0, 0, 0]);

    let mut app = App::new();
    let applet = app.started(&config(|_| ()));
    assert_eq!(app.call(applet, 20, &[]).result, 0);
    assert!(keyboard_request(&app.state).is_none());
    assert!(app.completed(applet));
    assert_eq!(app.call(applet, 30, &[]).result, CANCELED);
    assert_eq!(app.call(applet, 101, &[]).result, NO_DATA);
}

#[test]
fn the_game_can_check_the_text_before_accepting_it() {
    let mut app = App::new();
    let applet = app.started(&config(|c| c[0x3d0] = 1));
    let event = app.call(applet, 106, &[]).handle.unwrap();
    let verdict = |app: &mut App, code: u32, message: &str| {
        let mut bytes = words(&[code]);
        bytes.extend(utf16(message));
        bytes.resize(0x7d8, 0);
        let creator = app.creator();
        let storage = app.storage(creator, &bytes);
        app.push(applet, 103, storage);
    };
    let first = keyboard_request(&app.state).unwrap().id;
    app.answer(Some("bad")).unwrap();
    assert!(keyboard_request(&app.state).is_none() && !app.completed(applet));
    assert!(app.signaled(event));
    let text = app.object(applet, 104, &[]);
    let text = app.bytes(text);
    assert_eq!(text.len(), 0x7dc);
    assert_eq!(text[..8], 6u64.to_le_bytes());
    assert_eq!(text[8..16], [b'b', 0, b'a', 0, b'd', 0, 0, 0]);
    assert!(!app.signaled(event));

    verdict(&mut app, 1, "Not that one");
    let again = keyboard_request(&app.state).unwrap();
    assert_ne!(again.id, first);
    assert_eq!((again.text.as_str(), again.confirm), ("bad", false));
    assert_eq!(again.message, "Not that one");

    app.answer(Some("odd")).unwrap();
    verdict(&mut app, 2, "Sure?");
    assert!(keyboard_request(&app.state).unwrap().confirm);
    // Confirming the same text needs no second check.
    app.answer(Some("odd")).unwrap();
    assert!(app.completed(applet));

    let mut app = App::new();
    let applet = app.started(&config(|c| c[0x3d0] = 1));
    app.answer(Some("good")).unwrap();
    let mut accepted = vec![0; 0x7d8];
    accepted[4] = b'x';
    let creator = app.creator();
    let storage = app.storage(creator, &accepted);
    app.push(applet, 103, storage);
    let output = app.object(applet, 101, &[]);
    assert_eq!(
        app.bytes(output)[..12],
        [0, 0, 0, 0, b'g', 0, b'o', 0, b'o', 0, b'd', 0]
    );
}

#[test]
fn character_rules_and_encodings_follow_the_configuration() {
    let mut app = App::new();
    app.started(&config(|c| {
        // Space, @, %, /, backslash and digits.
        set(c, 0x1c, &words(&[0b111_1110]));
    }));
    for text in ["a b", "a@", "a%", "a/", "a\\", "a1", "a\nb", "a\0"] {
        assert!(app.answer(Some(text)).is_err(), "{text:?}");
    }
    app.answer(Some("ab")).unwrap();

    let mut app = App::new();
    app.started(&config(|c| c[0] = 1));
    assert!(app.answer(Some("12a")).is_err());
    app.answer(Some("120")).unwrap();

    let mut app = App::new();
    let applet = app.started(&config(|c| c[0x3bd] = 1));
    app.answer(Some("é")).unwrap();
    let output = app.object(applet, 101, &[]);
    assert_eq!(app.bytes(output)[4..8], [0xc3, 0xa9, 0, 0]);
}

#[test]
fn other_applets_and_bad_arguments_are_refused_by_name() {
    let mut app = App::new();
    let creator = app.creator();
    for (id, mode, name) in [
        (0x0c, 0, "controller"),
        (0x0e, 0, "error"),
        (0x10, 0, "player select"),
        (0x11, 3, "software keyboard"),
        (0x99, 0, "unknown"),
    ] {
        let error = app.request(creator, 0, &words(&[id, mode]), &[], None, None);
        let Err(KernelError::Service(ServiceError::DeviceFault(reason))) = error.map(|_| ()) else {
            panic!("applet {id:#x} must be refused");
        };
        assert!(reason.contains(name) && reason.contains(&format!("{id:#x}")));
    }
    for size in [-1_i64, 1 << 40] {
        let size = size.to_le_bytes();
        assert!(app.request(creator, 10, &size, &[], None, None).is_err());
    }
    // More than the lent memory holds.
    let handle = app.lend_work();
    let mut data = vec![0; 8];
    data.extend(0x1001_i64.to_le_bytes());
    let refused = app.request(creator, 11, &data, &[], Some(handle), None);
    assert!(refused.is_err());

    // Started without its arguments, or with unusable ones.
    let applet = app.object(creator, 0, &words(&[0x11, 0]));
    assert!(app.request(applet, 10, &[], &[], None, None).is_err());
    for bad in [
        vec![0; 0x3dc],
        config(|c| c[0] = 10),
        config(|c| c[0x3b8] = 2),
        config(|c| set(c, 0x3c0, &words(&[0xfff, 1]))),
    ] {
        let mut app = App::new();
        let applet = app.keyboard(&bad);
        assert!(app.request(applet, 10, &[], &[], None, None).is_err());
        assert!(keyboard_request(&app.state).is_none());
    }
}

#[test]
fn passed_interfaces_must_exist_fit_and_be_wanted() {
    let mut app = App::new();
    let creator = app.creator();
    let storage = app.storage(creator, &[0; 0x20]);
    let applet = app.object(creator, 0, &words(&[0x11, 0]));
    for (command, inputs) in [
        (100, vec![]),                 // nothing passed
        (100, vec![0x7777]),           // no such object
        (100, vec![creator]),          // not a storage
        (100, vec![storage, storage]), // too many
        (1, vec![storage]),            // IsCompleted takes none
    ] {
        let outcome = app.request(applet, command, &[], &inputs, None, None);
        assert!(outcome.is_err(), "command {command} with {inputs:?}");
    }
    app.push(applet, 100, storage);
}

#[test]
fn one_keyboard_is_up_at_a_time_and_goes_with_its_accessor() {
    let mut app = App::new();
    let first = app.started(&config(|_| ()));
    let creator = app.creator();
    let second = app.object(creator, 0, &words(&[0x11, 0]));
    assert!(app.request(second, 10, &[], &[], None, None).is_err());
    assert!(keyboard_request(&app.state).is_some());

    app.close_object(first);
    assert!(keyboard_request(&app.state).is_none());
}
