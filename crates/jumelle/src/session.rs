//! The controller side of a connection: scans the Windows folder, reconciles both scans
//! with the agreed state, applies the Windows side of the round, transfers.

use crate::peer::Duplex;
use crate::trace::trace;
use crate::{
    ConflictPolicy, DEFAULT_IGNORE_FILE, Direction, PendingDecisions, Progress, Side, SkipReason,
    Skipped, SyncOptions, SyncReport,
    apply::{Applied, LocalPlan, apply},
    conflict_rules::Rules,
    decisions::{
        Decided, Decisions, FrozenRecord, HeldChange, HeldLotRecord, HeldRound, held_round,
    },
    journal::{self, Change, Early, Intent, OpenLot, Summary},
    limits::{PEER_ACK, Worker},
    lock::{PairLock, acquire as acquire_lock},
    plan::Protection,
    protocol::{
        DisplaceOutcome, Entry, Failure, Identity, MoveOutcome, PreservedQuery, Reply, Request,
        RestoreReply, RestoreRequest, RoundConfig, TrashLimits, WatchConfig, WatchStatus,
        WireDisplace, WireKept, WireMove,
    },
    reconcile::{Inputs, MassDelete, Policy, SideView, Store, next_agreed, reconcile},
    report::printable,
    restore::{Preserved, PreservedId, PreservedStore, RestoreOutcome},
    scan::{HashCache, Manifest, ScanConfig, add_ancestors, matcher, scan},
    scope::{Pending, Scope},
    settle::{
        Done, View, check_identity, hold_unreadable, peer_displaced, peer_failures, peer_moved,
        planned, settle,
    },
    state::{FileDisk, PROGRESS_BATCH, Saved, StateStore, TreeId, lock_file, pair_key, state_file},
    store::{
        self, Bin, META_DIR, Meta, RestoreError, Restored,
        external::{self, External},
        list_kept, list_kept_in, restore_kept, restore_kept_from, utc_stamp,
    },
    transfer::{Outcome, Pacing, parse, receive_files, send_files},
    transport::Link,
    tree::Tree,
    wire::{self, FrameReader, Idle, SharedWriter, invalid},
};
use std::{
    collections::{BTreeSet, HashSet},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

/// A live connection to a peer. Each [`sync`](Session::sync) is one round; the peer
/// process and the hash caches stay warm between rounds, so repeated syncs only read the
/// files that changed. The agreed state (what both folders held after the last completed
/// round) is kept for the life of the session, and journaled as each round goes when
/// [`SyncOptions::state_dir`] names a folder (ADR 0016).
///
/// Created by [`FolderPair::connect`](crate::FolderPair::connect), or by
/// [`Session::from_streams`] for a custom transport.
pub struct Session {
    tree: Tree,
    options: SyncOptions,
    cache: HashCache,
    /// Where the cache is saved between runs, if anywhere.
    cache_file: Option<PathBuf>,
    /// Absolute path of the Windows folder.
    root: PathBuf,
    /// Identifies the folder pair, to name its state file.
    state_key: Vec<u8>,
    /// Where the agreed state is saved, if anywhere.
    state_file: Option<PathBuf>,
    /// The Windows side's metadata folder outside the root (`store-dir`, ADR 0022).
    external: Option<External>,
    /// The `store-dir` this pair's state last recorded (`<pair>.store`), read when the
    /// session opens: a run without it, or with another one, must not start over unseen.
    recorded_store: Option<StoreRecord>,
    /// The snapshot and journal at `state_file`.
    store: Option<StateStore<FileDisk>>,
    /// Rounds a crash interrupted, recovered by the next full round.
    open_lots: Vec<OpenLot>,
    /// Held while `state_file` is set: one owner per folder pair.
    lock: Option<PairLock>,
    /// What waits for the user: held changes and frozen conflicts (ADR 0017).
    decisions: Decisions,
    /// The decisions file does not match `decisions`: rewrite it at the next round.
    decisions_dirty: bool,
    /// Lot ids of held changes when there is no journal to number them.
    memory_lots: u64,
    /// Why the last round refused to resolve a path; the session stays usable.
    refused: Option<String>,
    /// The agreed state and both tree identities; `None` until a round completes (or
    /// when no saved state could be read): the next round is then a first sync.
    saved: Option<Saved>,
    reader: FrameReader,
    writer: SharedWriter,
    link: Option<Link>,
    broken: bool,
    /// Whether the peer was checked for applying the limits (once per connection).
    limits_checked: bool,
    /// See [`Duplex`]; must match what the peer does.
    pub(crate) duplex: Duplex,
}

/// The key naming the state files of a folder pair: the Windows folder (`root`, absolute)
/// and, for a [`FolderPair`](crate::FolderPair), the Linux folder and the distribution.
pub(crate) fn session_key(root: &Path, pair: Option<(&str, &str)>) -> Vec<u8> {
    // The real path (letter case, links resolved), so that every spelling of a folder
    // finds the same state.
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_owned());
    let canonical = canonical.as_os_str().as_encoded_bytes();
    match pair {
        Some((linux, distro)) => pair_key(&[canonical, linux.as_bytes(), distro.as_bytes()]),
        None => pair_key(&[b"streams", canonical]),
    }
}

/// What the peer sent before the plan.
pub(crate) struct Remote {
    pub identity: Identity,
    pub files: Manifest,
    pub dirs: BTreeSet<String>,
    pub skipped: Vec<Skipped>,
}

impl Session {
    /// Connects to a peer already running at the other end of `input`/`output` (see
    /// [`serve`](crate::serve)). `local_root` plays the Windows role in reports. The agreed
    /// state, if [`SyncOptions::state_dir`] is set, is keyed by `local_root` alone: use one
    /// `local_root` per peer folder.
    pub fn from_streams(
        local_root: impl AsRef<Path>,
        input: impl Read + Send + 'static,
        output: impl Write + Send + 'static,
        options: SyncOptions,
    ) -> io::Result<Self> {
        Self::open(
            local_root.as_ref(),
            Box::new(input),
            Box::new(output),
            options,
            None,
            None,
        )
    }

    /// `pair` is the Linux folder and the distribution, which identify the folder pair
    /// together with the Windows folder. On failure the link is dropped, which stops the
    /// peer process and the link's threads.
    pub(crate) fn open(
        local_root: &Path,
        input: Box<dyn Read + Send>,
        output: Box<dyn Write + Send>,
        options: SyncOptions,
        link: Option<Link>,
        pair: Option<(&str, &str)>,
    ) -> io::Result<Self> {
        let (root, state_key) = folder_key(local_root, pair)?;
        let tree = Tree::open(&root)?;
        let cache_file = options
            .hash_cache_dir
            .as_deref()
            .map(|dir| cache_file(dir, &root));
        let cache = cache_file
            .as_deref()
            .filter(|_| !options.rehash)
            .map(HashCache::load)
            .unwrap_or_default();
        let state_file = options
            .state_dir
            .as_deref()
            .map(|dir| state_file(dir, &state_key));
        // Before reading the state: another owner may be about to rewrite it.
        let lock = state_file
            .as_deref()
            .map(|file| acquire_lock(&lock_file(file), options.lock_slot.as_ref()))
            .transpose()?;
        let (mut store, saved, open_lots) = match &state_file {
            Some(file) if options.reset_state => (
                Some(StateStore::open_fresh(FileDisk::new(file))?),
                None,
                Vec::new(),
            ),
            Some(file) => {
                let (store, loaded) = StateStore::open(FileDisk::new(file))?;
                if let Some(note) = &loaded.note {
                    trace!("controller", "agreed state {}: {note}", file.display());
                }
                (Some(store), loaded.saved, loaded.open)
            }
            None => (None, None, Vec::new()),
        };
        let recorded_store = state_file.as_deref().and_then(read_store_record);
        let external = options
            .windows_store
            .clone()
            .map(|base| External::new(base, &state_key));
        let (decisions, decisions_dirty) = match &mut store {
            Some(store) => store.load_decisions(saved.is_some())?,
            None => (Decisions::default(), false),
        };
        // A peer may look alive (keepalives) while never answering: past this, give up.
        let patience = (options.idle_timeout).map(|t| t.saturating_mul(wire::PATIENCE_FACTOR));
        let reader = FrameReader::new(input).with_patience(patience);
        let mut session = Self {
            tree,
            options,
            cache,
            cache_file,
            root,
            state_key,
            state_file,
            external,
            recorded_store,
            store,
            open_lots,
            lock,
            decisions,
            decisions_dirty,
            memory_lots: 0,
            refused: None,
            saved,
            reader,
            writer: SharedWriter::new(output),
            link,
            broken: false,
            limits_checked: false,
            duplex: Duplex::Full,
        };
        if let Err(e) = session.reader.read_magic() {
            return Err(session.explain(e));
        }
        Ok(session)
    }

    /// Where a [`status::Reporter`](crate::status::Reporter) of this session writes
    /// `status.json`: next to the agreed state, so `None` without
    /// [`SyncOptions::state_dir`]. The same path as
    /// [`FolderPair::status_file`](crate::FolderPair::status_file) for its pair.
    pub fn status_file(&self) -> Option<PathBuf> {
        self.state_file
            .as_deref()
            .map(crate::status::status_file_of)
    }

    /// For a session opened with [`SyncOptions::reset_state`]: a flag that turns true once
    /// the reset is durable (the fresh state wrote its first-sync intent), readable after
    /// the session is gone. Until then, a new session for the pair must reset again: this
    /// one forgot nothing on disk. True from the start when there is nothing to reset (no
    /// reset asked for, no state folder).
    pub fn reset_written(&self) -> std::sync::Arc<AtomicBool> {
        match &self.store {
            Some(store) if self.options.reset_state => store.written(),
            _ => std::sync::Arc::new(AtomicBool::new(true)),
        }
    }

    /// The options used by the next [`sync`](Session::sync).
    pub fn options(&self) -> &SyncOptions {
        &self.options
    }

    /// After the first round of a connection with `[limits]`: a warning, once per run,
    /// when the peer did not say it applies them (a peer older than 0.4 ignores the
    /// environment that carries them, ADR 0023). `None` otherwise, and for a session
    /// whose peer this side did not start.
    pub fn limits_warning(&mut self) -> Option<String> {
        if self.limits_checked {
            return None;
        }
        self.limits_checked = true;
        let pacer = self.options.pacer.as_ref()?;
        let link = self.link.as_ref()?;
        if link.stderr_has(PEER_ACK, Duration::from_millis(500)) || !pacer.first_warning() {
            return None;
        }
        Some(format!(
            "the WSL peer does not apply [limits] ({}): it predates them. Run `jumelle \
             install-peer` to update it. Until then the Windows side and the rate of copies \
             are still limited; the WSL side's scanning, CPU and priority are not",
            pacer.limits().describe()
        ))
    }

    /// Sets the direction of the next rounds (a mode or a trigger of a continuous
    /// session), keeping every other option.
    pub(crate) fn set_direction(&mut self, direction: crate::Direction) {
        self.options.direction = direction;
    }

    /// True once a round failed: the connection must be opened again.
    pub(crate) fn is_broken(&self) -> bool {
        self.broken
    }

    /// Replaces the options for the next rounds. The agreed state stays as it is (a new
    /// [`SyncOptions::reset_state`] only applies to a new session).
    pub fn set_options(&mut self, options: SyncOptions) {
        self.external = options
            .windows_store
            .clone()
            .map(|base| External::new(base, &self.state_key));
        self.cache_file = options
            .hash_cache_dir
            .as_deref()
            .map(|dir| cache_file(dir, &self.root));
        let file = options
            .state_dir
            .as_deref()
            .map(|dir| state_file(dir, &self.state_key));
        if file != self.state_file {
            self.store = None;
            self.state_file = file;
            self.decisions_dirty = true;
            self.recorded_store = self.state_file.as_deref().and_then(read_store_record);
        }
        let wanted = self.state_file.as_deref().map(lock_file);
        if wanted.as_deref() != self.lock.as_ref().map(PairLock::path) {
            self.lock = None;
            if let Some(path) = wanted {
                match acquire_lock(&path, options.lock_slot.as_ref()) {
                    Ok(lock) => self.lock = Some(lock),
                    Err(e) => {
                        // Without the lock, saving could race another owner: keep the
                        // state in memory only, as if no folder had been given.
                        trace!("controller", "agreed state not saved: {e}");
                        self.state_file = None;
                    }
                }
            }
        }
        if self.store.is_none()
            && let Some(file) = &self.state_file
        {
            // Another folder: it gets a snapshot of the state in memory at the next write,
            // unless it holds a newer Jumelle's state, which is never overwritten here.
            match StateStore::open_moved(FileDisk::new(file)) {
                Ok(mut store) => {
                    store.raise_next_seq(self.decisions.last_lot.saturating_add(1));
                    self.store = Some(store);
                }
                Err(e) => {
                    trace!("controller", "agreed state not saved: {e}");
                    self.state_file = None;
                    self.lock = None;
                }
            }
        }
        self.options = options;
    }

    /// Runs one sync round. After an error the session is closed; connect again.
    pub fn sync(&mut self) -> io::Result<SyncReport> {
        self.sync_scoped(None)
    }

    /// Runs one round that looks only at `scope` (on both sides), or at everything.
    pub(crate) fn sync_scoped(&mut self, scope: Option<&Scope>) -> io::Result<SyncReport> {
        self.special_round(scope, Special::default())
    }

