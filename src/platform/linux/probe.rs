//! Machine snapshot (RAM, cgroup memory limit, CPUs, the GPU, the power state) and game detection.

use super::gpu::{self, Adapter, Tracker};
use super::process::{entries, kib_field};
use super::{logical_cpus, read};
use crate::config::Config;
use crate::types::{GpuSnapshot, SystemSnapshot};
use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

/// Holds the config values and the selected GPU; cheap to reuse.
pub struct Probe {
    ram_total_override_mb: Option<u64>,
    vram_total_override_mb: Option<u64>,
    gpu: Option<Adapter>,
    games: Vec<String>,
    /// The `[power]` rules; the power state is read only for the ones that are on.
    power: crate::config::PowerConfig,
    threshold_percent: f32,
    /// GPU busy time per process between game checks.
    game_tracker: Option<Tracker>,
}

/// Processes that hold the GPU for the desktop itself, never a game.
const NEVER_GAMES: &[&str] = &[
    "Xorg",
    "Xwayland",
    "kwin_wayland",
    "kwin_x11",
    "gnome-shell",
    "mutter",
    "sway",
    "Hyprland",
    "weston",
    "labwc",
    "wayfire",
    "niri",
    "cosmic-comp",
    "plasmashell",
];

impl Probe {
    pub fn new(cfg: &Config) -> Result<Probe> {
        let gpu = gpu::select(gpu::adapters(), cfg.vram.adapter.as_deref());
        gpu::remember_selected(gpu.as_ref());
        Ok(Probe {
            ram_total_override_mb: cfg.ram.total_override_mb,
            vram_total_override_mb: cfg.vram.total_override_mb,
            game_tracker: gpu.clone().map(Tracker::new),
            gpu,
            threshold_percent: cfg.gpu.game_gpu_threshold_percent,
            power: cfg.power.clone(),
            games: cfg.gpu.game_processes.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect(),
        })
    }

    pub fn snapshot(&mut self) -> Result<SystemSnapshot> {
        let (total, available) = physical_memory_mb()?;
        let (ram_total_mb, ram_available_mb) = match self.ram_total_override_mb {
            Some(cap) => (cap, available.min(cap)),
            None => (total, available),
        };
        if let Some(a) = self.gpu.as_mut() {
            gpu::fill_in(a);
        }
        // An NVIDIA GPU that slept when it was listed has no known memory size until it wakes;
        // until then it is left out, so VRAM requests count as RAM (unless `vram.total_override_mb`).
        let known =
            |a: &&Adapter| a.info.integrated || a.info.dedicated_total_mb > 0 || self.vram_total_override_mb.is_some();
        let gpu = self.gpu.as_ref().filter(known).map(|a| {
            let mut info = a.info.clone();
            if let Some(total) = self.vram_total_override_mb {
                info.dedicated_total_mb = total;
            }
            GpuSnapshot { info, dedicated_used_mb: gpu::used_mb(a) }
        });
        let power = super::power::read_state(self.power.min_battery_percent > 0, self.power.defer_in_low_power_mode);
        Ok(SystemSnapshot { ram_total_mb, ram_available_mb, logical_cpus: logical_cpus(), gpu, power })
    }

    /// Name of a running game, or None. `exclude` = PIDs of rigsem jobs (never a game). A process
    /// named in `gpu.game_processes` is a game; so is any other process (not rigsem's own, not the
    /// desktop) whose GPU busy share since the previous check reaches
    /// `gpu.game_gpu_threshold_percent` (0 turns this off). Busy shares come from NVML (NVIDIA) or
    /// DRM fdinfo (AMD, Intel); for DRM the first check only takes the baseline.
    pub fn detect_game(&mut self, exclude: &[u32]) -> Result<Option<String>> {
        let procs = if self.games.is_empty() && self.threshold_percent <= 0.0 { Vec::new() } else { entries() };
        let procs: Vec<_> = procs.into_iter().filter(|p| !p.zombie).collect();
        if !self.games.is_empty()
            && let Some(p) = procs.iter().find(|p| {
                !exclude.contains(&p.pid)
                    && self.games.iter().any(|w| {
                        name_matches(&p.name, w) || (p.name.len() >= 15 && argv0(p.pid).is_some_and(|a| name_matches(&a, w)))
                    })
            })
        {
            return Ok(Some(p.name.clone()));
        }
        if self.threshold_percent <= 0.0 {
            return Ok(None);
        }
        let Some(tracker) = self.game_tracker.as_mut() else { return Ok(None) };
        let Some(busy) = tracker.busy_by_pid() else { return Ok(None) };
        let own = std::process::id();
        let mut busy: Vec<(u32, f32)> = busy
            .into_iter()
            .filter(|&(pid, pct)| pct >= self.threshold_percent && pid != own && !exclude.contains(&pid))
            .collect();
        busy.sort_by(|a, b| b.1.total_cmp(&a.1));
        Ok(busy
            .into_iter()
            .map(|(pid, _)| procs.iter().find(|p| p.pid == pid).map_or_else(|| format!("pid {pid}"), |p| p.name.clone()))
            .find(|name| !NEVER_GAMES.iter().any(|n| name.eq_ignore_ascii_case(n))))
    }
}

