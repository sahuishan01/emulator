# 🎮 Original emulator

![Rust](https://img.shields.io/badge/Rust-1.85%2B-DEA584?logo=rust&logoColor=white)
![Android](https://img.shields.io/badge/Android-app-3DDC84?logo=android&logoColor=white)
![Vulkan](https://img.shields.io/badge/Vulkan-replay-AC162C?logo=vulkan&logoColor=white)
![Target](https://img.shields.io/badge/target-Mali--G720%20Immortalis-orange)
![Status](https://img.shields.io/badge/status-debug%20dev%20build-yellow)
![Clean room](https://img.shields.io/badge/core-written%20from%20scratch-blue)

A **Nintendo Switch 1 emulator written from scratch** in Rust, targeting Android on the Realme GT 7 Dream Edition (Mali Immortalis-G720). Pokémon Legends: Z-A is the long-term compatibility target.

> ⚠️ **Status:** this is a debug development build. It runs our own original homebrew programs and GPU test workloads. **It does not run commercial Switch games** and does not run Z-A. Nothing from existing emulator cores is linked or copied. Earlier Eden/Lemon checkouts under `upstream/` are historical references only, ignored by Git and outside the Cargo workspace (see `docs/research/references.lock.json`).

📚 Plans: [architecture](docs/architecture.md) · [runtime design](docs/design.md) · [implementation milestones](docs/implementation-plan.md) · [Z-A plan](docs/pokemon-legends-za-plan.md) · current state in [HANDOFF.md](HANDOFF.md)

---

## 🗺️ How it works

```mermaid
flowchart LR
    NRO["📦 Homebrew NRO<br/>(our own programs)"] --> L["🧩 loader<br/>NRO0, PFS0, NPDM, NSO, NCA3 header"]
    L --> CPU["🧠 a64<br/>interpreter subset"]
    CPU -- "SVC" --> K["⚙️ kernel<br/>threads, waits, IPC, events"]
    K --> SV["🔌 services<br/>sm, nvdrv, NVMap, channels"]
    SV --> G["🖼️ gpu<br/>GPFIFO framing, DMA, clear, draw"]
    G --> SH["✨ shader<br/>SM53 to typed IR to SPIR-V"]
    G --> REF["🧮 CPU reference renderer"]
    SH --> VK["🔺 Vulkan replay<br/>native/gpu-lab"]
    REF -. "pixel-exact comparison" .- VK
    VK --> AND["📱 Android app<br/>Catch demo, textures, diagnostics"]
```

---

## ✅ What works today

| Area | State |
|---|---|
| 🧠 **CPU** | A64 interpreter subset: moves, ADR/ADRP, add/sub with flags, branches, CBZ/CBNZ, LDR/STR, `MRS TPIDRRO_EL0`, `SVC`. Other forms fail explicitly. No full ISA, FP/SIMD, atomics or MMU model yet. |
| 📦 **Loading** | Bounded static NRO loader (RX/R/RW segments, BSS, guarded stack). Clean-room PFS0, NPDM and NSO support, plus a bounded NCA3 main-header parser. |
| 🔐 **Crypto** | Dependency-free `emulator-crypto` crate with AES-128, CTR/XTS and a key-file parser. Not constant-time or production-hardened, and not yet wired to NCA decryption. See [crypto limits](docs/crypto-primitives.md). |
| ⚙️ **Kernel and IPC** | Handles, HIPC/CMIF v0 with A/B buffers, cloned sessions, events, thread scheduling with virtual timeouts, joins, cancellation and transfer memory. See [kernel/IPC](docs/kernel-ipc.md) and [scheduling](docs/scheduling.md). |
| 🔌 **Services** | Service manager, nvdrv Initialize, NVMap, GPU address spaces and channels, DMA and color-clear submission with fences. See [nvmap](docs/nvmap-devices.md), [address space](docs/nv-gpu-address-space.md) and [channels](docs/nv-channel-batch.md). |
| 🖼️ **GPU** | GPFIFO and method framing, DMA copies, color clears, shader-backed draws (SPH headers, vertex fetch, B197 state), textures (RGBA/BGRA, pitch/tiled, BC1/BC3 software fallback), indexed geometry, depth, depth clear and projection. |
| ✨ **Shaders** | Original typed IR and SPIR-V emitter for a small SM53 subset, differentially checked against a reference executor. See [shader translation](docs/shader-translation-batch.md). |
| 📱 **Android app** | Library of imported homebrew, the live **Catch** demo with touch input and Vulkan presentation, a texture scene, one-tap diagnostics with JSON export, and an in-app updater. |

### 🚧 Still open

Broader GPU method execution, wider shader coverage and interfaces, general display and HID services, most CPU instructions, practical performance, and commercial games. The latest physical report passes 239/240 checks. The projected inset texture still fails an exact pixel comparison, and a physical repair isn't confirmed yet (see the [0.27.2 investigation](docs/inset-evidence.md)). The experimental [normalized projection candidate](docs/normalized-projection.md) is unconfirmed on hardware.

---

## 📱 Android app

The **0.28.48-dev** app opens a persistent, searchable homebrew library with Drift, Catch and a guest texture scene. You can import static `.nro` files through Android's file picker, run their real code with visible output and errors, and save recents and player settings. See [app architecture, import contract and limits](docs/android-app.md).

| Feature | How to use it |
|---|---|
| **Play Drift** | Search for **Drift**, tap **Play Drift**, and hold ▲ or ▼ to fly through the gaps. Tap **Restart** after a collision. This included AArch64 program draws into guest memory and queues its frames through VI. |
| 🎮 **Play Catch** | Tap **Play Catch** in the library. Drag to catch the falling green square with the red paddle, hold Left/Right to keep moving, and use Pause/Resume and Reset. The emulated NRO runs the game logic and GPU submissions. See [live homebrew](docs/live-homebrew.md). |
| 🖼️ **Texture scene** | **Texture scene → Open scene**, then **Next pattern** cycles through RGBA, BGRA, updated textures, indexed geometry, storage variants, depth, depth-clear and projection cases. These render captured guest shaders and descriptors through Vulkan; they aren't prerecorded images. See [texture draws](docs/texture-draw-batch.md). |
| ✅ **One-tap test** | **Test all & export JSON** runs all 275 checks, shows all 66 patterns and saves the JSON to **Downloads/Emulator**, with a **Share JSON** option. See [one-tap testing](docs/one-tap-testing.md). |
| 🩺 **Diagnostics** | **Settings → Diagnostics → Run all checks**, then **Export report**. Reports state whether the GPU is a software renderer or a physical device. No network or storage permissions are needed. See [Android boundary](docs/android-engine.md). |
| 🔄 **Updates** | **Updates** in the library, or **Settings → App updates**. The [in-app updater](docs/app-updates.md) checks private GitHub releases, verifies downloads and opens Android's installer. |
| 📤 **Report upload** | Opt-in automatic JSON upload to private GitHub Issues. See [GitHub reports](docs/github-reports.md). |

### 📥 Install

The development APK is attached to the private [v0.27.5-dev release](https://github.com/sahuishan01/emulator/releases/tag/v0.27.5-dev):

- [Download APK](https://github.com/sahuishan01/emulator/releases/download/v0.27.5-dev/emulator.apk)
- [Download ZIP fallback](https://github.com/sahuishan01/emulator/releases/download/v0.27.5-dev/emulator.zip) (the same APK plus checksum, verification report and install notes)

Open the links in a browser signed into the GitHub account with repository access. A 404 usually means the browser isn't signed in. Downloads redirect to temporary signed URLs, so if a saved download fails, start again from the permanent link rather than retrying the old one. The existing application ID and signing identity are retained so updates install over the old version.

### 🔨 Build from source

Follow [native/gpu-lab/README.md](native/gpu-lab/README.md) for the pinned Android toolchain, then:

```sh
rustup toolchain install 1.85.1 --profile minimal --target aarch64-linux-android --target x86_64-linux-android
cd android
./gradlew :gpu-lab:assembleDebug :gpu-lab:lintDebug --no-daemon
```

The Gradle task cross-compiles the Rust engine. The APK lands at `android/gpu-lab/build/outputs/apk/debug/gpu-lab-debug.apk` and includes `arm64-v8a` and `x86_64` libraries with 16 KiB ELF and ZIP alignment.

---

## 🖥️ Run homebrew on the desktop

Rust 1.85 or newer is enough. The workspace has no external crate dependencies and builds offline.

```sh
cargo run --offline -p emulator-cli -- run-nro examples/homebrew/hello.nro
```

```text
Hello from original Switch homebrew!
Guest process exited after 5 instructions.
```

The other fixtures in `examples/homebrew` run the same way:

| Program | Exercises |
|---|---|
| `ipc-counter`, `ipc-clone`, `events`, `threads`, `cancellation` | IPC, cloned sessions, events, scheduling, cancellation |
| `gpu-dma`, `gpu-buffers` | Guest-to-DMA bridge through `emu:gpu`, and HIPC A/B buffers |
| `nv-initialize`, `nvmap`, `nvmap-alloc` | Standard nvdrv Initialize and transfer memory, NVMap metadata ioctls, retained backing |
| `nv-gpu-map`, `nv-channel-batch` | GPU mapping cleanup, channel, job, fence and rejection lifetime |
| `nv-color-clear`, `nv-draw` | Color clears with rollback; header-backed shader draws |
| `nv-texture`, `nv-indexed`, `nv-storage` | Texture, indexed geometry and storage-format paths |
| `catch` | The interactive Catch demo |

Details of the supported format and ABI are in [nro-loader.md](docs/nro-loader.md). Unsupported operations produce explicit errors.

There are also two raw A64 harnesses (microprogram tests, not a Switch process layout):

```sh
cargo run --offline -p emulator-cli -- demo                       # sums five sevens, calls a subroutine, SVC result 42 in 24 steps
cargo run --offline -p emulator-cli -- run-raw examples/a64/demo.bin --max-steps 100
```

---

## 🗂️ Repository layout

| Path | Responsibility |
| --- | --- |
| `crates/memory` | Shared backing, aliases and pinned views, resident budgets, transactional mappings, cross-region R/W/X checks |
| `crates/a64` | Registers, decoding and execution, flags, explicit faults, SVC events |
| `crates/loader` | Bounded static NRO validation, segments, permissions, BSS |
| `crates/crypto` | AES-128, CTR/XTS and key-file parsing |
| `crates/opus` | Original Opus (RFC 6716) decoder covering SILK, CELT and hybrid, written for the `hwopus` service |
| `crates/ipc` | Bounded HIPC/CMIF v0, A/B descriptors, copy IDs, reply encoding |
| `crates/kernel` | SVCs, transfer memory, IPC, cloned sessions, threads and waits |
| `crates/services` | SM, `emu:test`, `emu:gpu`, nvdrv, NVMap, GPU mapping, channels, DMA and clear submission |
| `crates/session` | Process entry state, guarded stack, TLS, resumable execution budgets |
| `crates/texture` | Original bounded BC1 reference decoder |
| `crates/gpu` | GPU virtual mappings, pinned resources, GPFIFO and Maxwell framing, DMA, clear and draw reference execution |
| `crates/shader` | Bounded SM53/SPH decoder, typed SSA reference, SPIR-V emitter |
| `crates/cli` | NRO and raw program runner, demo |
| `crates/android-ffi` | Bounded diagnostics, live Catch, imported program execution |
| `examples/a64`, `examples/homebrew` | Our assembly sources and LLVM-assembled test binaries |
| `native/gpu-lab` | Original C++ Vulkan workloads, desktop CLI and Android JNI boundary |
| `android/gpu-lab` | The Android app: library, importer, player, settings, diagnostics |
| `tools/` | Fixture generators, a test-only document provider, optional Android capability capture |
| `docs/` | Design, per-feature notes and `validation/` reports |

---

## 🧪 Validation

```sh
cargo test --offline --workspace
cargo fmt --all -- --check
cargo clippy --offline --workspace --all-targets -- -D warnings
```

The suite has 250 Rust tests and 31 independently assembled fixtures (12 raw A64 programs and nineteen NROs). Fixtures are assembled from our own `.S` sources with LLVM's AArch64 tools, independent of the interpreter's decoder. To regenerate or verify them, install LLVM 19 (`llvm-mc`, `ld.lld`, `llvm-objcopy`):

```sh
python3 tools/assemble_a64_fixtures.py [--check]
python3 tools/generate_draw_fixtures.py --check
python3 tools/generate_shader_fixtures.py --check --validate-spirv
python3 tools/generate_texture_fixtures.py --check --validate-spirv
python3 tools/generate_bc1_fixture.py --check
```

### 📈 Device evidence

Each milestone has an Android emulator report and, where available, a report from the physical G720 phone. All reports are in [docs/validation/](docs/validation). Recent highlights:

| Milestone | What it added | Physical G720 | Android AVD |
|---|---|---|---|
| 0.15 | Channel, DMA and fence integration | [40/40](docs/validation/g720-nv-channel-batch.md) | [report](docs/validation/android-nv-channel-batch.md) |
| 0.16 | Guest color clear and Vulkan replay | [report](docs/validation/g720-color-clear-batch.md) | [60 checks](docs/validation/android-color-clear-batch.md) |
| 0.17 | Shader translation | [all 78 prior](docs/validation/g720-shader-translation-batch.md) | [report](docs/validation/android-shader-translation-batch.md) |
| 0.18 | Guest draws | [102](docs/validation/g720-guest-draw-batch.md) | [report](docs/validation/android-guest-draw-batch.md) |
| 0.19 | Live Catch homebrew | [103 checks, 578 frames](docs/validation/g720-live-homebrew.md) | [report](docs/validation/android-live-homebrew.md) |
| 0.21 | Textures | [121](docs/validation/g720-texture-batch.md) | [report](docs/validation/android-texture-batch.md) |
| 0.22 | Indexed geometry, one-tap test | [134, six patterns](docs/validation/g720-one-tap.md) | [report](docs/validation/android-indexed-batch.md) |
| 0.23 | Texture storage, BC1/BC3 fallback | [151, 12 patterns](docs/validation/g720-texture-storage.md) | [report](docs/validation/android-texture-storage.md) |
| 0.24 | Depth | [168, 21 patterns](docs/validation/g720-depth.md) | [report](docs/validation/android-depth.md) |
| 0.25 | Sloped depth | [172, 23 patterns](docs/validation/g720-sloped-depth.md) | [report](docs/validation/android-sloped-depth.md) |
| 0.26 | Depth clear | [208, 39 patterns](docs/validation/g720-depth-clear.md) | [report](docs/validation/android-depth-clear.md) |
| 0.27 | Projection | [239/240, 54/55 patterns](docs/validation/g720-projection.md) | [report](docs/validation/android-projection.md) |

The 0.27 inset-texture failure is tracked in the [inset evidence](docs/inset-evidence.md) and [investigation validation](docs/validation/android-inset-evidence.md). These results cover our own workloads only. Sustained performance, broader shaders and commercial games remain untested.
