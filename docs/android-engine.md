# Android original-engine checks

Version 0.21.1-dev embeds the original Rust engine into the Android app, with
diagnostics under Settings and a [library/import/player foundation](android-app.md).
The CPU backend interprets guest A64 instructions on both host
architectures. It does not execute guest bytes as host machine code.

The app's worker calls Rust once to execute sixteen original NRO fixtures
described in [kernel-ipc.md](kernel-ipc.md), runs fifty integrated NV protocol scenarios, separately runs eleven actual GPU-core
memory/command cases, including original DMA execution, runs twenty-five portable shader scenarios, then calls the nineteen-test
C++ Vulkan suite (six native cases, three clear replays, three translated-shader draws,
three guest-command draw replays, a live guest check and three sampled-texture replays). The Rust checks validate actual debug output, instruction/IPC
counts, guest memory results and zero remaining handles after process exit.
The result is not hardcoded successful output. Each native group reports its
own failure; one failed group does not discard the other's diagnostic report.

## Native boundary

`crates/android-ffi` builds as a static library, linked into the existing
`libemulator_gpu_lab.so`. C exports are `emulator_run_reference_guests_v2()` and
`emulator_run_gpu_core_checks_v2()` plus `emulator_run_nv_checks_v2()` and `emulator_run_shader_checks_v2()`, each returning EngineReport. The C/Rust layout is a
16392-byte, 4-byte-aligned value: u32 ABI version, u32 byte length, and 16384
initialized payload bytes. Rust returns owned bytes by value, so callers never
receive a Rust pointer or allocation and need no free callback. JNI validates
ABI version/capacity before creating the Java byte array. ABI 2 increases the
payload from 4096 to 8192 bytes for the eleventh case and is 16384 bytes since 0.28.70. All exports use `_v2`
symbols, so stale ABI 1 callers fail to link instead of accepting an incompatible
return layout. Rust/JNI rebuild together; size, alignment and offset are checked.

Core crates still forbid unsafe Rust. This boundary permits the no-mangle
export attribute only and contains no unsafe blocks or raw-pointer arguments.
Rust panics are caught at the exported function and produce a bounded failed
report. Allocation failure or a process/driver crash is not isolated by this
mechanism. Dedicated live and imported-program APIs now provide bounded
lifecycle/session/surface ownership; they are distinct from the reference-report ABI.

## Build

The Gradle task builds both Android Rust archives before configuring CMake.
Pins: Rust 1.85.1; NDK 28.2.13676358; Android minimum API 31; Gradle 8.9,
AGP 8.7.3, Kotlin 2.0.21, CMake 3.22.1, compile/target SDK 35 and build-tools
34.0.0. JDK 17 or 21 works. The cross-build helper currently supports Linux
hosts and uses two Cargo jobs. It sets RUSTC explicitly to the named rustup
toolchain, even when the system compiler appears first in PATH. It does not
change the user's global Rust default.

```sh
rustup toolchain install 1.85.1 --profile minimal --target aarch64-linux-android --target x86_64-linux-android
cd android
./gradlew :gpu-lab:assembleDebug :gpu-lab:lintDebug --no-daemon
```

The SDK defaults to `~/Android/Sdk`, with ANDROID_SDK_ROOT/ANDROID_HOME overrides.
Archives are under `target/android-engine/<abi>/`; the APK is
`android/gpu-lab/build/outputs/apk/debug/gpu-lab-debug.apk`. Packaging checks
verify signature, ARM64/x86_64 ELF identity and 16 KiB ELF/ZIP alignment:

```sh
python3 tools/verify_gpu_apk.py android/gpu-lab/build/outputs/apk/debug/gpu-lab-debug.apk
cargo run --offline -p emulator-android-ffi --example reference_report
cargo run --offline -p emulator-android-ffi --example reference_report -- gpu-core
```

The host example executes the same checks without JNI. Passing it does not
validate the Android C ABI or either Android runtime architecture.

## Report and device checkpoint

Schema4/workload23 requires all five groups for combined allPassed. One Run all
checks tap runs121 cases: sixteen interpreted NROs (suite13), fifty NV scenarios
(suite3), eleven GPU-core cases(suite3), twenty-five shader cases(suite3) and
nineteen Vulkan checks(workload9). Summary/export stay together; older workload
caches are invalidated. Texture/varying semantics, the new value ABI and visible
scene are documented in [the texture batch](texture-draw-batch.md).

The new color-clear NRO executes 5571 instructions/25 IPC/2 copies/18 A/11 B/
603 descriptor bytes and closes all handles/transfer objects/loans. Every pixel
matches the independent image formula. The additional sixteen NV scenarios
exercise B197 state, masks/rectangles, rights, padding, rejection, reply rollback,
aliases, context selection and lifetime. They call actual kernel APIs without
interpreting guest CPU bytes. See [the graphics batch](color-clear-batch.md).

The separate value-only export, emulator_guest_clear_replay_v1(index), returns a
1264-byte/four-byte-aligned clear-plan/image value, with checked offsets and no
pointers. It is consumed by C++ inside the Vulkan group. Case 0 runs the NRO
and replays its actual command bytes through the original decoder. Other cases
replay owned BGRA/masked fixtures. Fixed host shaders lower clear operations;
the separate raw SM53 subset now translates owned shaders to SPIR-V for three
new Vulkan draws. The new guest-command replay also derives shaders/vertices/
scissor from B197 state. The live Catch and texture scene now present; general display services remain open. The new shader
value ABI and exact semantics are in [shader translation](shader-translation-batch.md).
All four EngineReport exports retain ABI2.

The [supplied0.17 phone report](validation/g720-shader-translation-batch.md) confirms
all78 prior ARM64/G720 cases. This expanded batch awaits phone evidence.
Broader rendering, async synchronization, commercial startup and Z-A remain open.
Historical software/physical records remain under docs/validation/.

After the owned AVD boots, verify the entire flow with:

```sh
python3 tools/qa_android_batch.py --apk android/gpu-lab/build/outputs/apk/debug/gpu-lab-debug.apk --output reports/android-qa/v0.21.1-dev/batch --version 0.21.1-dev --workload 23 --previous-workload 22 --gpu-tests 19 --gpu-workload 9 --engine-reference reports/v0.21.1-host-engine.json --nv-reference reports/v0.21.1-host-nv.json --core-reference reports/v0.21.1-host-gpu-core.json --shader-reference reports/v0.21.1-host-shader.json --shutdown
```

Generate references with the reference_report example (default, nv, gpu-core, shader).
The tool compares all Rust fields except architecture, checks every Vulkan
outcome and summary, then verifies byte-exact export/cold restore and logs.
Upgrade requires a cached successful prior-workload report. --resume preserves
upgrade evidence while revalidating an existing successful current batch.

The seventh Rust export `emulator_guest_draw_replay_v1` returns50452 owned bytes
with captured draw state/modules/vertices and an independent image. Its Rust/C++
layout and exact limits are in [the draw contract](guest-draw-batch.md). The new
NRO runs5571 instructions/25 IPC/2 copies/18 A/11 B/603 bytes and zero resources;
all128 output pixels are checked. The shader group adds strict SPH profile and
1280 header mutation/truncation/stage checks within four new report scenarios.
