//! Configuration (TOML) and file locations.
//!
//! Locations, in order of precedence:
//! - `RIGSEM_HOME`: both `config.toml` and `rigsem.db` live in this directory.
//! - Windows: `%APPDATA%\rigsem\config.toml` and `%LOCALAPPDATA%\rigsem\rigsem.db`.
//! - Elsewhere, macOS included: `$XDG_CONFIG_HOME/rigsem/config.toml` (or `~/.config`) and
//!   `$XDG_DATA_HOME/rigsem/rigsem.db` (or `~/.local/share`).
//!
//! A missing config file means all defaults. Unknown keys are rejected so typos surface.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub ram: RamConfig,
    pub vram: VramConfig,
    pub cpu: CpuConfig,
    pub gpu: GpuConfig,
    pub power: PowerConfig,
    pub defaults: DefaultsConfig,
    pub history: HistoryConfig,
    pub queue: QueueConfig,
    pub sampling: SamplingConfig,
    pub hook: HookConfig,
    pub output: OutputConfig,
    pub linux: LinuxConfig,
    pub windows: WindowsConfig,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RamConfig {
    /// Share of total RAM that new jobs may never take (the user's breathing room).
    pub margin_percent: f64,
    /// Pretend the machine has this much RAM (testing, or to cap rigsem below the real amount).
    pub total_override_mb: Option<u64>,
}

