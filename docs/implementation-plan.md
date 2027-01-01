# Implementation plan

Plan baseline: 2026-10-30. This is delivery planning for the original emulator,
not a promise that commercial game compatibility follows a fixed schedule.
See [architecture.md](architecture.md) and [design.md](design.md) for boundaries
and contracts. Existing emulator settings changes and fork patches are outside
the current scope.

## Objectives and evidence

Primary platform: Switch 1 user-mode emulation on arm64 Android, with Realme
GT 7 Dream Edition / Immortalis-G720 as the first physical graphics target.
The eventual title target is the original Switch version of Pokémon Legends:
Z-A. Success claims must name the build, device, driver, title version and scene.

Current foundation: twelve original Rust crates implement bounded guest memory,
a small A64 interpreter, a static NRO subset, handles, HIPC/CMIF v0, cloned
service sessions, single-core guest scheduling, blocking event/thread waits,
virtual timeouts/cancellation and CLI/Android execution. Nineteen owned NROs exercise
the implemented behavior. All267 Rust tests and31 independent
LLVM fixture comparisons pass. The texture crate adds original BC1 RGBA UNORM
reference decoding and a reproducible fixture. BC3 and2D generic GOB unpacking
now join guest descriptors and the canonical host RGBA path.
The GPU crate adds bounded framing, shared backing, GPU mappings and owned
decoded batches, tested independently of kernel/Vulkan on the host and Android.
Original [DMA method execution](gpu-dma-methods.md) now supports bounded linear
copies with transaction preflight and sequential alias visibility. An original
[guest diagnostic bridge](guest-gpu-bridge.md) now submits those commands from
an NRO, with prepared effects and transactional kernel publication. Normal
[HIPC A/B buffers](hipc-buffers.md) now grant read-only inputs/write-only outputs
and carry commands through a second owned NRO. [Transfer-memory and copied
process objects](nv-initialization.md) now support nvdrv Initialize resource
ownership. [NV device descriptors, metadata and backing-import ioctls](nvmap-devices.md)
now pass the owned guest traces. Alloc imports existing guest backing with
retained capabilities. [NV GPU mapping](nv-gpu-address-space.md) now passes the owned guest trace.
[The integrated NV channel batch](nv-channel-batch.md) adds actual submission,
completion, rollback and lifetime checks in one APK.
[The color-clear batch](color-clear-batch.md) adds original B197 state/operations,
an interpreted clear NRO, sixteen kernel/NV cases and three pixel-exact Vulkan
command replays. M4 stays open: replay lowers clears using fixed host shaders;
a small original SM53/SPH/typed SSA/SPIR-V subset now feeds B197 draw commands,
a transactional CPU rasterizer and three guest-command Vulkan replays. A bounded synchronous live backend and visible original Catch homebrew now
work. General guest display-buffer queues remain required. See [the live slice](live-homebrew.md). See [the draw batch](guest-draw-batch.md). See
[the shader batch](shader-translation-batch.md). Fresh allocation,
broader methods and shaders remain open.

The [0.20 Android application foundation](android-app.md) adds a searchable
persistent library, bounded SAF imports, actual uploaded-NRO execution/output,
recents and saved player settings. Catch is the included playable program;
support diagnostics remain available. This implements the application shell and
content ownership, without closing the general graphics or commercial-game gates.

The Android engine/GPU Lab APK builds and passes lint, signature and native
packaging checks. Six host workloads pass on llvmpipe with zero Vulkan
validation errors and on an Android 15 SwiftShader AVD. All six, including
BC1 conversion, sampling and update/resampling, passed in the user's supplied
physical G720 0.3.0-dev report. This closes the owned host corpus checkpoint,
not guest
graphics. APK export/state retention are exercised
separately from graphics;
guest rendering, shader translation and commercial game support remain open.

The [0.21 texture batch](texture-draw-batch.md) adds actual sampled guest shaders,
vertex-to-fragment coordinates, checked texture/sampler descriptors, reference
raster pixels and Vulkan replay/presentation. The library includes a texture scene.
The combined corpus is121 checks; the previous103 records remain unchanged.
This is a bounded nearest/RGBA8/pitch-linear/w1 profile, not general game graphics.

