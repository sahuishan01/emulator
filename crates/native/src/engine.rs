//! Runs a guest thread in a [`Window`] until it needs the emulator.
use crate::{
    context::Context,
    patch::{Exit, Link},
    signal, sys,
    window::Window,
};
use emulator_a64::Cpu;
use std::{
    cell::UnsafeCell,
    io::{Error, ErrorKind},
    marker::PhantomData,
    sync::atomic::{AtomicBool, Ordering},
};

static TAKEN: AtomicBool = AtomicBool::new(false);
const STACK: usize = 128 * 1024;
const TAILS: usize = 256;

/// There is one in a process, and it stays on its thread.
#[derive(Debug)]
pub struct Engine {
    context: Box<UnsafeCell<Context>>,
    timer: sys::Timer,
    /// Where stubs go on, by the guest address after them.
    tails: Box<[(u64, u64); TAILS]>,
    generation: Option<u64>,
    before: sys::Stack,
    _stack: Box<[UnsafeCell<u128>]>,
    _lease: Lease,
    thread: PhantomData<*mut ()>,
}
#[derive(Debug)]
struct Lease;
impl Drop for Lease {
    fn drop(&mut self) {
        TAKEN.store(false, Ordering::Release);
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Left {
    pub exit: Exit,
    /// Address of a failed access, otherwise zero.
    pub fault: u64,
}
impl Engine {
    pub fn new() -> Result<Self, Error> {
        if TAKEN.swap(true, Ordering::Acquire) {
            return Err(ErrorKind::ResourceBusy.into());
        }
        let lease = Lease;
        let timer = sys::Timer::new()?;
        let stack: Box<[UnsafeCell<u128>]> = (0..STACK / 16).map(|_| UnsafeCell::new(0)).collect();
        let low = stack.as_ptr() as u64;
        // SAFETY: the state is part of this library and made of atomics.
        let state = unsafe { &signal::STATE };
        state.stack_low.store(low, Ordering::Relaxed);
        state
            .stack_high
            .store(low + STACK as u64, Ordering::Relaxed);
        signal::install()?;
        let new = sys::Stack {
            start: low as *mut _,
            flags: 0,
            size: STACK,
        };
        // SAFETY: the engine keeps the stack until `drop` sets the old one.
        let before = unsafe { sys::set_stack(&new)? };
        Ok(Self {
            context: Box::default(),
            timer,
            tails: Box::new([(0, 0); TAILS]),
            generation: None,
            before,
            _stack: stack,
            _lease: lease,
            thread: PhantomData,
        })
    }
    /// What stubs need to know. The same for the life of the engine.
    pub fn link(&self) -> Link {
        Link {
            context: self.context.get() as u64,
            exit: signal::exit_address(),
        }
    }
    fn tail(pc: u64) -> usize {
        (pc >> 2) as usize % TAILS
    }
    /// Runs the thread for about this time at most. Its registers are complete
    /// afterwards, whatever the reason.
    ///
    /// # Safety
    /// Guest code can do to this process whatever its instructions do. The
    /// caller must have patched it with this engine's [`Engine::link`], and no
    /// Rust reference may exist to memory that is mapped in the window.
    pub unsafe fn run(&mut self, cpu: &mut Cpu, window: &Window, nanoseconds: u64) -> Left {
        if self.generation != Some(window.generation()) {
            self.generation = Some(window.generation());
            self.tails.fill((0, 0));
        }
        let (next, tail) = self.tails[Self::tail(cpu.pc)];
        let at = match tail {
            0 => signal::trap_address(),
            _ if next != cpu.pc => signal::trap_address(),
            _ => tail as usize,
        };
        let context = self.context.get();
        // SAFETY: no guest code runs here, so the context is not shared.
        unsafe { (*context).load(cpu) };
        signal::prepare(self.timer.id(), window.stubs());
        self.timer.set(nanoseconds.max(1));
        // SAFETY: the context is complete, and the caller vouches for the code.
        unsafe { signal::enter(context, at) };
        self.timer.set(0);
        // SAFETY: as above.
        let context = unsafe { &*context };
        context.store(cpu);
        let exit = Exit::from_code(context.exit).expect("exit written by this crate");
        if matches!(exit, Exit::Call(_) | Exit::Counter(_)) {
            self.tails[Self::tail(cpu.pc)] = (cpu.pc, context.resume);
        }
        Left {
            exit,
            fault: match exit {
                Exit::Fault(_) => context.fault,
                _ => 0,
            },
        }
    }
}
impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: the former stack belongs to whoever set it for this thread.
        let _ = unsafe { sys::set_stack(&self.before) };
        // SAFETY: as in `new`.
        let state = unsafe { &signal::STATE };
        state.stack_low.store(0, Ordering::Relaxed);
        state.stack_high.store(0, Ordering::Relaxed);
    }
}
