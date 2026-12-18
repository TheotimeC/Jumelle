//! `jumelle`: sync a Windows folder with a WSL folder from the command line.

mod config;
mod decide;
mod restore;
mod setup;
mod status;

use clap::{Args, Parser, Subcommand};
use config::{Resolved, SyncArgs};
use jumelle::{
    Progress, Session, Side, StopToken, SyncReport, WatchEvent, WatchMode, WatchOptions,
    human_bytes, printable,
    status::{Reporter, SessionInfo},
    watch,
};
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
/// directory (or the file given with --config).
///
/// From your Windows project folder, run `jumelle watch --wsl '~/app'`.
/// Run `jumelle install-peer` once for the WSL distribution you use.
#[derive(Parser)]
#[command(name = "jumelle", version, propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Sync once and exit: copies creations and edits, applies deletions (into
    /// .jumelle/trash), resolves conflicts by policy. Exit code: 0 in sync (resolved
    /// conflicts included), 1 unresolved conflicts or skipped paths (including deletions
    /// held by the mass-deletion guard), 2 error (including a tree identity mismatch).
    Sync(SyncArgs),
    /// Keep syncing as files change on either side, reusing the same peer and caches.
    Watch {
        #[command(flatten)]
        sync: SyncArgs,
        /// Time between full rounds when change events are off or unavailable, e.g. 500ms,
        /// 2s, 1m.
        #[arg(long, value_parser = config::parse_duration)]
        interval: Option<Duration>,
        /// Quiet time after the last change before syncing (default 100ms).
        #[arg(long, value_parser = config::parse_duration)]
        debounce: Option<Duration>,
        /// Never wait longer than this after the first change of a burst (default 1s).
        #[arg(long, value_parser = config::parse_duration)]
        max_delay: Option<Duration>,
        /// Full scan at least this often, as a safety net (default 5m; "never" disables).
        #[arg(long, value_name = "TIME")]
        rescan: Option<String>,
        /// Do not use change events: one full round every --interval.
        #[arg(long)]
        poll: bool,
    },
    /// Write a commented jumelle.toml in the current directory.
    Init(InitArgs),
    /// Copy the Linux peer binary into WSL (no Rust toolchain needed there).
    InstallPeer(setup::InstallArgs),
    /// Check WSL, the peer and both folders, and explain what is wrong.
    Doctor(SyncArgs),
    /// List the versions a sync deleted or replaced (kept in .jumelle/trash and
    /// .jumelle/conflicts on each side), or put one back without replacing anything. A
    /// restored file is copied to the other side by the next sync.
    ///
    /// Examples: `jumelle restore --list`, `jumelle restore --list src/`,
    /// `jumelle restore src/main.rs`, `jumelle restore trash/<batch>/src/main.rs --to
    /// src/main.old.rs`.
    Restore(restore::RestoreArgs),
    /// Show what the last or running `sync`/`watch` of this pair reports in its
    /// status.json: state, last round, conflicts, blocked paths, held deletions. Reads a
    /// file only: takes no lock and starts no peer. A session that stopped, or whose
    /// heartbeat is older than three intervals, is shown as offline. Exit code: 0 synced, 1
    /// syncing, pending, conflict or offline, 2 error or no status.
    Status(status::StatusArgs),
    /// List what waits for a decision, from the last sync: conflicts frozen by their
    /// policy (with both versions) and deletions held by the mass-deletion guard (with
    /// their lot id). Needs no WSL and works while `watch` runs. Exit code: 1 if a
    /// conflict is frozen, 0 otherwise.
    Conflicts(decide::ConflictsArgs),
    /// Resolve a frozen conflict: keep alpha's (Windows) or beta's (WSL) version on both
    /// sides; the other version goes to its side's .jumelle/conflicts first. Refused if
    /// either side changed the file since it was reported. Exit code: 0 resolved, 2
    /// refused or error.
    ///
    /// Example: `jumelle resolve Cargo.lock --keep alpha`.
    Resolve(decide::ResolveArgs),
    /// Apply the deletions the mass-deletion guard held back, by the lot id the sync
    /// reported: only those whose files both sides still hold as they were; anything
    /// changed since is synced as usual. Exit codes as for sync; 2 if the lot is not the
    /// one waiting (unknown, applied or superseded by a newer sync).
    Approve(decide::ApproveArgs),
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
        Command::Watch {
            sync,
            interval,
            debounce,
            max_delay,
            rescan,
            poll,
        } => {
            let rescan = rescan
                .map(|text| config::parse_rescan(&text))
                .transpose()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e));
            rescan.and_then(|rescan| {
                run_watch(&sync, |o: &mut WatchOptions| {
                    if let Some(d) = interval {
                        o.poll_interval = d;
                    }
                    if let Some(d) = debounce {
                        o.debounce = d;
                    }
                    if let Some(d) = max_delay {
                        o.max_delay = d;
                    }
                    if let Some(r) = rescan {
                        o.rescan = r;
                    }
                    o.events &= !poll;
                })
            })
        }
        Command::Init(args) => config::init(args.windows, args.linux, args.force).map(|()| 0),
        Command::InstallPeer(args) => setup::install_peer(&args).map(|()| 0),
        Command::Doctor(args) => setup::doctor(&args),
        Command::Restore(args) => restore::run(&args),
        Command::Status(args) => status::run(&args),
        Command::Conflicts(args) => decide::conflicts(&args),
        Command::Resolve(args) => decide::resolve(&args),
        Command::Approve(args) => decide::approve(&args),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            // Errors can quote what the peer said: never let it drive the terminal.
            eprintln!("error: {}", printable(&e.to_string()));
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
                eprintln!("  {arrow} {}", printable(path));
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

