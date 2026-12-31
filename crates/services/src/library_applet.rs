//! Library applets: system screens an application opens and waits for.
//!
//! Only the software keyboard exists. The application pushes its arguments as
//! storages, starts the applet and waits for its state event. The keyboard
//! itself is the host's: [`KeyboardRequest`] says what to ask the user and
//! [`answer_keyboard`] takes what they typed. Nothing is ever typed on the
//! user's behalf. Any other applet is refused by name when it is created.
//!
//! The application is not suspended and gets no focus messages while the
//! keyboard is up, unlike on the console.
use crate::applet::{SharedAppletState, RESULT_AM_NO_DATA_IN_CHANNEL};
use emulator_kernel::TransferMemory;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

/// AM desc 22: the applet was cancelled from outside before it had a result.
pub const RESULT_AM_APPLET_CANCELED: u32 = 128 | (22 << 9);

pub const APPLET_SOFTWARE_KEYBOARD: u32 = 0x11;

/// Names for error messages about applets that do not exist here.
pub fn applet_name(id: u32) -> &'static str {
    match id {
        0x0a => "authentication",
        0x0b => "amiibo cabinet",
        0x0c => "controller",
        0x0d => "data erase",
        0x0e => "error",
        0x0f => "network connect",
        0x10 => "player select",
        APPLET_SOFTWARE_KEYBOARD => "software keyboard",
        0x12 => "Mii edit",
        0x13 => "web",
        0x14 => "shop",
        0x15 => "photo viewer",
        0x16 => "settings",
        0x17 => "offline web",
        0x18 => "login share",
        0x19 => "Wi-Fi web authentication",
        0x1a => "my page",
        _ => "unknown",
    }
}

/// Bytes behind an `IStorage`.
#[derive(Clone, Debug)]
pub enum StorageBytes {
    Buffer(Rc<RefCell<Vec<u8>>>),
    /// Guest memory lent for the storage's lifetime.
    Transfer {
        memory: Rc<TransferMemory>,
        size: usize,
    },
}

impl StorageBytes {
    pub fn buffer(data: Vec<u8>) -> Self {
        Self::Buffer(Rc::new(RefCell::new(data)))
    }
    pub fn len(&self) -> usize {
        match self {
            Self::Buffer(data) => data.borrow().len(),
            Self::Transfer { size, .. } => *size,
        }
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// `None` when the range is outside the storage.
    pub fn read(&self, offset: usize, length: usize) -> Option<Vec<u8>> {
        if length > self.len().checked_sub(offset)? {
            return None;
        }
        match self {
            Self::Buffer(data) => Some(data.borrow()[offset..offset + length].to_vec()),
            Self::Transfer { memory, .. } => {
                let mut bytes = vec![0; length];
                if length != 0 {
                    memory.read(offset, &mut bytes).ok()?;
                }
                Some(bytes)
            }
        }
    }
}

/// `CommonArguments`, the first storage of every library applet.
const COMMON_ARGUMENTS_SIZE: usize = 0x20;
/// Smallest `KeyboardConfig`; later versions only append fields.
const CONFIG_SIZE: usize = 0x3e0;
/// Text buffer of the keyboard's own storages, in bytes.
const TEXT_BYTES: usize = 0x7d4;
/// UTF-16 units the console's keyboard accepts when no limit is given.
const TEXT_LIMIT: u32 = 500;

const CHECK_SUCCESS: u32 = 0;
const CHECK_FAILURE: u32 = 1;
const CHECK_CONFIRM: u32 = 2;

/// The documented fields of `KeyboardConfig` the host keyboard can honour.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyboardConfig {
    pub mode: u32,
    pub ok_text: String,
    pub header: String,
    pub sub: String,
    pub guide: String,
    pub initial: String,
    /// `InvalidCharFlag`, checked by [`KeyboardConfig::problem`].
    pub disabled: u32,
    /// UTF-16 units.
    pub max_length: u32,
    pub min_length: u32,
    pub password: bool,
    pub multi_line: bool,
    pub utf8: bool,
    pub text_check: bool,
}

