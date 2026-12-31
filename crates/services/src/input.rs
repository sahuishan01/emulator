//! Host input published into the guest's HID shared memory.
//!
//! The guest polls that memory, usually once per frame. A software-rendered
//! frame can take seconds of host time, so a short tap would come and go
//! between two polls. Every press is therefore latched until the guest has
//! queued enough frames to have seen it, and every release likewise. Presses
//! and releases are replayed in the order they were made: two taps in a row
//! must not reach the guest as two controls pressed together.
use crate::hid::{
    create_hid_shared_memory, HANDHELD_ENTRY, HANDHELD_LIFO, LIFO_ENTRIES, LIFO_HEADER_SIZE,
    NPAD_ATTRIBUTES_HANDHELD, NPAD_COMMON_LIFOS, NPAD_COMMON_LIFO_SIZE, NPAD_ENTRY_SIZE,
    NPAD_OFFSET, TOUCH_SCREEN_OFFSET,
};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

/// Npad button bits a host may press (A, B, X, Y, stick clicks, L, R, ZL, ZR,
/// Plus, Minus and the directions). Stick direction bits are derived.
pub const HOST_BUTTONS: u32 = 0xffff;
pub const STICK_MAX: i32 = 0x7fff;
/// Guest time between two samples of the handheld controller.
pub const SAMPLE_PERIOD_NS: u64 = 4_000_000;
/// Most samples a reader can ask for; the last entry is the one being written.
const VISIBLE_SAMPLES: u64 = LIFO_ENTRIES - 1;
const TOUCH_STATE_SIZE: usize = 0x290;

/// Frames a press, and then its release, stays visible. A guest may already be
/// simulating the next frame while it draws, so one frame is not enough.
const HOLD_FRAMES: u64 = 3;
const GAP_FRAMES: u64 = 2;
/// Guest-time limits for guests that poll without queueing frames.
const HOLD_NS: u64 = 1_000_000_000;
const GAP_NS: u64 = 250_000_000;

/// Controller and touch state as the host sees it right now.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HostInput {
    pub buttons: u32,
    /// (x, y), up and right positive, at most `STICK_MAX` from the centre.
    pub left: (i32, i32),
    pub right: (i32, i32),
    /// Position on the screen, 0..=65535 on both axes from the top left.
    pub touch: Option<(u16, u16)>,
}

impl HostInput {
    fn valid(&self) -> bool {
        self.buttons & !HOST_BUTTONS == 0
            && [self.left.0, self.left.1, self.right.0, self.right.1]
                .iter()
                .all(|axis| axis.unsigned_abs() <= STICK_MAX as u32)
    }
}

#[derive(Clone, Copy, Debug)]
struct Clock {
    now: u64,
    frames: u64,
}
impl Clock {
    fn passed(self, since: Clock, frames: u64, ns: u64) -> bool {
        self.frames.saturating_sub(since.frames) >= frames
            || self.now.saturating_sub(since.now) >= ns
    }
}

/// Controls are numbered like the button bits, then the sticks and the touch
/// screen. Masks of controls use the same numbers.
const LEFT: usize = 16;
const RIGHT: usize = 17;
const TOUCH: usize = 18;
const CONTROLS: usize = 19;
/// Presses that may wait for the guest. Later ones are dropped, because they
/// would take effect long after they were made.
const MAX_WAITING: usize = 8;

/// One press or release the guest has not seen yet.
#[derive(Clone, Copy, Debug)]
struct Change {
    control: usize,
    down: bool,
    /// Furthest stick position or latest finger position of a press.
    at: (i32, i32),
}

#[derive(Clone, Copy, Debug, Default)]
struct Control {
    /// Whether the guest sees it pressed, and since when that is so.
    down: bool,
    since: Option<Clock>,
    /// State after every waiting change.
    wanted: bool,
    /// Position the guest sees, and the furthest one of this push.
    at: (i32, i32),
    peak: (i32, i32),
}