The [0.22 indexed batch](indexed-geometry-batch.md) extends that path with real
byte/u16/u32 index buffers, signed base vertices and first-index slicing. It adds
one owned NRO, nine portable groups and three Vulkan replays, for 134 checks.
The 0.21.1 physical report confirms the prior 121 texture tests/presentation;
the supplied0.22.1 physical report confirms all134 diagnostics/six patterns. Guest depth/clipping/perspective,
general graphics services and commercial games remain separate open gates.

The [0.23 storage batch](texture-storage-batch.md) adds pitch/tiled RGBA and
BC1/BC3 canonical conversion for hosts without BC. It batches six source-format/
layout cases, ten core rejection/rollback/lifetime/budget groups and an original
NRO. One-button testing runs 151 checks and twelve visible patterns, now
[confirmed on physical G720](validation/g720-texture-storage.md).
[Ordered input snapshots and memory projection](gpu-memory-projection.md) form
the foundation for the [0.24 depth batch](depth-batch.md): a single-GOB ZF32
attachment, flat-Z triangle comparisons, depth writes and Vulkan color/depth
readback. All eight comparisons and disabled writes join one 168-check/21-pattern
run, now [confirmed on physical Mali](validation/g720-depth.md). The
[0.25 interpolation extension](sloped-depth-batch.md) adds screen-linear Z for
w=1 triangles and exact dyadic plane oracles, bringing the batch to 172 checks
and 23 patterns, now [confirmed on physical Mali](validation/g720-sloped-depth.md).
The [0.26 depth-clear batch](depth-clear-batch.md) adds sixteen rendered scenarios
and twenty portable correctness groups: 208 diagnostics and 39 patterns in one
run, now [confirmed on physical Mali](validation/g720-depth-clear.md). The
[0.27 projection batch](projection-batch.md) adds positive-W division across
textures, indexed geometry and depth:240 checks/55 patterns. New physical
confirmation is pending. Larger layouts, stencil, mixed clear masks, smooth
interpolation/clipping, broader shaders/runtime and display remain open.

## Milestones and dependency gates

| ID | Deliverable | Dependencies | Exit evidence |
| --- | --- | --- | --- |
| M0 | CPU/memory seed | None | Existing microprogram demo and tests; this seed is complete, full ISA is not |
| M1A | Original NRO loading and process memory | M0 | Valid owned fixture maps with permissions/BSS; malformed corpus rejected without partial mapping |
| M1B | Android G720 Vulkan laboratory | Can begin now, independently of M1A | Capability report plus correct native clear/triangle, texture copy and compute visibility readbacks on the actual phone |
| M2 | Minimal guest execution through kernel interfaces | M1A plus needed ISA forms | Our NRO prints a known debug string and exits through implemented guest SVC behavior |
| M3 | Threads, handles and IPC slice | M2 | Owned multithreaded program exercises events, waits, timeouts and service requests with deterministic expected results |
| M4 | Guest GPU and shader vertical slice | M1B; M3 for end-to-end guest service submission | Our guest graphics program submits real guest commands and presents a known triangle through our original shader path |
| M5A | NCA3 crypto, key hierarchy and RomFS | M1A, M4 | NCA3 section CTR decryption, master/title key derivation, RomFS IVFC mount and ExeFS multi-module relocations verified |
| M5B | AArch64 floating point and NEON vectors | M2 | Full scalar FP arithmetic, conversions, and 128-bit NEON vector load/store/math passing known-answer hardware fixtures |
| M6A | Horizon multi-core kernel and services | M3, M5A | 3-core guest scheduler, futex arbitration, full `fsp-srv`, `vi:m`/BufferQueue, `hid`, `audren:u`, and `nvdrv` GPFIFO |
| M6B | Maxwell B197 3D engine and resources | M4 | GPFIFO pushbuffers, 16 VBs, 32 attrs, two-sided stencil, MRTs, independent blend, TIC/TSC samplers, syncpoints |
| M6C | SM53 shader translator and compute | M4, M6B | Full SM53 opcodes, typed SSA IR, compute workgroup shared memory (`LDS`/`STS`), `BAR.SYNC`, and SPIR-V 1.3 emission |
| M7A | Host Vulkan Immortalis-G720 renderer | M6B, M6C | Compute-to-draw skinning barriers, EDS capability-gated static pipeline fallback, GPU BCn compute decompression, Reverse-Z |
| M7B | Android ARM64 native code execution (NCE) | M5B, M6A | Host direct execution, 16 KiB-aligned address space virtualization, fast SVC signal interception (>60 MIPS/core) |
| M8 | Pokémon Legends: Z-A acceptance campaign | M5–M7 | Verified 3D gameplay progression: title logos, menu, intro cutscene, Lumiose City exploration, saves, 30 FPS on G720 |

