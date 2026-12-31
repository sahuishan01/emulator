//! Original deterministic single-core reference scheduler. Guest time is a
//! model: one virtual ns per interpreted instruction, not a hardware frequency.
use crate::handles::ThreadObject;
use crate::timers::TimerQueue;
use emulator_a64::Cpu;
use std::cell::Cell;
use std::rc::Rc;

pub const MAX_THREADS: usize = 256;
/// TLS pages of threads 0..LOW_TLS_THREADS sit below the config page; later
/// threads use a second arena near the top of the 39-bit address space.
pub const THREAD_TLS_ARENA: u64 = 0x7ffe_0000;
pub const LOW_TLS_THREADS: usize = 16;
pub const HIGH_TLS_ARENA: u64 = 0x7f_f000_0000;

/// Guest address of thread `id`'s 4 KiB TLS page.
pub fn thread_tls_page(id: usize) -> u64 {
    if id < LOW_TLS_THREADS {
        THREAD_TLS_ARENA + id as u64 * 4096
    } else {
        HIGH_TLS_ARENA + (id - LOW_TLS_THREADS) as u64 * 4096
    }
}

/// Whether `[address, end)` overlaps any TLS arena.
pub fn overlaps_tls(address: u64, end: u64) -> bool {
    let low_end = THREAD_TLS_ARENA + LOW_TLS_THREADS as u64 * 4096;
    let high_end = HIGH_TLS_ARENA + (MAX_THREADS - LOW_TLS_THREADS) as u64 * 4096;
    (address < low_end && THREAD_TLS_ARENA < end) || (address < high_end && HIGH_TLS_ARENA < end)
}
pub const THREAD_QUANTUM: u32 = 64;
/// Idle time advances that fire timers without waking a thread before the
/// scheduler jumps straight to the earliest thread deadline.
const IDLE_TIMER_STEPS: usize = 4096;
const MAIN_PRIORITY: u8 = 44;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SchedulerError {
    ThreadLimit,
    ClockOverflow,
    UnsupportedSleep(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleOutcome {
    Ready,
    Blocked,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SchedulerStats {
    pub threads_created: usize,
    pub context_switches: u64,
    pub blocking_waits: u64,
    pub timeouts: u64,
    pub virtual_time_ns: u64,
    pub cancelled_waits: u64,
}

/// Diagnostic snapshot of one guest thread (saved context; the running
/// thread's live registers belong to the caller's CPU instead).
#[derive(Clone, Debug)]
pub struct ThreadSummary {
    pub id: usize,
    pub state: String,
    pub priority: u8,
    pub ideal_core: i32,
    pub core_mask: u64,
    pub pc: u64,
    pub lr: u64,
    pub fp: u64,
    pub args: [u64; 4],
}

#[derive(Clone, Debug)]
pub struct WaitTarget(pub Rc<Cell<bool>>);
impl WaitTarget {
    pub fn signaled(&self) -> bool {
        self.0.get()
    }
}

#[derive(Debug)]
enum State {
    Created,
    RetryIpc(WaitTarget),
    Runnable,
    Waiting {
        targets: Vec<WaitTarget>,
        deadline: Option<u64>,
    },
    Sleeping {
        deadline: u64,
    },
    Exited,
}
#[derive(Debug)]
struct Thread {
    object: ThreadObject,
    cpu: Cpu,
    priority: u8,
    /// `priority`, or a more urgent one lent by a thread waiting for a mutex
    /// this thread holds.
    effective: u8,
    ideal_core: i32,
    core_mask: u64,
    ready_order: u128,
    state: State,
    cancel_pending: bool,
}
#[derive(Debug)]
pub struct Scheduler {
    threads: Vec<Thread>,
    current: usize,
    active_core: u8,
    /// Per simulated core, a thread that asked not to be preempted and keeps
    /// the core until it reports that it is done.
    pinned: [Option<usize>; 3],
    quantum_used: u32,
    yield_requested: bool,
    /// Set whenever thread state may have changed outside the running thread's
    /// instruction stream (SVCs, thread management). While clear and the quantum
    /// is not exhausted, `prepare` keeps the live CPU without a full reschedule.
    dirty: bool,
    /// Set when a signal may have changed outside guest execution. Checked at
    /// the next quantum boundary.
    recheck: bool,
    /// Runnable threads as of the last [`Scheduler::wake`], in thread order.
    runnable: Vec<usize>,
    /// Earliest Waiting/Sleeping deadline, refreshed on every full reschedule.
    next_deadline: u64,
    ready_order: u128,
    stats: SchedulerStats,
    timers: Rc<TimerQueue>,
}
impl Scheduler {
    pub fn new(main: ThreadObject) -> Self {
        Self {
            threads: vec![Thread {
                object: main,
                cpu: Cpu::default(),
                priority: MAIN_PRIORITY,
                effective: MAIN_PRIORITY,
                ideal_core: 0,
                core_mask: 7, // Cores 0, 1, 2
                ready_order: 0,
                state: State::Runnable,
                cancel_pending: false,
            }],
            current: 0,
            active_core: 0,
            pinned: [None; 3],
            quantum_used: 0,
            yield_requested: false,
            dirty: true,
            recheck: false,
            runnable: Vec::new(),
            next_deadline: u64::MAX,
            ready_order: 0,
            stats: SchedulerStats {
                threads_created: 1,
                ..SchedulerStats::default()
            },
            timers: Rc::default(),
        }
    }
    /// Timed signals fired as guest virtual time passes.
    pub fn timers(&self) -> Rc<TimerQueue> {
        Rc::clone(&self.timers)
    }
    fn thread_deadline(&self) -> Option<u64> {
        self.threads
            .iter()
            .filter_map(|t| match &t.state {
                State::Waiting { deadline, .. } => *deadline,
                State::Sleeping { deadline } => Some(*deadline),
                _ => None,
            })
            .min()
    }
    pub fn next_thread(&self) -> Result<usize, SchedulerError> {
        if self.threads.len() >= MAX_THREADS {
            Err(SchedulerError::ThreadLimit)
        } else {
            Ok(self.threads.len())
        }
    }
    pub fn add(&mut self, object: ThreadObject, cpu: Cpu, priority: u8, ideal_core: i32) {
        self.dirty = true;
        let mask = if (0..3).contains(&ideal_core) {
            1u64 << ideal_core
        } else {
            7u64
        };
        self.threads.push(Thread {
            object,
            cpu,
            priority,
            effective: priority,
            ideal_core,
            core_mask: mask,
            ready_order: 0,
            state: State::Created,
            cancel_pending: false,
        });
        self.stats.threads_created += 1;
    }
    fn next_order(&mut self) -> u128 {
        // At most one enqueue per guest instruction, plus 16 simultaneous wakes.
        // Clock overflow is checked before guest execution can reach this bound.
        self.ready_order += 1;
        self.ready_order
    }
    pub fn start(&mut self, id: usize) -> bool {
        self.dirty = true;
        if !matches!(self.threads[id].state, State::Created) {
            return false;
        }
        let order = self.next_order();
        self.threads[id].ready_order = order;
        self.threads[id].state = State::Runnable;
        true
    }
    fn deadline(&self, ns: u64) -> Result<u64, SchedulerError> {
        self.stats
            .virtual_time_ns
            .checked_add(ns)
            .ok_or(SchedulerError::ClockOverflow)
    }
    pub fn wait(&mut self, targets: Vec<WaitTarget>, timeout: i64) -> Result<(), SchedulerError> {
        self.dirty = true;
        let deadline = if timeout < 0 {
            None
        } else {
            Some(self.deadline(timeout as u64)?)
        };
        self.threads[self.current].state = State::Waiting { targets, deadline };
        self.stats.blocking_waits += 1;
        Ok(())
    }
    pub fn retry_ipc(&mut self, signal: WaitTarget) {
        self.dirty = true;
        self.threads[self.current].state = State::RetryIpc(signal);
        self.stats.blocking_waits += 1;
    }
    pub fn take_cancellation(&mut self) -> bool {
        self.dirty = true;
        let pending = std::mem::take(&mut self.threads[self.current].cancel_pending);
        if pending {
            self.stats.cancelled_waits += 1;
        }
        pending
    }
    pub fn cancel_wait(&mut self, id: usize) {
        self.dirty = true;
        if matches!(self.threads[id].state, State::Waiting { .. }) {
            let order = self.next_order();
            let thread = &mut self.threads[id];
            // Replacing the wait drops retained objects and its deadline. It
            // cannot later turn an interrupted wait into a signal or timeout.
            thread.state = State::Runnable;
            thread.ready_order = order;
            thread.cpu.x[0] = crate::RESULT_INTERRUPTED;
            thread.cancel_pending = false;
            self.stats.cancelled_waits += 1;
        } else if !matches!(self.threads[id].state, State::Exited) {
            // Coalesce repeated requests. SleepThread is not a synchronization
            // wait, so cancellation remains pending without waking the sleeper.
            self.threads[id].cancel_pending = true;
        }
    }
    pub fn sleep(&mut self, ns: i64) -> Result<(), SchedulerError> {
        self.dirty = true;
        if ns == 0 {
            self.yield_requested = true;
        } else if ns == -1 || ns == -2 {
            // Yield with core migration / to any thread: also give up this
            // core's slice so other simulated cores get to run.
            self.yield_requested = true;
            self.quantum_used = THREAD_QUANTUM;
        } else if ns > 0 {
            self.threads[self.current].state = State::Sleeping {
                deadline: self.deadline(ns as u64)?,
            };
        } else {
            return Err(SchedulerError::UnsupportedSleep(ns));
        }
        Ok(())
    }
    pub fn exit_current(&mut self) -> bool {
        self.dirty = true;
        self.unpin_current();
        self.threads[self.current].state = State::Exited;
        self.threads[self.current].object.terminated.set(true);
        !self.threads.iter().any(|t| {
            matches!(
                t.state,
                State::Runnable
                    | State::RetryIpc(_)
                    | State::Waiting { .. }
                    | State::Sleeping { .. }
            )
        })
    }
    pub fn terminate_all(&mut self) {
        self.dirty = true;
        for thread in &mut self.threads {
            thread.object.terminated.set(true);
            thread.state = State::Exited;
        }
    }
    /// Account for `count` completed instructions of the current thread.
    pub fn tick(&mut self, count: u64) -> Result<(), SchedulerError> {
        self.stats.virtual_time_ns = self.deadline(count)?;
        let count = u32::try_from(count).unwrap_or(u32::MAX);
        self.quantum_used = self.quantum_used.saturating_add(count);
        Ok(())
    }
    /// Instructions the current thread may run after a successful `prepare`
    /// before `prepare` could decide anything else, barring supervisor calls.
    pub fn allowance(&self) -> u64 {
        let now = self.stats.virtual_time_ns;
        u64::from(THREAD_QUANTUM.saturating_sub(self.quantum_used))
            .min(self.next_deadline.saturating_sub(now))
            .min(u64::MAX - now)
            .max(1)
    }
    /// The host may have changed a signal while no guest code was running.
    pub fn note_external_signals(&mut self) {
        self.recheck = true;
    }
    pub fn stats(&self) -> SchedulerStats {
        self.stats
    }
    pub fn thread_summaries(&self) -> Vec<ThreadSummary> {
        self.threads
            .iter()
            .enumerate()
            .map(|(id, t)| ThreadSummary {
                id,
                state: match &t.state {
                    State::Created => "created".into(),
                    State::RetryIpc(_) => "waiting-ipc".into(),
                    State::Runnable => "runnable".into(),
                    State::Waiting { targets, deadline } => format!(
                        "waiting(targets={}, deadline={})",
                        targets.len(),
                        deadline.map_or("none".into(), |d| d.to_string())
                    ),
                    State::Sleeping { deadline } => format!("sleeping(until={deadline})"),
                    State::Exited => "exited".into(),
                },
                priority: t.priority,
                ideal_core: t.ideal_core,
                core_mask: t.core_mask,
                pc: t.cpu.pc,
                lr: t.cpu.x[30],
                fp: t.cpu.x[29],
                args: [t.cpu.x[0], t.cpu.x[1], t.cpu.x[2], t.cpu.x[3]],
            })
            .collect()
    }
    pub fn current(&self) -> usize {
        self.current
    }
    pub fn current_core(&self) -> u8 {
        self.active_core
    }
    pub fn set_thread_core_mask(&mut self, id: usize, ideal_core: i32, mask: u64) -> bool {
        self.dirty = true;
        if id < self.threads.len() {
            self.threads[id].ideal_core = ideal_core;
            self.threads[id].core_mask = if mask == 0 { 7 } else { mask };
            true
        } else {
            false
        }
    }
    pub fn get_thread_core_mask(&self, id: usize) -> Option<(i32, u64)> {
        self.threads.get(id).map(|t| (t.ideal_core, t.core_mask))
    }
    pub fn set_thread_priority(&mut self, id: usize, priority: u8) -> bool {
        self.dirty = true;
        if id < self.threads.len() && priority < 64 {
            self.threads[id].priority = priority;
            true
        } else {
            false
        }
    }
    /// Lends each waiting thread's priority to the thread it waits for, along
    /// chains of `(waiting, holding)` pairs.
    pub fn inherit_priorities(&mut self, blocked: &[(usize, usize)]) {
        self.dirty = true;
        for thread in &mut self.threads {
            thread.effective = thread.priority;
        }
        // Each pass settles at least one more link of every chain.
        for _ in 0..blocked.len() {
            let mut changed = false;
            for &(waiting, holding) in blocked {
                let lent = self.threads[waiting].effective;
                if lent < self.threads[holding].effective {
                    self.threads[holding].effective = lent;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }
    /// The priority the thread is scheduled with, including a lent one.
    pub fn urgency(&self, id: usize) -> u8 {
        self.threads.get(id).map_or(u8::MAX, |t| t.effective)
    }
    pub fn get_thread_priority(&self, id: usize) -> Option<u8> {
        self.threads.get(id).map(|t| t.priority)
    }
    fn wake(&mut self) {
        self.timers.fire(self.stats.virtual_time_ns);
        for id in 0..self.threads.len() {
            let now = self.stats.virtual_time_ns;
            let (ready, result) = match &self.threads[id].state {
                State::Waiting { targets, deadline } => {
                    if let Some(index) = targets.iter().position(WaitTarget::signaled) {
                        (true, Some((0, Some(index as u64))))
                    } else if deadline.is_some_and(|d| d <= now) {
                        (true, Some((crate::RESULT_TIMEOUT, None)))
                    } else {
                        (false, None)
                    }
                }
                State::RetryIpc(signal) => (signal.signaled(), None),
                State::Sleeping { deadline } => (*deadline <= now, None),
                _ => (false, None),
            };
            if ready {
                let order = self.next_order();
                let thread = &mut self.threads[id];
                thread.state = State::Runnable;
                thread.ready_order = order;
                if let Some((result, index)) = result {
                    thread.cpu.x[0] = result;
                    if let Some(index) = index {
                        thread.cpu.x[1] = index;
                    } else {
                        self.stats.timeouts += 1;
                    }
                }
            }
        }
        self.runnable.clear();
        for (id, thread) in self.threads.iter().enumerate() {
            if matches!(thread.state, State::Runnable) {
                self.runnable.push(id);
            }
        }
    }
    fn best(&mut self) -> Option<usize> {
        // Multi-core simulation: assign each of cores 0..2 a distinct runnable
        // thread (its own ideal-core queue first, then a migrated thread that
        // no other core holds), and run the active core's assignment. Quantum
        // expiry rotates the active core, so concurrently runnable threads all
        // progress as they would on hardware.
        let threads = || self.runnable.iter().map(|&id| (id, &self.threads[id]));
        let free = |id: usize| !self.pinned.contains(&Some(id));
        let mut assigned = self
            .pinned
            .map(|held| held.filter(|&id| matches!(self.threads[id].state, State::Runnable)));
        for (core, slot) in assigned.iter_mut().enumerate() {
            if slot.is_some() {
                continue;
            }
            *slot = threads()
                .filter(|&(id, _)| free(id))
                .filter(|(_, t)| t.ideal_core == core as i32 && (t.core_mask & (1 << core)) != 0)
                .min_by_key(|(_, t)| (t.effective, t.ready_order))
                .map(|(id, _)| id);
        }
        for core in 0..3 {
            if assigned[core].is_some() {
                continue;
            }
            assigned[core] = threads()
                .filter(|&(id, _)| free(id) && !assigned.contains(&Some(id)))
                .filter(|(_, t)| (t.core_mask & (1 << core)) != 0)
                .min_by_key(|(_, t)| (t.effective, t.ready_order))
                .map(|(id, _)| id);
        }
        for offset in 0..3 {
            let core = (self.active_core + offset) % 3;
            if let Some(id) = assigned[core as usize] {
                self.active_core = core;
                return Some(id);
            }
        }
        // Threads whose mask names no simulated core.
        threads()
            .min_by_key(|(_, t)| (t.effective, t.ready_order))
            .map(|(id, _)| id)
    }
    /// Forces the next `prepare` to run a full reschedule (wake checks and
    /// thread selection). The kernel calls this on every supervisor call.
    pub fn request_reschedule(&mut self) {
        self.dirty = true;
    }
    /// Every thread is blocked: move guest time forward to the next timer or
    /// thread deadline until a thread wakes. Timers that wake nobody are
    /// stepped through a bounded number of times, then time jumps to the
    /// earliest thread deadline (periodic timers collapse missed periods).
    /// With no thread deadline, once every live timer has fired the threads
    /// stay blocked: further firings cannot set anything new.
    fn advance_idle(&mut self) -> Option<usize> {
        let mut steps = 0;
        loop {
            let thread_deadline = self.thread_deadline();
            let timer_due = self.timers.next_due();
            let target = match (thread_deadline, timer_due) {
                (None, None) => return None,
                (Some(thread), None) => thread,
                (None, Some(timer)) => {
                    if steps > self.timers.len() {
                        return None;
                    }
                    timer
                }
                (Some(thread), Some(timer)) => {
                    if steps >= IDLE_TIMER_STEPS {
                        thread
                    } else {
                        thread.min(timer)
                    }
                }
            };
            self.stats.virtual_time_ns = self.stats.virtual_time_ns.max(target);
            self.wake();
            if let Some(best) = self.best() {
                return Some(best);
            }
            if Some(target) == thread_deadline {
                return None;
            }
            steps += 1;
        }
    }
    /// Nothing outside the current thread's instruction stream changed and its
    /// quantum is not used up.
    fn undisturbed(&self) -> bool {
        !self.dirty
            && !self.yield_requested
            && self.quantum_used < THREAD_QUANTUM
            && self.stats.virtual_time_ns < self.next_deadline
            && matches!(self.threads[self.current].state, State::Runnable)
    }
    /// Whether the next [`Self::prepare`] may take the core from a current
    /// thread that neither gave it up nor holds on to it already.
    pub fn may_preempt(&self) -> bool {
        !self.undisturbed()
            && !self.yield_requested
            && matches!(self.threads[self.current].state, State::Runnable)
            && !self.pinned.contains(&Some(self.current))
    }
    /// Keeps the current thread on its core until [`Self::unpin_current`].
    pub fn pin_current(&mut self) {
        self.pinned[usize::from(self.active_core)] = Some(self.current);
    }
    /// Returns whether the current thread was holding on to a core.
    pub fn unpin_current(&mut self) -> bool {
        let held = self.pinned.iter_mut().find(|p| **p == Some(self.current));
        held.and_then(Option::take).is_some()
    }
    pub fn prepare(&mut self, cpu: &mut Cpu) -> ScheduleOutcome {
        // Fast path: nothing outside the current thread's instruction stream
        // changed and its quantum is not used up, so it keeps running with its
        // live registers. Timed wake-ups are checked at the next quantum
        // boundary, which bounds their latency to THREAD_QUANTUM instructions.
        if self.undisturbed() {
            return ScheduleOutcome::Ready;
        }
        // The live registers are saved only if the thread stops running here.
        // A thread that is already waiting must be saved first, because waking
        // it writes its results into the saved registers.
        let previous = self.current;
        let running = matches!(self.threads[previous].state, State::Runnable);
        if !running {
            self.threads[previous].cpu.clone_from(cpu);
        }
        // Without a supervisor call, a host change or a due deadline no thread
        // can have become runnable or blocked since the last check.
        let changed = std::mem::take(&mut self.dirty)
            | std::mem::take(&mut self.recheck)
            | (self.stats.virtual_time_ns >= self.next_deadline);
        if changed {
            self.wake();
        }
        let quantum_expired = self.quantum_used >= THREAD_QUANTUM;
        if self.yield_requested || quantum_expired {
            if matches!(self.threads[self.current].state, State::Runnable) {
                let order = self.next_order();
                self.threads[self.current].ready_order = order;
            }
            self.quantum_used = 0;
            self.yield_requested = false;
            // Time-slice the simulated cores: each of the three cores gets a
            // quantum in turn (a yield stays on its core). Without this, a busy thread whose ideal core is
            // the active core starves every thread pinned to the other cores,
            // which on hardware would run concurrently.
            if quantum_expired {
                self.active_core = (self.active_core + 1) % 3;
            }
        }
        let mut best = self.best();
        if best.is_none() {
            best = self.advance_idle();
        }
        if changed {
            self.next_deadline = self
                .thread_deadline()
                .into_iter()
                .chain(self.timers.next_due())
                .min()
                .unwrap_or(u64::MAX);
        }
        let Some(next) = best else {
            self.dirty = true;
            return ScheduleOutcome::Blocked;
        };
        if next != previous {
            self.stats.context_switches += 1;
            self.quantum_used = 0;
            self.current = next;
        }
        if next != previous || !running {
            if running {
                self.threads[previous].cpu.clone_from(cpu);
            }
            cpu.clone_from(&self.threads[next].cpu);
        }
        // A thread switch is an exception return on hardware, which clears the
        // local exclusive monitor; a preempted LDXR/STXR pair must retry.
        if next != previous {
            cpu.clear_exclusive();
        }
        ScheduleOutcome::Ready
    }
}

#[cfg(test)]
mod timer_tests {
    use super::*;

    fn scheduler() -> (Scheduler, Cpu) {
        let mut scheduler = Scheduler::new(ThreadObject::new(0));
        let mut cpu = Cpu::default();
        assert_eq!(scheduler.prepare(&mut cpu), ScheduleOutcome::Ready);
        (scheduler, cpu)
    }

    #[test]
    fn a_thread_holding_a_mutex_is_not_kept_from_running_by_one_in_between() {
        let (mut scheduler, mut cpu) = scheduler();
        for (id, priority) in [(1, 50), (2, 48), (3, 20)] {
            scheduler.add(ThreadObject::new(id), Cpu::new(0, 0), priority, 0);
            scheduler.start(id);
        }
        scheduler.threads[0].state = State::Exited;
        scheduler.threads[3].state = State::Sleeping { deadline: u64::MAX };
        let run = |scheduler: &mut Scheduler, cpu: &mut Cpu| {
            assert_eq!(scheduler.prepare(cpu), ScheduleOutcome::Ready);
            scheduler.current()
        };
        assert_eq!(run(&mut scheduler, &mut cpu), 2);
        // Thread 3 waits for thread 1, which holds the mutex.
        scheduler.inherit_priorities(&[(3, 1)]);
        assert_eq!(run(&mut scheduler, &mut cpu), 1);
        assert_eq!(scheduler.get_thread_priority(1), Some(50));
        scheduler.inherit_priorities(&[]);
        assert_eq!(run(&mut scheduler, &mut cpu), 2);
        // Through a chain: 3 waits for 2, which waits for 1.
        scheduler.inherit_priorities(&[(2, 1), (3, 2)]);
        assert_eq!((scheduler.urgency(1), scheduler.urgency(2)), (20, 20));
    }
    #[test]
    fn ipc_retry_wakes_without_clobbering_the_call() {
        let (mut s, mut cpu) = scheduler();
        let signal = Rc::new(Cell::new(false));
        cpu.pc = 0x4000;
        cpu.x[..2].copy_from_slice(&[123, 456]);
        s.retry_ipc(WaitTarget(signal.clone()));
        assert_eq!(s.prepare(&mut cpu), ScheduleOutcome::Blocked);
        signal.set(true);
        assert_eq!(s.prepare(&mut cpu), ScheduleOutcome::Ready);
        assert_eq!(cpu.pc, 0x4000);
        assert_eq!(&cpu.x[..2], &[123, 456]);
    }

    #[test]
    fn a_periodic_timer_wakes_an_infinite_wait_at_its_due_time() {
        let (mut s, mut cpu) = scheduler();
        let vsync = Rc::new(Cell::new(false));
        s.timers()
            .arm_periodic(&vsync, 16_666_666, 16_666_666)
            .unwrap();
        s.wait(vec![WaitTarget(vsync.clone())], -1).unwrap();
        assert_eq!(s.prepare(&mut cpu), ScheduleOutcome::Ready);
        assert_eq!(s.stats().virtual_time_ns, 16_666_666);
        assert_eq!(cpu.x[0], 0);
        // The guest clears the event and waits for the next frame.
        vsync.set(false);
        s.wait(vec![WaitTarget(vsync.clone())], -1).unwrap();
        assert_eq!(s.prepare(&mut cpu), ScheduleOutcome::Ready);
        assert_eq!(s.stats().virtual_time_ns, 33_333_332);
    }

    #[test]
    fn unrelated_timers_do_not_stop_time_from_reaching_a_sleep_deadline() {
        let (mut s, mut cpu) = scheduler();
        let unrelated = Rc::new(Cell::new(false));
        s.timers()
            .arm_periodic(&unrelated, 100_000, 100_000)
            .unwrap();
        // 10 s of sleep spans 100k timer periods; the idle path steps a
        // bounded number of them, then jumps to the deadline.
        s.sleep(10_000_000_000).unwrap();
        assert_eq!(s.prepare(&mut cpu), ScheduleOutcome::Ready);
        assert_eq!(s.stats().virtual_time_ns, 10_000_000_000);
        assert!(unrelated.get());
        assert!(s.timers().next_due().unwrap() > 10_000_000_000);
    }

    #[test]
    fn timers_that_wake_nobody_leave_an_infinite_wait_blocked() {
        let (mut s, mut cpu) = scheduler();
        let unrelated = Rc::new(Cell::new(false));
        let never = Rc::new(Cell::new(false));
        s.timers()
            .arm_periodic(&unrelated, 100_000, 100_000)
            .unwrap();
        s.wait(vec![WaitTarget(never)], -1).unwrap();
        assert_eq!(s.prepare(&mut cpu), ScheduleOutcome::Blocked);
        assert!(unrelated.get());
        // Bounded: time moved by at most a couple of periods.
        assert!(s.stats().virtual_time_ns <= 300_000);
    }
}