    /// What waits for the user on this pair, as the last rounds left it: conflicts frozen
    /// by their policy, and the lot of changes the mass-change guard holds back.
    /// Read from the saved state when the session opened (with
    /// [`SyncOptions::state_dir`]), then kept up to date by each round.
    pub fn pending_decisions(&self) -> PendingDecisions {
        PendingDecisions::from(&self.decisions)
    }

    /// The held lot waiting for approval, once per side that holds deletions (see
    /// [`pending_decisions`](Self::pending_decisions)).
    pub fn held_lots(&self) -> Vec<crate::HeldLot> {
        self.pending_decisions().held
    }

    /// Applies the held changes lot id `lot` showed (SPEC §8.6, ADR 0017, ADR 0021) in a
    /// full round: those first held at or before `lot`, each one only if both sides still
    /// hold exactly what they held when it was last held. The other changes of the lot
    /// (held again with a new version after `lot`, or changed since) stay held under the
    /// lot's current id, and are listed as held in the report. The round is otherwise a
    /// normal sync, journaled like any other.
    ///
    /// Fails with [`io::ErrorKind::NotFound`] if `lot` was not issued to the waiting lot
    /// (unknown, already applied, or older than the ids it remembers), or if nothing held
    /// at `lot` still waits as recorded; the session stays usable.
    pub fn approve(&mut self, lot: u64) -> io::Result<SyncReport> {
        if self.options.direction == crate::Direction::Neither {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the session is paused: nothing is applied, so no held change can be approved (choose another mode first)",
            ));
        }
        let held = (self.decisions.waiting_lot(lot))
            .map_err(|why| io::Error::new(io::ErrorKind::NotFound, why))?;
        if let Some(why) = crate::decisions::mode_refuses(&held, self.options.direction) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
        }
        self.special_round(
            None,
            Special {
                approve: Some(&held),
                resolve: None,
            },
        )
    }

    /// Resolves the frozen conflict at `path` by hand (SPEC §4.3, ADR 0017): `keep`'s
    /// version is applied to the other side, whose version is moved to its
    /// `.jumelle/conflicts` first. The round is targeted at that one path and journaled
    /// like any other.
    ///
    /// Fails, changing nothing and leaving the session usable, if `path` is not frozen
    /// ([`io::ErrorKind::NotFound`]), if either side changed it since it was reported
    /// ([`io::ErrorKind::InvalidData`]: sync again and look), or if the direction or a
    /// protection forbids writing the other side ([`io::ErrorKind::PermissionDenied`]).
    pub fn resolve(&mut self, path: &str, keep: Side) -> io::Result<SyncReport> {
        let path = path.trim_matches('/').replace('\\', "/");
        parse(&path)?;
        let Some(record) = self.decisions.frozen.get(&path).cloned() else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} is not a frozen conflict (see `jumelle conflicts`; a conflict is \
                     frozen by a freeze policy and recorded by the sync that found it)",
                    printable(&path)
                ),
            ));
        };
        let target = match keep {
            Side::Windows => Side::Wsl,
            Side::Wsl => Side::Windows,
        };
        let protected = target == Side::Windows && self.protection()?.covers(&path);
        if !self.options.direction.allows(target) || protected {
            let why = if protected {
                "it is a settings file, which never comes from WSL"
            } else {
                "the direction of this session does not allow writing there"
            };
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "cannot keep the {keep} version of {}: {why}",
                    printable(&path)
                ),
            ));
        }
        let mut scope = Scope::default();
        scope.add_shallow(path.rsplit_once('/').map_or("", |(dir, _)| dir));
        let report = self.special_round(
            Some(&scope),
            Special {
                approve: None,
                resolve: Some((&record, keep)),
            },
        )?;
        if let Some(why) = self.refused.take() {
            return Err(io::Error::new(io::ErrorKind::InvalidData, why));
        }
        if !report.resolved.iter().any(|r| r.path == path) {
            let why = report
                .skipped
                .iter()
                .find(|s| s.path == path)
                .map_or("it could not be applied".to_owned(), |s| s.to_string());
            return Err(io::Error::other(format!(
                "{} was not resolved: {}",
                printable(&path),
                printable(&why)
            )));
        }
        Ok(report)
    }

    fn special_round(
        &mut self,
        scope: Option<&Scope>,
        special: Special<'_>,
    ) -> io::Result<SyncReport> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "this session failed earlier; open a new one",
            ));
        }
        self.refused = None;
        let full = scope.is_none() && special.resolve.is_none();
        let result = self.round(scope, special);
        if full && result.is_ok() {
            // `--allow-mass-delete` on `jumelle run` covers one full round (ADR 0021); a
            // round that fails before applying anything with it leaves it.
            self.options.mass_round_done();
        }
        // Cached folder handles would keep the user from renaming or deleting those
        // folders on Windows until the next round.
        self.tree.reset();
        if result.is_err() {
            self.broken = true;
        } else if let (Some(file), true) = (&self.cache_file, self.cache.dirty) {
            // Only a cache: failing to save it costs speed next time, not correctness.
            if let Err(e) = self.cache.save(file) {
                trace!(
                    "controller",
                    "hash cache not saved to {}: {e}",
                    file.display()
                );
            }
        }
        result.map_err(|e| self.explain(e))
    }

    fn explain(&self, e: io::Error) -> io::Error {
        match &self.link {
            Some(link) => link.explain(e),
            None => e,
        }
    }

    /// The exclusion patterns of the next round: the options plus the ignore file.
    pub(crate) fn patterns(&self) -> io::Result<Vec<String>> {
        let mut patterns = self.options.ignore.clone();
        if let Some(name) = &self.options.ignore_file {
            match self.tree.root().read_to_string(name) {
                Ok(text) => patterns.extend(text.lines().map(str::to_owned)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io::Error::new(e.kind(), format!("{name}: {e}"))),
            }
        }
        Ok(patterns)
    }

    /// The conflict policy of every path: the options' rules and default, and the path
    /// being resolved, if any.
    fn rules(&self, resolve: Option<(&str, Side)>) -> io::Result<Rules> {
        let policy = |p: ConflictPolicy| match p {
            ConflictPolicy::AlphaWins => Policy::AlphaWins,
            ConflictPolicy::BetaWins => Policy::BetaWins,
            ConflictPolicy::Freeze => Policy::Freeze,
        };
        let list: Vec<(&str, Policy)> = (self.options.conflict_rules.iter())
            .map(|(pattern, p)| (pattern.as_str(), policy(*p)))
            .collect();
        let rules = Rules::new(policy(self.options.conflicts), &list)?;
        Ok(match resolve {
            Some((path, Side::Windows)) => rules.resolve(path, Policy::AlphaWins),
            Some((path, Side::Wsl)) => rules.resolve(path, Policy::BetaWins),
            None => rules,
        })
    }

    /// What may never be copied to Windows: the caller's list, the ignore file and
    /// `.jumelleignore` (protected even when disabled, so enabling it later is safe).
    fn protection(&self) -> io::Result<Protection> {
        let mut patterns = self.options.protect.clone();
        patterns.push(Protection::literal(DEFAULT_IGNORE_FILE));
        if let Some(name) = &self.options.ignore_file {
            patterns.push(Protection::literal(name));
        }
        Protection::new(&patterns)
    }

    /// The folder this session syncs, absolute.
    pub(crate) fn root_path(&self) -> &Path {
        &self.root
    }

    /// The same folder as a capability handle.
    pub(crate) fn tree_root(&self) -> &std::sync::Arc<cap_std::fs::Dir> {
        self.tree.root()
    }

    /// Runs `f`; any failure closes the session, like a failed round.
    fn guarded<T>(&mut self, f: impl FnOnce(&mut Self) -> io::Result<T>) -> io::Result<T> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "this session failed earlier; open a new one",
            ));
        }
        let result = f(self);
        if result.is_err() {
            self.broken = true;
        }
        result.map_err(|e| self.explain(e))
    }

    /// Asks the peer to watch its folder and send hints (replacing an earlier request).
    pub(crate) fn start_watch(
        &mut self,
        patterns: Vec<String>,
        keepalive: Option<Duration>,
    ) -> io::Result<WatchStatus> {
        self.guarded(|s| {
            let keepalive_ms =
                keepalive.map_or(0, |d| d.as_millis().clamp(1, u32::MAX as u128) as u32);
            s.writer.message(&Request::Watch(WatchConfig {
                ignore: patterns,
                keepalive_ms,
            }))?;
            match s.reader.message::<Reply>()? {
                Reply::Watching(status) => Ok(status),
                Reply::Refused(why) => Ok(WatchStatus::Unavailable(why)),
                Reply::Ready => Err(invalid("unexpected reply to a watch request")),
            }
        })
    }

    /// Tells the peer to stop watching.
    pub(crate) fn stop_watch(&mut self) -> io::Result<()> {
        self.guarded(|s| s.writer.message(&Request::Unwatch))
    }

    /// The hints that reached us during rounds, since the last call.
    pub(crate) fn take_hints(&mut self) -> Pending {
        self.reader.take_hints()
    }

    /// Runs `body` while a thread listens to the peer. `notify` is called from that
    /// thread for every hint, and once if the connection fails. When `body` returns the
    /// listener is stopped (the peer answers a ping, so a blocking read ends promptly) and
    /// the session is ready for the next round.
    pub(crate) fn idle<R>(
        &mut self,
        notify: impl Fn(IdleEvent) + Sync,
        body: impl FnOnce() -> R,
    ) -> io::Result<R> {
        self.guarded(|s| {
            let waiting = s.reader.waiting();
            let (reader, writer) = (&mut s.reader, &s.writer);
            let ended = AtomicBool::new(false);
            let (out, ping, listened) = std::thread::scope(|scope| {
                let listener = scope.spawn(|| {
                    let result: io::Result<()> = (|| loop {
                        match reader.idle()? {
                            Idle::Hint => notify(IdleEvent::Hint(reader.take_hints())),
                            Idle::Pong => return Ok(()),
                        }
                    })();
                    if let Err(e) = &result {
                        notify(IdleEvent::Failed(io::Error::new(e.kind(), e.to_string())));
                    }
                    ended.store(true, Ordering::Release);
                    result
                });
                let out = body();
                let ping = if ended.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    // From now on keepalives and hints may put the pong off for the
                    // patience at most (and a stop that waited cuts the link).
                    waiting.begin();
                    writer.message(&Request::Ping)
                };
                let listened = listener
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("listener thread panicked")));
                (out, ping, listened)
            });
            waiting.end();
            listened?;
            ping?;
            Ok(out)
        })
    }

    /// A handle that cuts this session's connection from another thread, for a peer that
    /// stopped answering (`None` for a session over caller-provided streams).
    pub(crate) fn breaker(&self) -> Option<crate::transport::Breaker> {
        let link = self.link.as_ref()?;
        Some(link.breaker(self.reader.waiting()))
    }

    /// Lists the versions kept in the trash and conflicts stores (`.jumelle/` of each
    /// folder), on one side or both, newest first (by the time of the sync that kept them,
    /// then side, then path). With `prefix`, only the versions of that path or of paths
    /// below it. At most [`SyncOptions::max_entries`] versions per side; more is an error.
    /// Nothing is created or changed. Call it between rounds. A side that cannot list its
    /// versions is an error, but the session stays usable.
    pub fn preserved(
        &mut self,
        side: Option<Side>,
        prefix: Option<&str>,
    ) -> io::Result<Vec<Preserved>> {
        let prefix = prefix
            .map(|p| p.trim_matches('/').replace('\\', "/"))
            .filter(|p| !p.is_empty());
        if let Some(p) = &prefix {
            parse(p)?;
        }
        if side != Some(Side::Wsl) {
            // Kept versions left in a store this run no longer uses: say where, as a
            // round does (nothing was sent, the session stays usable).
            self.check_store_record()?;
        }
        self.guarded(|s| {
            let limit = s.options.max_entries;
            let mut all = Vec::new();
            if side != Some(Side::Wsl) {
                let kept = match &s.external {
                    None => list_kept(&s.tree, prefix.as_deref(), limit),
                    Some(ext) => external::current(&s.tree, &s.root, ext).and_then(|found| {
                        list_kept_in(found.map(|(dir, _)| dir), prefix.as_deref(), limit)
                    }),
                };
                s.tree.reset();
                // Nothing was sent yet: a refusal here does not end the session.
                let kept = match kept {
                    Ok(kept) => kept,
                    Err(e) => return Ok(Err(e)),
                };
                for k in kept {
                    all.push(preserved(
                        Side::Windows,
                        k.bin.into(),
                        k.batch,
                        k.path,
                        k.size,
                    ));
                }
            }
            if side != Some(Side::Windows) {
                s.writer.message(&Request::Preserved(PreservedQuery {
                    prefix: prefix.clone(),
                    limit: limit as u64,
                }))?;
                match s.reader.message::<Reply>()? {
                    Reply::Ready => {}
                    Reply::Refused(why) => {
                        return Ok(Err(io::Error::other(format!(
                            "the peer refused: {}",
                            printable(&why)
                        ))));
                    }
                    Reply::Watching(_) => {
                        return Err(invalid("unexpected reply to a list request"));
                    }
                }
                let listed: Vec<WireKept> = s.reader.list(limit)?;
                all.extend(peer_kept(listed, prefix.as_deref())?);
            }
            all.sort_by(Preserved::listing_order);
            Ok(Ok(all))
        })?
    }

    /// Copies the kept version `id` of `side` back into that side's folder, at its
    /// original path or at `to` (a `/`-separated path inside the folder). Never replaces
    /// anything: if something else is at the destination, nothing is written and the error
    /// kind is [`io::ErrorKind::AlreadyExists`]; a version that does not exist gives
    /// [`io::ErrorKind::NotFound`]. The kept version stays in its store. The next sync
    /// copies the restored file to the other side like any new file. Call it between
    /// rounds; a refusal leaves the session usable.
    pub fn restore(
        &mut self,
        side: Side,
        id: &PreservedId,
        to: Option<&str>,
    ) -> io::Result<RestoreOutcome> {
        let to = to
            .map(|t| t.trim_matches('/').replace('\\', "/"))
            .unwrap_or_else(|| id.path.clone());
        parse(&id.path)?;
        parse(&to)?;
        if store::parse_batch_name(&id.batch).is_none() {
            return Err(invalid(format!("{:?} is not a batch name", id.batch)));
        }
        if side == Side::Windows {
            self.check_store_record()?;
        }
        // Only a failed exchange with the peer ends the session (the outer result).
        let reply = self.guarded(|s| {
            Ok(match side {
                Side::Windows => {
                    let bin = match id.store {
                        PreservedStore::Trash => Bin::Trash,
                        PreservedStore::Conflicts => Bin::Conflicts,
                    };
                    let durability = s.options.durability;
                    let done = match &s.external {
                        None => restore_kept(&s.tree, bin, &id.batch, &id.path, &to, durability),
                        Some(ext) => match external::current(&s.tree, &s.root, ext) {
                            Ok(found) => restore_kept_from(
                                found.map(|(dir, _)| dir),
                                &s.tree,
                                bin,
                                &id.batch,
                                &id.path,
                                &to,
                                durability,
                            ),
                            Err(e) => Err(RestoreError::Io(e)),
                        },
                    };
                    s.tree.reset();
                    match done {
                        Ok(Restored::Copied(bytes)) => Ok(RestoreReply::Restored(bytes)),
                        Ok(Restored::AlreadyThere) => Ok(RestoreReply::AlreadyThere),
                        Err(RestoreError::NotFound) => Ok(RestoreReply::NotFound),
                        Err(RestoreError::Exists) => Ok(RestoreReply::Exists),
                        Err(RestoreError::Io(e)) => Err(e),
                    }
                }
                Side::Wsl => {
                    s.writer.message(&Request::Restore(RestoreRequest {
                        store: match id.store {
                            PreservedStore::Trash => Store::Trash,
                            PreservedStore::Conflicts => Store::Conflicts,
                        },
                        batch: id.batch.clone(),
                        path: id.path.clone(),
                        to: to.clone(),
                        durability: s.options.durability,
                    }))?;
                    Ok(s.reader.message::<RestoreReply>()?)
                }
            })
        })??;
        match reply {
            RestoreReply::Restored(bytes) => Ok(RestoreOutcome::Restored { bytes }),
            RestoreReply::AlreadyThere => Ok(RestoreOutcome::AlreadyThere),
            RestoreReply::NotFound => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no kept version {id} in the {side} folder"),
            )),
            RestoreReply::Exists => Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{to} already exists in the {side} folder and differs from {id}; \
                     nothing was replaced"
                ),
            )),
            RestoreReply::Failed(why) => Err(io::Error::other(format!(
                "{side} folder: {}",
                printable(&why)
            ))),
        }
    }

    /// One round (ADR 0011): identity, scans of both sides, reconciliation with the
    /// agreed state, the Windows steps here while the peer does the WSL ones, copies, then
    /// the new agreed state. The state is only replaced after a round that completed.
    fn round(&mut self, scope: Option<&Scope>, special: Special<'_>) -> io::Result<SyncReport> {
        let started = Instant::now();
        let options = self.options.clone();
        // This thread's own CPU time counts too (ADR 0023): calm until the intent.
        let mut paced = Worker::new(options.pacer.as_deref(), true);
        options.notify(Progress::Started {
            targeted: scope.is_some(),
        });
        self.tree.reset();
        let patterns = self.patterns()?;
        let ignore = matcher(&patterns)?;
        let protected = self.protection()?;
        let rules = self.rules(special.resolve.map(|(r, keep)| (r.path.as_str(), keep)))?;
        let only = special.resolve.map(|(r, _)| r.path.as_str());
        let approved = special.approve.map(HeldLotRecord::approved);
        let waiting = self.decisions.held.as_ref().map(HeldLotRecord::approved);
        let first = self.saved.is_none();
        // Pruning walks the trash: only after full rounds, not after every watch event.
        let prune = (!options.dry_run && scope.is_none()).then_some(TrashLimits {
            max_age_secs: options.trash_max_age.as_secs(),
            max_bytes: options.trash_max_bytes,
        });
        let config = RoundConfig {
            ignore: patterns,
            max_file_size: options.max_file_size,
            max_entries: options.max_entries as u64,
            durability: options.durability,
            workers: options.workers.min(u16::MAX as usize) as u16,
            scope: scope.cloned(),
            dry_run: options.dry_run,
            create_identity: first,
            prune,
        };
        self.writer.message(&Request::Sync(config))?;

        let scan_cfg = ScanConfig {
            ignore,
            max_file_size: options.max_file_size,
            max_entries: options.max_entries,
            workers: options.workers,
            scope: scope.cloned(),
            pace: options.pacer.clone(),
        };
        // Scan locally while the peer scans its side.
        let (tree, cache, reader) = (&self.tree, &mut self.cache, &mut self.reader);
        let (local, remote) = std::thread::scope(|s| {
            let local = s.spawn(|| {
                let scanned = scan(tree, &scan_cfg, cache, Side::Windows);
                // Windows refuses to rename or delete an open folder: none stays open
                // while waiting for the peer, nor while the intent is flushed.
                tree.reset();
                scanned
            });
            let remote = receive_manifest(reader, &options, scope);
            let local = local
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("scan thread panicked")));
            (local, remote)
        });
        let remote = remote?;
        let local = local?;
        trace!(
            "controller",
            "scanned: {} local, {} remote",
            local.files.len(),
            remote.files.len()
        );
        options.notify(Progress::Scanned {
            windows_files: local.files.len(),
            wsl_files: remote.files.len(),
        });
        let saved = self.saved.take();
        // Only now, so that a round that fails earlier leaves nothing on Windows.
        let ids = self
            .local_identity(first, options.dry_run)
            .and_then(|(meta, windows_id)| {
                check_identity(
                    saved.as_ref(),
                    windows_id,
                    &self.windows_marker(),
                    &remote.identity,
                    &self.wsl_marker(),
                    options.dry_run,
                )
                .map(|ids| (meta, ids))
            })
            .and_then(|found| {
                self.check_not_emptied(
                    saved.as_ref(),
                    &local.files,
                    &remote.files,
                    !local.skipped.is_empty(),
                    scope,
                    scan_cfg.ignore.as_ref(),
                )?;
                self.check_wsl_not_emptied(
                    saved.as_ref(),
                    &remote,
                    &local.files,
                    scope,
                    scan_cfg.ignore.as_ref(),
                )?;
                Ok(found)
            });
        let (meta, ids) = match ids {
            Ok(found) => found,
            Err(e) => {
                // Nothing is reconciled (I7); let the peer finish its round cleanly.
                self.finish_empty()?;
                self.saved = saved;
                return Err(e);
            }
        };

        let mut report = SyncReport {
            windows_files: local.files.len(),
            wsl_files: remote.files.len(),
            dry_run: options.dry_run,
            targeted: scope.is_some(),
            ..SyncReport::default()
        };
        report.skipped.extend(local.skipped);
        report.skipped.extend(remote.skipped);
        let mut windows = View {
            files: local.files,
            dirs: local.dirs,
        };
        let mut wsl = View {
            files: remote.files,
            dirs: remote.dirs,
        };
        let mut saved = saved;
        // What the scans could not read: held at its agreed state now, and its decisions
        // (frozen conflicts) kept after the round.
        let scan_skipped: Vec<String> = report.skipped.iter().map(|s| s.path.clone()).collect();
        hold_unreadable(
            saved.as_ref().map(|s| &s.agreed),
            &mut windows,
            &mut wsl,
            scan_skipped.iter().map(String::as_str),
        );
        // Rounds a crash interrupted: what both sides now hold of their targets is agreed
        // (ADR 0016). Only after full scans, and never in a dry run. A lot with a target
        // the scans could not read stays open for a later full round.
        let mut closes = 0;
        if !options.dry_run
            && scope.is_none()
            && !self.open_lots.is_empty()
            && let Some(s) = saved.as_mut()
        {
            let lots = std::mem::take(&mut self.open_lots);
            let (count, targets) = (
                lots.len(),
                lots.iter().map(|l| l.targets.len()).sum::<usize>(),
            );
            let unreadable: Vec<&str> = report.skipped.iter().map(|k| k.path.as_str()).collect();
            let recovery = journal::recover_lots(lots, &mut s.agreed, &windows, &wsl, &unreadable);
            trace!(
                "controller",
                "recovered {count} interrupted round(s): {} of {targets} entries completed, {} \
                 round(s) left open (unreadable paths)",
                recovery.entries.len(),
                recovery.open.len()
            );
            closes = recovery.closes;
            if let Some(store) = &mut self.store {
                // The journal is urgent (ADR 0023): written at normal priority, never from
                // a lowered thread holding the store behind every other I/O.
                paced.set_calm(false);
                if let Err(e) = store.progress(recovery.last, &recovery.entries) {
                    trace!("controller", "recovery not journaled: {e}");
                }
                store.keep_open(&recovery.open);
                paced.set_calm(true);
            }
            self.open_lots = recovery.open;
        }
        if let Some((record, _)) = special.resolve {
            // Both sides must still hold what was reported (each compared with the record,
            // never with each other's metadata), and nothing decided the path since.
            let path = record.path.as_str();
            if !record.still_holds(
                &windows.files,
                &wsl.files,
                saved.as_ref().map(|s| &s.agreed),
            ) {
                self.finish_empty()?;
                self.saved = saved;
                self.refused = Some(format!(
                    "{} changed since it was reported as a frozen conflict; nothing was \
                     changed. Run `jumelle sync` to see the current state, then resolve it again",
                    printable(path)
                ));
                report.elapsed = started.elapsed();
                return Ok(report);
            }
        }
        let agreed = saved.as_ref().map(|s| &s.agreed);
        let inputs = Inputs {
            agreed,
            windows: SideView {
                files: &windows.files,
                dirs: &windows.dirs,
            },
            wsl: SideView {
                files: &wsl.files,
                dirs: &wsl.dirs,
            },
            direction: options.direction,
            rules: &rules,
            protection: &protected,
            scope,
            only,
            mass: MassDelete {
                count: options.mass_delete_count,
                fraction: options.mass_delete_fraction,
            },
            allow_mass_delete: options
                .mass_allowed_at(scope.is_none() && only.is_none(), Instant::now()),
            approved: approved.as_ref(),
            waiting: waiting.as_ref(),
        };
        let actions = reconcile(&inputs);
        report.queued = actions
            .queued
            .iter()
            .map(|(to, path)| crate::Queued {
                path: path.clone(),
                to: *to,
            })
            .collect();
        let bytes = actions
            .pull
            .iter()
            .chain(&actions.push)
            .map(|(_, v)| v.len)
            .sum();
        options.notify(Progress::Planned {
            to_windows: actions.pull.len(),
            to_wsl: actions.push.len(),
            bytes,
        });

        if options.dry_run {
            self.finish_empty()?;
            planned(&actions, &mut report);
            self.forget(&actions.conflicts);
            self.saved = saved;
            report.elapsed = started.elapsed();
            return Ok(report);
        }
        let (Some(meta), Some((windows_id, wsl_id))) = (meta, ids) else {
            return Err(io::Error::other("tree identities are missing"));
        };
        // With limits, the copies that replace a file (moved aside before it lands) go
        // first and are paid for now, before the intent: no sleep may keep a path empty
        // longer (ADR 0023).
        let mut actions = actions;
        let pacing = match &options.pacer {
            Some(pacer) => {
                let urgent = order_copies(&mut actions, &windows, &wsl, self.duplex);
                paced.settle();
                pacer.prepay(urgent.bytes, urgent.bytes);
                urgent.calm_from
            }
            None => (0, 0),
        };
        drop(paced);
        // The intent, flushed before any action on either side (SPEC §11, ADR 0016).
        let targets = if first {
            Vec::new()
        } else {
            journal::changes(agreed, &actions, &HashSet::new())
        };
        let (early, now) = Early::new(&actions, &targets);
        // A change that joins the held lot, or takes a new state there, gives the lot a new
        // id: the sequence number of this round's intent, written even if nothing else
        // changes.
        let decided = Decided::new(scope, only, scan_skipped.iter().map(String::as_str));
        let held = held_round(self.decisions.held.as_ref(), &actions, &decided);
        let lot = match &mut self.store {
            Some(store) if !actions.is_empty() || held.change == HeldChange::New => {
                let intent = Intent {
                    first,
                    mass_approved: actions.mass_approved,
                    summary: Summary::of(&actions),
                    targets,
                };
                match store.begin(saved.as_ref(), intent, &now) {
                    Ok(lot) => Some(lot),
                    Err(e) => {
                        // Nothing may change before the intent is on disk.
                        self.finish_empty()?;
                        self.saved = saved;
                        return Err(io::Error::new(
                            e.kind(),
                            format!("the intent of this sync could not be saved: {e}"),
                        ));
                    }
                }
            }
            _ => None,
        };
        report.lot = lot;
        let recorder = match (&mut self.store, lot) {
            (Some(store), Some(lot)) if !first => Some(Recorder {
                store: Mutex::new(store),
                lot,
                early: Mutex::new(early),
                pending: Mutex::new(Vec::new()),
                copying: Mutex::new(true),
                wake: Condvar::new(),
                interval: PROGRESS_INTERVAL,
            }),
            _ => None,
        };
        if inputs.allow_mass_delete && actions.mass_approved {
            // A one-round `--allow-mass-delete` is used up once a plan that needed it (past
            // the threshold, or applying a change of the held lot) starts to apply,
            // even if the round then fails: a peer that breaks every round must not keep it
            // for the changes made since (ADR 0021).
            options.mass_round_done();
        }
        let done = execute(
            &self.tree,
            &mut self.reader,
            &self.writer,
            &self.cache,
            self.duplex,
            &actions,
            &meta,
            &options,
            recorder.as_ref(),
            pacing,
        )?;
        for ((path, _), outcome) in actions.push.iter().zip(&done.copied[1]) {
            if matches!(outcome, Some((SkipReason::Changed, _))) {
                // The file no longer matched its hash: it changed during the copy, or the
                // cached hash is stale. Hash it again next time.
                self.cache.forget(path);
            }
        }
        // A path a scan could not read keeps its agreed entry (added after `settle`, which
        // needs the action failures alone).
        let unreadable: Vec<String> = report.skipped.iter().map(|s| s.path.clone()).collect();
        let mut failed: HashSet<String> = HashSet::new();
        settle(&actions, &done, &mut report, &mut failed);
        failed.extend(unreadable);
        for c in report.copied.iter().filter(|c| c.to == Side::Wsl) {
            options.notify(Progress::Copied {
                path: &c.path,
                to: Side::Wsl,
                bytes: c.bytes,
            });
        }
        // A conflict found with a cached hash is confirmed with a fresh one next time.
        self.forget(&actions.conflicts);

        let entries = match &self.store {
            Some(_) => journal::changes(agreed, &actions, &failed),
            None => Vec::new(),
        };
        // Updated in place: copying the state of a large tree takes longer than a round.
        let next = Saved {
            agreed: next_agreed(saved.take().map(|s| s.agreed), &actions, &failed),
            windows_id,
            wsl_id,
        };
        if let Some(store) = &mut self.store {
            // If this fails, the intent and the progress stay on disk: the next session
            // recovers from them (safe, only less informed), and this one writes a
            // snapshot at its next write.
            if let Err(e) = store.commit(first, lot, closes, &entries, &next) {
                trace!("controller", "state not saved: {e}");
            }
        }
        self.saved = Some(next);
        self.record_decisions(&decided, &rules, &actions, &held, lot, &mut report);
        if let Some(file) = &self.state_file {
            log_conflicts(file, &rules, &actions, &report, [&windows, &wsl]);
        }
        if prune.is_some() {
            match meta.prune_trash(
                SystemTime::now(),
                options.trash_max_age,
                options.trash_max_bytes,
            ) {
                Ok(stats) => trace!("controller", "trash pruned: {stats:?}"),
                Err(e) => trace!("controller", "trash not pruned: {e}"),
            }
        }
        trace!(
            "controller",
            "round done: {} copied, {} deleted, {} resolved, {} skipped; paced {:?} in all",
            report.copied.len(),
            report.deleted.len(),
            report.resolved.len(),
            report.skipped.len(),
            options.pacer.as_ref().map(|p| p.slept())
        );
        report.elapsed = started.elapsed();
        Ok(report)
    }

    /// Keeps what waits for the user up to date after a round that ran (not a dry run):
    /// the held lot (a new one, the same, or none after a full round that held nothing)
    /// and the frozen conflicts of the paths the round decided; rewrites the decisions
    /// file when they changed. Names the held lot in the report.
    fn record_decisions(
        &mut self,
        decided: &Decided<'_>,
        rules: &Rules,
        actions: &crate::reconcile::Actions,
        held: &HeldRound,
        lot: Option<u64>,
        report: &mut SyncReport,
    ) {
        let created = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        // Without a journal lot (no state folder), ids continue after every id issued,
        // those of a store this session used before included: never backwards.
        let issued = self.decisions.last_lot;
        let memory_lots = &mut self.memory_lots;
        let new_id = || {
            lot.unwrap_or_else(|| {
                *memory_lots = (*memory_lots).max(issued) + 1;
                *memory_lots
            })
        };
        let changed = self
            .decisions
            .record_round(rules, actions, held, new_id, created, decided)
            || self.decisions_dirty;
        if changed {
            self.decisions_dirty = match &mut self.store {
                Some(store) => match store.save_decisions(&self.decisions) {
                    Ok(()) => false,
                    Err(e) => {
                        trace!("controller", "decisions not saved: {e}");
                        true
                    }
                },
                None => false,
            };
        }
        if !actions.held.is_empty()
            && let Some(lot) = &self.decisions.held
        {
            report.held_lot = Some(lot.id);
            let hint = format!("; approve them with `jumelle approve {}`", lot.id);
            for s in &mut report.skipped {
                if matches!(
                    s.reason,
                    SkipReason::MassDeletion | SkipReason::MassOverwrite
                ) {
                    s.detail.push_str(&hint);
                }
            }
        }
    }

    fn forget(&mut self, paths: &[String]) {
        for path in paths {
            self.cache.forget(path);
        }
    }

    /// Opens the Windows folder's metadata folder and reads its tree identity, creating it
    /// on a first sync. A dry run creates nothing. With `store-dir`, the external store
    /// (ADR 0022): see [`external::open`].
    fn local_identity(
        &mut self,
        first: bool,
        dry_run: bool,
    ) -> io::Result<(Option<Meta>, Option<TreeId>)> {
        self.check_store_record()?;
        if let Some(ext) = self.external.clone() {
            let ask = external::Ask {
                first,
                dry_run,
                may_migrate: self.lock.is_some(),
                reset: self.options.reset_state,
            };
            let record = self.state_file.as_deref().map(store_record_file);
            let wanted = StoreRecord {
                base: ext.base.clone(),
                root: Some(self.root.clone()),
            };
            let recorded = &mut self.recorded_store;
            let mut note_store = || match &record {
                Some(file) if recorded.as_ref() != Some(&wanted) => {
                    write_store_record(file, Some(&wanted))?;
                    *recorded = Some(wanted.clone());
                    Ok(())
                }
                _ => Ok(()),
            };
            // Another pair's store in the same store-dir whose record names this folder.
            let (state_file, root) = (&self.state_file, &self.root);
            let same_folder = |name: &str| {
                state_file.as_deref().is_some_and(|file| {
                    let other = file.with_file_name(format!("{name}.state"));
                    (read_store_record(&other).and_then(|r| r.root))
                        .is_some_and(|other| same_path(&other, root))
                })
            };
            let opened = external::open(
                &self.tree,
                &self.root,
                &ext,
                ask,
                &mut note_store,
                &same_folder,
            )?;
            if !dry_run {
                note_store()?;
            }
            if let Some(note) = &opened.note {
                trace!("controller", "Windows store: {note}");
            }
            return Ok((opened.meta, opened.id));
        }
        if !dry_run
            && self.recorded_store.is_some()
            && let Some(file) = self.state_file.as_deref().map(store_record_file)
        {
            // Back to `.jumelle` in the folder (allowed only after `--reset-state`, or with
            // the old store gone): the record is out of date.
            write_store_record(&file, None)?;
            self.recorded_store = None;
        }
        let context =
            |e: io::Error| io::Error::new(e.kind(), format!("Windows folder: {META_DIR}: {e}"));
        if dry_run {
            return Ok((None, Meta::peek_identity(&self.tree).map_err(context)?));
        }
        let meta = Meta::open(&self.tree).map_err(context)?;
        let id = if first {
            Some(meta.create_identity().map_err(context)?)
        } else {
            meta.identity().map_err(context)?
        };
        Ok((Some(meta), id))
    }

    /// Where the WSL side's tree identity is, for messages.
    fn wsl_marker(&self) -> String {
        match &self.options.wsl_store {
            None => format!("{META_DIR}/id"),
            Some(dir) => {
                let name = External::new(PathBuf::new(), &self.state_key).name;
                format!("{}/{name}/id", dir.trim_end_matches('/'))
            }
        }
    }

    /// Where the Windows side's tree identity is, for messages.
    fn windows_marker(&self) -> String {
        match &self.external {
            None => format!("{META_DIR}/id"),
            Some(ext) => ext.folder().join("id").display().to_string(),
        }
    }

    /// Refuses a run whose `store-dir` differs from the one this pair's state recorded
    /// (`<pair>.store`) while that store still exists: switching the option off or moving
    /// it is never guessed (ADR 0022). `--reset-state` goes ahead (the old store and its
    /// kept versions are left where they are).
    fn check_store_record(&self) -> io::Result<()> {
        let Some(recorded) = self.recorded_store.as_ref().map(|r| &r.base) else {
            return Ok(());
        };
        if self.options.reset_state {
            return Ok(());
        }
        let now = self.external.as_ref().map(|e| e.base.as_path());
        if now.is_some_and(|now| same_path(now, recorded)) {
            return Ok(());
        }
        let old = External::new(recorded.clone(), &self.state_key);
        if !external::holds_anything(&old.folder()) {
            // Moved or deleted since, or emptied (its content moved): nothing to point at.
            return Ok(());
        }
        let folder = old.folder();
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            match now {
                None => format!(
                    "the tree identity and kept versions of the Windows folder are in {} \
                     (store-dir was {}), but store-dir is not set now. Set store-dir back, or \
                     move the folder {} itself to {} (a rename, on the same drive), or run \
                     again with --reset-state (a first sync, which deletes nothing; the kept \
                     versions stay in {}). Nothing was changed",
                    folder.display(),
                    recorded.display(),
                    folder.display(),
                    self.root.join(META_DIR).display(),
                    folder.display()
                ),
                Some(now) => format!(
                    "store-dir changed from {} to {}: the tree identity and kept versions of \
                     the Windows folder are in {}. Move that folder to {} (same drive), or set \
                     store-dir back, or run again with --reset-state (a first sync, which \
                     deletes nothing; the kept versions stay in {}). Nothing was changed",
                    recorded.display(),
                    now.display(),
                    folder.display(),
                    External::new(now.to_path_buf(), &self.state_key)
                        .folder()
                        .display(),
                    folder.display()
                ),
            },
        ))
    }

    /// With `store-dir`, refuses a round after which the Windows folder would hold no
    /// synced file while the agreed state lists files (ADR 0022): emptying a folder keeps
    /// its NTFS identity, so the binding alone would read it as "everything was deleted",
    /// and the mass-change guard does not hold back the deletions of a small tree.
    /// (Without `store-dir`, a wiped folder loses its `.jumelle/id` and the identity
    /// check refuses it.) The files counted: those the scan found, plus, in a round
    /// limited to a scope, the agreed files outside it that are still on disk (looked up
    /// until one is found, so a folder wiped one subfolder at a time is refused too);
    /// agreed files excluded now do not count. Empty folders left behind count as nothing. A scan that
    /// could not read something proceeds (it holds those paths at their agreed state).
    /// So does a round where WSL holds none of the agreed files either: both sides were
    /// emptied (the remedy the refusal names), so the round only records it.
    fn check_not_emptied(
        &self,
        saved: Option<&Saved>,
        scanned: &Manifest,
        wsl: &Manifest,
        unreadable: bool,
        scope: Option<&Scope>,
        ignore: Option<&ignore::gitignore::Gitignore>,
    ) -> io::Result<()> {
        let Some(saved) = saved else {
            return Ok(());
        };
        if self.external.is_none() || unreadable || !scanned.is_empty() {
            return Ok(());
        }
        let synced =
            |path: &&String| !ignore.is_some_and(|gi| crate::scope::is_ignored(gi, path, false));
        let outside = |path: &String| scope.is_some_and(|s| !s.covers(path));
        let (count, in_wsl) = (saved.agreed.files.keys().filter(synced))
            .fold((0, 0), |(n, w), p| {
                (n + 1, w + usize::from(wsl.contains_key(p)))
            });
        if count == 0 || in_wsl == 0 {
            return Ok(());
        }
        let mut elsewhere = (saved.agreed.files.keys().filter(synced)).filter(|p| outside(p));
        if elsewhere.any(|p| self.still_on_windows(p)) {
            return Ok(());
        }
        let copy_back = match self.options.direction {
            Direction::Both | Direction::ToWindows => "",
            _ => " in two-way mode (this mode copies nothing to Windows)",
        };
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the Windows folder {} holds no synced file, but {count} file(s) were in sync \
                 at the last sync, {in_wsl} of them still in WSL: an emptied folder is not \
                 treated as deleting everything, and nothing was changed. If you emptied it \
                 on purpose, delete the files in WSL instead (the next round then records \
                 that both sides are empty), or run again with --reset-state{copy_back} to \
                 copy the WSL files back (a first sync, which deletes nothing; for a session the daemon \
                 runs: `jumelle run <session> --take-over --reset-state`)",
                self.root.display(),
            ),
        ))
    }

    /// The same refusal for a WSL folder whose store is outside it (`wsl-store-dir`,
    /// ADR 0027): emptied, it keeps its identity, and only the peer can tell
    /// ([`Identity::Hollow`], also in a round limited to a scope). A round where Windows
    /// holds none of the agreed files either goes through and records it.
    fn check_wsl_not_emptied(
        &self,
        saved: Option<&Saved>,
        remote: &Remote,
        windows: &Manifest,
        scope: Option<&Scope>,
        ignore: Option<&ignore::gitignore::Gitignore>,
    ) -> io::Result<()> {
        let (Some(saved), Identity::Hollow(_)) = (saved, &remote.identity) else {
            return Ok(());
        };
        // Files that came back since the peer looked, or that it could not read.
        if !remote.files.is_empty() || !remote.skipped.is_empty() {
            return Ok(());
        }
        let synced: Vec<&String> = (saved.agreed.files.keys())
            .filter(|p| !ignore.is_some_and(|gi| crate::scope::is_ignored(gi, p, false)))
            .collect();
        let outside = |path: &str| scope.is_some_and(|s| !s.covers(path));
        let on_windows = synced
            .iter()
            .any(|p| windows.contains_key(*p) || (outside(p.as_str()) && self.still_on_windows(p)));
        // Looking files up opened folders: none stays open (see the scan).
        self.tree.reset();
        if !on_windows {
            return Ok(());
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the WSL folder holds no synced file, but {} file(s) were in sync at the last \
                 sync: an emptied folder is not treated as deleting everything, and nothing was \
                 changed. If you emptied it on purpose, delete the files on Windows instead (the \
                 next round then records that both sides are empty), or run again with \
                 --reset-state to copy the Windows files back (a first sync, which deletes \
                 nothing; for a session the daemon runs: `jumelle run <session> --take-over \
                 --reset-state`)",
                synced.len(),
            ),
        ))
    }

    /// False only when the agreed file `path` is known to be gone from Windows (nothing
    /// there, or a folder). What cannot be looked up counts as present, as an unreadable
    /// entry does in a full scan. Links are not followed.
    fn still_on_windows(&self, path: &str) -> bool {
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let found = (self.tree.dir(parent, false)).and_then(|dir| dir.symlink_metadata(name));
        match found {
            Ok(m) => crate::tree::kind(&m) != crate::tree::Kind::Dir,
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        }
    }

    /// Ends a round that applies nothing (a dry run, or a round refused after the scans):
    /// the peer gets empty lists and answers with empty outcomes.
    fn finish_empty(&mut self) -> io::Result<()> {
        self.writer.list::<WireDisplace>(&[])?;
        self.writer.list::<WireMove>(&[])?;
        self.writer.list::<String>(&[])?;
        self.writer.list::<String>(&[])?;
        self.writer.list::<Entry>(&[])?;
        self.writer.list::<Entry>(&[])?;
        self.reader.list::<DisplaceOutcome>(0)?;
        self.reader.list::<MoveOutcome>(0)?;
        for _ in 0..3 {
            self.reader.list::<Failure>(0)?;
        }
        Ok(())
    }
}

