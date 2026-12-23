//! User-facing configuration.

use serde::{Deserialize, Serialize};
use std::{
    fmt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// One side of a folder pair. In every JSON output (`--json`, status.json,
/// events.jsonl, conflicts.jsonl, the daemon's replies) it is `"windows"` or `"wsl"`;
/// the capitalised names of earlier 0.3 builds are still read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// The controller's folder (the Windows folder for [`FolderPair`](crate::FolderPair)).
    #[serde(alias = "Windows")]
    Windows,
    /// The peer's folder (the WSL / Linux folder).
    #[serde(alias = "Wsl")]
    Wsl,
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Windows => "Windows",
            Self::Wsl => "WSL",
        })
    }
}

/// Which side may be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Direction {
    /// Apply changes both ways (default).
    #[default]
    Both,
    /// Only write the WSL side: Windows changes (creations, edits, deletions) go to WSL;
    /// WSL changes stay queued until a round that allows them.
    ToWsl,
    /// Only write the Windows side: WSL changes go to Windows; Windows changes stay
    /// queued.
    ToWindows,
    /// Write neither side: rounds still scan and decide, and report what waits
    /// ([`SyncReport::queued`](crate::SyncReport::queued)), but every change stays
    /// queued ([`Mode::Paused`]).
    Neither,
}

impl Direction {
    pub(crate) fn allows(self, destination: Side) -> bool {
        match self {
            Self::Both => true,
            Self::ToWsl => destination == Side::Wsl,
            Self::ToWindows => destination == Side::Windows,
            Self::Neither => false,
        }
    }

    /// True if every side this direction writes, `other` writes too: switching from
    /// `self` to `other` never lets a queued change through.
    pub(crate) fn within(self, other: Direction) -> bool {
        [Side::Windows, Side::Wsl]
            .into_iter()
            .all(|side| !self.allows(side) || other.allows(side))
    }
}

/// How a continuous session applies changes (SPEC §4.1): detection always continues, and
/// what a mode does not apply stays queued until a round that allows it. The names are
/// the ones of `jumelle mode` and `mode` in `jumelle.toml` (a stable interface).
///
/// Push and pull are seen from the WSL side, where an agent works: *push* brings WSL's
/// changes to Windows, *pull* brings Windows' changes to WSL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Both directions (default).
    #[default]
    TwoWay,
    /// Only WSL → Windows is applied; Windows changes are detected and queued.
    PushOnly,
    /// Only Windows → WSL is applied; WSL changes are detected and queued.
    PullOnly,
    /// Nothing is applied; changes on both sides are detected and queued.
    Paused,
}

impl Mode {
    /// Every mode, in the order of the documentation.
    pub const ALL: [Mode; 4] = [Mode::TwoWay, Mode::PushOnly, Mode::PullOnly, Mode::Paused];

    /// The sides this mode writes.
    pub fn direction(self) -> Direction {
        match self {
            Self::TwoWay => Direction::Both,
            Self::PushOnly => Direction::ToWindows,
            Self::PullOnly => Direction::ToWsl,
            Self::Paused => Direction::Neither,
        }
    }

    /// The mode that writes exactly what `direction` writes.
    pub fn of(direction: Direction) -> Mode {
        match direction {
            Direction::Both => Self::TwoWay,
            Direction::ToWindows => Self::PushOnly,
            Direction::ToWsl => Self::PullOnly,
            Direction::Neither => Self::Paused,
        }
    }

    /// The stable name: `two-way`, `push-only`, `pull-only`, `paused`.
    pub fn name(self) -> &'static str {
        match self {
            Self::TwoWay => "two-way",
            Self::PushOnly => "push-only",
            Self::PullOnly => "pull-only",
            Self::Paused => "paused",
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for Mode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|m| m.name() == s)
            .ok_or_else(|| {
                format!(
                    "unknown mode `{}` (expected two-way, push-only, pull-only or paused)",
                    crate::printable(s)
                )
            })
    }
}

