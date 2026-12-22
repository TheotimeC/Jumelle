//! `status.json` and `events.jsonl`: what a running session is doing, for UIs, scripts
//! and the CLI (SPEC §12.3, ADR 0018). The schema is documented in
//! `docs/status-and-events.md`; it is a stable interface.
//!
//! A [`Reporter`] observes a session (round started, round finished, failures,
//! connections) and a thread of its own writes:
//!
//! * `<pair>.status.json`, next to the pair's agreed state, replaced atomically (temporary
//!   file, then rename) after each round, and at least every heartbeat interval (5 s by
//!   default) while the session runs, so a reader can tell a live session from a dead one;
//! * optionally `<pair>.events.jsonl`, one JSON object per notable event, appended and
//!   rotated by size ([`EventLogOptions`]).
//!
//! Rounds never wait for these files: the observers only update memory and wake the
//! writer thread, and a failure to write is traced, never returned. Reporting never
//! changes what a round does.
//!
//! Every string that may come from the WSL side (paths, details, error messages) is
//! capped in length, every list is capped in entries (with the total next to it), and the
//! whole `status.json` is kept under [`MAX_STATUS_BYTES`]. Both files escape control and
//! bidirectional formatting characters (`\u0085`...), so printing them raw on a terminal
//! is safe; the CLI still passes what it shows through [`printable`](crate::printable).
//!
//! The state of the file is a pure function of the observed facts ([`derive_state`]); a
//! reader adds what only it can see: whether the writer still runs ([`observe`]).

mod alive;
mod clock;
pub(crate) mod eventlog;

pub use alive::process_alive;
pub use clock::Timestamp;
pub use eventlog::{EventLogOptions, MAX_EVENT_LINE, MAX_EVENTS_READ, read_events};

use crate::{
    Progress, Side, SkipReason, Skipped, SyncReport, WatchEvent, state::rename_retrying,
    trace::trace,
};
use eventlog::EventLog;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    fmt, io,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Major version of the `status.json` schema. Fields are only added within a major
/// version; readers ignore fields they do not know.
pub const STATUS_SCHEMA: u32 = 1;
/// Major version of the `events.jsonl` line schema, same rules.
pub const EVENTS_SCHEMA: u32 = 1;
/// Default (and largest) time between two writes of `status.json` while a session runs.
pub const DEFAULT_HEARTBEAT: Duration = Duration::from_secs(5);
/// A reader treats a heartbeat older than this many intervals as a dead writer.
pub const STALE_AFTER_INTERVALS: u64 = 3;
/// Entries kept in each list of `status.json` (`conflicts`, `blocked`, `held_lots`);
/// `counts` has the totals.
pub const MAX_LISTED: usize = 100;
/// Longest path kept, in bytes of UTF-8 (cut on a character boundary, `truncated` set).
pub const MAX_PATH_BYTES: usize = 1024;
/// Longest detail or error message kept, in bytes of UTF-8.
pub const MAX_TEXT_BYTES: usize = 512;
/// Largest `status.json`: lists are shortened further until the file fits.
pub const MAX_STATUS_BYTES: usize = 256 << 10;
/// Per-path events (`conflict`, `blocked`) written for one round; the rest are counted in
/// one `events-omitted` event.
pub const MAX_PATH_EVENTS: usize = 100;
/// Events waiting for the writer thread; beyond, new ones are counted as omitted.
const MAX_QUEUED_EVENTS: usize = 10_000;
/// A round shows as `syncing` only once it has run this long, so that the many short
/// rounds of `watch` cost one write each, not two.
const SYNCING_DELAY: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------------------
// Schema (version 1).

/// The `state` of a session. The set is closed within a schema version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// The last round converged: nothing unresolved, nothing blocked.
    Synced,
    /// A round is running.
    Syncing,
    /// The last round left paths blocked or skipped (held changes included).
    Pending,
    /// The last round left unresolved conflicts (and maybe blocked paths too).
    Conflict,
    /// The last round, or the connection, failed for a reason other than a lost peer.
    Error,
    /// No live session: the peer connection is lost (written by the controller), or
    /// the writer is gone, stopped or silent (seen by a reader).
    #[default]
    Offline,
}

impl State {
    /// The name written in the files.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Synced => "synced",
            Self::Syncing => "syncing",
            Self::Pending => "pending",
            Self::Conflict => "conflict",
            Self::Error => "error",
            Self::Offline => "offline",
        }
    }
}

impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The whole `status.json` document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Status {
    /// [`STATUS_SCHEMA`].
    pub schema: u32,
    /// What the writer derived from the facts below ([`derive_state`]).
    pub state: State,
    /// True while the writing process runs its session; false once it stopped cleanly.
    pub running: bool,
    /// The command or host that owns the session: `sync`, `watch`, `run`, `daemon`,
    /// `repair`, `flush`, `checkpoint`, `pull-now`, `resolve`, `approve`.
    pub command: String,
    /// The session's mode (`two-way`, `push-only`, `pull-only`, `paused`, SPEC §4.1):
    /// what its rounds apply; the rest stays queued (`counts.queued_*`). `null` when the
    /// writer has no mode (a one-off `sync` with `--direction`).
    pub mode: Option<String>,
    /// Version of Jumelle that wrote the file.
    pub version: String,
    /// Process id of the writer.
    pub pid: u32,
    /// The folder pair.
    pub roots: Roots,
    /// When the writer started reporting.
    pub started: Timestamp,
    /// When the file was written, and the longest time until the next write.
    pub heartbeat: Heartbeat,
    /// The connection to the peer.
    pub peer: PeerStatus,
    /// Totals.
    pub counts: Counts,
    /// The round running now, if any.
    pub current_cycle: Option<CurrentCycle>,
    /// The last round that ended (successfully or not).
    pub last_cycle: Option<Cycle>,
    /// Why the state is `error` or `offline`; `null` after a successful round.
    pub error: Option<ErrorInfo>,
    /// Unresolved conflicts, sorted by path, at most [`MAX_LISTED`].
    pub conflicts: Vec<Conflict>,
    /// Paths that could not be synced, sorted by path, at most [`MAX_LISTED`].
    pub blocked: Vec<Blocked>,
    /// Changes held back by the mass-change guard (deletions, and overwrites of Windows
    /// files), one entry per lot and side.
    pub held_lots: Vec<HeldLot>,
}

/// The two folders of the pair, as configured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Roots {
    /// The Windows folder (absolute).
    pub windows: String,
    /// The Linux folder, as configured (`/home/me/app` or `~/app`).
    pub wsl: String,
    /// The WSL distribution; empty for the default one.
    pub distribution: String,
}

/// When the file was written and when the next write is due at the latest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Heartbeat {
    /// When this file was written.
    pub at: Timestamp,
    /// Longest time between two writes while `running`, in milliseconds.
    pub interval_ms: u64,
}

/// The peer connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PeerStatus {
    /// True while the controller has a working connection to the peer.
    pub connected: bool,
    /// Connections made by this writer so far (more than 1: the peer was restarted).
    pub connections: u64,
    /// When the current (or last) connection was made.
    pub since: Option<Timestamp>,
}

/// Totals of the session as of the last round.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Counts {
    /// Files the scan of the last full round found in the Windows folder (after
    /// exclusions), before that round copied or deleted anything.
    pub windows_files: Option<u64>,
    /// Files the scan of the last full round found in the WSL folder, likewise.
    pub wsl_files: Option<u64>,
    /// Unresolved conflicts (all of them; `conflicts` lists the first ones).
    pub conflicts: u64,
    /// Blocked paths (all of them; `blocked` lists the first ones). Held changes are
    /// blocked paths too.
    pub blocked: u64,
    /// Deletions held back by the mass-change guard.
    pub held_deletions: u64,
    /// Overwrites of Windows files held back by the mass-change guard (ADR 0021).
    pub held_overwrites: u64,
    /// Changes the mode (or direction) keeps queued for Windows: detected, not applied.
    pub queued_to_windows: u64,
    /// Changes the mode (or direction) keeps queued for WSL.
    pub queued_to_wsl: u64,
}

