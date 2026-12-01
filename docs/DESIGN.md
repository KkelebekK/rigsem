# rigsem design

rigsem is a local resource semaphore for AI coding agents. Heavy jobs (builds, level generation,
local AI models, video encodes) run through `rigsem run`. Each job reserves CPU threads, RAM and
VRAM; when the machine is full the job waits in a queue until enough is free. rigsem never rejects,
kills, suspends or throttles a job: overuse only produces a warning, and the measured peak is
remembered so the next job of the same kind reserves the real number.

The primary users are AI agents (Claude Code, Codex, Cursor, ...). Humans install it and can look
at `rigsem status`. Output is short and factual so it costs agents few tokens; every command also
has `--json`.

## Principles

1. **Soft.** Never kill, suspend, cap or refuse. Waiting in the queue is the only lever.
2. **Never reject.** A request larger than the machine runs alone instead of waiting forever.
3. **No stale locks.** A lease belongs to a live process; dead owners are cleaned up by whoever
   looks next.
4. **Learn.** Plans come from measured history first, the caller's estimate second, safe defaults
   last.
5. **Cheap.** No resident daemon. A single static exe; idle cost is zero; a running job costs one
   small wrapper process that samples once a second.
6. **Fail open.** The Claude Code hook never blocks a tool call because rigsem failed.

## Architecture

```
agent / human ──> rigsem run [--ram 4G ...] -- <cmd>      (wrapper process, one per job)
                     │ plan (history ▸ declared ▸ defaults)
                     │ enqueue ticket ─┐
                     │ poll every 1 s  ├──> rigsem.db  (SQLite, WAL; shared by all rigsem processes)
                     │ admitted? ──────┘
                     │ spawn <cmd> in a Job Object (Windows) or with nice +10 (macOS, Linux), low I/O priority
                     │ sample tree every 1 s (GPU every 2 s), update ticket usage, warn on overuse
                     └ child exits → release ticket, store RunRecord, print one summary line,
                       exit with the child's exit code
```

Modules:

| Path | Role |
| --- | --- |
| `src/types.rs`, `src/config.rs`, `src/main.rs`, `src/platform/mod.rs` | shared types, config, API contract |
| `src/platform/windows/` | Windows: snapshot, job objects, sampling, process identity |
| `src/platform/macos/` | macOS: sysctl and Mach memory, libproc sampling, nice and I/O policy |
| `src/platform/linux/` | Linux: /proc and cgroup memory, /proc tree sampling, NVML and DRM fdinfo GPU, nice, ioprio and affinity, optional systemd scope |
| `src/platform/unsupported.rs` | stub for other OSes |
| `src/ledger/` | SQLite ledger, admission rules |
| `src/planner.rs`, `src/runner.rs`, `src/hook.rs`, `src/cli.rs` | kinds, plans, run lifecycle, hook, commands |
| `.claude-plugin/`, `hooks/`, `skills/`, docs, CI | Claude Code plugin, skill, AGENTS snippet, docs, CI |

Units: memory is MiB (`u64`) internally and shown as GB with one decimal (1 GB = 1024 MiB). CPU is
logical threads. Times are Unix milliseconds (`i64`).

## Platform layer (Windows)

Contract: the commented list in `src/platform/mod.rs`; the compiler checks it.

- **Process identity.** `ProcId { pid, start_time }` where `start_time` is the creation FILETIME
  from `GetProcessTimes`. `is_alive` opens the process with
  `PROCESS_QUERY_LIMITED_INFORMATION`, checks `GetExitCodeProcess == STILL_ACTIVE` and that the
  creation time matches (PID reuse). Access denied for a live process counts as alive only when
  the creation time cannot be read; prefer correctness: if OpenProcess fails with access denied,
  treat as alive.
- **Snapshot.**
  - RAM: `GlobalMemoryStatusEx` (`ullTotalPhys`, `ullAvailPhys`). `ram.total_override_mb`
    replaces the total (and caps available at the override).
  - CPUs: logical processor count of the current processor group set (`GetActiveProcessorCount(ALL_PROCESSOR_GROUPS)`).
  - GPU: enumerate adapters with DXGI (`CreateDXGIFactory1`, `EnumAdapters1`), skip software
    adapters (`DXGI_ADAPTER_FLAG_SOFTWARE`, "Microsoft Basic Render Driver"). Pick
    `vram.adapter` by name substring if set, else the adapter with the most
    `DedicatedVideoMemory`. `integrated` = dedicated memory < 512 MiB (an iGPU/APU reports a
    small carve-out). `adapter_id` = `format!("luid_0x{:08x}_0x{:08x}", high, low)`, which is how
    PDH names GPU counter instances (`pid_<pid>_luid_0x..._0x..._phys_0_...`).
  - GPU used: PDH counter `\GPU Adapter Memory(<adapter_id>_phys_0)\Dedicated Usage` (bytes);
    if the exact instance is missing, sum instances starting with `adapter_id`.
    `vram.total_override_mb` replaces the total.
  - Measured on the maintainer's RTX 5060 Ti (driver 621.01): NVML/nvidia-smi per-process memory
    is N/A under WDDM, but the PDH counters below work (a 3 GiB CUDA tensor showed 3436 MiB
    dedicated for that PID, 3D engine 97 %). Vendor-neutral, so AMD and Intel work the same way.
  - Keep PDH queries open inside `Probe` (and inside `Job` for its own counters); collect with
    `PdhCollectQueryData`; use the English counter names with `PdhAddEnglishCounterW` so
    localized Windows works.
- **Game detection** (`Probe::detect_game`, only called when `gpu.defer_for_games` is on):
  a process whose image name matches `gpu.game_processes` (case-insensitive, Toolhelp snapshot);
  else, if `gpu.game_gpu_threshold_percent > 0`, a process not in `exclude` whose
  `\GPU Engine(*engtype_3D)\Utilization Percentage` on the selected adapter reaches the threshold.
  Utilization counters need two collections; keep the query open between calls and return None
  on the first call.