/// What a copied file survives.
///
/// In both modes a file only appears under its final name once it is complete, so an
/// interrupted sync (killed process, closed terminal, lost connection) never leaves a
/// truncated file behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Durability {
    /// Also survive power loss and OS crashes: data reaches the disk before the file is
    /// published. On Linux this costs one `syncfs` per batch; on Windows one flush per
    /// file, run in parallel. (default)
    #[default]
    Durable,
    /// Skip the flushes. Several times faster for many small files on Windows. After a power
    /// loss, files copied in the last seconds may be empty or truncated; the next sync
    /// then reports them as conflicts instead of overwriting anything.
    Fast,
}

/// How a conflict (a file changed differently on both sides since the last sync) is
/// decided. The losing version is never destroyed: it is moved to the conflicts store
/// (`.jumelle/conflicts/`) of its own side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ConflictPolicy {
    /// The Windows version wins and goes to WSL; the WSL version is kept in the WSL
    /// conflicts store. (default)
    #[default]
    AlphaWins,
    /// The WSL version wins and goes to Windows; the Windows version is kept in the
    /// Windows conflicts store.
    BetaWins,
    /// Nothing is written: both versions stay in place and the path is reported in
    /// [`SyncReport::conflicts`](crate::SyncReport::conflicts) until one side changes it
    /// (the 0.2 behaviour). `jumelle resolve` (or [`Session::resolve`](crate::Session::resolve))
    /// decides it by hand.
    Freeze,
}

impl ConflictPolicy {
    /// The name used in `jumelle.toml` and on the command line: `alpha-wins`,
    /// `beta-wins` or `freeze`.
    pub fn name(self) -> &'static str {
        match self {
            Self::AlphaWins => "alpha-wins",
            Self::BetaWins => "beta-wins",
            Self::Freeze => "freeze",
        }
    }
}

/// Progress notifications, delivered from worker threads while a sync runs.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Progress<'a> {
    /// A round starts (before the scans).
    Started {
        /// True for a round that scans only part of the tree (a `watch` round answering
        /// change events).
        targeted: bool,
    },
    /// Both folders have been scanned.
    Scanned {
        /// Files found in the Windows folder (after exclusions).
        windows_files: usize,
        /// Files found in the WSL folder (after exclusions).
        wsl_files: usize,
    },
    /// The transfer plan is known.
    Planned {
        /// Files about to be copied to Windows.
        to_windows: usize,
        /// Files about to be copied to WSL.
        to_wsl: usize,
        /// Total bytes about to be copied.
        bytes: u64,
    },
    /// One file was copied and published.
    Copied {
        /// Tree-relative path, `/`-separated.
        path: &'a str,
        /// Where it was written.
        to: Side,
        /// Its size.
        bytes: u64,
    },
}