/// A round in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CurrentCycle {
    /// Round number within this writer's session, from 1.
    pub number: u64,
    /// When it started.
    pub started: Timestamp,
    /// Files it will copy, once planned.
    pub files_planned: Option<u64>,
    /// Bytes it will copy, once planned.
    pub bytes_planned: Option<u64>,
    /// Files copied so far.
    pub files_copied: u64,
    /// Bytes copied so far.
    pub bytes_copied: u64,
}

/// How a round ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    /// It completed (it may have left conflicts or blocked paths).
    #[default]
    Ok,
    /// It failed; see `error`.
    Error,
}

/// A round that ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Cycle {
    /// Round number within this writer's session, from 1.
    pub number: u64,
    /// When it started.
    pub started: Timestamp,
    /// When it ended.
    pub ended: Timestamp,
    /// Its duration in milliseconds.
    pub duration_ms: u64,
    /// Why it ran (`watch`: `startup`, `changes`, `retry`, `rescan`, `lost-events`,
    /// `settings`, `poll`); `null` for a `sync` round.
    pub cause: Option<String>,
    /// True if it scanned only part of the tree; its counts concern that part.
    pub targeted: bool,
    /// How it ended.
    pub outcome: Outcome,
    /// Its journal lot (ADR 0016), if it recorded one.
    pub lot: Option<u64>,
    /// What it changed.
    pub changes: Changes,
}

/// What one round changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Changes {
    /// Files copied from WSL to Windows.
    pub copied_to_windows: u64,
    /// Files copied from Windows to WSL.
    pub copied_to_wsl: u64,
    /// Bytes copied to Windows.
    pub bytes_to_windows: u64,
    /// Bytes copied to WSL.
    pub bytes_to_wsl: u64,
    /// Files deleted (moved to the trash) on Windows.
    pub deleted_windows: u64,
    /// Files deleted (moved to the trash) in WSL.
    pub deleted_wsl: u64,
    /// Files renamed on Windows.
    pub moved_windows: u64,
    /// Files renamed in WSL.
    pub moved_wsl: u64,
    /// Conflicts the policy decided (loser kept).
    pub resolved: u64,
}

/// A failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ErrorInfo {
    /// When it happened.
    pub at: Timestamp,
    /// The I/O error kind (`NotFound`, `UnexpectedEof`...): informational, not a closed
    /// set.
    pub kind: String,
    /// The message, capped at [`MAX_TEXT_BYTES`].
    pub message: String,
    /// True if it means the peer connection was lost (state `offline`, not `error`).
    pub lost_connection: bool,
}

/// An unresolved conflict: both sides changed the path differently and both versions are
/// in place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    /// Stable id of the conflict: derived from the full path, so it also names a path
    /// whose shown form was truncated.
    pub id: String,
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// True if `path` was cut at [`MAX_PATH_BYTES`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// When this writer first saw it.
    pub since: Timestamp,
}

/// A path that could not be synced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Blocked {
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// True if `path` was cut at [`MAX_PATH_BYTES`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// The side where the problem was found (`Windows` or `Wsl`).
    pub side: Side,
    /// Machine-readable reason: a [`SkipReason`] name (`Symlink`, `InvalidName`,
    /// `MassDeletion`...). New reasons may appear: treat an unknown one as "blocked".
    pub reason: String,
    /// Human-readable detail, capped at [`MAX_TEXT_BYTES`] (may be empty).
    pub detail: String,
}

/// Changes the mass-change guard held back on one side: deletions, and on Windows
/// overwrites of Windows files by WSL's version or by a folder (ADR 0021).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldLot {
    /// The journal lot id that holds them, to approve them by id; `null` when the round
    /// recorded no lot (no state folder, or nothing else to apply).
    pub id: Option<u64>,
    /// The side where the changes would happen.
    pub side: Side,
    /// Number of held changes: `deletions + overwrites`.
    pub count: u64,
    /// Held deletions.
    #[serde(default)]
    pub deletions: u64,
    /// Held overwrites of Windows files (always 0 for `wsl`).
    #[serde(default)]
    pub overwrites: u64,
    /// When this writer first saw them held.
    pub created: Timestamp,
}

impl HeldLot {
    /// The held changes in words, as `jumelle conflicts` and `jumelle status` print them:
    /// `3 deletion(s)`, `2 overwrite(s)` or `3 deletion(s) and 2 overwrite(s)`. A lot
    /// written before the two counts existed reads as `count` deletions.
    pub fn changes(&self) -> String {
        let (d, o) = match (self.deletions, self.overwrites) {
            (0, 0) => (self.count, 0),
            counts => counts,
        };
        let n = |n: u64| usize::try_from(n).unwrap_or(usize::MAX);
        crate::decisions::describe(n(d), n(o))
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// How an `events.jsonl` conflict event was settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Resolution {
    /// Both versions stay in place (policy `freeze`, a first sync, or a failed
    /// resolution).
    Unresolved,
    /// The policy chose `winner`; the loser was kept in the conflicts store.
    Resolved,
}

/// One line of `events.jsonl`, without the common fields (`schema`, `time`, `pid`,
/// `seq`), tagged by `event`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Event {
    /// A writer started reporting.
    SessionStart {
        /// See [`Status::command`].
        command: String,
        /// Version of Jumelle.
        version: String,
        /// The folder pair.
        roots: Roots,
    },
    /// The session's mode changed (`jumelle mode`).
    ModeChanged {
        /// See [`Status::mode`].
        mode: String,
    },
    /// The writer stopped cleanly.
    SessionStop {
        /// The state at the end.
        state: State,
    },
    /// Connected to the peer (`connection` > 1: it was restarted).
    PeerConnected {
        /// See [`PeerStatus::connections`].
        connection: u64,
    },
    /// The connection to the peer was lost.
    PeerLost {
        /// See [`ErrorInfo::kind`].
        kind: String,
        /// See [`ErrorInfo::message`].
        message: String,
    },
    /// A round started.
    CycleStart {
        /// See [`Cycle::number`].
        cycle: u64,
    },
    /// A round ended.
    CycleEnd {
        /// See [`Cycle::number`].
        cycle: u64,
        /// How it ended.
        outcome: Outcome,
        /// The state after it.
        state: State,
        /// Its duration in milliseconds.
        duration_ms: u64,
        /// See [`Cycle::cause`].
        cause: Option<String>,
        /// See [`Cycle::targeted`].
        targeted: bool,
        /// See [`Cycle::lot`].
        lot: Option<u64>,
        /// What it changed.
        changes: Changes,
        /// Unresolved conflicts after it.
        conflicts: u64,
        /// Blocked paths after it.
        blocked: u64,
    },
    /// A conflict appeared (unresolved) or was decided by the policy.
    Conflict {
        /// See [`Conflict::id`].
        id: String,
        /// See [`Conflict::path`].
        path: String,
        /// See [`Conflict::truncated`].
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
        /// How it was settled.
        resolution: Resolution,
        /// The side whose version both folders now hold (resolved only).
        winner: Option<Side>,
        /// Where the losing version is kept, relative to the losing side's folder, or
        /// for Windows with `store-dir` the absolute path in its store (resolved only).
        kept: Option<String>,
    },
    /// A path became blocked (held changes are reported by `mass-deletion-held`).
    Blocked {
        /// See [`Blocked::path`].
        path: String,
        /// See [`Blocked::truncated`].
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
        /// See [`Blocked::side`].
        side: Side,
        /// See [`Blocked::reason`].
        reason: String,
        /// See [`Blocked::detail`].
        detail: String,
    },
    /// The mass-change guard held changes back (a new lot, or different counts):
    /// deletions, and on Windows overwrites (the name is kept from before ADR 0021). A new
    /// lot id alone (a held change took a new version) emits no event: status.json shows
    /// the current id.
    MassDeletionHeld {
        /// See [`HeldLot::id`].
        id: Option<u64>,
        /// See [`HeldLot::side`].
        side: Side,
        /// See [`HeldLot::count`].
        count: u64,
        /// See [`HeldLot::deletions`].
        #[serde(default)]
        deletions: u64,
        /// See [`HeldLot::overwrites`].
        #[serde(default)]
        overwrites: u64,
    },
    /// Per-path events of one round beyond [`MAX_PATH_EVENTS`], or events lost because
    /// the writer fell behind.
    EventsOmitted {
        /// `conflict`, `blocked` or `queue`.
        kind: String,
        /// How many.
        count: u64,
    },
    /// A failure other than a lost connection.
    Error {
        /// See [`ErrorInfo::kind`].
        kind: String,
        /// See [`ErrorInfo::message`].
        message: String,
    },
}

