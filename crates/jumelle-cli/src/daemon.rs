//! The per-user daemon (SPEC §5.4, ADR 0020): `jumelle daemon start|stop|status` and the
//! hidden `jumelle daemon serve` it starts.
//!
//! The daemon only hosts sessions and serves the named pipe (`jumelle::ipc`): each
//! registered session runs [`engine::run`], the engine of `jumelle run`, on a thread of
//! its own that holds the pair lock; every IPC request is handed to that session's
//! [`Control`] (or to the registry), and its answer comes back as the reply. No sync
//! decision is taken here.

use crate::{
    config::{self, Resolved, SyncArgs},
    engine,
    registry::{self, Registry},
};
use clap::{Args, Subcommand};
use jumelle::{
    Command, CommandError, Control, Mode, Preserved, PreservedId, RestoreOutcome, Session, Side,
    SyncOptions, SyncReport, WatchEvent,
    ipc::{
        self, ClientInfo, ExitClass, Handler, Keep, KeptKey, Reply, ReplyKind, Request, ServerEvent,
    },
    printable,
    status::{
        OfflineReason, Reporter, Status, Timestamp, is_lost_connection, observe, process_alive,
        read_status,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// `JUMELLE_DAEMON_ENDPOINT`: a suffix for the pipe name (`\\.\pipe\jumelle-<SID>-<suffix>`),
/// so tests and side-by-side installs never talk to the user's daemon. Its state, log
/// and registry follow `LOCALAPPDATA`.
pub const ENDPOINT_ENV: &str = "JUMELLE_DAEMON_ENDPOINT";

/// The daemon log is rotated above this size; this many old files are kept.
const LOG_MAX: u64 = 1 << 20;
const LOG_KEEP: usize = 3;
/// After a take-over, the daemon waits for the foreground run to own the pair (its
/// status.json names a live process) and then to end. A run that does not show up in
/// this long (it failed, or keeps no status) gives the pair back to the daemon. Long
/// enough for a cold WSL start and a first full scan before the pair is locked.
const HOLD_OFF: Duration = Duration::from_secs(120);
/// How often the daemon looks for the foreground run while it waits.
const OWNER_POLL: Duration = Duration::from_millis(250);
/// First and longest delay before restarting a session that stopped unexpectedly.
const RESTART_BASE: Duration = Duration::from_secs(1);
const RESTART_MAX: Duration = Duration::from_secs(60);
/// Longest wait for a final flush (stop, remove, take-over), as the CLI waits.
pub const FINAL_FLUSH_WAIT: Duration = Duration::from_secs(600);

#[derive(Subcommand)]
pub enum DaemonCommand {
    /// Start the background daemon for this Windows user (no console window). It hosts
    /// every session registered with `jumelle session add` and serves `jumelle status`,
    /// `flush`, `mode`... Exit code 0 when it answers, 2 otherwise.
    Start(DaemonArgs),
    /// Stop the daemon: a final flush per session, then exit. Exit code 0 if every
    /// session converged, 1 if paths remain unpublished, 2 on failure.
    Stop(DaemonArgs),
    /// Is the daemon running, and what does each session do? Exit code 0 running, 1 not
    /// running, 2 error.
    Status(DaemonArgs),
    /// Run the daemon in this process (what `daemon start` launches).
    #[command(hide = true)]
    Serve,
}

#[derive(Args)]
pub struct DaemonArgs {
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

pub fn run(command: &DaemonCommand) -> io::Result<u8> {
    match command {
        DaemonCommand::Start(a) => start(a),
        DaemonCommand::Stop(a) => stop(a),
        DaemonCommand::Status(a) => status(a),
        DaemonCommand::Serve => serve(),
    }
}

// ---------------------------------------------------------------------------------------
// Client side.

/// Where this user's daemon listens.
pub fn endpoint() -> Result<ipc::Endpoint, ipc::Error> {
    match std::env::var(ENDPOINT_ENV) {
        Ok(suffix) if !suffix.is_empty() => ipc::Endpoint::with_suffix(&suffix),
        _ => ipc::Endpoint::current_user(),
    }
}

pub fn ipc_error(e: ipc::Error) -> io::Error {
    let kind = match &e {
        ipc::Error::NoDaemon { .. } => io::ErrorKind::NotFound,
        ipc::Error::TimedOut(_) => io::ErrorKind::TimedOut,
        ipc::Error::Busy => io::ErrorKind::ResourceBusy,
        ipc::Error::Refused(_) | ipc::Error::Squatted { .. } => io::ErrorKind::PermissionDenied,
        _ => io::ErrorKind::Other,
    };
    let text = match &e {
        ipc::Error::Incompatible { server_version, .. } => format!(
            "the daemon runs jumelle {}, this is {}: restart it (`jumelle daemon stop`, then \
             `jumelle daemon start`)",
            printable(server_version),
            jumelle::VERSION
        ),
        _ => format!("daemon: {e}"),
    };
    io::Error::new(kind, text)
}

/// The daemon, if one runs; `None` means work locally.
pub fn client(reply_timeout: Duration, skew: bool) -> io::Result<Option<ipc::Client>> {
    let endpoint = match endpoint() {
        Ok(e) => e,
        Err(e) if e.is_no_daemon() => return Ok(None),
        Err(e) => return Err(ipc_error(e)),
    };
    let options = ipc::ClientOptions {
        reply_timeout,
        allow_version_skew: skew,
        ..ipc::ClientOptions::default()
    };
    match ipc::Client::connect(&endpoint, options) {
        Ok(c) => Ok(Some(c)),
        Err(e) => without_daemon(e, &mut io::stderr()),
    }
}

/// What a failed connection means for a command: `Ok(None)` to work locally (no daemon,
/// or an untrusted process holding its name, after a warning on `warn`), an error
/// otherwise.
fn without_daemon<T>(e: ipc::Error, warn: &mut dyn io::Write) -> io::Result<Option<T>> {
    if e.is_no_daemon() {
        return Ok(None);
    }
    // Nothing was sent to the squatter, and the work does not need a daemon: the pair
    // lock keeps one owner per pair.
    if e.is_squatted() {
        let _ = writeln!(warn, "warning: {e}; working without the daemon");
        return Ok(None);
    }
    Err(ipc_error(e))
}

/// Sends one request; a transport error is an error, a reply is a reply.
pub fn request(client: &mut ipc::Client, request: &Request) -> io::Result<Reply> {
    client.request(request).map_err(ipc_error)
}

/// The warning of `daemon start` when the daemon that already runs is of another version
/// (it then serves only `ping` and `stop`).
fn other_version_warning(server: &ipc::ServerInfo) -> Option<String> {
    (!server.compatible()).then(|| {
        format!(
            "warning: the daemon that runs is jumelle {} (IPC protocol {}), this is jumelle {} \
             (IPC protocol {}): it serves this version's commands only once restarted \
             (`jumelle daemon stop`, then `jumelle daemon start`)",
            printable(&server.version),
            server.protocol,
            jumelle::VERSION,
            ipc::IPC_PROTOCOL
        )
    })
}

fn start(args: &DaemonArgs) -> io::Result<u8> {
    match ensure_running()? {
        Running::Already(server, reply) => {
            say(
                args.json,
                &serde_json::json!({"running": true, "started": false, "pid": server.pid,
                    "version": server.version, "compatible": server.compatible()}),
                &format!("the daemon already runs (pid {}): {reply}", server.pid),
            );
            // Still exit code 0: a daemon runs, as asked.
            if let Some(warning) = other_version_warning(&server) {
                eprintln!("{warning}");
            }
        }
        Running::Started(pid, log) => say(
            args.json,
            &serde_json::json!({"running": true, "started": true, "pid": pid, "log": log}),
            &format!("daemon started (pid {pid}); log: {}", log.display()),
        ),
    }
    Ok(0)
}

/// What [`ensure_running`] found or did.
pub enum Running {
    /// A daemon ran already, maybe of another version; its answer to `ping`.
    Already(ipc::ServerInfo, Reply),
    /// Started now: its pid and its log.
    Started(u32, PathBuf),
}

/// Starts the daemon unless one runs, and waits until it answers. Prints nothing.
pub fn ensure_running() -> io::Result<Running> {
    if let Some(mut c) = client(Duration::from_secs(5), true)? {
        let server = c.server().clone();
        let reply = request(&mut c, &Request::Ping)?;
        return Ok(Running::Already(server, reply));
    }
    if !cfg!(windows) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the daemon runs on Windows only",
        ));
    }
    let dir = daemon_dir()?;
    fs::create_dir_all(&dir)?;
    let mut child = spawn_detached(&dir)?;
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if let Some(mut c) = client(Duration::from_secs(5), true)? {
            request(&mut c, &Request::Ping)?;
            return Ok(Running::Started(c.server().pid, dir.join("daemon.log")));
        }
        if let Some(code) = child.try_wait()? {
            let tail = log_tail(&dir.join("daemon.log"));
            return Err(io::Error::other(format!(
                "the daemon exited at once ({code}){}",
                tail.map(|t| format!(": {}", printable(&t)))
                    .unwrap_or_default()
            )));
        }
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the daemon did not answer within 20 s; see its log",
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts `jumelle daemon serve` with no console, outside the caller's console group
/// (and job, when allowed), its folder as working directory so it never holds a
/// project folder open.
fn spawn_detached(dir: &Path) -> io::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    // Or the daemon would keep our caller's pipes open while it runs.
    ipc::keep_std_handles();
    let make = || {
        let mut cmd = std::process::Command::new(&exe);
        cmd.args(["daemon", "serve"])
            .current_dir(dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        cmd
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        let flags = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        match make()
            .creation_flags(flags | CREATE_BREAKAWAY_FROM_JOB)
            .spawn()
        {
            Ok(child) => Ok(child),
            // The caller's job forbids breaking away: start inside it.
            Err(_) => make().creation_flags(flags).spawn(),
        }
    }
    #[cfg(not(windows))]
    {
        make().spawn()
    }
}

/// Stops the daemon, if one runs, after its final flushes, and waits until it is gone.
/// Prints nothing.
pub fn stop_running() -> io::Result<Option<Reply>> {
    let Some(mut c) = client(FINAL_FLUSH_WAIT, true)? else {
        return Ok(None);
    };
    let pid = c.server().pid;
    let reply = request(&mut c, &Request::Stop)?;
    drop(c);
    // It stops accepting once the reply is out.
    let deadline = Instant::now() + Duration::from_secs(15);
    while process_alive(pid) == Some(true) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(Some(reply))
}

fn stop(args: &DaemonArgs) -> io::Result<u8> {
    let Some(reply) = stop_running()? else {
        say(
            args.json,
            &serde_json::json!({"running": false}),
            "no daemon is running",
        );
        return Ok(0);
    };
    if args.json {
        println!(
            "{}",
            jumelle::status::to_safe_json(&serde_json::json!({
                "exit": reply.exit.code(), "kind": reply.kind, "message": reply.message,
                "body": reply.body,
            }))
        );
    } else {
        println!("{reply}");
        if let Ok(body) = reply.body_as::<StopBody>() {
            for s in body.sessions {
                println!("  {}: {}", printable(&s.name), printable(&s.message));
            }
        }
    }
    Ok(stop_exit(&reply))
}

/// The exit code of a reply that stopped sessions: the worst of their final flushes (0
/// converged, 1 paths may remain unpublished, 2 a flush failed), or the reply's own.
pub fn stop_exit(reply: &Reply) -> u8 {
    let own = reply.exit.code();
    reply
        .body_as::<StopBody>()
        .ok()
        .and_then(|b| b.sessions.iter().map(|s| s.exit.min(2)).max())
        .map_or(own, |worst| worst.max(own))
}

fn status(args: &DaemonArgs) -> io::Result<u8> {
    let Some(mut c) = client(Duration::from_secs(10), true)? else {
        say(
            args.json,
            &serde_json::json!({"running": false}),
            "no daemon is running",
        );
        return Ok(1);
    };
    let server = c.server().clone();
    if !server.compatible() {
        let text = format!(
            "a daemon of another version runs (pid {}, jumelle {}): restart it",
            server.pid,
            printable(&server.version)
        );
        say(
            args.json,
            &serde_json::json!({"running": true, "pid": server.pid,
                "version": server.version, "compatible": false}),
            &text,
        );
        return Ok(2);
    }
    let reply = request(&mut c, &Request::SessionList)?;
    let list: ListBody = reply
        .body_as()
        .map_err(|e| io::Error::other(e.to_string()))?;
    if args.json {
        println!(
            "{}",
            jumelle::status::to_safe_json(&serde_json::json!({
                "running": true, "pid": server.pid, "version": server.version,
                "compatible": true, "sessions": list.sessions,
            }))
        );
    } else {
        println!(
            "the daemon runs (pid {}, jumelle {}), {} session(s)",
            server.pid,
            printable(&server.version),
            list.sessions.len()
        );
        for s in &list.sessions {
            println!(
                "  {}: {} ({}, {})",
                printable(&s.name),
                s.state.as_deref().map(printable).unwrap_or_default(),
                s.mode,
                printable(&s.host)
            );
        }
    }
    Ok(0)
}

fn say(json: bool, value: &serde_json::Value, text: &str) {
    if json {
        println!("{}", jumelle::status::to_safe_json(value));
    } else {
        println!("{text}");
    }
}

/// `%LOCALAPPDATA%\jumelle\daemon`: the log, and the daemon's working folder.
pub fn daemon_dir() -> io::Result<PathBuf> {
    config::local_dir("daemon").ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no folder for Jumelle's files (set LOCALAPPDATA)",
        )
    })
}