/// Callback receiving [`Progress`] notifications.
pub type ProgressFn = Arc<dyn Fn(&Progress<'_>) + Send + Sync>;

/// Tuning and behaviour of a sync. Every field has a sensible default.
///
/// ```
/// use jumelle::{Direction, Durability, SyncOptions};
///
/// let options = SyncOptions::default()
///     .ignore(["node_modules/", "target/", "*.log"])
///     .direction(Direction::Both)
///     .durability(Durability::Fast)
///     .max_file_size(512 << 20);
/// # let _ = options;
/// ```
#[derive(Clone)]
pub struct SyncOptions {
    pub(crate) ignore: Vec<String>,
    pub(crate) ignore_file: Option<String>,
    pub(crate) protect: Vec<String>,
    pub(crate) direction: Direction,
    pub(crate) durability: Durability,
    pub(crate) max_file_size: u64,
    pub(crate) max_entries: usize,
    pub(crate) workers: usize,
    pub(crate) dry_run: bool,
    pub(crate) idle_timeout: Option<Duration>,
    pub(crate) hash_cache_dir: Option<std::path::PathBuf>,
    pub(crate) rehash: bool,
    pub(crate) hold_for_approval: bool,
    pub(crate) state_dir: Option<std::path::PathBuf>,
    pub(crate) windows_store: Option<std::path::PathBuf>,
    pub(crate) wsl_store: Option<String>,
    pub(crate) reset_state: bool,
    pub(crate) conflicts: ConflictPolicy,
    pub(crate) conflict_rules: Vec<(String, ConflictPolicy)>,
    pub(crate) allow_mass_delete: MassApproval,
    pub(crate) mass_delete_count: usize,
    pub(crate) mass_delete_fraction: f64,
    pub(crate) trash_max_age: Duration,
    pub(crate) trash_max_bytes: u64,
    pub(crate) progress: Option<ProgressFn>,
    pub(crate) lock_slot: Option<crate::lock::LockSlot>,
    /// Resource limits on each side (ADR 0023); the pacer exists only when one is set,
    /// shared by every clone so that a stop that lifts it lifts it for all.
    pub(crate) limits: crate::Limits,
    pub(crate) pacer: Option<Arc<crate::limits::Pacer>>,
}

/// Which rounds may go past the mass-change guard ([`SyncOptions::allow_mass_delete`]).
#[derive(Clone, Debug, Default)]
pub(crate) enum MassApproval {
    /// None: mass changes are held for approval.
    #[default]
    No,
    /// Every round run with these options (`jumelle sync`, the library's default).
    Always,
    /// The first full round that completes with these options or a clone of them, then
    /// none (`jumelle run` and `watch`, ADR 0021), and none past [`MASS_APPROVAL_WINDOW`]
    /// after it was given. Shared by every clone, so a session opened again after a lost
    /// connection sees that it was used.
    Once(Arc<OnceApproval>),
}

/// How long a one-round `--allow-mass-delete` lasts after it is given (when `jumelle run`
/// or `watch` starts, before any connection), used or not (ADR 0021): a peer that breaks
/// every round before it completes, or delays the connection, cannot keep it alive.
pub(crate) const MASS_APPROVAL_WINDOW: Duration = Duration::from_secs(10 * 60);

/// A one-round approval ([`MassApproval::Once`]).
#[derive(Debug)]
pub(crate) struct OnceApproval {
    /// Not used yet.
    left: AtomicBool,
    /// When it was given (monotonic).
    given: Instant,
}

/// Name of the optional exclusion file read at the root of the Windows folder.
pub const DEFAULT_IGNORE_FILE: &str = ".jumelleignore";

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            ignore: Vec::new(),
            ignore_file: Some(DEFAULT_IGNORE_FILE.into()),
            protect: Vec::new(),
            direction: Direction::Both,
            durability: Durability::Durable,
            max_file_size: 2 << 30,
            max_entries: 1_000_000,
            workers: std::thread::available_parallelism()
                .map_or(4, |n| n.get())
                .clamp(2, 8),
            dry_run: false,
            idle_timeout: Some(Duration::from_secs(120)),
            hash_cache_dir: None,
            rehash: false,
            hold_for_approval: false,
            state_dir: None,
            windows_store: None,
            wsl_store: None,
            reset_state: false,
            conflicts: ConflictPolicy::AlphaWins,
            conflict_rules: Vec::new(),
            allow_mass_delete: MassApproval::No,
            mass_delete_count: 1000,
            mass_delete_fraction: 0.2,
            trash_max_age: Duration::from_secs(7 * 24 * 3600),
            trash_max_bytes: 2 << 30,
            progress: None,
            lock_slot: None,
            limits: crate::Limits::default(),
            pacer: None,
        }
    }
}

impl SyncOptions {
    /// Adds exclusion patterns, in gitignore syntax (`target/`, `*.log`, `!keep.log`,
    /// `/build`, `**/cache`). Matching is case-insensitive and applies to both folders:
    /// an excluded path is never scanned, copied or reported.
    pub fn ignore<I, S>(mut self, patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ignore.extend(patterns.into_iter().map(Into::into));
        self
    }

    /// Reads more exclusion patterns from this file, relative to the Windows folder
    /// (default [`.jumelleignore`](DEFAULT_IGNORE_FILE); a missing file is fine). `None`
    /// disables it.
    pub fn ignore_file(mut self, name: Option<&str>) -> Self {
        self.ignore_file = name.map(Into::into);
        self
    }