/// Sends the plan, applies the Windows steps while the peer applies the WSL ones,
/// transfers the files both ways, and collects one outcome per action.
#[allow(clippy::too_many_arguments)]
fn execute(
    tree: &Tree,
    reader: &mut FrameReader,
    writer: &SharedWriter,
    cache: &HashCache,
    duplex: Duplex,
    actions: &crate::reconcile::Actions,
    meta: &Meta,
    options: &SyncOptions,
    recorder: Option<&Recorder>,
    (pull_calm, push_calm): (usize, usize),
) -> io::Result<Done> {
    let pacer = options.pacer.as_deref();
    // A sleeping copy keeps no Windows folder locked but the one of the file it is on
    // (ADR 0023): the cached handles are dropped, and resolved again when needed.
    let release = || tree.reset();
    let pull_pacing = Pacing {
        pacer,
        calm_from: pull_calm,
        release: Some(&release),
    };
    let push_pacing = Pacing {
        pacer,
        calm_from: push_calm,
        release: Some(&release),
    };
    let displace: Vec<WireDisplace> = actions
        .displace_wsl
        .iter()
        .map(|d| (d.path.clone(), d.expected, d.store))
        .collect();
    let moves: Vec<WireMove> = actions
        .move_wsl
        .iter()
        .map(|m| (m.from.clone(), m.to.clone(), m.expected))
        .collect();
    writer.list(&displace)?;
    writer.list(&moves)?;
    writer.list(&actions.rmdir_wsl)?;
    writer.list(&actions.mkdir_wsl)?;
    writer.list(&actions.pull)?;
    writer.list(&actions.push)?;
    trace!(
        "controller",
        "sent lists: displace {}, move {}, rmdir {}, mkdir {}, pull {}, push {}",
        displace.len(),
        moves.len(),
        actions.rmdir_wsl.len(),
        actions.mkdir_wsl.len(),
        actions.pull.len(),
        actions.push.len()
    );
    let incoming = actions
        .pull
        .iter()
        .map(|(p, v)| Ok((parse(p)?, *v)))
        .collect::<io::Result<Vec<_>>>()?;
    let outgoing = actions
        .push
        .iter()
        .map(|(p, v)| Ok((parse(p)?, *v)))
        .collect::<io::Result<Vec<_>>>()?;
    let plan = LocalPlan {
        displace: &actions.displace_windows,
        moves: &actions.move_windows,
        rmdir: &actions.rmdir_windows,
        mkdir: &actions.mkdir_windows,
    };

    let reader = &mut *reader;
    let (applied, pulled) = std::thread::scope(|s| -> io::Result<(Applied, Vec<Outcome>)> {
        let sender = s.spawn(|| match duplex {
            Duplex::Full => send_files(tree, &outgoing, writer, options.workers, push_pacing),
            Duplex::Half => Ok(()),
        });
        // Copies to Windows are journaled at least every `PROGRESS_INTERVAL` too, so that
        // a long copy does not hold back the entries of the files published before it.
        // Stopped however this closure ends (an error, a panic), before the scope joins.
        let _ticker = recorder.filter(|_| !incoming.is_empty()).map(|r| {
            s.spawn(move || r.tick());
            StopTicker(r)
        });
        // The Windows steps come before the files from WSL, which may land where a
        // file was just moved aside or a folder removed.
        let stamp = |path: &str| cache.stamp(path);
        let result = apply(
            tree,
            meta,
            &plan,
            &stamp,
            options.workers,
            SystemTime::now(),
        )
        .and_then(|applied| {
            if let Some(r) = recorder {
                let entries = (r.early.lock().unwrap_or_else(|e| e.into_inner()))
                    .after_apply(actions, &applied);
                r.record(&entries);
            }
            tree.reset();
            let received = receive_files(
                tree,
                &incoming,
                reader,
                options.durability,
                options.workers,
                pull_pacing,
                &|i| {
                    let (path, version) = &actions.pull[i];
                    if let Some(r) = recorder {
                        r.pulled(path);
                    }
                    options.notify(Progress::Copied {
                        path,
                        to: Side::Windows,
                        bytes: version.len,
                    });
                },
            );
            if let Some(r) = recorder {
                r.stop();
                r.flush();
            }
            trace!(
                "controller",
                "receive done: {:?}",
                received.as_ref().map(|_| ())
            );
            received.map(|r| (applied, r))
        });
        let sent = sender
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("sender thread panicked")));
        trace!("controller", "send done: {sent:?}");
        // Nor while the peer flushes its files.
        tree.reset();
        result.and_then(|r| sent.map(|()| r))
    })?;
    if duplex == Duplex::Half {
        send_files(tree, &outgoing, writer, options.workers, push_pacing)?;
        tree.reset();
        trace!("controller", "half-duplex send done");
    }
    let displaced: Vec<DisplaceOutcome> = reader.list(displace.len())?;
    let moved: Vec<MoveOutcome> = reader.list(moves.len())?;
    let rmdir: Vec<Failure> = reader.list(actions.rmdir_wsl.len())?;
    let mkdir: Vec<Failure> = reader.list(actions.mkdir_wsl.len())?;
    let pushed: Vec<Failure> = reader.list(actions.push.len())?;
    trace!(
        "controller",
        "peer outcomes: {} displacements, {} moves, {} folder failures, {} copy failures",
        displaced.len(),
        moved.len(),
        rmdir.len() + mkdir.len(),
        pushed.len()
    );
    Ok(Done {
        displaced: [
            applied.displaced,
            peer_displaced(displaced, &actions.displace_wsl)?,
        ],
        moved: [applied.moved, peer_moved(moved, moves.len())?],
        rmdir: [
            applied.rmdir,
            peer_failures(rmdir, actions.rmdir_wsl.len())?,
        ],
        mkdir: [
            applied.mkdir,
            peer_failures(mkdir, actions.mkdir_wsl.len())?,
        ],
        copied: [pulled, peer_failures(pushed, actions.push.len())?],
    })
}

