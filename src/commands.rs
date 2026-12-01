//! The read and maintenance commands: status, plan, history, forget, doctor, config.
//! Text output is compact because agents read it; every read command also has `--json`.

use crate::config::{Config, Paths};
use crate::format::{ago, dur, elapsed_ms, gb, now_ms, resources, source};
use crate::ledger::admission::{self, Capacity, Decision};
use crate::ledger::{Event, Ledger, Ticket, TicketState, reserved_total};
use crate::planner;
use crate::platform::{self, Check, Probe};
use crate::runner::RunArgs;
use crate::types::{Declared, GpuClass, LiveUsage, PowerState, Resources, RunRecord, SystemSnapshot};
use anyhow::{Context, Result};
use serde_json::{Value, json};

/// How many warnings `rigsem status` shows.
const STATUS_EVENTS: u32 = 5;
/// The kind column is padded to at least this width.
const KIND_WIDTH: usize = 16;

fn load() -> Result<(Paths, Config)> {
    let paths = Paths::resolve()?;
    let cfg = Config::load(&paths.config_file)?;
    Ok((paths, cfg))
}

fn open_ledger(paths: &Paths) -> Result<Ledger> {
    let mut ledger = Ledger::open(&paths.db_file)?;
    // Whoever looks next cleans up dead owners; a failure here only leaves stale rows visible.
    let _ = ledger.cleanup_stale(&platform::is_alive);
    Ok(ledger)
}

fn print_json(v: &Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(v)?);
    Ok(())
}

fn pad(kinds: impl Iterator<Item = usize>) -> usize {
    kinds.max().unwrap_or(0).clamp(KIND_WIDTH, 40)
}

// ---------------------------------------------------------------------------------------------
// status

struct StatusView {
    snap: SystemSnapshot,
    cap: Capacity,
    reserved: Resources,
    heavy_running: usize,
    running: Vec<Ticket>,
    /// Waiting tickets with the reasons they cannot start now.
    waiting: Vec<(Ticket, Vec<String>)>,
    events: Vec<Event>,
    /// What the machine reports about heat and power, while a `[power]` rule is on.
    power: Option<PowerState>,
    now_ms: i64,
}

impl StatusView {
    fn build(
        snap: SystemSnapshot,
        tickets: Vec<Ticket>,
        events: Vec<Event>,
        game: Option<&str>,
        cfg: &Config,
        now_ms: i64,
    ) -> StatusView {
        let (running, queue): (Vec<_>, Vec<_>) = tickets.into_iter().partition(|t| t.state == TicketState::Running);
        let cap = admission::capacity(&snap, &running, cfg);
        let reserved = reserved_total(&running);
        let heavy_running = running.iter().filter(|t| t.request.gpu == GpuClass::Heavy).count();
        let power = cfg.power.active().then_some(snap.power);
        let waiting = queue
            .iter()
            .map(|t| {
                let reasons = match admission::decide(t, &queue, &running, &snap, game, cfg, now_ms) {
                    Decision::Wait(info) => info.reasons,
                    Decision::Admit { .. } | Decision::AdmitIdle { .. } => vec!["starting".to_string()],
                };
                (t.clone(), reasons)
            })
            .collect();
        StatusView { snap, cap, reserved, heavy_running, running, waiting, events, power, now_ms }
    }

    fn discrete_gpu_total(&self) -> Option<u64> {
        self.snap.gpu.as_ref().filter(|_| !self.cap.vram_is_ram).map(|g| g.info.dedicated_total_mb)
    }

