//! Command-line interface (clap). See docs/DESIGN.md "Commands".

use crate::commands;
use crate::config::{Config, Paths};
use crate::hook;
use crate::planner::{parse_gpu_class, parse_size_mb};
use crate::runner::{self, RunArgs};
use crate::types::{Declared, GpuClass};
use anyhow::Result;
use clap::{Args, Parser, Subcommand};
use std::ffi::OsString;
use std::io::Read;

#[derive(Debug, Parser)]
#[command(
    name = "rigsem",
    version,
    about = "A local resource semaphore for AI coding agents: heavy jobs reserve CPU, RAM and VRAM, \
             wait in a queue when the PC is full, and learn their real usage.",
    propagate_version = true
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a job: reserve, wait in the queue if the PC is full, measure, remember.
    Run(RunCmd),
    /// Capacity, running and waiting jobs, recent warnings.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Show the plan for a command and whether it would start now, without running it.
    Plan(PlanCmd),
    /// Kinds with run counts; with KIND, its recent runs and current plan.
    History {
        kind: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Delete the history of a kind.
    Forget { kind: String },
    /// Check the platform, config, database and PATH.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// Config file location, effective values, or a commented default file.
    Config {
        #[command(subcommand)]
        action: ConfigCmd,
    },
    /// Claude Code hook entry points (JSON on stdin, JSON on stdout).
    Hook {
        #[command(subcommand)]
        event: HookCmd,
    },
}

#[derive(Debug, Subcommand)]
enum ConfigCmd {
    /// Print the config file path.
    Path,
    /// Print the effective config as TOML.
    Show,
    /// Write the commented default config if none exists.
    Init,
}

#[derive(Debug, Subcommand)]
enum HookCmd {
    /// PreToolUse: wrap heavy Bash/PowerShell commands in `rigsem run`.
    Pretooluse,
    /// SessionStart/SubagentStart: a one-line state summary.
    Context,
}

/// What a job declares about itself (shared by `run` and `plan`).
#[derive(Debug, Args)]
struct JobFlags {
    /// Name of the job kind (default: derived from the command).
    #[arg(long)]
    kind: Option<String>,
    /// Estimated RAM, e.g. 4G or 512M (a bare number means GB).
    #[arg(long, value_name = "SIZE", value_parser = parse_size_mb)]
    ram: Option<u64>,
    /// Estimated dedicated VRAM, e.g. 6G.
    #[arg(long, value_name = "SIZE", value_parser = parse_size_mb)]
    vram: Option<u64>,
    /// Estimated CPU threads.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    cpu: Option<u32>,
    /// GPU use: none, light or heavy (heavy jobs take a limited GPU slot).
    #[arg(long, value_name = "CLASS", value_parser = parse_gpu_class)]
    gpu: Option<GpuClass>,
    /// Use the declared values even when history exists.
    #[arg(long = "override")]
    override_history: bool,
    /// Label of the caller, e.g. a Claude Code session id.
    #[arg(long)]
    session: Option<String>,
}

#[derive(Debug, Args)]
struct RunCmd {
    #[command(flatten)]
    job: JobFlags,
    /// No summary line at the end.
    #[arg(long, short)]
    quiet: bool,
    /// Windows: let programs that need CREATE_BREAKAWAY_FROM_JOB start children outside the job.
    /// Those children may go unmeasured, and Git Bash then runs every program outside the job.
    #[arg(long)]
    allow_breakaway: bool,
    /// macOS and Linux: keep the machine from idle-sleeping while this job runs (ignored on Windows).
    #[arg(long)]
    keep_awake: bool,
    /// The program and its arguments, passed through untouched.
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    command: Vec<OsString>,
}

impl RunCmd {
    fn into_run_args(self) -> RunArgs {
        RunArgs {
            allow_breakaway: self.allow_breakaway,
            keep_awake: self.keep_awake,
            ..self.job.into_run_args(self.command, self.quiet)
        }
    }
}

#[derive(Debug, Args)]
struct PlanCmd {
    #[command(flatten)]
    job: JobFlags,
    #[arg(long)]
    json: bool,
    #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true, value_name = "COMMAND")]
    command: Vec<OsString>,
}

