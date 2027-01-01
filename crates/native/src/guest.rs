//! Turns of guest threads on the host CPU, for callers that know neither the
//! window nor the engine. On hosts without support a [`Guest`] cannot exist.
use std::ops::Range;

/// Why a turn ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// `SVC` with its immediate. The program counter is after it.
    Call(u16),
    /// The time is used up.
    Turn,
    /// The instruction at the program counter did not run. The interpreter can
    /// run it, or knows what is wrong with it.
    Interpret,
}
/// Where guest memory may be.
#[derive(Clone, Debug)]
pub struct Places {
    pub window: Vec<Range<u64>>,
    /// Part of the window that the guest must never be given.
    pub stubs: Range<u64>,
}

#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod here {
    use super::{Event, Places};
    use crate::{
        activity::{self, What},
        engine::Engine,
        follow::Follower,
        patch::Exit,
        window::Window,
    };
    use emulator_a64::{counter_ticks, Cpu};
    use emulator_memory::AddressSpace;
    use std::time::Instant;

    /// The way in can take as long as the last nanoseconds of a turn. A thread
    /// gets this much anyway, so that it always comes a little further.
    const LEAST: u64 = 10_000;

    #[derive(Debug)]
    pub struct Guest {
        // Dropped first: the window may not outlive the handlers' owner.
        follower: Follower,
        engine: Engine,
    }
    impl Guest {
        pub fn new(places: &Places) -> Result<Self, String> {
            let inside = |w: &std::ops::Range<u64>| {
                w.start <= places.stubs.start && places.stubs.end <= w.end
            };
            if !places.window.iter().any(inside) {
                return Err("the stubs are outside of the window".into());
            }
            let engine = Engine::new().map_err(|e| e.to_string())?;
            let window = Window::reserve(&places.window).map_err(|e| e.to_string())?;
            let follower = Follower::new(window, places.stubs.clone(), engine.link());
            Ok(Self { follower, engine })
        }
        /// Another part of the window for stubs, near other code.
        pub fn add_stubs(&mut self, stubs: std::ops::Range<u64>) {
            self.follower.add_arena(stubs);
        }
        /// Runs the thread for about `limit` nanoseconds at most and returns
        /// how many it took. `cpu.clock_ns` is the time at the start.
        pub fn run(
            &mut self,
            cpu: &mut Cpu,
            memory: &AddressSpace,
            limit: u64,
        ) -> Result<(u64, Event), String> {
            let start = Instant::now();
            let passed = || u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
            let mut used = 0;
            loop {
                activity::set(What::Mapping, cpu.pc);
                self.follower.update(memory).map_err(|e| e.to_string())?;
                activity::set(What::Direct, cpu.pc);
                // SAFETY: the follower patched all code of the window for this
                // engine, and shows only blocks, to which no references exist.
                // What a guest does outside of the window is not prevented;
                // see "Trust" in docs/native-execution.md.
                let left = unsafe {
                    let window = self.follower.window();
                    self.engine
                        .run(cpu, window, limit.saturating_sub(used).max(LEAST))
                };
                used = passed();
                let event = match left.exit {
                    Exit::Call(n) => Event::Call(n),
                    Exit::Turn => Event::Turn,
                    Exit::Counter(register) => {
                        if let Some(x) = cpu.x.get_mut(usize::from(register)) {
                            *x = counter_ticks(cpu.clock_ns.saturating_add(used));
                        }
                        if used < limit {
                            continue;
                        }
                        Event::Turn
                    }
                    Exit::Fault(write) => {
                        if self.follower.let_through(memory, left.fault, write) {
                            if used < limit {
                                continue;
                            }
                            Event::Turn
                        } else {
                            Event::Interpret
                        }
                    }
                    Exit::Refused(_) | Exit::Signal(_) => Event::Interpret,
                };
                return Ok((used.max(1), event));
            }
        }
    }
}
#[cfg(not(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
)))]
mod here {
    use super::{Event, Places};
    use emulator_a64::Cpu;
    use emulator_memory::AddressSpace;

    #[derive(Debug)]
    pub enum Guest {}
    impl Guest {
        pub fn new(_: &Places) -> Result<Self, String> {
            Err("this host does not run A64 code".into())
        }
        pub fn add_stubs(&mut self, _: std::ops::Range<u64>) {
            match *self {}
        }
        pub fn run(
            &mut self,
            _: &mut Cpu,
            _: &AddressSpace,
            _: u64,
        ) -> Result<(u64, Event), String> {
            match *self {}
        }
    }
}
pub use here::Guest;
