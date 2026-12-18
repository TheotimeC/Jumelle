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
//! Hints are batched: a round starts once [`WatchOptions::debounce`] has passed without
//! a new hint, or [`WatchOptions::max_delay`] after the first one, so an editor saving
//! twenty files or a build writing thousands makes one round, not thousands. A hostile
//! peer can at worst make the controller scan directories it could legitimately change,
//! at most once per `max_delay` (and fully at most once per five seconds).

use crate::{
    Session, SkipReason, Skipped, SyncReport,
    events::EventSource,
    protocol::WatchStatus,
    scan::matcher,
    scope::{Dirty, Pending, Scope},
    session::IdleEvent,
};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, RecvTimeoutError, Sender},
    },
    time::{Duration, Instant},
};

/// Delay before the first retry of a path that failed for a transient reason.
const RETRY_BASE: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// How [`watch`] detects and batches changes. Start from the default and set what you
/// need.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct WatchOptions {
    /// Use native change notifications (default). When off, or when they are not
    /// available, every [`poll_interval`](Self::poll_interval) is one full round.
    pub events: bool,
    /// A round starts this long after the last change notification (default 100 ms).
    /// This is the latency floor between a change and its copy.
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
}

impl Default for WatchOptions {
    fn default() -> Self {
        Self {
            events: true,
            debounce: Duration::from_millis(100),
            max_delay: Duration::from_secs(1),
            rescan: Some(Duration::from_secs(300)),
            poll_interval: Duration::from_secs(2),
            min_full_gap: Duration::from_secs(5),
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
}

impl RoundCause {
    /// A stable machine-readable name (`startup`, `changes`, `retry`, `rescan`,
    /// `lost-events`, `settings`, `poll`), as written in `status.json` and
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
    waiters: Mutex<Vec<Sender<Msg>>>,
}

impl StopToken {
    /// A token that has not been triggered.
    pub fn new() -> Self {
        Self::default()
    }

    /// Makes [`watch`] return as soon as it can.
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

    fn sleep(&self, duration: Duration) {
        let (tx, rx) = mpsc::channel();
        self.register(tx);
        let _ = rx.recv_timeout(duration);
    }
}

enum Msg {
    /// The local watcher has something.
    Local,
    /// The peer sent hints.
    Peer,
    /// The connection died.
    Failed(io::Error),
    Stop,
}

enum Action {
    Full(RoundCause),
    Targeted(RoundCause),
    Degrade(String),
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
    mut connect: impl FnMut() -> io::Result<Session>,
    options: &WatchOptions,
    stop: &StopToken,
    mut on_event: impl FnMut(WatchEvent<'_>),
) -> io::Result<()> {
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
            Ok(()) => return Ok(()),
            Err(e) => e,
        };
        if stop.is_stopped() {
            return Ok(());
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
    Ok(())
}

/// Everything one connection needs between rounds.
struct Run<'a> {
    options: &'a WatchOptions,
    dirty: Arc<Dirty>,
    notified: Arc<AtomicBool>,
    tx: Sender<Msg>,
    queued_peer: Arc<Mutex<Pending>>,
    patterns: Vec<String>,
    local: Option<EventSource>,
    events_on: bool,
    peer: Pending,
    peer_times: Option<(Instant, Instant)>,
    force: Option<RoundCause>,
    last_full: Option<Instant>,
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
        match (self.dirty.times(), self.peer_times) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (a, b) => a.or(b),
        }
    }

    fn decide(&self, now: Instant) -> Action {
        let o = self.options;
        if let Some(cause) = self.force {
            return Action::Full(cause);
        }
        if !self.events_on {
            let due = self.last_full.map_or(now, |t| t + o.poll_interval);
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
            let ready = (last + o.debounce).min(first + o.max_delay);
            if local.everything || self.peer.everything {
                let ready = ready.max(self.last_full.map_or(ready, |t| t + o.min_full_gap));
                if now >= ready {
                    return Action::Full(RoundCause::Lost);
                }
                soon(ready);
            } else {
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
                Ok(Msg::Local) => self.notified.store(false, Ordering::Release),
                Ok(Msg::Peer) => {
                    let hints = std::mem::take(
                        &mut *self.queued_peer.lock().unwrap_or_else(|e| e.into_inner()),
                    );
                    self.absorb(&hints);
                }
                Ok(Msg::Failed(e)) => return Action::Fail(e),
                Ok(Msg::Stop) => return Action::Stop,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return Action::Stop,
            }
        }
    }