fn length(at: (i32, i32)) -> i64 {
    i64::from(at.0).pow(2) + i64::from(at.1).pow(2)
}

/// What the guest can currently read, for reports.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputStatus {
    pub buttons: u32,
    pub touching: bool,
    /// Button presses and touches made visible to the guest so far.
    pub presses: u64,
    pub touches: u64,
    /// Controls whose press waits for the guest: the button bits, then left
    /// stick, right stick and touch.
    pub waiting: u32,
    /// Controls of the latest press the guest could see, and the number of
    /// frames it had queued by then.
    pub last: u32,
    pub last_frame: u64,
    /// Frames queued at the latest sample.
    pub frames: u64,
}

/// One controller and touch screen, shared by every `hid` session.
#[derive(Debug)]
pub struct InputState {
    memory: Rc<RefCell<Vec<u8>>>,
    /// SetTouchScreenResolution: the guest's touch coordinate space.
    touch_resolution: (u32, u32),
    host: HostInput,
    controls: [Control; CONTROLS],
    changes: VecDeque<Change>,
    was_touching: bool,
    status: InputStatus,
    sample: u64,
    due: u64,
}
pub type SharedInput = Rc<RefCell<InputState>>;

impl Default for InputState {
    fn default() -> Self {
        Self {
            memory: create_hid_shared_memory(),
            touch_resolution: (1280, 720),
            host: HostInput::default(),
            controls: Default::default(),
            changes: VecDeque::new(),
            was_touching: false,
            status: InputStatus::default(),
            sample: 0,
            due: SAMPLE_PERIOD_NS,
        }
    }
}

impl InputState {
    pub fn memory(&self) -> Rc<RefCell<Vec<u8>>> {
        Rc::clone(&self.memory)
    }
    pub fn touch_resolution(&self) -> (u32, u32) {
        self.touch_resolution
    }
    pub(crate) fn set_touch_resolution(&mut self, resolution: (u32, u32)) {
        self.touch_resolution = resolution;
    }
    pub fn status(&self) -> InputStatus {
        self.status
    }

