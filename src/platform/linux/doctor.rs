//! `rigsem doctor` checks. Each check reports instead of failing.

use super::gpu::{self, Vendor};
use super::job::{BACKGROUND_NICE, own_nice};
use super::power::{self, is_low_power};
use super::probe::{cgroup_limit, physical_memory_mb};
use super::process::memory_bytes;
use super::scope;
use super::{logical_cpus, nvml, read};
use crate::config::Config;
use crate::platform::Check;
use anyhow::{Context, Result};

pub fn doctor() -> Vec<Check> {
    let mut checks = vec![os_check(), cpu_check(), ram_check()];
    let adapters = gpu::adapters();
    let selected = gpu::select(adapters.clone(), None).map(|a| a.slot);
    if adapters.is_empty() {
        checks.push(check("gpu", Ok("no supported GPU found; VRAM requests count as RAM".into())));
    }
    for a in &adapters {
        let kind = if a.info.integrated { "integrated" } else { "discrete" };
        let mark = if selected.as_deref() == Some(a.slot.as_str()) { ", default" } else { "" };
        let memory = if a.vendor == Vendor::Nvidia && a.info.dedicated_total_mb == 0 {
            "memory unknown while it sleeps".to_string()
        } else {
            format!("{} dedicated", gb(a.info.dedicated_total_mb))
        };
        let detail = format!("{}: {memory}, {kind}{mark} ({})", a.info.name, a.info.adapter_id);
        checks.push(check("gpu", Ok(detail)));
    }
    if let Some(c) = nvml_check(&adapters) {
        checks.push(c);
    }
    checks.push(gpu_load_check(adapters.iter().find(|a| selected.as_deref() == Some(a.slot.as_str()))));
    checks.push(process_check());
    checks.push(priority_check());
    let cfg = config();
    checks.push(scope_check(&cfg));
    checks.push(thermal_check(&cfg));
    checks.push(power_check());
    checks
}

/// The user's config, or the defaults when it cannot be read.
fn config() -> Config {
    crate::config::Paths::resolve().ok().and_then(|p| Config::load(&p.config_file).ok()).unwrap_or_default()
}

fn check(name: &str, result: Result<String>) -> Check {
    match result {
        Ok(detail) => Check { name: name.into(), ok: true, detail },
        Err(e) => Check { name: name.into(), ok: false, detail: format!("{e:#}") },
    }
}

fn gb(mib: u64) -> String {
    format!("{:.1} GB", mib as f64 / 1024.0)
}

fn os_check() -> Check {
    let kernel = read("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).context("cannot read the kernel version");
    let distro = read("/etc/os-release")
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())));
    check("os", kernel.map(|k| format!("Linux {k}{}", distro.map(|d| format!(", {d}")).unwrap_or_default())))
}

fn cpu_check() -> Check {
    let model = read("/proc/cpuinfo")
        .and_then(|t| {
            t.lines().find_map(|l| l.strip_prefix("model name")?.split_once(':').map(|(_, v)| v.trim().to_string()))
        })
        .unwrap_or_default();
    check("cpu", Ok(format!("{} logical threads {model}", logical_cpus()).trim().to_string()))
}

fn ram_check() -> Check {
    let limit = cgroup_limit().map(|l| format!(" (cgroup limit {})", gb(l.limit_bytes >> 20))).unwrap_or_default();
    check("ram", physical_memory_mb().map(|(t, a)| format!("{} total, {} available{limit}", gb(t), gb(a))))
}

