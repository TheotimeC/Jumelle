//! `jumelle`: sync a Windows folder with a WSL folder from the command line.

mod config;
mod setup;

use clap::{Args, Parser, Subcommand};
use config::{Resolved, SyncArgs};
use jumelle::{Progress, Session, Side, SyncReport, human_bytes};
use std::{
    io::{self, IsTerminal, Write},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Fast, safe file sync between a Windows folder and a WSL folder.
///
/// Settings come from command-line flags, then from `jumelle.toml` in the current
/// directory (or the file given with --config). Run `jumelle init` to create one.
#[derive(Parser)]
#[command(name = "jumelle", version, propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sync once and exit. Exit code: 0 converged, 1 conflicts or skipped paths, 2 error.
    Sync(SyncArgs),
    /// Keep syncing: one round every --interval, reusing the same peer and caches.
    Watch {
        #[command(flatten)]
        sync: SyncArgs,
        /// Time between rounds, e.g. 500ms, 2s, 1m.
        #[arg(long, default_value = "2s", value_parser = config::parse_duration)]
        interval: Duration,
    },
    /// Write a commented jumelle.toml in the current directory.
    Init(InitArgs),
    /// Copy the Linux peer binary into WSL (no Rust toolchain needed there).
    InstallPeer(setup::InstallArgs),
    /// Check WSL, the peer and both folders, and explain what is wrong.
    Doctor(SyncArgs),
}

#[derive(Args)]
struct InitArgs {
    /// Windows folder to sync (default: current directory).
    windows: Option<std::path::PathBuf>,
    /// Linux folder, absolute or ~/... (default: ~/<name of the Windows folder>).
    linux: Option<String>,
    /// Overwrite an existing jumelle.toml.
    #[arg(long)]
    force: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let result = match cli.command {
        Command::Sync(args) => run_sync(&args),
        Command::Watch { sync, interval } => run_watch(&sync, interval),
        Command::Init(args) => config::init(args.windows, args.linux, args.force).map(|()| 0),
        Command::InstallPeer(args) => setup::install_peer(&args).map(|()| 0),
        Command::Doctor(args) => setup::doctor(&args),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

/// Live progress on stderr, only when it is a terminal.
fn progress(quiet: bool, verbose: bool) -> impl Fn(&Progress<'_>) + Send + Sync + 'static {
    let tty = io::stderr().is_terminal() && !quiet;
    let done = Arc::new(AtomicU64::new(0));
    let total = Arc::new(AtomicU64::new(0));
    let last = std::sync::Mutex::new(Instant::now());
    move |event| match event {
        Progress::Planned {
            to_windows,
            to_wsl,
            bytes,
        } => {
            total.store(*bytes, Ordering::Relaxed);
            done.store(0, Ordering::Relaxed);
            if !quiet && (to_windows + to_wsl) > 0 {
                eprintln!(
                    "copying {to_windows} file(s) to Windows and {to_wsl} to WSL ({})",
                    human_bytes(*bytes)
                );
            }
        }
        Progress::Copied { path, to, bytes } => {
            let sum = done.fetch_add(*bytes, Ordering::Relaxed) + bytes;
            if verbose {
                let arrow = if *to == Side::Windows { "<-" } else { "->" };
                eprintln!("  {arrow} {path}");
            } else if tty {
                let mut last = last.lock().unwrap_or_else(|e| e.into_inner());
                if last.elapsed() > Duration::from_millis(200) {
                    *last = Instant::now();
                    let all = total.load(Ordering::Relaxed).max(1);
                    eprint!("\r  {:>3}% {}   ", sum * 100 / all, human_bytes(sum));
                    let _ = io::stderr().flush();
                }
            }
        }
        _ => {}
    }
}

fn connect(r: &Resolved) -> io::Result<Session> {
    let options = r.options.clone().on_progress(progress(r.quiet, r.verbose));
    r.pair.connect(r.transport, options)
}

fn run_sync(args: &SyncArgs) -> io::Result<u8> {
    let r = config::resolve(args)?;
    let report = connect(&r)?.sync()?;
    if io::stderr().is_terminal() && !r.quiet && !r.verbose {
        eprint!("\r                    \r");
    }
    print_report(&report, &r);
    Ok(if report.is_converged() { 0 } else { 1 })
}

fn run_watch(args: &SyncArgs, interval: Duration) -> io::Result<u8> {
    let r = config::resolve(args)?;
    if !r.quiet {
        eprintln!(
            "watching {} <-> {} every {interval:?} (Ctrl+C to stop)",
            r.pair.windows_root.display(),
            r.pair.linux_root
        );
    }
    let mut session: Option<Session> = None;
    let mut backoff = interval;
    let mut last_issues: Vec<String> = Vec::new();
    loop {
        let started = Instant::now();
        let outcome = match session.as_mut() {
            Some(s) => s.sync(),
            None => connect(&r).and_then(|mut s| {
                let report = s.sync();
                session = Some(s);
                report
            }),
        };
        match outcome {
            Ok(report) => {
                backoff = interval;
                // Print when files moved or when the list of problems changed, so a
                // persistent conflict is reported once, not every round.
                let issues: Vec<String> = report
                    .conflicts
                    .iter()
                    .map(ToString::to_string)
                    .chain(report.skipped.iter().map(ToString::to_string))
                    .collect();
                let changed = report.to_windows + report.to_wsl > 0 || issues != last_issues;
                last_issues = issues;
                if r.json || changed || r.verbose {
                    print_report(&report, &r);
                }
            }
            Err(e) => {
                // WSL restarted, laptop resumed...: reconnect with a growing delay.
                eprintln!("sync failed: {e}; retrying in {backoff:?}");
                session = None;
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(60));
                continue;
            }
        }
        if let Some(rest) = interval.checked_sub(started.elapsed()) {
            std::thread::sleep(rest);
        }
    }
}

fn print_report(report: &SyncReport, r: &Resolved) {
    if r.json {
        println!("{}", config::report_json(report));
        return;
    }
    if r.quiet && report.is_converged() {
        return;
    }
    println!("{report}");
    let limit = if r.verbose { usize::MAX } else { 20 };
    if !report.conflicts.is_empty() {
        println!("conflicts (different on both sides, both kept):");
        for c in report.conflicts.iter().take(limit) {
            println!("  {c}");
        }
        more(report.conflicts.len(), limit);
    }
    if !report.skipped.is_empty() {
        println!("skipped:");
        for s in report.skipped.iter().take(limit) {
            println!("  {s}");
        }
        more(report.skipped.len(), limit);
    }
    if report.dry_run && r.verbose {
        for c in &report.copied {
            println!(
                "  would copy to {}: {} ({})",
                c.to,
                c.path,
                human_bytes(c.bytes)
            );
        }
    }
}

fn more(total: usize, shown: usize) {
    if total > shown {
        println!("  ... and {} more (use --verbose or --json)", total - shown);
    }
}