    /// Replaces the host state. Input outside the ranges of [`HostInput`]
    /// changes nothing.
    pub fn set(&mut self, input: HostInput) -> Result<(), &'static str> {
        if !input.valid() {
            return Err("host input out of range");
        }
        // Releases first: a control that replaces another one is not a chord.
        for down in [false, true] {
            for bit in 0..LEFT {
                let held = |host: &HostInput| host.buttons >> bit & 1 != 0;
                if held(&input) == down && held(&self.host) != down {
                    self.change(bit, down, (0, 0));
                }
            }
            for (control, old, new) in [
                (LEFT, self.host.left, input.left),
                (RIGHT, self.host.right, input.right),
            ] {
                match (new != (0, 0), old != (0, 0)) {
                    (held, before) if held == down && held != before => {
                        self.change(control, down, new)
                    }
                    (true, true) if down => self.moved(control, new),
                    _ => {}
                }
            }
            let finger = |at: (u16, u16)| (i32::from(at.0), i32::from(at.1));
            match (input.touch, self.host.touch) {
                (Some(at), None) if down => self.change(TOUCH, true, finger(at)),
                (Some(at), Some(_)) if down => self.moved(TOUCH, finger(at)),
                (None, Some(_)) if !down => self.change(TOUCH, false, (0, 0)),
                _ => {}
            }
        }
        self.host = input;
        self.status.waiting = self.waiting();
        Ok(())
    }

    fn waiting(&self) -> u32 {
        let presses = self.changes.iter().filter(|c| c.down);
        presses.fold(0, |mask, c| mask | 1 << c.control)
    }

    fn change(&mut self, control: usize, down: bool, at: (i32, i32)) {
        if self.controls[control].wanted == down {
            return; // The release of a press that was dropped.
        }
        if down {
            // Tapping again before the release was seen is the same press,
            // unless something else was pressed in between.
            let release = self.changes.iter().rposition(|c| c.control == control);
            if let Some(at_release) = release {
                if !self.changes.range(at_release..).any(|c| c.down) {
                    self.changes.remove(at_release);
                    self.controls[control].wanted = true;
                    self.moved(control, at);
                    return;
                }
            }
            if self.changes.iter().filter(|c| c.down).count() >= MAX_WAITING {
                return;
            }
        }
        self.controls[control].wanted = down;
        self.changes.push_back(Change { control, down, at });
    }

    /// A pushed stick or a finger is somewhere else now.
    fn moved(&mut self, control: usize, at: (i32, i32)) {
        if !self.controls[control].wanted {
            return;
        }
        let further = |old| control == TOUCH || length(at) >= length(old);
        let mut changes = self.changes.iter_mut().rev();
        if let Some(press) = changes.find(|c| c.control == control) {
            if further(press.at) {
                press.at = at;
            }
            return;
        }
        let shown = &mut self.controls[control];
        shown.at = at;
        if further(shown.peak) {
            shown.peak = at;
        }
    }

    /// Makes waiting changes visible, in order, as far as the guest has had
    /// time to see the state before them.
    fn replay(&mut self, clock: Clock) {
        while let Some(&Change { control, down, at }) = self.changes.front() {
            let state = &mut self.controls[control];
            let (frames, ns) = if down {
                (GAP_FRAMES, GAP_NS)
            } else {
                (HOLD_FRAMES, HOLD_NS)
            };
            if state.since.is_some_and(|s| !clock.passed(s, frames, ns)) {
                if !down {
                    // The rest of a short push shows how far it went.
                    state.at = state.peak;
                }
                break;
            }
            self.changes.pop_front();
            state.down = down;
            state.since = Some(clock);
            if down {
                (state.at, state.peak) = (at, at);
                if self.status.last_frame != clock.frames {
                    self.status.last = 0;
                }
                self.status.last |= 1 << control;
                self.status.last_frame = clock.frames;
            }
        }
        self.status.waiting = self.waiting();
    }

    /// When the next sample is due, in guest time.
    pub fn due(&self) -> u64 {
        self.due
    }

    /// Writes the samples due at guest time `now`, after `frames` queued
    /// frames. Returns the changed parts of the shared memory.
    pub fn publish(&mut self, now: u64, frames: u64) -> Vec<Range<usize>> {
        if now < self.due {
            return Vec::new();
        }
        // Older samples would be overwritten at once. Sampling numbers stay
        // consecutive, which readers check.
        let count = ((now - self.due) / SAMPLE_PERIOD_NS + 1).min(VISIBLE_SAMPLES);
        self.due = (now - now % SAMPLE_PERIOD_NS).saturating_add(SAMPLE_PERIOD_NS);
        let clock = Clock { now, frames };

        self.replay(clock);
        self.status.frames = frames;
        let buttons = (0..LEFT).fold(0, |all, bit| {
            all | u32::from(self.controls[bit].down) << bit
        });
        let stick = |c: Control| if c.down { c.at } else { (0, 0) };
        let left = stick(self.controls[LEFT]);
        let right = stick(self.controls[RIGHT]);
        let touching = self.controls[TOUCH].down;
        let finger = self.controls[TOUCH].at;

        self.status.presses += u64::from((buttons & !self.status.buttons).count_ones());
        self.status.touches += u64::from(touching && !self.status.touching);
        self.status.buttons = buttons;
        self.status.touching = touching;

        let mut pad = [0u8; 0x28];
        let bits = u64::from(buttons) | stick_bits(left) << 16 | stick_bits(right) << 20;
        pad[8..16].copy_from_slice(&bits.to_le_bytes());
        for (at, axis) in [(16, left.0), (20, left.1), (24, right.0), (28, right.1)] {
            pad[at..at + 4].copy_from_slice(&axis.to_le_bytes());
        }
        pad[32..36].copy_from_slice(&NPAD_ATTRIBUTES_HANDHELD.to_le_bytes());

        let npad = NPAD_OFFSET
            + HANDHELD_ENTRY * NPAD_ENTRY_SIZE
            + NPAD_COMMON_LIFOS
            + HANDHELD_LIFO * NPAD_COMMON_LIFO_SIZE;
        let mut memory = self.memory.borrow_mut();
        for _ in 0..count {
            self.sample += 1;
            pad[..8].copy_from_slice(&self.sample.to_le_bytes());
            push(&mut memory, npad, &pad);
            let touch = touch_state(
                self.sample,
                touching,
                self.was_touching,
                scale(finger, self.touch_resolution),
            );
            self.was_touching = touching;
            push(&mut memory, TOUCH_SCREEN_OFFSET, &touch);
        }
        vec![
            npad..npad + NPAD_COMMON_LIFO_SIZE,
            TOUCH_SCREEN_OFFSET
                ..TOUCH_SCREEN_OFFSET
                    + LIFO_HEADER_SIZE
                    + LIFO_ENTRIES as usize * (8 + TOUCH_STATE_SIZE),
        ]
    }
}

