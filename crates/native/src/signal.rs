//! The way into guest code and out of it, and the signals that end a turn.
use crate::{context::offset, context::Context, patch::Exit, sys};
use std::{
    ffi::c_int,
    sync::atomic::{AtomicI32, AtomicPtr, AtomicU64, AtomicUsize, Ordering::Relaxed},
};

/// Shared with the code below, which knows the offsets.
#[repr(C)]
pub struct State {
    /// The running [`Context`], or zero while the emulator's registers are in
    /// place.
    active: AtomicU64,
    host_x18: AtomicU64,
    /// The signal stack of the thread that runs guest code.
    pub stack_low: AtomicU64,
    pub stack_high: AtomicU64,
}
extern "C" {
    #[link_name = "emulator_native_state"]
    pub static STATE: State;
    /// Runs guest code and returns when it was left. The second argument is
    /// where to start, with the context in `x16`.
    // The lint is about `u128` in C. The assembly finds fields by `offset_of!`.
    #[allow(improper_ctypes)]
    #[link_name = "emulator_native_enter"]
    pub fn enter(context: *mut Context, at: usize);
    #[link_name = "emulator_native_exit"]
    fn exit_from_stub();
    #[link_name = "emulator_native_leave"]
    fn leave();
    #[link_name = "emulator_native_trap"]
    fn trap();
    #[link_name = "emulator_native_end"]
    fn end();
    #[link_name = "emulator_native_signal"]
    fn on_signal();
}
std::arch::global_asm!(
    r#"
    .pushsection .bss.emulator_native_state,"aw",%nobits
    .p2align 4
    .hidden emulator_native_state
    .globl emulator_native_state
emulator_native_state:
    .zero 32
    .popsection

    .pushsection .text.emulator_native,"ax",%progbits
    .p2align 4
    .hidden emulator_native_enter
    .globl emulator_native_enter
emulator_native_enter:
    sub sp, sp, #176
    stp x19, x20, [sp]
    stp x21, x22, [sp, #16]
    stp x23, x24, [sp, #32]
    stp x25, x26, [sp, #48]
    stp x27, x28, [sp, #64]
    stp x29, x30, [sp, #80]
    stp d8, d9, [sp, #96]
    stp d10, d11, [sp, #112]
    stp d12, d13, [sp, #128]
    stp d14, d15, [sp, #144]
    mrs x9, fpcr
    stp x18, x9, [sp, #160]
    mov x9, sp
    str x9, [x0, #{host_sp}]
    adrp x9, emulator_native_state
    add x9, x9, :lo12:emulator_native_state
    str x18, [x9, #8]
    str x0, [x9]
    mov x16, x0
    mov x17, x1
    add x9, x16, #{v}
    ldp q0, q1, [x9]
    ldp q2, q3, [x9, #32]
    ldp q4, q5, [x9, #64]
    ldp q6, q7, [x9, #96]
    ldp q8, q9, [x9, #128]
    ldp q10, q11, [x9, #160]
    ldp q12, q13, [x9, #192]
    ldp q14, q15, [x9, #224]
    ldp q16, q17, [x9, #256]
    ldp q18, q19, [x9, #288]
    ldp q20, q21, [x9, #320]
    ldp q22, q23, [x9, #352]
    ldp q24, q25, [x9, #384]
    ldp q26, q27, [x9, #416]
    ldp q28, q29, [x9, #448]
    ldp q30, q31, [x9, #480]
    ldr x9, [x16, #{fpcr}]
    msr fpcr, x9
    ldr x9, [x16, #{fpsr}]
    msr fpsr, x9
    ldr x9, [x16, #{nzcv}]
    msr nzcv, x9
    ldr x9, [x16, #{sp}]
    mov sp, x9
    ldp x0, x1, [x16]
    ldp x2, x3, [x16, #16]
    ldp x4, x5, [x16, #32]
    ldp x6, x7, [x16, #48]
    ldp x8, x9, [x16, #64]
    ldp x10, x11, [x16, #80]
    ldp x12, x13, [x16, #96]
    ldp x14, x15, [x16, #112]
    ldp x18, x19, [x16, #144]
    ldp x20, x21, [x16, #160]
    ldp x22, x23, [x16, #176]
    ldp x24, x25, [x16, #192]
    ldp x26, x27, [x16, #208]
    ldp x28, x29, [x16, #224]
    ldr x30, [x16, #240]
    br x17

    // The signal handler turns this into a jump with every register set.
    .hidden emulator_native_trap
    .globl emulator_native_trap
emulator_native_trap:
    brk #0x4e

    .hidden emulator_native_exit
    .globl emulator_native_exit
emulator_native_exit:
    stp x0, x1, [x16]
    stp x2, x3, [x16, #16]
    stp x4, x5, [x16, #32]
    stp x6, x7, [x16, #48]
    stp x8, x9, [x16, #64]
    stp x10, x11, [x16, #80]
    stp x12, x13, [x16, #96]
    stp x14, x15, [x16, #112]
    stp x18, x19, [x16, #144]
    stp x20, x21, [x16, #160]
    stp x22, x23, [x16, #176]
    stp x24, x25, [x16, #192]
    stp x26, x27, [x16, #208]
    stp x28, x29, [x16, #224]
    str x30, [x16, #240]
    ldp x0, x1, [sp], #16
    stp x0, x1, [x16, #128]
    mov x0, sp
    str x0, [x16, #{sp}]
    mrs x0, nzcv
    str x0, [x16, #{nzcv}]
    mrs x0, fpcr
    str x0, [x16, #{fpcr}]
    mrs x0, fpsr
    str x0, [x16, #{fpsr}]
    add x9, x16, #{v}
    stp q0, q1, [x9]
    stp q2, q3, [x9, #32]
    stp q4, q5, [x9, #64]
    stp q6, q7, [x9, #96]
    stp q8, q9, [x9, #128]
    stp q10, q11, [x9, #160]
    stp q12, q13, [x9, #192]
    stp q14, q15, [x9, #224]
    stp q16, q17, [x9, #256]
    stp q18, q19, [x9, #288]
    stp q20, q21, [x9, #320]
    stp q22, q23, [x9, #352]
    stp q24, q25, [x9, #384]
    stp q26, q27, [x9, #416]
    stp q28, q29, [x9, #448]
    stp q30, q31, [x9, #480]

    // The context is saved and in x16.
    .hidden emulator_native_leave
    .globl emulator_native_leave
emulator_native_leave:
    ldr x9, [x16, #{host_sp}]
    mov sp, x9
    ldp x18, x9, [sp, #160]
    msr fpcr, x9
    adrp x9, emulator_native_state
    add x9, x9, :lo12:emulator_native_state
    str xzr, [x9]
    ldp x19, x20, [sp]
    ldp x21, x22, [sp, #16]
    ldp x23, x24, [sp, #32]
    ldp x25, x26, [sp, #48]
    ldp x27, x28, [sp, #64]
    ldp x29, x30, [sp, #80]
    ldp d8, d9, [sp, #96]
    ldp d10, d11, [sp, #112]
    ldp d12, d13, [sp, #128]
    ldp d14, d15, [sp, #144]
    add sp, sp, #176
    ret
    .hidden emulator_native_end
    .globl emulator_native_end
emulator_native_end:

    // Compiled code may use x18 for its shadow stack, so the host's value has
    // to be back before any runs. Other threads have another signal stack.
    .p2align 4
    .hidden emulator_native_signal
    .globl emulator_native_signal
emulator_native_signal:
    adrp x9, emulator_native_state
    add x9, x9, :lo12:emulator_native_state
    ldp x10, x11, [x9, #16]
    mov x12, sp
    cmp x12, x10
    b.lo 1f
    cmp x12, x11
    b.hi 1f
    ldr x10, [x9]
    cbz x10, 1f
    ldr x18, [x9, #8]
1:
    b {handler}
    .popsection
"#,
    host_sp = const offset::HOST_SP,
    v = const offset::V,
    fpcr = const offset::FPCR,
    fpsr = const offset::FPSR,
    nzcv = const offset::NZCV,
    sp = const offset::SP,
    handler = sym handle,
);
pub fn exit_address() -> u64 {
    exit_from_stub as usize as u64
}
pub fn trap_address() -> usize {
    trap as usize
}

const SIGNALS: [c_int; 6] = [
    sys::SIGILL,
    sys::SIGTRAP,
    sys::SIGBUS,
    sys::SIGFPE,
    sys::SIGSEGV,
    sys::SIGTURN,
];
struct Old {
    handler: AtomicUsize,
    flags: AtomicU64,
}
static OLD: [Old; SIGNALS.len()] = [const {
    Old {
        handler: AtomicUsize::new(0),
        flags: AtomicU64::new(0),
    }
}; SIGNALS.len()];
static TIMER: AtomicI32 = AtomicI32::new(-1);
static STUBS: AtomicPtr<[u64; 2]> = AtomicPtr::new(std::ptr::null_mut());
static STUB_RANGES: AtomicUsize = AtomicUsize::new(0);

/// Handle the signals that guest code can cause, for the rest of the process.
/// All others still go where they went before.
pub fn install() -> Result<(), std::io::Error> {
    for (&signal, old) in SIGNALS.iter().zip(&OLD) {
        let action = sys::Action {
            handler: on_signal as usize,
            flags: (sys::SA_SIGINFO | sys::SA_ONSTACK | sys::SA_RESTART) as u64,
            restorer: 0,
            mask: 1 << (sys::SIGTURN - 1),
        };
        // SAFETY: the handler passes everything on that is not about guest
        // code on the thread that owns the signal stack.
        let before = unsafe { sys::set_action(signal, &action)? };
        if before.handler != action.handler {
            old.flags.store(before.flags, Relaxed);
            old.handler.store(before.handler, Relaxed);
        }
    }
    Ok(())
}
/// What the handler may look at during the next [`enter`]. The stubs must stay
/// where they are until it returns.
pub fn prepare(timer: c_int, stubs: &[[u64; 2]]) {
    TIMER.store(timer, Relaxed);
    STUB_RANGES.store(0, Relaxed);
    STUBS.store(stubs.as_ptr().cast_mut(), Relaxed);
    STUB_RANGES.store(stubs.len(), Relaxed);
}

/// `ucontext_t` of 64-bit Linux on Arm up to the records.
#[repr(C)]
struct UserContext {
    flags: u64,
    link: usize,
    stack: [u64; 3],
    mask: [u64; 16],
    _gap: u64,
    fault: u64,
    x: [u64; 31],
    sp: u64,
    pc: u64,
    pstate: u64,
    _pad: u64,
    records: [u8; 4096],
}
const _: () = assert!(std::mem::offset_of!(UserContext, fault) == 176);
const _: () = assert!(std::mem::offset_of!(UserContext, records) == 464);
/// Vector registers inside of the records.
#[repr(C)]
struct Vectors {
    magic: u32,
    size: u32,
    fpsr: u32,
    fpcr: u32,
    v: [u128; 32],
}
const VECTORS: u32 = 0x4650_8001;
const SYNDROME: u32 = 0x4553_5201;
/// Address of a record's header.
fn record(user: &mut UserContext, magic: u32) -> Option<*mut u8> {
    let mut at = 0;
    while at + 16 <= user.records.len() {
        let word = |at: usize| {
            let bytes = user.records.get(at..at + 4)?;
            Some(u32::from_ne_bytes(bytes.try_into().ok()?))
        };
        let (kind, size) = (word(at)?, word(at + 4)? as usize);
        if kind == magic {
            return Some(user.records[at..].as_mut_ptr());
        }
        if kind == 0 || size < 16 {
            return None;
        }
        at += size;
    }
    None
}
const FLAGS: u64 = 0xf000_0000;
/// Branch target state, which belongs to the interrupted instruction.
const BRANCH_TYPE: u64 = 0xc00;

fn save(user: &mut UserContext, context: &mut Context) {
    context.x = user.x;
    context.sp = user.sp;
    context.pc = user.pc;
    context.nzcv = user.pstate & FLAGS;
    if let Some(at) = record(user, VECTORS) {
        // SAFETY: the kernel puts a complete, aligned record behind this mark.
        let vectors = unsafe { &*at.cast::<Vectors>() };
        context.v = vectors.v;
        context.fpsr = vectors.fpsr.into();
        context.fpcr = vectors.fpcr.into();
    }
}
fn restore(context: &Context, user: &mut UserContext) {
    user.x = context.x;
    user.sp = context.sp;
    user.pc = context.pc;
    user.pstate = user.pstate & !(FLAGS | BRANCH_TYPE) | context.nzcv & FLAGS;
    if let Some(at) = record(user, VECTORS) {
        // SAFETY: as in `save`.
        let vectors = unsafe { &mut *at.cast::<Vectors>() };
        vectors.v = context.v;
        vectors.fpsr = context.fpsr as u32;
        vectors.fpcr = context.fpcr as u32;
    }
}
fn in_stub(pc: u64) -> bool {
    let count = STUB_RANGES.load(Relaxed);
    // SAFETY: `prepare` stored a slice that outlives the run of guest code,
    // and this is only asked during one.
    (0..count).any(|i| unsafe {
        let [start, end] = *STUBS.load(Relaxed).add(i);
        (start..end).contains(&pc)
    })
}
/// Called by `emulator_native_signal` with the arguments of a signal handler.
/// It must not allocate, lock or panic.
unsafe extern "C" fn handle(signal: c_int, info: *mut u8, user: *mut UserContext) {
    let here = &raw const signal as u64;
    // SAFETY: the state is part of this library and made of atomics.
    let state = unsafe { &STATE };
    let low = state.stack_low.load(Relaxed);
    let ours = (low..state.stack_high.load(Relaxed)).contains(&here);
    let active = state.active.load(Relaxed) as *mut Context;
    if !ours || active.is_null() {
        // SAFETY: the arguments are passed on unchanged.
        return unsafe { pass_on(signal, info, user) };
    }
    // SAFETY: the kernel made this for the handler alone. Guest code of this
    // thread is interrupted, so nobody else uses the context either.
    let (frame, context) = unsafe { (&mut *user, &mut *active) };
    let pc = frame.pc;
    if signal == sys::SIGTRAP && pc == trap as usize as u64 {
        return restore(context, frame);
    }
    let between = (enter as usize as u64..end as usize as u64).contains(&pc);
    if signal == sys::SIGTURN && (between || in_stub(pc)) {
        // Registers are on their way. Try again a little later.
        return sys::set_timer(TIMER.load(Relaxed), 20_000);
    }
    if between {
        // SAFETY: as above.
        return unsafe { pass_on(signal, info, user) };
    }
    save(frame, context);
    let exit = match signal {
        sys::SIGTURN => Exit::Turn,
        sys::SIGSEGV | sys::SIGBUS => {
            context.fault = frame.fault;
            // SAFETY: the record is a header and one 64-bit word. Only data
            // aborts (class 0x24) tell whether they were writes.
            let syndrome = record(frame, SYNDROME)
                .map_or(0, |at| unsafe { at.add(8).cast::<u64>().read_unaligned() });
            let data = syndrome >> 26 & 0x3f == 0x24;
            Exit::Fault(data && syndrome >> 6 & 1 != 0)
        }
        n => Exit::Signal(n as u8),
    };
    context.exit = exit.code();
    context.resume = 0;
    frame.x[16] = active as u64;
    frame.pc = leave as usize as u64;
    frame.pstate &= !BRANCH_TYPE;
}
/// Do what would have happened without this handler.
unsafe fn pass_on(signal: c_int, info: *mut u8, user: *mut UserContext) {
    let Some(at) = SIGNALS.iter().position(|&s| s == signal) else {
        return;
    };
    let handler = OLD[at].handler.load(Relaxed);
    let flags = OLD[at].flags.load(Relaxed);
    match handler {
        // A turn that ended by itself just before its timer.
        0 | 1 if signal == sys::SIGTURN => {}
        1 => {}
        0 => {
            // Back to the default, which ends the process when the
            // instruction runs again.
            // SAFETY: the default action has no handler.
            let _ = unsafe { sys::set_action(signal, &sys::Action::default()) };
        }
        _ if flags & sys::SA_SIGINFO as u64 != 0 => {
            // SAFETY: the former handler was registered with this signature.
            unsafe {
                let handler: unsafe extern "C" fn(c_int, *mut u8, *mut UserContext) =
                    std::mem::transmute(handler);
                handler(signal, info, user);
            }
        }
        _ => {
            // SAFETY: as above.
            unsafe {
                let handler: unsafe extern "C" fn(c_int) = std::mem::transmute(handler);
                handler(signal);
            }
        }
    }
}