/// What [`order_copies`] found: the bytes of the urgent copies, and where each direction's
/// calm copies start (pulls, pushes).
struct Urgent {
    bytes: u64,
    calm_from: (usize, usize),
}

/// Orders the copies of a paced round (ADR 0023): first those that replace something
/// on their destination (a file or folder there is moved aside or removed before the copy
/// lands, so the path stays empty until it does), then the others, each group smallest
/// first, so small edits land early during a large copy. The replacing copies run urgent:
/// never slept on, paid before the intent. Over a half-duplex stream the pulls run before
/// any push, so while a push replaces something every pull is urgent too.
fn order_copies(
    actions: &mut crate::reconcile::Actions,
    windows: &View,
    wsl: &View,
    duplex: Duplex,
) -> Urgent {
    let replaces =
        |side: &View, path: &str| side.files.contains_key(path) || side.dirs.contains(path);
    let sort = |list: &mut Vec<Entry>, side: &View| -> usize {
        list.sort_by(|(a, va), (b, vb)| {
            (!replaces(side, a), va.len, a).cmp(&(!replaces(side, b), vb.len, b))
        });
        list.iter().take_while(|(p, _)| replaces(side, p)).count()
    };
    let pull_urgent = sort(&mut actions.pull, windows);
    let push_urgent = sort(&mut actions.push, wsl);
    let pull_calm = if duplex == Duplex::Half && push_urgent > 0 {
        actions.pull.len()
    } else {
        pull_urgent
    };
    let bytes = actions.pull[..pull_calm]
        .iter()
        .chain(&actions.push[..push_urgent])
        .map(|(_, v)| v.len)
        .sum();
    Urgent {
        bytes,
        calm_from: (pull_calm, push_urgent),
    }
}

