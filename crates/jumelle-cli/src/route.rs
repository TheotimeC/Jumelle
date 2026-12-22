//! Commands that work identically with and without the daemon (SPEC §16, M4): when a
//! daemon runs and hosts the session, `status`, `flush`, `checkpoint`, `pull-now`,
//! `mode`, `resolve` and `approve` go through its pipe; otherwise they run here, taking
//! the pair lock, with the same output and exit codes. Also `session` and `repair`.

use crate::{
    Output,
    config::{self, Resolved, SyncArgs},
    daemon::{self, ListBody, ListEntry, ModeBody, ReportBody, StatusBody, StopBody},
    decide::PairArgs,
    engine,
    registry::{self, Registry},
};
use clap::{Args, Subcommand};
use jumelle::{
    Direction, Mode, Side, SyncReport,
    ipc::{self, ExitClass, Keep, Reply, ReplyKind, Request},
    printable,
    status::{Timestamp, observe, process_alive, read_status},
};
use std::{io, path::PathBuf, sync::Arc, time::Duration};

/// Where a command runs.
pub enum Route {
    /// The daemon hosts the session under this name.
    Daemon(ipc::Client, String),
    /// Here; the pair, resolved.
    Local(Box<Resolved>),
}

/// Paths compared as Windows does: letter case ignored.
fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
}

/// True while the daemon leaves the pair to another process (a foreground run that took
/// it over): the pair is then that process's, and commands run here as without a daemon.
pub fn is_waiting(e: &ListEntry) -> bool {
    e.host.starts_with(WAITING)
}

/// The prefix of [`ListEntry::host`] while another process owns the pair.
pub const WAITING: &str = "waiting";

/// The registered session the daemon runs for the pair of `r`, if any.
pub fn hosted_name(list: &[ListEntry], r: &Resolved) -> Option<String> {
    let file = r.pair.status_file(r.state_dir.as_ref()?).ok()?;
    list.iter()
        .find(|e| {
            !is_waiting(e)
                && e.status_file
                    .as_deref()
                    .is_some_and(|f| same_path(f, &file))
        })
        .map(|e| e.name.clone())
}

pub(crate) fn list(client: &mut ipc::Client) -> io::Result<Vec<ListEntry>> {
    let reply = daemon::request(client, &Request::SessionList)?;
    failure(&reply)?;
    let body: ListBody = reply
        .body_as()
        .map_err(|e| io::Error::other(format!("daemon: {e}")))?;
    Ok(body.sessions)
}

/// Decides where a command on `session` (or on the pair of `pair`) runs.
pub fn route(
    session: Option<&str>,
    pair: impl FnOnce() -> io::Result<Resolved>,
    reply_timeout: Duration,
) -> io::Result<Route> {
    let Some(mut client) = daemon::client(reply_timeout, false)? else {
        return pair().map(|r| Route::Local(Box::new(r)));
    };
    let sessions = list(&mut client)?;
    if let Some(name) = session {
        if let Some(e) = sessions
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name) && !is_waiting(e))
        {
            return Ok(Route::Daemon(client, e.name.clone()));
        }
        return pair().map(|r| Route::Local(Box::new(r)));
    }
    let r = pair()?;
    match hosted_name(&sessions, &r) {
        Some(name) => Ok(Route::Daemon(client, name)),
        None => Ok(Route::Local(Box::new(r))),
    }
}

/// A failure reply as an error (exit code 2, message on stderr).
pub(crate) fn failure(reply: &Reply) -> io::Result<()> {
    if reply.exit == ExitClass::Failure {
        let kind = match reply.kind {
            ReplyKind::UnknownSession => io::ErrorKind::NotFound,
            ReplyKind::Refused => io::ErrorKind::PermissionDenied,
            ReplyKind::Timeout => io::ErrorKind::TimedOut,
            _ => io::ErrorKind::Other,
        };
        return Err(io::Error::new(kind, reply.message.clone()));
    }
    Ok(())
}

/// Prints a reply that carries a report as the local command would, and returns its exit
/// code.
fn report_reply(reply: &Reply, out: Output) -> io::Result<u8> {
    report_reply_then(reply, out, |_| {})
}

