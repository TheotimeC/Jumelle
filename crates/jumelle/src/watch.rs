//! Keeps a folder pair in sync as it changes.
//!
//! Both sides watch their own folder (inotify in the peer, `ReadDirectoryChangesExW` in
//! the controller) and only produce *hints*: the directories to look at first. A round
//! triggered by hints scans just those directories on both sides ("targeted"); anything
//! the hints cannot vouch for is recovered by a full scan:
//!
//! * at start, after a reconnection, and when the exclusions change;
//! * when a watcher reports that it lost events (queue overflow, buffer overflow);
//! * periodically ([`WatchOptions::rescan`]), whatever the hints said;
//! * when a source can no longer be trusted (watch limit reached, folder replaced): the
//!   session then falls back to timed full scans, like `watch` did before events.
//!
//! A few finished changes start a round at once ([`WatchOptions::instant`], ADR 0025).
//! Others are batched: a round starts once [`WatchOptions::debounce`] has passed without
//! a new hint, or [`WatchOptions::max_delay`] after the first one, so a build writing
//! thousands of files makes one round, not thousands. A folder that changes without end
//! goes back to that pace. A hostile peer can at worst make the controller scan
//! directories it could legitimately change, one round at a time (and fully at most once
//! per five seconds).

use crate::{
    Direction, Mode, Preserved, PreservedId, RestoreOutcome, Session, Side, SkipReason, Skipped,
    SyncReport,
    events::EventSource,
    protocol::WatchStatus,
    scan::matcher,
    scope::{Dirty, Pending, Scope},
    session::IdleEvent,
    tempo::{Heat, Mark, Tempo, Timing},
    transport::Breaker,
};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

/// Delay before the first retry of a path that failed for a transient reason.
const RETRY_BASE: Duration = Duration::from_millis(100);
const RETRY_MAX: Duration = Duration::from_secs(60);
/// Windows does not tell when a writer closes a file: a folder with a changed file is left
/// alone this long first ([`WatchOptions::instant`]). A save is several notifications
/// within about a millisecond.
const LOCAL_QUIET: Duration = Duration::from_millis(8);

/// How [`watch`] detects and batches changes. Start from the default and set what you
/// need.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WatchOptions {
    /// Use native change notifications (default). When off, or when they are not
    /// available, every [`poll_interval`](Self::poll_interval) is one full round.
    pub events: bool,
    /// Start a round at once for a few changes that look finished (default). When off,
    /// every round waits for [`debounce`](Self::debounce).
    pub instant: bool,
    /// A round starts this long after the last change notification (default 100 ms) when
    /// many files change, when one is still being written, and for folders that keep
    /// changing.
    pub debounce: Duration,
    /// ...but never later than this after the first one while changes keep coming
    /// (default 1 s).
    pub max_delay: Duration,
    /// A full scan at least this often, even if no event was seen: the safety net
    /// against events a watcher missed. `None` never (default 5 minutes).
    pub rescan: Option<Duration>,
    /// Time between full rounds when events are off or unavailable (default 2 s). Also
    /// the first delay before reconnecting after a failure.
    pub poll_interval: Duration,
    /// Minimum time between two full scans caused by lost events (default 5 s), so that
    /// a source that keeps overflowing, or a peer that says so, cannot keep the
    /// controller scanning.
    pub min_full_gap: Duration,
    /// How long, in total, the round in progress when a stop arrives may keep waiting
    /// for the peer before the connection is cut (default 30 s). Waiting is the time spent
    /// waiting for the peer's answers and in writes it had not read yet, all waits added
    /// up however short (keepalives do not end a wait: a peer still scanning or hashing
    /// before its manifest is waited for too).
    /// The peer process is then stopped and the round fails, to be recovered by the next
    /// one.
    pub stop_grace: Duration,
    /// The same bound for the final flush of [`Control::shutdown`] (default 5 minutes,
    /// and never more than the session's patience, 15 × its idle timeout): long enough
    /// for a peer to rescan a large folder, short enough that a stalled peer cannot keep
    /// `daemon stop` waiting forever.
    pub final_flush_wait: Duration,
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            events: true,
            instant: true,
            debounce: Duration::from_millis(100),
            max_delay: Duration::from_secs(1),
            rescan: Some(Duration::from_secs(300)),
            poll_interval: Duration::from_secs(2),
            min_full_gap: Duration::from_secs(5),
            stop_grace: Duration::from_secs(30),
            final_flush_wait: Duration::from_secs(300),
        }
    }
}

/// How changes are being detected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchMode {
    /// Native change notifications on both sides, plus periodic full scans.
    Events,
    /// Timed full scans.
    Polling {
        /// Why events are not used (empty when they were turned off on purpose).
        reason: String,
    },
}

/// Why a round ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RoundCause {
    /// First round of a connection.
    Startup,
    /// Change notifications named these directories.
    Changes,
    /// A path that failed for a transient reason (locked, changing...) is tried again.
    Retry,
    /// Periodic full scan.
    Rescan,
    /// A watcher lost events, so only a full scan is sound.
    Lost,
    /// The exclusion patterns changed.
    Settings,
    /// Timed round (events off or unavailable).
    Poll,
    /// The mode changed to one that applies more ([`Control::set_mode`]): queued
    /// changes are looked for everywhere.
    Mode,
    /// [`Command::Flush`].
    Flush,
    /// [`Command::Checkpoint`].
    Checkpoint,
    /// [`Command::PullNow`].
    PullNow,
    /// [`Command::Resolve`].
    Resolve,
    /// [`Command::Approve`].
    Approve,
    /// The last round before stopping ([`Control::shutdown`]).
    FinalFlush,
}

impl RoundCause {
    /// A stable machine-readable name (`startup`, `changes`, `retry`, `rescan`,
    /// `lost-events`, `settings`, `poll`, `mode`, `flush`, `checkpoint`, `pull-now`,
    /// `resolve`, `approve`, `final-flush`), as written in `status.json` and
    /// `events.jsonl`.
    pub fn name(self) -> &'static str {
        match self {
            Self::Startup => "startup",
            Self::Changes => "changes",
            Self::Retry => "retry",
            Self::Rescan => "rescan",
            Self::Lost => "lost-events",
            Self::Settings => "settings",
            Self::Poll => "poll",
            Self::Mode => "mode",
            Self::Flush => "flush",
            Self::Checkpoint => "checkpoint",
            Self::PullNow => "pull-now",
            Self::Resolve => "resolve",
            Self::Approve => "approve",
            Self::FinalFlush => "final-flush",
        }
    }
}