/// How often, at least, the entries of files published on Windows are journaled while
/// some wait (besides every [`PROGRESS_BATCH`] files).
const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);

/// Journals the targets of a round that become true on the Windows side while it runs
/// (ADR 0016): after the Windows steps, then per copy to Windows, in batches of
/// [`PROGRESS_BATCH`] or every [`PROGRESS_INTERVAL`]. Not flushed to disk, and a failure
/// only leaves the next round less informed.
struct Recorder<'a> {
    store: Mutex<&'a mut StateStore<FileDisk>>,
    lot: u64,
    early: Mutex<Early>,
    /// Entries of published copies, not written yet.
    pending: Mutex<Vec<Change>>,
    /// The copies to Windows are still running: [`tick`](Self::tick) goes on.
    copying: Mutex<bool>,
    wake: Condvar,
    interval: Duration,
}

/// Stops a recorder's [`tick`](Recorder::tick) when dropped.
struct StopTicker<'r, 'a>(&'r Recorder<'a>);

impl Drop for StopTicker<'_, '_> {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl Recorder<'_> {
    /// Writes what waits every `interval`, or as soon as a batch is full, until
    /// [`stop`](Self::stop).
    fn tick(&self) {
        let mut copying = self.copying.lock().unwrap_or_else(|e| e.into_inner());
        while *copying {
            // A batch filled while this thread was writing: no wait. Checked with `copying`
            // held, which `pulled` takes to wake it, so no wake-up is lost.
            let full =
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).len() >= PROGRESS_BATCH;
            if !full {
                copying = match self.wake.wait_timeout(copying, self.interval) {
                    Ok((guard, _)) => guard,
                    Err(e) => e.into_inner().0,
                };
            }
            if *copying {
                drop(copying);
                self.flush();
                copying = self.copying.lock().unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    fn stop(&self) {
        *self.copying.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.wake.notify_all();
    }

    fn record(&self, entries: &[Change]) {
        if entries.is_empty() {
            return;
        }
        let mut store = self.store.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(e) = store.progress(self.lot, entries) {
            trace!("controller", "progress not journaled: {e}");
        }
    }

    fn pulled(&self, path: &str) {
        let entry = (self.early.lock().unwrap_or_else(|e| e.into_inner())).after_pull(path);
        let Some(entry) = entry else {
            return;
        };
        let full = {
            let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.push(entry);
            pending.len() >= PROGRESS_BATCH
        };
        // Called from the copy threads, which may be calm and lowered (ADR 0023): they never
        // write the journal nor wait for its lock. The ticker, at normal priority, does.
        if full {
            let _copying = self.copying.lock().unwrap_or_else(|e| e.into_inner());
            self.wake.notify_all();
        }
    }

    fn flush(&self) {
        let batch = std::mem::take(&mut *self.pending.lock().unwrap_or_else(|e| e.into_inner()));
        self.record(&batch);
    }
}

#[cfg(test)]
mod recorder_tests {
    use super::*;
    use crate::{
        journal::Intent,
        reconcile::{Actions, Entry},
        tree::Version,
    };

    /// A pending entry is written by the timer, without waiting for a batch or the end
    /// of the copies.
    #[test]
    fn published_copies_are_journaled_on_a_timer() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = state_file(tmp.path(), b"pair");
        let (mut store, _) = StateStore::open(FileDisk::new(&file))?;
        let base = Saved {
            agreed: Default::default(),
            windows_id: [1; 16],
            wsl_id: [2; 16],
        };
        store.commit(true, None, 0, &[], &base)?;
        let v = Version {
            len: 1,
            hash: [7; 32],
        };
        let mut actions = Actions::default();
        actions.pull = vec![("a".to_owned(), v), ("b".to_owned(), v)];
        let targets = vec![
            ("a".to_owned(), Some(Entry::File(v))),
            ("b".to_owned(), Some(Entry::File(v))),
        ];
        let (early, _) = Early::new(&actions, &targets);
        let intent = Intent {
            targets,
            ..Intent::default()
        };
        let lot = store.begin(Some(&base), intent, &[])?;
        let recorder = Recorder {
            store: Mutex::new(&mut store),
            lot,
            early: Mutex::new(early),
            pending: Mutex::new(Vec::new()),
            copying: Mutex::new(true),
            wake: Condvar::new(),
            interval: Duration::from_millis(5),
        };
        let read = || -> io::Result<_> {
            let (_, loaded) = StateStore::open(FileDisk::new(&file))?;
            Ok(loaded.saved.map(|s| s.agreed.files.len()))
        };
        std::thread::scope(|s| -> io::Result<()> {
            s.spawn(|| recorder.tick());
            recorder.pulled("a");
            let started = Instant::now();
            while read()? != Some(1) {
                assert!(started.elapsed() < Duration::from_secs(10), "never written");
                std::thread::sleep(Duration::from_millis(1));
            }
            recorder.stop();
            Ok(())
        })?;
        // After `stop` the timer writes nothing more; `flush` writes the rest.
        recorder.pulled("b");
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(read()?, Some(1));
        recorder.flush();
        assert_eq!(read()?, Some(2));
        Ok(())
    }

    /// The copy threads (calm, at low priority with `priority = "low"`) never write the
    /// journal nor wait for its lock, even when a whole batch is pending: the ticker writes
    /// (ADR 0023, no priority inversion).
    #[test]
    fn copy_threads_never_take_the_journal() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = state_file(tmp.path(), b"pair");
        let (mut store, _) = StateStore::open(FileDisk::new(&file))?;
        let base = Saved {
            agreed: Default::default(),
            windows_id: [1; 16],
            wsl_id: [2; 16],
        };
        store.commit(true, None, 0, &[], &base)?;
        let v = Version {
            len: 1,
            hash: [7; 32],
        };
        let names: Vec<String> = (0..PROGRESS_BATCH * 2).map(|i| format!("f{i}")).collect();
        let mut actions = Actions::default();
        actions.pull = names.iter().map(|n| (n.clone(), v)).collect();
        let targets: Vec<_> = names
            .iter()
            .map(|n| (n.clone(), Some(Entry::File(v))))
            .collect();
        let (early, _) = Early::new(&actions, &targets);
        let intent = Intent {
            targets,
            ..Intent::default()
        };
        let lot = store.begin(Some(&base), intent, &[])?;
        let recorder = Recorder {
            store: Mutex::new(&mut store),
            lot,
            early: Mutex::new(early),
            pending: Mutex::new(Vec::new()),
            copying: Mutex::new(true),
            wake: Condvar::new(),
            interval: Duration::from_secs(3600),
        };
        std::thread::scope(|s| {
            let held = recorder.store.lock().unwrap_or_else(|e| e.into_inner());
            let copier = s.spawn(|| {
                for n in &names {
                    recorder.pulled(n);
                }
            });
            let started = Instant::now();
            while !copier.is_finished() {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "a copy thread waits for the journal"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            drop(held);
        });
        // A full batch wakes the ticker, which writes it at once (the interval is an hour).
        let read = || -> io::Result<_> {
            let (_, loaded) = StateStore::open(FileDisk::new(&file))?;
            Ok(loaded.saved.map(|s| s.agreed.files.len()).unwrap_or(0))
        };
        std::thread::scope(|s| -> io::Result<()> {
            s.spawn(|| recorder.tick());
            let started = Instant::now();
            while read()? < PROGRESS_BATCH {
                assert!(
                    started.elapsed() < Duration::from_secs(10),
                    "batch not written"
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            recorder.stop();
            Ok(())
        })?;
        Ok(())
    }
}

/// Checks the peer's list of kept versions (it is untrusted): valid batch names, valid
/// tree paths, only below `prefix`, no duplicates.
pub(crate) fn peer_kept(listed: Vec<WireKept>, prefix: Option<&str>) -> io::Result<Vec<Preserved>> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(listed.len());
    for (store, batch, path, size) in listed {
        if store::parse_batch_name(&batch).is_none() {
            return Err(invalid(format!(
                "peer listed a bad batch name {:?}",
                printable(&batch)
            )));
        }
        parse(&path)?;
        if let Some(p) = prefix
            && path != p
            && !path.starts_with(&format!("{p}/"))
        {
            return Err(invalid(format!(
                "peer listed {:?} outside {p:?}",
                printable(&path)
            )));
        }
        let item = preserved(Side::Wsl, store.into(), batch, path, size);
        if !seen.insert(item.id.clone()) {
            return Err(invalid("peer listed a kept version twice"));
        }
        out.push(item);
    }
    Ok(out)
}

fn preserved(
    side: Side,
    store: PreservedStore,
    batch: String,
    path: String,
    size: u64,
) -> Preserved {
    Preserved {
        side,
        id: PreservedId { store, batch, path },
        size,
    }
}

impl From<Bin> for PreservedStore {
    fn from(bin: Bin) -> Self {
        match bin {
            Bin::Trash => Self::Trash,
            Bin::Conflicts => Self::Conflicts,
        }
    }
}

impl From<Store> for PreservedStore {
    fn from(store: Store) -> Self {
        match store {
            Store::Trash => Self::Trash,
            Store::Conflicts => Self::Conflicts,
        }
    }
}

/// A round that does more than a sync: approve a held lot, or resolve one frozen path by
/// keeping one side's version.
#[derive(Default, Clone, Copy)]
struct Special<'a> {
    approve: Option<&'a HeldLotRecord>,
    resolve: Option<(&'a FrozenRecord, Side)>,
}

/// Appends one line per conflict the round resolved to `<pair>.conflicts.jsonl`, next to
/// the agreed state (SPEC §4.3: the conflicts store records path, hash, side, time and the
/// rule that decided). Written by the controller only, never read back; a failure is
/// traced and costs nothing but the record. Rotated by size like `events.jsonl`
/// ([`CONFLICTS_LOG`]: `<pair>.conflicts.1.jsonl`... the oldest deleted).
fn log_conflicts(
    state: &Path,
    rules: &Rules,
    actions: &crate::reconcile::Actions,
    report: &SyncReport,
    views: [&View; 2],
) {
    if report.resolved.is_empty() {
        return;
    }
    let lines = conflict_lines(&utc_stamp(SystemTime::now()), rules, actions, report, views);
    let path = state.with_extension("conflicts.jsonl");
    let mut log = crate::status::eventlog::EventLog::new(path, CONFLICTS_LOG);
    if let Err(e) = log.append(&lines) {
        trace!("controller", "conflicts log {}: {e}", log.path().display());
    }
}

/// Rotation of `<pair>.conflicts.jsonl`: above 4 MiB (several thousand decisions), three
/// older files are kept.
const CONFLICTS_LOG: crate::status::EventLogOptions = crate::status::EventLogOptions {
    max_bytes: 4 << 20,
    keep: 3,
};

/// One record of `<pair>.conflicts.jsonl`, fields in this order.
#[derive(serde::Serialize)]
struct ConflictLine<'a> {
    version: u32,
    time: &'a str,
    path: &'a str,
    side: Side,
    kept: &'a str,
    size: u64,
    hash: String,
    winner: Side,
    winner_hash: Option<String>,
    rule: Option<String>,
}

/// The lines of [`log_conflicts`], each newline-terminated, with the escaping of
/// `status.json`. Linear in the number of conflicts: the displaced versions and the
/// deciding rules are looked up in maps built once.
fn conflict_lines(
    time: &str,
    rules: &Rules,
    actions: &crate::reconcile::Actions,
    report: &SyncReport,
    views: [&View; 2],
) -> Vec<Vec<u8>> {
    use std::collections::HashMap;
    fn by_path(list: &[crate::reconcile::Displace]) -> HashMap<&str, crate::tree::Version> {
        list.iter().map(|d| (d.path.as_str(), d.expected)).collect()
    }
    let displaced_windows = by_path(&actions.displace_windows);
    let displaced_wsl = by_path(&actions.displace_wsl);
    let decided: HashMap<&str, crate::conflict_rules::Rule> = (actions.decided.iter())
        .map(|(p, _, rule)| (p.as_str(), *rule))
        .collect();
    let hex = |h: &[u8; 32]| blake3::Hash::from_bytes(*h).to_hex().to_string();
    let mut lines = Vec::with_capacity(report.resolved.len());
    for r in &report.resolved {
        let (loser, displaced) = match r.winner {
            Side::Windows => (Side::Wsl, &displaced_wsl),
            Side::Wsl => (Side::Windows, &displaced_windows),
        };
        let Some(lost) = displaced.get(r.path.as_str()) else {
            continue;
        };
        let winner = views[usize::from(r.winner == Side::Wsl)]
            .files
            .get(&r.path)
            .map(|v| hex(&v.hash));
        let line = ConflictLine {
            version: 1,
            time,
            path: &r.path,
            side: loser,
            kept: &r.kept,
            size: lost.len,
            hash: hex(&lost.hash),
            winner: r.winner,
            winner_hash: winner,
            rule: decided.get(r.path.as_str()).map(|rule| rules.label(*rule)),
        };
        let mut bytes = crate::status::to_safe_json_line(&line).into_bytes();
        bytes.push(b'\n');
        lines.push(bytes);
    }
    lines
}

/// What an idle session's listener reports.
pub(crate) enum IdleEvent {
    Hint(Pending),
    Failed(io::Error),
}

/// True if a folder listed by a targeted scan of `scope` may be there: inside the scope,
/// a folder the scan started from, or a folder above one.
fn dir_in_scope(scope: &Scope, dir: &str) -> bool {
    scope.covers(dir)
        || scope
            .items()
            .any(|(item, _)| item == dir || item.starts_with(&format!("{dir}/")))
}

/// Reads the peer's identity, manifest and skips, and checks them: the peer is untrusted.
pub(crate) fn receive_manifest(
    reader: &mut FrameReader,
    options: &SyncOptions,
    scope: Option<&Scope>,
) -> io::Result<Remote> {
    match reader.message::<Reply>()? {
        Reply::Ready => {}
        Reply::Refused(why) => {
            return Err(io::Error::other(format!(
                "the peer refused: {}",
                printable(&why)
            )));
        }
        Reply::Watching(_) => return Err(invalid("unexpected reply to a sync request")),
    }
    let identity: Identity = reader.message()?;
    let entries: Vec<Entry> = reader.list(options.max_entries)?;
    let mut files = Manifest::new();
    for (path, version) in entries {
        parse(&path)?;
        if scope.is_some_and(|scope| !scope.covers(&path)) {
            return Err(invalid(format!(
                "peer listed {path:?} outside the scanned scope"
            )));
        }
        if version.len > options.max_file_size {
            return Err(invalid(format!(
                "peer offered {path:?} above the size limit"
            )));
        }
        if files.insert(path, version).is_some() {
            return Err(invalid("peer listed a path twice"));
        }
    }
    let listed: Vec<String> = reader.list(options.max_entries.saturating_sub(files.len()))?;
    let mut dirs = BTreeSet::new();
    for dir in listed {
        parse(&dir)?;
        if scope.is_some_and(|scope| !dir_in_scope(scope, &dir)) {
            return Err(invalid(format!(
                "peer listed folder {dir:?} outside the scanned scope"
            )));
        }
        if files.contains_key(&dir) || !dirs.insert(dir) {
            return Err(invalid("peer listed a path twice"));
        }
    }
    // A folder above a listed entry exists, whatever the peer says.
    add_ancestors(&mut dirs, files.keys());
    if dirs.iter().any(|d| files.contains_key(d)) {
        return Err(invalid("peer listed a file below a file"));
    }
    // The peer reports its own skips; a lying peer could only hide paths from itself.
    let mut skipped: Vec<Skipped> = reader.list(options.max_entries)?;
    for s in &mut skipped {
        s.side = Side::Wsl;
    }
    Ok(Remote {
        identity,
        files,
        dirs,
        skipped,
    })
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing our end lets the peer finish its loop and exit on its own.
        self.writer.close();
        if let Some(link) = self.link.take() {
            link.shutdown();
        }
        // A watch reconnecting keeps the pair locked between its sessions.
        if let (Some(lock), Some(slot)) = (self.lock.take(), &self.options.lock_slot) {
            slot.keep(lock);
        }
    }
}