/// [`report_reply`], then `after` with the report printed.
fn report_reply_then(
    reply: &Reply,
    out: Output,
    after: impl FnOnce(&jumelle::SyncReport),
) -> io::Result<u8> {
    failure(reply)?;
    if reply.kind == ReplyKind::Timeout {
        eprintln!("{reply}");
        return Ok(reply.exit.code());
    }
    let body: ReportBody = reply
        .body_as()
        .map_err(|e| io::Error::other(format!("daemon: {e}")))?;
    let report = config::report_from_value(&body.report)?;
    crate::print_report(&report, out);
    after(&report);
    Ok(reply.exit.code())
}

/// The session (positional), and the folder pair when it runs here.
#[derive(Args, Clone, Default)]
pub struct TargetArgs {
    /// A session registered with `jumelle session add` [default: the folder pair of the
    /// flags, or of ./jumelle.toml].
    #[arg(value_name = "SESSION", id = "session_name")]
    pub name: Option<String>,
    #[command(flatten)]
    pub pair: PairArgs,
    /// List every file and path.
    #[arg(short, long)]
    pub verbose: bool,
    /// Print nothing when everything is in sync.
    #[arg(short, long)]
    pub quiet: bool,
}

impl TargetArgs {
    fn session(&self) -> Option<String> {
        self.name.clone().or_else(|| self.pair.session.clone())
    }

    fn resolve(&self) -> io::Result<Resolved> {
        let mut pair = self.pair.clone();
        pair.session = self.session();
        pair.resolve()
    }

    fn output(&self) -> Output {
        Output {
            json: self.pair.json,
            verbose: self.verbose,
            quiet: self.quiet,
        }
    }
}

#[derive(Args)]
pub struct TriggerArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    /// Longest wait for the round, e.g. 15s, 2m [default: 15s for pull-now, 10m
    /// otherwise]. Without a daemon, starting WSL and the peer comes first and is not part
    /// of it (at most 2 min).
    #[arg(long, value_parser = config::parse_duration)]
    pub timeout: Option<Duration>,
}

/// `flush`, `checkpoint`, `pull-now`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Flush,
    Checkpoint,
    PullNow,
}

impl Trigger {
    fn name(self) -> &'static str {
        match self {
            Trigger::Flush => "flush",
            Trigger::Checkpoint => "checkpoint",
            Trigger::PullNow => "pull-now",
        }
    }

    /// The direction of the round a trigger runs here, without a daemon (SPEC §5): `flush`
    /// in the pair's mode, `checkpoint` both ways, `pull-now` Windows to WSL only.
    fn local_direction(self, mode: Mode) -> Direction {
        match self {
            Trigger::Flush => mode.direction(),
            Trigger::Checkpoint => Direction::Both,
            Trigger::PullNow => Direction::ToWsl,
        }
    }

    fn timeout(self, given: Option<Duration>) -> Duration {
        given
            .unwrap_or(match self {
                Trigger::PullNow => Duration::from_millis(ipc::DEFAULT_TIMEOUT_MS),
                _ => daemon::FINAL_FLUSH_WAIT,
            })
            .min(Duration::from_millis(ipc::MAX_TIMEOUT_MS))
    }
}

/// Runs a trigger through the daemon or here.
pub fn trigger(which: Trigger, args: &TriggerArgs) -> io::Result<u8> {
    let timeout = which.timeout(args.timeout);
    let out = args.target.output();
    match route(
        args.target.session().as_deref(),
        || args.target.resolve(),
        Duration::from_secs(30),
    )? {
        Route::Daemon(mut client, name) => {
            let session = Some(name);
            let timeout_ms = timeout.as_millis() as u64;
            let request = match which {
                Trigger::Flush => Request::Flush {
                    session,
                    timeout_ms,
                },
                Trigger::Checkpoint => Request::Checkpoint {
                    session,
                    timeout_ms,
                },
                Trigger::PullNow => Request::PullNow {
                    session,
                    timeout_ms,
                },
            };
            let reply = daemon::request(&mut client, &request)?;
            report_reply(&reply, out)
        }
        Route::Local(r) => {
            let direction = which.local_direction(r.mode);
            local_round(*r, which.name(), direction, timeout, out)
        }
    }
}

/// Longest wait for WSL and the peer to start before a local trigger's round: a cold WSL
/// start alone can take tens of seconds, which `--timeout` (15 s for `pull-now`) does not
/// count.
const CONNECT_WAIT: Duration = Duration::from_secs(120);