/// NVIDIA cards need NVML. Reported when NVML loads or when the PCI bus shows an NVIDIA GPU.
/// Not queried while every NVIDIA GPU is runtime-suspended: that would wake it.
fn nvml_check(adapters: &[gpu::Adapter]) -> Option<Check> {
    let nvidia_on_pci = gpu::drm_cards().iter().any(|c| c.driver == "nvidia") || !gpu::nvidia_pci_slots().is_empty();
    if !nvml::available() {
        return nvidia_on_pci.then(|| {
            check("nvml", Err(anyhow::anyhow!("NVIDIA GPU present but libnvidia-ml.so.1 not loadable; its VRAM is unknown")))
        });
    }
    if gpu::nvidia_asleep() {
        return Some(check(
            "nvml",
            Ok("not queried: the NVIDIA GPU is runtime-suspended and rigsem does not wake it".into()),
        ));
    }
    let Some(s) = nvml::session() else {
        return nvidia_on_pci.then(|| check("nvml", Err(anyhow::anyhow!("NVML loaded but nvmlInit failed"))));
    };
    let driver = s.driver_version().unwrap_or_else(|| "unknown".into());
    let Some(a) = adapters.iter().find(|a| a.vendor == Vendor::Nvidia) else {
        return Some(check("nvml", Ok(format!("driver {driver}, no GPU"))));
    };
    let procs = s.process_memory(&a.slot).map_or("per-process memory not readable".into(), |m| {
        format!("per-process memory readable ({} processes)", m.len())
    });
    Some(check("nvml", Ok(format!("driver {driver}, {procs}"))))
}

/// How a job's GPU memory and busy % are measured on the default adapter (informational).
fn gpu_load_check(selected: Option<&gpu::Adapter>) -> Check {
    let Some(a) = selected else { return check("gpu-load", Ok("skipped (no GPU)".into())) };
    let detail = match a.vendor {
        Vendor::Nvidia if gpu::suspended(&a.slot) => "NVML per-process memory and utilisation (GPU asleep now)".into(),
        Vendor::Nvidia => match nvml::session().and_then(|s| s.process_util(&a.slot, 0)) {
            Some(_) => "NVML per-process memory and utilisation".to_string(),
            None => "NVML per-process memory; utilisation not supported, a job's GPU load is unmeasured".to_string(),
        },
        Vendor::Amd | Vendor::Intel => {
            "DRM fdinfo per-process memory and engine time (unmeasured when the driver has no engine times)".to_string()
        }
    };
    check("gpu-load", Ok(detail))
}

/// Can rigsem read memory of a process (its own is enough to prove /proc works)?
fn process_check() -> Check {
    let pid = std::process::id();
    check(
        "process-info",
        memory_bytes(pid)
            .map(|b| format!("/proc smaps_rollup works ({} used by rigsem)", gb(b >> 20)))
            .context("cannot read /proc"),
    )
}

/// Lowering priority is the only soft lever; it needs no privileges. With autogroup scheduling
/// and no cpu cgroup controller, nice only ranks the job against its own session.
fn priority_check() -> Check {
    let autogroup = read("/proc/sys/kernel/sched_autogroup_enabled").is_some_and(|s| s.trim() == "1");
    let cpu_controller = read("/proc/self/cgroup")
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::").map(str::to_string)))
        .is_some_and(|path| cpu_controller_on_path(&path));
    let note =
        if autogroup && !cpu_controller { "; autogroup is on, so nice only ranks the job within its session" } else { "" };
    check(
        "priority",
        Ok(format!(
            "jobs run at nice +{BACKGROUND_NICE} (or rigsem's own, if higher) and best-effort I/O level 7 (rigsem itself: nice {}){note}{}",
            own_nice(),
            io_scheduler_note()
        )),
    )
}

