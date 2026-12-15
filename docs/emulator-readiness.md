# Android emulator readiness review

Reviewed main at 9b7f7f7 on 2026-12-15. The Android build file identifies 0.28.45-dev (85). The November host runs in HANDOFF.md are historical evidence. A release number alone cannot identify which later host changes reached the phone.

## Implementation update for 0.28.46-dev

The audit below records the baseline. The Android program path now presents
supported VI buffers and measures each stage. An original AArch64 homebrew
fixture passed pixel comparison through the interpreter and Android Vulkan
with surface replacement on an API 35 virtual device. It writes pixels using
CPU stores. A guest GPU draw, nonempty producer fences, physical Mali and
commercial compatibility remain open. See HANDOFF.md for continuation.

## What currently works

The loader, interpreter, kernel and services can advance the target package into graphics submissions on the host. Android constructs a package session in crates/android-ffi/src/program.rs. Catch and the Vulkan replay lab exercise useful subsets. Each has its own success criteria. A successful IPC, a translated shader, a queued buffer and a displayed game frame are four different events.

## Why the screen can remain black

1. In crates/services/src/binder.rs, GraphicBuffer::parse reads geometry and keeps the raw handle. QUEUE_BUFFER ignores the queue input payload and immediately frees the slot. In crates/services/src/vi.rs, present_placeholder constructs zero pixels and ignores rendering errors. The Android callback can count that as a presented frame. This alone can produce black when a buffer is queued. Whether the target reaches that exact callback on the phone still needs a trace.
2. The separate submission path in crates/services/src/nv.rs converts graphics_frame() errors to None. In crates/gpu/src/graphics.rs this helper accepts one full clear and one to three draws on at most 64 by 64 pixels, excluding DMA and depth. A valid offscreen submission need not present anything. Preserve its effects, and distinguish it from a failed display resolve.
3. The broader Maxwell translator is invoked by crates/gpu/src/shader_census.rs for diagnostic analysis. The live draw path in crates/gpu/src/draw.rs still requires a narrow pipeline and shader layout. Run 33 recorded 10 of 37 fragment programs executing under probe inputs and translating successfully. VertexB was absent at the sampled points. That observation does not establish that the guest omitted the bind. The census keys programs by address, so reused memory can hide changes. In crates/gpu/src/macros.rs mode 1 currently maps to track mode. The older hypothesis that this implementation drops equal writes in mode 1 conflicts with the code.
4. native/gpu-lab/src/gpu_lab.cpp uploads CPU pixels to Vulkan. program_on_frame ignores the byte length and can return success when rendering is skipped. The VI path takes dimensions from the guest. Bound size, stride and format before allocation, use checked arithmetic, and validate byte lengths on both sides of the callback.

## Delivery order and acceptance

| Priority | Work | Required evidence |
| --- | --- | --- |
| 1 | Separate queued, resolved, submitted, presented, skipped and failed counts. Surface the first cause. Defer host effects until reply validation succeeds. | Missing surface, invalid dimensions, failed callback, invalid reply and unsupported layout never increment presented. A valid black guest frame still counts. |
| 2 | Resolve a queued slot to retained NVMap backing, including offset, stride, format, crop, layout and producer fence. Start with one supported linear format. Release the slot after consumption. | An original guest writes alternating asymmetric images to two padded buffers through the package display path. Match expected pixels and order on host and Android after rotation, backgrounding and surface replacement. Include stale handles, delayed fences and cancellation. |
| 3 | Trace direct and macro-generated stage writes before and after expansion and at draw time, keyed by channel, submit and backing generation. Distinguish rejected replay from committed state. Implement the first required vertex and fragment pair, vertex fetch, descriptors, viewport and render target. | One guest-issued textured draw reaches the same queued image. Compare independent reference pixels against software Vulkan and physical Mali. Reject unknown state without partial writes. Expand from the first unsupported operation in the target scene. |
| 4 | Wire ProgramActivity buttons to guest HID samples, implement persistent per-user saves and replace the paced audio sink with real device output. | Guest observes hold, release, simultaneous touches and focus loss. Committed saves survive process restart and interrupted writes. Audio plays at the intended rate and resumes in sync. |
| 5 | Profile the interpreter, per-4096-instruction JSON reporting, frame uploads and synchronization. Reduce reporting overhead and reuse Vulkan resources. Keep the interpreter as a correctness oracle for any faster CPU backend. | Record time to first real frame, frame time distribution, memory, audio underruns and thermal behavior on RMX5061. Repeat cold launch, menu input, 3D transition, save/reload and sustained play on a named build. |

Release homebrew support once the original workload passes through the shared path with controls, saves and sound. Track commercial compatibility per title and scene. Use only the sandboxed dump workflow for private title testing. Keep strict Mali baseline failures separate from the normalized projection tests. No additional identical diagnostic run is needed to prioritize these changes.