/// One full round here, in `direction`, bounded by `timeout` once connected: an
/// unfinished round is abandoned when the process exits (the journal recovers it, I8).
fn local_round(
    r: Resolved,
    command: &'static str,
    direction: Direction,
    timeout: Duration,
    out: Output,
) -> io::Result<u8> {
    let result = bounded(CONNECT_WAIT, timeout, move |connected| {
        one_round(&r, command, direction, out, connected, &engine::wsl)
    });
    match result {
        Bounded::Done(result) => {
            let report = result.map_err(|e| busy_here(command, e))?;
            crate::print_report(&report, out);
            Ok(if report.is_converged() { 0 } else { 1 })
        }
        Bounded::NotConnected => {
            eprintln!(
                "{command}: WSL and the peer did not start within {CONNECT_WAIT:?}; nothing ran"
            );
            Ok(1)
        }
        Bounded::TimedOut => {
            eprintln!(
                "{command}: no answer within {timeout:?}; the round is abandoned (the next \
                 sync recovers it)"
            );
            Ok(1)
        }
    }
}

/// What [`bounded`] got.
enum Bounded<T> {
    Done(T),
    /// `work` did not say it connected in time.
    NotConnected,
    /// It connected, then did not finish in time.
    TimedOut,
}

/// Runs `work` on a thread of its own: it calls the function it is given once connected.
/// Waits at most `connect` for that, then at most `timeout` for the result.
fn bounded<T: Send + 'static>(
    connect: Duration,
    timeout: Duration,
    work: impl FnOnce(&dyn Fn()) -> T + Send + 'static,
) -> Bounded<T> {
    enum Step<T> {
        Connected,
        Done(T),
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let connected = tx.clone();
        let result = work(&move || {
            let _ = connected.send(Step::Connected);
        });
        let _ = tx.send(Step::Done(result));
    });
    match rx.recv_timeout(connect) {
        Ok(Step::Done(result)) => return Bounded::Done(result),
        Ok(Step::Connected) => {}
        Err(_) => return Bounded::NotConnected,
    }
    match rx.recv_timeout(timeout) {
        Ok(Step::Done(result)) => Bounded::Done(result),
        Ok(Step::Connected) | Err(_) => Bounded::TimedOut,
    }
}

fn one_round(
    r: &Resolved,
    command: &str,
    direction: Direction,
    out: Output,
    connected: &dyn Fn(),
    open: engine::Connect<'_>,
) -> io::Result<SyncReport> {
    let reporter = engine::reporter(r, command);
    if let Some(reporter) = &reporter {
        reporter.set_mode(r.mode);
    }
    let show: engine::Show = Arc::new(crate::progress(out.quiet, out.verbose));
    let options = r.options.clone().direction(direction);
    let mut session = engine::connect(
        r,
        engine::options(&options, Some(&show), reporter.as_ref()),
        reporter.as_ref(),
        open,
    )?;
    connected();
    let result = session.sync();
    if let Some(reporter) = &reporter {
        reporter.sync_result(&result);
        reporter.finish();
    }
    drop(session);
    crate::clear_progress(out);
    result
}

#[derive(Args)]
pub struct ModeArgs {
    /// The new mode; without it, show the current one.
    #[arg(value_name = "MODE")]
    pub mode: Option<String>,
    #[command(flatten)]
    pub target: TargetArgs,
}

impl ModeArgs {
    /// The mode and the session, in either order (`jumelle mode SESSION [MODE]` works
    /// too): a word that names no mode is the session.
    fn split(&self) -> io::Result<(Option<Mode>, TargetArgs)> {
        let parse = |s: &str| s.parse::<Mode>().ok();
        let mut target = self.target.clone();
        let mode = match (self.mode.as_deref(), self.target.name.as_deref()) {
            (None, _) => None,
            (Some(a), _) if parse(a).is_some() => parse(a),
            (Some(a), None) => {
                target.name = Some(a.to_owned());
                None
            }
            (Some(a), Some(b)) if parse(b).is_some() => {
                target.name = Some(a.to_owned());
                parse(b)
            }
            (Some(a), Some(_)) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "`{}` is not a mode: use two-way, push-only, pull-only or paused",
                        printable(a)
                    ),
                ));
            }
        };
        Ok((mode, target))
    }
}