fn log_tail(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().last().map(str::to_owned)
}

// ---------------------------------------------------------------------------------------
// Reply bodies (ADR 0020): a stable interface, documented in docs/daemon-ipc.md.

/// `flush`, `checkpoint`, `pull-now`, `resolve`, `approve`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ReportBody {
    pub session: String,
    pub mode: Mode,
    /// The round's report, as `jumelle sync --json` prints it.
    pub report: serde_json::Value,
}

/// `kept`.
#[derive(Debug, Serialize, Deserialize)]
pub struct KeptBody {
    pub session: String,
    /// In the order of `jumelle restore --list`.
    pub versions: Vec<KeptVersion>,
    /// There are others after the last one.
    pub more: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct KeptVersion {
    pub side: Side,
    pub id: String,
    pub size: u64,
}

/// `restore`.
#[derive(Debug, Serialize, Deserialize)]
pub struct RestoredBody {
    pub session: String,
    pub mode: Mode,
    /// False: the same content was already there.
    pub restored: bool,
    pub bytes: u64,
}

/// `status`.
#[derive(Debug, Serialize, Deserialize)]
pub struct StatusBody {
    pub sessions: Vec<SessionStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionStatus {
    pub name: String,
    pub config: PathBuf,
    pub status_file: Option<PathBuf>,
    /// The `status.json` document as it would be written now; `null` before the
    /// session's configuration could be read.
    pub status: Option<Status>,
}

/// `session-list`, and what `jumelle daemon status` shows.
#[derive(Debug, Serialize, Deserialize)]
pub struct ListBody {
    pub sessions: Vec<ListEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ListEntry {
    pub name: String,
    pub config: PathBuf,
    pub mode: Mode,
    /// The pair's status.json, which identifies the pair (`null` if the config cannot
    /// be read).
    pub status_file: Option<PathBuf>,
    /// The written state of the session (`synced`, `pending`...), if known.
    pub state: Option<String>,
    /// What the host does with it: `running`, `connecting`, `waiting` (another process
    /// owns the pair), `restarting`, `stopped`, `error: ...`.
    pub host: String,
}

/// `set-mode`.
#[derive(Debug, Serialize, Deserialize)]
pub struct ModeBody {
    pub session: String,
    pub mode: Mode,
    pub previous: Mode,
}

/// `stop`, `session-remove`, `take-over`: what each final flush gave.
#[derive(Debug, Serialize, Deserialize)]
pub struct StopBody {
    pub sessions: Vec<Stopped>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Stopped {
    pub name: String,
    /// 0 converged, 1 paths may remain unpublished, 2 the flush failed.
    pub exit: u8,
    pub message: String,
    pub report: Option<serde_json::Value>,
}

// ---------------------------------------------------------------------------------------
// The host.

/// How the host opens a session's connection (tests use in-process peers).
pub type Connector = Arc<dyn Fn(&Resolved, SyncOptions) -> io::Result<Session> + Send + Sync>;

/// The production connector: the pair's transport, unless another process obviously
/// owns the pair (its status.json says a live process runs it), in which case no peer is
/// started just to find the lock taken.
pub fn wsl_connector() -> Connector {
    Arc::new(|r: &Resolved, options: SyncOptions| {
        if let Some(owner) = foreign_owner(r) {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!("the pair is synced by another process (pid {owner})"),
            ));
        }
        r.pair.connect(r.transport, options)
    })
}

/// What the pair's `status.json` says of a foreground run since a take-over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Foreground {
    /// No run has reported since.
    NotSeen,
    /// A live process runs the pair (its pid).
    Running(u32),
    /// A run that started reporting since has stopped (or died: its heartbeat is stale).
    Ended,
}

/// How the daemon sees a foreground run after a take-over at the given time:
/// [`foreground`] (tests use their own).
pub type OwnerProbe = Arc<dyn Fn(&Resolved, Timestamp) -> Foreground + Send + Sync>;

/// [`Foreground`] from the pair's `status.json`.
fn foreground(r: &Resolved, since: Timestamp) -> Foreground {
    let Some(status) = r
        .state_dir
        .as_ref()
        .and_then(|dir| r.pair.status_file(dir).ok())
        .and_then(|file| read_status(&file).ok())
    else {
        return Foreground::NotSeen;
    };
    foreground_of(&status, Timestamp::now(), process_alive(status.pid), since)
}

/// [`Foreground`] from a status read at `now`. A run that came and went between two looks
/// is told by its `started`, later than the take-over (both are this machine's clock).
fn foreground_of(
    status: &Status,
    now: Timestamp,
    alive: Option<bool>,
    since: Timestamp,
) -> Foreground {
    match live_owner(status, now, alive) {
        Some(pid) => Foreground::Running(pid),
        None if status.pid != std::process::id() && status.started >= since => Foreground::Ended,
        None => Foreground::NotSeen,
    }
}

/// The pid of another live process whose status.json says it runs this pair.
fn foreign_owner(r: &Resolved) -> Option<u32> {
    let dir = r.state_dir.as_ref()?;
    let status = read_status(&r.pair.status_file(dir).ok()?).ok()?;
    live_owner(&status, Timestamp::now(), process_alive(status.pid))
}

/// The owner a status.json names, if it is another process that is alive (`alive`) and
/// still keeps the file's heartbeat fresh. A stale heartbeat means its writer died without
/// saying so (a logoff, a crash) and its pid may have been reused by another program: not
/// an owner. This only spares starting a peer; the pair lock decides when connecting.
fn live_owner(status: &Status, now: Timestamp, alive: Option<bool>) -> Option<u32> {
    if !status.running || status.pid == std::process::id() || alive != Some(true) {
        return None;
    }
    let seen = observe(status, now, alive);
    (seen.offline != Some(OfflineReason::StaleHeartbeat)).then_some(status.pid)
}

/// The daemon log, rotated by size.
pub struct Log {
    path: Option<PathBuf>,
    file: Mutex<Option<fs::File>>,
}

impl Log {
    pub fn open(path: Option<PathBuf>) -> Self {
        Self {
            path,
            file: Mutex::new(None),
        }
    }