fn utf16(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .take_while(|&unit| unit != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

impl KeyboardConfig {
    /// Reads the configuration storage; `work` holds the initial text.
    fn parse(config: &[u8], work: &StorageBytes) -> Result<Self, String> {
        if config.len() < CONFIG_SIZE {
            return Err(format!("configuration of {:#x} bytes", config.len()));
        }
        let word = |at: usize| u32::from_le_bytes(config[at..at + 4].try_into().expect("4 bytes"));
        let flag = |at: usize| config[at] != 0;
        let mode = word(0);
        if mode > 9 {
            return Err(format!("keyboard mode {mode}"));
        }
        let form = word(0x3b8);
        if form > 1 {
            // Separated input fields (download codes) need their own layout.
            return Err(format!("input form {form}"));
        }
        let (offset, units) = (word(0x3c0) as usize, word(0x3c4) as usize);
        let initial = if units == 0 {
            String::new()
        } else {
            let bytes = units
                .checked_mul(2)
                .filter(|&bytes| bytes <= TEXT_BYTES)
                .and_then(|bytes| work.read(offset, bytes))
                .ok_or("initial text outside the work buffer")?;
            utf16(&bytes)
        };
        let max_length = match word(0x3ac) {
            0 => TEXT_LIMIT,
            limit => limit.min(TEXT_LIMIT),
        };
        Ok(Self {
            mode,
            ok_text: utf16(&config[0x04..0x16]),
            header: utf16(&config[0x24..0xa6]),
            sub: utf16(&config[0xa6..0x1a8]),
            guide: utf16(&config[0x1a8..0x3aa]),
            initial,
            disabled: word(0x1c),
            max_length,
            min_length: word(0x3b0),
            password: word(0x3b4) != 0,
            multi_line: form == 1 && flag(0x3bc),
            utf8: flag(0x3bd),
            text_check: flag(0x3d0),
        })
    }

    /// Why the console's keyboard would not hand over `text`, if it would not.
    /// The download-code and Mii-name character sets are not known here, so
    /// those two flags are left to the application's own check.
    pub fn problem(&self, text: &str) -> Option<&'static str> {
        let units = text.encode_utf16().count();
        if units > self.max_length as usize {
            return Some("The text is too long");
        }
        if units < self.min_length as usize {
            return Some("The text is too short");
        }
        let refused = |c: char| {
            let set = |bit: u32| self.disabled & (1 << bit) != 0;
            (c == ' ' && set(1))
                || (c == '@' && set(2))
                || (c == '%' && set(3))
                || (c == '/' && set(4))
                || (c == '\\' && set(5))
                || (c.is_ascii_digit() && set(6))
                || (c.is_control() && !(c == '\n' && self.multi_line))
                || (self.mode == 1 && !c.is_ascii_digit())
        };
        text.chars()
            .any(refused)
            .then_some("The text has characters the game does not allow")
    }

    fn text_bytes(&self, text: &str) -> Vec<u8> {
        if self.utf8 {
            text.as_bytes().to_vec()
        } else {
            text.encode_utf16().flat_map(u16::to_le_bytes).collect()
        }
    }
}

/// What the host has to ask the user.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyboardRequest {
    /// Changes with every question; an answer must name the current one.
    pub id: u64,
    pub config: KeyboardConfig,
    /// Text to start from: the game's, or the user's own after a check.
    pub text: String,
    /// The game's objection to the text just entered.
    pub message: String,
    /// The game accepts the same text if the user confirms it.
    pub confirm: bool,
}

#[derive(Clone, Debug)]
enum Phase {
    Created,
    /// The user is being asked.
    Asking(Box<KeyboardRequest>),
    /// The application is checking this text.
    Checking(Box<KeyboardConfig>, String),
    /// Value of GetResult.
    Finished(u32),
}

