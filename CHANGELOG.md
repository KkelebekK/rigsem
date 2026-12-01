# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/). Until 1.0, command output, flags and the config format
may change between minor versions; every such change is listed here.

## [Unreleased]

### Added

- macOS: opt-in `[power]` rules hold new jobs in the queue while the Mac is not in shape for heavy
  work: `defer_on_thermal` (`"moderate"`, `"heavy"` or `"trapping"` thermal pressure),
  `min_battery_percent` (on battery below this charge) and `defer_in_low_power_mode`. The queue line
  and `rigsem status` (also `--json`) say why, e.g. `power: thermal pressure heavy`. Running jobs are
  never touched, an unreadable value never holds a job, and nothing is read or held unless a rule
  is on. Read without Objective-C: libSystem notify keys and IOKit power sources. `rigsem doctor`
  reports the thermal level, power source, battery charge and Low Power Mode. Windows ignores the
  keys.
- Linux: the `[power]` rules `min_battery_percent` and `defer_in_low_power_mode` work too. The
  battery and power source come from `/sys/class/power_supply` (device batteries such as a wireless
  mouse's do not count), Low Power Mode is the `power-saver` profile of power-profiles-daemon (read
  with `busctl`, a stopped daemon is not started) or, without it, the ACPI platform profile
  `low-power`. `defer_on_thermal` is ignored: Linux has no system-wide thermal pressure level, and
  `rigsem doctor` says so in its `thermal` line; its `power` line shows the readings.

## [0.3.1] - 2026-11-30

