//! `rigsem run`: plan, queue, start, measure, release, record.
//! See docs/DESIGN.md "Run lifecycle".

use crate::config::{Config, Paths, SamplingConfig};
use crate::format::{dur, gb, now_ms, truncate};
use crate::ledger::{AdmitOutcome, Event, Ledger, NewTicket, TicketId, TicketState};
use crate::platform::{self, Job, LaunchOptions, Probe};
use crate::types::{Declared, GpuClass, JobSample, LiveUsage, Plan, ProcId, Resources, RunRecord};
use crate::{format, planner, shell};
use anyhow::Result;
use std::ffi::OsString;
use std::time::{Duration, Instant};

/// The wrapper reports live usage to the ledger this often.
const UPDATE_EVERY_MS: u64 = 2000;
/// CPU use may burst this far above the reservation before it counts as overuse.
const CPU_BURST_FACTOR: f64 = 1.5;
/// Memory overuse smaller than this (MiB) is noise, not worth a warning.
const WARN_SLACK_MB: u64 = 64;
/// Ticket command lines are cut to this many characters.
const MAX_COMMAND_CHARS: usize = 200;
/// Lower bound for configured intervals, so a zero in the config cannot spin a core.
const MIN_INTERVAL_MS: u64 = 50;

#[derive(Debug, Clone, Default)]
pub struct RunArgs {
    pub kind: Option<String>,
    pub declared: Declared,
    /// Label of the caller (e.g. a Claude Code session id); stored on the ticket.
    pub session: Option<String>,
    /// No summary line at the end.
    pub quiet: bool,
    /// Windows: let the job's programs start children outside its job object (also on with
    /// `windows.allow_breakaway`).
    pub allow_breakaway: bool,
    /// macOS and Linux: keep the machine awake while the job runs (also on with `macos.keep_awake`
    /// or `linux.keep_awake`).
    pub keep_awake: bool,
    pub program: OsString,
    pub args: Vec<OsString>,
}

/// Run a job to completion and return the exit code rigsem itself should exit with
/// (the job's exit code; 1 when the job could not start).
pub fn run(a: RunArgs) -> Result<i32> {
    let paths = Paths::resolve()?;
    let cfg = load_config(&paths);
    let program_name = a.program.to_string_lossy().into_owned();
    let Some(program) = platform::resolve_program(&program_name) else {
        eprintln!("rigsem: error: program not found: {program_name}");
        return Ok(127);
    };
    let args: Vec<String> = a.args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
    let kind = match &a.kind {
        Some(k) => planner::normalize_kind(k),
        None => planner::derive_kind(&program_name, &args),
    };

    let mut lease = Lease::open(&paths);
    let history = lease.history(&kind, cfg.history.window);
    let plan = planner::plan(&kind, &a.declared, &history, &cfg);
    let ticket = NewTicket {
        owner: platform::current_process(),
        kind: kind.clone(),
        command: display_command(&program_name, &args),
        request: plan.resources,
        session: a.session.clone(),
    };

    let enqueued = Instant::now();
    let gpu_present = match acquire(&mut lease, &ticket, &cfg) {
        Ok(Admission { waited, gpu_present, idle_short }) => {
            let after = dur(millis(enqueued.elapsed()));
            match idle_short {
                Some(short) => {
                    eprintln!(
                        "rigsem: started {kind} after {after} although {short} (memory held by programs outside rigsem)"
                    );
                }
                None if waited => eprintln!("rigsem: started {kind} after {after}"),
                None => {}
            }
            gpu_present
        }
        Err(e) => {
            eprintln!("rigsem: warning: {e:#}; running {kind} without a reservation");
            lease.release();
            None
        }
    };
    let waited_ms = millis(enqueued.elapsed());
    let gpu_present = gpu_present.unwrap_or_else(|| platform::list_gpus().is_ok_and(|g| !g.is_empty()));

    platform::ignore_ctrl_c();
    // Held until the job ends; every return below drops it, and it never outlives rigsem (the
    // kernel drops a macOS assertion, logind a Linux lock whose holder sees rigsem's pipe close).
    let awake = hold_awake(&a, &cfg, &kind);
    let opts = LaunchOptions {
        reserve_threads: cfg.cpu.reserve_threads,
        systemd_scope: cfg.linux.scope_weights(),
        allow_breakaway: a.allow_breakaway || cfg.windows.allow_breakaway,
        ..LaunchOptions::default()
    };
    let mut job = match Job::spawn(&program, &a.args, &opts) {
        Ok(job) => job,
        Err(e) => {
            lease.release();
            eprintln!("rigsem: error: cannot start {program_name}: {e:#}");
            return Ok(1);
        }
    };
    let started = Instant::now();
    let root = job.root();
    lease.update(&[root], &LiveUsage::default());

    let (code, meter, warner) = match monitor(&mut job, &mut lease, &plan, &cfg, gpu_present, started) {
        Ok(done) => done,
        Err(e) => {
            lease.release();
            eprintln!("rigsem: error: lost track of {kind} (pid {}): {e:#}; it may still be running", root.pid);
            return Ok(1);
        }
    };
    drop(awake);
    let wall_ms = millis(started.elapsed()).max(1);
    let managed = lease.ticket.is_some();
    lease.release();

    let record = run_record(&plan, &meter, &warner, &cfg, wall_ms, waited_ms, code);
    lease.record(&record);
    if !a.quiet && cfg.output.summary {
        eprintln!("{}", summary(&record, &plan, managed));
    }
    // A warning, so `--quiet` does not hide it.
    if let Some(message) = unmeasured_warning(&record) {
        eprintln!("rigsem: warning: {message}");
        lease.event(&kind, &message);
    }
    Ok(code)
}