#[derive(Serialize)]
struct EventLine<'a> {
    schema: u32,
    time: Timestamp,
    pid: u32,
    seq: u64,
    #[serde(flatten)]
    event: &'a Event,
}

// ---------------------------------------------------------------------------------------
// State derivation.

/// How the last round or connection attempt failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Failure {
    /// The peer connection was lost or could not be used (see [`is_lost_connection`]).
    LostConnection,
    /// Any other failure (configuration, tree identity, peer missing...).
    Error,
}

/// The facts the state is derived from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Facts {
    /// A round is running, or a running session has not ended one yet.
    pub syncing: bool,
    /// The last round or connection attempt failed, and no round succeeded since.
    pub failure: Option<Failure>,
    /// Unresolved conflicts after the last successful round.
    pub conflicts: u64,
    /// Blocked paths after the last successful round (held changes included).
    pub blocked: u64,
    /// Changes the mode or direction keeps queued after the last successful round.
    pub queued: u64,
}

/// The state written in `status.json`. The first rule that applies wins:
///
/// | Facts | State |
/// |---|---|
/// | a round is running (or a running session has not ended one yet) | `syncing` |
/// | last failure is a lost connection | `offline` |
/// | last failure is another error | `error` |
/// | unresolved conflicts | `conflict` |
/// | blocked paths (held changes included) | `pending` |
/// | changes queued by the mode or direction | `pending` |
/// | otherwise | `synced` |
pub fn derive_state(f: &Facts) -> State {
    match f {
        Facts { syncing: true, .. } => State::Syncing,
        Facts {
            failure: Some(Failure::LostConnection),
            ..
        } => State::Offline,
        Facts {
            failure: Some(Failure::Error),
            ..
        } => State::Error,
        Facts { conflicts: 1.., .. } => State::Conflict,
        Facts { blocked: 1.., .. } | Facts { queued: 1.., .. } => State::Pending,
        _ => State::Synced,
    }
}

/// True for the error kinds of a lost or unusable peer connection (a WSL restart, a
/// suspended laptop, a peer that died or stopped answering): `BrokenPipe`,
/// `ConnectionReset`, `ConnectionAborted`, `ConnectionRefused`, `UnexpectedEof`,
/// `NotConnected`, `TimedOut`.
pub fn is_lost_connection(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected
            | io::ErrorKind::TimedOut
    )
}

// ---------------------------------------------------------------------------------------
// Reading.

/// Why a reader sees a session as offline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OfflineReason {
    /// The writer stopped cleanly (`running` is false): nothing keeps the pair in sync.
    Stopped,
    /// The writing process no longer exists.
    ProcessGone,
    /// The heartbeat is older than [`STALE_AFTER_INTERVALS`] intervals.
    StaleHeartbeat,
    /// The writer itself reports the peer connection lost.
    PeerLost,
}

impl OfflineReason {
    /// The name used in `jumelle status --json`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::ProcessGone => "process-gone",
            Self::StaleHeartbeat => "stale-heartbeat",
            Self::PeerLost => "peer-lost",
        }
    }
}

/// What a reader concludes from a `status.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    /// The state to show: the written one, or `offline`.
    pub state: State,
    /// Why it is `offline`, if it is.
    pub offline: Option<OfflineReason>,
    /// Age of the heartbeat in milliseconds (0 if it is in the future).
    pub heartbeat_age_ms: u64,
}

/// The state a reader must show for `status`, at `now`, given whether its writer process
/// is alive (`None`: unknown). A stopped, gone or silent writer means `offline`.
pub fn observe(status: &Status, now: Timestamp, alive: Option<bool>) -> Observed {
    let age = now.millis().saturating_sub(status.heartbeat.at.millis());
    let interval = status.heartbeat.interval_ms.max(100);
    let offline = if !status.running {
        Some(OfflineReason::Stopped)
    } else if alive == Some(false) {
        Some(OfflineReason::ProcessGone)
    } else if age > interval.saturating_mul(STALE_AFTER_INTERVALS) {
        Some(OfflineReason::StaleHeartbeat)
    } else if status.state == State::Offline {
        Some(OfflineReason::PeerLost)
    } else {
        None
    };
    Observed {
        state: if offline.is_some() {
            State::Offline
        } else {
            status.state
        },
        offline,
        heartbeat_age_ms: age,
    }
}

/// Why a `status.json` could not be read.
#[derive(Debug)]
pub enum ReadError {
    /// There is no file: no session with a state folder has reported for this pair.
    Missing,
    /// It could not be read.
    Io(io::Error),
    /// It is not a valid status document.
    Invalid(String),
    /// It has a schema major version this reader does not know.
    Unsupported(u64),
}

/// Terminal-safe: the file is written by whoever can write the state folder, and serde
/// error messages quote the offending value, so the details are escaped.
impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use crate::printable;
        match self {
            Self::Missing => f.write_str("no status file"),
            Self::Io(e) => write!(
                f,
                "cannot read the status file: {}",
                printable(&e.to_string())
            ),
            Self::Invalid(why) => write!(f, "the status file is damaged: {}", printable(why)),
            Self::Unsupported(v) => write!(
                f,
                "the status file has schema {v}, newer than this version of jumelle reads ({STATUS_SCHEMA})"
            ),
        }
    }
}

impl std::error::Error for ReadError {}

/// Reads and checks a `status.json`. Never takes the pair lock.
pub fn read_status(path: &Path) -> Result<Status, ReadError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(ReadError::Missing),
        Err(e) => return Err(ReadError::Io(e)),
    };
    if bytes.len() > 4 * MAX_STATUS_BYTES {
        return Err(ReadError::Invalid("too large".into()));
    }
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| ReadError::Invalid(e.to_string()))?;
    match value.get("schema").and_then(serde_json::Value::as_u64) {
        Some(v) if v == u64::from(STATUS_SCHEMA) => {}
        Some(v) => return Err(ReadError::Unsupported(v)),
        None => return Err(ReadError::Invalid("no schema version".into())),
    }
    serde_json::from_value(value).map_err(|e| ReadError::Invalid(e.to_string()))
}

/// The `status.json` next to the snapshot `state_file` (`<key>.state` →
/// `<key>.status.json`).
pub(crate) fn status_file_of(state_file: &Path) -> PathBuf {
    state_file.with_extension("status.json")
}