    fn render(&self) -> String {
        let c = &self.cap;
        let mut lines = Vec::new();
        if self.running.is_empty() && self.waiting.is_empty() {
            let mut l = format!("rigsem: idle | RAM {} GB free of {}", gb(c.ram_free_now_mb), gb(self.snap.ram_total_mb));
            if let Some(total) = self.discrete_gpu_total() {
                l.push_str(&format!(" | VRAM {} GB free of {}", gb(c.vram_free_now_mb), gb(total)));
            }
            l.push_str(&format!(" | CPU {} threads", c.cpu_threads));
            lines.push(l);
        } else {
            let ram_reserved = self.reserved.ram_mb + if c.vram_is_ram { self.reserved.vram_mb } else { 0 };
            let mut l = format!(
                "rigsem: RAM {} GB free of {} (reserved {})",
                gb(c.ram_free_now_mb),
                gb(self.snap.ram_total_mb),
                gb(ram_reserved)
            );
            if let Some(total) = self.discrete_gpu_total() {
                l.push_str(&format!(
                    " | VRAM {} GB free of {} (reserved {})",
                    gb(c.vram_free_now_mb),
                    gb(total),
                    gb(self.reserved.vram_mb)
                ));
            }
            l.push_str(&format!(" | CPU {}/{} reserved", self.reserved.cpu_threads, c.cpu_threads));
            if self.snap.gpu.is_some() {
                l.push_str(&format!(" | heavy GPU {}/{}", self.heavy_running, c.heavy_slots));
            }
            lines.push(l);
        }
        let width = pad(self.running.iter().chain(self.waiting.iter().map(|(t, _)| t)).map(|t| t.kind.chars().count()));
        for t in &self.running {
            lines.push(self.running_line(t, width));
        }
        for (t, reasons) in &self.waiting {
            let waited = dur(elapsed_ms(self.now_ms, t.enqueued_at_ms));
            lines.push(format!("waiting  #{} {:<width$} {waited:>6}  {}", t.id, t.kind, reasons.join("; ")));
        }
        for e in &self.events {
            lines.push(format!("warning  {} ago  {}", ago(self.now_ms, e.at_ms), e.message));
        }
        lines.join("\n")
    }

    fn running_line(&self, t: &Ticket, width: usize) -> String {
        let age = dur(elapsed_ms(self.now_ms, t.started_at_ms.unwrap_or(t.enqueued_at_ms)));
        let (r, u) = (&t.request, &t.usage);
        let mut l = format!(
            "running  #{} {:<width$} {age:>6}  RAM {}/{} GB  CPU {:.1}/{}",
            t.id,
            t.kind,
            gb(u.ram_mb),
            gb(r.ram_mb),
            u.cpu_cores,
            r.cpu_threads
        );
        if r.vram_mb > 0 || u.vram_mb > 0 {
            l.push_str(&format!("  VRAM {}/{} GB", gb(u.vram_mb), gb(r.vram_mb)));
        }
        if r.gpu == GpuClass::Heavy {
            l.push_str("  GPU heavy");
        }
        if t.exclusive {
            l.push_str("  exclusive");
        }
        let pid = t.job_procs.first().map_or(t.owner.pid, |p| p.pid);
        l.push_str(&format!("  pid {pid}"));
        l
    }

    fn to_json(&self) -> Value {
        let c = &self.cap;
        let vram = self.snap.gpu.as_ref().map(|g| {
            json!({
                "adapter": g.info.name,
                "integrated": g.info.integrated,
                "counts_as_ram": c.vram_is_ram,
                "total_mb": g.info.dedicated_total_mb,
                "used_mb": g.dedicated_used_mb,
                "usable_mb": c.vram_usable_mb,
                "free_mb": c.vram_free_now_mb,
                "reserved_mb": self.reserved.vram_mb,
            })
        });
        let running: Vec<Value> = self
            .running
            .iter()
            .map(|t| {
                ticket_json(t, json!({ "age_ms": elapsed_ms(self.now_ms, t.started_at_ms.unwrap_or(t.enqueued_at_ms)) }))
            })
            .collect();
        let waiting: Vec<Value> = self
            .waiting
            .iter()
            .map(|(t, reasons)| {
                ticket_json(t, json!({ "waited_ms": elapsed_ms(self.now_ms, t.enqueued_at_ms), "reasons": reasons }))
            })
            .collect();
        json!({
            "idle": self.running.is_empty() && self.waiting.is_empty(),
            "ram": {
                "total_mb": self.snap.ram_total_mb,
                "available_mb": self.snap.ram_available_mb,
                "usable_mb": c.ram_usable_mb,
                "free_mb": c.ram_free_now_mb,
                "reserved_mb": self.reserved.ram_mb,
            },
            "vram": vram,
            "cpu": {
                "logical": self.snap.logical_cpus,
                "threads": c.cpu_threads,
                "reserved": self.reserved.cpu_threads,
            },
            "heavy_gpu": { "running": self.heavy_running, "slots": c.heavy_slots },
            "power": self.power,
            "running": running,
            "waiting": waiting,
            "warnings": self.events,
        })
    }
}