/// The optional systemd scope (`linux.systemd_scope`): whether it can be used here, and on a
/// systemd desktop with it off, a hint to turn it on. Never a failure: without it jobs use nice.
fn scope_check(cfg: &Config) -> Check {
    let cfg = &cfg.linux;
    let on = cfg.systemd_scope;
    let unused = |why: String| {
        let prefix = if on { "linux.systemd_scope is on but not used here" } else { "not available" };
        check("systemd-scope", Ok(format!("{prefix}: {why}; jobs use nice only")))
    };
    let placement = match scope::placement() {
        Ok(p) => p,
        Err(e) => return unused(e.reason),
    };
    let version = match scope::manager_version(&placement) {
        Ok(v) => v,
        Err(e) => return unused(format!("the systemd user manager does not answer ({e})")),
    };
    let weights = match cfg.scope_weights() {
        Some(w) if w.io > 0 => format!("CPUWeight={}, IOWeight={}", w.cpu, w.io),
        Some(w) => format!("CPUWeight={}", w.cpu),
        None => String::new(),
    };
    let detail = if on {
        format!("jobs run in their own scope in {} with {weights} (systemd {version})", scope::SLICE)
    } else {
        // Without a cpu controller on the path there is no CPU group: autogroup or plain nice decides.
        let now = match cpu_group() {
            Some(group) => format!("nice alone only ranks them inside {group}"),
            None if read("/proc/sys/kernel/sched_autogroup_enabled").is_some_and(|s| s.trim() == "1") => format!(
                "no cpu controller above {}, so nice alone only ranks them within their session (autogroup)",
                placement.own_unit
            ),
            None => format!("no cpu controller above {}, so nice ranks them against every process", placement.own_unit),
        };
        format!(
            "systemd {version} user manager found; set [linux] systemd_scope = true so jobs run in {} with a low \
             CPUWeight and yield to the whole desktop ({now})",
            scope::SLICE
        )
    };
    check("systemd-scope", Ok(detail))
}

/// Informational: Linux has no thermal pressure level, so `defer_on_thermal` is ignored. Says so
/// louder when the rule is set.
fn thermal_check(cfg: &Config) -> Check {
    let why = "Linux has no system-wide thermal pressure level (the kernel reports temperatures and trip points \
               per thermal zone, and firmware throttling is not reported as a state)";
    let detail = match cfg.power.defer_on_thermal.threshold_level() {
        Some(_) => format!("[power] defer_on_thermal is set but ignored here: {why}"),
        None => format!("not supported: {why}; [power] defer_on_thermal is ignored here"),
    };
    check("thermal", Ok(detail))
}

/// Informational: the readings `min_battery_percent` and `defer_in_low_power_mode` use. Unreadable
/// is not a failure; the rule then never holds a job.
fn power_check() -> Check {
    let s = power::supplies();
    let source = match s.on_battery {
        Some(true) => "battery power".to_string(),
        Some(false) if s.online.is_empty() => "AC power".to_string(),
        Some(false) => format!("AC power ({})", s.online.join(", ")),
        None => "power source not readable".to_string(),
    };
    let charge = match s.percent {
        Some(p) => format!("battery {} {p} %", s.batteries.join(" + ")),
        None if s.batteries.is_empty() => "no system battery".to_string(),
        None => format!("battery {} charge not readable", s.batteries.join(" + ")),
    };
    let devices = if s.devices.is_empty() {
        String::new()
    } else {
        format!(" (device batteries not counted: {})", s.devices.join(", "))
    };
    let lpm = match power::active_profile() {
        Some((p, src)) => format!(
            "power profile {p} ({}): Low Power Mode {}",
            src.name(),
            if is_low_power(&p, src) { "on" } else { "off" }
        ),
        None => "no power profile (no power-profiles-daemon, no ACPI platform profile): Low Power Mode not readable".into(),
    };
    check("power", Ok(format!("{source}, {charge}{devices}, {lpm}")))
}

/// A best-effort I/O level only has an effect with the bfq scheduler; with none, mq-deadline or
/// kyber (the NVMe defaults) the job's disk I/O is not lowered. Names the scheduler of the disk
/// holding the current directory when sysfs tells.
fn io_scheduler_note() -> String {
    match std::env::current_dir().ok().and_then(|d| io_scheduler(&d)) {
        Some((disk, s)) if s == "bfq" => format!("; {disk} uses bfq, so the I/O priority applies"),
        Some((disk, s)) => format!("; {disk} uses the {s} I/O scheduler, so the I/O priority has no effect (it needs bfq)"),
        None => "; the I/O priority only has an effect with the bfq I/O scheduler".into(),
    }
}

