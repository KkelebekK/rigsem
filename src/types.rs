//! Shared data types. Every module depends on these; change them only in the parent integration.

use serde::{Deserialize, Serialize};

/// Identity of a process that survives PID reuse: PID plus its creation time
/// (Windows FILETIME, 100 ns ticks since 1601; macOS microseconds since the Unix epoch).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ProcId {
    pub pid: u32,
    pub start_time: u64,
}

/// How a job uses the GPU's compute.
/// `Heavy` jobs take one of the limited heavy-GPU slots; `Light` and `None` do not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum GpuClass {
    #[default]
    None,
    Light,
    Heavy,
}

/// Amounts one job reserves. Memory in MiB, CPU in logical threads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Resources {
    pub ram_mb: u64,
    pub vram_mb: u64,
    pub cpu_threads: u32,
    pub gpu: GpuClass,
}

/// Where the numbers of a plan came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlanSource {
    /// Measured peaks of earlier runs of the same kind.
    History,
    /// The caller's estimate (no history yet).
    Declared,
    /// Neither history nor an estimate: safe defaults from the config.
    Default,
    /// The caller forced its own numbers with `--override`.
    Override,
}

/// What `rigsem run` will reserve for a job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Plan {
    pub kind: String,
    pub resources: Resources,
    pub source: PlanSource,
    /// Number of earlier runs of this kind that the plan used (0 when not from history).
    pub runs_used: u32,
}

/// What the caller declared on the command line. `None` = not given.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Declared {
    pub ram_mb: Option<u64>,
    pub vram_mb: Option<u64>,
    pub cpu_threads: Option<u32>,
    pub gpu: Option<GpuClass>,
    pub override_history: bool,
}

/// The selected GPU adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub name: String,
    /// Adapter LUID in the form Windows performance counters use, e.g. "luid_0x00000000_0x0000a543".
    pub adapter_id: String,
    pub dedicated_total_mb: u64,
    /// Integrated GPUs (iGPU/APU) have little or no dedicated memory and use system RAM.
    pub integrated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuSnapshot {
    pub info: GpuInfo,
    /// Dedicated memory in use on the adapter by all processes.
    pub dedicated_used_mb: u64,
}

/// Machine-wide state at one moment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemSnapshot {
    pub ram_total_mb: u64,
    /// Windows "available" memory (free + standby).
    pub ram_available_mb: u64,
    pub logical_cpus: u32,
    pub gpu: Option<GpuSnapshot>,
    /// Power state; read on macOS and Linux and only while a `[power]` rule is on, else all unknown.
    #[serde(default)]
    pub power: PowerState,
}

/// What the machine reports about heat and power. Every field is None when it is unknown, not
/// read, or not supported on this system; an unknown value never holds a job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerState {
    /// macOS thermal pressure: 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping. Always
    /// None on Linux, which has no system-wide level.
    pub thermal_level: Option<u8>,
    /// True when the machine runs on its battery, false on AC power.
    pub on_battery: Option<bool>,
    /// Charge of the internal battery (on Linux all system batteries together), 0-100.
    pub battery_percent: Option<u8>,
    /// macOS Low Power Mode; on Linux the `power-saver` profile (or the `low-power` platform profile).
    pub low_power_mode: Option<bool>,
}

impl PowerState {
    /// Name of a thermal pressure level, as macOS names it.
    pub fn thermal_name(level: u8) -> &'static str {
        match level {
            0 => "nominal",
            1 => "moderate",
            2 => "heavy",
            3 => "trapping",
            _ => "sleeping",
        }
    }
}

/// One measurement of a running job's whole process tree.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JobSample {
    /// Live member processes of the job.
    pub procs: Vec<ProcId>,
    /// Total CPU time (user + kernel) of every process that ever ran in the job, in ms.
    pub cpu_time_ms: u64,
    /// Sum of working sets of the live members, MiB.
    pub working_set_mb: u64,
    /// Peak committed memory of the whole job so far (job accounting), MiB.
    pub peak_commit_mb: u64,
    /// Sum of dedicated GPU memory of the live members, MiB. 0 when GPU sampling was skipped.
    pub vram_dedicated_mb: u64,
    /// Sum of shared GPU memory (spill into system RAM) of the live members, MiB.
    pub vram_shared_mb: u64,
    /// Highest per-engine GPU utilisation summed over the members, 0-100. NaN: the platform cannot
    /// measure the job's own GPU load (the runner then leaves the GPU class unmeasured).
    pub gpu_util_percent: f32,
}

fn measured_by_default() -> bool {
    true
}

/// Current usage of a running lease, written to the ledger by its wrapper.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveUsage {
    pub ram_mb: u64,
    pub vram_mb: u64,
    pub cpu_cores: f32,
    pub gpu_util_percent: f32,
}

/// One finished run, stored as history for its kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub kind: String,
    pub finished_at_ms: i64,
    pub wall_ms: u64,
    pub waited_ms: u64,
    pub exit_code: Option<i32>,
    pub planned: Resources,
    pub plan_source: PlanSource,
    /// Peak of the summed working sets (the RAM number plans use), MiB.
    pub peak_ram_mb: u64,
    pub peak_commit_mb: u64,
    /// CPU time / wall time.
    pub avg_cores: f32,
    /// Highest cores-in-use over one sampling window.
    pub peak_cores: f32,
    pub peak_vram_mb: u64,
    pub peak_vram_shared_mb: u64,
    /// Time-weighted mean GPU utilisation over the samples, 0-100.
    pub avg_gpu_util: f32,
    /// avg_gpu_util >= config gpu.heavy_threshold_percent.
    pub gpu_heavy: bool,
    /// At least one GPU sample measured the job's own GPU load. When false, `avg_gpu_util` and
    /// `gpu_heavy` mean nothing and planning uses `planned.gpu` instead. Records written before
    /// this field existed read as measured.
    #[serde(default = "measured_by_default")]
    pub gpu_measured: bool,
    /// The run used more than it reserved (beyond the warn tolerance) on any resource.
    pub overuse: bool,
}