- **Job::spawn.** Create a job object (unnamed). Limits: `JOB_OBJECT_LIMIT_PRIORITY_CLASS` with
  `BELOW_NORMAL_PRIORITY_CLASS` when `below_normal`; `JOB_OBJECT_LIMIT_AFFINITY` when
  `reserve_threads > 0` (all logical threads minus the highest `reserve_threads`, never fewer than
  one). Breakaway is not allowed by default, so every descendant stays in the job and job
  accounting covers the whole tree. Reason: Git Bash (MSYS, `msys-2.0.dll`) checks the job and,
  when it allows breakaway, starts every program it runs with `CREATE_BREAKAWAY_FROM_JOB`. With
  `"$BASH" -c "pnpm ... > log 2>&1"` (also `&`, `|`, `;` or `cd x && ...`), bash forks, the forked
  child starts the `sh` shim of pnpm, npm or npx outside the job and exits within milliseconds,
  so the descendant tracking below cannot link the work to a tracked parent. rigsem 0.3.0, which
  allowed breakaway, measured only the idle root bash for such jobs (about 10 MB and 0.00 cores
  for minutes) and learned plans of 0.1 GB and 1 CPU from it. Trade-off: a program that always
  asks for `CREATE_BREAKAWAY_FROM_JOB` now fails to start its child with access denied. The
  opt-in `windows.allow_breakaway` (config) or `rigsem run --allow-breakaway` (one job) adds
  `JOB_OBJECT_LIMIT_BREAKAWAY_OK`; such children are then followed by the descendant tracking
  below, and Git Bash runs everything outside the job again. These limits are set through
  `JobObjectExtendedLimitInformation` (the basic class rejects the breakaway flag). Never set
  kill-on-close, silent breakaway, memory, process-count or CPU-rate limits. Start the
  child with `std::process::Command` (inherited stdio, cwd, env) and creation flags
  `CREATE_SUSPENDED | BELOW_NORMAL_PRIORITY_CLASS`, assign it to the job
  (`AssignProcessToJobObject`; nested jobs are fine on Windows 8+), apply memory priority
  (`SetProcessInformation(ProcessMemoryPriority, MEMORY_PRIORITY_LOW)`) and I/O priority
  (`NtSetInformationProcess(ProcessIoPriority = 33, IoPriorityVeryLow = 0)`; ignore failure),
  then resume the main thread (`NtResumeProcess`). If assigning fails, resume anyway and keep
  running without the job (log nothing; sampling then covers only the root via a fallback).
  `.cmd`/`.bat` programs: Rust's `Command` runs them through cmd.exe with safe quoting.
- **Job::sample.** `QueryInformationJobObject`:
  `JobObjectBasicAccountingInformation` (total user + kernel time → `cpu_time_ms`),
  `JobObjectExtendedLimitInformation.PeakJobMemoryUsed` (→ `peak_commit_mb`),
  `JobObjectBasicProcessIdList` (members). For each member: working set
  (`GetProcessMemoryInfo`), creation time (for `ProcId`), and newly seen members get memory and
  I/O priority applied once. With `with_gpu`: per member PID, sum
  `\GPU Process Memory(pid_<pid>_<adapter>*)\Dedicated Usage` and `Shared Usage`, and take the
  highest per-engine `\GPU Engine(pid_<pid>_*<adapter>*)\Utilization Percentage` summed over
  members (cap 100). Use wildcard counters and filter instance names by prefix `pid_<pid>_`.
