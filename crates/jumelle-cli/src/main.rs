//! `jumelle`: sync a Windows folder with a WSL folder from the command line.

mod autostart;
mod config;
mod daemon;
mod decide;
mod engine;
mod isolate;
mod registry;
mod restore;
mod route;
mod setup;
mod status;
mod up;

use clap::{Args, Parser, Subcommand};
use config::{Resolved, SyncArgs};
use jumelle::{
    Control, Progress, Side, SyncReport, WatchEvent, WatchMode, WatchOptions, human_bytes,
    ipc::Request, printable,
};
use std::{
    io::{self, IsTerminal, Write},
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// Fast, safe file sync between a Windows folder and a WSL folder.
///
/// Settings come from command-line flags, then from `jumelle.toml` in the current
/// directory (or the file given with --config).
///
/// From your Windows project folder, run `jumelle up`: it stays in sync with a folder in
/// WSL, in the background, from then on. `jumelle down` stops that.
#[derive(Parser)]
#[command(name = "jumelle", version, propagate_version = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Keep a Windows folder in sync with WSL from now on: picks the distribution, installs
    /// the peer, writes the settings outside the folder, runs the pair in the background
    /// (now and after each logon) and waits for the first sync. Run it again to apply
    /// edited settings. Exit code: 0 in sync, 1 paths need attention or the first sync is
    /// still copying, 2 error.
    ///
    /// Examples: `jumelle up`, `jumelle up C:\Docs --wsl '~/docs'`.
    Up(up::UpArgs),
    /// Stop what `jumelle up` set up for a folder, after a final flush. The files on both
    /// sides, the kept versions and the settings stay. Exit code: 0, 1 if paths may remain
    /// unpublished, 2 error.
    Down(up::DownArgs),
    /// Close WSL's access to the rest of this PC: no Windows drive (/mnt/c) and no Windows
    /// programs in a distribution, so what runs there sees only what is synced. Shows the
    /// change; --yes applies it and restarts the distribution, --undo takes it back.
    Isolate(isolate::IsolateArgs),
    /// Sync once and exit: copies creations and edits, applies deletions (into
    /// .jumelle/trash), resolves conflicts by policy. Exit code: 0 in sync (resolved
    /// conflicts included), 1 unresolved conflicts or skipped paths (including deletions and
    /// overwrites held by the mass-change guard), 2 error (including a tree identity mismatch).
    Sync(SyncArgs),
    /// Keep syncing in the foreground as files change on either side, until Ctrl+C or
    /// the end of standard input with --stop-on-eof; then a final flush. A daemon's
    /// session is refused unless --take-over. Exit code: 0 converged at the end, 1 paths
    /// remain unpublished, 2 error.
    ///
    /// SESSION is a name from `jumelle session add`; without one, the folders come from
    /// the flags or ./jumelle.toml, as for `watch` (a first positional that is not a
    /// session name is the Windows folder).
    Run(RunArgs),
    /// `jumelle run` under its 0.3 name, with the folders as positional arguments.
    Watch {
        #[command(flatten)]
        sync: SyncArgs,
        #[command(flatten)]
        tune: TuneArgs,
    },
    /// Run a full round now in the session's mode and wait; through the daemon when it
    /// runs the session. Exit code: 0 in sync, 1 paths left or no answer in time, 2 error.
    Flush(route::TriggerArgs),
    /// A full round in both directions now, whatever the mode, and wait.
    Checkpoint(route::TriggerArgs),
    /// Bring Windows' changes to WSL now (WSL's wait), and wait at most --timeout
    /// (default 15s): call it before an agent's turn.
    PullNow(route::TriggerArgs),
    /// Show the mode of a session, or change it in a session the daemon runs: two-way,
    /// push-only (WSL -> Windows only), pull-only (Windows -> WSL only), paused.
    Mode(route::ModeArgs),
    /// Manage the background daemon (one per Windows user).
    Daemon {
        #[command(subcommand)]
        command: daemon::DaemonCommand,
    },
    /// Name the sessions the daemon runs (each one a jumelle.toml).
    Session {
        #[command(subcommand)]
        command: route::SessionCommand,
    },
    /// Re-check everything by content, both directions, deleting nothing: every file is
    /// hashed again, deletions and replacements of Windows files found are held as a lot
    /// to approve with `jumelle approve`. Refuses --allow-mass-delete. Exit codes of sync.
    Repair(SyncArgs),
    /// Write a commented jumelle.toml in the current directory.
    Init(InitArgs),
    /// Copy the Linux peer binary into WSL (no Rust toolchain needed there).
    InstallPeer(setup::InstallArgs),
    /// Check WSL, the peer and both folders, and explain what is wrong.
    Doctor(SyncArgs),
    /// List the versions a sync deleted or replaced (kept in .jumelle/trash and
    /// .jumelle/conflicts on each side, or on Windows in the store-dir store), or put one
    /// back without replacing anything. A
    /// restored file is copied to the other side by the next sync.
    ///
    /// Examples: `jumelle restore --list`, `jumelle restore --list src/`,
    /// `jumelle restore src/main.rs`, `jumelle restore trash/<batch>/src/main.rs --to
    /// src/main.old.rs`.
    Restore(restore::RestoreArgs),
    /// Show what the last or running `sync`/`watch` of this pair reports in its
    /// status.json: state, last round, conflicts, blocked paths, held changes. Reads a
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
    /// Apply the changes the mass-change guard held back (deletions, and overwrites of
    /// Windows files), by a lot id a sync or `jumelle conflicts` printed: those it listed
    /// whose files both sides still hold as they were then. The others (changed since, or
    /// held later) stay held under the lot's current id, which the output names. Exit
    /// codes as for sync; 2 if the id was never issued to the waiting lot, or nothing it
    /// listed still waits as it was.
    Approve(decide::ApproveArgs),
}