impl JobFlags {
    fn into_run_args(self, command: Vec<OsString>, quiet: bool) -> RunArgs {
        let mut words = command.into_iter();
        RunArgs {
            kind: self.kind,
            declared: Declared {
                ram_mb: self.ram,
                vram_mb: self.vram,
                cpu_threads: self.cpu,
                gpu: self.gpu,
                override_history: self.override_history,
            },
            session: self.session,
            quiet,
            allow_breakaway: false,
            keep_awake: false,
            program: words.next().unwrap_or_default(),
            args: words.collect(),
        }
    }
}

/// Parse arguments, dispatch, and return the process exit code.
pub fn main() -> Result<i32> {
    let args: Vec<OsString> = std::env::args_os().collect();
    match Cli::try_parse_from(&args) {
        Ok(cli) => dispatch(cli),
        // A plugin may call a hook subcommand this exe does not know yet; an error exit there
        // (clap uses 2) would block the tool call. Hooks fail open: no output, exit 0.
        Err(e) if is_hook_call(&args) && e.use_stderr() => Ok(0),
        Err(e) => e.exit(),
    }
}

/// `rigsem hook ...`, whatever follows.
fn is_hook_call(args: &[OsString]) -> bool {
    args.get(1).is_some_and(|a| a == "hook")
}

fn dispatch(cli: Cli) -> Result<i32> {
    match cli.command {
        Command::Run(c) => runner::run(c.into_run_args()),
        Command::Status { json } => commands::status(json),
        Command::Plan(c) => commands::plan(&c.job.into_run_args(c.command, false), c.json),
        Command::History { kind, json } => commands::history(kind.as_deref(), json),
        Command::Forget { kind } => commands::forget(&kind),
        Command::Doctor { json } => commands::doctor(json),
        Command::Config { action: ConfigCmd::Path } => commands::config_path(),
        Command::Config { action: ConfigCmd::Show } => commands::config_show(),
        Command::Config { action: ConfigCmd::Init } => commands::config_init(),
        Command::Hook { event } => {
            run_hook(event);
            Ok(0)
        }
    }
}