/// The absolute Windows folder and the key of its folder pair (`pair`: the Linux folder
/// and the distribution; `None` for a custom transport).
fn folder_key(local_root: &Path, pair: Option<(&str, &str)>) -> io::Result<(PathBuf, Vec<u8>)> {
    let root = std::path::absolute(local_root)?;
    let key = session_key(&root, pair);
    Ok((root, key))
}

/// The file that records a pair's `store-dir`: next to its state, `.store` extension.
fn store_record_file(state: &Path) -> PathBuf {
    state.with_extension("store")
}

/// First line of `<pair>.store`.
const STORE_RECORD: &str = "jumelle-store 1";

/// What `<pair>.store` records: the pair's `store-dir`, then the Windows folder it was
/// used for (absent from records written before the folder was recorded).
#[derive(Debug, Clone, PartialEq, Eq)]
struct StoreRecord {
    base: PathBuf,
    root: Option<PathBuf>,
}

/// The record next to the state file `state`, if any (a file that does not read as a
/// record counts as none; a third line that is not an absolute path, as no folder).
fn read_store_record(state: &Path) -> Option<StoreRecord> {
    let bytes = std::fs::read(store_record_file(state)).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let mut lines = text.lines();
    (lines.next()? == STORE_RECORD).then_some(())?;
    let base = PathBuf::from(lines.next()?);
    let root = lines.next().map(PathBuf::from).filter(|p| p.is_absolute());
    base.is_absolute().then_some(StoreRecord { base, root })
}