/// `jumelle mode [MODE] [SESSION]`: through the daemon, sets the mode of a running
/// session; here, shows the configured mode (a mode is changed at runtime only in a
/// session the daemon hosts).
pub fn mode(args: &ModeArgs) -> io::Result<u8> {
    let json = args.target.pair.json;
    let (wanted, target) = args.split()?;
    match route(
        target.session().as_deref(),
        || target.resolve(),
        Duration::from_secs(30),
    )? {
        Route::Daemon(mut client, name) => match wanted {
            Some(mode) => {
                let wire = match mode {
                    Mode::TwoWay => ipc::Mode::TwoWay,
                    Mode::PushOnly => ipc::Mode::PushOnly,
                    Mode::PullOnly => ipc::Mode::PullOnly,
                    Mode::Paused => ipc::Mode::Paused,
                };
                let reply = daemon::request(
                    &mut client,
                    &Request::SetMode {
                        session: Some(name),
                        mode: wire,
                    },
                )?;
                failure(&reply)?;
                let body: ModeBody = reply
                    .body_as()
                    .map_err(|e| io::Error::other(format!("daemon: {e}")))?;
                show_mode(json, &body.session, body.mode, Some(body.previous), true);
                Ok(0)
            }
            None => {
                let entry = list(&mut client)?
                    .into_iter()
                    .find(|e| e.name == name)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "session gone"))?;
                show_mode(json, &entry.name, entry.mode, None, true);
                Ok(0)
            }
        },
        Route::Local(r) => match wanted {
            None => {
                let name = target.session().unwrap_or_default();
                show_mode(json, &name, r.mode, None, false);
                Ok(0)
            }
            Some(m) => Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "no daemon runs this session, so there is no running mode to change: set \
                     `mode = \"{m}\"` in jumelle.toml, or pass `--mode {m}` to `jumelle run`"
                ),
            )),
        },
    }
}

fn show_mode(json: bool, session: &str, mode: Mode, previous: Option<Mode>, running: bool) {
    if json {
        println!(
            "{}",
            jumelle::status::to_safe_json(&serde_json::json!({
                "session": (!session.is_empty()).then_some(session),
                "mode": mode, "previous": previous, "running": running,
            }))
        );
        return;
    }
    let who = if session.is_empty() {
        String::new()
    } else {
        format!("{}: ", printable(session))
    };
    match previous {
        Some(p) => println!("{who}mode {mode} (was {p})"),
        None if running => println!("{who}mode {mode}"),
        None => println!("{who}mode {mode} (configured; no daemon runs this session)"),
    }
}

/// `jumelle status` through the daemon, when it hosts the pair: the live status, shown
/// exactly as the file would be. `None`: no daemon hosts it, read the file.
pub fn status_via_daemon(
    session: Option<&str>,
    pair: impl FnOnce() -> io::Result<Resolved>,
    json: bool,
) -> io::Result<Option<u8>> {
    let Route::Daemon(mut client, name) = route(session, pair, Duration::from_secs(10))? else {
        return Ok(None);
    };
    let reply = daemon::request(
        &mut client,
        &Request::Status {
            session: Some(name),
        },
    )?;
    failure(&reply)?;
    let body: StatusBody = reply
        .body_as()
        .map_err(|e| io::Error::other(format!("daemon: {e}")))?;
    let Some(s) = body.sessions.into_iter().next() else {
        return Ok(None);
    };
    let path = s.status_file.unwrap_or_default();
    let Some(status) = s.status else {
        return Ok(None);
    };
    let alive = status.running.then(|| process_alive(status.pid)).flatten();
    let seen = observe(&status, Timestamp::now(), alive);
    if json {
        println!("{}", crate::status::json(&status, &seen, &path));
    } else {
        print!("{}", crate::status::human(&status, &seen, &path));
    }
    Ok(Some(crate::status::exit_code(seen.state)))
}

/// `jumelle resolve` through the daemon; `None`: run it here.
pub fn resolve_via_daemon(
    pair: &PairArgs,
    path: &str,
    keep: Side,
    out: Output,
) -> io::Result<Option<u8>> {
    let Route::Daemon(mut client, name) = route(
        pair.session.as_deref(),
        || pair.resolve(),
        daemon::FINAL_FLUSH_WAIT,
    )?
    else {
        return Ok(None);
    };
    let keep = match keep {
        Side::Windows => Keep::Alpha,
        Side::Wsl => Keep::Beta,
    };
    let reply = daemon::request(
        &mut client,
        &Request::Resolve {
            session: Some(name),
            path: path.to_owned(),
            keep,
        },
    )?;
    // As here: 0 once resolved, whatever else the round left; 1 no answer in time.
    let code = report_reply(&reply, out)?;
    Ok(Some(resolve_exit(&reply, code)))
}

/// The exit code of `jumelle resolve` through the daemon.
fn resolve_exit(reply: &Reply, code: u8) -> u8 {
    if reply.kind == ReplyKind::Timeout {
        code.max(1)
    } else {
        0
    }
}

