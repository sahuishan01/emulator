# Running guest code on the host CPU

Status: an option for packaged games on arm64, off by default (the app's setting
"Run game code directly (test)"). Without it, and wherever native execution
cannot start, the interpreter in `crates/a64` runs all guest code; the report
names the reason. The interpreter stays the reference.

An arm64 host executes the guest's A64 instructions itself. What the emulator
has to provide is the guest's address space at its own addresses, a way in and
out of guest code, and a replacement for the few instructions that mean
something else in a host process.

## Crates

`unsafe` stays forbidden in the workspace except in these two and in
`android-ffi`:

- `crates/host-memory`: one memory file (`memfd_create`) and blocks allocated
  from it. A block has checked `read`, `write`, `load` and `store`, belongs to
  one thread, and gives out no pointers or references. Hosts without a memory
  file use the heap behind the same interface.
- `crates/native`: the guest window, patching, entry and exit. Builds for
  `aarch64` only; elsewhere it reports that it is unavailable.

`crates/memory` keeps all decisions about regions, rights, loans, debts
(`Elsewhere`) and watches. Its backings become blocks. It reports changes of
mappings to a listener, so that it does not depend on `native`.

## Guest window

- Every committed region is mapped shared from the memory file at its guest
  address, so aliases and the emulator's own accesses see the same bytes.
- `MAP_FIXED_NOREPLACE` reserves the whole window before the first region.
  If the host has something there, native execution is refused and the
  interpreter runs the program. The phone probe (`host=` in the report) tells
  which ranges are free; the layout that the kernel reports to the guest is
  chosen inside them.
- Static homebrew can request the original 1 MiB load address with
  `Machine::native_homebrew`. Some fixtures encode only the low 32 bits of IPC
  addresses and check specific returned addresses. The initial stub area
  occupies the preceding 512 KiB and a second arena follows the image.
  Packaged games keep their high address windows.
- Rights follow the region. A page with an open debt has none, and a watched
  page is read-only. The fault settles the debt or notes the write, then the
  instruction runs again.
- The address space tells which pages became held or free since the last turn,
  so a turn without changes costs no system call.
- Host pages must be 4 KiB. With larger ones, native execution is refused.

## Patching

Code is scanned before its pages become executable. They are never writable
and executable at once.

| Instruction | Replacement |
|---|---|
| `SVC` | branch to a stub that leaves guest code |
| `MRS`/`MSR` of `TPIDR_EL0`, `MRS` of `TPIDRRO_EL0` | stub that uses the guest's value; the host's register is never changed |
| `MRS` of `CNTPCT_EL0`, `CNTVCT_EL0` | stub that leaves guest code; the kernel's clock answers |
| `MRS` of `CTR_EL0`, `DCZID_EL0`, `CNTFRQ_EL0` | the constant that the interpreter shows |
| `HVC`, `SMC`, other system registers | stub that leaves guest code; refused by name if the guest gets there |

An unpatched `SVC` would be a system call of the host. A page that could not
be scanned completely is therefore never executable. Stubs are placed within
reach of a branch (128 MiB) of each module. A stub needs registers before it
can save any, so it stores two below the guest's stack pointer, where the
guest ABI keeps nothing.

A data word in a code page can look like one of these. Patches are counted and
listed by kind, and the original words stay available to the interpreter.

## Entry and exit

Guest code runs on the emulation thread with the guest's registers, including
its stack pointer. It leaves through a stub, a fault, or the timer signal that
ends its turn. All three save a complete `Cpu` and continue in the host's
frame.

- Signal handlers use their own stack. Their first instructions restore the
  host's `x18`, which Android's libraries use as their shadow stack, from a
  fixed place on that stack, before any compiled code runs.
- A signal outside guest code goes to the handler that was there before.
- The timer signal may arrive in a stub or on the way in or out. Registers are
  then half moved, so the handler sets the timer again for a little later.
- The timer repeats every 50 µs until the turn is over. Its first signal can
  arrive before guest code is entered and has nothing to end there. With a few
  nanoseconds left that always happened up to 0.28.74, and a guest thread that
  waited in a loop then never stopped. A turn gets at least 10 µs.
- `emulator_native::activity` says what the emulation thread is doing. Other
  threads may read it while a call has not returned; the app logs it after 5 s.
- A stub knows where it goes on, so a thread returns to it with a jump. Any
  other place needs every register, which only a signal return can set.
- Entering a guest thread clears the exclusive monitor, as an exception return
  does.
- `FPCR` and `FPSR` are swapped with the other registers.

## Time

Interpreted time is one nanosecond per instruction. Native time is the host's
monotonic clock while guest code runs, plus idle time that the scheduler
skips. A turn becomes a duration instead of 64 instructions. Runs are then no
longer repeatable, so recorded tests keep using the interpreter.

The scheduler counts nanoseconds either way. `Kernel::set_quantum` makes a
a 100 µs turn for direct execution. The Android worker checks its deadline
between these turns. `nativeNs` counts direct execution time. `instructions`
counts only interpreted instructions, including single-instruction fallbacks.
Both totals survive a permanent switch to the interpreter.

An exit that native code cannot answer (a refused instruction, a real access
error) goes to the interpreter for one instruction. It runs the instruction or
reports the same error as always.

## Native throughput measurement

The CLI `bench` command and the opt-in Android package path use the same
built-in loop. The interpreter counts its 900,001 instructions and supplies
the expected registers and contents of both buffers. The native runner uses
100 µs turns, warms the mapping once and times five runs. It reports the best
rate only if all six runs match and no instruction used the interpreter.
The number describes this loop only. The native window is released before
the game opens. The app keeps the interpreter if the check fails.

## Trust

Guest code runs inside the emulator's process. Accesses outside of the window
are not checked, so a hostile program could read or change the emulator
itself. Native execution is for programs that the user trusts as much as an
installed app, and the interpreter stays available.

## Acceptance

1. Random instruction sequences give the same registers, flags and memory as
   the interpreter on an arm64 host.
2. Tests for patching, faults at debts and watches, a timer signal at every
   instruction of a stub, and a refused window.
3. All guest tests and homebrew programs run both ways.
4. Benchmark on the phone, recorded separately from host results.
