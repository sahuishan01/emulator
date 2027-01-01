# Compute launches

`crates/gpu/src/compute.rs` runs the launches of the compute class (B1C0) and
`crates/shader/src/compute.rs` runs their programs. Everything is original
code, written from NVIDIA's published class and QMD headers.

## A launch

1. The registers a launch reads are kept per channel: descriptor address,
   program region, texture header and sampler pools, bindless bank.
2. `SEND_SIGNALING_PCAS_B` with the schedule bit starts it. The 256-byte
   descriptor (QMD 1.7) gives the program, the grid, the group size and up to
   eight constant buffers.
3. Memory is read as all earlier commands of the submission leave it, in pages
   of 4 KiB. Stores go to a copy that later threads and groups see.
4. After the last group, only the bytes that were stored are queued like any
   other write of the submission. A failure before that changes nothing, and
   takes back the whole submission.

## A program

Threads run in warps of 32. The waiting block with the lowest address runs
first, so threads that took different ways meet again. Votes and shuffles see
the threads of their warp that execute the instruction. Atomic operations are
ordered by thread. Groups run one after another, which is one of the orders
the hardware may use.

Operations that only compute programs need (`compute::Op`) have a decoder of
their own. Graphics programs still refuse them.

## What is refused

Each of these ends the submission with `Compute(reason)`:

- queues, launches that follow a launch, semaphore releases by the descriptor
- float modes other than those of graphics programs
- barriers, shared memory and any instruction that is not decoded
- stores to bytes that the launch also reads as a constant, a texture or its
  program, or under another address
- more than 65,536 groups, 1,536 threads per group or 200 million instructions

The report semaphore of the class (`0x1b00` to `0x1b0c`) releases one word, or a
word with a timestamp. Waking the host, reductions and traps are refused.

## Tests

`crates/shader/tests/compute.rs` (programs) and `crates/gpu/tests/compute.rs`
(launches through the command stream: results, order, refusals, rollback). All
programs in them are written by hand. There is no physical-device evidence, as
launches run on the CPU.