/// Left, up, right and down as buttons once a stick is pushed halfway.
fn stick_bits(at: (i32, i32)) -> u64 {
    let half = STICK_MAX / 2;
    u64::from(at.0 < -half)
        | u64::from(at.1 > half) << 1
        | u64::from(at.0 > half) << 2
        | u64::from(at.1 < -half) << 3
}

fn scale(finger: (i32, i32), resolution: (u32, u32)) -> (u32, u32) {
    let axis = |at: i32, size: u32| {
        (u64::from(at.unsigned_abs()) * u64::from(size.saturating_sub(1)) / 65535) as u32
    };
    (axis(finger.0, resolution.0), axis(finger.1, resolution.1))
}

/// TouchScreenState with at most one finger. A touch starts with the Start
/// attribute and is followed by one sample that carries End.
fn touch_state(sample: u64, touching: bool, before: bool, at: (u32, u32)) -> Vec<u8> {
    let mut state = vec![0u8; TOUCH_STATE_SIZE];
    state[..8].copy_from_slice(&sample.to_le_bytes());
    if touching || before {
        let attributes = u32::from(!before) | u32::from(!touching) << 1;
        state[8..12].copy_from_slice(&1u32.to_le_bytes());
        // delta time, attributes, finger id, x, y, diameter x, diameter y, angle
        for (i, word) in [attributes, 0, at.0, at.1, 15, 15, 0].iter().enumerate() {
            let offset = 0x10 + 8 + i * 4;
            state[offset..offset + 4].copy_from_slice(&word.to_le_bytes());
        }
    }
    state
}

/// Appends one sample to the LIFO at `at`.
fn push(memory: &mut [u8], at: usize, state: &[u8]) {
    let word = |memory: &[u8], offset: usize| {
        u64::from_le_bytes(memory[offset..offset + 8].try_into().expect("eight bytes"))
    };
    let tail = (word(memory, at + 0x10) + 1) % LIFO_ENTRIES;
    let count = (word(memory, at + 0x18) + 1).min(VISIBLE_SAMPLES);
    let entry = at + LIFO_HEADER_SIZE + tail as usize * (8 + state.len());
    let sample = word(state, 0);
    memory[entry..entry + 8].copy_from_slice(&(sample << 1).to_le_bytes());
    memory[entry + 8..entry + 8 + state.len()].copy_from_slice(state);
    memory[at + 0x18..at + 0x20].copy_from_slice(&count.to_le_bytes());
    memory[at + 0x10..at + 0x18].copy_from_slice(&tail.to_le_bytes());
}