/// Writes the pair's record (written and flushed, then renamed over the old one), or
/// removes it (`None`).
fn write_store_record(file: &Path, record: Option<&StoreRecord>) -> io::Result<()> {
    match record {
        Some(record) => {
            let mut text = format!("{STORE_RECORD}\n{}\n", record.base.display());
            if let Some(root) = &record.root {
                text.push_str(&format!("{}\n", root.display()));
            }
            crate::state::replace_file(file, text.as_bytes())
        }
        None => match std::fs::remove_file(file) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// Two spellings of one absolute folder (Windows paths): the same real path when both
/// exist (8.3 names, `\\?\`, letter case and trailing separators resolved), otherwise
/// the same text once `\\?\` and trailing separators are dropped, ignoring case.
fn same_path(a: &Path, b: &Path) -> bool {
    if let (Ok(a), Ok(b)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return plain_path(&a) == plain_path(&b);
    }
    plain_path(a) == plain_path(b)
}

/// `path` as comparable text: no `\\?\` prefix, `\` separators, no trailing one,
/// lower case.
fn plain_path(path: &Path) -> String {
    let text = path.to_string_lossy().replace('/', "\\");
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    text.trim_end_matches('\\').to_lowercase()
}

/// What waits for the user on a folder pair, read from its saved state without connecting
/// and without the pair lock (the files are replaced atomically, so a running `watch` is
/// no obstacle). Nothing is written. Empty without [`SyncOptions::state_dir`].
pub(crate) fn saved_decisions(
    local_root: &Path,
    pair: Option<(&str, &str)>,
    options: &SyncOptions,
) -> io::Result<PendingDecisions> {
    let Some(dir) = options.state_dir.as_deref() else {
        return Ok(PendingDecisions::default());
    };
    let (_, key) = folder_key(local_root, pair)?;
    // What a session opening the pair would load: without a usable agreed state (a
    // damaged snapshot, an interrupted `--reset-state`), nothing held or frozen applies.
    // Reading only: opening the store and loading the decisions write nothing.
    let file = state_file(dir, &key);
    let (mut store, loaded) = StateStore::open(FileDisk::new(&file))?;
    let (decisions, _) = store.load_decisions(loaded.saved.is_some())?;
    let mut pending = PendingDecisions::from(&decisions);
    // Damage is not an error here (a session would start over the same way), but the
    // user should know the listing is empty for that reason.
    let decisions_file = crate::state::decisions_file(&file);
    pending.warning = if loaded.saved.is_none() && file.exists() {
        Some(format!(
            "the agreed state of this pair ({}) is damaged or not this pair's: no held \
             deletion or frozen conflict applies to it",
            file.display()
        ))
    } else if let Ok(bytes) = std::fs::read(&decisions_file)
        && matches!(Decisions::decode(&bytes), Ok(None))
    {
        Some(format!(
            "the decisions file of this pair ({}) is damaged: the held changes and frozen \
             conflicts it recorded cannot be listed",
            decisions_file.display()
        ))
    } else {
        None
    };
    Ok(pending)
}

/// The cache file of the Windows folder `root` inside `dir`: named after a hash of the
/// folder's absolute path, so each folder has its own.
fn cache_file(dir: &Path, root: &Path) -> PathBuf {
    let digest = blake3::hash(root.as_os_str().as_encoded_bytes());
    dir.join(format!("{}.hashcache", &digest.to_hex()[..32]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// Two pairs syncing one Windows folder to two WSL folders, with one `store-dir`. The
    /// second pair's first sync cannot tell a second pair from a pair whose Linux folder
    /// changed: refused, with advice right for both (never "rename the first pair's
    /// store", which would take it from that pair). As told, `--reset-state` gives it a
    /// store of its own (ADR 0022).
    #[cfg(windows)]
    #[test]
    fn two_pairs_of_one_windows_folder_each_keep_their_own_store() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (local, stores, state) = (
            tmp.path().join("w"),
            tmp.path().join("stores"),
            tmp.path().join("state"),
        );
        fs::create_dir_all(&local)?;
        let connect_with = |linux: &str, reset: bool| -> io::Result<Session> {
            let remote = tmp.path().join(linux);
            fs::create_dir_all(&remote)?;
            let (from_peer, to_controller) = io::pipe()?;
            let (from_controller, to_peer) = io::pipe()?;
            std::thread::spawn(move || crate::serve(&remote, from_controller, to_controller));
            let options = SyncOptions::default()
                .state_dir(Some(state.clone()))
                .hash_cache_dir(None)
                .windows_store(Some(stores.clone()))
                .reset_state(reset);
            let (input, output) = (Box::new(from_peer), Box::new(to_peer));
            Session::open(&local, input, output, options, None, Some((linux, "test")))
        };
        let connect = |linux: &str| connect_with(linux, false);
        fs::write(local.join("a"), "a")?;
        connect("one")?.sync()?;
        let first = fs::read_dir(&stores)?.next().unwrap()?.path();
        let e = connect("two")?.sync().unwrap_err().to_string();
        let advice = format!("that pair keeps {}", first.display());
        assert!(e.contains(&advice) && e.contains("--reset-state"), "{e}");
        assert_eq!(fs::read_dir(&stores)?.count(), 1, "nothing created");
        let r = connect_with("two", true)?.sync()?;
        assert!(r.is_converged() && r.deleted.is_empty(), "{r:?}");
        assert!(connect("two")?.sync()?.is_converged());
        let mut found: Vec<_> = fs::read_dir(&stores)?.map(|e| e.unwrap().path()).collect();
        found.sort();
        assert_eq!(found.len(), 2, "{found:?}");
        let ids: Vec<_> = found
            .iter()
            .map(|f| fs::read(f.join("id")).unwrap())
            .collect();
        assert_ne!(ids[0], ids[1], "each pair its own identity");
        // Each keeps its own versions.
        fs::write(tmp.path().join("one").join("a"), "one's edit")?;
        assert_eq!(connect("one")?.sync()?.to_windows, 1);
        assert!(connect("two")?.sync()?.is_converged());
        assert_eq!(fs::read(tmp.path().join("two").join("a"))?, b"one's edit");
        Ok(())
    }

    /// One round of an open session after `change`, limited to `scope`.
    #[cfg(windows)]
    fn scoped_round(
        direction: Direction,
        scope: &[&str],
        change: impl Fn(&Path) -> io::Result<()>,
    ) -> io::Result<(io::Result<SyncReport>, usize)> {
        let tmp = tempfile::tempdir()?;
        let (local, remote) = (tmp.path().join("w"), tmp.path().join("r"));
        for dir in ["a", "b"] {
            fs::create_dir_all(local.join(dir))?;
            fs::write(local.join(dir).join("x"), dir)?;
        }
        fs::create_dir_all(&remote)?;
        let (from_peer, to_controller) = io::pipe()?;
        let (from_controller, to_peer) = io::pipe()?;
        let served = remote.clone();
        std::thread::spawn(move || crate::serve(&served, from_controller, to_controller));
        let options = SyncOptions::default()
            .state_dir(Some(tmp.path().join("state")))
            .hash_cache_dir(None)
            .windows_store(Some(tmp.path().join("stores")));
        let (input, output) = (Box::new(from_peer), Box::new(to_peer));
        let mut session = Session::open(
            &local,
            input,
            output,
            options,
            None,
            Some(("/scoped", "test")),
        )?;
        session.sync()?;
        change(&local)?;
        session.set_direction(direction);
        let mut dirs = Scope::default();
        scope.iter().for_each(|dir| dirs.add_deep(dir));
        let result = session.sync_scoped(Some(&dirs));
        let left = ["a/x", "b/x"].iter().filter(|p| remote.join(p).exists());
        Ok((result, left.count()))
    }

    /// File events turn a wipe into rounds limited to some folders: the files outside
    /// such a round count as present only if they still are on disk.
    #[cfg(windows)]
    #[test]
    fn a_folder_wiped_one_subfolder_at_a_time_is_refused() -> io::Result<()> {
        // Every file deleted, the round looks at `a` only (`del /s`, then Explorer).
        type Change = fn(&Path) -> io::Result<()>;
        let files: Change = |w| {
            fs::remove_file(w.join("a/x"))?;
            fs::remove_file(w.join("b/x"))
        };
        let folders: Change = |w| {
            fs::remove_dir_all(w.join("a"))?;
            fs::remove_dir_all(w.join("b"))
        };
        for wipe in [files, folders] {
            let (result, left) = scoped_round(Direction::Both, &["a"], wipe)?;
            let e = result.unwrap_err().to_string();
            assert!(e.contains("holds no synced file"), "{e}");
            assert!(e.contains("with --reset-state to copy"), "{e}");
            assert_eq!(left, 2, "nothing deleted in WSL");
        }
        // `b` still there: an ordinary deletion.
        let one: Change = |w| fs::remove_dir_all(w.join("a"));
        let (result, left) = scoped_round(Direction::Both, &["a"], one)?;
        assert_eq!((result?.deleted.len(), left), (1, 1));
        // The mode that copies nothing to Windows: the advice says to leave it.
        let (result, left) = scoped_round(Direction::ToWsl, &["a", "b"], files)?;
        let e = result.unwrap_err().to_string();
        assert!(e.contains("with --reset-state in two-way mode"), "{e}");
        assert_eq!(left, 2);
        Ok(())
    }

    /// `n` conflicts decided by a policy, the Windows version kept each time.
    fn decided(n: usize) -> (crate::reconcile::Actions, SyncReport, View) {
        let mut actions = crate::reconcile::Actions::default();
        let mut report = SyncReport::default();
        let mut view = View::default();
        for i in 0..n {
            let path = format!("d{}/f{i}\u{202e}", i % 97);
            let version = crate::tree::Version {
                len: i as u64,
                hash: [(i % 251) as u8; 32],
            };
            actions.displace_wsl.push(crate::reconcile::Displace {
                path: path.clone(),
                expected: version,
                store: Store::Conflicts,
            });
            actions.decided.push((
                path.clone(),
                Policy::AlphaWins,
                crate::conflict_rules::Rule::Default,
            ));
            view.files.insert(path.clone(), version);
            report.resolved.push(crate::Resolved {
                path,
                winner: Side::Windows,
                kept: String::new(),
            });
        }
        // Sorted by path, as the round makes them.
        actions.displace_wsl.sort_by(|a, b| a.path.cmp(&b.path));
        actions.decided.sort_by(|a, b| a.0.cmp(&b.0));
        report.resolved.sort_by(|a, b| a.path.cmp(&b.path));
        (actions, report, view)
    }

    #[test]
    fn the_conflicts_log_is_linear_and_terminal_safe() {
        let rules = Rules::new::<&str>(Policy::AlphaWins, &[]).unwrap();
        let (actions, report, view) = decided(3);
        let lines = conflict_lines("t", &rules, &actions, &report, [&view, &View::default()]);
        assert_eq!(lines.len(), 3);
        let first = std::str::from_utf8(&lines[0]).unwrap();
        assert!(
            first.ends_with('\n') && !first.contains('\u{202e}'),
            "{first}"
        );
        let v: serde_json::Value = serde_json::from_str(first).unwrap();
        assert_eq!(v["path"], "d0/f0\u{202e}");
        assert_eq!(
            (v["side"].as_str(), v["winner"].as_str()),
            (Some("wsl"), Some("windows"))
        );
        assert_eq!(v["rule"], "default (alpha-wins)");
        assert!(first.starts_with("{\"version\":1,\"time\":\"t\",\"path\":"));
    }

    /// 50 000 conflicts decided in one round: a quadratic lookup would take minutes. A
    /// wall-clock bound fails on a loaded machine, so this runs on demand
    /// (`cargo test -p jumelle --lib conflict_lines_scale -- --ignored`).
    #[test]
    #[ignore = "timing: run on an idle machine"]
    fn conflict_lines_scale() {
        let rules = Rules::new::<&str>(Policy::AlphaWins, &[]).unwrap();
        let (actions, report, view) = decided(50_000);
        let started = std::time::Instant::now();
        let lines = conflict_lines("t", &rules, &actions, &report, [&view, &View::default()]);
        let took = started.elapsed();
        assert_eq!(lines.len(), 50_000);
        assert!(took < std::time::Duration::from_secs(20), "{took:?}");
        eprintln!("conflict_lines: 50 000 conflicts in {took:?}");
    }

    fn connect(
        windows: &Path,
        wsl: &Path,
    ) -> io::Result<(Session, std::thread::JoinHandle<io::Result<()>>)> {
        let (from_peer, to_controller) = io::pipe()?;
        let (from_controller, to_peer) = io::pipe()?;
        let root = wsl.to_owned();
        let peer = std::thread::spawn(move || crate::serve(&root, from_controller, to_controller));
        let session = Session::from_streams(windows, from_peer, to_peer, SyncOptions::default())?;
        Ok((session, peer))
    }

    /// Windows refuses to rename or delete an open folder: a round keeps none open while
    /// it waits for the peer, neither after its scan nor after its copies.
    #[cfg(windows)]
    #[test]
    fn a_folder_can_be_renamed_while_a_round_waits_for_the_peer() -> io::Result<()> {
        use std::{
            io::{Read, Write},
            sync::atomic::{AtomicU8, Ordering::SeqCst},
        };
        const OPEN: u8 = 0;
        const HOLD: u8 = 1;
        /// Held once the copy has landed: what follows is the peer's outcomes.
        const HOLD_OUTCOMES: u8 = 2;
        let tmp = tempfile::tempdir()?;
        let (windows, wsl) = (tmp.path().join("w"), tmp.path().join("l"));
        fs::create_dir_all(windows.join("src"))?;
        fs::create_dir(&wsl)?;
        fs::write(windows.join("src/a"), b"first")?;

        let (mut from_peer, to_relay) = io::pipe()?;
        let (from_relay, mut to_controller) = io::pipe()?;
        let (from_controller, to_peer) = io::pipe()?;
        let gate = AtomicU8::new(OPEN);
        let copied = || fs::read(wsl.join("src/a")).is_ok_and(|d| d == b"second one");
        let wait = Duration::from_millis(10);
        // Something else (an antivirus) may hold the folder for a moment.
        let rename = |from: &str, to: &str| -> io::Result<()> {
            let mut result = Ok(());
            for _ in 0..200 {
                result = fs::rename(windows.join(from), windows.join(to));
                if result.is_ok() {
                    break;
                }
                std::thread::sleep(wait);
            }
            result
        };
        std::thread::scope(|s| {
            let root = wsl.clone();
            s.spawn(move || crate::serve(&root, from_controller, to_relay));
            s.spawn(|| {
                let mut chunk = [0; 4096];
                while let Ok(n @ 1..) = from_peer.read(&mut chunk) {
                    while match gate.load(SeqCst) {
                        HOLD => true,
                        HOLD_OUTCOMES => copied(),
                        _ => false,
                    } {
                        std::thread::sleep(wait);
                    }
                    if to_controller.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                }
                drop(to_controller);
            });
            let mut session =
                Session::from_streams(&windows, from_relay, to_peer, SyncOptions::default())?;
            session.sync()?;

            fs::write(windows.join("src/a"), b"second one")?;
            gate.store(HOLD, SeqCst);
            let round = s.spawn(move || {
                let mut scope = Scope::default();
                scope.add_shallow("src");
                session.sync_scoped(Some(&scope))
            });
            // Long enough for the scan of one small file.
            std::thread::sleep(Duration::from_millis(500));
            let scanned = rename("src", "moved").and_then(|()| rename("moved", "src"));
            gate.store(HOLD_OUTCOMES, SeqCst);
            let deadline = Instant::now() + Duration::from_secs(20);
            while !copied() && Instant::now() < deadline {
                std::thread::sleep(wait);
            }
            let landed = copied();
            let sent = rename("src", "moved").and_then(|()| rename("moved", "src"));
            // Before any check: a failed one must not leave the threads waiting.
            gate.store(OPEN, SeqCst);
            let report = round.join().expect("the round panicked")?;
            scanned.expect("open while waiting for the peer's scan");
            assert!(landed, "not copied: {report:?}");
            sent.expect("open while waiting for the peer's outcomes");
            Ok(())
        })
    }

    #[test]
    fn a_stale_cached_hash_is_forgotten_after_a_refused_copy_or_a_conflict() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (windows, wsl) = (tmp.path().join("w"), tmp.path().join("l"));
        fs::create_dir(&windows)?;
        fs::create_dir(&wsl)?;
        fs::write(windows.join("pushed"), b"to copy")?;
        fs::write(windows.join("same"), b"identical")?;
        fs::write(wsl.join("same"), b"identical")?;
        let (mut session, peer) = connect(&windows, &wsl)?;
        let first = session.sync()?;
        assert!(first.conflicts.is_empty());
        // Without an agreed state, a file missing on one side is copied again.
        session.saved = None;
        fs::remove_file(wsl.join("pushed"))?;

        // Both Windows hashes go stale while the files' metadata stays the same.
        session.cache.make_stale("pushed");
        session.cache.make_stale("same");
        let stale = session.sync()?;
        assert_eq!(
            stale.conflicts,
            ["same"],
            "a stale hash looks like a conflict"
        );
        assert!(
            stale
                .skipped
                .iter()
                .any(|s| s.path == "pushed" && s.reason == SkipReason::Changed),
            "the peer refuses data that does not match the stale hash: {:?}",
            stale.skipped
        );
        assert!(!wsl.join("pushed").exists());

        // The next pass hashes both again: the copy succeeds, the conflict disappears.
        let healed = session.sync()?;
        assert!(healed.conflicts.is_empty(), "{:?}", healed.conflicts);
        assert!(healed.skipped.is_empty(), "{:?}", healed.skipped);
        assert_eq!(fs::read(wsl.join("pushed"))?, b"to copy");
        drop(session);
        peer.join().expect("peer panicked")
    }

    fn connect_with(
        windows: &Path,
        wsl: &Path,
        options: SyncOptions,
    ) -> io::Result<(Session, std::thread::JoinHandle<io::Result<()>>)> {
        let (from_peer, to_controller) = io::pipe()?;
        let (from_controller, to_peer) = io::pipe()?;
        let root = wsl.to_owned();
        let peer = std::thread::spawn(move || crate::serve(&root, from_controller, to_controller));
        match Session::from_streams(windows, from_peer, to_peer, options) {
            Ok(session) => Ok((session, peer)),
            Err(e) => {
                // The peer ends when its streams close.
                let _ = peer.join();
                Err(e)
            }
        }
    }

    #[test]
    fn listed_decisions_follow_what_a_session_would_load() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (windows, wsl) = (tmp.path().join("w"), tmp.path().join("l"));
        fs::create_dir(&windows)?;
        fs::create_dir(&wsl)?;
        let state = tmp.path().join("state");
        let options = SyncOptions::default()
            .state_dir(Some(state.clone()))
            .conflicts(ConflictPolicy::Freeze);
        fs::write(windows.join("clash"), b"agreed")?;
        let (mut s, peer) = connect_with(&windows, &wsl, options.clone())?;
        s.sync()?;
        fs::write(windows.join("clash"), b"windows edit")?;
        fs::write(wsl.join("clash"), b"wsl edit")?;
        assert_eq!(s.sync()?.conflicts, ["clash"]);
        drop(s);
        peer.join().unwrap()?;
        let listed = || saved_decisions(&windows, None, &options);
        assert_eq!(listed()?.frozen.len(), 1);
        assert_eq!(listed()?.warning, None);
        // The snapshot is damaged: a session would start with no agreed state, where
        // nothing frozen applies. The listing says the same, and writes nothing.
        let file = |ext: &str| -> io::Result<PathBuf> {
            for entry in fs::read_dir(&state)? {
                let path = entry?.path();
                if path.extension().is_some_and(|e| e == ext) {
                    return Ok(path);
                }
            }
            Err(io::Error::other(format!("no .{ext} file")))
        };
        let decisions = fs::read(file("decisions")?)?;
        // A damaged decisions file: nothing listed, and a warning says why.
        fs::write(file("decisions")?, b"damaged")?;
        let after = listed()?;
        assert!(after.frozen.is_empty(), "{after:?}");
        assert!(
            after
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("decisions file") && w.contains("damaged")),
            "{after:?}"
        );
        fs::write(file("decisions")?, &decisions)?;
        assert_eq!(listed()?.frozen.len(), 1);
        fs::write(file("state")?, b"not a snapshot")?;
        let after = listed()?;
        assert!(
            after.frozen.is_empty() && after.held.is_empty(),
            "{after:?}"
        );
        assert!(
            after
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("agreed state")),
            "{after:?}"
        );
        assert_eq!(fs::read(file("decisions")?)?, decisions, "nothing written");
        Ok(())
    }

    #[test]
    fn one_session_per_pair_while_the_state_is_saved() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (windows, wsl) = (tmp.path().join("w"), tmp.path().join("l"));
        fs::create_dir(&windows)?;
        fs::create_dir(&wsl)?;
        let options = SyncOptions::default().state_dir(Some(tmp.path().join("state")));
        let (mut first, peer) = connect_with(&windows, &wsl, options.clone())?;
        first.sync()?;
        let err = connect_with(&windows, &wsl, options.clone())
            .err()
            .expect("a second owner of the pair is refused");
        assert_eq!(err.kind(), io::ErrorKind::ResourceBusy, "{err}");
        assert!(
            err.to_string()
                .contains("is already running for this pair of folders"),
            "{err}"
        );
        // Without a state folder there is nothing to protect: no lock.
        let (unlocked, other) = connect_with(&windows, &wsl, SyncOptions::default())?;
        drop(unlocked);
        other.join().expect("peer panicked")?;
        drop(first);
        peer.join().expect("peer panicked")?;
        let (mut again, peer) = connect_with(&windows, &wsl, options)?;
        again.sync()?;
        drop(again);
        peer.join().expect("peer panicked")
    }

    #[test]
    fn kept_pair_lock_passes_from_session_to_session() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let (windows, wsl) = (tmp.path().join("w"), tmp.path().join("l"));
        fs::create_dir(&windows)?;
        fs::create_dir(&wsl)?;
        let state = tmp.path().join("state");
        let kept = SyncOptions::default()
            .state_dir(Some(state.clone()))
            .keep_pair_lock();
        let (first, peer) = connect_with(&windows, &wsl, kept.clone())?;
        drop(first);
        peer.join().expect("peer panicked")?;
        // Between two connections of a watch, the pair stays locked against others...
        let plain = SyncOptions::default().state_dir(Some(state));
        assert!(connect_with(&windows, &wsl, plain.clone()).is_err());
        // ...and the next connection takes it back.
        let (second, peer) = connect_with(&windows, &wsl, kept.clone())?;
        drop(second);
        peer.join().expect("peer panicked")?;
        drop(kept);
        let (third, peer) = connect_with(&windows, &wsl, plain)?;
        drop(third);
        peer.join().expect("peer panicked")
    }
}