#[derive(Args)]
struct RunArgs {
    /// A session registered with `jumelle session add`.
    #[arg(value_name = "SESSION", id = "run_session")]
    name: Option<String>,
    #[command(flatten)]
    sync: SyncArgs,
    #[command(flatten)]
    tune: TuneArgs,
    /// If the daemon runs this session, ask it to release it (after its final flush) and
    /// run it here; the daemon takes it back after this run ends.
    #[arg(long)]
    take_over: bool,
}

/// How a continuous session detects and batches changes.
#[derive(Args, Clone, Default)]
struct TuneArgs {
    /// Time between full rounds when change events are off or unavailable, e.g. 500ms,
    /// 2s, 1m.
    #[arg(long, value_parser = config::parse_duration)]
    interval: Option<Duration>,
    /// Quiet time before syncing when many files change at once, or one is still being
    /// written (default 100ms). A few finished changes are synced at once, unless the
    /// `[watch]` table says `instant = false`.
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
    /// Stop (with the final flush) when standard input ends: for a launcher that owns
    /// this process through a pipe, so the run ends when the launcher does.
    #[arg(long)]
    stop_on_eof: bool,
}

impl TuneArgs {
    fn apply(&self, o: &mut WatchOptions) -> io::Result<()> {
        if let Some(d) = self.interval {
            o.poll_interval = d;
        }
        if let Some(d) = self.debounce {
            o.debounce = d;
        }
        if let Some(d) = self.max_delay {
            o.max_delay = d;
        }
        if let Some(text) = &self.rescan {
            o.rescan = config::parse_rescan(text)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        }
        o.events &= !self.poll;
        Ok(())
    }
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
        Command::Up(args) => up::up(&args),
        Command::Down(args) => up::down(&args),
        Command::Isolate(args) => isolate::run(&args),
        Command::Sync(args) => run_sync(&args),
        Command::Run(args) => run_command(&args),
        Command::Watch { sync, tune } => run_continuous(&sync, &tune, "watch", false),
        Command::Flush(args) => route::trigger(route::Trigger::Flush, &args),
        Command::Checkpoint(args) => route::trigger(route::Trigger::Checkpoint, &args),
        Command::PullNow(args) => route::trigger(route::Trigger::PullNow, &args),
        Command::Mode(args) => route::mode(&args),
        Command::Daemon { command } => daemon::run(&command),
        Command::Session { command } => route::session(&command),
        Command::Repair(args) => route::repair(&args),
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

/// `jumelle run [SESSION]`.
fn run_command(args: &RunArgs) -> io::Result<u8> {
    let mut sync = args.sync.clone();
    // A first positional that names no session is the Windows folder.
    let name = match &args.name {
        Some(name) if is_session(name)? => Some(name.clone()),
        Some(folder) => {
            sync.linux = sync.windows.take().map(|w| w.display().to_string());
            sync.windows = Some(folder.into());
            None
        }
        None => None,
    };
    if name.is_some() {
        sync.session = name;
    }
    run_continuous(&sync, &args.tune, "run", args.take_over)
}

/// True if `name` is a registered session. A registry that cannot be read is an error,
/// never "no such session": the word would otherwise be taken for a folder.
fn is_session(name: &str) -> io::Result<bool> {
    if registry::check_name(name).is_err() {
        return Ok(false);
    }
    match registry::Registry::load_default() {
        Ok(r) => Ok(r.get(name).is_some()),
        // No folder for Jumelle's files: no session can be registered.
        Err(registry::RegistryError::NoFolder) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// How a report is printed.
#[derive(Clone, Copy, Default)]
pub struct Output {
    pub json: bool,
    pub verbose: bool,
    pub quiet: bool,
}

impl Output {
    pub fn of(r: &Resolved) -> Self {
        Self {
            json: r.json,
            verbose: r.verbose,
            quiet: r.quiet,
        }
    }

    pub fn of_json(json: bool) -> Self {
        Self {
            json,
            ..Self::default()
        }
    }
}

/// Erases the progress line.
pub fn clear_progress(out: Output) {
    if io::stderr().is_terminal() && !out.quiet && !out.verbose {
        eprint!("\r                    \r");
    }
}

/// Live progress on stderr, only when it is a terminal.
pub fn progress(quiet: bool, verbose: bool) -> impl Fn(&Progress<'_>) + Send + Sync + 'static {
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

fn run_sync(args: &SyncArgs) -> io::Result<u8> {
    let r = config::resolve(args)?;
    // The pair lock would refuse it anyway; say who holds the pair and what to run. A
    // daemon that cannot be asked is left to the lock.
    if let Ok(Some(name)) = route::hosted_session(&r) {
        return Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            hosted_sync_message(&name),
        ));
    }
    let out = Output::of(&r);
    let reporter = engine::reporter(&r, "sync");
    if let Some(reporter) = &reporter
        && r.mode != jumelle::Mode::TwoWay
    {
        reporter.set_mode(r.mode);
    }
    let show: engine::Show = Arc::new(progress(r.quiet, r.verbose));
    let mut session = engine::connect(
        &r,
        engine::options(&r.options, Some(&show), reporter.as_ref()),
        reporter.as_ref(),
        &engine::wsl,
    )?;
    let result = session.sync();
    let warning = result.is_ok().then(|| session.limits_warning()).flatten();
    if let Some(reporter) = &reporter {
        reporter.sync_result(&result);
        // Before the session releases the pair lock.
        reporter.finish();
    }
    drop(session);
    let report = result?;
    clear_progress(out);
    if let Some(warning) = warning {
        eprintln!("warning: {warning}");
    }
    print_report(&report, out);
    Ok(if report.is_converged() { 0 } else { 1 })
}

/// Why `jumelle run` or `watch` does not start on a pair the daemon runs as session
/// `name`. Only `run` takes `--take-over` (`watch` is its older spelling).
fn hosted_run_message(name: &str) -> String {
    format!(
        "the daemon runs this pair as session `{}`: `jumelle run --take-over` runs it here \
         instead; `jumelle status`, `flush` and `mode` go through the daemon",
        printable(name)
    )
}

/// Why `jumelle sync` does not run on a pair the daemon runs as session `name`.
fn hosted_sync_message(name: &str) -> String {
    format!(
        "the daemon runs this pair as session `{}`: `jumelle flush` runs a round through it \
         now; `jumelle run --take-over` runs the pair here instead",
        printable(name)
    )
}

/// The daemon session that runs the pair of `r`, if a daemon runs one.
fn daemon_session(r: &Resolved) -> io::Result<Option<(jumelle::ipc::Client, String)>> {
    let Some(mut client) = daemon::client(daemon::FINAL_FLUSH_WAIT, false)? else {
        return Ok(None);
    };
    let reply = daemon::request(&mut client, &Request::SessionList)?;
    let list: daemon::ListBody = reply
        .body_as()
        .map_err(|e| io::Error::other(format!("daemon: {e}")))?;
    Ok(route::hosted_name(&list.sessions, r).map(|name| (client, name)))
}

/// `jumelle run` and `jumelle watch`: the engine in the foreground until Ctrl+C (or the
/// end of standard input), then a final flush (SPEC §5.4).
fn run_continuous(
    args: &SyncArgs,
    tune: &TuneArgs,
    command: &str,
    take_over: bool,
) -> io::Result<u8> {
    let r = config::resolve(args)?;
    let out = Output::of(&r);
    let mut options = r.watch.clone();
    tune.apply(&mut options)?;
    if let Some((mut client, name)) = daemon_session(&r)? {
        if !take_over {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                hosted_run_message(&name),
            ));
        }
        let reply = daemon::request(
            &mut client,
            &Request::TakeOver {
                session: name.clone(),
            },
        )?;
        if !reply.is_success() {
            return Err(io::Error::other(reply.message));
        }
        if !r.quiet {
            eprintln!("{reply}");
        }
    }
    let control = Control::new(r.mode);
    install_stop(&control, tune.stop_on_eof);
    if !r.quiet {
        eprintln!(
            "syncing {} <-> {} in mode {} (Ctrl+C to stop)",
            r.pair.windows_root.display(),
            r.pair.linux_root,
            r.mode
        );
    }
    let refused = Mutex::new(None);
    let reporter = engine::reporter(&r, command);
    let show: engine::Show = Arc::new(progress(r.quiet, r.verbose));
    let result = engine::run(
        &r,
        &options,
        &control,
        Some(&show),
        reporter.as_ref(),
        |event| {
            on_watch_event(event, out, &options, &control, &refused);
        },
    );
    if let Some(e) = refused.into_inner().unwrap_or_else(|e| e.into_inner()) {
        return Err(e);
    }
    match result {
        Ok(Some(report)) => {
            clear_progress(out);
            if !report.is_converged() && !out.json {
                eprintln!("stopped: paths remain unpublished");
            }
            Ok(if report.is_converged() { 0 } else { 1 })
        }
        Ok(None) => Ok(0),
        Err(e) => {
            let code = daemon::final_exit(&Err(io::Error::new(e.kind(), e.to_string())));
            eprintln!("stopped: {}", printable(&e.to_string()));
            Ok(code)
        }
    }
}

/// Ctrl+C, Ctrl+Break and the end of the console stop with a final flush; a second
/// Ctrl+C stops at once. With `stop_on_eof`, so does the end of standard input.
fn install_stop(control: &Control, stop_on_eof: bool) {
    let first = control.clone();
    let pressed = std::sync::atomic::AtomicBool::new(false);
    let _ = ctrlc::set_handler(move || {
        if pressed.swap(true, Ordering::SeqCst) {
            eprintln!("\nstopping now (the next sync recovers an interrupted round)");
            std::process::exit(130);
        }
        eprintln!("\nstopping after a final flush (Ctrl+C again to stop now)");
        first.shutdown();
    });
    if stop_on_eof {
        let control = control.clone();
        std::thread::spawn(move || {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            control.shutdown();
        });
    }
}

/// What `jumelle run` prints for each event.
fn on_watch_event(
    event: &WatchEvent<'_>,
    r: Output,
    options: &WatchOptions,
    control: &Control,
    refused: &Mutex<Option<io::Error>>,
) {
    match event {
        WatchEvent::Mode(mode) if !r.quiet => match mode {
            WatchMode::Events => eprintln!(
                "following changes on both sides ({}, full rescan {})",
                if options.instant {
                    "at once".to_owned()
                } else {
                    format!("settle {:?}", options.debounce)
                },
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
                || round.cause == jumelle::RoundCause::FinalFlush
            {
                let mut shown = report.clone();
                // Problems found by earlier rounds still stand: list them all.
                shown.conflicts = round.conflicts.clone();
                shown.skipped = round.skipped.clone();
                shown.queued = round.queued.clone();
                print_report(&shown, r);
            }
        }
        // Another sync or watch owns the pair: retrying would only wait for it.
        WatchEvent::Disconnected { error, .. } if error.kind() == io::ErrorKind::ResourceBusy => {
            *refused.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(io::Error::new(error.kind(), error.to_string()));
            control.stop();
        }
        WatchEvent::Warning(warning) => eprintln!("warning: {warning}"),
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

/// True if every kept location is in a `.jumelle` folder of a synced folder (always,
/// unless the Windows side keeps its versions in a `store-dir` store).
fn in_folders<'a>(mut kept: impl Iterator<Item = &'a str>) -> bool {
    kept.all(|k| k.is_empty() || k.starts_with(".jumelle/"))
}

pub fn print_report(report: &SyncReport, r: Output) {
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
        } else if in_folders(report.deleted.iter().map(|d| d.kept.as_str())) {
            "deleted (kept in .jumelle/trash)"
        } else {
            // With store-dir (ADR 0022), Windows keeps them outside the folder.
            "deleted (kept in the trash of their side, as shown)"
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
        } else if in_folders(report.resolved.iter().map(|c| c.kept.as_str())) {
            "conflicts resolved (losing version kept in .jumelle/conflicts)"
        } else {
            "conflicts resolved (losing version kept in the conflicts store of its side, as shown)"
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
    fn kept_headings_follow_where_versions_are_kept() {
        assert!(in_folders([".jumelle/trash/b/x", ""].into_iter()));
        assert!(!in_folders(
            [".jumelle/trash/b/x", r"C:\stores\0a\trash\b\x"].into_iter()
        ));
    }

    /// The daemon form of `--reset-state` that the refusal of an emptied folder names.
    #[test]
    fn the_reset_of_a_daemon_session_parses() {
        let argv = ["jumelle", "run", "docs", "--take-over", "--reset-state"];
        assert!(Cli::try_parse_from(argv).is_ok());
    }

    #[test]
    fn hosted_pair_messages_name_only_flags_that_exist() {
        let run = hosted_run_message("app");
        assert!(run.contains("`jumelle run --take-over`"), "{run}");
        assert!(!run.contains("watch --take-over"), "{run}");
        // The flag it names parses, on `run` only.
        assert!(Cli::try_parse_from(["jumelle", "run", "--take-over"]).is_ok());
        assert!(Cli::try_parse_from(["jumelle", "watch", "--take-over"]).is_err());
        let sync = hosted_sync_message("app\u{1b}[2J");
        assert!(
            sync.contains("`jumelle flush`") && sync.contains("`jumelle run --take-over`"),
            "{sync}"
        );
        assert!(!sync.contains('\u{1b}'), "{sync}");
    }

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