/// The disk holding `dir` and its active I/O scheduler. None for a file system without a block
/// device of its own (btrfs subvolumes, overlayfs, tmpfs) and for mapped devices (dm, md), whose
/// I/O is scheduled on the disks below them.
fn io_scheduler(dir: &std::path::Path) -> Option<(String, String)> {
    use std::os::unix::fs::MetadataExt;
    let (major, minor) = dev_major_minor(std::fs::metadata(dir).ok()?.dev());
    let sys = std::fs::canonicalize(format!("/sys/dev/block/{major}:{minor}")).ok()?;
    // A partition has no queue of its own; its disk is the parent directory.
    [sys.as_path(), sys.parent()?].into_iter().find_map(|d| {
        let line = read(d.join("queue/scheduler"))?;
        if std::fs::read_dir(d.join("slaves")).is_ok_and(|mut e| e.next().is_some()) {
            return None;
        }
        Some((d.file_name()?.to_string_lossy().into_owned(), active_scheduler(&line)?))
    })
}

/// `none [mq-deadline] kyber bfq` gives `mq-deadline`; a single entry without brackets is the one.
fn active_scheduler(line: &str) -> Option<String> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let active = words.iter().find_map(|w| w.strip_prefix('[')?.strip_suffix(']'));
    active
        .or(match words[..] {
            [only] => Some(only),
            _ => None,
        })
        .map(str::to_string)
}

/// Major and minor number of a `dev_t`, as glibc's `major()` and `minor()` split it.
fn dev_major_minor(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    (major, minor)
}

/// The cgroup whose processes nice ranks rigsem's jobs against: the deepest cgroup on rigsem's
/// path that is its own CPU group (the cpu controller is enabled in its parent).
fn cpu_group() -> Option<String> {
    let path = read("/proc/self/cgroup")?.lines().find_map(|l| l.strip_prefix("0::").map(|p| p.trim().to_string()))?;
    let root = std::path::Path::new("/sys/fs/cgroup");
    let mut dir = root.join(path.trim_start_matches('/'));
    while dir != root {
        let parent = dir.parent()?;
        if read(parent.join("cgroup.subtree_control")).is_some_and(|s| s.split_whitespace().any(|c| c == "cpu")) {
            return Some(dir.file_name()?.to_string_lossy().into_owned());
        }
        dir = parent.to_path_buf();
    }
    None
}

/// Is the cpu controller enabled for some ancestor of `path` (then the scheduler groups tasks by
/// cgroup and autogroup does not apply)?
fn cpu_controller_on_path(path: &str) -> bool {
    let root = std::path::Path::new("/sys/fs/cgroup");
    let mut dir = root.join(path.trim().trim_start_matches('/'));
    while dir.pop() && dir.starts_with(root) {
        if read(dir.join("cgroup.subtree_control")).is_some_and(|s| s.split_whitespace().any(|c| c == "cpu")) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_schedulers_are_read() {
        assert_eq!(active_scheduler("none [mq-deadline] kyber bfq\n").as_deref(), Some("mq-deadline"));
        assert_eq!(active_scheduler("[bfq] none").as_deref(), Some("bfq"));
        assert_eq!(active_scheduler("none\n").as_deref(), Some("none"));
        assert_eq!(active_scheduler(""), None);
        // makedev(259, 2) and makedev(8, 300) in glibc's encoding.
        assert_eq!(dev_major_minor(0x1_0302), (259, 2));
        assert_eq!(dev_major_minor(0x10_082c), (8, 300));
    }

    #[test]
    fn doctor_reports() {
        let checks = super::doctor();
        for c in &checks {
            eprintln!("{} {}: {}", if c.ok { "ok  " } else { "FAIL" }, c.name, c.detail);
        }
        for name in ["os", "cpu", "ram", "gpu-load", "process-info", "priority", "systemd-scope", "thermal", "power"] {
            assert!(checks.iter().any(|c| c.name == name && c.ok), "{name}: {checks:?}");
        }
    }
}