impl std::fmt::Display for RoundCause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Startup => "startup",
            Self::Changes => "changes",
            Self::Retry => "retry",
            Self::Rescan => "periodic rescan",
            Self::Lost => "lost events",
            Self::Settings => "exclusions changed",
            Self::Poll => "poll",
            Self::Mode => "mode changed",
            Self::Flush => "flush",
            Self::Checkpoint => "checkpoint",
            Self::PullNow => "pull-now",
            Self::Resolve => "resolve",
            Self::Approve => "approve",
            Self::FinalFlush => "final flush",
        })
    }
}

/// One round of a watching session.
#[derive(Debug)]
pub struct Round {
    /// What this round did. For a targeted round (`report.targeted`) the lists and counts
    /// concern the scanned directories only.
    pub report: SyncReport,
    /// Why it ran.
    pub cause: RoundCause,
    /// Time from the first change notification it answers to the end of the round.
    pub latency: Option<Duration>,
    /// Paths that differ on both sides right now, across all rounds so far.
    pub conflicts: Vec<String>,
    /// Paths that could not be synced right now, across all rounds so far.
    pub skipped: Vec<Skipped>,
    /// Changes the direction or the mode keeps queued right now, across all rounds so
    /// far, sorted by side then path.
    pub queued: Vec<crate::Queued>,
    /// True if `conflicts` or `skipped` differ from after the previous round: the moment
    /// to tell the user.
    pub issues_changed: bool,
}

/// What [`watch`] reports to its caller.
#[derive(Debug)]
#[non_exhaustive]
pub enum WatchEvent<'a> {
    /// Connected; this is how changes are detected. Sent again if it degrades.
    Mode(&'a WatchMode),
    /// A round finished.
    Round(&'a Round),
    /// Something the user should know that is not an error, given once (a WSL peer that
    /// ignores `[limits]`, ADR 0023). Already safe to print.
    Warning(&'a str),
    /// The connection failed (WSL restarted, laptop resumed...); reconnecting.
    Disconnected {
        /// What went wrong.
        error: &'a io::Error,
        /// Time before the next attempt.
        retry_in: Duration,
    },
}

/// Ends a [`watch`] from another thread (or a signal handler).
#[derive(Clone, Default)]
pub struct StopToken(Arc<StopInner>);

#[derive(Default)]
struct StopInner {
    stopped: AtomicBool,
    /// A last full round is wanted before stopping ([`Control::shutdown`]).
    flush_on_stop: AtomicBool,
    waiters: Mutex<Vec<Sender<Msg>>>,
    /// The mode of a [`Control`]led session; `None`: the session's own direction.
    mode: Mutex<Option<Mode>>,
    /// The connection being served, which a stop may have to cut.
    armed: Mutex<Option<Armed>>,
    /// The final flush has started: the stop watcher applies its own bound.
    final_flush: AtomicBool,
    /// Numbers [`Armed`] connections.
    connections: AtomicU64,
}

/// A connection a stop cuts if its peer keeps it waiting for `grace` in total (the
/// round in progress), or `flush` (the final flush).
#[derive(Clone)]
struct Armed {
    id: u64,
    breaker: Breaker,
    grace: Duration,
    flush: Duration,
    /// A watcher thread already looks after it.
    watched: bool,
}

/// Disarms the connection it was made for when dropped.
struct Disarm {
    stop: StopToken,
    id: u64,
}

impl Drop for Disarm {
    fn drop(&mut self) {
        let mut armed = self.stop.armed();
        if armed.as_ref().is_some_and(|a| a.id == self.id) {
            *armed = None;
        }
    }
}

impl StopToken {
    /// A token that has not been triggered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes [`watch`] return as soon as it can. A round in progress finishes, unless
    /// the peer keeps it waiting for [`WatchOptions::stop_grace`] in total: the
    /// connection is then cut. A final flush has [`WatchOptions::final_flush_wait`].
    pub fn stop(&self) {
        self.0.stopped.store(true, Ordering::SeqCst);
        for waiter in self
            .0
            .waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            let _ = waiter.send(Msg::Stop);
        }
        self.watch_stall();
    }

    fn armed(&self) -> std::sync::MutexGuard<'_, Option<Armed>> {
        self.0.armed.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets a stop cut the connection `breaker` belongs to, until the guard is dropped.
    fn arm(&self, breaker: Option<Breaker>, grace: Duration, flush: Duration) -> Option<Disarm> {
        let breaker = breaker?;
        let id = self.0.connections.fetch_add(1, Ordering::Relaxed);
        *self.armed() = Some(Armed {
            id,
            breaker,
            grace,
            flush,
            watched: false,
        });
        if self.is_stopped() {
            self.watch_stall();
        }
        Some(Disarm {
            stop: self.clone(),
            id,
        })
    }

    /// The final flush starts: from now on the stop watcher counts its waits against
    /// [`WatchOptions::final_flush_wait`].
    fn final_flush_starts(&self) {
        self.0.final_flush.store(true, Ordering::SeqCst);
    }

    /// After a stop: cuts the armed connection once the session has spent the grace
    /// period waiting for the peer (the final flush starts a new count, with its own
    /// bound).
    fn watch_stall(&self) {
        let armed = {
            let mut slot = self.armed();
            match slot.as_mut() {
                Some(armed) if !armed.watched => {
                    armed.watched = true;
                    armed.clone()
                }
                _ => return,
            }
        };
        let token = self.clone();
        let watcher = move || {
            let tick = Duration::from_millis(100);
            // Every wait counts, however short: a peer answering or reading each request
            // just in time adds them up.
            let (mut base, mut flushing) = (armed.breaker.waited(), false);
            loop {
                std::thread::sleep(tick);
                if token.armed().as_ref().is_none_or(|a| a.id != armed.id) {
                    return; // The connection ended on its own.
                }
                if !flushing && token.0.final_flush.load(Ordering::SeqCst) {
                    (base, flushing) = (armed.breaker.waited(), true);
                }
                let waited = armed.breaker.waited().saturating_sub(base);
                let limit = if flushing { armed.flush } else { armed.grace };
                if waited >= limit {
                    armed.breaker.cut();
                    return;
                }
            }
        };
        // Without a thread the stop still works for any round that ends by itself.
        let _ = std::thread::Builder::new()
            .name("jumelle-stop".into())
            .spawn(watcher);
    }

    /// True once [`stop`](Self::stop) was called.
    pub fn is_stopped(&self) -> bool {
        self.0.stopped.load(Ordering::SeqCst)
    }

    fn register(&self, tx: Sender<Msg>) {
        let mut waiters = self.0.waiters.lock().unwrap_or_else(|e| e.into_inner());
        waiters.clear();
        waiters.push(tx.clone());
        if self.is_stopped() {
            let _ = tx.send(Msg::Stop);
        }
    }

    /// Hands `msg` to the running loop; gives it back if no loop listens.
    fn send(&self, msg: Msg) -> Result<(), Msg> {
        let waiters = self.0.waiters.lock().unwrap_or_else(|e| e.into_inner());
        let mut msg = msg;
        for waiter in waiters.iter() {
            match waiter.send(msg) {
                Ok(()) => return Ok(()),
                Err(mpsc::SendError(back)) => msg = back,
            }
        }
        Err(msg)
    }

    fn mode(&self) -> Option<Mode> {
        *self.0.mode.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn flush_on_stop(&self) -> bool {
        self.0.flush_on_stop.load(Ordering::SeqCst)
    }

    /// Waits `duration` (between connections): commands are answered as offline.
    fn sleep(&self, duration: Duration) {
        let (tx, rx) = mpsc::channel();
        self.register(tx);
        let until = Instant::now() + duration;
        loop {
            match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
                Ok(Msg::Command(_, reply, _)) => {
                    let _ = reply.send(Err(CommandError::Offline));
                }
                Ok(Msg::Stop) | Err(_) => return,
                Ok(_) => {}
            }
        }
    }
}

/// An explicit request to a [`Control`]led session (SPEC §4.1, §12.1). Each one runs on
/// the session's own thread, between rounds, and its answer is that round's report.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Command {
    /// A full round now, in the current mode.
    Flush,
    /// A full round now in both directions, whatever the mode.
    Checkpoint,
    /// A full round now that only writes WSL (Windows → WSL), whatever the mode.
    PullNow,
    /// [`Session::resolve`] in the current mode.
    Resolve {
        /// The frozen path.
        path: String,
        /// The side whose version is kept.
        keep: Side,
    },
    /// [`Session::approve`] in the current mode (refused while paused).
    Approve {
        /// The held lot.
        lot: u64,
    },
}

