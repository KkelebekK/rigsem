---
name: rigsem
description: Run heavy commands (builds, test suites, local AI models, renders, video encodes, game exports) through `rigsem run` so they reserve CPU, RAM and VRAM and queue when the PC is full. Use before starting any command that takes minutes or gigabytes, and when other agents may be working on the same machine. Not for quick commands.
when_to_use: Also use when the PC feels frozen, a build or model run waits in a rigsem queue, a `rigsem:` line appears in command output, or the user asks about rigsem, queues, VRAM or running agents in parallel.
---

# rigsem

rigsem is a local resource semaphore for this PC. A job reserves CPU threads, RAM and VRAM,
waits in a queue when the machine is full, runs at Below Normal priority, and its real usage is
remembered for the next job of the same kind. It is soft: it never kills, throttles or rejects a
job. A queued job only waits.

## When to use it

Use `rigsem run` for commands that take minutes or use gigabytes:

- builds and test suites (`cargo`, `dotnet`, `msbuild`, `cmake`, `npm run build`, `gradle`, `go test`)
- local AI: model inference, training, transcription, image generation, `ollama`, `llama-*`, `whisper`
- renders and encodes (`ffmpeg`, Blender, game engine exports, Docker builds)

Do not use it for quick commands (`git`, `ls`, `rg`, `cat`, small scripts).

## Hook

If the rigsem hook is active and the session runs in bypass-permissions mode, known heavy commands
are wrapped for you and you see the line `rigsem: this command runs through rigsem (kind <kind>)`.
Do not wrap them again. In other permission modes the hook only reminds you
(`rigsem: this looks like a heavy job ...`); then wrap the command yourself next time. Commands the
hook does not know (your own scripts, unusual tools) you wrap yourself.

## Run

```
rigsem run [--kind K] [--ram SIZE] [--vram SIZE] [--cpu N] [--gpu none|light|heavy]
           [--override] [--session S] [--quiet] [--allow-breakaway] [--keep-awake] -- <program> [args...]
```

- Everything after `--` is the command, started directly (no shell). Put the heavy program
  directly after `--` when you can and keep redirects in your own shell:
  `rigsem run --kind k -- pnpm exec tsx a.mts > log 2>&1`. For shell syntax, from Git
  Bash use `rigsem run -- "$BASH" -c " a && b"` (plain `bash` may resolve to WSL's bash.exe; the
  leading space keeps Git Bash from rewriting a script that starts with `/`), from PowerShell
  `rigsem run -- pwsh -NoProfile -Command "a; b"`; on macOS use `rigsem run -- zsh -c "a && b"`
  (or `sh -c`), on Linux `rigsem run -- bash -c "a && b"` (or `sh -c`).
- rigsem exits with the job's exit code. The job's stdout and stderr pass through unchanged;
  rigsem's own lines start with `rigsem:` and go to stderr.
- `--allow-breakaway` (Windows): only when a program fails with "access denied" while starting
  a child under rigsem. Its children may then go unmeasured, and a `"$BASH" -c` script measures
  almost nothing, so put that program directly after `--`.
- `--keep-awake` (macOS, Linux): keep the machine from idle-sleeping while this job runs (macOS: the
  display may still sleep; Linux: a logind inhibitor lock). Use it for a long job on a machine that
  idles; off by default (`[macos] keep_awake`, `[linux] keep_awake`). Ignored on Windows.

Examples:

```
rigsem run -- cargo build --release
rigsem run --ram 8G --vram 6G --gpu heavy -- python train.py --epochs 3
rigsem run --kind level-gen --ram 4G --cpu 8 -- python gen_level.py --seed 42
```

## First run: give an estimate

With no history, rigsem reserves a small default (1 GB RAM, 1 thread, no VRAM). Declare what the
job needs so the first run does not overload the PC:

- `--ram 8G` and `--vram 6G` (sizes such as `512M` or `8G`), `--cpu 8` (threads).
- `--gpu heavy` for jobs that keep the GPU busy (training, inference, rendering), `light` for
  jobs that only hold VRAM, `none` for no GPU use. Declaring VRAM without `--gpu` counts as heavy.
- Only one heavy GPU job runs at a time by default.

After the first run rigsem uses the measured peaks and ignores guesses. Use `--override` only
when the job changed a lot (larger model, other settings) and the old history is wrong.

## Stable `--kind`

A kind names "the same job" across runs. rigsem derives it from the command (`cargo build` is
`cargo:build`, `python gen_level.py` is `python:gen_level.py`). When the arguments vary but it is
the same job (different input files, seeds, flags), pass a fixed `--kind` so history accumulates,
for example `--kind video-encode`. Use different kinds for jobs with different footprints.

## Reading the output

```
rigsem: queued cargo:build (position 2 of 3): RAM: needs 8.0 GB, 3.2 GB free
rigsem: still waiting (2m10s): RAM: needs 8.0 GB, 3.2 GB free
rigsem: started cargo:build after 2m10s
rigsem: warning: cargo:build uses 6.1 GB RAM, reserved 4.0 GB (no action taken; recorded for next time)
rigsem: done cargo:build in 42s (exit 0): RAM 2.3 GB, CPU 5.1 cores, VRAM 1.2 GB, GPU 71% heavy; reserved RAM 2.0 GB, CPU 4, VRAM 2.0 GB (from history)
```

- `queued` and `still waiting`: the PC is busy. This is normal. Wait.
- `started ... although only ... is free (memory held by programs outside rigsem)`: nothing of
  rigsem ran and the job had waited 10 minutes, so it started anyway. Expect it to be slower if
  the PC swaps.
- `warning`: the job used more than it reserved. Nothing was stopped. The next run reserves more.
- `warning: <kind> measured almost nothing in 7m53s; not learned`: the work ran where rigsem
  could not measure it, or the job really is tiny. The next run reserves your estimate or the
  default. Give `--ram`/`--cpu` and put the heavy program directly after `--`.
- `spilled ... of VRAM into system RAM`: the job ran out of VRAM and is slower.
- `warning: no systemd scope (...)` (Linux, with `linux.systemd_scope` on): the job runs with
  nice only. Nothing to do.
- `done`: one summary line with the measured peaks. Quote it when you report resource use.
- Exit code 127: program not found. Exit 1 with `rigsem: error:`: rigsem could not start the job.

## Waiting jobs

- Never kill, retry or re-submit a queued job because it waits. A duplicate only lengthens the
  queue. A job that waits for minutes is working as designed.
- A foreground Bash call times out after 10 minutes. Start jobs that may wait or run long with
  `run_in_background`, and check on them later.
- While a job waits, do other work that does not need its result.

## Inspect

```
rigsem status                 # capacity, running and waiting jobs, recent warnings
rigsem plan -- <program> ...  # what a run would reserve and whether it would start now
rigsem history [KIND]         # kinds with run counts; one kind's runs and plan
rigsem forget KIND            # drop a kind's history (after a big change to the job)
rigsem doctor                 # platform checks
```

Read commands accept `--json`.

## Notes

- The hook wraps the command in a child shell, so a `cd` inside a wrapped command does not change
  your working directory for later commands. Use absolute paths or `cd` in a separate call.
- rigsem tracks the job's root process. Background processes the job leaves behind keep running
  untracked.
- On Linux with `linux.systemd_scope` on, a job runs in its own systemd user scope
  (`background.slice/rigsem-<pid>-<start>.scope`) with a low CPU weight. It is a priority, not a
  limit: the job is as fast as before when the PC is otherwise idle.
- If `rigsem` is not found, tell the user to install it (see the README) and continue without it.