/// The file name of a process's argv[0], also for Windows paths (Wine and Proton write
/// `Z:\...\Game.exe`). `comm` is cut to 15 bytes, so long game names need this.
fn argv0(pid: u32) -> Option<String> {
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let first = cmdline.split(|&b| b == 0).next()?;
    let first = String::from_utf8_lossy(first);
    first.rsplit(['/', '\\']).next().filter(|s| !s.is_empty()).map(str::to_string)
}

/// `Cyberpunk2077` matches `cyberpunk2077`, `Cyberpunk2077.exe` in the config and the other way
/// round. A 15-byte `comm` (cut by the kernel) matches the start of a longer configured name.
fn name_matches(name: &str, wanted: &str) -> bool {
    let strip = |s: &str| {
        let lower = s.to_ascii_lowercase();
        lower.strip_suffix(".exe").map(str::to_string).unwrap_or(lower)
    };
    let (n, w) = (strip(name), strip(wanted));
    n == w || (name.len() == 15 && wanted.to_ascii_lowercase().starts_with(&name.to_ascii_lowercase()))
}

/// Total and available physical memory in MiB: `/proc/meminfo` (`MemTotal`, `MemAvailable`),
/// lowered to rigsem's cgroup memory limit when one is set (a container or a systemd unit with
/// `MemoryMax`), because jobs start inside that cgroup.
pub(super) fn physical_memory_mb() -> Result<(u64, u64)> {
    let Some(text) = read("/proc/meminfo") else { bail!("cannot read /proc/meminfo") };
    let Some(total_kib) = kib_field(&text, "MemTotal:") else { bail!("no MemTotal in /proc/meminfo") };
    // Kernels before 3.14 have no MemAvailable; free + page cache is the old estimate.
    let available_kib = kib_field(&text, "MemAvailable:")
        .unwrap_or_else(|| kib_field(&text, "MemFree:").unwrap_or(0) + kib_field(&text, "Cached:").unwrap_or(0));
    let (mut total, mut available) = (total_kib * 1024, available_kib * 1024);
    if let Some(limit) = cgroup_limit() {
        total = total.min(limit.limit_bytes);
        available = available.min(limit.available_bytes);
    }
    Ok((total >> 20, available.min(total) >> 20))
}

/// The tightest memory limit on rigsem's cgroup v2 path.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CgroupLimit {
    pub limit_bytes: u64,
    /// The limit minus what the cgroup uses now, not counting inactive page cache.
    pub available_bytes: u64,
}

/// Read only: walks from rigsem's cgroup up to the root and takes the smallest `memory.max` /
/// `memory.high`. None without cgroup v2 or without any limit.
pub(super) fn cgroup_limit() -> Option<CgroupLimit> {
    let path = read("/proc/self/cgroup")?.lines().find_map(|l| l.strip_prefix("0::").map(str::to_string))?;
    limit_on_path(Path::new("/sys/fs/cgroup"), &path)
}

/// The tightest limit from `root/<path>` up to `root` itself. The root counts too: inside a
/// container with its own cgroup namespace the path is `/` and the container's limit sits in the
/// root of its cgroup mount. On a host the real root has no `memory.max`, so it adds nothing.
fn limit_on_path(root: &Path, path: &str) -> Option<CgroupLimit> {
    let mut dir: PathBuf = root.join(path.trim().trim_start_matches('/'));
    let mut best: Option<CgroupLimit> = None;
    while dir.starts_with(root) {
        if let Some(limit) = limit_at(&dir) {
            best = Some(match best {
                None => limit,
                Some(b) => CgroupLimit {
                    limit_bytes: b.limit_bytes.min(limit.limit_bytes),
                    available_bytes: b.available_bytes.min(limit.available_bytes),
                },
            });
        }
        if dir == root || !dir.pop() {
            break;
        }
    }
    best
}