Build 113 evidence for M7A and M7B is in [HANDOFF](../HANDOFF.md).
GitHub ARM comparisons cover 12 homebrew programs. Direct execution currently
requires a 4 KiB host page and is opt-in for trusted games. Verify presentation,
input, time per picture and correct game speed on the physical G720 before
drawing gameplay conclusions. For the 40 fps performance target, measure
ten minutes in the same 3D scene, with p95 frame time at most 33 ms and
no rejected submissions. The guest's current interval of two at 60 Hz still
requests 30 fps. Keep clock changes separate from renderer measurements.

See the master [Pokémon Legends: Z-A Execution Plan](pokemon-legends-za-plan.md) for the complete subsystem breakdown and failure mode analysis.

M1A and the M2 fixture gate are implemented for the explicitly restricted
[NRO/ABI subset](nro-loader.md). They do not establish general NRO/libnx or
commercial startup compatibility. M1B has a buildable laboratory and initial
offscreen workloads and an initial physical-device report. Its expanded
texture, shader-stage and presentation experiments below remain open. BC1
reference/GPU conversion is implemented and its initial physical corpus passed.
The 0.3.0-dev native suite implements sampled draws and changed-content
reuse in one submission, with a CPU reference and Vulkan allocation counters.
All six now pass in the supplied physical G720 report. These are host
workloads, not M4. M3 now has verified handles, bounded CMIF requests/replies,
cloned-session identity/lifetime, manual-reset events, thread creation/context
switching, blocking waits/joins and virtual timeouts through owned NROs.
The 0.5.0-dev physical report passes all five ARM64 engine cases, including
the deterministic scheduling fixture. M3's first single-core fixture checkpoint
is verified; the supplied 0.6.0-dev report also passes cancellation. Broader
synchronization remains open. Required
guest GPU-facing services follow these foundations. Broader host format/tiling/
presentation work remains open. M4 has framing, mappings and decoded batch ownership; its owned visible guest submission/shader/image slice now works through a
diagnostic display mailbox. General VI/BufferQueue/HID remain unimplemented.

M1B is deliberately early. The project must learn what the real Mali driver can
do before assuming a shader or texture strategy. A native Android triangle
does not satisfy M4; reaching a game menu does not satisfy M8.

## First implementation batch: a real guest executable

1. Extend `memory` with a process mapping transaction and checked segment
   permissions/BSS initialization. Add cross-boundary and rollback tests;
   keep guest and host page granularity independent.
2. Add `crates/loader` with bounded readers, NRO validation and a `ProcessImage`
   description. Reject truncated headers, unsupported versions, overflowing
   offsets/sizes, incompatible overlaps and unreasonable allocation requests.
3. Create our own minimal homebrew NRO source and assembly/build script.
   Define entry state, stack and homebrew ABI requirements explicitly. This
   fixture must not depend on an emulator implementation or bundled console
   content.
4. Add only the A64 forms needed by that fixture and its startup code, with
   register/flags/fault tests. Extend to addressing, logical, pair and indirect
   branch forms as demanded by the next fixture rather than claiming full ISA.