Windows measurement fix: Git Bash jobs stay in the job object (#10).

### Fixed

- Windows: jobs run through Git Bash measured almost nothing. The job object allowed breakaway,
  so Git Bash (MSYS) started every program it ran outside the job. With
  `"$BASH" -c "pnpm ... > log 2>&1"` (also `&`, `|`, `;`, `cd x && ...`, and the hook's own Bash
  rewrite) bash forks and the forked child's `sh` shim and everything below it ran unseen:
  about 10 MB and 0.00 cores for runs of minutes, learned as plans of 0.1 GB and 1 CPU that
  replaced the agent's estimate. Job objects no longer allow breakaway, so the whole tree stays
  in the job and is measured.
- A run of a minute or more that measured almost nothing (under 32 MiB RAM, under 0.05 cores on
  average, no VRAM or GPU use) no longer shapes its kind's plan; the plan falls back to the
  declared values or the defaults. This also covers such runs already in the history. rigsem
  prints `rigsem: warning: <kind> measured almost nothing in <time>; not learned (its work may
  run outside the job)` at the end of such a run (also with `--quiet`), and `rigsem history`
  marks it `unmeasured` (`"unmeasured": true` in JSON).

### Added

- Windows: `[windows] allow_breakaway` (default `false`) and `rigsem run --allow-breakaway` (one
  job) bring back breakaway for a program that always starts children with
  `CREATE_BREAKAWAY_FROM_JOB` and now fails with "access denied". Those children are followed by
  the descendant tracking, and Git Bash again runs everything outside the job.

## [0.3.0] - 2026-11-29

Linux support by @KkelebekK (#6, #8, #9), with testing and Windows test fixes by @Bilaxten (#7).

### Added

- Linux support by @KkelebekK in #6 (x64, tested on CachyOS with NVIDIA and an AMD APU): RAM from `MemAvailable`, capped
  by rigsem's cgroup v2 memory limit (also inside a container with its own cgroup namespace);
  process-tree sampling from `/proc` by PID plus start time, with PSS memory; nice +10, best-effort
  I/O level 7 (only effective with the BFQ I/O scheduler; `rigsem doctor` names the scheduler) and
  `cpu.reserve_threads` through the child's affinity; Ctrl+C passthrough; NVIDIA VRAM and GPU % per
  process through NVML (loaded at run time, no build dependency; one session is kept open when the
  GPU has runtime power management off); AMD (named from sysfs or libdrm's `amdgpu.ids`) and Intel
  through DRM sysfs and fdinfo; rigsem does not call NVML while the NVIDIA GPU is runtime-suspended,
  so it does not wake a sleeping laptop dGPU (its VRAM is unknown meanwhile; verified on an RTX 4070 Laptop GPU); game detection by name (Wine and Proton `.exe` names too) or per-process GPU use;
  the Claude Code hook. `low_memory_priority` has no Linux equivalent and is ignored. CI runs fmt,
  clippy and tests on `ubuntu-latest`.
- Linux release archives (`x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu`), built against
  glibc 2.35 on Ubuntu 22.04 runners (a static musl binary could not load NVML); the release job
  fails if the binary needs a newer glibc. `install.sh` installs them on Linux and stops with a
  `cargo install rigsem` hint on musl or glibc older than 2.35; it prints the `PATH` hint for
  `~/.bashrc` on Linux and for fish.

- Linux: `[linux] systemd_scope` (off by default) starts each job in its own transient systemd user
  scope in `background.slice` with `CPUWeight=10` and `IOWeight=10` (`linux.cpu_weight`,
  `linux.io_weight`), so the job yields to the whole desktop and not only to the agent's own CPU
  group. Only weights, no quota or memory limit; the job stays rigsem's child, so exit code,
  Ctrl+C, measurement and the queue are unchanged, and it outlives rigsem like before. The job
  waits at most 5 s for the user manager, then starts anyway. Without a reachable systemd user
  manager (servers, containers, WSL, SSH), in a PID namespace of its own, or when rigsem runs
  under a memory, CPU, I/O or cpuset limit the job would leave, jobs silently keep plain nice.
  `rigsem doctor` reports it and suggests it on a systemd desktop. `docs/research/load_test.py`
  runs the Linux load test.

### Fixed

- macOS: a job's exit code is kept when rigsem was started with `SIGCHLD` ignored (the ignored
  signal is reset to the default before the job starts).
- Windows tests no longer assume the maintainer's GPU or that Git's `usr/bin` is on `PATH`, and the
  process-tree sampling test has a longer window.
- Two end-to-end tests no longer depend on how much RAM is free or on a fast first queue poll.

## [0.2.1] - 2026-11-29

macOS release archives and installer by @Bilaxten in #5.

### Added

- macOS release archives (`rigsem-aarch64-apple-darwin.tar.gz`, and an untested
  `rigsem-x86_64-apple-darwin.tar.gz`, each with a `.sha256` file) and `install.sh`, a `curl | sh`
  installer that checks the SHA-256 and installs `rigsem` into `~/.local/bin`.

### Fixed

- `install.ps1` upgrades while a job is running (the running `rigsem.exe` is moved aside), and
  hashes and unzips with .NET so it also works when started from another PowerShell version.

## [0.2.0] - 2026-11-29

macOS support, contributed by @Bilaxten in #4.

### Added

- macOS support (Apple Silicon tested, Intel untested): RAM and CPU measurement, process-tree
  sampling by PID plus start time, nice +10 and the utility I/O policy, Ctrl+C passthrough, and the
  Claude Code hook (zsh, bash and sh). The Apple GPU is an integrated adapter: VRAM requests count
  as RAM. Available RAM counts only what macOS can free without compressing or swapping (free +
  purgeable + file cache, minus recent swap growth, capped by `kern.memorystatus_level`);
  `ram.margin_percent` applies as on Windows. A job's GPU % is its own GPU time per process, read
  from the accelerator's IOKit user clients without root, so a video or game next to a CPU-only
  job does not make it `gpu heavy`; `gpu.game_gpu_threshold_percent` uses the same counters. There
  is no thread reservation (`cpu.reserve_threads`). CI runs fmt, clippy and tests on
  `macos-latest`.
- Run history records whether a run's GPU load was measured (`gpu_measured`). A run without a GPU
  measurement (a very short job, or a Mac without per-process GPU counters) keeps the GPU class it
  was planned with instead of teaching None. Older records count as measured.

### Fixed

- Queue order near a capacity limit: a younger job no longer starts before an older job that
  fits right now only because its own snapshot showed a little more free memory. Older jobs that
  would start are reserved first, in queue order; the younger job waits with
  `queue: 1 older job fits first`. Backfill past older jobs that do not fit is unchanged.

## [0.1.0] - 2026-11-28

First release.

### Added

- `rigsem run`: reserve CPU threads, RAM and VRAM, wait in a queue when the machine is full, run
  the job at Below Normal CPU, low memory and low I/O priority, and print one summary line.
- Learning planner: reservations come from the 90th-percentile peak of the last runs of the same
  kind (times 1.2), then from `--ram`, `--vram`, `--cpu`, `--gpu` estimates, then from defaults.
- Soft by design: jobs are never killed, suspended, throttled or rejected. Overuse and VRAM spill
  only print warnings. A request larger than the machine runs alone.
- Queue: FIFO with backfill and a starvation limit, a heavy GPU slot (default 1), and optional
  holding of heavy GPU jobs while a game runs. A starved job holds younger ones unless it waits
  only for the GPU (heavy slot or game) and the younger job needs no GPU.
- `queue.idle_admit_s` (default 600): when no rigsem job runs, the oldest job starts after this
  long even if programs outside rigsem hold the RAM or VRAM it reserved, with a one-line note.
  `rigsem plan --json` reports it as `idle_admit`.
- Ctrl+C and Ctrl+Break reach the job, which decides for itself; rigsem keeps waiting, records
  the run and exits with the job's exit code.
- Job objects allow breakaway (not silent breakaway), so programs that start children with
  `CREATE_BREAKAWAY_FROM_JOB` still work; those children are followed by descendant tracking.
- Shared SQLite ledger with liveness checks, so there is no daemon and no stale lock.
- Commands: `status`, `plan`, `history`, `forget`, `doctor`, `config path|show|init`, and `--json`
  output for read commands.
- Windows platform layer: job objects, Direct3D (DXGI) adapter discovery, GPU memory and engine
  counters (vendor-neutral, so AMD and Intel GPUs are expected to work), integrated-GPU handling.
- Claude Code plugin: `rigsem` skill, `PreToolUse` hook that wraps known heavy Bash and
  PowerShell commands in bypass-permissions mode (and only suggests `rigsem run` in other modes), and `SessionStart` / `SubagentStart` hooks that add a one-line load summary.
  PowerShell commands run through `-Command` with the script in base64, so errors stay readable
  text and native exit codes come back. Commands that would grow beyond 30000 characters, and
  commands that already run `rigsem`, are left unchanged. `rigsem hook ...` exits 0 even on
  argument errors, so a newer plugin never blocks a tool call.
- `install.ps1` (keeps `%VAR%` entries of the user `PATH` and announces the change), release
  builds for x86_64 and aarch64 Windows, CI. Minimum Rust version 1.88.
- `rigsem doctor` skips the per-process GPU counter check when there is no GPU.
- Stub platform module for other operating systems: `rigsem run` runs the job without a
  reservation and exits with its exit code; the hook does nothing.