/// One `ILibraryAppletAccessor` and the applet behind it.
#[derive(Debug)]
pub struct LibraryApplet {
    phase: Phase,
    input: VecDeque<StorageBytes>,
    output: VecDeque<Vec<u8>>,
    interactive: VecDeque<Vec<u8>>,
    /// Each event is signaled exactly while its condition holds.
    pub(crate) finished: Rc<Cell<bool>>,
    pub(crate) output_ready: Rc<Cell<bool>>,
    pub(crate) interactive_ready: Rc<Cell<bool>>,
}

pub type SharedLibraryApplet = Rc<RefCell<LibraryApplet>>;

impl Default for LibraryApplet {
    fn default() -> Self {
        Self {
            phase: Phase::Created,
            input: VecDeque::new(),
            output: VecDeque::new(),
            interactive: VecDeque::new(),
            finished: Rc::default(),
            output_ready: Rc::default(),
            interactive_ready: Rc::default(),
        }
    }
}

/// A change to an applet, checked while preparing and applied on commit.
#[derive(Debug)]
pub(crate) enum LibraryAppletChange {
    PushInput(StorageBytes),
    PopOutput,
    PopInteractive,
    Start(Box<KeyboardConfig>),
    Checked { result: u32, message: String },
    Cancel,
}

impl LibraryApplet {
    pub fn completed(&self) -> bool {
        matches!(self.phase, Phase::Finished(_))
    }
    pub fn result(&self) -> Option<u32> {
        match self.phase {
            Phase::Finished(result) => Some(result),
            _ => None,
        }
    }
    pub(crate) fn output(&self) -> Result<Vec<u8>, u32> {
        let front = self.output.front().cloned();
        front.ok_or(RESULT_AM_NO_DATA_IN_CHANNEL)
    }
    pub(crate) fn interactive(&self) -> Result<Vec<u8>, u32> {
        let front = self.interactive.front().cloned();
        front.ok_or(RESULT_AM_NO_DATA_IN_CHANNEL)
    }

    pub(crate) fn push_input(&self, bytes: StorageBytes) -> Result<LibraryAppletChange, String> {
        if !matches!(self.phase, Phase::Created) || self.input.len() >= 8 {
            return Err("input pushed after the start, or too much of it".into());
        }
        Ok(LibraryAppletChange::PushInput(bytes))
    }

    /// Reads the pushed arguments: common arguments, configuration, work buffer.
    pub(crate) fn start(&self) -> Result<LibraryAppletChange, String> {
        if !matches!(self.phase, Phase::Created) {
            return Err("started twice".into());
        }
        let (Some(common), Some(config), Some(work), 3) = (
            self.input.front(),
            self.input.get(1),
            self.input.get(2),
            self.input.len(),
        ) else {
            // A fourth storage is a customized dictionary, which is not read.
            return Err(format!("{} argument storages", self.input.len()));
        };
        if common.len() != COMMON_ARGUMENTS_SIZE {
            return Err(format!("common arguments of {:#x} bytes", common.len()));
        }
        let config = config.read(0, config.len()).ok_or("configuration")?;
        let config = KeyboardConfig::parse(&config, work)?;
        Ok(LibraryAppletChange::Start(Box::new(config)))
    }

    /// The application's verdict on the text it was shown.
    pub(crate) fn checked(&self, bytes: &StorageBytes) -> Result<LibraryAppletChange, String> {
        let Phase::Checking(..) = self.phase else {
            return Err("no text is being checked".into());
        };
        let data = bytes.read(0, bytes.len()).filter(|data| data.len() >= 4);
        let data = data.ok_or("text check answer is too short")?;
        let result = u32::from_le_bytes(data[..4].try_into().expect("4 bytes"));
        if result > CHECK_CONFIRM {
            return Err(format!("text check answer {result}"));
        }
        Ok(LibraryAppletChange::Checked {
            result,
            message: utf16(&data[4..]),
        })
    }

