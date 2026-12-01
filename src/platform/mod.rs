//! Operating-system layer. The rest of rigsem talks to the machine only through this module.
//!
//! Windows is implemented in `windows/`, macOS in `macos/`, Linux in `linux/`. Other systems get
//! `unsupported.rs`, which compiles everywhere, returns a clear "not supported yet" error for
//! measuring the machine and still runs jobs as plain child processes (fail open), so a new port
//! only has to add one sibling module with the same public items.

use crate::types::{GpuInfo, JobSample, ProcId, SystemSnapshot};
use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use self::macos::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use self::linux::*;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod unsupported;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub use self::unsupported::*;

/// Stand-in where rigsem cannot keep the machine awake (`keep_awake` is macOS and Linux only).
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
#[derive(Debug)]
pub struct KeepAwake;

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl KeepAwake {
    pub fn acquire(_reason: &str) -> anyhow::Result<KeepAwake> {
        anyhow::bail!("keeping the machine awake is only supported on macOS and Linux")
    }
}

/// Nothing to release. A guard on every OS, so `runner` drops it at the same point everywhere.
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
impl Drop for KeepAwake {
    fn drop(&mut self) {}
}

/// How a job is started. Every field is soft: nothing here can kill or stop a job.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchOptions {
    /// Below Normal CPU priority for the whole process tree (job-object priority limit; nice +10 on macOS and Linux).
    pub below_normal: bool,
    /// Low memory (page) priority, so Windows trims the job's pages before the user's apps. Ignored on macOS
    /// and Linux (no per-process equivalent that is not about killing).
    pub low_memory_priority: bool,
    /// Very low I/O priority.
    pub low_io_priority: bool,
    /// Keep this many highest-numbered logical threads out of the job's affinity (0 = none). Ignored on macOS.
    /// On Linux the child's `sched_setaffinity` mask, which the job's own programs may widen again.
    pub reserve_threads: u32,
    /// Linux only: start the job in its own transient systemd user scope with these weights
    /// (`linux.systemd_scope`). Weights only, never a quota or limit; where no user manager is
    /// reachable the job starts as without it. Ignored elsewhere.
    pub systemd_scope: Option<ScopeWeights>,
    /// Windows only: the job object allows breakaway (`JOB_OBJECT_LIMIT_BREAKAWAY_OK`), so a
    /// program that asks for `CREATE_BREAKAWAY_FROM_JOB` can start its children outside the job
    /// (`windows.allow_breakaway`, `rigsem run --allow-breakaway`). Off by default: Git Bash then
    /// starts every program outside the job and the job measures almost nothing. Ignored elsewhere.
    pub allow_breakaway: bool,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            below_normal: true,
            low_memory_priority: true,
            low_io_priority: true,
            reserve_threads: 0,
            systemd_scope: None,
            allow_breakaway: false,
        }
    }
}

/// Weights of a job's systemd scope (`CPUWeight`, `IOWeight`; systemd's default is 100).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeWeights {
    /// 1 to 10000.
    pub cpu: u32,
    /// 1 to 10000, or 0 to leave `IOWeight` unset.
    pub io: u32,
}

/// One line of `rigsem doctor`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

// Each platform module must provide exactly these items (checked by the compiler through use):
//
// pub struct Probe;                         // holds open counters between calls; cheap to reuse
// impl Probe {
//     pub fn new(cfg: &crate::config::Config) -> anyhow::Result<Probe>;
//     pub fn snapshot(&mut self) -> anyhow::Result<SystemSnapshot>;
//     /// Name of a running game, or None. `exclude` = PIDs of rigsem jobs (never a game).
//     pub fn detect_game(&mut self, exclude: &[u32]) -> anyhow::Result<Option<String>>;
// }
// pub struct Job;
// impl Job {
//     /// Start `program args` with inherited stdio, cwd and environment, inside a new job
//     /// object, applying `opts` to the whole tree. Never sets kill-on-close.
//     pub fn spawn(program: &std::path::Path, args: &[OsString], opts: &LaunchOptions) -> anyhow::Result<Job>;
//     pub fn root(&self) -> ProcId;
//     /// Wait up to `timeout` for the root process to exit; Some(exit code) when it has.
//     pub fn wait_timeout(&mut self, timeout: std::time::Duration) -> anyhow::Result<Option<i32>>;
//     /// Measure the tree. `with_gpu` = also read GPU counters (more expensive).
//     /// Also applies memory/IO priority to members that joined since the last call.
//     pub fn sample(&mut self, with_gpu: bool) -> anyhow::Result<JobSample>;
// }
// pub fn current_process() -> ProcId;
// pub fn is_alive(p: &ProcId) -> bool;
// /// Find an executable like a shell would: absolute/relative paths as given, otherwise each
// /// PATH entry in order, trying PATHEXT extensions when the name has none.
// pub fn resolve_program(name: &str) -> Option<PathBuf>;
// /// While waiting on a child, let Ctrl+C reach the child but not end rigsem.
// pub fn ignore_ctrl_c();
// pub fn list_gpus() -> anyhow::Result<Vec<GpuInfo>>;
// pub fn doctor() -> Vec<Check>;
// /// macOS: a power assertion that stops idle system sleep; Linux: a logind `sleep:idle` block
// /// inhibitor lock. Held until dropped, and never outlives rigsem (opt-in).
// pub struct KeepAwake;  impl KeepAwake { pub fn acquire(reason: &str) -> anyhow::Result<KeepAwake>; }

#[allow(dead_code)]
fn _signature_check() {
    // Compile-time check that the platform module exposes the expected API.
    fn _f(cfg: &crate::config::Config) -> anyhow::Result<()> {
        let mut probe = Probe::new(cfg)?;
        let _: SystemSnapshot = probe.snapshot()?;
        let _: Option<String> = probe.detect_game(&[])?;
        let args: Vec<OsString> = Vec::new();
        let mut job = Job::spawn(std::path::Path::new("x"), &args, &LaunchOptions::default())?;
        let _: ProcId = job.root();
        let _: Option<i32> = job.wait_timeout(std::time::Duration::from_millis(1))?;
        let _: JobSample = job.sample(true)?;
        let _: ProcId = current_process();
        let _: bool = is_alive(&current_process());
        let _: Option<PathBuf> = resolve_program("x");
        ignore_ctrl_c();
        let _: Vec<GpuInfo> = list_gpus()?;
        let _: Vec<Check> = doctor();
        let _: KeepAwake = KeepAwake::acquire("x")?;
        Ok(())
    }
}