/// The `events.jsonl` that goes with a `status.json` (`<key>.status.json` →
/// `<key>.events.jsonl`; rotated files are `<key>.events.1.jsonl`...).
pub fn events_file_of(status_file: &Path) -> PathBuf {
    let name = status_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let renamed = match name.strip_suffix(".status.json") {
        Some(stem) => format!("{stem}.events.jsonl"),
        None => format!("{name}.events.jsonl"),
    };
    status_file.with_file_name(renamed)
}

// ---------------------------------------------------------------------------------------
// Encoding.

/// `text` cut to at most `max` bytes on a character boundary; true if it was cut.
fn cap(text: &str, max: usize) -> (String, bool) {
    if text.len() <= max {
        return (text.to_owned(), false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_owned(), true)
}

fn cap_text(text: &str) -> String {
    let (mut s, cut) = cap(text, MAX_TEXT_BYTES);
    if cut {
        s.push('…');
    }
    s
}

/// Wraps a JSON formatter to also escape what JSON allows raw but a terminal would
/// interpret, reorder or hide: every character [`printable`](crate::printable) replaces
/// (DEL, C1 controls, format characters such as bidirectional controls, zero-width and
/// tag characters, and the line and paragraph separators). JSON already escapes C0
/// controls, `"` and `\`, so a literal `\u` in a string cannot imitate an escape either.
struct Safe<F>(F);

fn escaped(c: char) -> bool {
    crate::report::hostile(c)
}

impl<F: serde_json::ser::Formatter> serde_json::ser::Formatter for Safe<F> {
    fn write_string_fragment<W: ?Sized + Write>(
        &mut self,
        w: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        let mut start = 0;
        for (i, c) in fragment.char_indices() {
            if escaped(c) {
                w.write_all(&fragment.as_bytes()[start..i])?;
                // Outside the Basic Multilingual Plane (tag characters...), JSON spells
                // the character as a UTF-16 surrogate pair.
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    write!(w, "\\u{unit:04x}")?;
                }
                start = i + c.len_utf8();
            }
        }
        w.write_all(&fragment.as_bytes()[start..])
    }
    fn begin_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_array(w)
    }
    fn end_array<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array(w)
    }
    fn begin_array_value<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_array_value(w, first)
    }
    fn end_array_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_array_value(w)
    }
    fn begin_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object(w)
    }
    fn end_object<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object(w)
    }
    fn begin_object_key<W: ?Sized + Write>(&mut self, w: &mut W, first: bool) -> io::Result<()> {
        self.0.begin_object_key(w, first)
    }
    fn end_object_key<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_key(w)
    }
    fn begin_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.begin_object_value(w)
    }
    fn end_object_value<W: ?Sized + Write>(&mut self, w: &mut W) -> io::Result<()> {
        self.0.end_object_value(w)
    }
}

fn to_json<T: Serialize, F: serde_json::ser::Formatter>(value: &T, formatter: F) -> Vec<u8> {
    let mut out = Vec::with_capacity(1024);
    let mut ser = serde_json::Serializer::with_formatter(&mut out, Safe(formatter));
    // Plain data with string keys: serialization cannot fail.
    if value.serialize(&mut ser).is_err() {
        out.clear();
    }
    out
}

/// `status` as written in `status.json`: pretty-printed, newline-terminated, at most
/// [`MAX_STATUS_BYTES`] (lists are halved until it fits; `counts` keeps the totals).
pub fn encode_status(status: &Status) -> Vec<u8> {
    let mut status = status.clone();
    loop {
        let mut bytes = to_json(&status, serde_json::ser::PrettyFormatter::new());
        bytes.push(b'\n');
        let lists = status.conflicts.len() + status.blocked.len() + status.held_lots.len();
        if bytes.len() <= MAX_STATUS_BYTES || lists == 0 {
            return bytes;
        }
        status.conflicts.truncate(status.conflicts.len() / 2);
        status.blocked.truncate(status.blocked.len() / 2);
        status.held_lots.truncate(status.held_lots.len() / 2);
    }
}

/// `value` as pretty-printed JSON with the escaping of `status.json`: no raw control or
/// bidirectional formatting character, so it is safe to print on a terminal.
pub fn to_safe_json<T: Serialize>(value: &T) -> String {
    String::from_utf8(to_json(value, serde_json::ser::PrettyFormatter::new())).unwrap_or_default()
}

/// `value` as one line of JSON (no newline), with the same escaping as
/// [`to_safe_json`]: for `--json` outputs printed on one line.
pub fn to_safe_json_line<T: Serialize>(value: &T) -> String {
    String::from_utf8(to_json(value, serde_json::ser::CompactFormatter)).unwrap_or_default()
}

/// One `events.jsonl` line, newline-terminated.
pub fn encode_event(time: Timestamp, pid: u32, seq: u64, event: &Event) -> Vec<u8> {
    let line = EventLine {
        schema: EVENTS_SCHEMA,
        time,
        pid,
        seq,
        event,
    };
    let mut bytes = to_json(&line, serde_json::ser::CompactFormatter);
    bytes.push(b'\n');
    bytes
}

/// Writes `bytes` to `path` atomically: a temporary file in the same folder, renamed
/// over it. Readers see the old file or the new one, never a mix. Not flushed to disk:
/// the file is rewritten every few seconds, and a power loss costs at most a damaged
/// status until the next write.
pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    let written = std::fs::write(&temp, bytes).and_then(|()| {
        // A reader that opened the file without sharing deletion (most Windows programs)
        // blocks the rename for the moment of its read.
        rename_retrying(&temp, path)
    });
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

// ---------------------------------------------------------------------------------------
// Filling the lists.

/// Stable id of the conflict at `path`: 16 hex digits of a keyed BLAKE3 hash of the full
/// path. The one conflict id of every output: `status.json`, `events.jsonl` and
/// `jumelle conflicts --json`.
pub fn conflict_id(path: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(b"jumelle-conflict\0");
    h.update(path.as_bytes());
    h.finalize().to_hex()[..16].to_owned()
}

/// The `conflicts` list (first [`MAX_LISTED`]) from the standing unresolved conflicts of
/// the engine (`SyncReport::conflicts`, or `Round::conflicts` across rounds). `since`
/// keeps when each was first seen.
fn conflict_entries(
    standing: &[String],
    since: &mut HashMap<String, Timestamp>,
    now: Timestamp,
) -> Vec<Conflict> {
    let present: HashSet<&String> = standing.iter().collect();
    since.retain(|path, _| present.contains(path));
    for path in standing {
        since.entry(path.clone()).or_insert(now);
    }
    let mut sorted: Vec<&String> = standing.iter().collect();
    sorted.sort();
    sorted.dedup();
    sorted
        .into_iter()
        .take(MAX_LISTED)
        .map(|path| {
            let (shown, truncated) = cap(path, MAX_PATH_BYTES);
            Conflict {
                id: conflict_id(path),
                path: shown,
                truncated,
                since: since.get(path).copied().unwrap_or(now),
            }
        })
        .collect()
}

