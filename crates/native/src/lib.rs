//! Guest code on the host's own CPU. See docs/native-execution.md. The
//! interpreter in `emulator-a64` stays the reference.
#![deny(unsafe_op_in_unsafe_fn)]
pub mod activity;
pub mod context;
#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
pub mod engine;
#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
pub mod follow;
pub mod guest;
pub mod patch;
#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod signal;
#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
mod sys;
#[cfg(all(
    target_arch = "aarch64",
    any(target_os = "linux", target_os = "android")
))]
pub mod window;
