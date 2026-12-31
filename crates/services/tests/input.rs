//! Host input as a guest reads it: LIFO samples in HID shared memory.
use emulator_services::hid::*;
use emulator_services::input::*;

const MS: u64 = 1_000_000;
const PAD: usize =
    NPAD_OFFSET + HANDHELD_ENTRY * NPAD_ENTRY_SIZE + NPAD_COMMON_LIFOS + NPAD_COMMON_LIFO_SIZE;

struct Guest {
    input: InputState,
    now: u64,
    frames: u64,
}
impl Guest {
    fn new() -> Self {
        Self {
            input: InputState::default(),
            now: 0,
            frames: 0,
        }
    }
    fn wait(&mut self, ms: u64, frames: u64) {
        self.now += ms * MS;
        self.frames += frames;
        self.input.publish(self.now, self.frames);
    }
    fn press(&mut self, buttons: u32) {
        let host = HostInput {
            buttons,
            ..HostInput::default()
        };
        self.input.set(host).unwrap();
    }
    fn word(&self, at: usize) -> u64 {
        let memory = self.input.memory();
        let bytes = memory.borrow();
        u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
    }
    /// The newest states of a LIFO, oldest first, checked like a guest does.
    fn samples(&self, lifo: usize, size: usize) -> Vec<Vec<u8>> {
        let (tail, count) = (self.word(lifo + 0x10), self.word(lifo + 0x18));
        assert!(tail < 17 && count <= 16, "{tail} {count}");
        let mut last = None;
        (0..count)
            .rev()
            .map(|age| {
                let entry = lifo + 0x20 + ((tail + 17 - age) % 17) as usize * (8 + size);
                let memory = self.input.memory();
                let state = memory.borrow()[entry + 8..entry + 8 + size].to_vec();
                let sample = u64::from_le_bytes(state[..8].try_into().unwrap());
                assert_eq!(self.word(entry), sample * 2);
                assert!(last.is_none_or(|last| last + 1 == sample));
                last = Some(sample);
                state
            })
            .collect()
    }
    fn pad(&self) -> Vec<u8> {
        self.samples(PAD, 0x28).pop().unwrap()
    }
    fn buttons(&self) -> u32 {
        u32::from_le_bytes(self.pad()[8..12].try_into().unwrap())
    }
    fn touch(&self) -> [u32; 5] {
        let state = self.samples(TOUCH_SCREEN_OFFSET, 0x290).pop().unwrap();
        let word = |at: usize| u32::from_le_bytes(state[at..at + 4].try_into().unwrap());
        // count, attributes, finger, x, y
        [word(8), word(0x18), word(0x1c), word(0x20), word(0x24)]
    }
}

#[test]
fn samples_advance_every_period_and_wrap_with_consecutive_numbers() {
    let mut guest = Guest::new();
    assert!(guest.input.publish(MS, 0).is_empty(), "nothing due yet");
    for step in 1..=40 {
        guest.wait(4, 0);
        assert_eq!(guest.samples(PAD, 0x28).len(), (step + 1).min(16));
    }
    // A long wait fills the visible history once, still consecutive.
    guest.wait(60_000, 1);
    assert_eq!(guest.samples(PAD, 0x28).len(), 16);
    assert_eq!(guest.pad()[..8], 56u64.to_le_bytes());
    assert_eq!(guest.pad()[32..36], NPAD_ATTRIBUTES_HANDHELD.to_le_bytes());
    let changed = guest.input.publish(guest.now + 4 * MS, 0);
    assert!(changed.contains(&(PAD..PAD + NPAD_COMMON_LIFO_SIZE)));
    assert!(changed.iter().all(|r| r.end <= HID_SHARED_MEMORY_SIZE));
}

#[test]
fn a_short_tap_stays_pressed_for_whole_frames_and_then_releases() {
    let mut guest = Guest::new();
    guest.press(1);
    guest.press(0); // released before the guest ran at all
    guest.wait(4, 0);
    assert_eq!(guest.buttons(), 1);
    guest.wait(30, 2);
    assert_eq!(guest.buttons(), 1, "two frames are not enough");
    guest.wait(16, 1);
    assert_eq!(guest.buttons(), 0);
    // The next tap waits until the release was visible too. Buttons pressed
    // together stay together.
    guest.press(1 | 2);
    guest.press(0);
    guest.wait(16, 1);
    assert_eq!(guest.buttons(), 0);
    guest.wait(16, 1);
    assert_eq!(guest.buttons(), 3);
    assert_eq!(guest.input.status().presses, 3);
}