    /// Paths (gitignore syntax, matched as Windows matches names) that are never created
    /// on the Windows side: a file the WSL side has there, or below, is not copied and is
    /// reported as [`SkipReason::Protected`](crate::SkipReason::Protected). Copies to WSL
    /// are not affected.
    ///
    /// Use it for files the Windows side reads as settings, so that the (untrusted) WSL
    /// side cannot plant them. The ignore file (and [`.jumelleignore`](DEFAULT_IGNORE_FILE))
    /// is always protected.
    pub fn protect<I, S>(mut self, patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.protect.extend(patterns.into_iter().map(Into::into));
        self
    }

    /// Protects exactly this file (and what is below it), relative to the Windows folder,
    /// with no pattern syntax. See [`protect`](Self::protect).
    pub fn protect_path(mut self, path: &str) -> Self {
        self.protect.push(crate::plan::Protection::literal(path));
        self
    }

    /// Restricts the copy direction. Default [`Direction::Both`].
    pub fn direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Chooses between crash-proof and fast publishing. Default [`Durability::Durable`].
    pub fn durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Files larger than this are skipped and reported. Default 2 GiB.
    pub fn max_file_size(mut self, bytes: u64) -> Self {
        self.max_file_size = bytes;
        self
    }

    /// A folder with more entries than this aborts the sync (protects against runaway
    /// trees such as an unexcluded `node_modules`). Default 1 000 000.
    pub fn max_entries(mut self, entries: usize) -> Self {
        self.max_entries = entries;
        self
    }

    /// Threads used on each side to hash and to write files. Default: CPU count, 2 to 8.
    pub fn workers(mut self, workers: usize) -> Self {
        self.workers = workers.clamp(1, 64);
        self
    }

    /// Limits what the session uses on each side (`[limits]` in jumelle.toml, ADR 0023):
    /// CPU time and content bytes paced in the worker loops, and a lower priority for the
    /// worker threads. They may slow a sync, never change its result. The WSL side gets
    /// them through the environment of the peer it starts; a peer older than 0.4 ignores
    /// them (the copies are still paced, by this side). Unlimited by default.
    pub fn limits(mut self, limits: crate::Limits) -> Self {
        self.pacer = (!limits.is_unlimited())
            .then(|| Arc::new(crate::limits::Pacer::controller(limits.clone())));
        self.limits = limits;
        self
    }

    /// The limits set with [`limits`](Self::limits).
    pub fn resource_limits(&self) -> &crate::Limits {
        &self.limits
    }

    /// Plans without writing anything: the report lists what would be copied, deleted
    /// and resolved. The agreed state is not changed.
    pub fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Aborts when the peer makes no progress for this long. `None` waits forever.
    /// Default 120 s.
    pub fn idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Saves the Windows-side hash cache in this folder between runs, so that a new
    /// session re-reads only files whose size or timestamps changed (racy-git rule) instead
    /// of hashing the whole Windows folder again. One file per Windows folder; a missing or
    /// damaged file is just an empty cache. `None` (the default) keeps the cache in memory,
    /// for the life of the session.
    pub fn hash_cache_dir(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.hash_cache_dir = dir;
        self
    }

    /// Ignores the saved Windows hash cache ([`hash_cache_dir`](Self::hash_cache_dir))
    /// when the session opens: every Windows file is hashed again, and the cache saved
    /// after the next round replaces the old one. (The WSL side always starts with an empty
    /// cache in a new connection.) Used by `jumelle repair`. Default false.
    pub fn rehash(mut self, rehash: bool) -> Self {
        self.rehash = rehash;
        self
    }

    /// Holds every deletion the next rounds find (a threshold of 0), as a lot that later
    /// rounds hold again whatever their threshold until it is approved
    /// ([`Session::approve`](crate::Session::approve)), as every held lot is (ADR 0021):
    /// what `jumelle repair` finds is never deleted unasked. Default false.
    pub fn hold_for_approval(mut self, hold: bool) -> Self {
        self.hold_for_approval = hold;
        if hold {
            self.mass_delete_count = 0;
            self.mass_delete_fraction = 0.0;
        }
        self
    }

