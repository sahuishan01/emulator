//! What the emulation thread is doing, for other threads. A call that does not
//! come back cannot report itself.
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u64)]
pub enum What {
    /// Between two calls of the engine.
    Outside,
    /// Choosing a thread or publishing input.
    Scheduling,
    /// Showing changed memory to guest code.
    Mapping,
    /// Guest code on this processor. The place is where it was entered.
    Direct,
    /// The interpreter. The place is where it began.
    Interpreting,
    /// A supervisor call. The place is its number.
    Call,
}
impl What {
    pub fn name(self) -> &'static str {
        match self {
            Self::Outside => "outside",
            Self::Scheduling => "scheduling",
            Self::Mapping => "mapping",
            Self::Direct => "direct",
            Self::Interpreting => "interpreting",
            Self::Call => "call",
        }
    }
}
static WHAT: AtomicU64 = AtomicU64::new(0);
static PLACE: AtomicU64 = AtomicU64::new(0);
static STEPS: AtomicU64 = AtomicU64::new(0);

/// Only for the thread that runs the guest.
pub fn set(what: What, place: u64) {
    PLACE.store(place, Relaxed);
    WHAT.store(what as u64, Relaxed);
    STEPS.store(STEPS.load(Relaxed).wrapping_add(1), Relaxed);
}
/// What goes on, where, and how often that changed so far. The three are read
/// one after the other, so they can belong to neighbouring steps.
pub fn get() -> (What, u64, u64) {
    let all = [
        What::Outside,
        What::Scheduling,
        What::Mapping,
        What::Direct,
        What::Interpreting,
        What::Call,
    ];
    let what = all.into_iter().find(|&w| w as u64 == WHAT.load(Relaxed));
    (
        what.unwrap_or(What::Outside),
        PLACE.load(Relaxed),
        STEPS.load(Relaxed),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn other_threads_see_what_goes_on() {
        let (_, _, before) = get();
        set(What::Call, 0x2c);
        let seen = std::thread::spawn(get).join().unwrap();
        assert_eq!(seen, (What::Call, 0x2c, before + 1));
        assert_eq!(seen.0.name(), "call");
        set(What::Outside, 0);
        assert_eq!(get(), (What::Outside, 0, before + 2));
    }
}