/// The progress shown on the terminal and, if any, the reporter's progress hook.
fn hooks(
    r: &Resolved,
    reporter: Option<&Reporter>,
) -> impl Fn(&Progress<'_>) + Send + Sync + 'static {
    let show = progress(r.quiet, r.verbose);
    let report = reporter.map(Reporter::progress_hook);
    move |event| {
        show(event);
        if let Some(report) = &report {
            report(event);
        }
    }
}

/// The reporter that keeps the pair's status.json (ADR 0018), unless nothing is saved
/// for the pair (no state folder) or nothing will change (a dry run).
fn reporter(r: &Resolved, command: &str) -> Option<Reporter> {
    (r.state_dir.is_some() && !r.dry_run).then(|| {
        Reporter::new(
            SessionInfo::new(
                command,
                &r.pair.windows_root.display().to_string(),
                &r.pair.linux_root,
                &r.pair.distribution,
            ),
            r.status,
        )
    })
}

/// Connects; the reporter starts writing once the session holds the pair lock.
fn connect(r: &Resolved, reporter: Option<&Reporter>) -> io::Result<Session> {
    let options = r.options.clone().on_progress(hooks(r, reporter));
    let session = r.pair.connect(r.transport, options)?;
    if let Some(reporter) = reporter {
        if let Some(file) = session.status_file() {
            reporter.attach(file);
        }
        reporter.connected();
    }
    Ok(session)
}

fn run_sync(args: &SyncArgs) -> io::Result<u8> {
    let r = config::resolve(args)?;
    let reporter = reporter(&r, "sync");
    let mut session = connect(&r, reporter.as_ref())?;
    let result = session.sync();
    if let Some(reporter) = &reporter {
        reporter.sync_result(&result);
        // Before the session releases the pair lock.
        reporter.finish();
    }
    drop(session);
    let report = result?;
    if io::stderr().is_terminal() && !r.quiet && !r.verbose {
        eprint!("\r                    \r");
    }
    print_report(&report, &r);
    Ok(if report.is_converged() { 0 } else { 1 })
}

fn run_watch(args: &SyncArgs, tune: impl FnOnce(&mut WatchOptions)) -> io::Result<u8> {
    let r = config::resolve(args)?;
    let mut options = r.watch.clone();
    tune(&mut options);
    if !r.quiet {
        eprintln!(
            "watching {} <-> {} (Ctrl+C to stop)",
            r.pair.windows_root.display(),
            r.pair.linux_root
        );
    }
    // `--reset-state` applies to the first session only: a reconnection must not forget
    // what the rounds since then agreed on.
    // Both share one lock slot: a reconnection keeps the pair locked (ADR 0011).
    let base = r.options.clone().keep_pair_lock();
    let reset = base.clone();
    let later = base.reset_state(false);
    let first = std::cell::Cell::new(true);
    let stop = StopToken::new();
    let refused = std::cell::RefCell::new(None);
    let reporter = reporter(&r, "watch");
    let watched = watch(
        || {
            let options = if first.replace(false) { &reset } else { &later };
            let options = options.clone().on_progress(hooks(&r, reporter.as_ref()));
            let session = r.pair.connect(r.transport, options)?;
            if let Some(reporter) = &reporter {
                if let Some(file) = session.status_file() {
                    reporter.attach(file);
                }
                reporter.connected();
            }
            Ok(session)
        },
        &options,
        &stop,
        |event| {
            if let Some(reporter) = &reporter {
                reporter.watch_event(&event);
            }
            on_watch_event(event, &r, &options, &stop, &refused);
        },
    );
    // While the pair is still locked (the lock slot of `reset` and `later`).
    if let Some(reporter) = &reporter {
        reporter.finish();
    }
    watched?;
    match refused.into_inner() {
        Some(e) => Err(e),
        None => Ok(0),
    }
}

/// What `jumelle watch` prints for each watch event.
fn on_watch_event(
    event: WatchEvent<'_>,
    r: &Resolved,
    options: &WatchOptions,
    stop: &StopToken,
    refused: &std::cell::RefCell<Option<io::Error>>,
) {
    match event {
        WatchEvent::Mode(mode) if !r.quiet => match mode {
            WatchMode::Events => eprintln!(
                "following changes on both sides (settle {:?}, full rescan {})",
                options.debounce,
                options
                    .rescan
                    .map_or("never".to_owned(), |d| format!("every {d:?}")),
            ),
            WatchMode::Polling { reason } if reason.is_empty() => {
                eprintln!("polling every {:?}", options.poll_interval)
            }
            WatchMode::Polling { reason } => eprintln!(
                "{}; polling every {:?} instead of following changes",
                printable(reason),
                options.poll_interval
            ),
        },
        WatchEvent::Round(round) => {
            // Print when files moved or when the list of problems changed, so a
            // persistent conflict is reported once, not every round.
            let report = &round.report;
            if r.json
                || r.verbose
                || report.to_windows + report.to_wsl > 0
                || !report.deleted.is_empty()
                || !report.resolved.is_empty()
                || !report.moved.is_empty()
                || round.issues_changed
            {
                let mut shown = report.clone();
                // Problems found by earlier rounds still stand: list them all.
                shown.conflicts = round.conflicts.clone();
                shown.skipped = round.skipped.clone();
                print_report(&shown, r);
            }
        }
        // Another sync or watch owns the pair: retrying would only wait for it.
        WatchEvent::Disconnected { error, .. } if error.kind() == io::ErrorKind::ResourceBusy => {
            *refused.borrow_mut() = Some(io::Error::new(error.kind(), error.to_string()));
            stop.stop();
        }
        WatchEvent::Disconnected { error, retry_in } => {
            // WSL restarted, laptop resumed...: reconnected with a growing delay.
            eprintln!(
                "sync failed: {}; retrying in {retry_in:?}",
                printable(&error.to_string())
            );
        }
        _ => {}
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
    if !report.deleted.is_empty() {
        let verb = if report.dry_run {
            "would delete"
        } else {
            "deleted (kept in .jumelle/trash)"
        };
        println!("{verb}:");
        for d in report.deleted.iter().take(limit) {
            println!("  {d}");
        }
        more(report.deleted.len(), limit);
    }
    if r.verbose && !report.moved.is_empty() {
        println!(
            "{}:",
            if report.dry_run {
                "would move"
            } else {
                "moved"
            }
        );
        for m in &report.moved {
            println!("  {m}");
        }
    }
    if !report.resolved.is_empty() {
        let verb = if report.dry_run {
            "conflicts that would be resolved"
        } else {
            "conflicts resolved (losing version kept in .jumelle/conflicts)"
        };
        println!("{verb}:");
        for c in report.resolved.iter().take(limit) {
            println!("  {c}");
        }
        more(report.resolved.len(), limit);
    }
    if !report.conflicts.is_empty() {
        println!("conflicts (different on both sides, both kept):");
        for c in report.conflicts.iter().take(limit) {
            println!("  {}", printable(c));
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
                printable(&c.path),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_accepts_a_wsl_folder_without_a_windows_positional() {
        let cli = Cli::try_parse_from(["jumelle", "watch", "--wsl", "~/agent project"]).unwrap();
        let Command::Watch { sync, .. } = cli.command else {
            panic!("expected watch");
        };
        assert!(sync.windows.is_none());
        assert_eq!(sync.wsl.as_deref(), Some("~/agent project"));
        assert!(Cli::try_parse_from(["jumelle", "watch", ".", "~/old", "--wsl", "~/new"]).is_err());
    }
}
