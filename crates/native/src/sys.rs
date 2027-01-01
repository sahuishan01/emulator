//! The few calls of the C library that are needed, for 64-bit Linux on Arm.
use std::ffi::{c_int, c_long, c_void};

pub const NONE: c_int = 0;
pub const READ: c_int = 1;
pub const WRITE: c_int = 2;
pub const EXECUTE: c_int = 4;

pub const MAP_SHARED: c_int = 1;
pub const MAP_PRIVATE: c_int = 2;
pub const MAP_FIXED: c_int = 0x10;
pub const MAP_ANONYMOUS: c_int = 0x20;
pub const MAP_NORESERVE: c_int = 0x4000;
pub const MAP_FIXED_NOREPLACE: c_int = 0x10_0000;

pub const SIGILL: c_int = 4;
pub const SIGTRAP: c_int = 5;
pub const SIGBUS: c_int = 7;
pub const SIGFPE: c_int = 8;
pub const SIGSEGV: c_int = 11;
/// Ends a turn. Both C libraries keep the first real-time signals.
pub const SIGTURN: c_int = 50;

pub const SA_SIGINFO: c_int = 4;
pub const SA_ONSTACK: c_int = 0x0800_0000;
pub const SA_RESTART: c_int = 0x1000_0000;

const GETTID: c_long = 178;
const TIMER_CREATE: c_long = 107;
const TIMER_SETTIME: c_long = 110;
const TIMER_DELETE: c_long = 111;
const RT_SIGACTION: c_long = 134;
const SIGALTSTACK: c_long = 132;
const MONOTONIC: c_int = 1;

extern "C" {
    pub fn mmap64(
        address: *mut c_void,
        length: usize,
        protection: c_int,
        flags: c_int,
        descriptor: c_int,
        offset: i64,
    ) -> *mut c_void;
    pub fn munmap(address: *mut c_void, length: usize) -> c_int;
    pub fn mprotect(address: *mut c_void, length: usize, protection: c_int) -> c_int;
    pub fn getpagesize() -> c_int;
    fn syscall(number: c_long, ...) -> c_long;
}
/// `struct sigaction` as the kernel has it on this architecture.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Action {
    pub handler: usize,
    pub flags: u64,
    pub restorer: usize,
    pub mask: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Stack {
    pub start: *mut c_void,
    pub flags: c_int,
    pub size: usize,
}
#[repr(C)]
struct Event {
    value: u64,
    signal: c_int,
    notify: c_int,
    thread: c_int,
    rest: [c_int; 11],
}
#[repr(C)]
struct Times {
    interval: [i64; 2],
    value: [i64; 2],
}
fn checked(result: c_long) -> Result<c_long, std::io::Error> {
    match result {
        -1 => Err(std::io::Error::last_os_error()),
        n => Ok(n),
    }
}
/// # Safety
/// The handler must be right for every thread of the process.
pub unsafe fn set_action(signal: c_int, action: &Action) -> Result<Action, std::io::Error> {
    let mut old = Action::default();
    // SAFETY: both point to structures of the kernel's layout. This
    // architecture needs no restorer. The caller vouches for the handler.
    checked(unsafe {
        syscall(
            RT_SIGACTION,
            signal,
            std::ptr::from_ref(action),
            std::ptr::from_mut(&mut old),
            8_usize,
        )
    })?;
    Ok(old)
}
/// # Safety
/// The stack must stay valid until this thread gets another one.
pub unsafe fn set_stack(stack: &Stack) -> Result<Stack, std::io::Error> {
    let mut old = Stack {
        start: std::ptr::null_mut(),
        flags: 0,
        size: 0,
    };
    // SAFETY: as above.
    checked(unsafe {
        syscall(
            SIGALTSTACK,
            std::ptr::from_ref(stack),
            std::ptr::from_mut(&mut old),
        )
    })?;
    Ok(old)
}
/// A timer that sends [`SIGTURN`] to the thread that made it.
#[derive(Debug)]
pub struct Timer(c_int);
impl Timer {
    pub fn new() -> Result<Self, std::io::Error> {
        const TO_THREAD: c_int = 4;
        let mut id: c_int = 0;
        // SAFETY: the structures have the kernel's layout and outlive the call.
        unsafe {
            let thread = syscall(GETTID) as c_int;
            let event = Event {
                value: 0,
                signal: SIGTURN,
                notify: TO_THREAD,
                thread,
                rest: [0; 11],
            };
            checked(syscall(
                TIMER_CREATE,
                MONOTONIC,
                std::ptr::from_ref(&event),
                std::ptr::from_mut(&mut id),
            ))?;
        }
        Ok(Self(id))
    }
    /// A signal after this time, and more until zero stops it.
    pub fn set(&self, nanoseconds: u64) {
        set_timer(self.0, nanoseconds);
    }
    pub fn id(&self) -> c_int {
        self.0
    }
}
/// How long until the next signal when one did not end the turn.
const AGAIN: i64 = 50_000;
/// Usable in a signal handler.
///
/// One signal is not enough: it can arrive after the timer was set and before
/// guest code is entered, where it has nothing to end. With a few nanoseconds
/// left it always does, and nothing would stop a guest loop then.
pub fn set_timer(id: c_int, nanoseconds: u64) {
    let value = [
        (nanoseconds / 1_000_000_000) as i64,
        (nanoseconds % 1_000_000_000) as i64,
    ];
    let times = Times {
        interval: [0, if nanoseconds == 0 { 0 } else { AGAIN }],
        value,
    };
    // SAFETY: the structure has the kernel's layout. A wrong number only fails.
    unsafe {
        syscall(
            TIMER_SETTIME,
            id,
            0 as c_int,
            std::ptr::from_ref(&times),
            std::ptr::null_mut::<Times>(),
        )
    };
}
impl Drop for Timer {
    fn drop(&mut self) {
        // SAFETY: no pointers.
        unsafe { syscall(TIMER_DELETE, self.0) };
    }
}
