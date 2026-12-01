//! End-to-end tests of the `rigsem` binary on Linux. Each test gets its own RIGSEM_HOME
//! (config + database) in the temp directory, so tests can run in parallel.
#![cfg(target_os = "linux")]

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WAIT_LIMIT: Duration = Duration::from_secs(30);

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(name: &str, config: &str) -> Home {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("rigsem-e2e-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = "[queue]\npoll_ms = 200\nnotify_every_s = 0\n";
        std::fs::write(dir.join("config.toml"), format!("{base}{config}")).unwrap();
        Home { dir }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rigsem"));
        c.env("RIGSEM_HOME", &self.dir).args(args);
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cmd(args).stdin(Stdio::null()).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.output(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// `rigsem hook ...` with `input` on stdin; returns its stdout.
    fn hook(&self, event: &str, input: &Value) -> Vec<u8> {
        let mut child = self.cmd(&["hook", event]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.as_mut().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        out.stdout
    }

    /// `rigsem run ...` in its own process group, like a job started from a terminal: a signal to
    /// the group reaches rigsem and the job together, as Ctrl+C does. Stdout is piped.
    fn spawn_in_group(&self, args: &[&str]) -> Child {
        let mut c = self.cmd(args);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // SAFETY: setpgid is async-signal-safe and runs between fork and exec.
        unsafe {
            c.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        c.spawn().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Read one line from the child's stdout (the job prints "ready" once it runs).
fn wait_ready(child: &mut Child) {
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");
}

/// Wait for the child (at most `WAIT_LIMIT`) and return its exit code and stderr.
fn finish(mut child: Child) -> (Option<i32>, String) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::yield_now();
        std::thread::park_timeout(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    (out.status.code(), text(&out.stderr))
}

#[test]
fn run_passes_through_stdout_and_exit_code() {
    let home = Home::new("exit", "");
    let out = home.output(&["run", "--", "sh", "-c", "echo hello; echo oops >&2; exit 7"]);
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(text(&out.stdout), "hello\n");
    let err = text(&out.stderr);
    assert!(err.contains("oops") && err.contains("rigsem: done") && err.contains("exit 7"), "{err}");
}

#[test]
fn run_missing_program_exits_127() {
    let home = Home::new("missing", "");
    let out = home.output(&["run", "--", "rigsem-no-such-program"]);
    assert_eq!(out.status.code(), Some(127));
}

#[test]
fn status_json_reports_the_machine() {
    let home = Home::new("status", "");
    let v = home.json(&["status", "--json"]);
    assert!(v["ram"]["total_mb"].as_u64().unwrap() > 256);
    assert_eq!(v["cpu"]["logical"].as_u64().unwrap() as usize, std::thread::available_parallelism().unwrap().get());
    // A GPU, when there is one, is either discrete with dedicated memory or counts as RAM.
    if let Some(total) = v["vram"]["total_mb"].as_u64() {
        assert!(total > 0 || v["vram"]["counts_as_ram"] == true, "{v}");
    }
}

/// The job and everything it starts run at nice +10 and best-effort I/O level 7.
#[test]
fn job_runs_at_background_priority() {
    let home = Home::new("priority", "");
    let own_nice: i32 = std::fs::read_to_string("/proc/self/stat")
        .unwrap()
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .nth(16)
        .unwrap()
        .parse()
        .unwrap();
    // awk reads its own stat: a grandchild of rigsem, so this also shows the priority is inherited.
    let out = home.output(&["run", "--quiet", "--", "sh", "-c", "awk '{print $19}' /proc/self/stat; ionice -p $$"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let mut lines = stdout.lines();
    assert_eq!(lines.next().unwrap().trim().parse::<i32>().unwrap(), own_nice.max(10), "{stdout}");
    let io = lines.next().unwrap_or_default();
    assert!(io.contains("best-effort: prio 7") || io.contains("idle"), "{stdout}");
}

/// The memory of a child is measured and remembered for the kind.
#[test]
fn memory_of_the_tree_is_recorded() {
    let home = Home::new("memory", "");
    let script = "python3 -c 'import time; b = bytearray(300 << 20); b[::4096] = b\"x\" * len(b[::4096]); time.sleep(2.5)'";
    let out = home.output(&["run", "--kind", "mem", "--", "sh", "-c", script]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let v = home.json(&["history", "mem", "--json"]);
    let peak = v["runs"][0]["peak_ram_mb"].as_u64().unwrap();
    assert!((250..1024).contains(&peak), "{v}");
}

#[test]
fn signal_death_exits_128_plus_signal() {
    let home = Home::new("sigterm", "");
    let out = home.output(&["run", "--", "sh", "-c", "kill -TERM $$; sleep 5"]);
    assert_eq!(out.status.code(), Some(143), "{}", text(&out.stderr));
}

/// A rigsem started with SIGCHLD ignored (an ignored signal survives exec) still gets the job's
/// exit code: otherwise the kernel reaps the job itself and `wait4` fails.
#[test]
fn ignored_sigchld_keeps_the_exit_code() {
    let home = Home::new("sigchld", "");
    let mut c = home.cmd(&["run", "--", "sh", "-c", "exit 5"]);
    // SAFETY: signal is async-signal-safe and runs between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let out = c.stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
}

#[test]
fn second_job_queues_until_the_first_finishes() {
    // A 2 GiB machine and 1 GiB per job: the second job has to wait.
    let home = Home::new("queue", "[ram]\ntotal_override_mb = 2048\n");
    let mut first = home.spawn_in_group(&["run", "--kind", "first", "--ram", "1G", "--", "sh", "-c", "echo ready; sleep 3"]);
    wait_ready(&mut first);
    let second = home.spawn_in_group(&["run", "--kind", "second", "--ram", "1G", "--", "true"]);
    let (code2, err2) = finish(second);
    assert_eq!(code2, Some(0), "{err2}");
    assert!(err2.contains("rigsem: queued second"), "{err2}");
    assert!(err2.contains("rigsem: started second after"), "{err2}");
    let (code1, _) = finish(first);
    assert_eq!(code1, Some(0));
}

/// Ctrl+C goes to the whole foreground process group: rigsem must survive it, and the exit code
/// of a job that handles the signal itself must come through.
#[test]
fn ctrl_c_is_handled_by_the_job_not_by_rigsem() {
    let home = Home::new("sigint-handled", "");
    let script = "trap 'exit 42' INT; echo ready; while :; do sleep 0.1; done";
    let mut child = home.spawn_in_group(&["run", "--", "sh", "-c", script]);
    wait_ready(&mut child);
    // SAFETY: signals the child's own process group, which holds rigsem and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let (code, err) = finish(child);
    assert_eq!(code, Some(42), "{err}");
    assert!(err.contains("rigsem: done") && err.contains("exit 42"), "{err}");
}

const SCOPE_ON: &str = "[linux]\nsystemd_scope = true\n";

/// With `linux.systemd_scope` the job runs in a `background.slice` scope where a systemd user
/// manager is reachable, and otherwise exactly where rigsem runs (silently, no warning). The exit
/// code and the measurement come through either way.
#[test]
fn systemd_scope_runs_the_job_or_falls_back_silently() {
    let home = Home::new("scope", SCOPE_ON);
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let own = own.lines().find(|l| l.starts_with("0::")).unwrap_or_default().to_string();
    let out = home.output(&["run", "--kind", "scoped", "--", "sh", "-c", "grep '^0::' /proc/self/cgroup; exit 7"]);
    assert_eq!(out.status.code(), Some(7));
    let (stdout, err) = (text(&out.stdout), text(&out.stderr));
    let line = stdout.trim();
    assert!(line.contains("/background.slice/rigsem-") || line == own, "job in {line}, rigsem in {own}");
    assert!(!err.contains("warning"), "{err}");
    assert!(err.contains("rigsem: done scoped") && err.contains("exit 7"), "{err}");
    // Without a session bus there is never a scope, and still no warning.
    let out = home
        .cmd(&["run", "--", "sh", "-c", "grep '^0::' /proc/self/cgroup"])
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout).trim(), own);
    assert!(!text(&out.stderr).contains("warning"), "{}", text(&out.stderr));
}

/// Ctrl+C reaches a job in its own scope as it does without one: the scope does not change the
/// process group.
#[test]
fn ctrl_c_reaches_a_job_in_a_systemd_scope() {
    let home = Home::new("scope-sigint", SCOPE_ON);
    let mut child = home.spawn_in_group(&["run", "--kind", "scoped-sleeper", "--", "sh", "-c", "echo ready; exec sleep 30"]);
    wait_ready(&mut child);
    // SAFETY: signals the child's own process group, which holds rigsem and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let (code, err) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(err.contains("rigsem: done scoped-sleeper") && err.contains("exit 130"), "{err}");
}

/// A job that keeps the default SIGINT action dies of it: rigsem reports 128 + 2 like a shell
/// and still records the run. This also proves that rigsem's own "ignore" did not leak into the job.
#[test]
fn ctrl_c_kills_a_job_with_default_handling() {
    let home = Home::new("sigint-default", "");
    let mut child = home.spawn_in_group(&["run", "--kind", "sleeper", "--", "sh", "-c", "echo ready; exec sleep 30"]);
    wait_ready(&mut child);
    // SAFETY: signals the child's own process group, which holds rigsem and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let (code, err) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(err.contains("rigsem: done sleeper") && err.contains("exit 130"), "{err}");
    let history = home.json(&["history", "--json"]);
    assert!(history.to_string().contains("sleeper"), "{history}");
}

#[test]
fn hook_wraps_heavy_commands_with_a_posix_shell_command() {
    let home = Home::new("hook", "");
    let heavy = serde_json::json!({
        "session_id": "s1", "permission_mode": "bypassPermissions", "tool_name": "Bash",
        "tool_input": { "command": "cd /tmp && cargo build" }
    });
    let v: Value = serde_json::from_slice(&home.hook("pretooluse", &heavy)).unwrap();
    let command = v["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap();
    assert!(command.starts_with("rigsem run --kind 'cargo:build' --session 's1' -- "), "{command}");
    assert!(!command.contains("Get-Process") && !command.contains("powershell"), "{command}");

    let light = serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "ls -la" } });
    assert!(home.hook("pretooluse", &light).is_empty());
}

/// The `systemd-inhibit --list` line of rigsem's inhibitor lock for `kind`, if one is held.
fn inhibitor_lock(kind: &str) -> Option<String> {
    let out = Command::new("systemd-inhibit").args(["--list", "--no-legend", "--no-pager"]).output().ok()?;
    text(&out.stdout)
        .lines()
        .find(|l| l.starts_with("rigsem ") && l.split_whitespace().any(|w| w == kind))
        .map(|l| l.trim().to_string())
}

/// Poll until `inhibitor_lock` equals `want` (present or not) or `WAIT_LIMIT` passes.
fn wait_lock(kind: &str, want: bool) -> Option<String> {
    let start = Instant::now();
    loop {
        let found = inhibitor_lock(kind);
        if found.is_some() == want || start.elapsed() > WAIT_LIMIT {
            return found;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `rigsem doctor --json`, whatever its exit code (a check unrelated to the test may fail, such as
/// rigsem not being on PATH).
fn doctor(home: &Home) -> Value {
    serde_json::from_slice(&home.output(&["doctor", "--json"]).stdout).unwrap()
}

/// Can rigsem take a logind inhibitor lock here (per `rigsem doctor`)? Not in containers or
/// without a system bus; the keep-awake tests then only check that the job still runs.
fn inhibitor_locks_work(home: &Home) -> bool {
    let v = doctor(home);
    let works = v.to_string().contains("inhibitor locks can be taken");
    if !works {
        eprintln!("skipped: no logind inhibitor lock here: {v}");
    }
    works
}

#[test]
fn keep_awake_flag_holds_an_inhibitor_lock_only_while_the_job_runs() {
    let home = Home::new("awake-flag", "");
    let kind = format!("e2e-awake-{}", std::process::id());
    let child = home.spawn_in_group(&["run", "--kind", &kind, "--keep-awake", "--", "sleep", "4"]);
    if !inhibitor_locks_work(&home) {
        let (code, err) = finish(child);
        assert_eq!(code, Some(0), "{err}");
        assert!(err.contains("cannot keep the machine awake"), "{err}");
        return;
    }
    let line = wait_lock(&kind, true).expect("no inhibitor lock while the job runs");
    assert!(line.contains("sleep:idle") && line.ends_with("block"), "{line}");
    let (code, err) = finish(child);
    assert_eq!(code, Some(0), "{err}");
    assert!(!err.contains("warning"), "{err}");
    assert_eq!(inhibitor_lock(&kind), None, "lock still held after the job ended");
}

#[test]
fn keep_awake_config_key_holds_an_inhibitor_lock() {
    let home = Home::new("awake-config", "[linux]\nkeep_awake = true\n");
    if !inhibitor_locks_work(&home) {
        return;
    }
    let kind = format!("e2e-awake-cfg-{}", std::process::id());
    let child = home.spawn_in_group(&["run", "--kind", &kind, "--", "sleep", "3"]);
    assert!(wait_lock(&kind, true).is_some(), "no inhibitor lock with linux.keep_awake = true");
    assert_eq!(finish(child).0, Some(0));
    assert_eq!(inhibitor_lock(&kind), None);
}

#[test]
fn no_inhibitor_lock_by_default() {
    let home = Home::new("awake-off", "");
    let kind = format!("e2e-awake-off-{}", std::process::id());
    let child = home.spawn_in_group(&["run", "--kind", &kind, "--", "sleep", "2"]);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(inhibitor_lock(&kind), None, "an inhibitor lock is held without the opt-in");
    assert_eq!(finish(child).0, Some(0));
}

/// A rigsem killed with SIGKILL cannot release anything itself: the lock must still go (its
/// holder sees rigsem's pipe close), while the orphaned job keeps running untouched.
#[test]
fn inhibitor_lock_goes_when_rigsem_is_killed_and_the_job_lives_on() {
    let home = Home::new("awake-kill", "");
    if !inhibitor_locks_work(&home) {
        return;
    }
    let kind = format!("e2e-awake-kill-{}", std::process::id());
    let mut child =
        home.spawn_in_group(&["run", "--kind", &kind, "--keep-awake", "--", "sh", "-c", "echo $$; exec sleep 3"]);
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    let job: u32 = line.trim().parse().unwrap();
    assert!(wait_lock(&kind, true).is_some(), "no inhibitor lock while the job runs");
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(wait_lock(&kind, false), None, "lock survived a killed rigsem");
    assert!(std::path::Path::new(&format!("/proc/{job}")).exists(), "the job died with rigsem");
}

#[test]
fn doctor_reports_whether_inhibitor_locks_can_be_taken() {
    let home = Home::new("awake-doctor", "");
    let v = doctor(&home);
    assert!(v.to_string().contains("keep-awake"), "{v}");
}