/// The `held_lots` list, from the standing blocked paths with reason
/// [`SkipReason::MassDeletion`] or [`SkipReason::MassOverwrite`]: one entry per side,
/// whose id is the lot waiting for
/// `jumelle approve` (ADR 0017: [`SyncReport::held_lot`], passed as `round_lot`, when
/// `this_round` holds deletions on that side; otherwise the id shown before), and whose
/// `created` is kept from `previous`.
fn held_lots(
    standing: &[Skipped],
    this_round: &[Skipped],
    round_lot: Option<u64>,
    previous: &[HeldLot],
    now: Timestamp,
) -> Vec<HeldLot> {
    let mut out = Vec::new();
    for side in [Side::Windows, Side::Wsl] {
        let of = |list: &[Skipped], reason: SkipReason| {
            list.iter()
                .filter(|s| s.side == side && s.reason == reason)
                .count() as u64
        };
        let held = |list: &[Skipped]| {
            of(list, SkipReason::MassDeletion) + of(list, SkipReason::MassOverwrite)
        };
        let count = held(standing);
        if count == 0 {
            continue;
        }
        let before = previous.iter().find(|l| l.side == side);
        let id = if held(this_round) > 0 {
            round_lot
        } else {
            before.and_then(|l| l.id)
        };
        out.push(HeldLot {
            id,
            side,
            count,
            deletions: of(standing, SkipReason::MassDeletion),
            overwrites: of(standing, SkipReason::MassOverwrite),
            created: before.map_or(now, |l| l.created),
        });
    }
    out
}

fn blocked_entry(s: &Skipped) -> Blocked {
    let (path, truncated) = cap(&s.path, MAX_PATH_BYTES);
    Blocked {
        path,
        truncated,
        side: s.side,
        reason: reason_name(s.reason),
        detail: cap_text(&s.detail),
    }
}

/// A change the mass-change guard held back: reported by `mass-deletion-held`, not path
/// by path.
fn is_held(reason: SkipReason) -> bool {
    matches!(reason, SkipReason::MassDeletion | SkipReason::MassOverwrite)
}

/// The name of a reason, as `jumelle sync --json` writes it (`MassDeletion`).
fn reason_name(reason: SkipReason) -> String {
    match serde_json::to_value(reason) {
        Ok(serde_json::Value::String(s)) => s,
        _ => format!("{reason:?}"),
    }
}

fn changes_of(r: &SyncReport) -> Changes {
    Changes {
        copied_to_windows: r.to_windows as u64,
        copied_to_wsl: r.to_wsl as u64,
        bytes_to_windows: r.bytes_to_windows,
        bytes_to_wsl: r.bytes_to_wsl,
        deleted_windows: r.deleted_windows as u64,
        deleted_wsl: r.deleted_wsl as u64,
        moved_windows: r.moved_windows as u64,
        moved_wsl: r.moved_wsl as u64,
        resolved: r.resolved.len() as u64,
    }
}

// ---------------------------------------------------------------------------------------
// The reporter.

/// Settings of a [`Reporter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReporterOptions {
    /// Longest time between two writes of `status.json` while the session runs (default
    /// and maximum per SPEC §12.3: 5 s).
    pub heartbeat: Duration,
    /// Write `events.jsonl` too, rotated with these settings (default: off).
    pub events: Option<EventLogOptions>,
}

impl Default for ReporterOptions {
    fn default() -> Self {
        Self {
            heartbeat: DEFAULT_HEARTBEAT,
            events: None,
        }
    }
}

impl ReporterOptions {
    /// Sets the heartbeat interval (at least 10 ms).
    pub fn heartbeat(mut self, interval: Duration) -> Self {
        self.heartbeat = interval.max(Duration::from_millis(10));
        self
    }

    /// Turns `events.jsonl` on (with its rotation settings) or off.
    pub fn events(mut self, events: Option<EventLogOptions>) -> Self {
        self.events = events;
        self
    }
}

/// Who reports, for the `command` and `roots` fields.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SessionInfo {
    /// See [`Status::command`].
    pub command: String,
    /// See [`Roots`].
    pub roots: Roots,
}

impl SessionInfo {
    /// `command` (`sync`, `watch`...) on the pair of `windows` and `wsl` in
    /// `distribution`.
    pub fn new(command: &str, windows: &str, wsl: &str, distribution: &str) -> Self {
        Self {
            command: command.to_owned(),
            roots: Roots {
                windows: cap(windows, 4096).0,
                wsl: cap(wsl, 4096).0,
                distribution: cap(distribution, 256).0,
            },
        }
    }
}

/// The paths that are not converged after a round, across rounds for `watch`.
#[derive(Debug, Clone, Copy)]
pub struct Standing<'a> {
    /// Unresolved conflicts.
    pub conflicts: &'a [String],
    /// Blocked paths.
    pub skipped: &'a [Skipped],
    /// Changes queued by the mode or direction.
    pub queued: &'a [crate::Queued],
}

impl<'a> Standing<'a> {
    /// What a single (full) round leaves.
    pub fn of(report: &'a SyncReport) -> Self {
        Self {
            conflicts: &report.conflicts,
            skipped: &report.skipped,
            queued: &report.queued,
        }
    }
}

/// Observes a session and keeps `status.json` (and optionally `events.jsonl`) up to date
/// from a thread of its own. See the [module documentation](self).
///
/// Create it before connecting (so its [`progress_hook`](Self::progress_hook) can go
/// into the options), [`attach`](Self::attach) it once the session holds the pair lock,
/// feed it the session's life, and [`finish`](Self::finish) it before releasing the lock.
/// Nothing is written before `attach`: a process that does not own the pair never
/// touches its status.
pub struct Reporter {
    shared: Arc<Shared>,
    thread: Mutex<Option<JoinHandle<()>>>,
    files: Mutex<Option<(PathBuf, Option<PathBuf>)>>,
}

struct Shared {
    inner: Mutex<Inner>,
    wake: Condvar,
    files_planned: AtomicU64,
    bytes_planned: AtomicU64,
    files_copied: AtomicU64,
    bytes_copied: AtomicU64,
}

const UNKNOWN: u64 = u64::MAX;

struct Inner {
    info: SessionInfo,
    options: ReporterOptions,
    pid: u32,
    started: Timestamp,
    attached: bool,
    stopping: bool,
    running: bool,
    // The round in progress.
    syncing: bool,
    cycle: u64,
    cycle_started: Option<(Timestamp, Instant)>,
    // The peer.
    connected: bool,
    connections: u64,
    peer_since: Option<Timestamp>,
    // Results.
    failure: Option<Failure>,
    error: Option<ErrorInfo>,
    files: (Option<u64>, Option<u64>),
    last_cycle: Option<Cycle>,
    conflicts: Vec<Conflict>,
    conflicts_total: u64,
    blocked: Vec<Blocked>,
    blocked_total: u64,
    held: Vec<HeldLot>,
    mode: Option<crate::Mode>,
    /// Queued changes, to Windows and to WSL.
    queued: (u64, u64),
    /// Held lots of the previous writer, to keep their `created` at the first round.
    held_seed: Vec<HeldLot>,
    /// The previous writer's status, for what a decision round does not look at.
    previous: Option<Status>,
    since: HashMap<String, Timestamp>,
    known_conflicts: HashSet<String>,
    known_blocked: HashSet<(String, Side, SkipReason)>,
    // Writing.
    events: Vec<Vec<u8>>,
    dropped: u64,
    seq: u64,
    write_at: Option<Instant>,
}

impl Inner {
    fn facts(&self) -> Facts {
        Facts {
            // A running session that has not ended a round yet is about to start one.
            syncing: self.syncing
                || (self.running && self.last_cycle.is_none() && self.failure.is_none()),
            failure: self.failure,
            conflicts: self.conflicts_total,
            blocked: self.blocked_total,
            queued: self.queued.0 + self.queued.1,
        }
    }

    fn state(&self) -> State {
        derive_state(&self.facts())
    }

    fn emit(&mut self, event: Event) {
        if !self.attached || self.options.events.is_none() {
            return;
        }
        if self.events.len() >= MAX_QUEUED_EVENTS {
            self.dropped += 1;
            return;
        }
        if self.dropped > 0 {
            let count = std::mem::take(&mut self.dropped);
            self.emit(Event::EventsOmitted {
                kind: "queue".into(),
                count,
            });
        }
        self.seq += 1;
        let line = encode_event(Timestamp::now(), self.pid, self.seq, &event);
        self.events.push(line);
    }