/// The keep-awake guard for this job, when asked for. Fail open: one warning, the job runs anyway.
fn hold_awake(a: &RunArgs, cfg: &Config, kind: &str) -> Option<platform::KeepAwake> {
    if !cfg.wants_keep_awake(a.keep_awake) {
        return None;
    }
    platform::KeepAwake::acquire(kind)
        .map_err(|e| eprintln!("rigsem: warning: cannot keep the machine awake: {e:#}; running {kind} anyway"))
        .ok()
}

/// The warning for a run the planner will not learn from (`planner::measured_almost_nothing`).
fn unmeasured_warning(r: &RunRecord) -> Option<String> {
    planner::measured_almost_nothing(r).then(|| {
        format!("{} measured almost nothing in {}; not learned (its work may run outside the job)", r.kind, dur(r.wall_ms))
    })
}

fn load_config(paths: &Paths) -> Config {
    Config::load(&paths.config_file).unwrap_or_else(|e| {
        eprintln!("rigsem: warning: {e:#}; using defaults");
        Config::default()
    })
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The command line shown in `rigsem status`: the script of a shell wrapper, else argv.
fn display_command(program: &str, args: &[String]) -> String {
    let words: Vec<String> = std::iter::once(program.to_string()).chain(args.iter().cloned()).collect();
    let text = shell::shell_script(&words).unwrap_or_else(|| words.join(" "));
    truncate(text.trim(), MAX_COMMAND_CHARS)
}

/// The ledger connection and this job's ticket. Dropping it releases the ticket, so every
/// early return gives the lease back.
struct Lease {
    ledger: Option<Ledger>,
    ticket: Option<TicketId>,
}

impl Lease {
    /// Fail open: without a ledger the job still runs, just without a reservation.
    fn open(paths: &Paths) -> Lease {
        let ledger = Ledger::open(&paths.db_file)
            .map_err(|e| eprintln!("rigsem: warning: ledger unavailable ({e:#}); running without a reservation"))
            .ok();
        Lease { ledger, ticket: None }
    }

    fn history(&self, kind: &str, window: u32) -> Vec<RunRecord> {
        let Some(ledger) = &self.ledger else { return Vec::new() };
        ledger.runs_for_kind(kind, window).unwrap_or_else(|e| {
            eprintln!("rigsem: warning: cannot read history: {e:#}");
            Vec::new()
        })
    }

    fn update(&mut self, procs: &[ProcId], usage: &LiveUsage) {
        if let (Some(ledger), Some(id)) = (self.ledger.as_mut(), self.ticket) {
            // Live usage is advisory; a failed update is retried on the next tick.
            let _ = ledger.update_running(id, procs, usage);
        }
    }

    fn event(&mut self, kind: &str, message: &str) {
        if let Some(ledger) = self.ledger.as_mut() {
            let e = Event { at_ms: now_ms(), kind: kind.to_string(), ticket: self.ticket, message: message.to_string() };
            let _ = ledger.add_event(&e);
        }
    }

    fn record(&mut self, r: &RunRecord) {
        if let Some(ledger) = self.ledger.as_mut()
            && let Err(e) = ledger.record_run(r)
        {
            eprintln!("rigsem: warning: cannot record the run: {e:#}");
        }
    }

    fn release(&mut self) {
        if let (Some(ledger), Some(id)) = (self.ledger.as_mut(), self.ticket.take())
            && let Err(e) = ledger.release(id)
        {
            eprintln!("rigsem: warning: cannot release ticket #{id}: {e:#}");
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.release();
    }
}

struct Admission {
    /// The job had to wait at least once.
    waited: bool,
    /// Whether the machine has a GPU (from the last snapshot), when known.
    gpu_present: Option<bool>,
    /// Started by the idle rule although real free memory was short, e.g.
    /// "only 3.1 GB RAM is free".
    idle_short: Option<String>,
}

/// Enqueue the ticket and poll until the ledger admits it. Any error is returned so the
/// caller can fail open. No transaction is held while sleeping: each call is its own.
fn acquire(lease: &mut Lease, t: &NewTicket, cfg: &Config) -> Result<Admission> {
    let Lease { ledger, ticket } = lease;
    let Some(ledger) = ledger.as_mut() else {
        return Ok(Admission { waited: false, gpu_present: None, idle_short: None });
    };
    let id = ledger.enqueue(t)?;
    *ticket = Some(id);
    let mut probe = Probe::new(cfg)?;
    let defer_for_games = cfg.gpu.defer_for_games && t.request.gpu == GpuClass::Heavy;
    let poll = Duration::from_millis(cfg.queue.poll_ms.max(MIN_INTERVAL_MS));
    let notify_every = Duration::from_secs(cfg.queue.notify_every_s);
    let start = Instant::now();
    let mut last_note: Option<Instant> = None;
    loop {
        let snap = probe.snapshot()?;
        let game = if defer_for_games { probe.detect_game(&rigsem_pids(ledger)?)? } else { None };
        match ledger.try_admit(id, &snap, game.as_deref(), cfg, now_ms(), &platform::is_alive)? {
            AdmitOutcome::Admitted => {
                let gpu_present = Some(snap.gpu.is_some());
                return Ok(Admission { waited: last_note.is_some(), gpu_present, idle_short: None });
            }
            AdmitOutcome::AdmittedIdle { short } => {
                let gpu_present = Some(snap.gpu.is_some());
                return Ok(Admission { waited: last_note.is_some(), gpu_present, idle_short: Some(short) });
            }
            AdmitOutcome::Waiting(info) => {
                let reasons =
                    if info.reasons.is_empty() { "waiting for capacity".to_string() } else { info.reasons.join("; ") };
                match last_note {
                    None => {
                        eprintln!(
                            "rigsem: queued {} (position {} of {}): {reasons}",
                            t.kind, info.position, info.waiting_total
                        );
                        last_note = Some(Instant::now());
                    }
                    Some(at) if !notify_every.is_zero() && at.elapsed() >= notify_every => {
                        eprintln!("rigsem: still waiting ({}): {reasons}", dur(millis(start.elapsed())));
                        last_note = Some(Instant::now());
                    }
                    Some(_) => {}
                }
            }
        }
        std::thread::sleep(poll);
    }
}

/// PIDs of running rigsem jobs and their wrappers (never counted as games).
fn rigsem_pids(ledger: &Ledger) -> Result<Vec<u32>> {
    let tickets = ledger.tickets()?;
    Ok(tickets
        .iter()
        .filter(|t| t.state == TicketState::Running)
        .flat_map(|t| std::iter::once(t.owner.pid).chain(t.job_procs.iter().map(|p| p.pid)))
        .collect())
}

/// Wait for the job, sampling it on every timeout. Returns the exit code and the measurements.
fn monitor(
    job: &mut Job,
    lease: &mut Lease,
    plan: &Plan,
    cfg: &Config,
    gpu_present: bool,
    started: Instant,
) -> Result<(i32, Meter, Warner)> {
    let interval = Duration::from_millis(cfg.sampling.interval_ms.max(MIN_INTERVAL_MS));
    let gpu_every = cfg.sampling.gpu_interval_ms;
    let root = job.root();
    let mut meter = Meter::default();
    let mut warner = Warner::default();
    let mut last_gpu: Option<u64> = None;
    let mut last_update = 0;
    let code = loop {
        if let Some(code) = job.wait_timeout(interval)? {
            break code;
        }
        let t = millis(started.elapsed());
        let with_gpu = gpu_present && last_gpu.is_none_or(|g| t.saturating_sub(g) >= gpu_every);
        let Ok(sample) = job.sample(with_gpu) else { continue };
        if with_gpu {
            last_gpu = Some(t);
        }
        meter.add(&sample, t, with_gpu);
        warn(&mut warner, &meter, plan, cfg, lease);
        if t.saturating_sub(last_update) >= UPDATE_EVERY_MS {
            lease.update(&with_root(root, &sample.procs), &meter.live());
            last_update = t;
        }
    };
    // Job accounting keeps the CPU time and peak commit of exited processes.
    if let Ok(sample) = job.sample(false) {
        meter.add(&sample, millis(started.elapsed()), false);
        warn(&mut warner, &meter, plan, cfg, lease);
    }
    Ok((code, meter, warner))
}

fn warn(warner: &mut Warner, meter: &Meter, plan: &Plan, cfg: &Config, lease: &mut Lease) {
    for w in warner.check(meter, &plan.resources, &plan.kind, &cfg.sampling) {
        if w.overuse {
            eprintln!("rigsem: warning: {} (no action taken; recorded for next time)", w.message);
        } else {
            eprintln!("rigsem: warning: {}", w.message);
        }
        lease.event(&plan.kind, &w.message);
    }
}

/// The root first, then the other members, without duplicates.
fn with_root(root: ProcId, procs: &[ProcId]) -> Vec<ProcId> {
    std::iter::once(root).chain(procs.iter().copied().filter(|p| *p != root)).collect()
}

/// Peaks and averages of a job's samples. Times are ms since the job started.
#[derive(Debug, Default)]
struct Meter {
    cur_ram_mb: u64,
    cur_vram_mb: u64,
    peak_ram_mb: u64,
    peak_commit_mb: u64,
    peak_vram_mb: u64,
    peak_shared_mb: u64,
    cpu_time_ms: u64,
    /// (time, cpu time) at the end of the last window.
    last_cpu: (u64, u64),
    window_cores: f32,
    peak_cores: f32,
    gpu_util: f32,
    /// Σ utilisation × ms, and the ms covered, for the time-weighted mean.
    gpu_weighted: f64,
    gpu_ms: u64,
    last_gpu_t: u64,
}

impl Meter {
    fn add(&mut self, s: &JobSample, t_ms: u64, with_gpu: bool) {
        self.cur_ram_mb = s.working_set_mb;
        self.peak_ram_mb = self.peak_ram_mb.max(s.working_set_mb);
        self.peak_commit_mb = self.peak_commit_mb.max(s.peak_commit_mb);
        let (t0, c0) = self.last_cpu;
        if t_ms > t0 {
            let cores = s.cpu_time_ms.saturating_sub(c0) as f32 / (t_ms - t0) as f32;
            self.window_cores = cores;
            self.peak_cores = self.peak_cores.max(cores);
            self.last_cpu = (t_ms, s.cpu_time_ms.max(c0));
        }
        self.cpu_time_ms = self.cpu_time_ms.max(s.cpu_time_ms);
        if with_gpu {
            self.cur_vram_mb = s.vram_dedicated_mb;
            self.peak_vram_mb = self.peak_vram_mb.max(s.vram_dedicated_mb);
            self.peak_shared_mb = self.peak_shared_mb.max(s.vram_shared_mb);
            // NaN = the platform cannot measure this job's GPU load: leave the mean unmeasured.
            if s.gpu_util_percent.is_finite() {
                let dt = t_ms.saturating_sub(self.last_gpu_t);
                self.gpu_weighted += f64::from(s.gpu_util_percent) * dt as f64;
                self.gpu_ms += dt;
                self.gpu_util = s.gpu_util_percent;
                self.last_gpu_t = t_ms;
            }
        }
    }

    fn avg_gpu_util(&self) -> f32 {
        if self.gpu_ms == 0 { 0.0 } else { (self.gpu_weighted / self.gpu_ms as f64) as f32 }
    }

    fn avg_cores(&self, wall_ms: u64) -> f32 {
        self.cpu_time_ms as f32 / wall_ms.max(1) as f32
    }

    fn live(&self) -> LiveUsage {
        LiveUsage {
            ram_mb: self.cur_ram_mb,
            vram_mb: self.cur_vram_mb,
            cpu_cores: self.window_cores,
            gpu_util_percent: self.gpu_util,
        }
    }
}

struct Warning {
    message: String,
    /// Overuse of a reservation (as opposed to a spill notice).
    overuse: bool,
}

/// Remembers which warnings were already given (each at most once per run).
#[derive(Debug, Default)]
struct Warner {
    ram: bool,
    vram: bool,
    cpu: bool,
    spill: bool,
}

impl Warner {
    fn check(&mut self, m: &Meter, r: &Resources, kind: &str, s: &SamplingConfig) -> Vec<Warning> {
        let tol = 1.0 + s.warn_tolerance_percent.max(0.0) / 100.0;
        let mut out = Vec::new();
        if !self.ram && exceeds(m.peak_ram_mb, r.ram_mb, tol) {
            self.ram = true;
            let message = format!("{kind} uses {} GB RAM, reserved {} GB", gb(m.peak_ram_mb), gb(r.ram_mb));
            out.push(Warning { message, overuse: true });
        }
        if !self.vram && exceeds(m.peak_vram_mb, r.vram_mb, tol) {
            self.vram = true;
            let message = format!("{kind} uses {} GB VRAM, reserved {} GB", gb(m.peak_vram_mb), gb(r.vram_mb));
            out.push(Warning { message, overuse: true });
        }
        if !self.cpu && f64::from(m.window_cores) > f64::from(r.cpu_threads) * CPU_BURST_FACTOR * tol {
            self.cpu = true;
            let message = format!("{kind} uses {:.1} CPU cores, reserved {}", m.window_cores, r.cpu_threads);
            out.push(Warning { message, overuse: true });
        }
        if !self.spill && m.peak_shared_mb > s.spill_warn_mb {
            self.spill = true;
            let message = format!("{kind} spilled {} GB of VRAM into system RAM (runs slower)", gb(m.peak_shared_mb));
            out.push(Warning { message, overuse: false });
        }
        out
    }

    fn overuse(&self) -> bool {
        self.ram || self.vram || self.cpu
    }
}

fn exceeds(used_mb: u64, reserved_mb: u64, tolerance: f64) -> bool {
    used_mb as f64 > reserved_mb as f64 * tolerance && used_mb > reserved_mb + WARN_SLACK_MB
}

fn run_record(plan: &Plan, m: &Meter, w: &Warner, cfg: &Config, wall_ms: u64, waited_ms: u64, code: i32) -> RunRecord {
    let avg_gpu_util = m.avg_gpu_util();
    RunRecord {
        kind: plan.kind.clone(),
        finished_at_ms: now_ms(),
        wall_ms,
        waited_ms,
        exit_code: Some(code),
        planned: plan.resources,
        plan_source: plan.source,
        peak_ram_mb: m.peak_ram_mb,
        peak_commit_mb: m.peak_commit_mb,
        avg_cores: m.avg_cores(wall_ms),
        peak_cores: m.peak_cores,
        peak_vram_mb: m.peak_vram_mb,
        peak_vram_shared_mb: m.peak_shared_mb,
        avg_gpu_util,
        gpu_heavy: m.gpu_ms > 0 && avg_gpu_util >= cfg.gpu.heavy_threshold_percent,
        // Only finite GPU samples add to gpu_ms (see Meter::add).
        gpu_measured: m.gpu_ms > 0,
        overuse: w.overuse(),
    }
}

/// `rigsem: done cargo:build in 42s (exit 0): RAM 2.3 GB, CPU 5.1 cores, VRAM 1.2 GB, GPU 71% heavy;
/// reserved RAM 2.0 GB, CPU 4, VRAM 2.0 GB (from history, 3 runs)`
fn summary(r: &RunRecord, plan: &Plan, managed: bool) -> String {
    let code = r.exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
    let mut s = format!(
        "rigsem: done {} in {} (exit {code}): RAM {} GB, CPU {:.1} cores",
        r.kind,
        dur(r.wall_ms),
        gb(r.peak_ram_mb),
        r.avg_cores
    );
    if r.peak_vram_mb > 0 {
        s.push_str(&format!(", VRAM {} GB", gb(r.peak_vram_mb)));
    }
    if r.avg_gpu_util >= 0.5 {
        s.push_str(&format!(", GPU {:.0}%{}", r.avg_gpu_util, if r.gpu_heavy { " heavy" } else { "" }));
    }
    if managed {
        s.push_str(&format!("; reserved {} ({})", format::resources(&plan.resources), format::source(plan)));
    } else {
        s.push_str("; ran without a reservation");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PlanSource;

    fn sample(cpu_ms: u64, ws: u64, vram: u64, shared: u64, util: f32) -> JobSample {
        JobSample {
            procs: Vec::new(),
            cpu_time_ms: cpu_ms,
            working_set_mb: ws,
            peak_commit_mb: ws + 10,
            vram_dedicated_mb: vram,
            vram_shared_mb: shared,
            gpu_util_percent: util,
        }
    }

    fn plan(r: Resources) -> Plan {
        Plan { kind: "k".into(), resources: r, source: PlanSource::History, runs_used: 3 }
    }

    #[test]
    fn unmeasured_gpu_samples_leave_the_mean_alone() {
        let mut m = Meter::default();
        m.add(&sample(0, 100, 0, 0, f32::NAN), 1000, true);
        assert_eq!((m.gpu_ms, m.avg_gpu_util()), (0, 0.0));
        m.add(&sample(0, 100, 0, 0, 50.0), 3000, true);
        assert_eq!((m.gpu_ms, m.avg_gpu_util()), (3000, 50.0));
    }

    #[test]
    fn meter_tracks_peaks_cores_and_gpu_mean() {
        let mut m = Meter::default();
        m.add(&sample(2000, 100, 0, 0, 0.0), 1000, false);
        assert_eq!(m.window_cores, 2.0);
        m.add(&sample(2500, 300, 500, 10, 90.0), 2000, true);
        assert_eq!(m.window_cores, 0.5);
        m.add(&sample(6500, 200, 900, 400, 10.0), 3000, true);
        assert_eq!(m.window_cores, 4.0);
        assert_eq!(m.peak_cores, 4.0);
        assert_eq!((m.peak_ram_mb, m.cur_ram_mb, m.peak_commit_mb), (300, 200, 310));
        assert_eq!((m.peak_vram_mb, m.peak_shared_mb, m.cur_vram_mb), (900, 400, 900));
        // 90% for the first 2000 ms, 10% for the next 1000 ms.
        assert!((m.avg_gpu_util() - (90.0 * 2.0 + 10.0) / 3.0).abs() < 1e-4);
        assert_eq!(m.avg_cores(3250), 2.0);
        let live = m.live();
        assert_eq!((live.ram_mb, live.vram_mb, live.cpu_cores, live.gpu_util_percent), (200, 900, 4.0, 10.0));
        // A sample at the same instant does not divide by zero.
        m.add(&sample(7000, 0, 0, 0, 0.0), 3000, false);
        assert_eq!(m.window_cores, 4.0);
        assert_eq!(m.cpu_time_ms, 7000);
        assert_eq!(Meter::default().avg_gpu_util(), 0.0);
    }

    #[test]
    fn warnings_fire_once_per_resource() {
        let r = Resources { ram_mb: 1024, vram_mb: 1024, cpu_threads: 2, gpu: GpuClass::Heavy };
        let s = SamplingConfig::default();
        let mut w = Warner::default();
        let mut m = Meter { peak_ram_mb: 1100, peak_vram_mb: 1100, window_cores: 3.2, ..Meter::default() };
        assert!(w.check(&m, &r, "k", &s).is_empty(), "within the 10% tolerance and CPU burst factor");
        m.peak_ram_mb = 6246;
        m.window_cores = 3.4;
        m.peak_shared_mb = 921;
        let got: Vec<String> = w.check(&m, &r, "k", &s).into_iter().map(|w| w.message).collect();
        assert_eq!(
            got,
            [
                "k uses 6.1 GB RAM, reserved 1.0 GB",
                "k uses 3.4 CPU cores, reserved 2",
                "k spilled 0.9 GB of VRAM into system RAM (runs slower)"
            ]
        );
        assert!(w.overuse());
        m.peak_vram_mb = 4096;
        let again: Vec<String> = w.check(&m, &r, "k", &s).into_iter().map(|w| w.message).collect();
        assert_eq!(again, ["k uses 4.0 GB VRAM, reserved 1.0 GB"]);
        assert!(w.check(&m, &r, "k", &s).is_empty());
    }

    #[test]
    fn tiny_overuse_is_noise() {
        assert!(!exceeds(40, 0, 1.1));
        assert!(exceeds(100, 0, 1.1));
        assert!(!exceeds(1100, 1024, 1.1));
        assert!(exceeds(1300, 1024, 1.1));
        let mut w = Warner::default();
        let spill = Meter { peak_shared_mb: 256, ..Meter::default() };
        let r = Resources { cpu_threads: 1, ram_mb: 1024, ..Resources::default() };
        assert!(w.check(&spill, &r, "k", &SamplingConfig::default()).is_empty());
        assert!(!w.overuse());
    }

    #[test]
    fn records_and_summaries() {
        let r = Resources { ram_mb: 2048, vram_mb: 2048, cpu_threads: 4, gpu: GpuClass::Heavy };
        let p = plan(r);
        let m = Meter {
            peak_ram_mb: 2355,
            peak_vram_mb: 1229,
            cpu_time_ms: 214_200,
            gpu_weighted: 71.0 * 42_000.0,
            gpu_ms: 42_000,
            ..Meter::default()
        };
        let rec = run_record(&p, &m, &Warner::default(), &Config::default(), 42_000, 5, 0);
        assert!(rec.gpu_heavy);
        assert!(rec.gpu_measured);
        assert!(!rec.overuse);
        assert_eq!(rec.waited_ms, 5);
        assert_eq!(
            summary(&rec, &p, true),
            "rigsem: done k in 42s (exit 0): RAM 2.3 GB, CPU 5.1 cores, VRAM 1.2 GB, GPU 71% heavy; \
             reserved RAM 2.0 GB, CPU 4, VRAM 2.0 GB, GPU heavy (from history, 3 runs)"
        );

        let cpu_only = Meter { peak_ram_mb: 512, cpu_time_ms: 500, ..Meter::default() };
        let p =
            Plan { source: PlanSource::Default, ..plan(Resources { ram_mb: 1024, cpu_threads: 1, ..Resources::default() }) };
        let rec = run_record(&p, &cpu_only, &Warner::default(), &Config::default(), 1000, 0, 3);
        assert!(!rec.gpu_heavy);
        // No GPU sample was taken, so the GPU class is not learned from this run.
        assert!(!rec.gpu_measured);
        assert_eq!(
            summary(&rec, &p, true),
            "rigsem: done k in 1.0s (exit 3): RAM 0.5 GB, CPU 0.5 cores; reserved RAM 1.0 GB, CPU 1 (default)"
        );
        assert_eq!(
            summary(&rec, &p, false),
            "rigsem: done k in 1.0s (exit 3): RAM 0.5 GB, CPU 0.5 cores; ran without a reservation"
        );
    }

    #[test]
    fn unmeasured_runs_warn() {
        let p = plan(Resources { ram_mb: 64, cpu_threads: 1, ..Resources::default() });
        // 7m53s with only an idle Git Bash root measured.
        let idle = Meter { peak_ram_mb: 10, peak_commit_mb: 11, cpu_time_ms: 40, ..Meter::default() };
        let rec = run_record(&p, &idle, &Warner::default(), &Config::default(), 473_000, 0, 0);
        assert_eq!(
            unmeasured_warning(&rec).as_deref(),
            Some("k measured almost nothing in 7m53s; not learned (its work may run outside the job)")
        );
        let short = run_record(&p, &idle, &Warner::default(), &Config::default(), 59_000, 0, 0);
        assert_eq!(unmeasured_warning(&short), None);
        let busy = Meter { cpu_time_ms: 400_000, ..idle };
        let rec = run_record(&p, &busy, &Warner::default(), &Config::default(), 473_000, 0, 0);
        assert_eq!(unmeasured_warning(&rec), None);
    }

    #[test]
    fn display_commands() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(display_command("cargo", &s(&["build", "--release"])), "cargo build --release");
        assert_eq!(display_command("C:\\Git\\bin\\bash.exe", &s(&["-c", "cd x && make"])), "cd x && make");
        assert_eq!(display_command("x", &s(&[&"a".repeat(300)])).chars().count(), MAX_COMMAND_CHARS);
    }

    #[test]
    fn root_comes_first() {
        let p = |pid| ProcId { pid, start_time: 1 };
        assert_eq!(with_root(p(1), &[p(3), p(1), p(2)]), [p(1), p(3), p(2)]);
        assert_eq!(with_root(p(1), &[]), [p(1)]);
    }
}