/// Why a [`Command`] has no report.
#[derive(Debug)]
#[non_exhaustive]
pub enum CommandError {
    /// The session is not connected right now (connecting, or waiting to reconnect after
    /// a failure); nothing was done.
    Offline,
    /// The session stopped.
    Stopped,
    /// No answer within the time given. A command that had not started by then is never
    /// run; one that had started finishes.
    TimedOut,
    /// It ran and failed (a refused resolve, a lost connection...).
    Failed(io::Error),
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Offline => f.write_str("the session is not connected to its peer right now"),
            Self::Stopped => f.write_str("the session stopped"),
            Self::TimedOut => f.write_str(
                "no answer in time; the request is dropped if it had not started, and \
                 finishes if it had",
            ),
            Self::Failed(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CommandError {}

impl From<CommandError> for io::Error {
    fn from(e: CommandError) -> Self {
        match e {
            CommandError::Offline => io::Error::new(io::ErrorKind::NotConnected, e.to_string()),
            CommandError::Stopped => io::Error::new(io::ErrorKind::Interrupted, e.to_string()),
            CommandError::TimedOut => io::Error::new(io::ErrorKind::TimedOut, e.to_string()),
            CommandError::Failed(e) => e,
        }
    }
}

type Reply = Sender<Result<SyncReport, CommandError>>;

/// Something to do with the session between two rounds. It answers its caller itself; an
/// error is one that broke the session.
type Task = Box<dyn FnOnce(&mut Session) -> io::Result<()> + Send>;

/// Drives a session run by [`run`]: its mode, explicit commands, and stopping with or
/// without a final round. Cheap to clone and usable from any thread; the same handle
/// serves `jumelle run` (Ctrl+C) and the daemon (IPC requests).
#[derive(Clone)]
pub struct Control {
    stop: StopToken,
}

impl std::fmt::Debug for Control {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Control")
            .field("mode", &self.mode())
            .field("stopped", &self.stop.is_stopped())
            .finish()
    }
}

impl Control {
    /// A handle for a session that starts in `mode`.
    pub fn new(mode: Mode) -> Self {
        let stop = StopToken::new();
        *stop.0.mode.lock().unwrap_or_else(|e| e.into_inner()) = Some(mode);
        Self { stop }
    }

    /// The current mode.
    pub fn mode(&self) -> Mode {
        self.stop.mode().unwrap_or_default()
    }

    /// Switches the mode for the next rounds and returns the previous one. A mode that
    /// applies something the previous one did not makes the next round a full one, so
    /// queued changes are applied without waiting for new events. Works while
    /// disconnected too (the next connection starts with a full round anyway).
    pub fn set_mode(&self, mode: Mode) -> Mode {
        let previous = self
            .stop
            .0
            .mode
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(mode)
            .unwrap_or_default();
        let _ = self.stop.send(Msg::Mode(previous));
        previous
    }

    /// Runs `command` on the session's thread and waits for its report, at most
    /// `timeout`.
    pub fn request(&self, command: Command, timeout: Duration) -> Result<SyncReport, CommandError> {
        let (tx, rx) = mpsc::channel();
        self.ask(|deadline| Msg::Command(command, tx, deadline), &rx, timeout)
    }