    /// `next_id` numbers a new question to the user.
    pub(crate) fn apply(&mut self, change: LibraryAppletChange, next_id: impl FnOnce() -> u64) {
        match change {
            LibraryAppletChange::PushInput(bytes) => self.input.push_back(bytes),
            LibraryAppletChange::PopOutput => {
                self.output.pop_front();
            }
            LibraryAppletChange::PopInteractive => {
                self.interactive.pop_front();
            }
            LibraryAppletChange::Start(config) => {
                // Drops the lent work buffer with the other arguments.
                self.input.clear();
                self.phase = Phase::Asking(Box::new(KeyboardRequest {
                    id: next_id(),
                    text: config.initial.clone(),
                    config: *config,
                    message: String::new(),
                    confirm: false,
                }));
            }
            LibraryAppletChange::Checked { result, message } => {
                let Phase::Checking(config, text) =
                    std::mem::replace(&mut self.phase, Phase::Created)
                else {
                    unreachable!("checked while preparing");
                };
                if result == CHECK_SUCCESS {
                    self.finish_with(0, config.text_bytes(&text));
                } else {
                    debug_assert!(matches!(result, CHECK_FAILURE | CHECK_CONFIRM));
                    self.phase = Phase::Asking(Box::new(KeyboardRequest {
                        id: next_id(),
                        config: *config,
                        text,
                        message,
                        confirm: result == CHECK_CONFIRM,
                    }));
                }
            }
            LibraryAppletChange::Cancel => {
                if !self.completed() {
                    self.input.clear();
                    self.interactive.clear();
                    self.phase = Phase::Finished(RESULT_AM_APPLET_CANCELED);
                }
            }
        }
        self.signal();
    }

    /// Output storage: u32 0 = entered or 1 = cancelled, then the text.
    fn finish_with(&mut self, result: u32, text: Vec<u8>) {
        let mut output = result.to_le_bytes().to_vec();
        output.extend(text);
        output.resize(4 + TEXT_BYTES, 0);
        self.output.push_back(output);
        self.phase = Phase::Finished(0);
    }

    fn signal(&self) {
        self.finished.set(self.completed());
        self.output_ready.set(!self.output.is_empty());
        self.interactive_ready.set(!self.interactive.is_empty());
    }

    pub(crate) fn request(&self) -> Option<&KeyboardRequest> {
        match &self.phase {
            Phase::Asking(request) => Some(request),
            _ => None,
        }
    }

    /// The user's answer; `None` closes the keyboard without a text.
    fn answer(&mut self, answer: Option<&str>) -> Result<(), &'static str> {
        let Some(request) = self.request().cloned() else {
            return Err("No keyboard is open");
        };
        let Some(text) = answer else {
            self.finish_with(1, Vec::new());
            self.signal();
            return Ok(());
        };
        let config = request.config;
        if let Some(problem) = config.problem(text) {
            return Err(problem);
        }
        let bytes = config.text_bytes(text);
        // Both storages keep room for a terminator.
        if bytes.len() + 2 > TEXT_BYTES {
            return Err("The text is too long");
        }
        if !config.text_check || (request.confirm && request.text == text) {
            self.finish_with(0, bytes);
        } else {
            // u64 text size in bytes, then the text.
            let mut check = (bytes.len() as u64).to_le_bytes().to_vec();
            check.extend(bytes);
            check.resize(8 + TEXT_BYTES, 0);
            self.interactive.push_back(check);
            self.phase = Phase::Checking(Box::new(config), text.to_owned());
        }
        self.signal();
        Ok(())
    }
}

/// The keyboard waiting for the user, if one is open.
pub fn keyboard_request(state: &SharedAppletState) -> Option<KeyboardRequest> {
    let applet = state.borrow().running_applet()?;
    let request = applet.borrow().request().cloned();
    request
}

/// Hands the user's answer to the keyboard question `id`. Refuses stale ids
/// and texts the keyboard could not have produced, without any change.
pub fn answer_keyboard(
    state: &SharedAppletState,
    id: u64,
    answer: Option<&str>,
) -> Result<(), &'static str> {
    let applet = state.borrow().running_applet();
    let applet = applet.ok_or("No keyboard is open")?;
    let current = applet.borrow().request().map(|request| request.id);
    if current != Some(id) {
        return Err("That keyboard is closed");
    }
    let outcome = applet.borrow_mut().answer(answer);
    outcome
}