/// `jumelle approve` through the daemon; `None`: run it here.
pub fn approve_via_daemon(pair: &PairArgs, lot: u64, out: Output) -> io::Result<Option<u8>> {
    let Route::Daemon(mut client, name) = route(
        pair.session.as_deref(),
        || pair.resolve(),
        daemon::FINAL_FLUSH_WAIT,
    )?
    else {
        return Ok(None);
    };
    let reply = daemon::request(
        &mut client,
        &Request::Approve {
            session: Some(name),
            lot,
        },
    )?;
    report_reply_then(&reply, out, |report| {
        crate::decide::print_left_held(lot, report, out);
    })
    .map(Some)
}

// ---------------------------------------------------------------------------------------
// `jumelle session add|remove|list`.

#[derive(Subcommand)]
pub enum SessionCommand {
    /// Register a session: a name for a jumelle.toml that names both folders (`windows`
    /// and `linux`). The daemon, if it runs, starts syncing it at once.
    Add {
        /// Letters, digits, `.`, `_`, `-`.
        name: String,
        /// The config file [default: ./jumelle.toml].
        #[arg(short, long)]
        config: Option<PathBuf>,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Unregister a session; the daemon stops it after a final flush. Exit code: 1 if
    /// paths may remain unpublished, 2 if the flush failed; removed either way.
    Remove {
        name: String,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List the registered sessions, with their state.
    List {
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
}

pub fn session(command: &SessionCommand) -> io::Result<u8> {
    match command {
        SessionCommand::Add { name, config, json } => session_add(name, config.as_ref(), *json),
        SessionCommand::Remove { name, json } => session_remove(name, *json),
        SessionCommand::List { json } => session_list(*json),
    }
}

fn session_add(name: &str, config: Option<&PathBuf>, json: bool) -> io::Result<u8> {
    let path = std::path::absolute(
        config
            .cloned()
            .unwrap_or_else(|| config::CONFIG_FILE.into()),
    )?;
    let (r, hosted) = add_session(name, &path)?;
    print_line(
        json,
        &serde_json::json!({"name": name, "config": path, "hosted": hosted}),
        &format!(
            "session {name}: {} <-> {} ({}); {}",
            r.pair.windows_root.display(),
            r.pair.linux_root,
            path.display(),
            if hosted {
                "the daemon runs it"
            } else {
                "`jumelle daemon start` runs it in the background"
            }
        ),
    );
    Ok(0)
}

/// Registers the session `name` for the config at `path` (absolute), through the daemon
/// if one runs. Returns its pair, and whether a daemon hosts it now. Prints nothing.
pub(crate) fn add_session(name: &str, path: &std::path::Path) -> io::Result<(Resolved, bool)> {
    registry::check_name(name)?;
    if !path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{}: no such config file", path.display()),
        ));
    }
    // It must describe the whole pair: the daemon has no flags and no current folder.
    let r = config::resolve(&SyncArgs {
        config: Some(path.to_owned()),
        ..SyncArgs::default()
    })
    .map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("{e} (a session's jumelle.toml must set windows and linux)"),
        )
    })?;
    // Nowhere the WSL side can rewrite it (the daemon checks again).
    let registry = Registry::load_default()?;
    let others = registry::placed(&registry, name);
    registry::check_placement(name, path, Some(&r.pair.windows_root), &others)?;
    registry::check_stores(
        name,
        r.store_dir.as_deref(),
        Some(&r.pair.windows_root),
        &others,
    )?;
    let path_text = path
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path is not UTF-8"))?;
    if let Some(mut client) = daemon::client(Duration::from_secs(30), false)? {
        let reply = daemon::request(
            &mut client,
            &Request::SessionAdd {
                name: name.to_owned(),
                config_path: path_text.to_owned(),
            },
        )?;
        failure(&reply)?;
        return Ok((r, true));
    }
    let mut registry = registry;
    registry.add(name, path.to_owned())?;
    registry.save_default()?;
    Ok((r, false))
}

fn session_remove(name: &str, json: bool) -> io::Result<u8> {
    let removed = remove_session(name)?;
    print_line(
        json,
        &serde_json::json!({"name": removed.name, "removed": true,
            "final_flush": removed.final_flush}),
        &removed.message,
    );
    Ok(removed.exit)
}