    /// Sends a message that is answered on `rx`, and waits for the answer.
    fn ask<T>(
        &self,
        message: impl FnOnce(Option<Instant>) -> Msg,
        rx: &mpsc::Receiver<Result<T, CommandError>>,
        timeout: Duration,
    ) -> Result<T, CommandError> {
        if self.stop.is_stopped() {
            return Err(CommandError::Stopped);
        }
        // Past it the caller has given up: a command still queued then is not run.
        let deadline = Instant::now().checked_add(timeout);
        if self.stop.send(message(deadline)).is_err() {
            return Err(CommandError::Offline);
        }
        match rx.recv_timeout(timeout) {
            Ok(answer) => answer,
            Err(RecvTimeoutError::Timeout) => Err(CommandError::TimedOut),
            // The loop dropped it: it stopped, or the connection ended first.
            Err(RecvTimeoutError::Disconnected) if self.stop.is_stopped() => {
                Err(CommandError::Stopped)
            }
            Err(RecvTimeoutError::Disconnected) => Err(CommandError::Offline),
        }
    }

    /// [`Session::preserved`] on the session's thread, between two rounds.
    pub fn preserved(
        &self,
        side: Option<Side>,
        prefix: Option<String>,
        timeout: Duration,
    ) -> Result<Vec<Preserved>, CommandError> {
        self.between_rounds(timeout, move |s| s.preserved(side, prefix.as_deref()))
    }

    /// [`Session::restore`] on the session's thread, between two rounds. The change it
    /// makes is then synced like any other.
    pub fn restore(
        &self,
        side: Side,
        id: PreservedId,
        to: Option<String>,
        timeout: Duration,
    ) -> Result<RestoreOutcome, CommandError> {
        self.between_rounds(timeout, move |s| s.restore(side, &id, to.as_deref()))
    }

    /// Runs `body` on the session's thread, between two rounds, with the same waits and
    /// refusals as [`request`](Self::request).
    fn between_rounds<T: Send + 'static>(
        &self,
        timeout: Duration,
        body: impl FnOnce(&mut Session) -> io::Result<T> + Send + 'static,
    ) -> Result<T, CommandError> {
        let (tx, rx) = mpsc::channel();
        let task: Task = Box::new(move |session| {
            let result = body(session);
            // Only an error that broke the session ends the connection.
            let broken = match &result {
                Err(e) if session.is_broken() => Err(io::Error::new(e.kind(), e.to_string())),
                _ => Ok(()),
            };
            let _ = tx.send(result.map_err(CommandError::Failed));
            broken
        });
        self.ask(|deadline| Msg::Task(task, deadline), &rx, timeout)
    }

    /// Stops without a last round; [`run`] returns `Ok(None)`.
    pub fn stop(&self) {
        self.stop.stop();
    }

    /// Stops after a last full round in the current mode (SPEC §5.4); [`run`] returns its
    /// report, or the error that kept it from running.
    pub fn shutdown(&self) {
        self.stop.0.flush_on_stop.store(true, Ordering::SeqCst);
        self.stop.stop();
    }

    /// True once [`stop`](Self::stop) or [`shutdown`](Self::shutdown) was called.
    pub fn is_stopped(&self) -> bool {
        self.stop.is_stopped()
    }

    /// The token [`run`] stops on.
    pub fn stop_token(&self) -> &StopToken {
        &self.stop
    }
}

enum Msg {
    /// The local watcher has something.
    Local,
    /// The peer sent hints.
    Peer,
    /// The connection died.
    Failed(io::Error),
    /// A [`Control`] command, and when its caller stops waiting.
    Command(Command, Reply, Option<Instant>),
    /// The same for a [`Task`]. Dropped unanswered, it tells its caller the session is
    /// offline.
    Task(Task, Option<Instant>),
    /// The mode changed; this was the previous one.
    Mode(Mode),
    Stop,
}

enum Action {
    Full(RoundCause),
    Targeted(RoundCause),
    Degrade(String),
    Command(Command, Reply, Option<Instant>),
    Task(Task, Option<Instant>),
    Stop,
    Fail(io::Error),
    Wait(Option<Instant>),
}

#[derive(Default)]
struct Retry {
    scope: Scope,
    attempts: u32,
    due: Option<Instant>,
}

#[derive(Default)]
struct Standing {
    conflicts: Vec<String>,
    skipped: Vec<Skipped>,
    queued: Vec<crate::Queued>,
}

