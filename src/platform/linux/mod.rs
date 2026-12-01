//! Linux implementation. See docs/DESIGN.md "Platform layer (Linux)".
//!
//! Layout:
//! - `process`: /proc readers (identity, CPU time, memory, process list), Ctrl+C, resolve.
//! - `nvml`: NVIDIA's management library, loaded at run time with dlopen (no build dependency).
//! - `gpu`: GPU adapters (NVML for NVIDIA, DRM sysfs for AMD and Intel), memory in use, and the
//!   GPU memory and busy time of a set of processes (NVML, DRM fdinfo).
//! - `probe`: machine snapshot (RAM, the cgroup memory limit, CPUs, the GPU) and game detection.
//! - `power`: battery, power source and power profile for the `[power]` rules (sysfs, the
//!   power-profiles-daemon over `busctl`); no thermal level (Linux has no system-wide one).
//! - `job`: spawning a child with soft background priorities and sampling its process tree.
//! - `scope`: the optional systemd user scope a job starts in (`linux.systemd_scope`).
//! - `doctor`: `rigsem doctor` checks.
//!
//! Everything here only reads, except the optional scope: with `linux.systemd_scope` the user's
//! systemd creates a cgroup with low weights for the job. Nothing kills, stops or caps a process.

mod doctor;
mod gpu;
mod job;
mod nvml;
mod power;
mod probe;
mod process;
mod scope;

pub use doctor::doctor;
pub use gpu::list_gpus;
pub use job::Job;
pub use probe::Probe;
pub use process::{current_process, ignore_ctrl_c, is_alive, resolve_program};

/// Bytes in one MiB, the memory unit rigsem uses internally.
const MIB: u64 = 1024 * 1024;

/// Whole MiB in `bytes` (rounded down).
fn mib(bytes: u64) -> u64 {
    bytes / MIB
}

/// A small text file from /proc or /sys, or None when it cannot be read.
fn read(path: impl AsRef<std::path::Path>) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

/// Logical CPUs rigsem may use (its affinity mask and cgroup CPU quota), never 0.
fn logical_cpus() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| u32::try_from(n.get()).unwrap_or(u32::MAX))
}
