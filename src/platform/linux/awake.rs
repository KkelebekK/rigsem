//! Keep the machine awake while a job runs: one logind inhibitor lock per job.
//!
//! The lock is `what=sleep:idle`, `mode=block`, `who=rigsem`, `why=<kind>`: logind refuses idle
//! suspend while it exists, and the session does not count as idle. It is held from the moment
//! the job is admitted until the guard is dropped.
//!
//! How: logind ties an inhibitor lock to a file descriptor (`Inhibit` returns one); the lock ends
//! when the last copy of it is closed. rigsem has no D-Bus library, so `systemd-inhibit` takes the
//! lock and holds the descriptor while it runs its command, `sh -c 'echo ready; exec cat'`. The
//! command's standard input is a pipe whose only writer is rigsem (Rust opens it close-on-exec,
//! so the job never inherits it). When rigsem drops the guard, or dies in any way including
//! `kill -9`, the pipe closes, `cat` sees end of file and exits, `systemd-inhibit` exits and the
//! lock goes with it. The `ready` line is written only after logind granted the lock, so a guard
//! that exists is a lock that exists.
//!
//! The holder is rigsem's child, never the job's: it is not in the job's process tree (the tree is
//! found from the job's root), it is not measured, and it sits in a process group of its own so a
//! Ctrl+C at the terminal does not reach it. Ending the holder never touches the job.

use anyhow::{Context, Result, bail};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// What the lock blocks: suspend/hibernate (`sleep`) and the session going idle (`idle`).
const WHAT: &str = "sleep:idle";

/// The command `systemd-inhibit` runs while it holds the lock. `ready` proves the lock is taken;
/// `cat` then waits for the end of its input (rigsem's pipe) and writes nothing.
const HOLDER_SCRIPT: &str = "echo ready; exec cat >/dev/null";

/// How long logind (and polkit behind it) may take to grant the lock before the job runs without it.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the holder may take to exit once its input is closed before it is killed. Killing it
/// only ends the lock sooner; the job is never involved.
const RELEASE_TIMEOUT: Duration = Duration::from_secs(2);

/// A held inhibitor lock. Dropping it releases the lock and waits for the holder to exit.
#[derive(Debug)]
pub struct KeepAwake {
    holder: Child,
    /// rigsem's end of the holder's input. Closing it (drop, or rigsem's death) ends the lock.
    input: Option<ChildStdin>,
}

impl KeepAwake {
    /// Take the lock; `systemd-inhibit --list` shows it with who `rigsem` and why `reason`.
    pub fn acquire(reason: &str) -> Result<KeepAwake> {
        let program = super::process::resolve_program("systemd-inhibit").context("systemd-inhibit not found")?;
        let mut cmd = Command::new(program);
        cmd.arg(format!("--what={WHAT}"))
            .arg("--who=rigsem")
            .arg(format!("--why={}", reason.replace('\0', " ")))
            .arg("--mode=block")
            .arg("--no-ask-password")
            .args(["sh", "-c", HOLDER_SCRIPT])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Its own process group: Ctrl+C at the terminal is meant for the job, not the holder.
            .process_group(0);
        let mut holder = cmd.spawn().context("cannot start systemd-inhibit")?;
        let input = holder.stdin.take();
        let stdout = holder.stdout.take().context("no pipe from systemd-inhibit")?;
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let read = BufReader::new(stdout).read_line(&mut line).map(|_| line);
            let _ = tx.send(read);
        });
        let mut guard = KeepAwake { holder, input };
        match rx.recv_timeout(ACQUIRE_TIMEOUT) {
            Ok(Ok(line)) if line.trim_end() == "ready" => Ok(guard),
            Ok(_) => {
                // systemd-inhibit exited without running its command: logind (or polkit) said no.
                guard.input.take();
                wait_until(&mut guard.holder, Instant::now() + RELEASE_TIMEOUT);
                let mut err = String::new();
                if let Some(mut e) = guard.holder.stderr.take() {
                    let _ = e.read_to_string(&mut err);
                }
                match err.lines().map(str::trim).find(|l| !l.is_empty()) {
                    Some(why) => bail!("{why}"),
                    None => bail!("systemd-inhibit exited without taking the lock"),
                }
            }
            Err(_) => bail!("logind did not grant the lock within {}s", ACQUIRE_TIMEOUT.as_secs()),
        }
    }

    /// PID of the process that holds the lock (`systemd-inhibit`).
    #[cfg(test)]
    fn holder_pid(&self) -> u32 {
        self.holder.id()
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // End of input: `cat` exits, then `systemd-inhibit` exits and logind drops the lock.
        self.input.take();
        if !wait_until(&mut self.holder, Instant::now() + RELEASE_TIMEOUT) {
            // The holder only; closing its lock descriptor by killing it is always safe.
            let _ = self.holder.kill();
            let _ = self.holder.wait();
        }
    }
}

/// Wait for `child` to exit until `deadline`; true once it has exited or can no longer be waited
/// for (with SIGCHLD ignored the kernel reaps it itself and `wait` fails with ECHILD).
fn wait_until(child: &mut Child, deadline: Instant) -> bool {
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return true,
            Ok(None) if Instant::now() >= deadline => return false,
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rigsem lines of `systemd-inhibit --list` whose why is `why`.
    fn listed(why: &str) -> Vec<String> {
        let Ok(out) = Command::new("systemd-inhibit").args(["--list", "--no-legend", "--no-pager"]).output() else {
            return Vec::new();
        };
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| l.starts_with("rigsem ") && l.contains(why))
            .map(str::to_string)
            .collect()
    }

    /// Where logind is reachable, the lock is listed while the guard lives and gone after it.
    /// Elsewhere (containers, no system bus) acquiring fails with a reason, which is fail-open.
    #[test]
    fn lock_is_listed_while_held_and_gone_after() {
        let why = format!("rigsem-unit-awake-{}", std::process::id());
        let guard = match KeepAwake::acquire(&why) {
            Ok(g) => g,
            Err(e) => {
                eprintln!("skipped: no inhibitor lock here ({e:#})");
                assert!(!format!("{e:#}").is_empty());
                return;
            }
        };
        let lines = listed(&why);
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("sleep:idle") && lines[0].contains("block"), "{}", lines[0]);
        let pid = guard.holder_pid();
        drop(guard);
        assert!(listed(&why).is_empty(), "lock still held after the guard was dropped");
        assert!(super::super::process::entry(pid).is_none(), "holder {pid} still exists");
    }
}