/// A ticket as JSON with extra fields merged in.
fn ticket_json(t: &Ticket, extra: Value) -> Value {
    let mut v = serde_json::to_value(t).unwrap_or(Value::Null);
    if let (Some(obj), Value::Object(more)) = (v.as_object_mut(), extra) {
        obj.extend(more);
    }
    v
}

/// Name of a running game, when the config defers heavy GPU jobs for games.
fn game_if_relevant(probe: &mut Probe, tickets: &[Ticket], cfg: &Config) -> Option<String> {
    let relevant = cfg.gpu.defer_for_games
        && tickets.iter().any(|t| t.state == TicketState::Waiting && t.request.gpu == GpuClass::Heavy);
    if !relevant {
        return None;
    }
    let exclude: Vec<u32> =
        tickets.iter().flat_map(|t| std::iter::once(t.owner.pid).chain(t.job_procs.iter().map(|p| p.pid))).collect();
    probe.detect_game(&exclude).ok().flatten()
}

pub fn status(json: bool) -> Result<i32> {
    let (paths, cfg) = load()?;
    let ledger = open_ledger(&paths)?;
    let tickets = ledger.tickets()?;
    let events = ledger.recent_events(STATUS_EVENTS)?;
    let mut probe = Probe::new(&cfg)?;
    let snap = probe.snapshot()?;
    let game = game_if_relevant(&mut probe, &tickets, &cfg);
    let view = StatusView::build(snap, tickets, events, game.as_deref(), &cfg, now_ms());
    if json {
        print_json(&view.to_json())?;
    } else {
        println!("{}", view.render());
    }
    Ok(0)
}

// ---------------------------------------------------------------------------------------------
// plan

pub fn plan(a: &RunArgs, json: bool) -> Result<i32> {
    let (paths, cfg) = load()?;
    let program = a.program.to_string_lossy().into_owned();
    let args: Vec<String> = a.args.iter().map(|s| s.to_string_lossy().into_owned()).collect();
    let resolved = platform::resolve_program(&program);
    let kind = match &a.kind {
        Some(k) => planner::normalize_kind(k),
        None => planner::derive_kind(&program, &args),
    };
    let ledger = open_ledger(&paths)?;
    let history = ledger.runs_for_kind(&kind, cfg.history.window)?;
    let plan = planner::plan(&kind, &a.declared, &history, &cfg);
    let tickets = ledger.tickets()?;
    let mut probe = Probe::new(&cfg)?;
    let snap = probe.snapshot()?;
    let now = now_ms();
    let candidate = Ticket {
        id: i64::MAX,
        owner: platform::current_process(),
        kind: kind.clone(),
        command: String::new(),
        request: plan.resources,
        session: a.session.clone(),
        state: TicketState::Waiting,
        enqueued_at_ms: now,
        started_at_ms: None,
        job_procs: Vec::new(),
        usage: LiveUsage::default(),
        exclusive: false,
    };
    // The candidate joins the back of the queue.
    let mut all = tickets;
    all.push(candidate.clone());
    let game = game_if_relevant(&mut probe, &all, &cfg);
    let (running, queue): (Vec<_>, Vec<_>) = all.into_iter().partition(|t| t.state == TicketState::Running);
    let decision = admission::decide(&candidate, &queue, &running, &snap, game.as_deref(), &cfg, now);

    if json {
        let (would_start, exclusive, idle, wait) = match &decision {
            Decision::Admit { exclusive } => (true, *exclusive, None, None),
            Decision::AdmitIdle { short } => (true, false, Some(short), None),
            Decision::Wait(info) => (false, false, None, Some(info)),
        };
        print_json(&json!({
            "kind": kind,
            "program": resolved,
            "plan": plan,
            "would_start": would_start,
            "exclusive": exclusive,
            "idle_admit": idle,
            "wait": wait,
        }))?;
        return Ok(0);
    }
    let verdict = match decision {
        Decision::Admit { exclusive: false } => "would start now".to_string(),
        Decision::Admit { exclusive: true } => "would start now, alone (larger than the machine)".to_string(),
        Decision::AdmitIdle { short } => {
            format!("would start now although {short} (memory held by programs outside rigsem)")
        }
        Decision::Wait(info) => {
            format!("would wait (position {} of {}): {}", info.position, info.waiting_total, info.reasons.join("; "))
        }
    };
    println!("rigsem: plan {kind}: {} ({}); {verdict}", resources(&plan.resources), source(&plan));
    if resolved.is_none() {
        println!("rigsem: warning: program not found: {program}");
    }
    Ok(0)
}

