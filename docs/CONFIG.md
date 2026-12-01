# Configuration

rigsem works with no config file. Every key has a default. Unknown keys are rejected, so a typo
shows up as an error (`rigsem doctor` reports it).

## Where files live

| File | Windows | macOS, Linux and elsewhere |
| --- | --- | --- |
| Config | `%APPDATA%\rigsem\config.toml` | `$XDG_CONFIG_HOME/rigsem/config.toml` (or `~/.config/...`) |
| Database | `%LOCALAPPDATA%\rigsem\rigsem.db` | `$XDG_DATA_HOME/rigsem/rigsem.db` (or `~/.local/share/...`) |

macOS and Linux have no separate path: they use the XDG-style paths of the "elsewhere" column, so by default
`~/.config/rigsem/config.toml` and `~/.local/share/rigsem/rigsem.db`.

Set `RIGSEM_HOME` to put both files in one directory (`config.toml` and `rigsem.db`). This is
useful for tests or a portable setup. It takes precedence over everything else.

```powershell
rigsem config path     # where the config file is (or would be)
rigsem config show     # the effective config
rigsem config init     # write the default config if none exists
```

Memory values are in MiB (`_mb`). CPU values are logical threads.

## `[ram]`

| Key | Default | Meaning |
| --- | --- | --- |
| `margin_percent` | `5.0` | Share of total RAM that jobs may never take. Your breathing room. |
| `total_override_mb` | unset | Pretend the machine has this much RAM. Use it to cap rigsem below the real amount, or for tests. |

## `[vram]`

| Key | Default | Meaning |
| --- | --- | --- |
| `margin_percent` | `5.0` | Share of dedicated VRAM that jobs may never take (desktop, browser, games). |
| `total_override_mb` | unset | Pretend the GPU has this much VRAM. |
| `adapter` | unset | Pick the GPU whose name contains this text (case-insensitive). Default: the discrete adapter with the most dedicated memory. |

With no GPU, or an integrated one, VRAM requests are added to the RAM request.

## `[cpu]`

| Key | Default | Meaning |
| --- | --- | --- |
| `oversubscribe` | `1.0` | Jobs may reserve up to `logical CPUs * oversubscribe` threads in total. Use `1.5` to allow more parallel work than cores. |
| `reserve_threads` | `0` | Keep this many of the highest-numbered logical threads out of every job's affinity. `0` lets jobs use every thread (they already run at Below Normal). No effect on macOS, which has no thread affinity. On Linux it sets the job's starting affinity (`sched_setaffinity`); programs in the job may widen it again. |

## `[gpu]`

| Key | Default | Meaning |
| --- | --- | --- |
| `heavy_slots` | `1` | How many heavy GPU jobs may run at once. |
| `heavy_threshold_percent` | `60.0` | A kind whose measured mean GPU utilisation reaches this counts as heavy. |
| `defer_for_games` | `false` | Hold heavy GPU jobs in the queue while a game runs. |
| `game_processes` | `[]` | Process names that count as a running game, for example `["GTA5.exe", "eldenring.exe"]`. On macOS use the process name (`.exe` is ignored), for example `["Cyberpunk2077"]`. On Linux the process name or, for Wine and Proton games, the `.exe` name (both case-insensitive). |
| `game_gpu_threshold_percent` | `40.0` | Also treat any non-rigsem process whose 3D-engine use reaches this as a game. `0` turns this detection off. Only used when `defer_for_games` is on. On macOS the process's GPU time (IOKit, per process) over a window of at least 5 s is used (the driver counts GPU time in chunks of a few seconds); the first check only takes a baseline, so a game is found by GPU time at the earliest after 5 s, and the window server never counts. On Linux the per-process GPU busy share from NVML (NVIDIA) or DRM fdinfo engine time (AMD, Intel; first check is a baseline); the X server and compositors never count. |

## `[defaults]`

The reservation for a job with no history and no estimate.

| Key | Default | Meaning |
| --- | --- | --- |
| `ram_mb` | `1024` | RAM to reserve. |
| `cpu_threads` | `1` | CPU threads to reserve. |

## `[history]`

| Key | Default | Meaning |
| --- | --- | --- |
| `window` | `10` | How many recent runs of a kind the planner looks at. |
| `headroom` | `1.2` | Plans reserve the 90th-percentile peak times this factor. |

## `[queue]`

| Key | Default | Meaning |
| --- | --- | --- |
| `poll_ms` | `1000` | How often a waiting job re-checks the queue. |
| `starvation_s` | `300` | After the oldest waiting job has waited this long, younger jobs may no longer pass it. |
| `notify_every_s` | `60` | While waiting, print a progress line this often. `0` prints only the first line. |
| `idle_admit_s` | `600` | When no rigsem job runs and the oldest waiting job has waited this long, start it even though the machine reports less free RAM or VRAM than it reserved (memory held by programs outside rigsem). The CPU, heavy-GPU-slot and game rules still apply. The job prints a note when it starts this way. `0` disables. |

## `[sampling]`

| Key | Default | Meaning |
| --- | --- | --- |
| `interval_ms` | `1000` | How often a running job is measured. |
| `gpu_interval_ms` | `2000` | GPU counters cost more, so they are read less often. |
| `warn_tolerance_percent` | `10.0` | Usage above the reservation by more than this share triggers a warning. |
| `spill_warn_mb` | `256` | Shared GPU memory (spill into system RAM) above this triggers a warning. |

## `[hook]`

Controls the Claude Code hook (`rigsem hook pretooluse`).