#[cfg(test)]
mod order_tests {
    use super::*;
    use crate::{reconcile::Actions, tree::Version};

    fn v(len: u64) -> Version {
        Version { len, hash: [0; 32] }
    }

    fn view(files: &[&str], dirs: &[&str]) -> View {
        View {
            files: files.iter().map(|f| (f.to_string(), v(1))).collect(),
            dirs: dirs.iter().map(|d| d.to_string()).collect(),
        }
    }

    fn names(list: &[Entry]) -> Vec<&str> {
        list.iter().map(|(p, _)| p.as_str()).collect()
    }

    /// Copies that replace something on their destination go first and run urgent; the
    /// rest follows, smallest first; over half duplex every pull is urgent while a push
    /// replaces something (ADR 0023).
    #[test]
    fn replacing_copies_go_first_then_the_smallest() {
        let mut actions = Actions::default();
        actions.pull = vec![
            ("new-big".into(), v(900)),
            ("edited".into(), v(500)),
            ("new-small".into(), v(3)),
            ("was-a-folder".into(), v(7)),
        ];
        actions.push = vec![("b".into(), v(20)), ("a".into(), v(10))];
        let windows = view(&["edited"], &["was-a-folder"]);
        let wsl = view(&[], &[]);
        let urgent = order_copies(&mut actions, &windows, &wsl, Duplex::Full);
        assert_eq!(
            names(&actions.pull),
            ["was-a-folder", "edited", "new-small", "new-big"]
        );
        assert_eq!(names(&actions.push), ["a", "b"]);
        assert_eq!(urgent.calm_from, (2, 0));
        assert_eq!(urgent.bytes, 507);

        let mut half = actions.clone();
        let wsl = view(&["b"], &[]);
        let urgent = order_copies(&mut half, &windows, &wsl, Duplex::Half);
        assert_eq!(names(&half.push), ["b", "a"]);
        assert_eq!(urgent.calm_from, (4, 1));
        assert_eq!(urgent.bytes, 900 + 500 + 3 + 7 + 20);
    }
}