    pub fn line(&self, who: &str, text: &str) {
        let Some(path) = &self.path else {
            return;
        };
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let size = file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map_or(0, |m| m.len());
        if size > LOG_MAX {
            *file = None;
            for n in (1..LOG_KEEP).rev() {
                let _ = fs::rename(rotated(path, n), rotated(path, n + 1));
            }
            let _ = fs::rename(path, rotated(path, 1));
        }
        if file.is_none() {
            *file = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .ok();
        }
        if let Some(f) = file.as_mut() {
            // Messages can quote the WSL side: never let them drive a terminal.
            let _ = writeln!(
                f,
                "{} [{}] {}",
                Timestamp::now(),
                printable(who),
                printable(text)
            );
        }
    }
}

fn rotated(path: &Path, n: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// What a session thread is doing, for `session list`.
type Note = Arc<Mutex<String>>;

struct Hosted {
    name: String,
    config: PathBuf,
    control: Control,
    reporter: Arc<Mutex<Option<Arc<Reporter>>>>,
    status_file: Arc<Mutex<Option<PathBuf>>>,
    note: Note,
    /// Interrupts the thread's waits (restart backoff, hold-off).
    wake: mpsc::Sender<()>,
    thread: Option<JoinHandle<()>>,
    /// The final flush, once the thread stopped.
    last: Arc<Mutex<Option<io::Result<Option<SyncReport>>>>>,
}

/// Every hosted session, and the registry they come from.
pub struct Host {
    sessions: Mutex<BTreeMap<String, Hosted>>,
    registry: Mutex<()>,
    registry_path: PathBuf,
    connector: Connector,
    log: Arc<Log>,
    stopping: AtomicBool,
    /// Longest wait of a session released by `take-over` for the foreground run to own
    /// the pair.
    hold_off: Duration,
    owner: OwnerProbe,
    /// Held across a change to what is hosted that spans several steps (add, remove,
    /// take-over), so two of them never interleave. Taken before `registry`.
    changes: Mutex<()>,
}

impl Host {
    pub fn new(registry_path: PathBuf, connector: Connector, log: Arc<Log>) -> Self {
        Self {
            sessions: Mutex::new(BTreeMap::new()),
            registry: Mutex::new(()),
            registry_path,
            connector,
            log,
            stopping: AtomicBool::new(false),
            hold_off: HOLD_OFF,
            owner: Arc::new(foreground),
            changes: Mutex::new(()),
        }
    }

    /// With another take-over hold-off (tests).
    #[cfg(all(test, windows))]
    pub fn with_hold_off(mut self, d: Duration) -> Self {
        self.hold_off = d;
        self
    }

    /// With another way to see a foreground run (tests).
    #[cfg(all(test, windows))]
    pub fn with_owner(mut self, owner: OwnerProbe) -> Self {
        self.owner = owner;
        self
    }

    fn changes(&self) -> std::sync::MutexGuard<'_, ()> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Hosted>> {
        self.sessions.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Hosts every registered session (those not hosted yet).
    pub fn load(&self) -> io::Result<()> {
        let _changes = self.changes();
        let registry = Registry::load(&self.registry_path)?;
        for entry in registry.sessions {
            self.host(&entry.name, entry.config, None);
        }
        Ok(())
    }

    /// Starts hosting `name` (once a foreground run is done with it, given `hold_off`).
    fn host(&self, name: &str, config: PathBuf, hold_off: Option<Duration>) -> bool {
        self.host_in(name, config, hold_off, None)
    }

    /// Starts hosting `name`; false, hosting nothing, when a session of that name is
    /// hosted already or the daemon is stopping.
    fn host_in(
        &self,
        name: &str,
        config: PathBuf,
        hold_off: Option<Duration>,
        mode: Option<Mode>,
    ) -> bool {
        let key = name.to_ascii_lowercase();
        // Under the lock `stop_all` takes after it sets `stopping`: a session is either
        // inserted before and stopped by it, or not hosted at all.
        let mut sessions = self.sessions();
        if self.stopping.load(Ordering::SeqCst) || sessions.contains_key(&key) {
            return false;
        }
        let control = Control::new(mode.unwrap_or_default());
        let (wake, woken) = mpsc::channel();
        let mut hosted = Hosted {
            name: name.to_owned(),
            config: config.clone(),
            control: control.clone(),
            reporter: Arc::default(),
            status_file: Arc::default(),
            note: Arc::new(Mutex::new("starting".into())),
            wake,
            thread: None,
            last: Arc::default(),
        };
        let worker = Worker {
            name: name.to_owned(),
            config,
            control,
            reporter: hosted.reporter.clone(),
            status_file: hosted.status_file.clone(),
            note: hosted.note.clone(),
            last: hosted.last.clone(),
            connector: self.connector.clone(),
            owner: self.owner.clone(),
            registry_path: self.registry_path.clone(),
            log: self.log.clone(),
            keep_mode: mode.is_some(),
        };
        // Taken here, not on the new thread: a take-over replies once this returns, and a
        // quick foreground run could otherwise start before a loaded machine ran the
        // thread, look older than the take-over, and be waited for until the hold-off.
        let since = Timestamp::now();
        let spawned = std::thread::Builder::new()
            .name(format!("jumelle-session-{name}"))
            .spawn(move || {
                // As late as on a loaded machine (see `a_take_over_is_timed_before_its_reply`).
                #[cfg(test)]
                std::thread::sleep(Duration::from_millis(20));
                worker.run(&woken, hold_off, since)
            });
        match spawned {
            Ok(t) => hosted.thread = Some(t),
            Err(e) => {
                self.log
                    .line(name, &format!("cannot start the session thread: {e}"));
                *hosted.note.lock().unwrap_or_else(|e| e.into_inner()) =
                    format!("error: cannot start a thread: {e}");
            }
        }
        sessions.insert(key, hosted);
        drop(sessions);
        self.log.line(name, "hosted");
        true
    }

    /// Stops hosting `name` with a final flush; returns its outcome.
    fn unhost(&self, name: &str) -> Option<(Hosted, io::Result<Option<SyncReport>>)> {
        let mut hosted = self.sessions().remove(&name.to_ascii_lowercase())?;
        let result = finish(&mut hosted);
        self.log.line(&hosted.name, &describe_final(&result));
        Some((hosted, result))
    }

    /// The session a request names (`None`: the only one).
    fn pick(&self, session: Option<&str>) -> Result<(String, Control), Reply> {
        let sessions = self.sessions();
        match session {
            Some(name) => sessions
                .get(&name.to_ascii_lowercase())
                .map(|h| (h.name.clone(), h.control.clone()))
                .ok_or_else(|| {
                    Reply::error(
                        ReplyKind::UnknownSession,
                        format!("the daemon hosts no session named `{}`", printable(name)),
                    )
                }),
            None => {
                let mut all = sessions.values();
                match (all.next(), all.next()) {
                    (Some(h), None) => Ok((h.name.clone(), h.control.clone())),
                    (None, _) => Err(Reply::error(
                        ReplyKind::UnknownSession,
                        "the daemon hosts no session (add one with `jumelle session add`)",
                    )),
                    (Some(_), Some(_)) => Err(Reply::error(
                        ReplyKind::InvalidRequest,
                        "the daemon hosts several sessions: name one",
                    )),
                }
            }
        }
    }

    fn list(&self) -> Vec<ListEntry> {
        self.sessions()
            .values()
            .map(|h| {
                let reporter = h.reporter.lock().unwrap_or_else(|e| e.into_inner()).clone();
                ListEntry {
                    name: h.name.clone(),
                    config: h.config.clone(),
                    mode: h.control.mode(),
                    status_file: h
                        .status_file
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone(),
                    state: reporter.map(|r| r.snapshot().state.as_str().to_owned()),
                    host: h.note.lock().unwrap_or_else(|e| e.into_inner()).clone(),
                }
            })
            .collect()
    }

    fn statuses(&self, session: Option<&str>) -> Result<StatusBody, Reply> {
        let wanted = match session {
            Some(s) => Some(self.pick(Some(s))?.0.to_ascii_lowercase()),
            None => None,
        };
        let sessions = self
            .sessions()
            .iter()
            .filter(|(k, _)| wanted.as_ref().is_none_or(|w| w == *k))
            .map(|(_, h)| SessionStatus {
                name: h.name.clone(),
                config: h.config.clone(),
                status_file: h
                    .status_file
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                status: h
                    .reporter
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .map(|r| r.snapshot()),
            })
            .collect();
        Ok(StatusBody { sessions })
    }

    /// Stops every session (final flushes in parallel).
    pub fn stop_all(&self) -> StopBody {
        self.stopping.store(true, Ordering::SeqCst);
        let all: Vec<Hosted> = std::mem::take(&mut *self.sessions())
            .into_values()
            .collect();
        for h in &all {
            h.control.shutdown();
            let _ = h.wake.send(());
        }
        let sessions = all
            .into_iter()
            .map(|mut h| {
                let result = finish(&mut h);
                self.log.line(&h.name, &describe_final(&result));
                stopped(&h.name, &result)
            })
            .collect();
        StopBody { sessions }
    }

    fn registry_add(&self, name: &str, config: &Path) -> Result<registry::Entry, Reply> {
        let _guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let mut registry = Registry::load(&self.registry_path).map_err(refused)?;
        let entry = registry
            .add(name, config.to_owned())
            .map_err(refused)?
            .clone();
        registry.save(&self.registry_path).map_err(failed)?;
        Ok(entry)
    }

    /// Refuses a session config the WSL side could rewrite ([`registry::check_placement`]).
    fn check_placement(
        &self,
        name: &str,
        config: &Path,
        windows_root: Option<&Path>,
        store_dir: Option<&Path>,
    ) -> Result<(), registry::RegistryError> {
        check_placement_in(&self.registry_path, name, config, windows_root, store_dir)
    }

    /// The config the registry lists for `name`, if it lists it.
    fn registered(&self, name: &str) -> Result<Option<PathBuf>, registry::RegistryError> {
        let _guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        Ok(Registry::load(&self.registry_path)?
            .sessions
            .into_iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
            .map(|e| e.config))
    }

    fn registry_remove(&self, name: &str) -> Result<registry::Entry, Reply> {
        let _guard = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        let mut registry = Registry::load(&self.registry_path).map_err(refused)?;
        let entry = registry.remove(name).map_err(|e| match e {
            registry::RegistryError::UnknownSession(_) => {
                Reply::error(ReplyKind::UnknownSession, e.to_string())
            }
            e => refused(e),
        })?;
        registry.save(&self.registry_path).map_err(failed)?;
        Ok(entry)
    }
}

fn check_placement_in(
    registry_path: &Path,
    name: &str,
    config: &Path,
    windows_root: Option<&Path>,
    store_dir: Option<&Path>,
) -> Result<(), registry::RegistryError> {
    let registry = Registry::load(registry_path)?;
    let others = registry::placed(&registry, name);
    registry::check_placement(name, config, windows_root, &others)?;
    registry::check_stores(name, store_dir, windows_root, &others)
}

fn refused(e: impl std::fmt::Display) -> Reply {
    Reply::error(ReplyKind::Refused, e.to_string())
}

fn failed(e: impl std::fmt::Display) -> Reply {
    Reply::error(ReplyKind::Failed, e.to_string())
}

/// Stops a hosted session with a final flush and joins its thread.
fn finish(h: &mut Hosted) -> io::Result<Option<SyncReport>> {
    h.control.shutdown();
    let _ = h.wake.send(());
    if let Some(t) = h.thread.take() {
        let _ = t.join();
    }
    h.last
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or(Ok(None))
}

fn describe_final(result: &io::Result<Option<SyncReport>>) -> String {
    match result {
        Ok(Some(r)) if r.is_converged() => format!("stopped after a final flush: {r}"),
        Ok(Some(r)) => format!("stopped; paths remain unpublished: {r}"),
        Ok(None) => "stopped; no final flush ran (paths may remain unpublished)".into(),
        Err(e) => format!("stopped without a final flush: {e}"),
    }
}

/// The exit code of a final flush: 0 converged, 1 paths may remain unpublished (not
/// converged, no connection to flush over, or no flush ran: the session was waiting or
/// restarting), 2 a failed flush.
pub fn final_exit(result: &io::Result<Option<SyncReport>>) -> u8 {
    match result {
        Ok(Some(r)) if r.is_converged() => 0,
        Ok(Some(_)) => 1,
        Ok(None) => 1,
        Err(e) if e.kind() == io::ErrorKind::NotConnected || is_lost_connection(e) => 1,
        Err(_) => 2,
    }
}

fn stopped(name: &str, result: &io::Result<Option<SyncReport>>) -> Stopped {
    Stopped {
        name: name.to_owned(),
        exit: final_exit(result),
        message: describe_final(result),
        report: match result {
            Ok(Some(r)) => Some(config::report_value(r)),
            _ => None,
        },
    }
}

/// One session thread: resolves the config, runs the engine, restarts it with growing
/// delays if it stops unexpectedly (a panic), until the control stops it.
struct Worker {
    name: String,
    config: PathBuf,
    control: Control,
    reporter: Arc<Mutex<Option<Arc<Reporter>>>>,
    status_file: Arc<Mutex<Option<PathBuf>>>,
    note: Note,
    last: Arc<Mutex<Option<io::Result<Option<SyncReport>>>>>,
    connector: Connector,
    owner: OwnerProbe,
    /// Checked again before every start: a config WSL could rewrite is not loaded.
    registry_path: PathBuf,
    log: Arc<Log>,
    /// The mode was set at runtime: keep it over the config's.
    keep_mode: bool,
}

impl Worker {
    fn set_note(&self, text: impl Into<String>) {
        *self.note.lock().unwrap_or_else(|e| e.into_inner()) = text.into();
    }

    /// Waits `d` unless woken (a stop).
    fn pause(&self, woken: &mpsc::Receiver<()>, d: Duration) {
        let _ = woken.recv_timeout(d);
    }

    /// After a take-over (at `since`): waits until the foreground run owns the pair and
    /// then until it ended, or `longest` if it never shows up. Starting the daemon's peer
    /// as soon as a fixed delay ran out would race a foreground run that is still starting
    /// (a cold WSL, a first scan) and take the pair from it.
    fn wait_for_foreground(
        &self,
        r: &Resolved,
        since: Timestamp,
        woken: &mpsc::Receiver<()>,
        longest: Duration,
    ) {
        self.set_note(format!(
            "{} (taken over by a foreground run)",
            crate::route::WAITING
        ));
        let started = Instant::now();
        let mut seen = false;
        while !self.control.is_stopped() {
            match (self.owner)(r, since) {
                Foreground::Running(pid) if !seen => {
                    seen = true;
                    self.log.line(
                        &self.name,
                        &format!("the foreground run (pid {pid}) owns the pair"),
                    );
                }
                Foreground::Running(_) => {}
                Foreground::Ended => {
                    self.log.line(&self.name, "the foreground run ended");
                    return;
                }
                Foreground::NotSeen if seen => {
                    self.log.line(&self.name, "the foreground run ended");
                    return;
                }
                Foreground::NotSeen if started.elapsed() >= longest => {
                    self.log.line(
                        &self.name,
                        "no foreground run took the pair in time: syncing it again",
                    );
                    return;
                }
                Foreground::NotSeen => {}
            }
            match woken.recv_timeout(OWNER_POLL) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                // A stop, or the host dropped the session.
                _ => return,
            }
        }
    }

    /// `since`: when the session was hosted (for a take-over, before its reply went out: a
    /// foreground run starts after it).
    fn run(self, woken: &mpsc::Receiver<()>, hold_off: Option<Duration>, since: Timestamp) {
        let mut hold_off = hold_off;
        if hold_off.is_some() {
            self.set_note(format!(
                "{} (taken over by a foreground run)",
                crate::route::WAITING
            ));
        }
        let mut delay = RESTART_BASE;
        let mut first = true;
        while !self.control.is_stopped() {
            let r = match config::resolve(&SyncArgs {
                config: Some(self.config.clone()),
                ..SyncArgs::default()
            }) {
                Ok(r) => r,
                Err(e) => {
                    self.log.line(&self.name, &format!("configuration: {e}"));
                    self.set_note(format!("error: {e}"));
                    self.pause(woken, delay);
                    delay = (delay * 2).min(RESTART_MAX);
                    continue;
                }
            };
            let placed =
                check_placement_in(&self.registry_path, &self.name, &self.config, None, None)
                    .and_then(|()| {
                        // Every start: no registered pair may reach this pair's store, nor this
                        // pair another's (ADR 0022).
                        let registry = Registry::load(&self.registry_path)?;
                        registry::check_stores(
                            &self.name,
                            r.store_dir.as_deref(),
                            Some(&r.pair.windows_root),
                            &registry::placed(&registry, &self.name),
                        )
                    });
            if let Err(e) = placed {
                self.log.line(&self.name, &format!("not started: {e}"));
                self.set_note(format!("error: {e}"));
                self.pause(woken, delay);
                delay = (delay * 2).min(RESTART_MAX);
                continue;
            }
            if let Some(longest) = hold_off.take() {
                self.wait_for_foreground(&r, since, woken, longest);
                if self.control.is_stopped() {
                    break;
                }
            }
            if first && !self.keep_mode {
                self.control.set_mode(r.mode);
            }
            first = false;
            let status_file = r
                .state_dir
                .as_ref()
                .and_then(|dir| r.pair.status_file(dir).ok());
            *self.status_file.lock().unwrap_or_else(|e| e.into_inner()) = status_file;
            let reporter = engine::reporter(&r, "daemon").map(Arc::new);
            *self.reporter.lock().unwrap_or_else(|e| e.into_inner()) = reporter.clone();
            self.set_note("connecting");
            let connector = self.connector.clone();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine::run_with(
                    &r,
                    &r.watch,
                    &self.control,
                    None,
                    reporter.as_deref(),
                    &|r, o| connector(r, o),
                    |event| self.on_event(event),
                )
            }));
            match outcome {
                Ok(result) => {
                    *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                    self.set_note("stopped");
                    return;
                }
                Err(panic) => {
                    let what = panic
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| panic.downcast_ref::<String>().cloned())
                        .unwrap_or_default();
                    let e = io::Error::other(format!(
                        "the session stopped unexpectedly ({what}); restarting in {delay:?}"
                    ));
                    self.log.line(&self.name, &e.to_string());
                    if let Some(reporter) = &reporter {
                        reporter.failed(&e);
                        reporter.finish();
                    }
                    self.set_note(format!("restarting: {}", printable(&what)));
                    self.pause(woken, delay);
                    delay = (delay * 2).min(RESTART_MAX);
                }
            }
        }
        if self
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none()
        {
            *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ok(None));
        }
        self.set_note("stopped");
    }

    fn on_event(&self, event: &WatchEvent<'_>) {
        match event {
            WatchEvent::Mode(mode) => {
                self.set_note("running");
                self.log.line(&self.name, &format!("connected: {mode:?}"));
            }
            WatchEvent::Round(round) => {
                self.set_note("running");
                let r = &round.report;
                let moved = r.to_windows + r.to_wsl + r.deleted.len() + r.moved.len();
                if moved > 0 || round.issues_changed {
                    self.log
                        .line(&self.name, &format!("{} round: {r}", round.cause));
                }
            }
            WatchEvent::Warning(warning) => {
                self.log.line(&self.name, &format!("warning: {warning}"));
            }
            WatchEvent::Disconnected { error, retry_in } => {
                let busy = error.kind() == io::ErrorKind::ResourceBusy;
                self.set_note(if busy {
                    "waiting (another process owns the pair)".to_owned()
                } else {
                    format!("reconnecting: {}", printable(&error.to_string()))
                });
                self.log.line(
                    &self.name,
                    &format!("disconnected: {error}; retrying in {retry_in:?}"),
                );
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------
// The IPC handler: requests to the host and the sessions' controls.

pub struct Daemon {
    pub host: Arc<Host>,
}

fn keep_side(k: Keep) -> Side {
    match k {
        Keep::Alpha => Side::Windows,
        Keep::Beta => Side::Wsl,
    }
}

fn mode_of(m: ipc::Mode) -> Mode {
    match m {
        ipc::Mode::TwoWay => Mode::TwoWay,
        ipc::Mode::PushOnly => Mode::PushOnly,
        ipc::Mode::PullOnly => Mode::PullOnly,
        ipc::Mode::Paused => Mode::Paused,
    }
}

/// The reply for a command's outcome.
fn report_reply(name: &str, mode: Mode, result: Result<SyncReport, CommandError>) -> Reply {
    match result {
        Ok(report) => {
            let reply = if report.is_converged() {
                Reply::ok(format!("{name}: {report}"))
            } else {
                Reply::pending(format!("{name}: {report}"))
            };
            reply.with_body(&ReportBody {
                session: name.to_owned(),
                mode,
                report: config::report_value(&report),
            })
        }
        Err(e) => error_reply(name, e),
    }
}

fn error_reply(name: &str, e: CommandError) -> Reply {
    match e {
        CommandError::TimedOut => Reply::new(
            ExitClass::Pending,
            ReplyKind::Timeout,
            format!(
                "{name}: no answer in time; the request was dropped if it had not started, \
                 and finishes if it had"
            ),
        ),
        CommandError::Offline => Reply::error(
            ReplyKind::Failed,
            format!(
                "{name}: the session is not connected to its peer right now (see `jumelle \
                 status`)"
            ),
        ),
        CommandError::Stopped => Reply::error(
            ReplyKind::ShuttingDown,
            format!("{name}: the session is stopping"),
        ),
        CommandError::Failed(e) => Reply::error(ReplyKind::Failed, format!("{name}: {e}")),
        e => Reply::error(ReplyKind::Failed, format!("{name}: {e}")),
    }
}

/// [`error_reply`] for `kept` and `restore`: there is no round to go on without them, so no
/// answer in time is a failure.
fn kept_error(name: &str, e: CommandError) -> Reply {
    let mut reply = error_reply(name, e);
    reply.exit = ExitClass::Failure;
    reply
}

/// JSON bytes of kept versions one reply carries: well below a frame, whatever wraps them.
const KEPT_PAGE: usize = ipc::MAX_FRAME / 2;

/// The versions of `list` (in listing order) that follow `after`, up to `budget` bytes of
/// JSON but at least one, and whether others are left.
fn kept_page(
    list: Vec<Preserved>,
    after: Option<&Preserved>,
    budget: usize,
) -> (Vec<KeptVersion>, bool) {
    let mut page = Vec::new();
    let mut bytes = 0;
    let rest = (list.into_iter()).filter(|p| after.is_none_or(|a| a.listing_order(p).is_lt()));
    for p in rest {
        let version = KeptVersion {
            side: p.side,
            id: p.id.to_string(),
            size: p.size,
        };
        bytes += serde_json::to_string(&version).map_or(budget, |s| s.len() + 1);
        if bytes > budget && !page.is_empty() {
            return (page, true);
        }
        page.push(version);
    }
    (page, false)
}

fn not_kept(id: &str) -> Reply {
    Reply::error(
        ReplyKind::InvalidRequest,
        format!("`{}` is not the id of a kept version", printable(id)),
    )
}

impl Daemon {
    fn command(&self, session: Option<&str>, command: Command, timeout_ms: u64) -> Reply {
        let (name, control) = match self.host.pick(session) {
            Ok(found) => found,
            Err(reply) => return reply,
        };
        let result = control.request(command, Duration::from_millis(timeout_ms));
        report_reply(&name, control.mode(), result)
    }

    fn kept(
        &self,
        session: Option<&str>,
        side: Option<Side>,
        path: Option<String>,
        after: Option<KeptKey>,
    ) -> Reply {
        let (name, control) = match self.host.pick(session) {
            Ok(found) => found,
            Err(reply) => return reply,
        };
        let after = match after {
            None => None,
            Some(key) => match PreservedId::parse(&key.id) {
                Some(id) => Some(Preserved {
                    side: key.side,
                    id,
                    size: 0,
                }),
                None => return not_kept(&key.id),
            },
        };
        match control.preserved(side, path, FINAL_FLUSH_WAIT) {
            Ok(list) => {
                let (versions, more) = kept_page(list, after.as_ref(), KEPT_PAGE);
                Reply::ok(format!("{name}: {} kept version(s)", versions.len())).with_body(
                    &KeptBody {
                        session: name,
                        versions,
                        more,
                    },
                )
            }
            Err(e) => kept_error(&name, e),
        }
    }

    fn restore(&self, session: Option<&str>, side: Side, id: &str, to: Option<String>) -> Reply {
        let (name, control) = match self.host.pick(session) {
            Ok(found) => found,
            Err(reply) => return reply,
        };
        let Some(id) = PreservedId::parse(id) else {
            return not_kept(id);
        };
        let done = control.restore(side, id.clone(), to, FINAL_FLUSH_WAIT);
        let (restored, bytes) = match done {
            Ok(RestoreOutcome::Restored { bytes }) => (true, bytes),
            Ok(RestoreOutcome::AlreadyThere) => (false, 0),
            Err(CommandError::Failed(e)) => {
                return kept_error(&name, CommandError::Failed(crate::restore::advise(e)));
            }
            Err(e) => return kept_error(&name, e),
        };
        let what = if restored {
            "restored"
        } else {
            "already there"
        };
        self.host.log.line(
            &name,
            &format!("{what} on {side}: {}", printable(&id.to_string())),
        );
        Reply::ok(format!("{name}: {what}")).with_body(&RestoredBody {
            session: name,
            mode: control.mode(),
            restored,
            bytes,
        })
    }

    fn set_mode(&self, session: Option<&str>, mode: Mode) -> Reply {
        let (name, control) = match self.host.pick(session) {
            Ok(found) => found,
            Err(reply) => return reply,
        };
        let previous = control.set_mode(mode);
        let sessions = self.host.sessions();
        if let Some(h) = sessions.get(&name.to_ascii_lowercase())
            && let Some(r) = h
                .reporter
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
        {
            r.set_mode(mode);
        }
        drop(sessions);
        self.host
            .log
            .line(&name, &format!("mode {previous} -> {mode}"));
        Reply::ok(format!("{name}: mode {mode} (was {previous})")).with_body(&ModeBody {
            session: name,
            mode,
            previous,
        })
    }

    fn session_add(&self, name: &str, config_path: &str) -> Reply {
        let config = PathBuf::from(config_path);
        if !config.is_absolute() {
            return refused(format!(
                "{} is not an absolute path",
                printable(config_path)
            ));
        }
        // The config must describe a whole pair on its own: the daemon has no flags.
        let r = match config::resolve(&SyncArgs {
            config: Some(config.clone()),
            ..SyncArgs::default()
        }) {
            Ok(r) => r,
            Err(e) => return refused(e),
        };
        let _changes = self.host.changes();
        if let Err(e) = self.host.check_placement(
            name,
            &config,
            Some(&r.pair.windows_root),
            r.store_dir.as_deref(),
        ) {
            return refused(e);
        }
        if self.host.pick(Some(name)).is_ok() {
            return refused(registry::RegistryError::Exists(name.to_owned()));
        }
        let entry = match self.host.registry_add(name, &config) {
            Ok(entry) => entry,
            Err(reply) => return reply,
        };
        if !self.host.host(&entry.name, entry.config.clone(), None) {
            return Reply::error(
                ReplyKind::ShuttingDown,
                format!("session {} added; the daemon is stopping", entry.name),
            );
        }
        Reply::ok(format!("session {} added and started", entry.name))
            .with_body(&serde_json::json!({ "session": entry }))
    }

    fn session_remove(&self, name: &str) -> Reply {
        let _changes = self.host.changes();
        let entry = match self.host.registry_remove(name) {
            Ok(entry) => entry,
            Err(reply) => return reply,
        };
        let result = self.host.unhost(&entry.name).map(|(_, r)| r);
        let stopped = result.as_ref().map(|r| stopped(&entry.name, r));
        let exit = stopped.as_ref().map_or(0, |s| s.exit);
        let message = format!(
            "session {} removed{}",
            entry.name,
            stopped
                .as_ref()
                .map(|s| format!(": {}", s.message))
                .unwrap_or_default()
        );
        // The removal succeeded: the reply is at worst pending; the flush's own code (2 a
        // failed flush) is in the body, and `jumelle session remove` exits with it.
        Reply::new(exit_class(exit.min(1)), kind_of(exit.min(1)), message).with_body(&StopBody {
            sessions: stopped.into_iter().collect(),
        })
    }

    fn take_over(&self, name: &str) -> Reply {
        // One change: a `session remove` waits for it, and finds the session hosted again.
        let _changes = self.host.changes();
        let mode = match self.host.pick(Some(name)) {
            Ok((_, control)) => control.mode(),
            Err(reply) => return reply,
        };
        let Some((hosted, result)) = self.host.unhost(name) else {
            return Reply::error(ReplyKind::UnknownSession, "no such session");
        };
        // Hosted again, as registered: it waits while the foreground run owns the pair.
        // A session the registry no longer lists stays released.
        let registered = match self.host.registered(&hosted.name) {
            Ok(config) => config,
            Err(e) => {
                self.host.log.line(
                    &hosted.name,
                    &format!("registry: {e}; hosted again as it was"),
                );
                Some(hosted.config.clone())
            }
        };
        if let Some(config) = registered {
            self.host
                .host_in(&hosted.name, config, Some(self.host.hold_off), Some(mode));
        }
        let s = stopped(&hosted.name, &result);
        let message = format!("session {} released: {}", hosted.name, s.message);
        Reply::new(exit_class(s.exit.min(1)), kind_of(s.exit.min(1)), message)
            .with_body(&StopBody { sessions: vec![s] })
    }

    fn stop(&self) -> Reply {
        let body = self.host.stop_all();
        let worst = body.sessions.iter().map(|s| s.exit).max().unwrap_or(0);
        let message = match worst {
            0 => "the daemon stopped; every session converged".to_owned(),
            1 => "the daemon stopped; paths may remain unpublished".to_owned(),
            _ => "the daemon stopped; a final flush failed".to_owned(),
        };
        self.host.log.line("daemon", &message);
        // Never a failure reply: the server only stops after a successful `stop`. Each
        // session's code is in the body; `jumelle daemon stop` exits with the worst.
        Reply::new(exit_class(worst.min(1)), kind_of(worst.min(1)), message).with_body(&body)
    }
}

fn exit_class(code: u8) -> ExitClass {
    match code {
        0 => ExitClass::Converged,
        1 => ExitClass::Pending,
        _ => ExitClass::Failure,
    }
}

fn kind_of(code: u8) -> ReplyKind {
    match code {
        0 => ReplyKind::Ok,
        1 => ReplyKind::Pending,
        _ => ReplyKind::Failed,
    }
}

impl Handler for Daemon {
    fn handle(&self, request: Request, client: ClientInfo) -> Reply {
        if self.host.stopping.load(Ordering::SeqCst) && request != Request::Stop {
            return Reply::error(ReplyKind::ShuttingDown, "the daemon is stopping");
        }
        let _ = client;
        match request {
            Request::Ping => Reply::ok("pong"),
            Request::Status { session } => match self.host.statuses(session.as_deref()) {
                Ok(body) => {
                    Reply::ok(format!("{} session(s)", body.sessions.len())).with_body(&body)
                }
                Err(reply) => reply,
            },
            Request::Flush {
                session,
                timeout_ms,
            } => self.command(session.as_deref(), Command::Flush, timeout_ms),
            Request::Checkpoint {
                session,
                timeout_ms,
            } => self.command(session.as_deref(), Command::Checkpoint, timeout_ms),
            Request::PullNow {
                session,
                timeout_ms,
            } => self.command(session.as_deref(), Command::PullNow, timeout_ms),
            Request::SetMode { session, mode } => self.set_mode(session.as_deref(), mode_of(mode)),
            Request::SessionAdd { name, config_path } => self.session_add(&name, &config_path),
            Request::SessionRemove { name } => self.session_remove(&name),
            Request::SessionList => {
                let sessions = self.host.list();
                Reply::ok(format!("{} session(s)", sessions.len()))
                    .with_body(&ListBody { sessions })
            }
            Request::TakeOver { session } => self.take_over(&session),
            Request::Resolve {
                session,
                path,
                keep,
            } => self.command(
                session.as_deref(),
                Command::Resolve {
                    path,
                    keep: keep_side(keep),
                },
                FINAL_FLUSH_WAIT.as_millis() as u64,
            ),
            Request::Approve { session, lot } => self.command(
                session.as_deref(),
                Command::Approve { lot },
                FINAL_FLUSH_WAIT.as_millis() as u64,
            ),
            Request::Kept {
                session,
                side,
                path,
                after,
            } => self.kept(session.as_deref(), side, path, after),
            Request::Restore {
                session,
                side,
                id,
                to,
            } => self.restore(session.as_deref(), side, &id, to),
            Request::Stop => self.stop(),
        }
    }

    fn event(&self, event: ServerEvent) {
        self.host.log.line("ipc", &format!("{event:?}"));
    }
}

/// `jumelle daemon serve`: binds the pipe (refused if a daemon runs), hosts the
/// registered sessions and serves requests until `jumelle daemon stop`.
fn serve() -> io::Result<u8> {
    let dir = daemon_dir()?;
    fs::create_dir_all(&dir)?;
    let log = Arc::new(Log::open(Some(dir.join("daemon.log"))));
    let endpoint = endpoint().map_err(ipc_error)?;
    let server = match ipc::Server::bind(&endpoint, ipc::ServerOptions::default()) {
        Ok(s) => s,
        Err(e @ ipc::Error::Squatted { .. }) => {
            log.line("daemon", &format!("cannot listen: {e}"));
            return Err(ipc_error(e));
        }
        Err(ipc::Error::AddrInUse { .. }) => {
            log.line("daemon", "another daemon already runs for this user");
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                "another daemon already runs for this user",
            ));
        }
        Err(e) => {
            log.line("daemon", &format!("cannot listen: {e}"));
            return Err(ipc_error(e));
        }
    };
    log.line(
        "daemon",
        &format!(
            "started: jumelle {}, pid {}, {}",
            jumelle::VERSION,
            std::process::id(),
            endpoint
        ),
    );
    let host = Arc::new(Host::new(
        registry::default_path()?,
        wsl_connector(),
        log.clone(),
    ));
    if let Err(e) = host.load() {
        log.line("daemon", &format!("registry: {e}"));
    }
    let served = server.serve(Daemon { host: host.clone() });
    // A pipe failure ends serving too: still flush what runs.
    if !host.stopping.load(Ordering::SeqCst) {
        host.stop_all();
    }
    log.line("daemon", "exited");
    served.map_err(ipc_error)?;
    Ok(0)
}

#[cfg(all(test, windows))]
#[path = "daemon_tests.rs"]
mod tests;