/// Hooks fail open: any problem means no output and exit code 0.
fn run_hook(event: HookCmd) {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return;
    }
    let Some(cfg) = Paths::resolve().ok().and_then(|p| Config::load(&p.config_file).ok()) else { return };
    let out = match event {
        HookCmd::Pretooluse => hook::pre_tool_use(&input, &cfg),
        HookCmd::Context => hook::session_context(&input, &cfg),
    };
    if let Some(json) = out {
        println!("{json}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("rigsem").chain(args.iter().copied()))
    }

    fn run_args(args: &[&str]) -> RunArgs {
        match parse(args).unwrap().command {
            Command::Run(c) => c.into_run_args(),
            other => panic!("not run: {other:?}"),
        }
    }

    fn strs(v: &[OsString]) -> Vec<&str> {
        v.iter().map(|s| s.to_str().unwrap()).collect()
    }

    #[test]
    fn run_passes_child_args_through() {
        let a = run_args(&["run", "--kind", "k", "--ram", "4G", "--", "cargo", "build", "--release", "-q"]);
        assert_eq!(a.kind.as_deref(), Some("k"));
        assert_eq!(a.declared.ram_mb, Some(4096));
        assert_eq!(a.program, "cargo");
        assert_eq!(strs(&a.args), ["build", "--release", "-q"]);
        assert!(!a.quiet);
        assert!(!a.allow_breakaway);
    }

    #[test]
    fn run_keep_awake() {
        assert!(!run_args(&["run", "--", "make"]).keep_awake);
        let a = run_args(&["run", "--keep-awake", "--", "make", "--keep-awake"]);
        assert!(a.keep_awake);
        assert_eq!(strs(&a.args), ["--keep-awake"]);
    }

    #[test]
    fn run_allow_breakaway() {
        let a = run_args(&["run", "--allow-breakaway", "--", "setup.exe", "--allow-breakaway"]);
        assert!(a.allow_breakaway);
        assert_eq!(a.program, "setup.exe");
        assert_eq!(strs(&a.args), ["--allow-breakaway"]);
    }

    #[test]
    fn run_without_double_dash() {
        let a = run_args(&["run", "-q", "cargo", "build", "--quiet", "--", "--kind", "x"]);
        assert!(a.quiet);
        assert_eq!(a.kind, None);
        assert_eq!(a.program, "cargo");
        assert_eq!(strs(&a.args), ["build", "--quiet", "--", "--kind", "x"]);
    }

    #[test]
    fn run_child_starting_with_dash() {
        let a = run_args(&["run", "--", "-weird", "--help"]);
        assert_eq!(a.program, "-weird");
        assert_eq!(strs(&a.args), ["--help"]);
    }

    #[test]
    fn run_all_flags() {
        let a = run_args(&[
            "run",
            "--vram",
            "6g",
            "--cpu",
            "8",
            "--gpu",
            "heavy",
            "--override",
            "--session",
            "s1",
            "--",
            "python",
            "x.py",
        ]);
        assert_eq!(
            a.declared,
            Declared {
                ram_mb: None,
                vram_mb: Some(6144),
                cpu_threads: Some(8),
                gpu: Some(GpuClass::Heavy),
                override_history: true
            }
        );
        assert_eq!(a.session.as_deref(), Some("s1"));
    }

    #[test]
    fn hook_rewrites_parse() {
        // The exact shapes the hook produces (after the shell removed the quotes).
        let a = run_args(&[
            "run",
            "--kind",
            "cargo:build",
            "--session",
            "abc",
            "--",
            "C:\\Git\\usr\\bin\\bash.exe",
            "-c",
            "cargo build",
        ]);
        assert_eq!(strs(&a.args), ["-c", "cargo build"]);
        let a = run_args(&[
            "run",
            "--kind",
            "k",
            "--",
            "C:\\pwsh.exe",
            "-NoProfile",
            "-NonInteractive",
            "-EncodedCommand",
            "ZQBjAGgAbwA=",
        ]);
        assert_eq!(strs(&a.args), ["-NoProfile", "-NonInteractive", "-EncodedCommand", "ZQBjAGgAbwA="]);
        // Windows PowerShell 5.1 may drop the `--` when calling a native program.
        let a = run_args(&["run", "--kind", "k", "C:\\pwsh.exe", "-NoProfile"]);
        assert_eq!(a.program, "C:\\pwsh.exe");
        assert_eq!(strs(&a.args), ["-NoProfile"]);
    }

    #[test]
    fn bad_values_are_rejected() {
        assert!(parse(&["run", "--ram", "lots", "--", "x"]).is_err());
        assert!(parse(&["run", "--cpu", "0", "--", "x"]).is_err());
        assert!(parse(&["run", "--gpu", "ultra", "--", "x"]).is_err());
        assert!(parse(&["run"]).is_err());
        assert!(parse(&["plan"]).is_err());
    }

    #[test]
    fn other_commands_parse() {
        assert!(matches!(parse(&["status", "--json"]).unwrap().command, Command::Status { json: true }));
        assert!(matches!(parse(&["history"]).unwrap().command, Command::History { kind: None, json: false }));
        assert!(
            matches!(parse(&["history", "cargo:build", "--json"]).unwrap().command, Command::History { kind: Some(k), json: true } if k == "cargo:build")
        );
        assert!(matches!(parse(&["forget", "x"]).unwrap().command, Command::Forget { .. }));
        assert!(matches!(parse(&["doctor", "--json"]).unwrap().command, Command::Doctor { json: true }));
        assert!(matches!(parse(&["config", "init"]).unwrap().command, Command::Config { action: ConfigCmd::Init }));
        assert!(matches!(parse(&["hook", "pretooluse"]).unwrap().command, Command::Hook { event: HookCmd::Pretooluse }));
        assert!(matches!(parse(&["hook", "context"]).unwrap().command, Command::Hook { event: HookCmd::Context }));
        match parse(&["plan", "--json", "--ram", "1G", "--", "make", "-j8"]).unwrap().command {
            Command::Plan(c) => {
                assert!(c.json);
                let a = c.job.into_run_args(c.command, false);
                assert_eq!((a.program.to_str(), strs(&a.args)), (Some("make"), vec!["-j8"]));
            }
            other => panic!("{other:?}"),
        }
        let v = parse(&["--version"]).unwrap_err();
        assert_eq!(v.kind(), clap::error::ErrorKind::DisplayVersion);
    }

    #[test]
    fn clap_definition_is_valid() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