    /// Saves the *agreed state* (what both folders held after the last sync, ADR 0011) in
    /// this folder, one file per folder pair, so that a later session knows which side
    /// changed, edited or deleted a file since. `None` (the default) keeps it in memory
    /// for the life of the [`Session`](crate::Session): the first round of every session
    /// then behaves like a first sync (union of both folders, nothing deleted).
    pub fn state_dir(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.state_dir = dir;
        self
    }

    /// Keeps the Windows folder's metadata (tree identity, trash and conflicts stores) in
    /// `<dir>\<pair>\` instead of `<windows folder>\.jumelle\` (ADR 0022): nothing of
    /// Jumelle is created in the Windows folder. `dir` must be absolute, on the Windows
    /// folder's volume (a deleted or replaced file is moved there by a rename), on a
    /// local NTFS or ReFS drive, outside the Windows folder, and reached without links,
    /// junctions or mount points; every round checks this on opened handles and refuses
    /// otherwise. The store is bound to the Windows folder's NTFS identity, so a folder
    /// deleted and re-created, restored or moved to another drive is refused like a
    /// missing tree identity, and a folder holding nothing synced while the agreed state
    /// lists entries is refused too. An existing `<windows folder>\.jumelle` is moved into
    /// the store by the first round that changes something (it needs
    /// [`state_dir`](Self::state_dir), for the pair lock). The WSL side keeps its own
    /// `.jumelle` in its folder. Windows only. Default `None`.
    pub fn windows_store(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.windows_store = dir;
        self
    }

    /// Keeps the WSL folder's metadata (tree identity, trash and conflicts stores) in
    /// `<dir>/<pair>/` instead of `<wsl folder>/.jumelle/` (ADR 0027): nothing of Jumelle
    /// is in the folder programs work in. `dir` is a Linux path, absolute or `~/...`,
    /// outside the WSL folder and on the same mount (a deleted or replaced file is moved
    /// there by a rename); the peer checks this at every round and refuses otherwise. The
    /// store is bound to the WSL folder, so one deleted and re-created is refused like a
    /// missing tree identity, and one that holds no file while the agreed state lists some
    /// is refused too. An existing `.jumelle` is moved there. Read by
    /// [`FolderPair::connect`](crate::FolderPair::connect), when it starts the peer (it
    /// must know the option: 0.4.2 or later). Kept WSL versions are still reported as
    /// `.jumelle/<store>/...`, `.jumelle` standing for that folder. Default `None`.
    pub fn wsl_store(mut self, dir: Option<String>) -> Self {
        self.wsl_store = dir;
        self
    }

    /// Lets sessions opened from clones of these options hand the folder pair's lock to
    /// each other: when such a session is dropped, the pair stays locked for the next one,
    /// so another process cannot take the pair between two connections of a watch. The
    /// lock is released when the last clone of these options is dropped. Only matters
    /// with [`state_dir`](Self::state_dir): a session that saves the agreed state holds an
    /// exclusive lock on its pair for its whole life, and a second session on the same
    /// pair fails with [`std::io::ErrorKind::ResourceBusy`].
    pub fn keep_pair_lock(mut self) -> Self {
        self.lock_slot = Some(crate::lock::LockSlot::default());
        self
    }

    /// Ignores the saved agreed state when the session opens, as if the pair had never
    /// been synced: the first round copies what each side lacks, reports different
    /// contents as conflicts and deletes nothing, then records a new state. Use it after a
    /// folder was replaced or re-created on purpose (tree identity error). Default false.
    pub fn reset_state(mut self, reset: bool) -> Self {
        self.reset_state = reset;
        self
    }

    /// How conflicts are decided where no [`conflict_rule`](Self::conflict_rule) matches.
    /// Default [`ConflictPolicy::AlphaWins`].
    pub fn conflicts(mut self, policy: ConflictPolicy) -> Self {
        self.conflicts = policy;
        self
    }