// ---------------------------------------------------------------------------------------------
// history and forget

pub fn history(kind: Option<&str>, json: bool) -> Result<i32> {
    let (paths, cfg) = load()?;
    let ledger = open_ledger(&paths)?;
    let now = now_ms();
    let Some(kind) = kind.map(planner::normalize_kind) else {
        let kinds = ledger.kinds()?;
        if json {
            print_json(&json!({ "kinds": kinds }))?;
        } else if kinds.is_empty() {
            println!("rigsem: no history yet");
        } else {
            let width = pad(kinds.iter().map(|k| k.kind.chars().count()));
            for k in &kinds {
                let runs = if k.runs == 1 { "run " } else { "runs" };
                println!("{:<width$}  {:>3} {runs}  last {} ago", k.kind, k.runs, ago(now, k.last_finished_at_ms));
            }
        }
        return Ok(0);
    };
    let runs = ledger.runs_for_kind(&kind, cfg.history.window)?;
    let plan = planner::plan(&kind, &Declared::default(), &runs, &cfg);
    if json {
        // `unmeasured`: the planner ignores the run (it measured almost nothing).
        let runs: Vec<Value> = runs
            .iter()
            .map(|r| {
                let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("unmeasured".into(), Value::Bool(planner::measured_almost_nothing(r)));
                }
                v
            })
            .collect();
        print_json(&json!({ "kind": kind, "runs": runs, "plan": plan }))?;
    } else if runs.is_empty() {
        println!("rigsem: no history for {kind}");
    } else {
        println!("rigsem: {kind}: plan {} ({})", resources(&plan.resources), source(&plan));
        for r in &runs {
            println!("{}", run_line(r, now));
        }
    }
    Ok(0)
}

fn run_line(r: &RunRecord, now: i64) -> String {
    let code = r.exit_code.map_or_else(|| "?".to_string(), |c| c.to_string());
    let mut l = format!(
        "{:>4} ago  {:>6}  exit {code}  RAM {} GB  CPU {:.1}",
        ago(now, r.finished_at_ms),
        dur(r.wall_ms),
        gb(r.peak_ram_mb),
        r.avg_cores
    );
    if r.peak_vram_mb > 0 {
        l.push_str(&format!("  VRAM {} GB", gb(r.peak_vram_mb)));
    }
    if r.avg_gpu_util >= 0.5 {
        l.push_str(&format!("  GPU {:.0}%{}", r.avg_gpu_util, if r.gpu_heavy { " heavy" } else { "" }));
    }
    if r.waited_ms >= 1000 {
        l.push_str(&format!("  waited {}", dur(r.waited_ms)));
    }
    if r.overuse {
        l.push_str("  overuse");
    }
    if planner::measured_almost_nothing(r) {
        l.push_str("  unmeasured");
    }
    l
}

pub fn forget(kind: &str) -> Result<i32> {
    let (paths, _) = load()?;
    let mut ledger = open_ledger(&paths)?;
    let kind = planner::normalize_kind(kind);
    match ledger.forget(&kind)? {
        0 => println!("rigsem: no history for {kind}"),
        n => println!("rigsem: forgot {kind} ({n} run{})", if n == 1 { "" } else { "s" }),
    }
    Ok(0)
}

// ---------------------------------------------------------------------------------------------
// doctor

fn check(name: &str, ok: bool, detail: impl Into<String>) -> Check {
    Check { name: name.to_string(), ok, detail: detail.into() }
}