/// Keeps syncing, as the folders change, until [`StopToken::stop`] is called.
///
/// `connect` opens a session (it is called again after a failure, with growing delays);
/// `on_event` reports what happens. Returns `Ok` once stopped. Errors of `connect` and of
/// rounds never end the watch: they are reported as [`WatchEvent::Disconnected`].
///
/// ```no_run
/// use jumelle::{FolderPair, StopToken, SyncOptions, Transport, WatchEvent, WatchOptions, watch};
///
/// let pair = FolderPair {
///     windows_root: r"C:\work\notes".into(),
///     distribution: "Ubuntu".into(),
///     linux_root: "~/notes".into(),
///     peer: "~/.local/bin/jumelle-peer".into(),
/// };
/// let stop = StopToken::new();
/// watch(
///     || pair.connect(Transport::WslStdio, SyncOptions::default()),
///     &WatchOptions::default(),
///     &stop,
///     |event| {
///         if let WatchEvent::Round(round) = event {
///             println!("{}", round.report);
///         }
///     },
/// )?;
/// # Ok::<(), std::io::Error>(())
/// ```
pub fn watch(
    connect: impl FnMut() -> io::Result<Session>,
    options: &WatchOptions,
    stop: &StopToken,
    on_event: impl FnMut(WatchEvent<'_>),
) -> io::Result<()> {
    follow(connect, options, stop, on_event).map(|_| ())
}

/// Runs a continuous session like [`watch`], driven by `control`: rounds use its mode
/// ([`Control::set_mode`]), [`Command`]s run between rounds, and it ends on
/// [`Control::stop`] (`Ok(None)`) or [`Control::shutdown`]: then a last full round in the
/// current mode runs first and its report is returned, or the error that kept it from
/// running (not connected at that moment, a failed round). This is the engine of
/// `jumelle run`, `jumelle watch` and of each session the daemon hosts.
pub fn run(
    connect: impl FnMut() -> io::Result<Session>,
    options: &WatchOptions,
    control: &Control,
    on_event: impl FnMut(WatchEvent<'_>),
) -> io::Result<Option<SyncReport>> {
    follow(connect, options, &control.stop, on_event)
}

/// The error of a final flush that did not complete: `NotConnected` when the peer was not
/// reachable (never connected, or the connection was lost: paths may remain unpublished,
/// exit code 1); otherwise, from a session that was running (`established`), the error's
/// own kind (a failed round: exit code 2).
fn not_flushed(e: &io::Error, established: bool) -> io::Error {
    let kind = if established && !crate::status::is_lost_connection(e) {
        e.kind()
    } else {
        io::ErrorKind::NotConnected
    };
    io::Error::new(kind, format!("the final flush could not run: {e}"))
}

fn follow(
    mut connect: impl FnMut() -> io::Result<Session>,
    options: &WatchOptions,
    stop: &StopToken,
    mut on_event: impl FnMut(WatchEvent<'_>),
) -> io::Result<Option<SyncReport>> {
    let base = options.poll_interval.max(Duration::from_millis(100));
    let mut backoff = base;
    let mut standing = Standing::default();
    while !stop.is_stopped() {
        let mut established = false;
        let outcome = connect().and_then(|mut session| {
            serve(
                &mut session,
                options,
                stop,
                &mut on_event,
                &mut standing,
                &mut established,
            )
        });
        let error = match outcome {
            Ok(last) => return Ok(last),
            Err(e) => e,
        };
        if stop.is_stopped() {
            return if stop.flush_on_stop() {
                Err(not_flushed(&error, established))
            } else {
                Ok(None)
            };
        }
        if established {
            backoff = base;
        }
        on_event(WatchEvent::Disconnected {
            error: &error,
            retry_in: backoff,
        });
        stop.sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
    if stop.flush_on_stop() {
        let e = io::Error::new(io::ErrorKind::NotConnected, "not connected to the peer");
        return Err(not_flushed(&e, false));
    }
    Ok(None)
}

/// Everything one connection needs between rounds.
struct Run<'a> {
    options: &'a WatchOptions,
    stop: &'a StopToken,
    dirty: Arc<Dirty>,
    notified: Arc<AtomicBool>,
    tx: Sender<Msg>,
    queued_peer: Arc<Mutex<Pending>>,
    patterns: Vec<String>,
    local: Option<EventSource>,
    events_on: bool,
    peer: Pending,
    peer_tempo: Tempo,
    heat: Heat,
    force: Option<RoundCause>,
    /// When the last full round started (the rescan clock).
    last_full: Option<Instant>,
    /// When the last full round ended: timed and lost-event rounds wait from here, so a
    /// round longer than their interval still leaves a gap after it.
    last_full_end: Option<Instant>,
    retry: Retry,
    /// Set when events had to be given up; reported to the caller.
    degraded: Option<String>,
}

fn keepalive(session: &Session) -> Option<Duration> {
    session
        .options()
        .idle_timeout
        .map(|t| (t / 4).clamp(Duration::from_millis(500), Duration::from_secs(30)))
}

impl Run<'_> {
    /// Starts both watchers. On failure says why events cannot be used.
    fn start_events(&mut self, session: &mut Session) -> Result<(), String> {
        self.local = None;
        self.dirty.take();
        let ignore = matcher(&self.patterns).map_err(|e| e.to_string())?;
        let source = EventSource::start(
            session.root_path(),
            session.tree_root(),
            ignore,
            self.dirty.clone(),
        )
        .map_err(|e| format!("cannot watch the Windows folder: {e}"))?;
        let (tx, notified) = (self.tx.clone(), self.notified.clone());
        self.dirty.set_waker(move || {
            if !notified.swap(true, Ordering::AcqRel) {
                let _ = tx.send(Msg::Local);
            }
        });
        match session.start_watch(self.patterns.clone(), keepalive(session)) {
            Ok(WatchStatus::Active) => {
                self.local = Some(source);
                Ok(())
            }
            Ok(WatchStatus::Unavailable(why)) => Err(format!("the Linux side cannot watch: {why}")),
            Err(e) => Err(format!("the Linux side cannot watch: {e}")),
        }
    }

    fn first_last(&self) -> Option<(Instant, Instant)> {
        match (self.dirty.times(), self.peer_tempo.times()) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (a, b) => a.or(b),
        }
    }

    fn timing(&self, quick: Duration) -> Timing {
        Timing {
            quick: quick.min(self.options.debounce),
            settle: self.options.debounce,
            max_delay: self.options.max_delay,
        }
    }

    /// When to act on the hints waiting, the first and the latest of which came at `first`
    /// and `last`.
    fn hints_ready(&self, now: Instant, first: Instant, last: Instant) -> Instant {
        let slow = (last + self.options.debounce).min(first + self.options.max_delay);
        if !self.options.instant {
            return slow;
        }
        let quiet = |dir: &str, changed: Instant| self.heat.quiet(dir, changed);
        let local = self.dirty.ready(&self.timing(LOCAL_QUIET), now, quiet);
        // The peer has already waited for its files to be finished.
        let peer = (self.peer_tempo).ready(&self.timing(Duration::ZERO), now, quiet);
        local.into_iter().chain(peer).min().unwrap_or(slow)
    }

    fn decide(&self, now: Instant) -> Action {
        let o = self.options;
        if let Some(cause) = self.force {
            return Action::Full(cause);
        }
        if !self.events_on {
            let due = self.last_full_end.map_or(now, |t| t + o.poll_interval);
            return if now >= due {
                Action::Full(RoundCause::Poll)
            } else {
                Action::Wait(Some(due))
            };
        }
        let local = self.dirty.peek();
        if local.unreliable || self.peer.unreliable {
            return Action::Degrade("a change source lost track of the folder".into());
        }
        let mut next: Option<Instant> = None;
        let mut soon = |t: Instant| next = Some(next.map_or(t, |n| n.min(t)));
        if let Some((first, last)) = self.first_last() {
            if local.everything || self.peer.everything {
                let ready = (last + o.debounce).min(first + o.max_delay);
                let ready = ready.max(self.last_full_end.map_or(ready, |t| t + o.min_full_gap));
                if now >= ready {
                    return Action::Full(RoundCause::Lost);
                }
                soon(ready);
            } else {
                let ready = self.hints_ready(now, first, last);
                if now >= ready {
                    return Action::Targeted(RoundCause::Changes);
                }
                soon(ready);
            }
        }
        if let Some(due) = self.retry.due {
            if now >= due {
                return Action::Targeted(RoundCause::Retry);
            }
            soon(due);
        }
        if let (Some(every), Some(last)) = (o.rescan, self.last_full) {
            if now >= last + every {
                return Action::Full(RoundCause::Rescan);
            }
            soon(last + every);
        }
        Action::Wait(next)
    }

    /// Consumes messages until a round (or the end) is due.
    fn drive(&mut self, rx: &mpsc::Receiver<Msg>) -> Action {
        loop {
            let now = Instant::now();
            let until = match self.decide(now) {
                Action::Wait(until) => until,
                other => return other,
            };
            let message = match until {
                Some(t) => rx.recv_timeout(t.saturating_duration_since(now)),
                None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match message {
                Ok(message) => {
                    if let Some(action) = self.handle(message) {
                        return action;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Action::Stop,
            }
        }
    }

    /// Consumes the messages already waiting, without blocking: a stop, a command or a
    /// failure among them comes before any round, even when rounds are due back to back
    /// (a round longer than the poll interval, changes that never stop).
    fn pending(&mut self, rx: &mpsc::Receiver<Msg>) -> Option<Action> {
        loop {
            match rx.try_recv() {
                Ok(message) => {
                    if let Some(action) = self.handle(message) {
                        return Some(action);
                    }
                }
                Err(mpsc::TryRecvError::Empty) => return None,
                Err(mpsc::TryRecvError::Disconnected) => return Some(Action::Stop),
            }
        }
    }

    /// Takes one message in; returns what must happen now, if anything.
    fn handle(&mut self, message: Msg) -> Option<Action> {
        match message {
            Msg::Local => self.notified.store(false, Ordering::Release),
            Msg::Peer => {
                let hints = std::mem::take(
                    &mut *self.queued_peer.lock().unwrap_or_else(|e| e.into_inner()),
                );
                self.absorb(&hints);
            }
            Msg::Failed(e) => return Some(Action::Fail(e)),
            Msg::Command(command, reply, deadline) => {
                return Some(Action::Command(command, reply, deadline));
            }
            Msg::Task(task, deadline) => return Some(Action::Task(task, deadline)),
            Msg::Mode(previous) => {
                let now = self.stop.mode().unwrap_or(previous);
                // Queued changes may now apply: look everywhere, not only at hints.
                if !now.direction().within(previous.direction()) {
                    self.force.get_or_insert(RoundCause::Mode);
                }
            }
            Msg::Stop => return Some(Action::Stop),
        }
        None
    }

    fn absorb(&mut self, hints: &Pending) {
        if hints.is_empty() {
            return;
        }
        let now = Instant::now();
        self.peer.merge(hints);
        // By folder: which of its files changed only the peer knows.
        for dir in hints.scope.shallow.iter().chain(&hints.scope.deep) {
            self.peer_tempo.mark(dir, "", Mark::Done, now);
        }
        if hints.scope.is_empty() {
            self.peer_tempo.plain(now);
        }
    }

    /// Gives up events: timed full scans from now on.
    fn degrade(&mut self, session: &mut Session, reason: String) -> io::Result<()> {
        self.events_on = false;
        self.local = None;
        self.peer = Pending::default();
        self.peer_tempo.clear();
        self.degraded = Some(reason);
        session.stop_watch()
    }

    /// Restarts the watchers when the exclusions changed. False if it is not needed.
    fn refresh_patterns(&mut self, session: &mut Session) -> io::Result<bool> {
        let patterns = session.patterns()?;
        if patterns == self.patterns {
            return Ok(false);
        }
        self.patterns = patterns;
        if self.events_on
            && let Err(reason) = self.start_events(session)
        {
            self.degrade(session, reason)?;
        }
        Ok(true)
    }

    fn execute(
        &mut self,
        session: &mut Session,
        standing: &mut Standing,
        mut cause: RoundCause,
        mut full: bool,
        direction: Option<Direction>,
    ) -> io::Result<Option<Round>> {
        let first_hint = self.first_last().map(|(first, _)| first);
        if self.refresh_patterns(session)? {
            (full, cause) = (true, RoundCause::Settings);
        }
        let scope = if full {
            self.dirty.take();
            self.peer = Pending::default();
            self.peer_tempo.clear();
            None
        } else {
            let mut hints = if self.options.instant {
                let now = Instant::now();
                let (hints, mut done) = (self.dirty).take_finished(&self.timing(LOCAL_QUIET), now);
                let peer = (self.peer_tempo).take(&self.timing(Duration::ZERO), now, |_| true);
                done.extend(peer.done);
                done.sort_unstable();
                done.dedup();
                for dir in done {
                    self.heat.ran(&dir, now);
                }
                hints
            } else {
                self.peer_tempo.clear();
                self.dirty.take()
            };
            hints.merge(&std::mem::take(&mut self.peer));
            hints.sanitize();
            if hints.everything {
                (full, cause) = (true, RoundCause::Lost);
                None
            } else {
                let mut scope = hints.scope;
                scope.merge(&self.retry.scope);
                if scope.is_empty() {
                    return Ok(None);
                }
                Some(scope)
            }
        };
        let started = Instant::now();
        let base = session.options().direction;
        let mode = self.stop.mode();
        session.set_direction(direction.or(mode.map(Mode::direction)).unwrap_or(base));
        let result = session.sync_scoped(scope.as_ref());
        if mode.is_none() {
            session.set_direction(base);
        }
        let report = result?;
        if full {
            self.last_full = Some(started);
            self.last_full_end = Some(Instant::now());
            self.force = None;
        }
        // A trigger narrower than the mode (`pull-now` in two-way) consumed the change
        // events and the retries of the whole tree but only applied one direction: what
        // it queued for the other would wait for the next rescan (never, with `rescan =
        // "never"`). A full round in the mode follows at once.
        let normal = mode.map_or(base, Mode::direction);
        if let Some(narrower) = direction
            && !normal.within(narrower)
        {
            self.force = Some(RoundCause::Mode);
        }
        self.absorb(&session.take_hints());
        self.plan_retry(&report, scope.as_ref());
        Ok(Some(record(
            standing,
            report,
            scope.as_ref(),
            cause,
            first_hint,
        )))
    }

    /// Runs a [`Command`] between rounds. `Err` ends the connection (and is answered
    /// first); a refused resolve or approve does not.
    fn command(
        &mut self,
        session: &mut Session,
        standing: &mut Standing,
        command: Command,
        reply: &Reply,
        on_event: &mut impl FnMut(WatchEvent<'_>),
    ) -> io::Result<()> {
        let copy = |e: &io::Error| CommandError::Failed(io::Error::new(e.kind(), e.to_string()));
        let round = match command {
            Command::Flush => self.execute(session, standing, RoundCause::Flush, true, None),
            Command::Checkpoint => self.execute(
                session,
                standing,
                RoundCause::Checkpoint,
                true,
                Some(Direction::Both),
            ),
            Command::PullNow => self.execute(
                session,
                standing,
                RoundCause::PullNow,
                true,
                Some(Direction::ToWsl),
            ),
            Command::Resolve { path, keep } => {
                self.special(session, |s| s.resolve(&path, keep)).map(|r| {
                    r.map(|report| {
                        let mut scope = Scope::default();
                        let dir = path.trim_matches('/').replace('\\', "/");
                        scope.add_shallow(dir.rsplit_once('/').map_or("", |(d, _)| d));
                        record(standing, report, Some(&scope), RoundCause::Resolve, None)
                    })
                })
            }
            Command::Approve { lot } => self
                .special(session, |s| s.approve(lot))
                .map(|r| r.map(|report| record(standing, report, None, RoundCause::Approve, None))),
        };
        match round {
            Ok(Some(round)) => {
                let _ = reply.send(Ok(round.report.clone()));
                on_event(WatchEvent::Round(&round));
                Ok(())
            }
            Ok(None) => {
                let _ = reply.send(Err(CommandError::Offline));
                Ok(())
            }
            Err(e) if !session.is_broken() => {
                let _ = reply.send(Err(CommandError::Failed(e)));
                Ok(())
            }
            Err(e) => {
                let _ = reply.send(Err(copy(&e)));
                Err(e)
            }
        }
    }

    /// A resolve or an approve, in the current mode.
    fn special(
        &mut self,
        session: &mut Session,
        body: impl FnOnce(&mut Session) -> io::Result<SyncReport>,
    ) -> io::Result<Option<SyncReport>> {
        let base = session.options().direction;
        let mode = self.stop.mode();
        session.set_direction(mode.map_or(base, Mode::direction));
        let result = body(session);
        if mode.is_none() {
            session.set_direction(base);
        }
        let report = result?;
        self.absorb(&session.take_hints());
        Ok(Some(report))
    }

    /// Schedules another look at paths that failed for a reason that may pass by itself
    /// (a locked file, a file that was still being written), with growing delays.
    fn plan_retry(&mut self, report: &SyncReport, scope: Option<&Scope>) {
        let transient = |s: &&Skipped| {
            matches!(
                s.reason,
                SkipReason::Changed | SkipReason::Io | SkipReason::Exists
            )
        };
        let mut again = Scope::default();
        for s in report.skipped.iter().filter(transient) {
            let dir = s.path.rsplit_once('/').map_or("", |(parent, _)| parent);
            again.add_shallow(dir);
        }
        // What this round looked at is settled; what it could not do is not.
        match scope {
            Some(scope) => self
                .retry
                .scope
                .shallow
                .retain(|d| !scope.covers(&format!("{d}/x"))),
            None => self.retry.scope = Scope::default(),
        }
        self.retry.scope.merge(&again);
        if self.retry.scope.is_empty() {
            self.retry = Retry::default();
        } else {
            self.retry.attempts = (self.retry.attempts + 1).min(11);
            let delay = (RETRY_BASE * (1 << (self.retry.attempts - 1))).min(RETRY_MAX);
            self.retry.due = Some(Instant::now() + delay);
        }
    }
}

/// Folds a round's report into what stands across rounds, and makes the [`Round`].
fn record(
    standing: &mut Standing,
    report: SyncReport,
    scope: Option<&Scope>,
    cause: RoundCause,
    first_hint: Option<Instant>,
) -> Round {
    let before = (
        standing.conflicts.clone(),
        standing.skipped.clone(),
        standing.queued.len(),
    );
    match scope {
        None => {
            standing.conflicts = report.conflicts.clone();
            standing.skipped = report.skipped.clone();
            standing.queued = report.queued.clone();
        }
        Some(scope) => {
            standing.conflicts.retain(|p| !scope.covers(p));
            standing.skipped.retain(|s| !scope.covers(&s.path));
            standing.queued.retain(|q| !scope.covers(&q.path));
            standing.conflicts.extend(report.conflicts.iter().cloned());
            standing.skipped.extend(report.skipped.iter().cloned());
            standing.queued.extend(report.queued.iter().cloned());
            standing.conflicts.sort();
            standing.skipped.sort_by(|a, b| a.path.cmp(&b.path));
            standing
                .queued
                .sort_by(|a, b| (a.to, &a.path).cmp(&(b.to, &b.path)));
            standing.queued.dedup();
        }
    }
    let issues_changed = before
        != (
            standing.conflicts.clone(),
            standing.skipped.clone(),
            standing.queued.len(),
        );
    Round {
        latency: first_hint.map(|t| t.elapsed()),
        conflicts: standing.conflicts.clone(),
        skipped: standing.skipped.clone(),
        queued: standing.queued.clone(),
        issues_changed,
        report,
        cause,
    }
}

fn serve(
    session: &mut Session,
    options: &WatchOptions,
    stop: &StopToken,
    on_event: &mut impl FnMut(WatchEvent<'_>),
    standing: &mut Standing,
    established: &mut bool,
) -> io::Result<Option<SyncReport>> {
    let (tx, rx) = mpsc::channel::<Msg>();
    stop.register(tx.clone());
    // The final flush may not wait longer than the session's patience allows anyway.
    let patience =
        (session.options().idle_timeout).map(|t| t.saturating_mul(crate::wire::PATIENCE_FACTOR));
    let flush_wait = patience.map_or(options.final_flush_wait, |p| {
        options.final_flush_wait.min(p)
    });
    // A stop lifts this side's pacing at once; the peer cannot be told (no protocol
    // change), so a stopping round may wait for its paced scan: at most its budget more
    // (ADR 0023).
    if let Some(pacer) = &session.options().pacer {
        pacer.attach(stop);
    }
    let extra = crate::limits::peer_budget(session.options());
    let _armed = stop.arm(
        session.breaker(),
        options.stop_grace + extra,
        flush_wait + extra,
    );
    let mut run = Run {
        options,
        stop,
        dirty: new_dirty(),
        notified: Arc::new(AtomicBool::new(false)),
        tx: tx.clone(),
        queued_peer: Arc::new(Mutex::new(Pending::default())),
        patterns: session.patterns()?,
        local: None,
        events_on: false,
        peer: Pending::default(),
        peer_tempo: Tempo::default(),
        heat: Heat::default(),
        force: Some(RoundCause::Startup),
        last_full: None,
        last_full_end: None,
        retry: Retry::default(),
        degraded: None,
    };
    let mode = if !options.events {
        WatchMode::Polling {
            reason: String::new(),
        }
    } else {
        match run.start_events(session) {
            Ok(()) => {
                run.events_on = true;
                WatchMode::Events
            }
            Err(reason) => WatchMode::Polling { reason },
        }
    };
    on_event(WatchEvent::Mode(&mode));

    loop {
        // A stop and the messages already waiting come first: when rounds are due back to
        // back, the loop below would otherwise never read them (SPEC §5.4).
        let ready = if stop.is_stopped() {
            Some(Action::Stop)
        } else {
            run.pending(&rx)
        };
        let action = match ready.unwrap_or_else(|| run.decide(Instant::now())) {
            Action::Wait(_) if run.events_on => {
                let peer_tx = tx.clone();
                let queued = run.queued_peer.clone();
                let notify = move |event: IdleEvent| match event {
                    IdleEvent::Hint(hints) => {
                        let mut pending = queued.lock().unwrap_or_else(|e| e.into_inner());
                        let wake = pending.is_empty();
                        pending.merge(&hints);
                        if wake && !pending.is_empty() {
                            let _ = peer_tx.send(Msg::Peer);
                        }
                    }
                    IdleEvent::Failed(e) => {
                        let _ = peer_tx.send(Msg::Failed(e));
                    }
                };
                session.idle(notify, || {
                    let action = run.drive(&rx);
                    // The ping that ends the idle wait is the final flush's first exchange.
                    if matches!(action, Action::Stop) && stop.flush_on_stop() {
                        stop.final_flush_starts();
                    }
                    action
                })?
            }
            Action::Wait(_) => run.drive(&rx),
            other => other,
        };
        let (cause, full) = match action {
            Action::Stop if stop.flush_on_stop() => {
                stop.final_flush_starts();
                let round = run.execute(session, standing, RoundCause::FinalFlush, true, None)?;
                let report = round.map(|round| {
                    on_event(WatchEvent::Round(&round));
                    round.report
                });
                if let Some(warning) = session.limits_warning() {
                    on_event(WatchEvent::Warning(&warning));
                }
                return Ok(report);
            }
            Action::Stop => return Ok(None),
            Action::Fail(e) => return Err(e),
            Action::Full(cause) => (cause, true),
            Action::Targeted(cause) => (cause, false),
            Action::Degrade(reason) => {
                run.degrade(session, reason)?;
                run.force = Some(RoundCause::Lost);
                continue;
            }
            Action::Command(_, reply, Some(deadline)) if Instant::now() >= deadline => {
                // Its caller gave up waiting (a long round ran first): running it now
                // would surprise whoever retries, and timed-out commands would pile up.
                let _ = reply.send(Err(CommandError::TimedOut));
                continue;
            }
            Action::Task(_, Some(deadline)) if Instant::now() >= deadline => continue,
            Action::Task(task, _) => {
                task(session)?;
                run.absorb(&session.take_hints());
                continue;
            }
            Action::Command(command, reply, _) => {
                run.command(session, standing, command, &reply, on_event)?;
                *established = true;
                continue;
            }
            Action::Wait(_) => continue,
        };
        let round = run.execute(session, standing, cause, full, None)?;
        *established = true;
        if let Some(round) = round {
            on_event(WatchEvent::Round(&round));
        }
        if let Some(warning) = session.limits_warning() {
            on_event(WatchEvent::Warning(&warning));
        }
        if let Some(reason) = run.degraded.take() {
            on_event(WatchEvent::Mode(&WatchMode::Polling { reason }));
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Lets a test reach the local hint accumulator of the `watch` running on this thread.
    pub(crate) static LOCAL_TAP: std::cell::RefCell<Option<crate::peer::DirtyTap>> =
        const { std::cell::RefCell::new(None) };
}

fn new_dirty() -> Arc<Dirty> {
    let dirty = Arc::new(Dirty::new());
    #[cfg(test)]
    LOCAL_TAP.with(|tap| {
        if let Some(tap) = tap.borrow().as_ref() {
            *tap.lock().unwrap_or_else(|e| e.into_inner()) = Some(dirty.clone());
        }
    });
    dirty
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "watch_sim.rs"]
mod sim;

#[cfg(test)]
#[path = "control_tests.rs"]
mod control_tests;