    /// Adds a per-path conflict rule (SPEC §4.3): a conflict at a path that `pattern`
    /// (gitignore syntax, matched case-insensitively; a folder pattern covers what is
    /// below it) matches is decided by `policy`. Rules are tried in the order they were
    /// added and the first match wins; [`conflicts`](Self::conflicts) applies otherwise.
    /// A negated pattern (`!x`) or an invalid one makes the next round fail with
    /// [`std::io::ErrorKind::InvalidInput`].
    ///
    /// ```
    /// use jumelle::{ConflictPolicy, SyncOptions};
    ///
    /// let options = SyncOptions::default()
    ///     .conflict_rule("generated/**", ConflictPolicy::BetaWins)
    ///     .conflict_rule("*.lock", ConflictPolicy::Freeze);
    /// # let _ = options;
    /// ```
    pub fn conflict_rule(mut self, pattern: impl Into<String>, policy: ConflictPolicy) -> Self {
        self.conflict_rules.push((pattern.into(), policy));
        self
    }

    /// Approves the changes above the mass-change threshold (deletions, and replacements
    /// of Windows files by WSL content) for the rounds run with these options. Default
    /// false: such changes are held back and reported as
    /// [`SkipReason::MassDeletion`](crate::SkipReason::MassDeletion) or
    /// [`SkipReason::MassOverwrite`](crate::SkipReason::MassOverwrite). See
    /// [`allow_mass_delete_once`](Self::allow_mass_delete_once) for a continuous session.
    pub fn allow_mass_delete(mut self, allow: bool) -> Self {
        self.allow_mass_delete = if allow {
            MassApproval::Always
        } else {
            MassApproval::No
        };
        self
    }

    /// Limits an approval given with [`allow_mass_delete`](Self::allow_mass_delete) to
    /// the first *full* round that completes with these options or any clone of them,
    /// the sessions of later connections included: targeted rounds and every round after
    /// it hold mass changes for [`Session::approve`](crate::Session::approve). A round or a
    /// connection that fails before completing does not use it, unless the round had
    /// started to apply changes past the threshold with it (a peer that breaks every
    /// round must not keep the approval for the changes made since). It also ends 10
    /// minutes after this call, used or not, however the connections fare. What `jumelle run` and
    /// `jumelle watch` do with `--allow-mass-delete` (ADR 0021). Without an approval,
    /// nothing changes.
    pub fn allow_mass_delete_once(mut self) -> Self {
        if matches!(self.allow_mass_delete, MassApproval::Always) {
            self.allow_mass_delete = MassApproval::Once(Arc::new(OnceApproval {
                left: AtomicBool::new(true),
                given: Instant::now(),
            }));
        }
        self
    }

    /// Whether a round starting at `now` may go past the mass-change guard: for an
    /// approval limited to one round, a `full` round (the whole tree, not a resolve)
    /// within [`MASS_APPROVAL_WINDOW`] of the approval.
    pub(crate) fn mass_allowed_at(&self, full: bool, now: Instant) -> bool {
        match &self.allow_mass_delete {
            MassApproval::No => false,
            MassApproval::Always => true,
            MassApproval::Once(once) => {
                full && once.left.load(Ordering::Acquire)
                    && now.saturating_duration_since(once.given) < MASS_APPROVAL_WINDOW
            }
        }
    }

    /// A full round completed: an approval limited to one round is used up, for every
    /// clone of these options.
    pub(crate) fn mass_round_done(&self) {
        if let MassApproval::Once(once) = &self.allow_mass_delete {
            once.left.store(false, Ordering::Release);
        }
    }

    /// Mass-deletion threshold: a round may delete at most
    /// `max(count, fraction × agreed files)` files on one side without approval.
    /// Default 1 000 and 0.2. `fraction` is clamped to 0..=1.
    pub fn mass_delete(mut self, count: usize, fraction: f64) -> Self {
        self.mass_delete_count = count;
        self.mass_delete_fraction = if fraction.is_nan() {
            0.0
        } else {
            fraction.clamp(0.0, 1.0)
        };
        self
    }