fn rigsem_checks() -> Vec<Check> {
    let mut checks = Vec::new();
    let paths = match Paths::resolve() {
        Ok(p) => p,
        Err(e) => return vec![check("paths", false, format!("{e:#}"))],
    };
    let cfg = match Config::load(&paths.config_file) {
        Ok(cfg) => {
            let state = if paths.config_file.exists() { "valid" } else { "not found, using defaults" };
            checks.push(check("config", true, format!("{} ({state})", paths.config_file.display())));
            cfg
        }
        Err(e) => {
            checks.push(check("config", false, format!("{e:#}")));
            Config::default()
        }
    };
    checks.push(pattern_check(&cfg));
    if cfg.power.active() && !cfg!(any(target_os = "macos", target_os = "linux")) {
        checks.push(check("power config", true, "[power] rules are set, but only macOS and Linux read them; ignored here"));
    }
    let db = Ledger::open(&paths.db_file).and_then(|mut l| l.cleanup_stale(&platform::is_alive));
    checks.push(match db {
        Ok(_) => check("database", true, format!("{} (writable)", paths.db_file.display())),
        Err(e) => check("database", false, format!("{}: {e:#}", paths.db_file.display())),
    });
    checks.push(match platform::resolve_program("rigsem") {
        Some(p) => check("PATH", true, format!("rigsem found at {}", p.display())),
        None => check("PATH", false, "rigsem is not on PATH (the Claude Code hook calls it by name)"),
    });
    checks
}

/// Hook patterns are compiled the way the hook uses them (anchored; ignore patterns unanchored).
fn pattern_check(cfg: &Config) -> Check {
    let heavy = cfg.hook_patterns();
    let ignore = &cfg.hook.ignore_patterns;
    let invalid: Vec<&String> = heavy
        .iter()
        .filter(|p| regex::Regex::new(&format!("(?i)^(?:{p})")).is_err())
        .chain(ignore.iter().filter(|p| regex::Regex::new(&format!("(?i){p}")).is_err()))
        .collect();
    if invalid.is_empty() {
        check("hook patterns", true, format!("{} valid", heavy.len() + ignore.len()))
    } else {
        let list: Vec<&str> = invalid.iter().map(|s| s.as_str()).collect();
        let detail = format!(
            "invalid regex: {} (a bad pattern is skipped; a bad ignore pattern turns wrapping off)",
            list.join(", ")
        );
        check("hook patterns", false, detail)
    }
}

pub fn doctor(json: bool) -> Result<i32> {
    let mut checks = platform::doctor();
    checks.extend(rigsem_checks());
    let failed = checks.iter().filter(|c| !c.ok).count();
    if json {
        print_json(&json!({ "ok": failed == 0, "checks": checks }))?;
    } else {
        for c in &checks {
            println!("{:<5} {}: {}", if c.ok { "ok" } else { "FAIL" }, c.name, c.detail);
        }
        println!("rigsem: doctor: {} checks, {failed} failed", checks.len());
    }
    Ok(if failed == 0 { 0 } else { 1 })
}

// ---------------------------------------------------------------------------------------------
// config

pub fn config_path() -> Result<i32> {
    println!("{}", Paths::resolve()?.config_file.display());
    Ok(0)
}

pub fn config_show() -> Result<i32> {
    let (paths, cfg) = load()?;
    let origin = if paths.config_file.exists() { "" } else { " (not found; defaults)" };
    println!("# {}{origin}", paths.config_file.display());
    print!("{}", toml::to_string_pretty(&cfg).context("cannot render the config")?);
    Ok(0)
}