#[test]
fn holding_lasts_as_long_as_the_finger_and_repeated_taps_do_not_pile_up() {
    let mut guest = Guest::new();
    guest.press(1 << 15);
    for _ in 0..20 {
        guest.wait(16, 1);
        assert_eq!(guest.buttons(), 1 << 15);
    }
    guest.press(0);
    guest.wait(4, 0);
    assert_eq!(guest.buttons(), 0);
    guest.wait(300, 0);
    for _ in 0..5 {
        guest.press(1);
        guest.press(0);
        guest.wait(4, 0);
    }
    assert_eq!(guest.buttons(), 1);
    // Without frames, guest time ends the press.
    guest.wait(1000, 0);
    assert_eq!(guest.buttons(), 0);
    guest.wait(2000, 9);
    assert_eq!(guest.buttons(), 0);
    assert_eq!(guest.input.status().presses, 2);
}

#[test]
fn sticks_report_position_direction_buttons_and_short_flicks() {
    let mut guest = Guest::new();
    let axes = |pad: &[u8]| -> Vec<i32> {
        pad[16..32]
            .chunks(4)
            .map(|b| i32::from_le_bytes(b.try_into().unwrap()))
            .collect()
    };
    for left in [(-9000, 100), (-STICK_MAX, 200), (-40, 0), (0, 0)] {
        let right = (0, 0);
        guest
            .input
            .set(HostInput {
                left,
                right,
                ..HostInput::default()
            })
            .unwrap();
    }
    guest.wait(4, 0);
    assert_eq!(axes(&guest.pad()), [-STICK_MAX, 200, 0, 0]);
    assert_eq!(guest.buttons(), 1 << 16);
    guest.wait(4, 3);
    assert_eq!(axes(&guest.pad()), [0; 4]);
    guest
        .input
        .set(HostInput {
            right: (20000, -20000),
            ..HostInput::default()
        })
        .unwrap();
    guest.wait(4, 0);
    assert_eq!(axes(&guest.pad()), [0, 0, 20000, -20000]);
    assert_eq!(guest.buttons(), 1 << 22 | 1 << 23);
}

#[test]
fn touch_scales_to_the_screen_and_has_a_start_and_an_end() {
    let mut guest = Guest::new();
    let touch = |at| HostInput {
        touch: at,
        ..HostInput::default()
    };
    guest.input.set(touch(Some((65535, 32768)))).unwrap();
    guest.input.set(touch(None)).unwrap();
    guest.wait(4, 0);
    assert_eq!(guest.touch(), [1, 1, 0, 1279, 359]);
    guest.wait(4, 0);
    assert_eq!(guest.touch(), [1, 0, 0, 1279, 359]);
    guest.wait(4, 3);
    assert_eq!(guest.touch(), [1, 2, 0, 1279, 359]);
    guest.wait(4, 0);
    assert_eq!(guest.touch(), [0; 5]);
    assert_eq!(guest.input.status().touches, 1);
}

#[test]
fn invalid_host_input_changes_nothing() {
    let mut guest = Guest::new();
    for bad in [
        HostInput {
            buttons: 1 << 16 | 1,
            ..HostInput::default()
        },
        HostInput {
            buttons: 1,
            left: (0, STICK_MAX + 1),
            ..HostInput::default()
        },
        HostInput {
            buttons: 1,
            right: (i32::MIN, 0),
            ..HostInput::default()
        },
    ] {
        assert!(guest.input.set(bad).is_err());
    }
    guest.wait(4, 0);
    assert_eq!(guest.buttons(), 0);
    assert_eq!(guest.input.status(), InputStatus::default());
}

