//! What runs the guest's code, and where its memory is.
use crate::SessionError;
use emulator_a64::{Cpu, DecodeCache, ExecutionError, StepEvent};
use emulator_host_memory::File;
use emulator_kernel::{Kernel, Layout};
use emulator_memory::AddressSpace;
use emulator_native::{
    activity::{self, What},
    guest::{Event, Guest, Places},
};
use emulator_services::ServiceManager;
use std::{ops::Range, rc::Rc};

/// A turn on the host's processor. Long enough to be worth the way in and out,
/// short enough for threads that wait in a loop for one on another core.
pub const NATIVE_TURN: u32 = 100_000;
/// Stubs before the image, and as many after it: branches reach 128 MiB.
const STUBS: u64 = 16 << 20;

struct Native {
    guest: Guest,
    turns: u64,
    /// Instructions that the interpreter had to run.
    interpreted: u64,
}
/// The interpreter with the usual addresses, unless asked for more.
#[derive(Default)]
pub struct Machine {
    pub(crate) layout: Layout,
    file: Option<Rc<File>>,
    native: Option<Native>,
    pub(crate) native_ns: u64,
    /// Why there is no native execution any more.
    stopped: Option<String>,
}
impl Machine {
    /// The host's processor runs the guest's code. The guest can get at most
    /// this much memory. Fails where the host does not allow it.
    pub fn native(bytes: u64) -> Result<Self, String> {
        Self::native_in(bytes, &[64, 128, 192, 256, 320])
    }
    /// For static homebrew linked at the interpreter's image base. Some IPC
    /// descriptors omit high bits and some programs check absolute pointers.
    /// Fail if the original addresses cannot be reserved.
    pub fn native_homebrew(bytes: u64) -> Result<Self, String> {
        Self::native_in(bytes, &[0])
    }
    pub(crate) fn is_native(&self) -> bool {
        self.native.is_some()
    }
    fn native_in(bytes: u64, starts_gib: &[u64]) -> Result<Self, String> {
        let length = usize::try_from(bytes).map_err(|e| e.to_string())?;
        let mut refused = "no address range is free".to_string();
        // Other parts of the process are at both ends of the address space.
        for &gib in starts_gib {
            let start = gib << 30;
            let Some(mut layout) = Layout::within(start) else {
                continue;
            };
            let stubs = if start == 0 {
                // Keep the null page and low host addresses out of the window.
                // A full-size second arena follows the image in loaded().
                layout.image / 2..layout.image
            } else {
                let before = layout.image..layout.image + STUBS;
                layout.image = before.end;
                layout.aslr.start = before.end;
                before
            };
            let first = if start == 0 { stubs.start } else { start };
            let places = Places {
                window: std::iter::once(first..start + Layout::SPAN).collect(),
                stubs,
            };
            match Guest::new(&places) {
                Ok(guest) => {
                    return Ok(Self {
                        layout,
                        file: Some(File::new(length).map_err(|e| e.to_string())?),
                        native: Some(Native {
                            guest,
                            turns: 0,

                            interpreted: 0,
                        }),
                        native_ns: 0,
                        stopped: None,
                    })
                }
                Err(why) => refused = why,
            }
        }
        Err(refused)
    }
    /// The interpreter, where reports tell why it is not something else.
    pub fn without_native(why: String) -> Self {
        Self {
            stopped: Some(why),
            ..Self::default()
        }
    }
    pub(crate) fn memory(&self, limit: usize) -> AddressSpace {
        match &self.file {
            Some(file) => AddressSpace::with_file(limit, Rc::clone(file)),
            None => AddressSpace::with_limit(limit),
        }
    }
    /// The program is loaded and has not run yet.
    pub(crate) fn loaded(
        &mut self,
        image: Range<u64>,
        memory: &mut AddressSpace,
        kernel: &mut Kernel,
    ) -> Result<(), SessionError> {
        let Some(native) = &mut self.native else {
            return Ok(());
        };
        kernel.set_quantum(NATIVE_TURN);
        let after = image.end.next_multiple_of(1 << 21);
        // The guest may not put anything there.
        memory
            .reserve(after, STUBS as usize)
            .map_err(SessionError::Memory)?;
        native.guest.add_stubs(after..after + STUBS);
        Ok(())
    }
    /// Runs guest code for at most `limit` nanoseconds of guest time. Returns
    /// how many it took.
    pub(crate) fn run(
        &mut self,
        cpu: &mut Cpu,
        memory: &mut AddressSpace,
        decoded: &mut DecodeCache,
        kernel: &mut Kernel,
        limit: u64,
        observed: bool,
    ) -> (u64, Result<StepEvent, ExecutionError>) {
        let Some(native) = self.native.as_mut().filter(|_| !observed) else {
            activity::set(What::Interpreting, cpu.pc);
            return cpu.run(memory, decoded, limit);
        };
        match native.guest.run(cpu, memory, limit) {
            Ok((used, event)) => {
                native.turns += 1;
                self.native_ns += used;
                match event {
                    Event::Turn => (used, Ok(StepEvent::Continue)),
                    Event::Call(immediate) => (used, Ok(StepEvent::SupervisorCall { immediate })),
                    Event::Interpret => {
                        native.interpreted += 1;
                        activity::set(What::Interpreting, cpu.pc);
                        let start = cpu.clock_ns;
                        cpu.clock_ns = start.saturating_add(used);
                        let (done, event) = cpu.run(memory, decoded, 1);
                        cpu.clock_ns = start;
                        (used + done, event)
                    }
                }
            }
            Err(why) => {
                // The registers are complete, so the interpreter can go on.
                self.stopped = Some(why);
                self.native = None;
                kernel.set_quantum(emulator_kernel::THREAD_QUANTUM);
                cpu.run(
                    memory,
                    decoded,
                    limit.min(emulator_kernel::THREAD_QUANTUM.into()),
                )
            }
        }
    }
    /// For reports.
    pub(crate) fn describe(&self) -> String {
        match (&self.native, &self.stopped) {
            (Some(n), _) => format!(
                "native base={:#x} turns={} guest-ms={} interpreted={}",
                self.layout.image,
                n.turns,
                self.native_ns / 1_000_000,
                n.interpreted
            ),
            (None, Some(why)) => format!("interpreter native-stopped={why}"),
            (None, None) => "interpreter".into(),
        }
    }
}
/// What a program is started with.
pub struct Setup {
    pub services: ServiceManager,
    pub machine: Machine,
}
impl From<ServiceManager> for Setup {
    fn from(services: ServiceManager) -> Self {
        Self {
            services,
            machine: Machine::default(),
        }
    }
}