/// A session [`remove_session`] removed.
pub(crate) struct Removed {
    pub name: String,
    /// Its final flush, if a daemon hosted it.
    pub final_flush: Option<daemon::Stopped>,
    pub message: String,
    /// The final flush's exit code (0 without a daemon).
    pub exit: u8,
}

/// Unregisters a session, after a final flush if a daemon hosts it. Prints nothing.
pub(crate) fn remove_session(name: &str) -> io::Result<Removed> {
    registry::check_name(name)?;
    if let Some(mut client) = daemon::client(daemon::FINAL_FLUSH_WAIT, false)? {
        let reply = daemon::request(
            &mut client,
            &Request::SessionRemove {
                name: name.to_owned(),
            },
        )?;
        failure(&reply)?;
        let body: StopBody = reply
            .body_as()
            .map_err(|e| io::Error::other(format!("daemon: {e}")))?;
        let stopped = body.sessions.into_iter().next();
        return Ok(Removed {
            name: stopped
                .as_ref()
                .map_or_else(|| name.to_owned(), |s| s.name.clone()),
            final_flush: stopped,
            message: reply.to_string(),
            exit: daemon::stop_exit(&reply),
        });
    }
    let mut registry = Registry::load_default()?;
    let entry = registry.remove(name)?;
    registry.save_default()?;
    Ok(Removed {
        message: format!("session {} removed", entry.name),
        name: entry.name,
        final_flush: None,
        exit: 0,
    })
}

fn session_list(json: bool) -> io::Result<u8> {
    let (entries, hosted) = match daemon::client(Duration::from_secs(10), false)? {
        Some(mut client) => (list(&mut client)?, true),
        None => {
            let registry = Registry::load_default()?;
            let entries = registry
                .sessions
                .into_iter()
                .map(|e| {
                    let r = config::resolve(&SyncArgs {
                        config: Some(e.config.clone()),
                        ..SyncArgs::default()
                    });
                    let (mode, status_file, state, host) = match &r {
                        Ok(r) => {
                            let file = r
                                .state_dir
                                .as_ref()
                                .and_then(|d| r.pair.status_file(d).ok());
                            let state = file.as_ref().and_then(|f| read_status(f).ok()).map(|s| {
                                let alive = s.running.then(|| process_alive(s.pid)).flatten();
                                observe(&s, Timestamp::now(), alive)
                                    .state
                                    .as_str()
                                    .to_owned()
                            });
                            (r.mode, file, state, "not running (no daemon)".to_owned())
                        }
                        Err(err) => (Mode::TwoWay, None, None, format!("error: {err}")),
                    };
                    ListEntry {
                        name: e.name,
                        config: e.config,
                        mode,
                        status_file,
                        state,
                        host,
                    }
                })
                .collect();
            (entries, false)
        }
    };
    if json {
        println!(
            "{}",
            jumelle::status::to_safe_json(&serde_json::json!({
                "daemon": hosted, "sessions": entries,
            }))
        );
        return Ok(0);
    }
    if entries.is_empty() {
        println!("no sessions (add one with `jumelle session add <name>`)");
    }
    for e in &entries {
        println!(
            "{}: {} [{}{}] {}",
            printable(&e.name),
            e.config.display(),
            e.mode,
            e.state
                .as_deref()
                .map(|s| format!(", {}", printable(s)))
                .unwrap_or_default(),
            printable(&e.host)
        );
    }
    Ok(0)
}

fn print_line(json: bool, value: &serde_json::Value, text: &str) {
    if json {
        println!("{}", jumelle::status::to_safe_json(value));
    } else {
        println!("{text}");
    }
}

// ---------------------------------------------------------------------------------------
// `jumelle repair`.

/// How long [`hosted_session`] waits for the daemon's answer. The question only words a
/// refusal better, and a healthy daemon answers it at once; a daemon that does not
/// answer in time is left to the pair lock, which keeps one owner per pair.
const HOSTED_LOOKUP: Duration = Duration::from_secs(2);

/// The session the daemon runs for the pair of `r`, if a daemon runs, answers within
/// [`HOSTED_LOOKUP`] and hosts it.
pub fn hosted_session(r: &Resolved) -> io::Result<Option<String>> {
    hosted_in(daemon::client(HOSTED_LOOKUP, false), |list| {
        hosted_name(list, r)
    })
}