5. Add the initial `kernel` process/context and SVC dispatcher. Implement the
   documented debug-output and process-exit behavior used by the fixture;
   validate guest buffers and preserve meaningful error outcomes.
6. Add `run-nro` to the CLI through an original session path. Raw execution
   remains available for CPU regression tests.

Done means a loader test suite, failure corpus, repeatable guest debug output,
observed process exit and a passing existing CPU/memory suite. ExitProcess has
no guest exit-status argument; do not invent one. It does not mean a
general commercial title can boot.

## First graphics batch: establish G720 feasibility

1. Add the minimum Android GPU-lab application and native boundary, with a
   reproducible arm64 build. Pin toolchain/dependency versions; verify native
   library packaging on 4 KiB and 16 KiB configurations.
2. Query actual device/driver, features, limits, queues and format/image usage
   support. Distinguish a physical GPU from a software renderer. Export a
   machine-readable report without changing the device driver.
3. Render a clear and fixed triangle, then textured/depth-tested geometry.
   Validate offscreen readbacks against owned reference data as well as the
   visible surface. Presenting one image alone does not validate all formats.
4. Exercise transfer-to-sample, compute-write-to-draw and render-to-readback
   ordering using small isolated workloads. Run synchronization validation in
   development and match outputs in non-validation builds too.
5. Prototype one exact texture fallback using an original reference decoder,
   then its GPU equivalent. Compare results, temporary allocations and memory
   peaks. This is an experiment, not permission to assume every compressed
   format can share the same path.
6. Record missing shader stages/operations and resource limits. Build a reduced
   workload for each candidate fallback. If a necessary path is unsupported,
   document the lowering/performance research required before promising it.

Done means a report and reproducible workloads on the user's actual G720,
including build/driver IDs and readback results. Desktop Vulkan tests can
validate host-independent logic but cannot replace this evidence. Until the
phone is available, parser, IR and CPU work can continue independently.

## Guest graphics integration batch

Implement the minimum service/driver-facing operations needed for an owned
guest graphics sample: GPU memory objects and mappings, channel/submission,
synchronization and display-buffer handoff. Add bounded command-list/method
decoding, initially only for the operations the sample actually emits.

Implement the original shader decoder and typed IR for that sample's vertex
and fragment stages. Validate generated SPIR-V and bind the resulting resources
through the already tested host backend. Keep self-authored command-buffer
fixtures available so GPU failures can be replayed without running the CPU or
recreating every guest service.

Required proof is the whole guest path: executable -> guest services -> guest
commands/shaders -> host renderer -> image. A host shader or manually injected
draw that bypasses guest decoding cannot satisfy this milestone.

## Incremental completeness

After the triangle, grow the workload corpus in explicit slices: indexed and
instanced draws; descriptors and vertex layouts; depth/stencil/blending;
mips/arrays/cube/volume textures; copies and aliases; compute; indirect work;
required geometry/tessellation/subgroup fallbacks; shader numerical behavior.
Prioritize according to reduced guest workloads, not assumptions about the
Z-A failure reported in another emulator.

Expand kernel/services and content loading alongside the workloads that need
them. Add shared memory, atomics/exclusive behavior, timers, service sessions,
filesystem flushes, audio and input with their own expected traces. Full
application startup, module linking, system/applet behavior and commercial
content requirements are substantive milestones, not configuration switches.

Implement ordinary in-game saves and export/import before save states. Defer
rewind, netplay, frame generation, large shader packs, cloud sync, custom driver
distribution and additional console engines until core correctness is proven.

## Performance work

Retain interpreter/reference-decoder paths. Profile first, then choose the
next optimization: hot-block CPU translation, memory fast paths, shader/pipeline
caching, batching, avoiding readbacks, conversion reuse or reduced temporary
memory. Keep changes independently reversible and compare identical workloads.

A JIT or native-execution backend is not a prerequisite to discover host GPU
limitations, but practical heavy games will require substantial CPU and GPU
performance work. There is no promise that every missing feature can be
emulated at playable speed on every Mali generation.