fn limit_at(dir: &Path) -> Option<CgroupLimit> {
    let value = |name: &str| read(dir.join(name)).and_then(|s| s.trim().parse::<u64>().ok());
    let limit = [value("memory.max"), value("memory.high")].into_iter().flatten().min()?;
    let current = value("memory.current").unwrap_or(0);
    let inactive_file = read(dir.join("memory.stat"))
        .and_then(|s| s.lines().find_map(|l| l.strip_prefix("inactive_file ")?.trim().parse::<u64>().ok()))
        .unwrap_or(0);
    Some(CgroupLimit { limit_bytes: limit, available_bytes: limit.saturating_sub(current.saturating_sub(inactive_file)) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_sane() {
        let mut probe = Probe::new(&Config::default()).unwrap();
        let snap = probe.snapshot().unwrap();
        assert!(snap.ram_total_mb > 256, "{snap:?}");
        assert!(snap.ram_available_mb <= snap.ram_total_mb, "{snap:?}");
        assert_eq!(snap.logical_cpus as usize, std::thread::available_parallelism().unwrap().get());
        if let Some(gpu) = &snap.gpu {
            assert!(gpu.info.integrated || gpu.info.dedicated_total_mb > 0, "{gpu:?}");
        }
    }

    #[test]
    fn overrides_apply() {
        let mut cfg = Config::default();
        cfg.ram.total_override_mb = Some(2048);
        cfg.vram.total_override_mb = Some(1000);
        let snap = Probe::new(&cfg).unwrap().snapshot().unwrap();
        assert_eq!(snap.ram_total_mb, 2048);
        assert!(snap.ram_available_mb <= 2048);
        if let Some(gpu) = snap.gpu {
            assert_eq!(gpu.info.dedicated_total_mb, 1000);
        }
    }

    #[test]
    fn cgroup_limit_is_read_from_a_directory() {
        let dir = std::env::temp_dir().join(format!("rigsem-cg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("memory.max"), "4294967296\n").unwrap();
        std::fs::write(dir.join("memory.high"), "max\n").unwrap();
        std::fs::write(dir.join("memory.current"), "3221225472\n").unwrap();
        std::fs::write(dir.join("memory.stat"), "anon 1\nfile 2\ninactive_file 1073741824\nactive_file 5\n").unwrap();
        // 4 GiB limit, 3 GiB used of which 1 GiB is inactive cache: 2 GiB available.
        assert_eq!(limit_at(&dir), Some(CgroupLimit { limit_bytes: 4 << 30, available_bytes: 2 << 30 }));
        std::fs::write(dir.join("memory.max"), "max\n").unwrap();
        assert_eq!(limit_at(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cgroup_walk_includes_the_root() {
        let root = std::env::temp_dir().join(format!("rigsem-cgtree-{}", std::process::id()));
        let leaf = root.join("user.slice").join("app.scope");
        std::fs::create_dir_all(&leaf).unwrap();
        // A container with its own cgroup namespace: /proc/self/cgroup is "0::/", the limit is in the root.
        std::fs::write(root.join("memory.max"), "8589934592\n").unwrap();
        std::fs::write(root.join("memory.current"), "1073741824\n").unwrap();
        assert_eq!(limit_on_path(&root, "/"), Some(CgroupLimit { limit_bytes: 8 << 30, available_bytes: 7 << 30 }));
        // Deeper in the tree the tightest limit on the way up wins, the root included.
        std::fs::write(leaf.join("memory.high"), "2147483648\n").unwrap();
        assert_eq!(limit_on_path(&root, "/user.slice/app.scope\n").map(|l| l.limit_bytes), Some(2 << 30));
        std::fs::write(leaf.join("memory.high"), "max\n").unwrap();
        assert_eq!(limit_on_path(&root, "/user.slice/app.scope").map(|l| l.limit_bytes), Some(8 << 30));
        // No limit anywhere (a host's real root has no memory.max).
        std::fs::remove_file(root.join("memory.max")).unwrap();
        assert_eq!(limit_on_path(&root, "/user.slice/app.scope"), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn game_by_process_name() {
        let me = entries().into_iter().find(|p| p.pid == std::process::id()).unwrap();
        let mut cfg = Config::default();
        cfg.gpu.game_processes = vec![format!("{}.EXE", me.name.to_uppercase())];
        let mut probe = Probe::new(&cfg).unwrap();
        assert_eq!(probe.detect_game(&[]).unwrap().map(|s| s.to_lowercase()), Some(me.name.to_lowercase()));
        // Other copies of this test binary may run in parallel; exclude them all.
        let same: Vec<u32> = entries().into_iter().filter(|p| p.name == me.name).map(|p| p.pid).collect();
        assert_eq!(probe.detect_game(&same).unwrap(), None);
    }

    #[test]
    fn game_by_gpu_threshold_never_picks_rigsem_or_the_desktop() {
        let mut cfg = Config::default();
        cfg.gpu.game_gpu_threshold_percent = 0.000_001;
        let mut probe = Probe::new(&cfg).unwrap();
        for _ in 0..2 {
            let name = probe.detect_game(&[]).unwrap();
            assert!(name.as_ref().is_none_or(|n| !NEVER_GAMES.iter().any(|d| n.eq_ignore_ascii_case(d))), "{name:?}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        cfg.gpu.game_gpu_threshold_percent = 0.0;
        assert_eq!(Probe::new(&cfg).unwrap().detect_game(&[]).unwrap(), None);
    }

    #[test]
    fn name_matching() {
        assert!(name_matches("GTA5", "gta5.exe"));
        assert!(name_matches("GTA5.exe", "GTA5"));
        assert!(!name_matches("GTA5", "GTA"));
        // comm keeps 15 bytes of "Cyberpunk2077.exe".
        assert!(name_matches("Cyberpunk2077.e", "Cyberpunk2077.exe"));
        assert!(!name_matches("Cyberpunk", "Cyberpunk2077.exe"));
    }
}