| Key | Default | Meaning |
| --- | --- | --- |
| `patterns` | built-in list | Regexes for heavy commands. Each is matched case-insensitively at the start of one simple command (text between `&&`, `\|\|`, `;`, `\|` and newlines), after optional `VAR=value`, `sudo`, `time` and `env`. Setting this replaces the built-in list. |
| `extra_patterns` | `[]` | Added to `patterns` without replacing the defaults. Use this one. |
| `ignore_patterns` | `[]` | Commands matching any of these are never wrapped. |
| `wrap_bash` | `true` | Wrap commands of the Bash tool. |
| `wrap_powershell` | `true` | Wrap commands of the PowerShell tool. |
| `session_context` | `true` | Add a one-line state summary at session and subagent start. |

The built-in list covers `cargo`, `msbuild`, `dotnet`, `cmake --build`, `ninja`/`make`, `npm`/`pnpm`/
`yarn`/`bun` build and test, `tsc`/`vite`/`webpack`, `gradle`/`mvn`, `go build|test`, `pytest`,
Python scripts named like `train`, `generate` or `render`, `ollama`, `llama-*`, `whisper`,
`ffmpeg`, Godot, Unity and Unreal batch modes, Blender background mode and `docker build`. See
`rigsem config show` for the exact list.

## `[output]`

| Key | Default | Meaning |
| --- | --- | --- |
| `summary` | `true` | Print the one-line summary on stderr when a job ends. `--quiet` also hides it. |

## `[linux]`

Ignored on Windows and macOS.

| Key | Default | Meaning |
| --- | --- | --- |
| `systemd_scope` | `false` | Start each job in its own transient systemd user scope in `background.slice`, with the weights below. With the cpu cgroup controller on, nice +10 only ranks a job against the processes in the agent's own CPU group (for example `app.slice`); the desktop in `session.slice` and apps in other groups get no benefit. The scope lowers the job against the whole user session. Only weights are set, never a quota or a memory limit. It is used only where rigsem runs under the systemd user manager (`user@<uid>.service`) with a session bus and `busctl`, PID 1 is the host's systemd (`/proc/1/cgroup` is `0::/init.scope`, so rigsem is not in a PID namespace of its own), and no cgroup between rigsem and the user manager, and not `background.slice`, has a memory, swap, CPU or I/O limit or a `cpuset.cpus`/`cpuset.mems` restriction (the job would leave or enter it). Elsewhere (servers, containers, WSL, SSH and text-console logins, a `systemd-run -p MemoryMax=...` wrapper) jobs silently run with nice only. Turning it on can make systemd enable the cpu and io controllers under `user@<uid>.service`, which changes how the rest of the desktop is scheduled too. `rigsem doctor` says which applies and, on a systemd desktop, suggests turning it on. |
| `cpu_weight` | `10` | `CPUWeight` of the scope, 1 to 10000 (systemd's default is 100, `background.slice` itself has 30). Out-of-range values are clamped when a job starts; `rigsem config show` prints the value as written. |
| `io_weight` | `10` | `IOWeight` of the scope, 1 to 10000. `0` leaves it unset. Values above 10000 are clamped like `cpu_weight`. Like the I/O priority, it only has an effect with an I/O scheduler that honours weights (BFQ). |
| `keep_awake` | `false` | Hold a logind inhibitor lock (`what=sleep:idle`, `mode=block`) while a job runs, so the machine does not idle-suspend in the middle of a build or encode. It exists only between the job's start and its end and is listed by `systemd-inhibit --list` with who `rigsem` and why `<kind>`. `rigsem run --keep-awake` turns it on for one job. The lock is taken through `systemd-inhibit` and can never outlive rigsem, even one killed with `kill -9`. The `idle` part tells the desktop the session is busy: some desktops then also keep the screen from dimming or locking. Suspend that a user asks for may be refused or delayed while it is held, depending on the desktop and logind's settings (`systemctl suspend -i` ignores it); with logind's defaults closing the lid still suspends. Needs systemd-logind on the system bus; where it cannot be taken (containers, no logind, polkit says no), rigsem prints one warning and runs the job anyway. `rigsem doctor` says whether it works here. |

## `[windows]`

Ignored on macOS and Linux.

| Key | Default | Meaning |
| --- | --- | --- |
| `allow_breakaway` | `false` | Let programs in a job start children outside its job object (`CREATE_BREAKAWAY_FROM_JOB`). Off, every descendant stays in the job and is measured; a program that always asks for breakaway fails to start its child with "access denied". On, such programs work, but their children may go unmeasured, and Git Bash then starts every program it runs outside the job: `"$BASH" -c "pnpm ... > log 2>&1"` measures almost nothing (a run of a minute or more is then not learned). Prefer `rigsem run --allow-breakaway` for the one job that needs it. |

## `[macos]`

Ignored on Windows and Linux.

| Key | Default | Meaning |
| --- | --- | --- |
| `keep_awake` | `false` | Hold an IOKit power assertion (`PreventUserIdleSystemSleep`) while a job runs, so macOS does not idle-sleep the system in the middle of a build or encode. The display may still sleep. The assertion exists only between the job's start and its end and is listed by `pmset -g assertions` as `rigsem: <kind>`. `rigsem run --keep-awake` turns it on for one job. If the assertion cannot be created, rigsem prints one warning and runs the job anyway. It does not stop sleep that the user starts (lid closed on battery, Apple menu, power button). |

## Example

A gaming PC that shares its GPU with games, where agents may use more threads than cores:

```toml
[ram]
margin_percent = 10.0

[vram]
margin_percent = 10.0

[cpu]
oversubscribe = 1.5
reserve_threads = 2

[gpu]
heavy_slots = 1
defer_for_games = true
game_processes = ["GTA5.exe", "eldenring.exe"]

[defaults]
ram_mb = 2048

[queue]
notify_every_s = 120

[hook]
extra_patterns = ['mytool\s+bake\b']
ignore_patterns = ['^cargo\s+check\b']
```
