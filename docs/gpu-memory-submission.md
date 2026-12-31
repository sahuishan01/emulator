# Shared backing and decoded submission ownership

Version 0.7.0-dev adds original CPU/GPU shared backing, GPU virtual mappings and
a bounded queue of captured/decoded commands. The separate
[0.8.0-dev DMA executor](gpu-dma-methods.md) consumes decoded batches to execute
bounded linear copies. Neither is a completed NV service/ioctl or shader path.

## Storage and access

CPU regions retain slices of fixed-length owned backing with opaque stable IDs.
Imported Vec spare capacity is dropped before backing is retained. Protect/unmap
split metadata without copying bytes. `AddressSpace::pin` checks the complete
committed range and requested rights, returning a capability-limited MemoryView.
CPU aliases and GPU mappings observe the same bytes. Existing views retain
their granted rights and original backing after CPU protection/unmap or address
reuse; new views must pass the current CPU permissions.

`mapped_bytes` counts logical CPU mappings including aliases. `resident_bytes`
counts originating allocations until their last view disappears, including GPU
mappings and queue pins. Both have a configured cap, preventing unmap/remap
from evading the origin's resident budget. A surviving fragment retains its
whole original allocation; a paged allocator remains future work. These counts
exclude other host/driver heap allocations. Rc/RefCell supports one host executor;
no public backing borrow or raw pointer escapes. Concurrent renderer ownership
and host Vulkan coherence require additional synchronization.

GPU addresses are separate 40-bit GpuVa values. Mapping IDs are never reused.
Empty/overflowing/overlapping ranges, byte-budget excess, more than 8192 mappings
or 65536 backing spans fail (one submission may still pin at most 4096). Reads/writes preflight every mapping before touching
bytes. Execute access is unsupported. Unmapping requires the exact mapping ID;
old pinned ranges cannot be redirected by reusing a GPU virtual address.

## Speculative mapping snapshots

0.14 adds snapshot_for_transaction for isolated mapping metadata of the same
address space. Space identity is preserved; publish only one branch and do not
write shared bytes while preparing a candidate. Mapping IDs now come from a
non-reused host allocator across snapshots, so rejected candidates cannot recycle
identities. Only mapping metadata/view references are cloned. Guest VA allocation
and publication belong to the [NV address-space service](nv-gpu-address-space.md).

## Queue ownership and limits

A queue is bound to one GPU address space. Admission validates GPFIFO entries,
pins readable ranges, captures immutable command bytes and decodes the joined
stream. A packet may continue across entries within the same batch. CPU writes
after admission affect live storage but not captured commands. This is an
explicit reference capture policy, not asynchronous hardware fetch timing.

An invalid late entry/range/packet or exhausted budget publishes no partial
batch or ID. Submission IDs include queue identity; cross-queue and out-of-order
release fail. Original backing remains retained until FIFO `release_front`,
even after CPU/GPU unmap and address reuse. Releasing decoded work does not
signal GPU completion, advance a guest syncpoint or execute a method.

Hard ceilings: 256 entries and 64 KiB captured bytes per batch; 16 pending batches,
1 MiB captured bytes, 16384 decoded writes and 4096 retained spans per queue.
Smaller host budgets work. Continuation across separate batches is unsupported.

## Evidence and remaining work

Tests cover identity/alias visibility, protection and unmap, address reuse,
permissions/bounds, atomic failures, pinned resident limits, entry-spanning
packets, immutable capture, ownership, queue limits and ordered release. Existing
CPU/loader/kernel tests also run against shared backing.

Android adds a separate `gpuCore` group with ownership cases and, in suite 2,
an original DMA method-execution case.
The alias case releases all backing. The queue case captures two batches/four
writes, retains the first across address reuse and ends with zero resident
bytes/pending work. These are distinct from seven guest NROs and six host Vulkan
cases; they do not establish guest graphics.

Next: NV service/ioctl/object registration, broader class/method execution,
synchronization, original shader decode/IR/SPIR-V and renderer integration.
M4's guest-program-to-image gate remains open.