impl Default for RamConfig {
    fn default() -> Self {
        Self { margin_percent: 5.0, total_override_mb: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VramConfig {
    /// Share of dedicated VRAM that new jobs may never take (desktop, browser, games).
    pub margin_percent: f64,
    pub total_override_mb: Option<u64>,
    /// Pick the adapter whose name contains this text (case-insensitive). Default: the
    /// discrete adapter with the most dedicated memory.
    pub adapter: Option<String>,
}

impl Default for VramConfig {
    fn default() -> Self {
        Self { margin_percent: 5.0, total_override_mb: None, adapter: None }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CpuConfig {
    /// Jobs may reserve up to logical_cpus * oversubscribe threads in total.
    pub oversubscribe: f64,
    /// Keep this many logical threads (the highest-numbered ones) out of every job's affinity.
    /// 0 = jobs may use every thread; they already run at Below Normal priority.
    pub reserve_threads: u32,
}

impl Default for CpuConfig {
    fn default() -> Self {
        Self { oversubscribe: 1.0, reserve_threads: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GpuConfig {
    /// How many heavy-GPU jobs may run at the same time.
    pub heavy_slots: u32,
    /// A kind whose measured mean GPU utilisation reaches this is heavy.
    pub heavy_threshold_percent: f32,
    /// Hold heavy-GPU jobs in the queue while a game runs.
    pub defer_for_games: bool,
    /// Process names (e.g. "GTA5.exe") that count as a running game.
    pub game_processes: Vec<String>,
    /// Also treat any process outside rigsem whose 3D-engine use reaches this as a game.
    /// 0 disables the automatic detection.
    pub game_gpu_threshold_percent: f32,
}

impl Default for GpuConfig {
    fn default() -> Self {
        Self {
            heavy_slots: 1,
            heavy_threshold_percent: 60.0,
            defer_for_games: false,
            game_processes: Vec::new(),
            game_gpu_threshold_percent: 40.0,
        }
    }
}

/// Thermal pressure at which new jobs wait (`power.defer_on_thermal`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThermalDefer {
    #[default]
    Off,
    Moderate,
    Heavy,
    Trapping,
}

impl ThermalDefer {
    /// The lowest macOS thermal pressure level (0-4) that holds new jobs; None when off.
    pub fn threshold_level(self) -> Option<u8> {
        match self {
            ThermalDefer::Off => None,
            ThermalDefer::Moderate => Some(1),
            ThermalDefer::Heavy => Some(2),
            ThermalDefer::Trapping => Some(3),
        }
    }
}

/// Opt-in rules that hold new jobs in the queue while the machine is not in shape for heavy
/// work. macOS and Linux read them (Linux has no thermal level, so `defer_on_thermal` is ignored
/// there); Windows ignores them. Running jobs are never touched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PowerConfig {
    /// New jobs wait while the thermal pressure is at this level or higher.
    pub defer_on_thermal: ThermalDefer,
    /// New jobs wait while the machine runs on battery below this charge. 0 turns the rule off.
    pub min_battery_percent: u8,
    /// New jobs wait while Low Power Mode is on (on Linux: the power-saver profile).
    pub defer_in_low_power_mode: bool,
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self { defer_on_thermal: ThermalDefer::Off, min_battery_percent: 0, defer_in_low_power_mode: false }
    }
}

impl PowerConfig {
    /// Is any rule on? When not, the power state is never read.
    pub fn active(&self) -> bool {
        self.defer_on_thermal != ThermalDefer::Off || self.min_battery_percent > 0 || self.defer_in_low_power_mode
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DefaultsConfig {
    /// Reservation for a job with no history and no estimate.
    pub ram_mb: u64,
    pub cpu_threads: u32,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self { ram_mb: 1024, cpu_threads: 1 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HistoryConfig {
    /// How many recent runs of a kind the planner looks at.
    pub window: u32,
    /// Plans reserve the 90th-percentile peak times this factor.
    pub headroom: f64,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self { window: 10, headroom: 1.2 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct QueueConfig {
    /// How often a waiting job re-checks the queue.
    pub poll_ms: u64,
    /// After the oldest waiting job has waited this long, younger jobs may no longer jump it.
    pub starvation_s: u64,
    /// While waiting, print a progress line this often (0 = only the first line).
    pub notify_every_s: u64,
    /// When no rigsem job runs and the oldest waiting job has waited this long, start it even
    /// though the machine reports less free RAM/VRAM than it reserved (memory held by programs
    /// outside rigsem). The CPU, heavy-GPU-slot and game rules still apply. 0 disables.
    pub idle_admit_s: u64,
}

impl Default for QueueConfig {
    fn default() -> Self {
        Self { poll_ms: 1000, starvation_s: 300, notify_every_s: 60, idle_admit_s: 600 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SamplingConfig {
    pub interval_ms: u64,
    /// GPU counters cost more; sample them less often.
    pub gpu_interval_ms: u64,
    /// Usage above the reservation by more than this share triggers a warning.
    pub warn_tolerance_percent: f64,
    /// Shared (spilled) GPU memory above this many MiB triggers a warning.
    pub spill_warn_mb: u64,
}

impl Default for SamplingConfig {
    fn default() -> Self {
        Self { interval_ms: 1000, gpu_interval_ms: 2000, warn_tolerance_percent: 10.0, spill_warn_mb: 256 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HookConfig {
    /// Regexes; a shell command that contains a match (as a whole command, see hook.rs) is
    /// wrapped in `rigsem run`. Replacing this list replaces the defaults.
    pub patterns: Vec<String>,
    /// Added to `patterns` without replacing the defaults.
    pub extra_patterns: Vec<String>,
    /// Commands matching any of these are never wrapped.
    pub ignore_patterns: Vec<String>,
    pub wrap_bash: bool,
    pub wrap_powershell: bool,
    /// Add a one-line state summary at session and subagent start.
    pub session_context: bool,
}

impl Default for HookConfig {
    fn default() -> Self {
        Self {
            patterns: default_hook_patterns(),
            extra_patterns: Vec::new(),
            ignore_patterns: Vec::new(),
            wrap_bash: true,
            wrap_powershell: true,
            session_context: true,
        }
    }
}

/// Commands that are usually heavy. Each regex is matched against one simple command
/// (the text between `&&`, `||`, `;`, `|` and newlines), anchored at its start after
/// optional `VAR=value` assignments.
pub fn default_hook_patterns() -> Vec<String> {
    [
        r"cargo\s+(build|test|bench|run|clippy|check|nextest|install)\b",
        r"(msbuild|MSBuild)(\.exe)?\b",
        r"dotnet\s+(build|test|publish|run|pack)\b",
        r"cmake\s+--build\b",
        r"(ninja|make|mingw32-make)(\.exe)?(\s|$)",
        r"(npm|pnpm|yarn|bun)\s+(run\s+)?(build|test|bench)\b",
        r"npx\s+(tsc|vite\s+build|webpack|next\s+build|jest|vitest)\b",
        r"(tsc|vite\s+build|webpack)(\s|$)",
        r"(gradle|gradlew|mvn)(\.bat|\.cmd)?\s",
        r"go\s+(build|test)\b",
        r"(python|python3|py|uv\s+run|pytest)(\.exe)?\s.*\b(train|finetune|generate|render|transcribe|whisper|diffus|infer|bench)",
        r"pytest(\.exe)?(\s|$)",
        r"ollama(\.exe)?\s+(run|create|pull)\b",
        r"(llama-cli|llama-server|llama-bench|whisper-cli|whisper)(\.exe)?\s",
        r"ffmpeg(\.exe)?\s",
        r"(godot|Godot)[\w.\-]*\s.*--(export|headless)",
        r"(Unity|Unity\.exe)\s.*-batchmode",
        r"UnrealEditor-Cmd(\.exe)?\s",
        r"blender(\.exe)?\s.*(-b|--background)\b",
        r"docker\s+(build|compose\s+build)\b",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputConfig {
    /// Print a one-line summary on stderr when a job ends.
    pub summary: bool,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self { summary: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LinuxConfig {
    /// Start each job in its own transient systemd user scope in `background.slice`, with a low
    /// `CPUWeight` (and `IOWeight`), so it yields to the whole desktop and not only to the
    /// processes in the agent's own CPU group. Falls back to plain nice where no systemd user
    /// manager is reachable. Ignored on Windows and macOS.
    pub systemd_scope: bool,
    /// `CPUWeight` of the scope, 1 to 10000 (systemd's default is 100).
    pub cpu_weight: u32,
    /// `IOWeight` of the scope, 1 to 10000; 0 leaves it unset.
    pub io_weight: u32,
}

impl Default for LinuxConfig {
    fn default() -> Self {
        Self { systemd_scope: false, cpu_weight: 10, io_weight: 10 }
    }
}

impl LinuxConfig {
    /// The scope weights when the scope is on, clamped to systemd's range.
    pub fn scope_weights(&self) -> Option<crate::platform::ScopeWeights> {
        // io_weight 0 stays 0 (unset); any other value is at least 1 already.
        let io = self.io_weight.min(10_000);
        self.systemd_scope.then(|| crate::platform::ScopeWeights { cpu: self.cpu_weight.clamp(1, 10_000), io })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct WindowsConfig {
    /// Let programs in a job start children outside its job object with
    /// `CREATE_BREAKAWAY_FROM_JOB`. Off: such a program fails with "access denied", but every
    /// descendant stays in the job and is measured. On: Git Bash (MSYS) starts every program it
    /// runs outside the job, so those jobs measure almost nothing. `rigsem run --allow-breakaway`
    /// turns it on for one job. Ignored on macOS and Linux.
    pub allow_breakaway: bool,
}

/// Resolved file locations.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub config_file: PathBuf,
    pub db_file: PathBuf,
}

impl Paths {
    pub fn resolve() -> Result<Paths> {
        if let Some(home) = std::env::var_os("RIGSEM_HOME").filter(|v| !v.is_empty()) {
            let home = PathBuf::from(home);
            return Ok(Paths { config_file: home.join("config.toml"), db_file: home.join("rigsem.db") });
        }
        if cfg!(windows) {
            let roaming = std::env::var_os("APPDATA").context("APPDATA is not set")?;
            let local = std::env::var_os("LOCALAPPDATA").context("LOCALAPPDATA is not set")?;
            Ok(Paths {
                config_file: PathBuf::from(roaming).join("rigsem").join("config.toml"),
                db_file: PathBuf::from(local).join("rigsem").join("rigsem.db"),
            })
        } else {
            let home = std::env::var_os("HOME").map(PathBuf::from).context("HOME is not set")?;
            let cfg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".config"));
            let data =
                std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".local").join("share"));
            Ok(Paths { config_file: cfg.join("rigsem").join("config.toml"), db_file: data.join("rigsem").join("rigsem.db") })
        }
    }
}

impl Config {
    /// Load the config file, or defaults when it does not exist.
    pub fn load(path: &Path) -> Result<Config> {
        match std::fs::read_to_string(path) {
            Ok(text) => Self::parse(&text).with_context(|| format!("invalid config {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read config {}", path.display())),
        }
    }

    pub fn parse(text: &str) -> Result<Config> {
        Ok(toml::from_str(text)?)
    }

    /// The default config as commented TOML, for `rigsem config init`.
    pub fn default_toml() -> String {
        let body = toml::to_string_pretty(&Config::default()).unwrap_or_default();
        format!(
            "# rigsem configuration. Delete a key to get its default back.\n\
             # Reference: https://github.com/AAyberkU/rigsem/blob/main/docs/CONFIG.md\n\n{body}"
        )
    }

    /// All hook patterns in effect (patterns + extra_patterns).
    pub fn hook_patterns(&self) -> Vec<String> {
        self.hook.patterns.iter().chain(self.hook.extra_patterns.iter()).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_file_is_defaults() {
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn partial_override_keeps_other_defaults() {
        let c = Config::parse("[ram]\nmargin_percent = 7.5\n").unwrap();
        assert_eq!(c.ram.margin_percent, 7.5);
        assert_eq!(c.vram, VramConfig::default());
    }

    #[test]
    fn unknown_key_is_an_error() {
        assert!(Config::parse("[ram]\nmargn_percent = 1\n").is_err());
    }

    #[test]
    fn default_toml_round_trips() {
        assert_eq!(Config::parse(&Config::default_toml()).unwrap(), Config::default());
    }

    #[test]
    fn idle_admit_default_and_override() {
        assert_eq!(Config::default().queue.idle_admit_s, 600);
        assert!(Config::default_toml().contains("idle_admit_s = 600"));
        assert_eq!(Config::parse("[queue]\nidle_admit_s = 0\n").unwrap().queue.idle_admit_s, 0);
    }

    #[test]
    fn systemd_scope_is_off_by_default() {
        let c = Config::default();
        assert!(!c.linux.systemd_scope);
        assert_eq!(c.linux.scope_weights(), None);
        let text = Config::default_toml();
        assert!(text.contains("[linux]\nsystemd_scope = false\ncpu_weight = 10\nio_weight = 10\n"), "{text}");
        let on = Config::parse("[linux]\nsystemd_scope = true\n").unwrap();
        assert_eq!(on.linux.scope_weights(), Some(crate::platform::ScopeWeights { cpu: 10, io: 10 }));
        let edge = Config::parse("[linux]\nsystemd_scope = true\ncpu_weight = 0\nio_weight = 0\n").unwrap();
        assert_eq!(edge.linux.scope_weights(), Some(crate::platform::ScopeWeights { cpu: 1, io: 0 }));
        let big = Config::parse("[linux]\nsystemd_scope = true\ncpu_weight = 99999\nio_weight = 99999\n").unwrap();
        assert_eq!(big.linux.scope_weights(), Some(crate::platform::ScopeWeights { cpu: 10_000, io: 10_000 }));
        assert!(Config::parse("[linux]\ncpu_quota = 10\n").is_err());
    }

    #[test]
    fn breakaway_is_off_by_default() {
        let c = Config::default();
        assert!(!c.windows.allow_breakaway);
        let text = Config::default_toml();
        assert!(text.contains("[windows]\nallow_breakaway = false\n"), "{text}");
        assert!(Config::parse("[windows]\nallow_breakaway = true\n").unwrap().windows.allow_breakaway);
        assert!(Config::parse("[windows]\nbreakaway = true\n").is_err());
    }

    #[test]
    fn power_rules_are_off_by_default() {
        let c = Config::default();
        assert_eq!(c.power, PowerConfig::default());
        assert!(!c.power.active());
        let text = Config::default_toml();
        assert!(
            text.contains("[power]\ndefer_on_thermal = \"off\"\nmin_battery_percent = 0\ndefer_in_low_power_mode = false\n"),
            "{text}"
        );
    }

    #[test]
    fn power_rules_parse() {
        let c = Config::parse(
            "[power]\ndefer_on_thermal = \"heavy\"\nmin_battery_percent = 20\ndefer_in_low_power_mode = true\n",
        )
        .unwrap();
        assert!(c.power.active());
        assert_eq!(c.power.defer_on_thermal.threshold_level(), Some(2));
        assert_eq!(c.power.min_battery_percent, 20);
        assert!(c.power.defer_in_low_power_mode);
        assert_eq!(
            Config::parse("[power]\ndefer_on_thermal = \"moderate\"\n").unwrap().power.defer_on_thermal.threshold_level(),
            Some(1)
        );
        assert_eq!(
            Config::parse("[power]\ndefer_on_thermal = \"trapping\"\n").unwrap().power.defer_on_thermal.threshold_level(),
            Some(3)
        );
        assert!(Config::parse("[power]\nmin_battery_percent = 20\n").unwrap().power.active());
        assert!(Config::parse("[power]\ndefer_on_thermal = \"serious\"\n").is_err());
        assert!(Config::parse("[power]\nmin_battery_percent = 300\n").is_err());
        assert!(Config::parse("[power]\ndefer_on_heat = true\n").is_err());
    }

    #[test]
    fn default_patterns_compile() {
        for p in default_hook_patterns() {
            regex::Regex::new(&p).unwrap();
        }
    }
}