    /// How long and how much the trash (`.jumelle/trash/` on each side) keeps: batches
    /// older than `max_age` are deleted, then the oldest ones until at most `max_bytes`
    /// remain, except that a batch of the last 24 hours is never deleted for size (so the
    /// trash may exceed `max_bytes` for a day). Pruned after full rounds. Default 7 days
    /// and 2 GiB. The conflicts store is never pruned.
    pub fn trash_retention(mut self, max_age: Duration, max_bytes: u64) -> Self {
        self.trash_max_age = max_age;
        self.trash_max_bytes = max_bytes;
        self
    }

    /// Receives [`Progress`] notifications. Called from several threads.
    pub fn on_progress(mut self, f: impl Fn(&Progress<'_>) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(f));
        self
    }

    pub(crate) fn notify(&self, event: Progress<'_>) {
        if let Some(f) = &self.progress {
            f(&event);
        }
    }
}

impl fmt::Debug for SyncOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncOptions")
            .field("ignore", &self.ignore)
            .field("ignore_file", &self.ignore_file)
            .field("protect", &self.protect)
            .field("direction", &self.direction)
            .field("durability", &self.durability)
            .field("max_file_size", &self.max_file_size)
            .field("max_entries", &self.max_entries)
            .field("workers", &self.workers)
            .field("dry_run", &self.dry_run)
            .field("idle_timeout", &self.idle_timeout)
            .field("hash_cache_dir", &self.hash_cache_dir)
            .field("rehash", &self.rehash)
            .field("hold_for_approval", &self.hold_for_approval)
            .field("state_dir", &self.state_dir)
            .field("windows_store", &self.windows_store)
            .field("wsl_store", &self.wsl_store)
            .field("reset_state", &self.reset_state)
            .field("conflicts", &self.conflicts)
            .field("conflict_rules", &self.conflict_rules)
            .field("allow_mass_delete", &self.allow_mass_delete)
            .field("mass_delete_count", &self.mass_delete_count)
            .field("mass_delete_fraction", &self.mass_delete_fraction)
            .field("trash_max_age", &self.trash_max_age)
            .field("trash_max_bytes", &self.trash_max_bytes)
            .field("progress", &self.progress.is_some())
            .field("keep_pair_lock", &self.lock_slot.is_some())
            .field("limits", &self.limits)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_approval_for_one_round_is_shared_by_clones_and_spent_by_a_full_round() {
        let now = Instant::now();
        assert!(!SyncOptions::default().mass_allowed_at(true, now));
        let always = SyncOptions::default().allow_mass_delete(true);
        always.mass_round_done();
        let later = now + MASS_APPROVAL_WINDOW * 2;
        assert!(always.mass_allowed_at(true, later) && always.mass_allowed_at(false, later));
        assert!(
            !SyncOptions::default()
                .allow_mass_delete_once()
                .mass_allowed_at(true, now)
        );
        let once = always.allow_mass_delete_once();
        let clone = once.clone().on_progress(|_| {});
        let now = Instant::now();
        assert!(once.mass_allowed_at(true, now));
        assert!(
            !once.mass_allowed_at(false, now),
            "never for a targeted round"
        );
        clone.mass_round_done();
        assert!(!once.mass_allowed_at(true, now), "spent for every clone");
        assert!(format!("{once:?}").contains("left: false"));
    }

    #[test]
    fn an_approval_for_one_round_ends_ten_minutes_after_it_is_given() {
        let before = Instant::now();
        let once = SyncOptions::default()
            .allow_mass_delete(true)
            .allow_mass_delete_once();
        let clone = once.clone();
        assert!(clone.mass_allowed_at(true, Instant::now()));
        // Unused, but expired: for every clone, whatever connected or not.
        let expired = Instant::now() + MASS_APPROVAL_WINDOW;
        assert!(!once.mass_allowed_at(true, expired));
        assert!(!clone.mass_allowed_at(true, expired));
        // A clock read before it was given (another thread) counts as within it.
        assert!(once.mass_allowed_at(true, before));
    }
}