    fn absorb(&mut self, hints: &Pending) {
        if hints.is_empty() {
            return;
        }
        let now = Instant::now();
        self.peer.merge(hints);
        self.peer_times = Some((self.peer_times.map_or(now, |t| t.0), now));
    }

    /// Gives up events: timed full scans from now on.
    fn degrade(&mut self, session: &mut Session, reason: String) -> io::Result<()> {
        self.events_on = false;
        self.local = None;
        self.peer = Pending::default();
        self.peer_times = None;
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
    ) -> io::Result<Option<Round>> {
        let first_hint = self.first_last().map(|(first, _)| first);
        if self.refresh_patterns(session)? {
            (full, cause) = (true, RoundCause::Settings);
        }
        let scope = if full {
            self.dirty.take();
            self.peer = Pending::default();
            self.peer_times = None;
            None
        } else {
            let mut hints = self.dirty.take();
            hints.merge(&std::mem::take(&mut self.peer));
            self.peer_times = None;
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
        let report = session.sync_scoped(scope.as_ref())?;
        if full {
            self.last_full = Some(started);
            self.force = None;
        }
        self.absorb(&session.take_hints());
        self.plan_retry(&report, scope.as_ref());

        let before = (standing.conflicts.clone(), standing.skipped.clone());
        match &scope {
            None => {
                standing.conflicts = report.conflicts.clone();
                standing.skipped = report.skipped.clone();
            }
            Some(scope) => {
                standing.conflicts.retain(|p| !scope.covers(p));
                standing.skipped.retain(|s| !scope.covers(&s.path));
                standing.conflicts.extend(report.conflicts.iter().cloned());
                standing.skipped.extend(report.skipped.iter().cloned());
                standing.conflicts.sort();
                standing.skipped.sort_by(|a, b| a.path.cmp(&b.path));
            }
        }
        let issues_changed = before != (standing.conflicts.clone(), standing.skipped.clone());
        Ok(Some(Round {
            latency: first_hint.map(|t| t.elapsed()),
            conflicts: standing.conflicts.clone(),
            skipped: standing.skipped.clone(),
            issues_changed,
            report,
            cause,
        }))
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
            self.retry.attempts = (self.retry.attempts + 1).min(10);
            let delay = (RETRY_BASE * (1 << (self.retry.attempts - 1).min(6))).min(RETRY_MAX);
            self.retry.due = Some(Instant::now() + delay);
        }
    }
}

fn serve(
    session: &mut Session,
    options: &WatchOptions,
    stop: &StopToken,
    on_event: &mut impl FnMut(WatchEvent<'_>),
    standing: &mut Standing,
    established: &mut bool,
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<Msg>();
    stop.register(tx.clone());
    let mut run = Run {
        options,
        dirty: new_dirty(),
        notified: Arc::new(AtomicBool::new(false)),
        tx: tx.clone(),
        queued_peer: Arc::new(Mutex::new(Pending::default())),
        patterns: session.patterns()?,
        local: None,
        events_on: false,
        peer: Pending::default(),
        peer_times: None,
        force: Some(RoundCause::Startup),
        last_full: None,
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
        let action = match run.decide(Instant::now()) {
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
                session.idle(notify, || run.drive(&rx))?
            }
            Action::Wait(_) => run.drive(&rx),
            other => other,
        };
        let (cause, full) = match action {
            Action::Stop => return Ok(()),
            Action::Fail(e) => return Err(e),
            Action::Full(cause) => (cause, true),
            Action::Targeted(cause) => (cause, false),
            Action::Degrade(reason) => {
                run.degrade(session, reason)?;
                run.force = Some(RoundCause::Lost);
                continue;
            }
            Action::Wait(_) => continue,
        };
        let round = run.execute(session, standing, cause, full)?;
        *established = true;
        if let Some(round) = round {
            on_event(WatchEvent::Round(&round));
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