pub fn config_init() -> Result<i32> {
    let path = Paths::resolve()?.config_file;
    if path.exists() {
        println!("rigsem: {} already exists (left unchanged)", path.display());
        return Ok(0);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("cannot create {}", dir.display()))?;
    }
    std::fs::write(&path, Config::default_toml()).with_context(|| format!("cannot write {}", path.display()))?;
    println!("rigsem: wrote {}", path.display());
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{GpuInfo, GpuSnapshot, PlanSource, ProcId};

    fn snap(gpu: bool) -> SystemSnapshot {
        SystemSnapshot {
            ram_total_mb: 32358,
            ram_available_mb: 20000,
            logical_cpus: 12,
            gpu: gpu.then(|| GpuSnapshot {
                info: GpuInfo {
                    name: "RTX".into(),
                    adapter_id: "luid_0x0_0x1".into(),
                    dedicated_total_mb: 16282,
                    integrated: false,
                },
                dedicated_used_mb: 1000,
            }),
            power: Default::default(),
        }
    }

    fn cap(vram_is_ram: bool) -> Capacity {
        Capacity {
            ram_usable_mb: 30000,
            ram_free_now_mb: 14541,
            vram_usable_mb: 15000,
            vram_free_now_mb: 10035,
            cpu_threads: 12,
            heavy_slots: 1,
            vram_is_ram,
        }
    }

    fn ticket(id: i64, kind: &str, state: TicketState, req: Resources, usage: LiveUsage) -> Ticket {
        Ticket {
            id,
            owner: ProcId { pid: 900 + id as u32, start_time: 1 },
            kind: kind.into(),
            command: "cmd".into(),
            request: req,
            session: None,
            state,
            enqueued_at_ms: 1_000,
            started_at_ms: (state == TicketState::Running).then_some(10_000),
            job_procs: if state == TicketState::Running { vec![ProcId { pid: 1234, start_time: 2 }] } else { vec![] },
            usage,
            exclusive: false,
        }
    }

    fn view(running: Vec<Ticket>, waiting: Vec<(Ticket, Vec<String>)>, events: Vec<Event>, gpu: bool) -> StatusView {
        let reserved = Resources {
            ram_mb: running.iter().map(|t| t.request.ram_mb).sum(),
            vram_mb: running.iter().map(|t| t.request.vram_mb).sum(),
            cpu_threads: running.iter().map(|t| t.request.cpu_threads).sum(),
            gpu: GpuClass::None,
        };
        let heavy_running = running.iter().filter(|t| t.request.gpu == GpuClass::Heavy).count();
        StatusView {
            snap: snap(gpu),
            cap: cap(!gpu),
            reserved,
            heavy_running,
            running,
            waiting,
            events,
            power: None,
            now_ms: 161_000,
        }
    }

    #[test]
    fn status_idle() {
        assert_eq!(
            view(vec![], vec![], vec![], true).render(),
            "rigsem: idle | RAM 14.2 GB free of 31.6 | VRAM 9.8 GB free of 15.9 | CPU 12 threads"
        );
        assert_eq!(view(vec![], vec![], vec![], false).render(), "rigsem: idle | RAM 14.2 GB free of 31.6 | CPU 12 threads");
    }

    #[test]
    fn status_busy() {
        let build = ticket(
            12,
            "cargo:build",
            TicketState::Running,
            Resources { ram_mb: 2458, vram_mb: 0, cpu_threads: 4, gpu: GpuClass::None },
            LiveUsage { ram_mb: 2150, vram_mb: 0, cpu_cores: 3.6, gpu_util_percent: 0.0 },
        );
        let train = ticket(
            13,
            "python:train.py",
            TicketState::Waiting,
            Resources { ram_mb: 4096, vram_mb: 8192, cpu_threads: 1, gpu: GpuClass::Heavy },
            LiveUsage::default(),
        );
        let ev = Event {
            at_ms: 41_000,
            kind: "cargo:build".into(),
            ticket: Some(12),
            message: "cargo:build uses 2.5 GB RAM, reserved 2.0 GB".into(),
        };
        let v = view(vec![build], vec![(train, vec!["VRAM: needs 8.0 GB, 5.1 GB free".into()])], vec![ev], true);
        assert_eq!(
            v.render(),
            "rigsem: RAM 14.2 GB free of 31.6 (reserved 2.4) | VRAM 9.8 GB free of 15.9 (reserved 0.0) | CPU 4/12 reserved | heavy GPU 0/1\n\
             running  #12 cargo:build       2m31s  RAM 2.1/2.4 GB  CPU 3.6/4  pid 1234\n\
             waiting  #13 python:train.py   2m40s  VRAM: needs 8.0 GB, 5.1 GB free\n\
             warning  2m ago  cargo:build uses 2.5 GB RAM, reserved 2.0 GB"
        );
        let j = v.to_json();
        assert_eq!(j["idle"], false);
        assert_eq!(j["running"][0]["kind"], "cargo:build");
        assert_eq!(j["running"][0]["age_ms"], 151_000);
        assert_eq!(j["running"][0]["request"]["cpu_threads"], 4);
        assert_eq!(j["waiting"][0]["reasons"][0], "VRAM: needs 8.0 GB, 5.1 GB free");
        assert_eq!(j["waiting"][0]["waited_ms"], 160_000);
        assert_eq!(j["vram"]["total_mb"], 16282);
        assert_eq!(j["cpu"]["reserved"], 4);
        assert_eq!(j["warnings"][0]["message"], "cargo:build uses 2.5 GB RAM, reserved 2.0 GB");
    }

    #[test]
    fn status_running_extras() {
        let mut t = ticket(
            3,
            "ollama:run:llama3:8b",
            TicketState::Running,
            Resources { ram_mb: 1024, vram_mb: 6144, cpu_threads: 2, gpu: GpuClass::Heavy },
            LiveUsage { ram_mb: 512, vram_mb: 5120, cpu_cores: 1.0, gpu_util_percent: 80.0 },
        );
        t.exclusive = true;
        t.job_procs.clear();
        let v = view(vec![t], vec![], vec![], false);
        let text = v.render();
        assert!(text.starts_with("rigsem: RAM 14.2 GB free of 31.6 (reserved 7.0) | CPU 2/12 reserved\n"), "{text}");
        assert!(text.ends_with("VRAM 5.0/6.0 GB  GPU heavy  exclusive  pid 903"), "{text}");
        assert_eq!(v.to_json()["vram"], Value::Null);
    }

    #[test]
    fn history_lines() {
        let r = RunRecord {
            kind: "k".into(),
            finished_at_ms: 0,
            wall_ms: 42_000,
            waited_ms: 130_000,
            exit_code: Some(0),
            planned: Resources::default(),
            plan_source: PlanSource::Default,
            peak_ram_mb: 2355,
            peak_commit_mb: 0,
            avg_cores: 5.1,
            peak_cores: 6.0,
            peak_vram_mb: 1229,
            peak_vram_shared_mb: 0,
            avg_gpu_util: 71.0,
            gpu_heavy: true,
            gpu_measured: true,
            overuse: true,
        };
        assert_eq!(
            run_line(&r, 7_200_000),
            "  2h ago     42s  exit 0  RAM 2.3 GB  CPU 5.1  VRAM 1.2 GB  GPU 71% heavy  waited 2m10s  overuse"
        );
        let quiet = RunRecord { peak_vram_mb: 0, avg_gpu_util: 0.0, waited_ms: 0, overuse: false, ..r };
        assert_eq!(run_line(&quiet, 30_000), " 30s ago     42s  exit 0  RAM 2.3 GB  CPU 5.1");
        let unmeasured = RunRecord { wall_ms: 473_000, peak_ram_mb: 10, avg_cores: 0.0, ..quiet };
        assert_eq!(run_line(&unmeasured, 30_000), " 30s ago   7m53s  exit 0  RAM 0.0 GB  CPU 0.0  unmeasured");
    }

    #[test]
    fn pattern_check_reports_bad_regexes() {
        let mut c = Config::default();
        assert!(pattern_check(&c).ok);
        c.hook.extra_patterns = vec!["(x".into()];
        c.hook.ignore_patterns = vec!["ok".into(), "[y".into()];
        let ch = pattern_check(&c);
        assert!(!ch.ok);
        assert!(ch.detail.starts_with("invalid regex: (x, [y "), "{}", ch.detail);
    }

    #[test]
    fn ticket_json_merges() {
        let t = ticket(1, "k", TicketState::Waiting, Resources::default(), LiveUsage::default());
        let v = ticket_json(&t, json!({ "x": 1 }));
        assert_eq!(v["x"], 1);
        assert_eq!(v["kind"], "k");
        assert_eq!(v["state"], "waiting");
    }
}
