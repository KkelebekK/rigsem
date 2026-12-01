# rigsem

**A local resource semaphore for AI coding agents on Windows, macOS and Linux.** Heavy jobs run through
`rigsem run`. Each job reserves CPU, RAM and VRAM, waits in a queue when the PC is full, runs at
Below Normal priority (nice +10 on macOS and Linux), and its real usage is measured and remembered for the next job of the same
kind.

rigsem is **soft**: it never kills, throttles or rejects a job. Overuse only produces a warning.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![CI](https://github.com/AAyberkU/rigsem/actions/workflows/ci.yml/badge.svg)](https://github.com/AAyberkU/rigsem/actions/workflows/ci.yml)

- [Why](#why)
- [How it works](#how-it-works)
- [Principles](#principles)
- [Install](#install)
- [Quick start](#quick-start)
- [Commands](#commands)
- [Configuration](#configuration)
- [Platform support](#platform-support)
- [FAQ](#faq)
- [Contributing](CONTRIBUTING.md) · [License](#license) · [Contact](#contact)

## Why

Run three coding agents on one PC and each starts a build, a test suite or a local model at the
same time. RAM runs out and Windows pages to disk. Two models fight for the same VRAM and the GPU
stalls. The desktop freezes, and the agents cannot see why.

Agents have no shared view of the machine. rigsem gives them one: a queue that all of them go
through, and a measured idea of what each kind of job really costs.

## How it works

```
agent / human ──> rigsem run [--ram 4G ...] -- <cmd>        one small wrapper process per job
                     │ plan: history, else your estimate, else defaults
                     │ take a ticket in the shared queue (SQLite, no daemon)
                     │ wait until CPU, RAM and VRAM fit      <- the only lever
                     │ start <cmd> at Below Normal priority
                     │ sample its process tree every second
                     └ exit: store peaks, print one summary line, return <cmd>'s exit code
```

All rigsem processes share one small database file. There is no resident service. A lease belongs
to a live process: if its owner dies, the next rigsem process cleans it up.

Typical output (stderr, short on purpose):

```
rigsem: queued python:train.py (position 1 of 1): VRAM: needs 8.0 GB, 5.1 GB free
rigsem: started python:train.py after 2m10s
rigsem: done python:train.py in 14m02s (exit 0): RAM 6.1 GB, CPU 2.0 cores, VRAM 7.4 GB, GPU 88% heavy; reserved RAM 7.3 GB, CPU 3, VRAM 8.9 GB (from history)
```

## Load test

Ryzen 5 7500F (12 threads), 32 GB RAM, RTX 5060 Ti 16 GB, Windows 11. The same load ran twice for
about 70 seconds: a CPU burner on all 12 threads, a job holding 10 GB of RAM and a CUDA job holding
4 GB of VRAM at full GPU use. A probe at Normal priority measured how late a 5 ms sleep woke up.
In the rigsem run, two more jobs were submitted: a second heavy GPU job and a 12 GB RAM job. Both
waited in the queue, then started on their own when room came free.

| | Idle PC | Without rigsem | With rigsem |
| --- | --- | --- | --- |
| Median wake-up delay | 0.2 ms | 5.2 ms | 0.1 ms |
| 99th percentile | 1.4 ms | 42.6 ms | 3.4 ms |
| Worst case | 4.7 ms | 74 ms | 31 ms |
| Stalls over 50 ms | 0 | 9 | 0 |
| User's rating (typing in a terminal, opening a new terminal, browser, chat app) | | 2-3 out of 5 | 5 out of 5 |

Without rigsem the browser kept working, but typing in a terminal lagged and a new terminal took
seconds to open. With rigsem nothing lagged.

Linux: Ryzen 7 7840HS (16 threads), 15 GB RAM, RTX 4070 Laptop, CachyOS (kernel 7.3, its default
scheduler and `ananicy-cpp`, which runs KWin at real-time priority). About 70 seconds: all 16 threads
busy, a 3.5 GB RAM holder and a CUDA job holding 2 GB of VRAM at full GPU use. The probe (5 ms sleep,
nice 0) ran as a user service in `app.slice`, like a desktop app. The three load runs went in random
order.

| | Idle PC | Without rigsem | rigsem, `systemd_scope` off | rigsem, `systemd_scope` on |
| --- | --- | --- | --- | --- |
| Median wake-up delay | 0.06 ms | 0.06 ms | 0.06 ms | 0.06 ms |
| 99th percentile | 0.10 ms | 1.38 ms | 1.09 ms | 1.04 ms |
| Worst case | 0.44 ms | 12.9 ms | 6.8 ms | 3.6 ms |
| Stalls over 50 ms | 0 | 0 | 0 | 0 |

The test is `python3 docs/research/load_test.py` (see its header).

## Principles

1. **Soft.** Never kill, suspend, cap or refuse a job. Waiting in the queue is the only lever.
2. **Never reject.** A request larger than the machine runs alone instead of waiting forever.
3. **Learn.** Plans come from measured history first, your estimate second, safe defaults last.
4. **Cheap.** One static exe, no daemon, zero idle cost. A running job costs one wrapper process
   that samples once a second.
5. **Fail open.** If rigsem cannot work, the job runs anyway. The Claude Code hook never blocks a
   tool call because rigsem failed.
6. **Short output.** Agents pay for every token, so every line is one fact.

## Install

Requires Windows 10 or 11 on x64 (ARM64 builds are published too), macOS on Apple Silicon, or Linux.

**Windows: release exe (recommended).** In PowerShell, no admin needed:

```powershell
irm https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.ps1 | iex
```

It downloads the latest release, checks its SHA-256, puts `rigsem.exe` in
`%LOCALAPPDATA%\Programs\rigsem` and adds that folder to your user `PATH`. Open a new terminal,
then run `rigsem doctor`.

**macOS and Linux: release binary (recommended).** In a terminal, no sudo needed:

```
curl -fsSL https://raw.githubusercontent.com/AAyberkU/rigsem/main/install.sh | sh
```

It downloads the latest release, checks its SHA-256, and puts `rigsem` in `~/.local/bin`. If that
folder is not on your `PATH`, it prints the line to add to your shell startup file; it never edits
one. The macOS release is built for Apple Silicon (`aarch64-apple-darwin`); an Intel build is published
too, untested. The Linux release is built for x86_64 and aarch64 against glibc 2.35 (Ubuntu 22.04,
Debian 12, Fedora 36 and newer); on musl systems (Alpine) or older glibc the script says so and
points to `cargo install`. A static musl build is not offered because it could not load NVIDIA's
NVML library. The aarch64 Linux build is untested. Then run `rigsem doctor`.

**From crates.io** (Windows, macOS and Linux):

```
cargo install rigsem
```

**Claude Code plugin** (adds the skill and the hook; needs `rigsem` on `PATH`):

```
/plugin marketplace add AAyberkU/rigsem
/plugin install rigsem@rigsem
```

**Let your agent do it.** Tell it: `install https://github.com/AAyberkU/rigsem`. It follows
[INSTALL.md](INSTALL.md).

## Quick start

**Agents.** With the Claude Code plugin, known heavy commands (`cargo build`, `pytest`, `ffmpeg`,
`ollama run`, ...) are wrapped automatically in bypass-permissions mode. In other permission modes
the hook never changes or approves a command; it only tells the agent to use `rigsem run`. For other agents (Codex, Cursor, Kilo, OpenCode),
paste [docs/AGENTS-SNIPPET.md](docs/AGENTS-SNIPPET.md) into `AGENTS.md`, `CLAUDE.md` or
`.cursorrules`. The agent then runs:

```powershell
rigsem run -- cargo build --release
rigsem run --ram 8G --vram 6G --gpu heavy -- python train.py     # first run: give an estimate
rigsem run --kind video-encode -- ffmpeg -i in.mp4 out.mp4        # stable name for varying arguments
```

**Humans.**

```powershell
rigsem status     # what is running, what waits, how much is free
rigsem doctor     # check your setup
```

Example `rigsem status`:

```
rigsem: RAM 14.2 GB free of 31.6 (reserved 6.0) | VRAM 9.8 GB free of 15.9 (reserved 4.0) | CPU 8/12 reserved | heavy GPU 1/1
running  #12 cargo:build       2m31s  RAM 2.1/2.4 GB  CPU 4  pid 1234
waiting  #13 python:train.py   1m02s  VRAM: needs 8.0 GB, 5.1 GB free
```

## Commands

| Command | Purpose |
| --- | --- |
| `rigsem run [--kind K] [--ram SIZE] [--vram SIZE] [--cpu N] [--gpu none\|light\|heavy] [--override] [--session S] [--quiet] [--allow-breakaway] -- <program> [args...]` | Reserve, wait if needed, run, measure. Exits with the job's exit code. `--allow-breakaway` (Windows): only for a program that fails with "access denied" because it starts children outside the job; those children may go unmeasured. |
| `rigsem status [--json]` | Capacity, running jobs, waiting jobs, last 5 warnings. |
| `rigsem plan [run flags] -- <program> [args...]` | Show the kind, the reservation, its source, and whether it would start now. Runs nothing. |
| `rigsem history [KIND] [--json]` | Kinds with run counts; with `KIND`, its recent runs and current plan. |
| `rigsem forget KIND` | Delete a kind's history. |
| `rigsem doctor [--json]` | Platform checks, config path, database path, `PATH`. |
| `rigsem config path\|show\|init` | Locate, print or create the config file. |
| `rigsem hook pretooluse\|context` | Claude Code hook entry points (stdin JSON, stdout JSON). |
| `rigsem --version` | Print the version. |

Sizes are written like `512M` or `8G`. Read commands accept `--json`.

How a reservation is chosen, in order: measured history (90th-percentile peak of the last 10 runs
times 1.2), then your `--ram` / `--vram` / `--cpu` / `--gpu` estimate, then the configured
defaults (1 GB RAM, 1 thread). `--override` uses your numbers even when history exists. A run of
a minute or more that measured almost nothing (under 32 MB RAM, under 0.05 cores, no GPU use) is
not learned: its work most likely ran outside the job. rigsem prints a warning, and `rigsem
history` marks the run `unmeasured`.

How a job is admitted: it must fit both the ledger (the sum of reservations) and the real free
memory, and a heavy GPU job needs a free heavy slot (default 1). The queue is FIFO with backfill:
a smaller job may pass an older one that does not fit yet, until that older job has waited 5
minutes. Then the queue holds for it (a job that needs no GPU still passes an older job that only
waits for the heavy GPU slot or for a game). When no rigsem job runs and the oldest job has waited
10 minutes, it starts even if programs outside rigsem hold the RAM or VRAM it reserved, so the
queue never waits forever for memory rigsem does not manage.

On a Mac or a Linux laptop you can also let the queue wait while the machine is not in shape for
heavy work: on a low battery, in Low Power Mode (on Linux the power-saver profile) or, on a Mac,
under thermal pressure (`[power]`, off by default). Only new jobs
wait, with the reason in the queue line; running jobs are never touched.

## Configuration

rigsem works with no config. To change anything, run `rigsem config init` and edit the file
(`%APPDATA%\rigsem\config.toml`). Common settings:

```toml
[ram]
margin_percent = 5.0        # RAM that jobs never take

[gpu]
heavy_slots = 1             # heavy GPU jobs at once
defer_for_games = true      # hold heavy GPU jobs while a game runs
game_processes = ["GTA5.exe"]

[power]                     # macOS and Linux, all off by default
defer_on_thermal = "heavy"  # new jobs wait while the Mac is thermally throttled (macOS only)
min_battery_percent = 20    # ... and while on battery below this charge

[hook]
extra_patterns = ['mytool\s+bake\b']   # more commands for the hook to wrap
```

Every key, its default and an example: [docs/CONFIG.md](docs/CONFIG.md). Unknown keys are
rejected, so typos show up.

## Platform support

| Platform | Status |
| --- | --- |
| Windows 10 / 11, x64 | Supported. Developed and tested on NVIDIA. |
| Windows 11 ARM64 | Built in releases, untested. |
| AMD and Intel GPUs | Supported through vendor-neutral Windows counters (DXGI and PDH). **Untested. Help wanted.** |
| macOS, Apple Silicon | Supported (built and tested on an M-series Mac). RAM and CPU are measured, jobs run at nice +10 with the utility I/O policy, and the GPU counts as integrated unified memory: VRAM requests are charged to RAM. GPU memory comes from IOKit (no root) and a job's GPU % is its own: GPU time per process from the accelerator's user clients, so a video or game running next to a CPU-only job does not make the job look GPU heavy. The driver updates that time in chunks of a few seconds, so a very short job can end before any of its GPU time is counted: it is recorded as unmeasured, not as 0%. A run without a GPU measurement (very short, or a Mac without such clients) keeps the GPU class it was planned with instead of teaching a new one. Available RAM counts only memory macOS can free without compressing or swapping. `gpu.game_gpu_threshold_percent` uses the same per-process GPU time. |
| macOS, Intel | Builds, **untested**. No GPU entry; VRAM requests are charged to RAM. |
| Integrated GPUs / APUs | VRAM requests are counted as RAM (the GPU uses system memory). |
| Linux, x64 | Supported (tested on CachyOS, kernel 7.3, with an NVIDIA RTX 4070 Laptop GPU and an AMD 780M APU). RAM from `MemAvailable`, lowered to rigsem's cgroup memory limit when there is one; per-job memory is PSS, so pages shared inside the tree count once. Jobs run at nice +10 with best-effort I/O level 7 (the I/O level only has an effect with the BFQ I/O scheduler; NVMe disks default to none, `rigsem doctor` shows yours), and `cpu.reserve_threads` works. On a systemd desktop, `linux.systemd_scope = true` (off by default) starts each job in its own systemd user scope in `background.slice` with a low `CPUWeight` and `IOWeight`, so it yields to the whole desktop and not only to the agent's own CPU group; where no systemd user manager is reachable (servers, containers, WSL, SSH) jobs silently keep plain nice. NVIDIA through NVML (loaded at run time, no root): VRAM and GPU % per process. AMD and Intel through DRM sysfs and fdinfo (per-process GPU use needs a kernel and driver that report DRM fdinfo statistics). rigsem does not call NVML while the NVIDIA GPU is runtime-suspended, so it does not wake a sleeping laptop dGPU; its VRAM is unknown until the GPU is awake, and VRAM requests count as RAM meanwhile (verified on an RTX 4070 Laptop GPU). `[power]`: battery and power source from `/sys/class/power_supply` (a wireless mouse's battery does not count), Low Power Mode is the power-saver profile of power-profiles-daemon or the ACPI `low-power` platform profile; `defer_on_thermal` is ignored (Linux has no system-wide thermal pressure level). |
| Other systems | Not yet: `rigsem run` runs the job without a reservation (one warning line) and exits with its exit code; the hook does nothing. Contributions welcome: see [CONTRIBUTING.md](CONTRIBUTING.md). |

If you have an AMD or Intel GPU, please run `rigsem doctor` and open a
[platform report](https://github.com/AAyberkU/rigsem/issues/new?template=platform_support.yml).

## FAQ

**Does it kill my jobs?** No. rigsem never kills, suspends, throttles or refuses a job. A job that
uses more than it reserved only gets a warning, and the next run reserves the measured amount.

**What does it cost?** No background service. While a job runs, one wrapper process polls once a
second. Measured on a Ryzen 5 7500F with an RTX 5060 Ti (release build): the wrapper uses about
7 MB of private memory (16 MB working set) and about 0.5% of one CPU thread while sampling, GPU
counters included. The hook adds about 15-25 ms to a shell command; starting a job adds about
0.2 s. The exe is about 3 MB.

**Why not a CPU cap?** A cap makes a job slower even when the PC is idle. Below Normal priority
already lets your own apps win when they need the CPU, and costs nothing when they do not. You can
still keep threads free with `cpu.reserve_threads`.

**Why only one heavy GPU job at a time?** Two jobs that both keep the GPU busy usually finish
later than the same two run one after the other, and they can fight over VRAM and spill into system
RAM. Light GPU jobs (small models, idle VRAM holders) run alongside. Raise `gpu.heavy_slots` if
you disagree.

**What if rigsem breaks?** It fails open. If the queue cannot be used, the job runs anyway with a
warning. If the Claude Code hook errors, the command runs unchanged.

**What about jobs started outside rigsem?** They are not queued, but rigsem sees their memory use
in its measurements of free RAM and VRAM, and can hold heavy GPU jobs while a game runs. If only
such memory keeps the oldest job waiting while no rigsem job runs, it starts after
`queue.idle_admit_s` (10 minutes) with a note.

**Does it send data anywhere?** No. It has no network code and no telemetry. The database and
config stay on your PC.

## License

[MIT](LICENSE). Copyright (c) 2026 AAyberk.

## Contact

Questions, bugs and ideas: [GitHub issues](https://github.com/AAyberkU/rigsem/issues) or
[aayberkuzun@gmail.com](mailto:aayberkuzun@gmail.com). Security reports: see
[SECURITY.md](SECURITY.md).