/// [`hosted_session`] on a connection already tried: no daemon, or one too slow or too
/// busy to answer, is `None`.
fn hosted_in(
    client: io::Result<Option<ipc::Client>>,
    pick: impl FnOnce(&[ListEntry]) -> Option<String>,
) -> io::Result<Option<String>> {
    let slow = |e: io::Error| {
        if matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::ResourceBusy
        ) {
            Ok(None)
        } else {
            Err(e)
        }
    };
    let mut client = match client {
        Ok(Some(c)) => c,
        Ok(None) => return Ok(None),
        Err(e) => return slow(e),
    };
    match list(&mut client) {
        Ok(list) => Ok(pick(&list)),
        Err(e) => slow(e),
    }
}

/// Says why a command routed to the daemon was refused the pair lock here: it goes
/// through the daemon only while the daemon runs the pair's session, and otherwise runs
/// here, which needs the pair to itself. Other errors are returned as they are.
pub fn busy_here(command: &str, e: io::Error) -> io::Error {
    if e.kind() != io::ErrorKind::ResourceBusy {
        return e;
    }
    io::Error::new(
        e.kind(),
        format!(
            "{e}. `jumelle {command}` goes through the daemon only while the daemon runs \
             this pair's session; otherwise it runs here and needs the pair to itself: wait \
             for the other command, or stop the foreground `jumelle run` (the daemon then \
             takes the pair back), and run it again"
        ),
    )
}

/// `jumelle repair`: one full round in both directions that hashes every file again
/// (the saved Windows hash cache is ignored and replaced) and deletes nothing: every
/// deletion it finds is held back as a lot to approve (`jumelle approve <lot-id>`).
/// Renames still apply (nothing is lost by a rename). Runs here only: a session the
/// daemon hosts must be stopped or taken over first. `--allow-mass-delete` is refused:
/// repair applies no deletion, approved or not.
pub fn repair(args: &SyncArgs) -> io::Result<u8> {
    refuse_mass_approval_on_repair(args)?;
    let r = config::resolve(args)?;
    if let Some(name) = hosted_session(&r)? {
        return Err(io::Error::new(
            io::ErrorKind::ResourceBusy,
            format!(
                "the daemon runs this pair as session `{}`: stop it first (`jumelle daemon \
                 stop`, or `jumelle session remove {}`), then repair",
                printable(&name),
                printable(&name)
            ),
        ));
    }
    repair_here(r, &engine::wsl)
}

/// `jumelle repair --allow-mass-delete`: an error (exit code 2) rather than a flag
/// silently ignored.
fn refuse_mass_approval_on_repair(args: &SyncArgs) -> io::Result<()> {
    if args.allow_mass_delete {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "jumelle repair deletes and replaces nothing, so --allow-mass-delete does not \
             apply to it: run repair without it, then apply the lot it holds with `jumelle \
             approve <lot-id>`",
        ));
    }
    Ok(())
}