#[test]
fn taps_made_during_one_long_frame_arrive_one_after_the_other() {
    let mut guest = Guest::new();
    let (down, a, b) = (1 << 15, 1, 2);
    for button in [down, a, b] {
        guest.press(button);
        guest.press(0);
    }
    assert_eq!(guest.input.status().waiting, down | a | b);
    let mut seen = vec![];
    for _ in 0..12 {
        guest.wait(16, 1);
        if seen.last() != Some(&guest.buttons()) {
            seen.push(guest.buttons());
        }
    }
    assert_eq!(seen, [down, a, b, 0]);
    let status = guest.input.status();
    assert_eq!((status.presses, status.waiting), (3, 0));
    assert_eq!((status.last, status.last_frame), (b, 7));
}

#[test]
fn overlapping_presses_stay_a_chord_and_a_slide_does_not_become_one() {
    let mut guest = Guest::new();
    // L held while A is tapped.
    for buttons in [64, 64 | 1, 64, 0] {
        guest.press(buttons);
    }
    guest.wait(4, 0);
    assert_eq!(guest.buttons(), 65);
    guest.wait(50, 3);
    assert_eq!(guest.buttons(), 0);
    // One update that replaces A by B.
    guest.wait(50, 3);
    guest.press(1);
    guest.press(2);
    guest.press(0);
    guest.wait(4, 0);
    assert_eq!(guest.buttons(), 1);
    guest.wait(50, 3);
    assert_eq!(guest.buttons(), 2);
}

#[test]
fn a_stick_push_or_touch_before_a_button_is_seen_before_it() {
    let mut guest = Guest::new();
    let stick = HostInput {
        left: (0, -STICK_MAX),
        ..HostInput::default()
    };
    let touch = HostInput {
        touch: Some((0, 65535)),
        ..HostInput::default()
    };
    for host in [stick, HostInput::default(), touch, HostInput::default()] {
        guest.input.set(host).unwrap();
    }
    guest.press(1);
    guest.press(0);
    assert_eq!(guest.input.status().waiting, 1 << 16 | 1 << 18 | 1);
    guest.wait(4, 0);
    assert_eq!((guest.buttons(), guest.touch()[0]), (1 << 19, 0));
    guest.wait(50, 3);
    assert_eq!((guest.buttons(), guest.touch()[0]), (0, 1));
    guest.wait(50, 3);
    assert_eq!(guest.buttons(), 1);
}

#[test]
fn too_many_waiting_presses_are_dropped_with_their_releases() {
    let mut guest = Guest::new();
    for turn in 0..40 {
        guest.press(1 << (turn % 2));
        guest.press(0);
    }
    for _ in 0..200 {
        guest.wait(16, 1);
    }
    assert_eq!((guest.input.status().presses, guest.buttons()), (8, 0));
    guest.press(1);
    guest.wait(16, 1);
    assert_eq!(guest.buttons(), 1);
}

/// Reads the handheld controller at absolute addresses, the way the game was
/// seen to do it: tail, count, then one sample. Buttons must be zero while
/// nothing is pressed, however many samples were taken, and a press must show
/// in the button field and nowhere else.
#[test]
fn an_idle_controller_reads_as_idle_at_the_documented_addresses() {
    const HANDHELD: usize = 0x31a00 + 0x28 + 0x350;
    let newest = |guest: &Guest| {
        let (tail, count) = (guest.word(HANDHELD + 0x10), guest.word(HANDHELD + 0x18));
        assert!(count > 0, "a connected controller always has a sample");
        let entry = HANDHELD + 0x20 + tail as usize * 0x30;
        // storage number, sampling number, buttons, left stick, right stick
        [0, 8, 16, 24, 32].map(|field| guest.word(entry + field))
    };
    let mut guest = Guest::new();
    let mut last = 0;
    for _ in 0..100 {
        guest.wait(4, 1);
        let [_, sample, buttons, left, right] = newest(&guest);
        assert_eq!(sample, last + 1);
        assert_eq!((buttons, left, right), (0, 0, 0));
        last = sample;
    }
    guest.press(1);
    guest.wait(4, 1);
    let [_, _, buttons, left, right] = newest(&guest);
    assert_eq!((buttons, left, right), (1, 0, 0));
}