Track time to first frame, shader-compile stalls, frame-time distribution,
guest CPU time, GPU time where measurable, memory peaks and sustained thermal
behavior. Set title/device performance targets only after a correct baseline
exists. Generated frames do not count toward guest emulation throughput.

## Test and build workflow

For Rust changes run scoped tests, the workspace suite where cross-module
behavior changes, formatting and Clippy. Regenerate/verify assembly fixtures
when their source changes. Fuzz original executable, IPC, GPU command and shader
parsers as they are introduced. Assert failure is bounded and does not partially
commit invalid guest state.

Separate CI levels: ordinary host unit/integration tests; optional software
Vulkan correctness workloads; physical Android/Mali runs. Keep toolchain locks,
fixture hashes, workload versions and expected outputs. Do not label a test
skipped for unavailable hardware as passing on that hardware.

Development APKs use a distinct package ID and debug-export path. Stable saves
and test data have separate directories. A release requires real device evidence
for the advertised capabilities, installation verification and artifact hashes.
An APK compiling successfully does not establish game compatibility.

## Z-A acceptance record and commercial roadmap

The master engineering plan for running Pokémon Legends: Z-A is detailed in
[pokemon-legends-za-plan.md](pokemon-legends-za-plan.md). It outlines the eight
concrete implementation phases (M5A through M8), subsystem gap analysis, and the
specific architectural solutions for the five known failure modes observed on Mali GPUs:
1. **Compute-to-Draw Skinning Barriers**: Explicit `vkCmdPipelineBarrier` between compute
   deformation passes and vertex attribute fetch stages to prevent post-menu black screens.
2. **Capability-Gated Static Pipeline Specialization**: Bypassing Immortalis-G720
   driver bugs in EDS2/EDS3 dynamic vertex input strides by using pre-specialized static pipelines.
3. **Dual-View Texture Architecture**: Retaining raw Maxwell block-linear GOB data while
   performing compute-based GPU decompression from BC1/BC3/BC7 to ASTC/RGBA.
4. **Reverse-Z Clamping**: Enabling `depthClampEnable = VK_TRUE` and mapping Maxwell depth
   ranges to Vulkan `[0.0, 1.0]`.
5. **Monotonic Ticket Futex Arbitration**: Preventing multi-threaded condition variable
   deadlocks in `svcWaitProcessWideKeyAtomic`.

When the emulator executes commercial compatibility work, record the original Switch
edition, title build/update, content requirements, emulator commit, phone/Android/GPU/driver,
settings and cache state. Test repeatable menu-to-gameplay transitions, camera movement,
scene changes, saves/reloads, suspend/resume and a sustained session. Compare visible
output and behavior, not just whether the process remains alive or an FPS overlay advances.

## Main risks and planning policy

| Risk | Early action | Effect on delivery |
| --- | --- | --- |
| Incomplete guest GPU/OS research | Owned microtests and explicit evidence/provenance notes | Some features remain research work rather than predictable coding tasks |
| Mali feature gaps or driver defects | Early G720 lab and reduced fallback workloads | May require costly emulation or narrow the supported workloads/devices |
| Conversion and staging memory growth | Track all memory categories and peak working sets | A correct path may need memory optimization before a large title is viable |
| CPU/service/timing coverage | Homebrew slices and deterministic traces | A renderer alone cannot boot and run Z-A |
| Optimization changes semantics | Retained reference paths and hardware/vector comparisons | Performance changes cannot replace correctness gates |
| Limited hardware access | Keep host work independent; schedule physical-device checkpoints | Physical compatibility claims wait for actual runs |

Estimate each next bounded batch after the preceding gate reveals its missing
work. Do not assign a guaranteed Z-A completion date or convert lines of code,
test counts, a drawn triangle or a successful menu into a percentage of total
compatibility. A mature original Switch emulator is a major long-term effort;
the first near-term outcomes are the NRO/HLE and G720 feasibility slices.