- **Descendants outside the job.** Some launchers start the real program outside the job (for
  example the Microsoft Store Python launcher, whose interpreter lands in the package's own job),
  and with breakaway allowed a program's children can leave it too. `sample()` therefore also
  follows descendants of tracked processes by parent PID (Toolhelp snapshot at most every 2 s),
  samples them like members, and sets Below Normal, memory and I/O priority on them directly. A
  descendant whose parent already exited is not found this way.
- **Job::wait_timeout.** `WaitForSingleObject` on the root process handle; exit code via
  `GetExitCodeProcess`. rigsem tracks the root only: when the root exits the job is done
  (orphaned grandchildren keep running and are not tracked further).
- **resolve_program.** Names containing a path separator or a drive are used as given (adding
  PATHEXT extensions if the file has none and does not exist). Otherwise search PATH entries in
  order, trying the name itself (if it has an extension) and then each PATHEXT extension. Do not
  search the current directory first. MSYS-style paths like `/usr/bin/bash` are converted by Git
  Bash before rigsem sees them.
- **ignore_ctrl_c.** `SetConsoleCtrlHandler` with a handler routine that returns TRUE for
  `CTRL_C_EVENT` and `CTRL_BREAK_EVENT` (close, logoff and shutdown keep the default). The child
  shares the console and gets the event itself; rigsem keeps waiting, records the run and exits
  with the child's code. Never `SetConsoleCtrlHandler(NULL, TRUE)`: that ignore flag is inherited
  by the child, which then can no longer be stopped with Ctrl+C.
- **doctor.** Checks: OS version, logical CPUs, RAM, each GPU adapter found (name, dedicated
  VRAM, integrated), PDH GPU adapter counter readable, PDH per-process GPU counter readable (both
  GPU counter checks are skipped, as ok, when no GPU was found), job objects usable (create one),
  rigsem.db location writable (the CLI adds this).

## Platform layer (macOS)

Same contract as Windows, implemented in `src/platform/macos/` with the `libc` crate (libproc,
sysctl, Mach and signal calls; no other dependency). Apple Silicon is tested; Intel builds but is
untested.

- **Process identity.** `ProcId { pid, start_time }` where `start_time` is `pbi_start_tvsec` and
  `pbi_start_tvusec` from `proc_pidinfo(PROC_PIDTBSDINFO)`, in microseconds since the Unix epoch.
  `is_alive` is true only when the process exists, is not a zombie and its start time matches
  (PID reuse). A start time of 0 means "unknown": only the PID is checked.
- **Snapshot.**
  - RAM total: `sysctl hw.memsize`. Available is what a new job can take without making macOS
    compress or swap. Rule (`probe::available_bytes`):
    `free + purgeable + min(inactive, file_backed)` pages (`host_statistics64(HOST_VM_INFO64)`:
    `free_count`, `purgeable_count`, `inactive_count`, `external_page_count`) times the page size,
    minus swap growth (`vm.swapusage`, `xsw_usage.used`, now minus the lowest of the last 5
    snapshots, so a jump stays visible for several queue polls), capped at
    `kern.memorystatus_level` percent of RAM. Only the probe of a waiting job lives long enough to
    see growth; one-off reads (`rigsem status`, `rigsem doctor`) count none. Why: plain free +
    inactive (the psutil definition) counts idle app memory, which the kernel can only win back by
    compressing or swapping it; it showed 9.5 GB available on a 24 GB Mac that was already
    swapping. Free, purgeable and file-backed inactive pages (cache) are the pages that come back
    at no cost to running programs. The level cap follows the kernel's own view when pressure
    rises, and swap that grew means pages are gone for good. There is no extra reserve: admission
    keeps `ram.margin_percent` free, as on Windows. It needs only sysctl and `host_statistics64`
    (no process walk; the host port is taken once). `ram.total_override_mb` works as on Windows.
  - CPUs: `sysctl hw.logicalcpu`.
  - GPU: on Apple Silicon one adapter, named after `machdep.cpu.brand_string` plus " GPU", with
    `adapter_id` `apple-unified`, `dedicated_total_mb` 0 and `integrated` true. Admission then
    charges VRAM requests to RAM, which is correct for unified memory. On Intel Macs there is no
    GPU entry (it could be discrete and this layer does not tell); VRAM is still charged to RAM.
  - GPU used: IOKit, no root (`src/platform/macos/gpu.rs`, linked against the IOKit and
    CoreFoundation frameworks, no extra crate). `IOServiceGetMatchingServices` on `IOAccelerator`,
    then `IORegistryEntryCreateCFProperty("PerformanceStatistics")` gives `In use system memory`
    (bytes), which fills `dedicated_used_mb` for display only. Admission ignores it for an integrated
    GPU (VRAM counts as RAM), so it is not charged twice. Per-job VRAM stays 0 (a job's GPU memory is
    already in its footprint). When IOKit fails, the value is 0 and nothing is printed (fail open).
  - GPU busy % of a job is per process. Every process that uses the GPU holds `AGXDeviceUserClient`
    objects (children of the accelerator in the `IOService` plane; a class match does not find them)
    with `IOUserClientCreator` = `pid 609, WindowServer` and `AppUsage`, an array of dictionaries
    with `accumulatedGPUTime` in nanoseconds. One walk sums that per creator PID
    (`gpu::gpu_time_by_pid`, about 0.1-3 ms). Clients that open or close during the walk invalidate
    its iterators (`IOIteratorIsValid`); such a walk may have ended early, so it gives no value.
    `Job::sample(with_gpu)` sums the delta of the job's members since the last counted sample and
    divides by the wall time, capped at 100. A live member missing from one walk keeps its last
    value, so its GPU time is not counted twice when it shows up again. The driver adds to the
    counter in chunks every few seconds, so a window in which a member holds a client but the
    counter did not move is "no information" (NaN, skipped by the runner) and the next change is
    averaged over the whole time since the previous one. Members without any client read 0 %.
    When the machine has no such clients (Intel/AMD Macs, other class names) the value is NaN.
    A run with no finite GPU sample (no clients, or a job too short for the driver to flush any GPU
    time) is recorded with `gpu_measured = false`: its GPU class is not learned, planning uses the
    class it ran with (see Planning). A job's GPU % never includes the desktop or other programs.
- **Game detection.** A running process whose name (`pbi_name`, `.exe` ignored, case-insensitive)
  matches `gpu.game_processes`. Else, if `gpu.game_gpu_threshold_percent > 0`, a process that is not
  in `exclude`, not rigsem itself and not `WindowServer`, whose GPU time over a window of at least
  5 s is at least that share of the wall time; the busiest wins. The window is that long because
  the driver flushes GPU time in chunks every few seconds. The first check only takes the baseline;
  until a window closes nothing is found by GPU time, and the verdict of a closed window holds
  until the next one closes, while that process lives. A PID that was not in the previous walk is
  not judged (the walk may have missed it), and the new baseline keeps the earlier value of
  running PIDs the walk missed. One walk per closed window; a failed or invalidated walk keeps the
  old baseline. Without GPU clients only names count.
- **Job::spawn.** `std::process::Command` (inherited stdio, cwd, env). Between `fork` and `exec`
  the child calls `setpriority(PRIO_PROCESS, 0, 10)` when `below_normal` and
  `setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY)` when `low_io_priority`.
  Both are inherited by everything the job starts. The utility I/O policy only yields to other
  work under load. Failures are ignored (fail open); if the nice value did not stick, rigsem
  prints one warning line. `low_memory_priority` and `reserve_threads` are ignored: macOS has no
  per-process memory priority an unprivileged process may set, and no thread affinity. There are
  no job objects and no cgroups; the child stays in rigsem's process group. A `SIGCHLD` that
  rigsem inherited as ignored is reset to the default before the spawn: with it ignored, exited
  children are reaped automatically and `wait4` could not read the exit code.
- **Job::sample.** The tree is found by parent PID (`proc_listallpids`, `proc_pidinfo`) from the
  root. Processes seen once stay tracked after they are reparented to launchd, so a daemonized
  grandchild is still measured while it lives. Per member `proc_pid_rusage(RUSAGE_INFO_V2)` gives
  `ri_phys_footprint` (summed into `working_set_mb`; the running peak of the sum is
  `peak_commit_mb`) and user + system time in Mach ticks, converted with `mach_timebase_info`.
  `cpu_time_ms` is the sum of the last seen CPU time of every member that ever lived, or the
  `wait4` resource usage of the root when that is larger, so short-lived children are not lost.
- **Job::wait_timeout.** Non-blocking `wait4(WNOHANG)` every 20 ms. A normal exit gives its code,
  a death by signal gives 128 + signal, like a shell.
- **resolve_program.** A name with a `/` is used as given unless it is missing or a directory
  (exit 127). Otherwise search `PATH` in order for a regular file with an execute bit. The current
  directory is not searched.
- **ignore_ctrl_c.** `signal(SIGINT, SIG_IGN)`. An ignored signal survives `exec`, so the child
  resets SIGINT to the default between `fork` and `exec` (unless rigsem itself was started with
  SIGINT ignored, for example as a background job of a non-interactive shell; the child then
  inherits that). The child is in the terminal's foreground group and gets Ctrl+C itself.
- **doctor.** Checks: macOS version and chip, logical CPUs, RAM, the GPU entry, process
  measurement (`proc_pid_rusage` on rigsem itself), the priority settings, and whether the IOKit
  GPU counters and the per-process GPU time are readable (informational: unavailable only means a
  job's GPU load is unmeasured), and the power state: `thermal` (the pressure level now) and `power`
  (power source, battery charge, Low Power Mode), also informational.
- **Power state** (`src/platform/macos/power.rs`, only read while a `[power]` rule is on, filling
  `SystemSnapshot.power`; no Objective-C, no subprocess). Thermal pressure: libSystem
  `notify_register_check("com.apple.system.thermalpressurelevel")` and `notify_get_state`, values of
  `OSThermalPressureLevel` on macOS (0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping; they
  map to `ProcessInfo.thermalState` nominal, fair, serious, critical). Power source: IOKit
  `IOPSCopyPowerSourcesInfo` and `IOPSGetProvidingPowerSourceType` ("Battery Power" or "AC Power");
  charge: `Current Capacity` over `Max Capacity` of the `InternalBattery` entry of
  `IOPSCopyPowerSourcesList`, in percent. Low Power Mode: the notify key
  `com.apple.system.lowpowermode` (0 or 1) that powerd keeps current and that backs
  `ProcessInfo.isLowPowerModeEnabled`; the key is not documented by Apple (it is also what the
  `NSProcessInfoPowerStateDidChangeNotification` machinery uses), so a value other than 0 or 1 counts
  as unknown. `pmset -g` is not used: it would be a subprocess per poll, and it only shows the
  stored setting. Each field that cannot be read is None and never holds a job.

## Platform layer (Linux)

Same contract, implemented in `src/platform/linux/` with the `libc` crate only. It only reads,
except with `linux.systemd_scope`, where the user's systemd creates a scope with low weights for
the job; nothing kills, stops or caps a process. Tested on x86_64
(CachyOS, kernel 7.3, cgroup v2, NVIDIA RTX 4070 Laptop with the proprietary 620 driver plus an
AMD Radeon 780M APU).

- **Process identity.** `ProcId { pid, start_time }` where `start_time` is field 22 of
  `/proc/<pid>/stat` (clock ticks since boot). `is_alive` is true only when the process exists,
  is not a zombie and its start time matches. When `/proc` hides the process (`hidepid`),
  `kill(pid, 0)` decides, and only for a start time of 0 ("unknown"). The stat file is read as
  bytes and decoded lossily: the kernel cuts `comm` to 15 bytes, possibly inside a multi-byte
  character, and such a process must not drop out of sampling.
- **Snapshot.**
  - RAM: `MemTotal` and `MemAvailable` from `/proc/meminfo` (the kernel's own estimate of what a
    new program can take without swapping). When rigsem runs inside a cgroup v2 with a limit (a
    container, or a systemd unit or scope with `MemoryMax`/`MemoryHigh`), total and available are
    lowered to the tightest limit on its cgroup path, the root of the cgroup mount included
    (inside a container with its own cgroup namespace the path is `/` and the container's limit
    is in that root; a host's real root has no limit file), available being the limit minus
    `memory.current` minus inactive file cache. Jobs start in that cgroup, so that is their room.
    `ram.total_override_mb` works as on Windows.
  - CPUs: `available_parallelism` (rigsem's affinity mask and cgroup CPU quota).
  - GPU: NVIDIA GPUs through NVML, AMD and Intel through DRM sysfs (`/sys/class/drm/card*`).
    `adapter_id` is `pci-<slot>`. The default is a discrete adapter before an integrated one,
    then the one with the most dedicated memory; `vram.adapter` picks by name.
    - NVIDIA: `libnvidia-ml.so.1` is loaded at run time with `dlopen` (no build dependency; when
      it is missing there is simply no NVIDIA entry). Name, total and used memory from
      `nvmlDeviceGetMemoryInfo`; NVML's `busId`, normalised to the sysfs form, gives the slot.
    - NVML sessions: `nvmlInit` opens every NVIDIA device file (about 15 ms) and NVML keeps them
      open until `nvmlShutdown`, which keeps a GPU from runtime-suspending. When a GPU uses
      runtime power management (its `power/control` is `auto`, the laptop default), every query
      is its own short session, so the GPU can suspend between them. When every NVIDIA GPU has
      it off (`on`), one session stays open for the life of the process, so a waiting job's
      queue poll (every 1 s) and a running job's GPU sample (every 2 s) cost a query instead of
      an init and a shutdown.
    - AMD (amdgpu): `mem_info_vram_total` and `mem_info_vram_used` in sysfs. The name is the
      board's `product_name` in sysfs when the driver fills it, else the entry for device and
      revision in libdrm's `/usr/share/libdrm/amdgpu.ids`, else `AMD GPU 1002:<device>`. An APU
      is told apart with the `AMDGPU_INFO_DEV_INFO` ioctl on the render node, opened read-only
      (`AMDGPU_IDS_FLAGS_FUSION`), else by less than 512 MB of VRAM. An APU counts as integrated,
      so VRAM requests are charged to RAM.
    - Intel integrated GPUs (i915, xe at `00:02.0`) are listed as integrated with no dedicated
      memory. Discrete Intel GPUs are not listed yet.
    - A laptop dGPU that is runtime-suspended (`power/runtime_status` is `suspended`) is not
      queried: nothing uses it, its use reads 0. rigsem does not call NVML while the NVIDIA GPU
      is runtime-suspended: when every NVIDIA display device in `/sys/bus/pci/devices` (vendor
      `0x10de`, class `0x03xxxx`) is suspended, the adapter is listed from sysfs as
      `NVIDIA GPU 10DE:<device>` with its memory unknown. It stays the default; until a snapshot
      finds it awake and reads its name and memory through NVML, it is left out of the snapshot,
      so VRAM requests count as RAM (unless `vram.total_override_mb` is set). The state is checked
      just before each NVML use; a GPU that suspends right after that check can still be woken
      once. Verified on an RTX 4070 Laptop GPU (RTD3): `status`, `run`, `status --json` and
      `doctor` leave a suspended GPU suspended.
- **Game detection.** A running process whose `comm` (or, for names cut to 15 bytes, the file
  name of argv[0], also a Windows path under Wine or Proton) matches `gpu.game_processes`,
  case-insensitive, `.exe` ignored. Else, with `gpu.game_gpu_threshold_percent > 0`, the busiest
  process that is not in `exclude`, not rigsem and not the desktop (Xorg, Xwayland, KWin, GNOME
  Shell and other compositors) whose GPU busy share since the previous check reaches the
  threshold: per-process utilisation from NVML, or DRM fdinfo engine time on AMD and Intel (the
  first DRM check only takes the baseline).
- **Job::spawn.** `std::process::Command` (inherited stdio, cwd, env). Between `fork` and `exec`
  the child sets, when asked: nice +10 (`setpriority`; never below rigsem's own nice), I/O class
  best-effort level 7 (`ioprio_set`; the idle class could starve, and a rigsem already in the idle
  class keeps it), and with `cpu.reserve_threads` the highest-numbered allowed CPUs are left out
  of the child's affinity (`sched_setaffinity`; programs may widen it again). All are inherited by
  the tree. The I/O level only has an effect with the BFQ I/O scheduler; with none, mq-deadline or
  kyber (NVMe disks default to none) the job's disk I/O is not lowered. A `SIGCHLD` that rigsem
  inherited as ignored is reset to the default before the spawn, as on macOS. Failures are
  ignored (fail open); if the nice value did not stick, rigsem prints one warning line.
  `low_memory_priority` is ignored: the only per-process knob Linux offers an unprivileged
  process is `oom_score_adj`, which picks who gets killed, so it stays untouched.
  The child stays in rigsem's process group. The scheduler weighs nice only against processes in
  the same CPU group: with the cpu cgroup controller on (systemd's default) that is the cgroup the
  agent runs in, with autogroup and no controller it is the session. `doctor` says which.
- **systemd scope (`linux.systemd_scope`, off by default).** The job gets a transient scope of its
  own, `rigsem-<pid>-<start time>.scope` in `background.slice`, with `CPUWeight` and optionally
  `IOWeight` (`linux.cpu_weight`, `linux.io_weight`), so it yields to every other group in the
  user session and not only to its own. Only weights: no `CPUQuota`, `MemoryMax`, `MemoryHigh` or
  `TasksMax` beyond the manager's default. How:
  - The child blocks between `fork` and `exec` on a close-on-exec pipe (the gate), after sending
    its PID on a second pipe. A helper thread in rigsem calls the user manager's
    `StartTransientUnit` with `PIDs=[pid]`, `Slice`, the weights, `Description` and
    `CollectMode=inactive-or-failed` through `busctl --user` (part of systemd; no D-Bus library
    needed), waits until `/proc/<pid>/cgroup` shows the scope (at most 2 s) and opens the gate. The
    job's first instruction already runs in the scope and everything it starts inherits it. The
    child waits at the gate with `poll` against a `CLOCK_MONOTONIC` deadline: after 5 s it runs
    anyway, whatever busctl or D-Bus do, and rigsem does not wait for a helper that is still busy
    (the job counts as running without a scope; a late answer may still move it).
    `systemd-run --scope` was not used: it would sit between rigsem and the job until its `exec`,
    and when it cannot reach the bus it exits without running the job, with an exit code rigsem
    could not tell from the job's own.
  - The job stays rigsem's direct child in rigsem's process group, so exit code, Ctrl+C, tree
    sampling, `ProcId` and the queue work as without a scope. nice +10 and the I/O level still
    apply inside the scope.
  - The scope is not tied to rigsem (no `AddRef`, no controller): it stays while any process of the
    job lives, also after rigsem exits or is killed, and systemd removes it once it is empty. It is
    not tied to the agent's unit either: stopping that unit (`systemctl --user stop`, or systemd
    stopping an app's scope) kills the processes in its cgroup, and without the scope the job is
    one of them; with the scope the job survives.
  - Used only when PID 1 is the host's systemd (`/proc/1/cgroup` is exactly `0::/init.scope`; the
    PID the child sends is the one in rigsem's PID namespace, so in a private PID namespace that
    sees the host's cgroups and bus the user manager would move an unrelated process), rigsem runs
    under `user@<uid>.service` (its own cgroup path says so; a login session's `session-N.scope`
    from SSH or a text console does not count), a session bus is set
    (`DBUS_SESSION_BUS_ADDRESS` or `$XDG_RUNTIME_DIR/bus`), `busctl` is on `PATH`, and no cgroup
    from below `user@<uid>.service` down to rigsem's own, nor `background.slice`, has
    `memory.max`, `memory.high`, `memory.swap.max`, `cpu.max` or `io.max` set, or a non-empty
    `cpuset.cpus` or `cpuset.mems`: moving the job must neither take it out of a limit or cpuset
    (`systemd-run -p MemoryMax=4G -- rigsem run ...`) nor put it under one. `pids.max` does not
    count; every unit gets the manager's `DefaultTasksMax`.
    Otherwise the job silently starts as without the setting. If the call fails or the move does
    not show up in time, rigsem prints one warning line and the job starts with nice only.
  - systemd-oomd watches the user slices per cgroup; in its own scope a job is judged on its own
    instead of together with the agent's scope. rigsem sets nothing for oomd.
  - A weight needs its controller: when the cpu or io controller is not yet on under
    `user@<uid>.service`, the first scope makes systemd enable it on the way down to
    `background.slice`, and from then on the desktop's other groups are scheduled by weight too.
- **Job::sample.** The tree is found by parent PID in `/proc` from the root. Processes seen once
  stay tracked after they are reparented, so a daemonized grandchild is measured while it lives.
  Memory is the summed PSS of the live members (`/proc/<pid>/smaps_rollup`, so pages shared
  inside the tree count once; RSS from `statm` when smaps is unreadable), its running peak is
  `peak_commit_mb`. CPU time counts every member that ever lived (`utime + stime` and the reaped
  children's `cutime + cstime` from `/proc/<pid>/stat`) without counting a child twice once its
  parent has reaped it, and the root's `wait4` resource usage when it exited. With `with_gpu`:
  NVIDIA per-process memory from the compute and graphics process lists
  (`nvmlDeviceGetComputeRunningProcesses_v3`, `..GraphicsRunningProcesses_v3`) and per-process
  utilisation (`nvmlDeviceGetProcessUtilization`, busiest of SM, encoder and decoder); AMD and
  Intel from DRM fdinfo of the members' open `/dev/dri` files (`drm-resident-vram`, plus GTT on
  an integrated GPU; busiest `drm-engine-*` time over the wall time). Busy % is NaN when it
  cannot be measured.
- **Job::wait_timeout.** Non-blocking `wait4(WNOHANG)` every 20 ms. A normal exit gives its code,
  a death by signal gives 128 + signal.
- **resolve_program.** As on macOS: a name with a `/` is used as given, else `PATH` in order for a
  regular file with an execute bit.
- **ignore_ctrl_c.** As on macOS: `SIGINT` ignored in rigsem, reset to the default in the child
  unless rigsem itself started with it ignored.
- **doctor.** Checks: kernel and distribution, CPUs, RAM (and the cgroup limit when there is one),
  every GPU entry, NVML (driver version and whether per-process memory is readable; not queried
  while the NVIDIA GPU is runtime-suspended), how a job's GPU load is measured, process
  measurement, the priority settings and the I/O scheduler of the disk holding the current
  directory (the I/O priority needs BFQ; when the disk cannot be told, a note says so), and
  whether a systemd scope can be used (asking the user manager for its version). On a systemd
  desktop with `linux.systemd_scope` off it suggests turning it on, naming the CPU group nice
  ranks jobs in now (or, with no cpu controller on rigsem's path, that autogroup or plain nice
  decides). Never a failure. Two informational lines for the `[power]` rules: `thermal` (not
  supported on Linux, louder when `defer_on_thermal` is set) and `power` (power source, the system
  batteries and their charge, device batteries left out, the power profile and its source, and
  whether that counts as Low Power Mode).
- **Power state** (`src/platform/linux/power.rs`, only read while a `[power]` rule is on, filling
  `SystemSnapshot.power`; as on macOS, only the fields a rule needs). Battery and power source:
  `/sys/class/power_supply`. A `Battery` entry counts unless its `scope` is `Device` (a wireless
  mouse, keyboard or pad reports its own battery there, e.g. `hidpp_battery_0`) or `present` is 0.
  The machine is on AC power when a `Mains` or `USB` entry (not `Device`) has `online` 1; with
  none online, a battery `status` of `Discharging` means battery power, `Charging`, `Full` or `Not
  charging` AC power, and otherwise battery power when an external supply is listed at all (offline).
  Several batteries count together: summed `energy_now` over summed `energy_full` (or `charge_*`)
  when every battery has them, else the mean of `capacity`. Low Power Mode: power-profiles-daemon's
  `ActiveProfile` is `power-saver`, read with `busctl --system --auto-start=no get-property` (the
  current `org.freedesktop.UPower.PowerProfiles` name, then the older `net.hadess.PowerProfiles`;
  `busctl` as for the systemd scope, no D-Bus crate; `--auto-start=no` so asking never starts a
  stopped daemon; 1 s timeout). Without the daemon (not installed, not running, no `busctl`),
  `/sys/firmware/acpi/platform_profile` is `low-power`. The daemon wins when it answers: it may map
  power-saver onto a platform profile other than `low-power` (`quiet`, `cool`). A `busctl` run per
  snapshot (each `queue.poll_ms` while a job waits) is the cost of the rule while it is on.
  Thermal pressure is not read: Linux has no system-wide level like macOS's. The kernel reports
  temperatures and trip points per thermal zone (on many laptops only a `hot` or `critical` trip,
  e.g. 113 °C on the test machine), throttling by firmware (AMD SMU/STAPM, Intel PROCHOT and HWP)
  is not reported as a state, and Intel's `thermal_throttle` counters count events, not a level,
  and do not exist on AMD. Mapping temperatures onto moderate/heavy/trapping would invent
  thresholds per machine, so `thermal_level` stays None (never holds) and `doctor` says so.

## Ledger

SQLite at `Paths::db_file`, `journal_mode=WAL`, `busy_timeout=5000`, `synchronous=NORMAL`.
Schema version in `PRAGMA user_version`; migrations are forward-only. Tables (suggested):

- `tickets(id INTEGER PRIMARY KEY, owner_pid, owner_start, kind, command, request_json, session,
  state, enqueued_at, started_at, job_procs_json, usage_json, exclusive)`.
- `runs(id, kind, finished_at, record_json)` with an index on `(kind, finished_at DESC)`; keep the
  newest 50 runs per kind.
- `events(id, at, kind, ticket, message)`; keep the newest 200.

Liveness: a Waiting ticket is stale when its owner is dead. A Running ticket is stale when its
owner is dead and every `job_procs` entry is dead (an orphaned job keeps its lease while it runs).
`try_admit` runs `cleanup_stale` first, inside the same `BEGIN IMMEDIATE` transaction.

## Admission

`decide(candidate, queue, running, snap, game, cfg, now)`:

1. **Capacity** (`capacity`):
   - `ram_margin = total_ram * ram.margin_percent / 100`.
   - `ram_usable = total_ram - ram_margin`.
   - `unused_reserved_ram = Σ over running of max(0, request.ram - usage.ram)` (reserved but not
     yet used memory; Windows still counts it as available).
   - `ram_free_now = available_ram - ram_margin - unused_reserved_ram` (saturating at 0).
   - VRAM the same way with `dedicated_total`, `dedicated_used` and `vram.margin_percent`, when a
     discrete GPU exists. With no GPU or an integrated GPU, `vram_is_ram = true`: VRAM requests
     are added to the RAM request and VRAM checks are skipped.
   - `cpu_threads = floor(logical_cpus * cpu.oversubscribe)`, at least 1.
   - `heavy_slots = gpu.heavy_slots`.
2. **Fit.** The candidate fits when all hold:
   - Ledger: `Σ running.request.ram + req.ram <= ram_usable`; same for VRAM with
     `vram_usable`; `Σ running.request.cpu + req.cpu <= cpu_threads`; heavy GPU:
     `count(running heavy) < heavy_slots`.
   - Real: `req.ram <= ram_free_now`; `req.vram <= vram_free_now`.
   - Game: a heavy-GPU candidate does not fit while `game` is Some.
3. **Exclusive.** If the request alone exceeds a usable total (`req.ram > ram_usable`,
   `req.vram > vram_usable`, `req.cpu > cpu_threads`), it can never fit. Such a ticket is admitted
   with `exclusive = true` when `running` is empty (game rule still applies), and while an
   exclusive ticket runs nothing else is admitted.
4. **Order.** Strict FIFO with backfill: the candidate is admitted if it fits and either
   (a) it is the oldest waiting ticket, or (b) no older waiting ticket has waited longer than
   `queue.starvation_s` (younger jobs may jump older ones that do not fit yet, until an old one
   starves; then the queue holds for it). One exception: a starved older ticket does not hold a
   candidate that needs no GPU (`gpu != heavy` and `vram == 0`) when the older ticket's only
   blocking reasons are GPU rules: the heavy slot is busy and/or a game runs. An older ticket that
   is oversized (exclusive), waits behind an exclusive job, or is short of RAM, VRAM or CPU always
   holds the queue. Its reasons are computed with the same capacity and fit checks. Games are only
   detected for heavy-GPU candidates; for other candidates a heavy older ticket that fits
   everything else counts as waiting for a game when `gpu.defer_for_games` is on.
   Older jobs that fit go first: each wrapper decides on its own snapshot, so without this a
   younger job could start before an older one of the same size only because its snapshot showed
   a little more free memory. Before admitting the candidate, the older waiting tickets that
   would start right now (same snapshot, the capacity, fit, exclusive, idle, heavy-slot and game
   rules, and the starvation hold among themselves) are reserved virtually, in queue order. The
   candidate is admitted only if it still fits after those reservations; otherwise it waits with
   `queue: 1 older job fits first`. Older tickets that do not fit now (including oversized ones
   while anything runs, and heavy ones that wait for the slot or a game) reserve nothing, so
   backfill past them still works. Games are only detected for heavy-GPU candidates; for other
   candidates a heavy older ticket reserves nothing while `gpu.defer_for_games` is on. A starved
   older ticket gives the starvation reason above instead.
5. **Idle rule.** Memory held by programs outside rigsem must not make the queue wait forever.
   When no rigsem job runs, the candidate is the oldest waiting ticket and it has waited longer
   than `queue.idle_admit_s` (default 600; 0 disables), it is admitted even though the real
   checks (`req.ram <= ram_free_now`, `req.vram <= vram_free_now`) fail. The ledger, CPU,
   heavy-slot and game rules still apply; oversized tickets already start through the exclusive
   rule. The decision is `AdmitIdle`, and the runner prints
   `rigsem: started <kind> after 10m0s although only 3.1 GB RAM is free (memory held by programs
   outside rigsem)`.
6. **Power rules** (`power_hold`, opt-in `[power]`, read from `snap.power`; macOS and Linux, see
   their platform layers; Linux has no thermal level). Checked after the order rules and before anything can admit: while a rule
   holds, the candidate waits, whatever it needs and even if the idle rule would start it. The
   reasons are then only the power ones, `power: thermal pressure heavy` (level at or above
   `defer_on_thermal`), `power: on battery 18 % (below 20 %)` (on battery and charge below
   `min_battery_percent`; AC power never holds), `power: Low Power Mode is on`, and the position
   stays the candidate's. Running jobs are never touched, only new admissions wait. An unknown reading
   (Windows, a thermal level on Linux, unreadable key, no battery) never holds. Unlike a game, the hold applies to every job.
   There is no maximum wait, as for games; the reason is in the queue line and in `rigsem status`.
7. **Wait info.** Position (1-based among waiting tickets), total waiting, and one reason per
   blocking check, e.g. `RAM: needs 8.0 GB, 3.2 GB free`, `VRAM: needs 6.0 GB, 2.9 GB free`,
   `CPU: needs 8 threads, 4 free`, `GPU: heavy slot busy (python:train.py)`,
   `GPU: waiting while a game runs (GTA5.exe)`, `queue: 2 older jobs first`,
   `queue: 2 older jobs fit first`, `power: thermal pressure heavy`.

## Kinds

A kind names "the same job" across runs. `--kind` wins; otherwise `derive_kind`:

- Program = file stem of argv[0], lower-cased, without `.exe`/`.cmd`/`.bat`.
- Shell wrappers are unwrapped: `bash|sh -c <script>`, `cmd /c <script>`,
  `powershell|pwsh [-NoProfile] -Command <script>` → derive from the first heavy-looking simple
  command of the script (or its first simple command).
- Interpreters take the script file name: `python|python3|py|node|deno|bun|ruby|perl [flags]
  <file>` → `python:gen_level.py`; `python -m module` → `python:-m:module`; `uv run <x>`,
  `npx <x>`, `pnpm exec <x>` → `npx:<x>`.
- Tools with subcommands keep the subcommand words that are not flags and not paths, up to two:
  `cargo build --release` → `cargo:build`, `npm run build` → `npm:run:build`,
  `dotnet test x.sln` → `dotnet:test`, `ollama run llama3:8b` → `ollama:run:llama3:8b`
  (model names matter for ollama/llama-* tools: keep the first non-flag argument after the
  subcommand).
- Everything else → program name only (`ffmpeg`).
- Kinds are at most 80 characters, lowercase, whitespace replaced by `_`.

## Planning

`plan(kind, declared, history, cfg)` with history newest first, limited to `history.window`.

Unmeasured runs are left out first (`measured_almost_nothing`): a run of at least 60 s with a
peak RAM under 32 MiB, under 0.05 cores on average, a peak VRAM under 64 MiB and no measured GPU
use (mean utilisation under 5 %, or not measured). Such a run most likely did its work outside
the job: a program that left the job object, or a client whose server does the work. A Git Bash
or cmd.exe root alone is about 5-12 MiB. The rule reads only stored fields, so runs recorded
before it existed are covered without a migration. A job that really is that small for that
long loses only its learned plan: it keeps the declared values or the defaults, never a plan of
almost zero. The rest of this section talks about the remaining runs.

- `--override`: use declared values; missing ones fall back to history, then defaults.
  Source `override`.
- History present (≥ 1 run): `ram = p90(peak_ram_mb) * headroom`,
  `vram = p90(peak_vram_mb) * headroom` (0 when the p90 is below 64 MiB),
  `cpu = ceil(p90(avg_cores) * headroom)` clamped to 1..logical (use 1..=1024 here; the admission
  clamps exclusive), `gpu = Heavy if most runs were gpu_heavy, else Light if p90 vram > 0 or any
  avg_gpu_util >= 5, else None`. A run with `gpu_measured = false` votes with its `planned.gpu`
  instead (heavy counts as gpu_heavy, light or heavy as GPU use). p90 = sorted ascending, index
  `ceil(0.9 n) - 1`. Round MiB up to a multiple of 64. Source `history`. Declared values are
  ignored (measured beats guessed).
- No history, something declared: declared values; missing RAM → `defaults.ram_mb`, missing CPU
  → `defaults.cpu_threads`, missing VRAM → 0, missing GPU class → `Heavy` if VRAM > 0 else
  `None`. Source `declared`.
- Nothing: defaults. Source `default`.

## Run lifecycle (`rigsem run`)

1. Load config and paths; open the ledger; resolve the program (exit 127 with a clear message if
   not found); derive kind; plan.
2. Enqueue the ticket (owner = this process). Loop: `Probe::snapshot` (on macOS and Linux it also
   reads the power state when a `[power]` rule is on), game detection if enabled
   and the request is heavy GPU (exclude PIDs of running tickets), `try_admit`. On Waiting print
   once to stderr: `rigsem: queued <kind> (position 2 of 3): VRAM: needs 6.0 GB, 2.9 GB free`;
   then every `queue.notify_every_s` print `rigsem: still waiting (2m10s): <reasons>`. Sleep
   `queue.poll_ms`. If the wrapper gets an error while waiting, release the ticket and run the
   job anyway with a warning (fail open: rigsem must not make work impossible).
3. Admitted: if it waited, print `rigsem: started <kind> after 2m10s` (with the idle rule:
   `... although only 3.1 GB RAM is free (memory held by programs outside rigsem)`). `ignore_ctrl_c`;
   `Job::spawn` with `LaunchOptions { reserve_threads: cfg.cpu.reserve_threads, allow_breakaway:
   --allow-breakaway || cfg.windows.allow_breakaway, .. }`.
4. Sampling loop: `wait_timeout(sampling.interval_ms)`; on timeout `sample(with_gpu)` where
   with_gpu is true every `gpu_interval_ms` (and only when a GPU exists). Track peaks: working
   set, commit, VRAM dedicated and shared, peak cores = Δcpu_time / Δwall per window, GPU
   utilisation time-weighted mean. Every ~2 s `update_running(procs, usage)`.
5. Overuse: the first time a measured value exceeds its reservation by more than
   `warn_tolerance_percent` (RAM: working set vs ram_mb; VRAM: dedicated vs vram_mb; CPU: window
   cores vs cpu_threads * 1.5 to absorb bursts), print once per resource:
   `rigsem: warning: <kind> uses 6.1 GB RAM, reserved 4.0 GB (no action taken; recorded for next
   time)` and add an event. Spill: shared GPU memory above `spill_warn_mb` → one warning
   `... spilled 0.9 GB of VRAM into system RAM (runs slower)`.
6. Exit: final sample if possible, `release`, `record_run` (avg_cores = cpu_time / wall,
   gpu_heavy = avg_gpu_util >= heavy_threshold_percent, gpu_measured = at least one finite GPU
   sample, overuse flag), and unless `--quiet` or
   `output.summary = false` print one line:
   `rigsem: done <kind> in 42s (exit 0): RAM 2.3 GB, CPU 5.1 cores, VRAM 1.2 GB, GPU 71% heavy;
   reserved RAM 2.0 GB, CPU 4, VRAM 2.0 GB (from history)`. Omit GPU parts when unused. When the
   planner will not learn from the run (see Planning), print one more line, also with `--quiet`,
   and add it as an event: `rigsem: warning: <kind> measured almost nothing in 7m53s; not learned
   (its work may run outside the job)`.
7. Exit with the child's exit code. Errors before the child starts: exit 1 with
   `rigsem: error: ...` (except program not found: 127).

The ledger is opened per operation or kept open; either is fine, but never hold a write
transaction while sleeping.

## Commands

All read commands accept `--json`. Text output is compact (agents read it).

- `rigsem run [--kind K] [--ram SIZE] [--vram SIZE] [--cpu N] [--gpu none|light|heavy]
  [--override] [--session S] [--quiet] [--allow-breakaway] -- <program> [args...]`.
  `--allow-breakaway` (Windows, ignored elsewhere) allows breakaway for this job only (see
  Job::spawn).
- `rigsem status [--json]`: capacity line, running jobs (id, kind, age, reserved vs used, pid),
  waiting jobs (id, kind, waited, reasons), last 5 warnings. Example:
  ```
  rigsem: RAM 14.2 GB free of 31.6 (reserved 6.0) | VRAM 9.8 GB free of 15.9 (reserved 4.0) | CPU 8/12 reserved | heavy GPU 1/1
  running  #12 cargo:build       2m31s  RAM 2.1/2.4 GB  CPU 4  pid 1234
  waiting  #13 python:train.py   1m02s  VRAM: needs 8.0 GB, 5.1 GB free
  ```
  When nothing runs: `rigsem: idle | RAM 20.1 GB free of 31.6 | VRAM 14.2 GB free of 15.9 | CPU 12 threads`.
- `rigsem plan [run flags] -- <program> [args]`: kind, plan, source, and whether it would start
  now (with reasons), without running anything.
- `rigsem history [KIND] [--json]`: kinds with run counts; with KIND, its recent runs and the
  current plan. Runs the planner leaves out are marked `unmeasured` (JSON: `"unmeasured": true`).
- `rigsem forget KIND`: delete a kind's history.
- `rigsem doctor [--json]`: platform checks plus config path, db path writable, config valid,
  `rigsem` on PATH.
- `rigsem config path|show|init`: `init` writes the commented default config if none exists.
- `rigsem hook pretooluse|context`: Claude Code hook entry points (stdin JSON → stdout JSON).
- `rigsem --version`.

## Claude Code hook

Installed by the plugin (`hooks/hooks.json`). Verified 2026-11-28 with Claude Code: a PreToolUse
command hook can return `permissionDecision: "allow"` with `updatedInput` (the whole
`tool_input` with `command` replaced) and the tool runs the rewritten command; `additionalContext`
reaches the model. Hook input carries `session_id`, `tool_name`, `tool_input.command`, `cwd`,
`permission_mode`.

`rigsem hook pretooluse`:

- Ignore anything but `tool_name` `Bash` (if `hook.wrap_bash`) and `PowerShell` (if
  `hook.wrap_powershell`).
- Do nothing on systems other than Windows, macOS and Linux (no working `rigsem run` there).
- Do nothing if a simple command of the line runs `rigsem` itself (program file stem `rigsem`,
  also inside `bash -c` and similar wrappers; a path such as `C:\work\rigsem` elsewhere in the
  line does not count), the command matches `hook.ignore_patterns`, or it is not
  heavy. `is_heavy`: split the command into simple commands on `&&`, `||`, `;`, `|`, newlines
  (respecting quotes), strip leading `VAR=value` assignments and `sudo`/`time`/`env`, and test
  each pattern anchored at the start (`^(?:pattern)`) case-insensitively.
- Kind = `derive_kind_from_shell(command)`.
- Permission mode: rewriting with `allow` would skip the user's prompt for the whole command line
  (e.g. `cargo build && rm -rf x`). So the hook rewrites only when `permission_mode` is
  `bypassPermissions`. In every other mode it returns only `additionalContext` suggesting
  `rigsem run --kind <kind> -- <command>` and leaves the call and its permission flow untouched.
- Bash rewrite: `rigsem run --kind '<kind>' [--session '<session_id>'] -- "$BASH" -c ' <command>'`
  with single quotes escaped as `'\''`. The leading space stops Git Bash (MSYS) from converting a
  script that starts with `/` or `name=/path` into a Windows path. (`$BASH` is Git Bash's own path; the MSYS layer converts
  it to a Windows path for rigsem. Plain `bash` could resolve to WSL's bash.exe.) The job object
  allows no breakaway by default, so everything the script runs, `sh` shims such as pnpm's
  included, stays in the job and is measured (see Job::spawn).
- On macOS and Linux the Bash tool may run zsh, where `$BASH` is unset, so the shell word is
  `"${BASH:-$([ -n "${ZSH_VERSION-}" ] && echo zsh || echo sh)}"`: bash when the tool runs bash, zsh
  when it runs zsh, `sh` otherwise. The script is the same single-quoted `' <command>'`. Shell
  functions and aliases of the outer shell are not visible inside it, as on Windows.
- PowerShell rewrite: `& rigsem run --kind '<kind>' [--session '<id>'] -- (Get-Process -Id $PID).Path
  -NoProfile -NonInteractive -Command '<runner>'`, where the runner is
  `. ([scriptblock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('<b64>')) +
  [char]10 + '$rigsemOk = $?')); if ($rigsemOk) { exit 0 } elseif ($LASTEXITCODE) { exit $LASTEXITCODE }
  else { exit 1 }` (single quotes doubled inside the outer single-quoted string; `<b64>` is the
  base64 of the UTF-16LE command). The outer argument contains no double quotes, so Windows
  PowerShell 5.1 and PowerShell 7 pass it to rigsem identically. Not `-EncodedCommand`: it makes
  PowerShell write CLIXML error records to a redirected stderr. Exit code: `exit N` in the
  script wins; otherwise 0 when the last statement succeeded, else the native exit code when a
  program failed (plain `-Command` would report 1), else 1. `$?` is captured inside the script
  because it does not survive the scriptblock call.
- A rewritten command longer than 30000 characters is not used (Windows command lines end at
  32767): the hook returns nothing and the call runs unchanged.
- Output: `{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow",
  "updatedInput":{...original tool_input with command replaced...},"additionalContext":"rigsem:
  this command runs through rigsem (kind <kind>); it may wait in the queue while the PC is busy."}}`.
  Return `allow` only when rewriting (an unchanged call gets no output, so normal permission
  rules apply).
- Known limitation: the wrapped command runs in a child shell, so a `cd` inside it does not
  change the agent's working directory for later commands.

`rigsem hook context` (SessionStart, SubagentStart; only if `hook.session_context`): print
`{"hookSpecificOutput":{"hookEventName":"<event from input>","additionalContext":"<line>"}}`
with one line under 300 characters, e.g. `rigsem: heavy commands run through "rigsem run" (see the
rigsem skill). Now: 2 running, 1 waiting; RAM 12.3 GB free, VRAM 9.8 GB free.`

Both entry points: any error → print nothing, exit 0. This includes argument errors: when
parsing fails and the first argument is `hook` (for example a newer plugin calls a subcommand an
older exe lacks), rigsem exits 0 silently, because exit 2 from a PreToolUse hook blocks the tool
call. Target run time under 30 ms.

## Out of scope for 0.1

Other operating systems (the stub fails open: `rigsem run` runs the job as a plain child process
without a reservation, prints one warning line and exits with the child's code), an MCP server, killing or throttling of any kind, GPU clock
or power control, multi-GPU reservations (one adapter is managed), a GUI.