    /// Asks the writer for a write at `at` at the latest.
    fn write_by(&mut self, at: Instant) {
        self.write_at = Some(self.write_at.map_or(at, |t| t.min(at)));
    }

    fn render(&self, shared: &Shared, now: Timestamp) -> Status {
        let planned = |a: &AtomicU64| match a.load(Ordering::Relaxed) {
            UNKNOWN => None,
            n => Some(n),
        };
        Status {
            schema: STATUS_SCHEMA,
            state: self.state(),
            running: self.running,
            command: self.info.command.clone(),
            mode: self.mode.map(|m| m.name().to_owned()),
            version: crate::VERSION.to_owned(),
            pid: self.pid,
            roots: self.info.roots.clone(),
            started: self.started,
            heartbeat: Heartbeat {
                at: now,
                interval_ms: self.options.heartbeat.as_millis() as u64,
            },
            peer: PeerStatus {
                connected: self.connected,
                connections: self.connections,
                since: self.peer_since,
            },
            counts: Counts {
                windows_files: self.files.0,
                wsl_files: self.files.1,
                conflicts: self.conflicts_total,
                blocked: self.blocked_total,
                held_deletions: self.held.iter().map(|l| l.deletions).sum(),
                held_overwrites: self.held.iter().map(|l| l.overwrites).sum(),
                queued_to_windows: self.queued.0,
                queued_to_wsl: self.queued.1,
            },
            current_cycle: match (self.syncing, self.cycle_started) {
                (true, Some((started, _))) => Some(CurrentCycle {
                    number: self.cycle,
                    started,
                    files_planned: planned(&shared.files_planned),
                    bytes_planned: planned(&shared.bytes_planned),
                    files_copied: shared.files_copied.load(Ordering::Relaxed),
                    bytes_copied: shared.bytes_copied.load(Ordering::Relaxed),
                }),
                _ => None,
            },
            last_cycle: self.last_cycle.clone(),
            error: self.error.clone(),
            conflicts: self.conflicts.clone(),
            blocked: self.blocked.clone(),
            held_lots: self.held.clone(),
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn round_started(&self) {
        let mut inner = self.lock();
        if inner.syncing {
            return;
        }
        for a in [&self.files_planned, &self.bytes_planned] {
            a.store(UNKNOWN, Ordering::Relaxed);
        }
        for a in [&self.files_copied, &self.bytes_copied] {
            a.store(0, Ordering::Relaxed);
        }
        inner.syncing = true;
        inner.cycle += 1;
        inner.cycle_started = Some((Timestamp::now(), Instant::now()));
        let cycle = inner.cycle;
        inner.emit(Event::CycleStart { cycle });
        inner.write_by(Instant::now() + SYNCING_DELAY);
        drop(inner);
        self.wake.notify_all();
    }

    fn progress(&self, p: &Progress<'_>) {
        match p {
            Progress::Started { .. } => self.round_started(),
            Progress::Planned {
                to_windows,
                to_wsl,
                bytes,
            } => {
                self.files_planned
                    .store((to_windows + to_wsl) as u64, Ordering::Relaxed);
                self.bytes_planned.store(*bytes, Ordering::Relaxed);
            }
            Progress::Copied { bytes, .. } => {
                self.files_copied.fetch_add(1, Ordering::Relaxed);
                self.bytes_copied.fetch_add(*bytes, Ordering::Relaxed);
            }
            _ => {}
        }
    }

    /// Closes the cycle in progress (or one that was never announced).
    fn end_cycle(inner: &mut Inner, outcome: Outcome, report: Option<&SyncReport>) -> Cycle {
        if !inner.syncing {
            inner.cycle += 1;
            inner.cycle_started = None;
        }
        inner.syncing = false;
        let ended = Timestamp::now();
        let elapsed = report.map_or_else(
            || {
                inner
                    .cycle_started
                    .map_or(Duration::ZERO, |(_, i)| i.elapsed())
            },
            |r| r.elapsed,
        );
        let started = inner.cycle_started.map_or_else(
            || Timestamp(ended.millis().saturating_sub(elapsed.as_millis() as u64)),
            |(t, _)| t,
        );
        inner.cycle_started = None;
        Cycle {
            number: inner.cycle,
            started,
            ended,
            duration_ms: elapsed.as_millis() as u64,
            cause: None,
            targeted: report.is_some_and(|r| r.targeted),
            outcome,
            lot: report.and_then(|r| r.lot),
            changes: report.map(changes_of).unwrap_or_default(),
        }
    }

    fn round_finished(&self, report: &SyncReport, standing: Standing<'_>, cause: Option<&str>) {
        let mut inner = self.lock();
        let now = Timestamp::now();
        let mut cycle = Self::end_cycle(&mut inner, Outcome::Ok, Some(report));
        cycle.cause = cause.map(str::to_owned);
        inner.failure = None;
        inner.error = None;
        if !report.targeted {
            inner.files = (
                Some(report.windows_files as u64),
                Some(report.wsl_files as u64),
            );
        }

        // Conflicts: the ones the policy decided, then the new unresolved ones.
        let mut path_events = 0usize;
        let mut omitted = (0u64, 0u64);
        for r in &report.resolved {
            if path_events >= MAX_PATH_EVENTS {
                omitted.0 += 1;
                continue;
            }
            path_events += 1;
            let (path, truncated) = cap(&r.path, MAX_PATH_BYTES);
            let kept = (!r.kept.is_empty()).then(|| cap(&r.kept, MAX_PATH_BYTES).0);
            inner.emit(Event::Conflict {
                id: conflict_id(&r.path),
                path,
                truncated,
                resolution: Resolution::Resolved,
                winner: Some(r.winner),
                kept,
            });
        }
        let mut since = std::mem::take(&mut inner.since);
        inner.conflicts = conflict_entries(standing.conflicts, &mut since, now);
        inner.since = since;
        inner.conflicts_total = standing.conflicts.iter().collect::<HashSet<_>>().len() as u64;
        let known: HashSet<String> = standing.conflicts.iter().cloned().collect();
        let mut fresh: Vec<&String> = known
            .iter()
            .filter(|p| !inner.known_conflicts.contains(*p))
            .collect();
        fresh.sort();
        for path in fresh {
            if path_events >= MAX_PATH_EVENTS {
                omitted.0 += 1;
                continue;
            }
            path_events += 1;
            let (shown, truncated) = cap(path, MAX_PATH_BYTES);
            let event = Event::Conflict {
                id: conflict_id(path),
                path: shown,
                truncated,
                resolution: Resolution::Unresolved,
                winner: None,
                kept: None,
            };
            inner.emit(event);
        }
        inner.known_conflicts = known;

        // Blocked paths: the list, and an event for each new one.
        let mut listed: Vec<&Skipped> = standing.skipped.iter().collect();
        listed.sort_by(|a, b| a.path.cmp(&b.path));
        inner.blocked = listed
            .iter()
            .take(MAX_LISTED)
            .map(|s| blocked_entry(s))
            .collect();
        inner.blocked_total = standing.skipped.len() as u64;
        let known: HashSet<(String, Side, SkipReason)> = standing
            .skipped
            .iter()
            .map(|s| (s.path.clone(), s.side, s.reason))
            .collect();
        let mut path_events = 0usize;
        for s in listed {
            let key = (s.path.clone(), s.side, s.reason);
            if is_held(s.reason) || inner.known_blocked.contains(&key) {
                continue;
            }
            if path_events >= MAX_PATH_EVENTS {
                omitted.1 += 1;
                continue;
            }
            path_events += 1;
            let entry = blocked_entry(s);
            inner.emit(Event::Blocked {
                path: entry.path,
                truncated: entry.truncated,
                side: entry.side,
                reason: entry.reason,
                detail: entry.detail,
            });
        }
        inner.known_blocked = known;
        let to_windows = standing
            .queued
            .iter()
            .filter(|q| q.to == Side::Windows)
            .count() as u64;
        inner.queued = (to_windows, standing.queued.len() as u64 - to_windows);

        let seed = std::mem::take(&mut inner.held_seed);
        let previous = if inner.held.is_empty() {
            &seed
        } else {
            &inner.held
        };
        let held = held_lots(
            standing.skipped,
            &report.skipped,
            report.held_lot,
            previous,
            now,
        );
        for lot in &held {
            let before = inner.held.iter().find(|l| l.side == lot.side);
            // Not the id: it changes whenever a held change takes a new version (ADR
            // 0021), possibly every round while an agent edits a held file; status.json
            // always shows the current one.
            let key = |l: &HeldLot| (l.deletions, l.overwrites);
            if before.is_none_or(|b| key(b) != key(lot)) {
                inner.emit(Event::MassDeletionHeld {
                    id: lot.id,
                    side: lot.side,
                    count: lot.count,
                    deletions: lot.deletions,
                    overwrites: lot.overwrites,
                });
            }
        }
        inner.held = held;
        for (kind, count) in [("conflict", omitted.0), ("blocked", omitted.1)] {
            if count > 0 {
                inner.emit(Event::EventsOmitted {
                    kind: kind.into(),
                    count,
                });
            }
        }

        inner.last_cycle = Some(cycle.clone());
        let (state, conflicts, blocked) =
            (inner.state(), inner.conflicts_total, inner.blocked_total);
        inner.emit(Event::CycleEnd {
            cycle: cycle.number,
            outcome: Outcome::Ok,
            state,
            duration_ms: cycle.duration_ms,
            cause: cycle.cause.clone(),
            targeted: cycle.targeted,
            lot: cycle.lot,
            changes: cycle.changes,
            conflicts,
            blocked,
        });
        inner.write_by(Instant::now());
        drop(inner);
        self.wake.notify_all();
    }

    fn failed(&self, error: &io::Error) {
        let mut inner = self.lock();
        let lost = is_lost_connection(error);
        let info = ErrorInfo {
            at: Timestamp::now(),
            kind: format!("{:?}", error.kind()),
            message: cap_text(&error.to_string()),
            lost_connection: lost,
        };
        inner.failure = Some(if lost {
            Failure::LostConnection
        } else {
            Failure::Error
        });
        if inner.syncing {
            let cycle = Self::end_cycle(&mut inner, Outcome::Error, None);
            inner.last_cycle = Some(cycle.clone());
            let (state, conflicts, blocked) =
                (inner.state(), inner.conflicts_total, inner.blocked_total);
            inner.emit(Event::CycleEnd {
                cycle: cycle.number,
                outcome: Outcome::Error,
                state,
                duration_ms: cycle.duration_ms,
                cause: None,
                targeted: false,
                lot: None,
                changes: Changes::default(),
                conflicts,
                blocked,
            });
        }
        // After any failure the session is closed: a new connection is needed.
        inner.connected = false;
        let (kind, message) = (info.kind.clone(), info.message.clone());
        inner.emit(if lost {
            Event::PeerLost { kind, message }
        } else {
            Event::Error { kind, message }
        });
        inner.error = Some(info);
        inner.write_by(Instant::now());
        drop(inner);
        self.wake.notify_all();
    }

    fn connected(&self) {
        let mut inner = self.lock();
        inner.connected = true;
        inner.connections += 1;
        inner.peer_since = Some(Timestamp::now());
        if inner.failure == Some(Failure::LostConnection) {
            inner.failure = None;
            inner.error = None;
        }
        let connection = inner.connections;
        inner.emit(Event::PeerConnected { connection });
        inner.write_by(Instant::now());
        drop(inner);
        self.wake.notify_all();
    }
}

impl Reporter {
    /// A reporter for the session described by `info`. Writes nothing until
    /// [`attach`](Self::attach).
    pub fn new(info: SessionInfo, options: ReporterOptions) -> Self {
        let inner = Inner {
            info,
            options,
            pid: std::process::id(),
            started: Timestamp::now(),
            attached: false,
            stopping: false,
            running: true,
            syncing: false,
            cycle: 0,
            cycle_started: None,
            connected: false,
            connections: 0,
            peer_since: None,
            failure: None,
            error: None,
            files: (None, None),
            last_cycle: None,
            conflicts: Vec::new(),
            conflicts_total: 0,
            blocked: Vec::new(),
            blocked_total: 0,
            held: Vec::new(),
            mode: None,
            queued: (0, 0),
            held_seed: Vec::new(),
            previous: None,
            since: HashMap::new(),
            known_conflicts: HashSet::new(),
            known_blocked: HashSet::new(),
            events: Vec::new(),
            dropped: 0,
            seq: 0,
            write_at: None,
        };
        Self {
            shared: Arc::new(Shared {
                inner: Mutex::new(inner),
                wake: Condvar::new(),
                files_planned: AtomicU64::new(UNKNOWN),
                bytes_planned: AtomicU64::new(UNKNOWN),
                files_copied: AtomicU64::new(0),
                bytes_copied: AtomicU64::new(0),
            }),
            thread: Mutex::new(None),
            files: Mutex::new(None),
        }
    }

    /// Starts writing to `status_file` (and its `events.jsonl` if enabled). Call it while
    /// the session holds the pair lock ([`Session::status_file`](crate::Session::status_file)
    /// gives the path). Later calls do nothing.
    pub fn attach(&self, status_file: PathBuf) {
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if files.is_some() {
            return;
        }
        let events_file = {
            let inner = self.shared.lock();
            inner.options.events.map(|_| events_file_of(&status_file))
        };
        *files = Some((status_file.clone(), events_file.clone()));
        drop(files);
        // Conflicts and held deletions already reported keep their first-seen time.
        let previous = read_status(&status_file).ok();
        let log = {
            let mut inner = self.shared.lock();
            if let Some(p) = &previous {
                for c in p.conflicts.iter().filter(|c| !c.truncated) {
                    inner.since.insert(c.path.clone(), c.since);
                }
                inner.held_seed = p.held_lots.clone();
            }
            inner.previous = previous;
            inner.attached = true;
            let event = Event::SessionStart {
                command: inner.info.command.clone(),
                version: crate::VERSION.to_owned(),
                roots: inner.info.roots.clone(),
            };
            inner.emit(event);
            inner.write_by(Instant::now());
            inner
                .options
                .events
                .zip(events_file)
                .map(|(o, path)| EventLog::new(path, o))
        };
        let shared = self.shared.clone();
        let spawned = std::thread::Builder::new()
            .name("jumelle-status".into())
            .spawn(move || writer(&shared, status_file, log));
        match spawned {
            Ok(handle) => *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle),
            Err(e) => trace!("status", "status writer not started: {e}"),
        }
    }

    /// The `status.json` being written, once attached.
    pub fn status_file(&self) -> Option<PathBuf> {
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.as_ref().map(|(s, _)| s.clone())
    }

    /// The `events.jsonl` being written, once attached with events on.
    pub fn events_file(&self) -> Option<PathBuf> {
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        files.as_ref().and_then(|(_, e)| e.clone())
    }

    /// A [`Progress`] callback that tells this reporter when rounds start and how far
    /// copies are; put it in the session's options
    /// ([`SyncOptions::on_progress`](crate::SyncOptions::on_progress)).
    pub fn progress_hook(&self) -> impl Fn(&Progress<'_>) + Send + Sync + 'static {
        let shared = self.shared.clone();
        move |p| shared.progress(p)
    }

    /// A round starts (also reported by the progress hook).
    pub fn round_started(&self) {
        self.shared.round_started();
    }

    /// A round ended with `report`, leaving `standing` unresolved; `cause` says why it ran
    /// ([`RoundCause::name`](crate::RoundCause::name)), `None` for `sync`.
    pub fn round_finished(&self, report: &SyncReport, standing: Standing<'_>, cause: Option<&str>) {
        self.shared.round_finished(report, standing, cause);
    }

    /// A round or a connection failed; the session is closed.
    pub fn failed(&self, error: &io::Error) {
        self.shared.failed(error);
    }

    /// Connected to the peer (again).
    pub fn connected(&self) {
        self.shared.connected();
    }

    /// The outcome of [`Session::sync`](crate::Session::sync).
    pub fn sync_result(&self, result: &io::Result<SyncReport>) {
        match result {
            Ok(report) => self.round_finished(report, Standing::of(report), None),
            Err(e) => self.failed(e),
        }
    }

    /// The outcome of [`Session::resolve`](crate::Session::resolve) or
    /// [`Session::approve`](crate::Session::approve) in a process of its own (`jumelle
    /// resolve`, `jumelle approve`). Such a round looks only at the decided paths, so the
    /// rest stands as the previous writer of status.json left it: its blocked paths,
    /// queued changes and file counts. `pending` is what still waits after the decision
    /// ([`Session::pending_decisions`](crate::Session::pending_decisions)): every frozen
    /// conflict and held lot, from the saved state.
    pub fn decision_result(
        &self,
        result: &io::Result<SyncReport>,
        pending: &crate::PendingDecisions,
    ) {
        let report = match result {
            Ok(report) => report,
            Err(e) => return self.failed(e),
        };
        let frozen: Vec<String> = pending.frozen.iter().map(|f| f.path.clone()).collect();
        let standing = Standing {
            conflicts: &frozen,
            skipped: &report.skipped,
            queued: &report.queued,
        };
        self.shared.round_finished(report, standing, None);
        let mut inner = self.shared.lock();
        let now = Timestamp::now();
        let previous = inner.previous.clone();
        let earlier = |id: u64, side: Side| {
            previous
                .iter()
                .flat_map(|p| &p.held_lots)
                .find(|l| l.id == Some(id) && l.side == side)
                .map(|l| l.created)
        };
        inner.held = pending
            .held
            .iter()
            .map(|h| HeldLot {
                id: Some(h.id),
                side: h.side,
                count: h.count as u64,
                deletions: h.deletions as u64,
                overwrites: h.overwrites as u64,
                created: earlier(h.id, h.side).unwrap_or(now),
            })
            .collect();
        if let Some(p) = previous {
            let held_before: u64 = p.held_lots.iter().map(|l| l.count).sum();
            let held_now: u64 = inner.held.iter().map(|l| l.count).sum();
            // The blocked paths the decision did not look at; held changes only while
            // their lot still waits.
            let kept: Vec<Blocked> = p
                .blocked
                .iter()
                .filter(|b| {
                    let held = [SkipReason::MassDeletion, SkipReason::MassOverwrite]
                        .into_iter()
                        .any(|r| b.reason == reason_name(r));
                    !held || inner.held.iter().any(|l| l.side == b.side)
                })
                .filter(|b| {
                    !inner
                        .blocked
                        .iter()
                        .any(|n| (&n.path, n.side, &n.reason) == (&b.path, b.side, &b.reason))
                })
                .cloned()
                .collect();
            let fresh = inner.blocked.len() as u64;
            inner.blocked.extend(kept);
            inner.blocked.sort_by(|a, b| a.path.cmp(&b.path));
            inner.blocked.truncate(MAX_LISTED);
            inner.blocked_total = (p.counts.blocked.saturating_sub(held_before) + held_now + fresh)
                .max(inner.blocked.len() as u64);
            inner.queued = (
                inner.queued.0.max(p.counts.queued_to_windows),
                inner.queued.1.max(p.counts.queued_to_wsl),
            );
            if inner.files == (None, None) {
                inner.files = (p.counts.windows_files, p.counts.wsl_files);
            }
        }
        inner.write_by(Instant::now());
    }

    /// What [`watch`](crate::watch) reports: rounds and lost connections.
    pub fn watch_event(&self, event: &WatchEvent<'_>) {
        match event {
            WatchEvent::Round(round) => self.round_finished(
                &round.report,
                Standing {
                    conflicts: &round.conflicts,
                    skipped: &round.skipped,
                    queued: &round.queued,
                },
                Some(round.cause.name()),
            ),
            WatchEvent::Disconnected { error, .. } => self.failed(error),
            _ => {}
        }
    }

    /// The session's mode, written in `status.json`; a change after the first call is
    /// also an `events.jsonl` event (`mode-changed`).
    pub fn set_mode(&self, mode: crate::Mode) {
        let mut inner = self.shared.lock();
        let before = inner.mode.replace(mode);
        if before.is_some_and(|b| b != mode) {
            inner.emit(Event::ModeChanged {
                mode: mode.name().to_owned(),
            });
        }
        inner.write_by(Instant::now());
        drop(inner);
        self.shared.wake.notify_all();
    }

    /// The status as it would be written now.
    pub fn snapshot(&self) -> Status {
        self.shared.lock().render(&self.shared, Timestamp::now())
    }

    /// Writes the final status (`running: false`) and stops the writer thread. Call it
    /// before the session releases the pair lock. Later calls do nothing.
    pub fn finish(&self) {
        let handle = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            self.shared.lock().stopping = true;
            self.shared.wake.notify_all();
            let _ = handle.join();
        }
    }
}

impl Drop for Reporter {
    fn drop(&mut self) {
        self.finish();
    }
}

/// The writer thread: writes queued events at once, and `status.json` when asked to and
/// at least every heartbeat, until stopped (then a last time with `running: false`).
fn writer(shared: &Shared, status_file: PathBuf, mut log: Option<EventLog>) {
    let mut last_write: Option<Instant> = None;
    loop {
        let mut inner = shared.lock();
        let (events, status, stop) = loop {
            let now = Instant::now();
            let heartbeat = last_write.map_or(now, |t| t + inner.options.heartbeat);
            let due = inner.write_at.map_or(heartbeat, |t| t.min(heartbeat));
            if inner.stopping {
                let state = inner.state();
                inner.syncing = false;
                inner.running = false;
                inner.connected = false;
                inner.emit(Event::SessionStop { state });
                let status = inner.render(shared, Timestamp::now());
                break (std::mem::take(&mut inner.events), Some(status), true);
            }
            if now >= due {
                inner.write_at = None;
                let status = inner.render(shared, Timestamp::now());
                break (std::mem::take(&mut inner.events), Some(status), false);
            }
            if !inner.events.is_empty() {
                break (std::mem::take(&mut inner.events), None, false);
            }
            inner = shared
                .wake
                .wait_timeout(inner, due - now)
                .map(|(guard, _)| guard)
                .unwrap_or_else(|e| e.into_inner().0);
        };
        drop(inner);
        if let Some(log) = &mut log
            && !events.is_empty()
            && let Err(e) = log.append(&events)
        {
            trace!(
                "status",
                "events not written to {}: {e}",
                log.path().display()
            );
        }
        if let Some(status) = status {
            if let Err(e) = replace_file(&status_file, &encode_status(&status)) {
                trace!("status", "{} not written: {e}", status_file.display());
            }
            last_write = Some(Instant::now());
        }
        if stop {
            return;
        }
    }
}

#[cfg(test)]
#[path = "status_tests.rs"]
mod tests;