/// The round of `jumelle repair`, on the pair opened by `open`.
pub(crate) fn repair_here(r: Resolved, open: engine::Connect<'_>) -> io::Result<u8> {
    // In the pair's mode, like any round: a one-way mode repairs that way and queues the
    // rest; paused applies nothing, so there is nothing to repair.
    let direction = r.mode.direction();
    if direction == Direction::Neither {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "the pair is in mode {}: a repair would apply nothing (run it with \
                 --mode two-way, or set another mode in jumelle.toml)",
                r.mode
            ),
        ));
    }
    let out = Output {
        json: r.json,
        verbose: r.verbose,
        quiet: r.quiet,
    };
    let mut r = r;
    r.options = r
        .options
        .clone()
        .rehash(true)
        .hold_for_approval(true)
        .allow_mass_delete(false);
    let report = one_round(&r, "repair", direction, out, &|| {}, open)?;
    crate::print_report(&report, out);
    if let (Some(lot), false) = (report.held_lot, out.json) {
        println!(
            "repair deleted and replaced nothing: the deletions and replacements of Windows \
             files it found are held as lot {lot}, which no later sync applies unasked; apply \
             them with `jumelle approve {lot}`"
        );
    }
    Ok(if report.is_converged() { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_refuses_allow_mass_delete() {
        let args = SyncArgs {
            allow_mass_delete: true,
            ..SyncArgs::default()
        };
        let e = repair(&args).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(e.to_string().contains("--allow-mass-delete"), "{e}");
        assert!(refuse_mass_approval_on_repair(&SyncArgs::default()).is_ok());
    }

    #[test]
    fn a_local_trigger_waits_for_the_round_not_for_wsl_to_start() {
        let slow_start = Duration::from_millis(300);
        let wait = Duration::from_millis(150);
        // Starting takes longer than the wait: the round still gets its time.
        let got = bounded(Duration::from_secs(10), wait, move |connected| {
            std::thread::sleep(slow_start);
            connected();
            7
        });
        assert!(matches!(got, Bounded::Done(7)));
        // A round longer than the wait is abandoned.
        let got = bounded(Duration::from_secs(10), wait, move |connected| {
            connected();
            std::thread::sleep(slow_start);
        });
        assert!(matches!(got, Bounded::TimedOut));
        // A start that never ends.
        let got = bounded(wait, wait, move |_| std::thread::sleep(slow_start));
        assert!(matches!(got, Bounded::NotConnected));
        // A failure before connecting comes back as it is.
        let got = bounded(Duration::from_secs(10), wait, |_| "refused");
        assert!(matches!(got, Bounded::Done("refused")));
    }

    #[test]
    fn a_refused_pair_lock_says_the_command_needs_the_daemon_to_own_the_session() {
        let held = io::Error::new(
            io::ErrorKind::ResourceBusy,
            "another jumelle (...) is already running for this pair of folders",
        );
        let e = busy_here("pull-now", held);
        assert_eq!(e.kind(), io::ErrorKind::ResourceBusy);
        let text = e.to_string();
        assert!(
            text.starts_with("another jumelle (...) is already running")
                && text.contains("`jumelle pull-now` goes through the daemon only while the daemon runs this pair's session"),
            "{text}"
        );
        // Other errors are left alone.
        let other = busy_here("flush", io::Error::other("peer gone"));
        assert_eq!(other.to_string(), "peer gone");
    }

    #[test]
    fn local_triggers_run_in_their_own_direction() {
        for mode in Mode::ALL {
            assert_eq!(
                Trigger::Flush.local_direction(mode),
                mode.direction(),
                "{mode}"
            );
            assert_eq!(
                Trigger::Checkpoint.local_direction(mode),
                Direction::Both,
                "{mode}"
            );
            assert_eq!(
                Trigger::PullNow.local_direction(mode),
                Direction::ToWsl,
                "{mode}"
            );
        }
    }

    /// A daemon that takes this long to answer is hung, for the lookup.
    #[cfg(windows)]
    struct Hung;

    #[cfg(windows)]
    impl ipc::Handler for Hung {
        fn handle(&self, _: Request, _: ipc::ClientInfo) -> Reply {
            std::thread::sleep(Duration::from_secs(20));
            Reply::new(ExitClass::Converged, ReplyKind::Ok, "late")
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_daemon_that_does_not_answer_the_lookup_is_left_to_the_pair_lock() {
        let suffix = format!("test-route-hung-{}", std::process::id());
        let endpoint = ipc::Endpoint::with_suffix(&suffix).unwrap();
        let server = ipc::Server::bind(&endpoint, ipc::ServerOptions::default()).unwrap();
        // Left running: its handler outlives the test, and the process ends with it.
        std::thread::spawn(move || server.serve(Hung));
        let options = ipc::ClientOptions {
            reply_timeout: HOSTED_LOOKUP,
            ..ipc::ClientOptions::default()
        };
        let client = ipc::Client::connect(&endpoint, options).unwrap();
        let start = std::time::Instant::now();
        let got = hosted_in(Ok(Some(client)), |_| Some("never".into())).unwrap();
        assert_eq!(got, None);
        let took = start.elapsed();
        assert!(took < Duration::from_secs(5), "the lookup took {took:?}");
        // Every connection slot taken: the same.
        let busy = daemon::ipc_error(ipc::Error::Busy);
        assert_eq!(hosted_in(Err(busy), |_| Some("x".into())).unwrap(), None);
        // Other failures still come back.
        let refused = io::Error::new(io::ErrorKind::PermissionDenied, "refused");
        assert!(hosted_in(Err(refused), |_| None).is_err());
        assert_eq!(hosted_in(Ok(None), |_| Some("x".into())).unwrap(), None);
    }

    #[test]
    fn a_resolve_without_an_answer_in_time_is_not_a_success() {
        let timeout = Reply::new(ExitClass::Pending, ReplyKind::Timeout, "no answer in time");
        assert_eq!(resolve_exit(&timeout, timeout.exit.code()), 1);
        // Resolved: 0, whatever else the round left.
        let pending = Reply::new(ExitClass::Pending, ReplyKind::Pending, "a: 1 conflict");
        assert_eq!(resolve_exit(&pending, 1), 0);
    }
}
