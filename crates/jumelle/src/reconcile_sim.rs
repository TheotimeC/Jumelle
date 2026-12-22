//! Deterministic model-based simulation of [`reconcile`](crate::reconcile).
//!
//! Two in-memory trees (Windows is case-insensitive, WSL is not), each with a trash and a
//! conflicts store. Each step makes random changes on either side (create, edit, delete,
//! rename, folder moves, folders, file <-> folder, case-only renames, the same edit on
//! both sides),
//! then runs a round: reconcile, a model executor that applies the actions in the
//! documented order with the real preconditions (displace or move only the expected
//! version, move and publish without replacing, remove a folder only if empty,
//! case-insensitive names on Windows),
//! then the controller's `settle` on the outcomes (cross-checked with the model's own
//! reading of them), then `next_agreed`. The agreed state is persisted through the real
//! journal and snapshot code ([`StateStore`] on an in-memory disk, ADR 0016): recovery of
//! interrupted rounds (`journal::recover_lots`, as the controller calls it), an intent
//! before the actions, progress records for the Windows side as its actions complete
//! (`journal::Early`), a commit or a compaction after the round. Both sides' actions
//! interleave at random (each side keeps its order). `Session::round` itself is not run:
//! it is bound to a real tree and the peer protocol; the simulation calls the pure steps
//! it is made of, in its order.
//!
//! Faults: a crash stops the round at a random point (before or after the intent is
//! written, between any two actions, after the last action, inside the commit or the
//! compaction), possibly cutting the journal write in progress at any byte, and half the
//! time as a power cut (the journal loses what the round wrote without flushing it); the
//! state is then read back from the disk, as a restarted controller would, and the next full round
//! recovers the interrupted lot. A concurrent change lands between the scan and the
//! apply, and an executor may then race with it (a displacement finds nothing to preserve,
//! or preserves another version; a move renames another version); a crash part way
//! through the Windows steps may first record what completed from partial outcomes. Some
//! paths may be unreadable to a round's scans (held at their agreed entry with the
//! controller's `hold_unreadable`, which keeps the lots that target them open). The
//! agreed state is sometimes reset (`--reset-state`); the journal, the snapshot or the
//! decisions file is sometimes damaged between rounds (a flipped byte, an outside
//! truncation), and the controller restarts.
//!
//! Mass changes: many files deleted on one side at once, or rewritten (some replaced by a
//! folder) on one side at once, as an agent rewriting a tree does.
//!
//! Conflicts follow per-path rules (a random default and up to two gitignore rules, ADR
//! 0017). What waits for the user is kept as the controller keeps it ([`Decisions`] on the
//! same disk): the deletions the guard held (a held lot) and the frozen conflicts. Some
//! rounds approve the held lot (`jumelle approve`), possibly after its paths changed; some
//! resolve a frozen conflict (`jumelle resolve`), possibly after one side changed it.
//!
//! Checked after every round:
//!
//! * **I1 no loss**: every version a side ever held is still on that side, in one of its
//!   stores, or was removed by an outside writer;
//! * **executability**: without a concurrent change, every planned action succeeds,
//!   except where *hidden* entries (excluded or unsyncable content, which no scan lists)
//!   keep a folder from being removed: that folder is released from the agreed state
//!   ([`released_folders`]), as the controller does, and reported;
//! * **settings files**: no action writes a protected path on Windows, whatever the
//!   conflict rule, the mode or the round;
//! * **repair-held deletions**: a deletion `jumelle repair` held is applied only by an
//!   approval of a lot that lists it (or the option) while both sides hold what they held
//!   then, also after the lot that held it was replaced;
//! * **I6**: no side loses more files than the threshold unless approved: by the option,
//!   or as a held deletion approved by its lot whose path both sides still hold as held
//!   (the intent records `mass_approved` only then);
//! * **mass-change guard** (ADR 0021): no unapproved round displaces more Windows files
//!   than the threshold, deletions and overwrites together (counted here from the
//!   planned displacements, not with the guard's code); an approval exempts a held
//!   overwrite only while both sides hold what they held, the new WSL version included;
//!   a file/folder replacement is never half held: when a held change lies at or below a
//!   path whose type the unguarded plan changes on a side, that side displaces nothing
//!   there;
//! * **lot ids**: every lot id (intent sequence number) is above every id issued before,
//!   across crashes, torn writes, damaged journal records, compactions and resets; after
//!   an outside truncation or a damaged snapshot, above every held lot id;
//! * **decisions**: held deletions and frozen conflicts name what both sides hold; the
//!   file read back equals the controller's; a frozen conflict follows its rule; a
//!   resolve applies the kept version on both sides (the other one kept in its conflicts
//!   store) or, if either side changed the path since it was reported, changes nothing;
//! * **0.2 compatibility**: without agreed state, the files decided match `plan()`;
//! * **journal**: after a completed round the files read back exactly as the state in
//!   memory; after a crash every agreed entry read back is one the path had before the
//!   round, one the round intended, or one recovery recorded (nothing is invented), and
//!   the entries a round records give `next_agreed`; after a crash in a round without
//!   concurrent changes, every entry read back that differs from the state before the
//!   round is held by both trees (an entry is written only once it is true); the open
//!   lots read back are the ones in memory.
//!
//! And on a copy of the world, with no more outside changes:
//!
//! * **I2 convergence**: after two rounds both trees are equal, except paths reported
//!   (skipped, or frozen conflicts);
//! * **I3 idempotence**: a third round has nothing to do;
//! * **propagation**: from a clean converged state, changes made on one side only are
//!   mirrored exactly by one round (except paths reported).
//!
//! Each test counts what it exercised on its own and checks coverage floors (per 1000
//! seeds) so that a generator change cannot make a check vacuous.
//!
//! A failing seed is printed; rerun it with `JUMELLE_RECONCILE_SEED=<seed>`.
//! `JUMELLE_RECONCILE_SEEDS=<n>` runs more seeds (ignored test `reconcile_sim_long`), with
//! `JUMELLE_RECONCILE_STEPS=<n>` steps each (default 50).

use crate::{
    Direction, Side, SkipReason, Skipped, SyncReport,
    apply::{Applied, NOT_EMPTY},
    conflict_rules::Rules,
    decisions::{
        Approved, Decided, Decisions, FrozenRecord, HeldChange, HeldKind, held_round, mode_refuses,
    },
    journal::{self, Change, Early, Intent, OpenLot, Summary},
    plan::{Protection, ancestors, fold, plan},
    protocol::{DisplaceReply, MoveReply},
    reconcile::Entry,
    reconcile::{
        Actions, Agreed, Displace, Inputs, MassDelete, Move, Policy, SideView, Store, next_agreed,
        reconcile, released_folders,
    },
    scan::Manifest,
    scope::{Pending, Scope},
    settle::{Done, KEPT_FOLDER, View, hold_unreadable, settle},
    state::{MemDisk, Saved, StateStore},
    transfer::Outcome,
    tree::Version,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

/// What the runs of one test exercised, printed by the tests (`--nocapture`). Each test
/// counts on its own, so that one test's counts never satisfy another's floors.
#[derive(Default)]
struct Stats {
    rounds: AtomicUsize,
    first_sync_compared: AtomicUsize,
    actions: AtomicUsize,
    displaced_trash: AtomicUsize,
    displaced_conflicts: AtomicUsize,
    moves: AtomicUsize,
    rmdirs: AtomicUsize,
    conflicts: AtomicUsize,
    mass_held: AtomicUsize,
    crashes: AtomicUsize,
    refused_concurrent: AtomicUsize,
    one_sided_checked: AtomicUsize,
    released: AtomicUsize,
    /// Crashes by point: before the first action (recovery or intent write), during the
    /// apply, after the last action (commit or compaction).
    crash_early: AtomicUsize,
    crash_apply: AtomicUsize,
    crash_commit: AtomicUsize,
    torn: AtomicUsize,
    lots_recovered: AtomicUsize,
    lots_kept_open: AtomicUsize,
    unreadable: AtomicUsize,
    partial_applied: AtomicUsize,
    timer_records: AtomicUsize,
    raced: AtomicUsize,
    checked_true: AtomicUsize,
    entries_recovered: AtomicUsize,
    progress_records: AtomicUsize,
    lots_held: AtomicUsize,
    approvals: AtomicUsize,
    approved_deletions: AtomicUsize,
    frozen: AtomicUsize,
    resolves: AtomicUsize,
    resolves_refused: AtomicUsize,
    /// `approve <id>` naming a lot that is not the one waiting: refused.
    approvals_refused: AtomicUsize,
    /// Frozen conflicts on paths a round could not read, kept by that round.
    frozen_kept_unreadable: AtomicUsize,
    /// `approve` of a lot with deletions on a side the round's mode does not write.
    approvals_refused_mode: AtomicUsize,
    /// Full rounds in a restricted mode that kept a lot whose other deletions were queued.
    lots_kept_queued: AtomicUsize,
    /// `jumelle repair` rounds (every deletion held, the lot pinned).
    repairs: AtomicUsize,
    /// Deletions of a pinned lot that a later round held again instead of applying.
    pinned_kept: AtomicUsize,
    damaged: AtomicUsize,
    /// Crashes that were power cuts: the journal lost what was not flushed.
    power_cuts: AtomicUsize,
    /// Snapshots written (compactions, first syncs, rebases).
    compactions: AtomicUsize,
    /// Rounds checked for writes to protected paths on Windows (all of them).
    protected_checked: AtomicUsize,
    /// Rounds in which a protected path differed between the sides (a write on Windows
    /// was possible, and refused).
    protected_contested: AtomicUsize,
    /// Repair-held deletions (also of lots replaced since) checked in later rounds.
    repair_held_checked: AtomicUsize,
    /// Overwrites of Windows files held by the guard, and those by a folder.
    held_overwrites: AtomicUsize,
    held_folder_replacements: AtomicUsize,
    /// Held overwrites an approval applied (both sides still as held).
    approved_overwrites: AtomicUsize,
    /// Held overwrites whose WSL version changed before their lot was approved.
    changed_before_approval: AtomicUsize,
    /// Held changes at or below a path whose type the unguarded plan changes.
    half_held_checked: AtomicUsize,
    /// Folders replaced by a file around a change a repair held (pinned).
    replaced_around_pinned: AtomicUsize,
    /// Rounds that displaced Windows files past the threshold only because of overwrites
    /// (the deletions alone were within it), checked against the threshold.
    overwrites_past_limit: AtomicUsize,
    /// Rounds of the mode scenario, its mode switches and triggers, its queue checks
    /// and the paths they queued.
    mode_rounds: AtomicUsize,
    switches: AtomicUsize,
    triggers: AtomicUsize,
    queue_checks: AtomicUsize,
    queued_paths: AtomicUsize,
}

impl Stats {
    /// Counters for one test run, shared by its worker threads.
    fn leaked() -> &'static Self {
        Box::leak(Box::default())
    }
}

/// The tree identities of the simulated roots.
const IDS: ([u8; 16], [u8; 16]) = ([1; 16], [2; 16]);

fn saved(agreed: Agreed) -> Saved {
    Saved {
        agreed,
        windows_id: IDS.0,
        wsl_id: IDS.1,
    }
}

fn agreed_state(agreed: Option<&Agreed>, path: &str) -> Option<Entry> {
    let agreed = agreed?;
    match agreed.files.get(path) {
        Some(v) => Some(Entry::File(*v)),
        None if agreed.dirs.contains(path) => Some(Entry::Dir),
        None => None,
    }
}

/// What a side's scan shows at `path`.
fn scanned(files: &Manifest, dirs: &BTreeSet<String>, path: &str) -> Option<Entry> {
    match files.get(path) {
        Some(v) => Some(Entry::File(*v)),
        None if dirs.contains(path) => Some(Entry::Dir),
        None => None,
    }
}

fn count(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, Relaxed);
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        if items.is_empty() {
            None
        } else {
            Some(items[self.below(items.len())].clone())
        }
    }
}

fn ver(id: u32) -> Version {
    let mut hash = [0; 32];
    hash[..4].copy_from_slice(&id.to_le_bytes());
    Version {
        len: u64::from(id),
        hash,
    }
}

fn id_of(v: &Version) -> u32 {
    v.len as u32
}

fn under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

#[derive(Clone, Default)]
struct ModelSide {
    files: BTreeMap<String, u32>,
    dirs: BTreeSet<String>,
    trash: Vec<(String, u32)>,
    conflicts: Vec<(String, u32)>,
    insensitive: bool,
    /// Every version this side ever held.
    ever: BTreeSet<u32>,
    /// Versions removed or overwritten by outside writers.
    outside_removed: BTreeSet<u32>,
    /// Entries no scan lists (excluded or unsyncable files): they keep their folder from
    /// being removed, and the sync never touches them.
    hidden: BTreeSet<String>,
}

impl ModelSide {
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.dirs.contains(path)
    }

    fn file_above(&self, path: &str) -> bool {
        ancestors(path).any(|a| self.files.contains_key(a))
    }

    /// On a case-insensitive side: some prefix of `path` names an existing entry with
    /// another spelling.
    fn case_clash(&self, path: &str) -> bool {
        if !self.insensitive {
            return false;
        }
        ancestors(path).chain(std::iter::once(path)).any(|prefix| {
            let f = fold(prefix);
            self.files
                .keys()
                .chain(&self.dirs)
                .any(|e| e.len() == prefix.len() && e != prefix && fold(e) == f)
        })
    }

    fn can_create_file(&self, path: &str) -> bool {
        !self.dirs.contains(path) && !self.file_above(path) && !self.case_clash(path)
    }

    fn add_parents(&mut self, path: &str) {
        for a in ancestors(path) {
            self.dirs.insert(a.to_owned());
        }
    }

    fn write(&mut self, path: &str, id: u32) {
        if let Some(old) = self.files.insert(path.to_owned(), id) {
            self.outside_removed.insert(old);
        }
        self.add_parents(path);
        self.ever.insert(id);
    }

    fn remove_file(&mut self, path: &str) -> Option<u32> {
        let id = self.files.remove(path)?;
        self.outside_removed.insert(id);
        Some(id)
    }

    fn remove_tree(&mut self, dir: &str) {
        let doomed: Vec<String> = self
            .files
            .keys()
            .filter(|p| under(p, dir))
            .cloned()
            .collect();
        for p in doomed {
            self.remove_file(&p);
        }
        self.dirs.retain(|d| d != dir && !under(d, dir));
        self.hidden.retain(|h| !under(h, dir));
    }

    /// Renames the hidden entries below `from` to below `to`.
    fn move_hidden(&mut self, from: &str, to: &str) {
        let moved: Vec<String> = self
            .hidden
            .iter()
            .filter(|h| under(h, from))
            .cloned()
            .collect();
        for h in moved {
            self.hidden.remove(&h);
            self.hidden.insert(format!("{to}{}", &h[from.len()..]));
        }
    }

    fn manifest(&self) -> Manifest {
        self.files
            .iter()
            .map(|(p, id)| (p.clone(), ver(*id)))
            .collect()
    }

    /// What a scan of `scope` (everything if `None`) reports: the covered entries and
    /// the folders above them.
    fn view(&self, scope: Option<&Scope>) -> (Manifest, BTreeSet<String>) {
        let Some(scope) = scope else {
            return (self.manifest(), self.dirs.clone());
        };
        let files: Manifest = self
            .files
            .iter()
            .filter(|(p, _)| scope.covers(p))
            .map(|(p, id)| (p.clone(), ver(*id)))
            .collect();
        let mut dirs: BTreeSet<String> = self
            .dirs
            .iter()
            .filter(|d| scope.covers(d))
            .cloned()
            .collect();
        // The folders the scan started from, when they exist.
        dirs.extend(
            scope
                .items()
                .map(|(d, _)| d)
                .filter(|d| self.dirs.contains(*d))
                .map(str::to_owned),
        );
        let above: Vec<String> = files
            .keys()
            .chain(&dirs)
            .flat_map(|p| ancestors(p).map(str::to_owned))
            .collect();
        dirs.extend(above);
        (files, dirs)
    }

    /// The folders of the files `protection` does not cover: a folder that holds only
    /// protected files is still created on the other side, which `plan()` (files only)
    /// does not model.
    fn dirs_of_unprotected(&self, protection: &Protection) -> BTreeSet<String> {
        self.files
            .keys()
            .filter(|p| !protection.covers(p))
            .flat_map(|p| ancestors(p).map(str::to_owned))
            .collect()
    }

    fn check_no_loss(&self, side: &str) -> Result<(), String> {
        let live: BTreeSet<u32> = self
            .files
            .values()
            .chain(self.trash.iter().map(|(_, id)| id))
            .chain(self.conflicts.iter().map(|(_, id)| id))
            .copied()
            .collect();
        for id in &self.ever {
            if !live.contains(id) && !self.outside_removed.contains(id) {
                return Err(format!("I1: version {id} lost on {side}"));
            }
        }
        Ok(())
    }

    // Executor operations. `Err` is a refused action.

    /// Moves the expected version into its store. Nothing at the path (in any spelling on
    /// Windows): nothing to preserve (`Gone`). Another version there: refused, or, with
    /// `race` (a change between the executor's check and its rename), that version is
    /// preserved in the conflicts store instead (`Unexpected`).
    fn displace(&mut self, d: &Displace, race: bool) -> Did {
        let found = self.files.get(&d.path).copied();
        if found != Some(id_of(&d.expected)) {
            if !self.exists(&d.path) && !self.case_clash(&d.path) {
                return Did::Gone;
            }
            return match found {
                Some(id) if race => {
                    self.files.remove(&d.path);
                    self.conflicts.push((d.path.clone(), id));
                    Did::Unexpected
                }
                _ => Did::Refused(format!("displace {}: not the expected version", d.path)),
            };
        }
        let id = self.files.remove(&d.path).unwrap_or_default();
        match d.store {
            Store::Trash => self.trash.push((d.path.clone(), id)),
            Store::Conflicts => self.conflicts.push((d.path.clone(), id)),
        }
        Did::Done
    }

    /// A rename by handle: only the expected version, never over an existing entry
    /// (case-insensitively on Windows, except the source itself), the destination's
    /// folders created as needed. With `race`, another version at the source is renamed
    /// (`Unexpected`: it stays at the destination, and the next round decides).
    fn mv(&mut self, m: &Move, race: bool) -> Did {
        let unexpected = match self.files.get(&m.from) {
            Some(id) if *id == id_of(&m.expected) => false,
            Some(_) if race => true,
            _ => return Did::Refused(format!("move {}: not the expected version", m.from)),
        };
        let id = self.files.remove(&m.from).unwrap_or_default();
        let refused = if self.exists(&m.to) {
            Some("exists")
        } else if self.file_above(&m.to) {
            Some("a file is above")
        } else if self.case_clash(&m.to) {
            Some("case clash")
        } else {
            None
        };
        if let Some(why) = refused {
            self.files.insert(m.from.clone(), id);
            return Did::Refused(format!("move {} -> {}: {why}", m.from, m.to));
        }
        self.add_parents(&m.to);
        self.files.insert(m.to.clone(), id);
        if unexpected {
            Did::Unexpected
        } else {
            Did::Done
        }
    }

    fn rmdir(&mut self, path: &str) -> Result<(), String> {
        if !self.dirs.contains(path) {
            return Err(format!("rmdir {path}: not a folder"));
        }
        if self.files.keys().chain(&self.dirs).any(|e| under(e, path)) {
            return Err(format!("rmdir {path}: not empty"));
        }
        if self.hidden.iter().any(|e| under(e, path)) {
            return Err(format!("{HIDDEN_ONLY}: rmdir {path}"));
        }
        self.dirs.remove(path);
        Ok(())
    }

    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        if self.dirs.contains(path) {
            return Ok(());
        }
        if self.files.contains_key(path) || self.file_above(path) {
            return Err(format!("mkdir {path}: a file is in the way"));
        }
        if self.case_clash(path) {
            return Err(format!("mkdir {path}: case clash"));
        }
        self.add_parents(path);
        self.dirs.insert(path.to_owned());
        Ok(())
    }

    fn publish(&mut self, path: &str, v: &Version) -> Result<(), String> {
        if self.exists(path) {
            return Err(format!("publish {path}: exists"));
        }
        if self.file_above(path) {
            return Err(format!("publish {path}: a file is above"));
        }
        if self.case_clash(path) {
            return Err(format!("publish {path}: case clash"));
        }
        self.add_parents(path);
        self.files.insert(path.to_owned(), id_of(v));
        self.ever.insert(id_of(v));
        Ok(())
    }
}

/// What an executor step did, as the real executors report it.
enum Did {
    Done,
    /// A displacement found nothing to preserve.
    Gone,
    /// Another version than the expected one was moved (see `ModelSide::displace` and
    /// `ModelSide::mv`).
    Unexpected,
    Refused(String),
}

impl From<Result<(), String>> for Did {
    fn from(r: Result<(), String>) -> Self {
        match r {
            Ok(()) => Did::Done,
            Err(e) => Did::Refused(e),
        }
    }
}

const NAMES: &[&str] = &["a", "A", "b", "c", "jumelle.toml"];

/// Prefix of the error of a folder removal refused only because of hidden entries.
const HIDDEN_ONLY: &str = "not empty (hidden entries)";

fn random_path(rng: &mut Rng) -> String {
    let depth = 1 + rng.below(3);
    (0..depth)
        .map(|i| {
            // The protected name mostly as a leaf, and rarely.
            let n = if i + 1 == depth && rng.chance(5) {
                4
            } else {
                rng.below(4)
            };
            NAMES[n]
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn toggle_case(path: &str) -> String {
    let (head, leaf) = match path.rsplit_once('/') {
        Some((h, l)) => (format!("{h}/"), l),
        None => (String::new(), path),
    };
    let mut chars = leaf.chars();
    let first = chars.next().map_or(String::new(), |c| {
        if c.is_uppercase() {
            c.to_lowercase().collect()
        } else {
            c.to_uppercase().collect()
        }
    });
    format!("{head}{first}{}", chars.as_str())
}

#[derive(Clone)]
struct World {
    w: ModelSide,
    l: ModelSide,
    /// The agreed state of the running controller.
    agreed: Option<Agreed>,
    /// Its snapshot and journal, on a simulated disk.
    store: StateStore<MemDisk>,
    /// Interrupted lots read back after a crash, recovered by the next full round.
    open: Vec<OpenLot>,
    /// Progress entries buffered before a write (the controller uses 512).
    progress_batch: usize,
    /// The conflict rules of the session.
    rules: Rc<Rules>,
    /// What waits for the user, as the controller keeps it in memory.
    decisions: Decisions,
    /// The highest lot id issued, and the highest held lot id.
    max_lot: u64,
    max_held: u64,
    /// The decisions file must be rewritten (after a reset), as in the controller.
    decisions_dirty: bool,
    /// The last round was a resolve refused because the conflict changed.
    refused: bool,
    protection: Rc<Protection>,
    mass: MassDelete,
    next_id: u32,
    /// What watchers would have reported since the last round.
    hints: Pending,
    log: Vec<String>,
    /// What the test counts.
    stats: &'static Stats,
    /// Every deletion `jumelle repair` held, with what both sides held then, while both
    /// sides still hold it: kept whatever happens to the lot that held it (a later lot
    /// must keep it, ADR 0017), so that a deletion that lost its protection is caught.
    repair_held: BTreeMap<(Side, String), [Option<Entry>; 2]>,
}

/// What a watcher reports for one change.
enum Hint {
    File(String),
    NewDir(String),
    Gone(String),
}

/// The hint for writing a file at `path` (or creating a folder there, with `dir`).
fn created(m: &ModelSide, path: &str, dir: bool) -> Hint {
    match ancestors(path).find(|a| !m.dirs.contains(*a)) {
        Some(top) => Hint::NewDir(top.to_owned()),
        None if dir => Hint::NewDir(path.to_owned()),
        None => Hint::File(path.to_owned()),
    }
}

#[derive(Clone)]
struct Round {
    direction: Direction,
    allow: bool,
    crash: bool,
    concurrent: bool,
    /// A targeted round over the hints (full if the hints overflowed).
    scoped: bool,
    /// `jumelle approve` of the held lot.
    approve: bool,
    /// The lot id `jumelle approve` names (`None`: the held lot's). Another id is refused
    /// before anything runs, as `Session::approve` does.
    approve_lot: Option<u64>,
    /// `jumelle resolve <path> --keep <side>`.
    resolve: Option<(String, Side)>,
    /// Some paths may be unreadable to the scans.
    unreadable: bool,
    /// `jumelle repair`: every deletion found is held, as a lot only an approval applies.
    repair: bool,
}

impl Round {
    fn clean(allow: bool) -> Self {
        Self {
            direction: Direction::Both,
            allow,
            crash: false,
            concurrent: false,
            scoped: false,
            approve: false,
            approve_lot: None,
            resolve: None,
            unreadable: false,
            repair: false,
        }
    }
}

impl World {
    fn new(rng: &mut Rng, stats: &'static Stats) -> Self {
        const POLICIES: [Policy; 3] = [Policy::AlphaWins, Policy::BetaWins, Policy::Freeze];
        const PATTERNS: &[&str] = &["a", "b/", "c/**", "/A", "**/b", "*/c"];
        let policy = POLICIES[rng.below(3)];
        let patterns: Vec<(&str, Policy)> = (0..rng.below(3))
            .map(|_| (PATTERNS[rng.below(PATTERNS.len())], POLICIES[rng.below(3)]))
            .collect();
        let rules = Rules::new(policy, &patterns).unwrap();
        Self {
            w: ModelSide {
                insensitive: true,
                ..ModelSide::default()
            },
            l: ModelSide::default(),
            agreed: None,
            store: {
                let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
                // Small, so that compactions happen often.
                store.compact_at = rng.below(4000) as u64;
                store
            },
            open: Vec::new(),
            progress_batch: 1 + rng.below(3),
            rules: Rc::new(rules),
            decisions: Decisions::default(),
            max_lot: 0,
            max_held: 0,
            decisions_dirty: false,
            refused: false,

            protection: Rc::new(Protection::new(&["jumelle.toml"]).unwrap()),
            mass: MassDelete {
                count: 2 + rng.below(3),
                fraction: 0.2,
            },
            next_id: 1,
            hints: Pending::default(),
            log: vec![format!("policy {policy:?}, rules {patterns:?}")],
            stats,
            repair_held: BTreeMap::new(),
        }
    }

    fn fresh(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn side(&mut self, windows: bool) -> &mut ModelSide {
        if windows { &mut self.w } else { &mut self.l }
    }

    /// One outside change on one side.
    fn outside(&mut self, rng: &mut Rng, windows: bool) {
        let id = self.fresh();
        let name = if windows { "windows" } else { "wsl" };
        let m = self.side(windows);
        let files: Vec<String> = m.files.keys().cloned().collect();
        let dirs: Vec<String> = m.dirs.iter().cloned().collect();
        let mut hints = Vec::new();
        let what = match rng.below(10) {
            0 | 1 => {
                let p = rng
                    .pick(&files)
                    .filter(|_| rng.chance(40))
                    .unwrap_or_else(|| random_path(rng));
                if !m.can_create_file(&p) {
                    return;
                }
                hints.push(created(m, &p, false));
                m.write(&p, id);
                format!("write {p}={id}")
            }
            2 => {
                let Some(p) = rng.pick(&files) else { return };
                m.remove_file(&p);
                hints.push(Hint::File(p.clone()));
                format!("rm {p}")
            }
            3 => {
                let Some(from) = rng.pick(&files) else { return };
                let to = random_path(rng);
                let Some(content) = m.files.remove(&from) else {
                    return;
                };
                if m.exists(&to) || !m.can_create_file(&to) {
                    m.files.insert(from, content);
                    return;
                }
                hints.push(Hint::File(from.clone()));
                hints.push(created(m, &to, false));
                m.write(&to, content);
                format!("mv {from} {to}")
            }
            9 => {
                // An excluded or unsyncable entry appears in a folder (a build output, a
                // link), or one goes away. No scan sees it, so no hint either.
                if rng.chance(30)
                    && let Some(h) = rng.pick(&m.hidden.iter().cloned().collect::<Vec<_>>())
                {
                    m.hidden.remove(&h);
                    format!("rm hidden {h}")
                } else {
                    let Some(d) = rng.pick(&dirs) else { return };
                    let h = format!("{d}/junk~");
                    m.hidden.insert(h.clone());
                    format!("hidden {h}")
                }
            }
            8 => {
                // Move a whole folder (git mv, refactor).
                let Some(from) = rng.pick(&dirs) else { return };
                let to = random_path(rng);
                if to == from || under(&to, &from) || m.exists(&to) || m.file_above(&to) {
                    return;
                }
                let moved_files: Vec<(String, u32)> = m
                    .files
                    .iter()
                    .filter(|(p, _)| under(p, &from))
                    .map(|(p, id)| (p.clone(), *id))
                    .collect();
                let moved_dirs: Vec<String> = m
                    .dirs
                    .iter()
                    .filter(|d| **d == from || under(d, &from))
                    .cloned()
                    .collect();
                for (p, _) in &moved_files {
                    m.files.remove(p);
                }
                for d in &moved_dirs {
                    m.dirs.remove(d);
                }
                if m.case_clash(&to) || m.file_above(&to) {
                    for (p, id) in moved_files {
                        m.files.insert(p, id);
                    }
                    m.dirs.extend(moved_dirs);
                    return;
                }
                hints.push(Hint::Gone(from.clone()));
                hints.push(created(m, &to, true));
                let rename = |p: &str| format!("{to}{}", &p[from.len()..]);
                m.add_parents(&to);
                for d in &moved_dirs {
                    m.dirs.insert(rename(d));
                }
                for (p, id) in &moved_files {
                    m.files.insert(rename(p), *id);
                }
                m.move_hidden(&from, &to);
                format!("mv -r {from} {to}")
            }
            4 => {
                let p = random_path(rng);
                if m.exists(&p) || m.file_above(&p) || m.case_clash(&p) {
                    return;
                }
                hints.push(created(m, &p, true));
                m.add_parents(&p);
                m.dirs.insert(p.clone());
                format!("mkdir {p}")
            }
            5 => {
                let Some(d) = rng.pick(&dirs) else { return };
                m.remove_tree(&d);
                hints.push(Hint::Gone(d.clone()));
                format!("rm -r {d}")
            }
            6 => {
                // File <-> folder.
                if rng.chance(50) {
                    let Some(p) = rng.pick(&files) else { return };
                    m.remove_file(&p);
                    m.dirs.insert(p.clone());
                    let child = format!("{p}/b");
                    m.write(&child, id);
                    hints.push(Hint::Gone(p.clone()));
                    format!("file->dir {p} (+{child}={id})")
                } else {
                    let Some(d) = rng.pick(&dirs) else { return };
                    m.remove_tree(&d);
                    m.write(&d, id);
                    hints.push(Hint::Gone(d.clone()));
                    format!("dir->file {d}={id}")
                }
            }
            _ => {
                // Case-only rename of the last component.
                let all: Vec<String> = files.iter().chain(&dirs).cloned().collect();
                let Some(from) = rng.pick(&all) else { return };
                let to = toggle_case(&from);
                if to == from || m.exists(&to) {
                    return;
                }
                let moved_files: Vec<(String, u32)> = m
                    .files
                    .iter()
                    .filter(|(p, _)| **p == from || under(p, &from))
                    .map(|(p, id)| (p.clone(), *id))
                    .collect();
                let moved_dirs: Vec<String> = m
                    .dirs
                    .iter()
                    .filter(|d| **d == from || under(d, &from))
                    .cloned()
                    .collect();
                for (p, _) in &moved_files {
                    m.files.remove(p);
                }
                for d in &moved_dirs {
                    m.dirs.remove(d);
                }
                let rename = |p: &str| format!("{to}{}", &p[from.len()..]);
                if m.case_clash(&to) || m.file_above(&to) {
                    // Put it back: the new spelling clashes with something else.
                    for (p, id) in moved_files {
                        m.files.insert(p, id);
                    }
                    m.dirs.extend(moved_dirs);
                    return;
                }
                for d in &moved_dirs {
                    m.dirs.insert(rename(d));
                }
                for (p, id) in &moved_files {
                    m.files.insert(rename(p), *id);
                }
                m.add_parents(&to);
                m.move_hidden(&from, &to);
                hints.push(Hint::Gone(from.clone()));
                hints.push(Hint::NewDir(to.clone()));
                format!("case-mv {from} {to}")
            }
        };
        self.log.push(format!("{name}: {what}"));
        self.hint(hints);
    }

    fn hint(&mut self, hints: Vec<Hint>) {
        for h in hints {
            match h {
                Hint::File(p) => self.hints.file(&p),
                Hint::NewDir(p) => self.hints.new_dir(&p),
                Hint::Gone(p) => self.hints.gone(&p),
            }
        }
    }

    /// Many files deleted on one side at once (past the mass-deletion threshold, often).
    fn mass_delete(&mut self, rng: &mut Rng, windows: bool) {
        let name = if windows { "windows" } else { "wsl" };
        let m = self.side(windows);
        let mut files: Vec<String> = m.files.keys().cloned().collect();
        let n = files.len().min(3 + rng.below(8));
        let mut gone = Vec::new();
        for _ in 0..n {
            let p = files.swap_remove(rng.below(files.len()));
            m.remove_file(&p);
            gone.push(p);
        }
        for p in &gone {
            self.hints.file(p);
        }
        self.log.push(format!("{name}: rm {gone:?}"));
    }

    /// Many files rewritten on one side at once (past the threshold often), a few replaced
    /// by a folder: what an agent rewriting a tree does in WSL.
    fn mass_edit(&mut self, rng: &mut Rng, windows: bool) {
        let name = if windows { "windows" } else { "wsl" };
        let mut files: Vec<String> = self.side(windows).files.keys().cloned().collect();
        let n = files.len().min(3 + rng.below(8));
        let mut done = Vec::new();
        for _ in 0..n {
            let p = files.swap_remove(rng.below(files.len()));
            let id = self.fresh();
            let m = self.side(windows);
            if rng.chance(15) {
                m.remove_file(&p);
                m.dirs.insert(p.clone());
                m.write(&format!("{p}/b"), id);
                self.hints.gone(&p);
                done.push(format!("{p}->dir(+b={id})"));
            } else {
                m.write(&p, id);
                self.hints.file(&p);
                done.push(format!("{p}={id}"));
            }
        }
        self.log.push(format!("{name}: rewrite {done:?}"));
    }

    /// The other side replaces the folder holding a change of the lot `jumelle repair`
    /// held (pinned) by a file: the folder's other files become deletions the threshold
    /// would let through, while the pinned one is held whatever the threshold. The guard
    /// must hold them together (never half a replacement).
    fn replace_around_pinned(&mut self, rng: &mut Rng) {
        let Some(lot) = self.decisions.held.as_ref().filter(|h| h.pinned) else {
            return;
        };
        let around: Vec<(Side, String)> = (lot.paths.iter())
            .filter_map(|p| Some((p.side, p.path.rsplit_once('/')?.0.to_owned())))
            .collect();
        let Some((side, dir)) = rng.pick(&around) else {
            return;
        };
        let windows = side == Side::Wsl;
        let id = self.fresh();
        let m = self.side(windows);
        if !m.dirs.contains(&dir) {
            return;
        }
        m.remove_tree(&dir);
        m.write(&dir, id);
        self.hints.gone(&dir);
        count(&self.stats.replaced_around_pinned, 1);
        self.log.push(format!(
            "{}: dir->file {dir}={id} (around a pinned change)",
            side_of(windows)
        ));
    }

    /// The same new content written on both sides.
    fn same_edit(&mut self, rng: &mut Rng) {
        let p = random_path(rng);
        if !self.w.can_create_file(&p) || !self.l.can_create_file(&p) {
            return;
        }
        let id = self.fresh();
        let hints = vec![created(&self.w, &p, false), created(&self.l, &p, false)];
        self.w.write(&p, id);
        self.l.write(&p, id);
        self.hint(hints);
        self.log.push(format!("both: write {p}={id}"));
    }

    fn round(&mut self, rng: &mut Rng, round: Round) -> Result<Actions, String> {
        self.refused = false;
        if round.approve
            && let Some(named) = round.approve_lot
            && let Err(why) = self.decisions.waiting_lot(named)
        {
            // Refused before any scan, with the session's own rule: nothing changes.
            count(&self.stats.approvals_refused, 1);
            self.refused = true;
            self.log.push(format!("approve {named}: refused ({why})"));
            return Ok(Actions::default());
        }
        if round.approve
            && let Some(held) = &self.decisions.held
            && let Some(why) = mode_refuses(held, round.direction)
        {
            // Refused before any scan, as `Session::approve` does: nothing changes.
            count(&self.stats.approvals_refused_mode, 1);
            self.refused = true;
            self.log.push(format!("approve: refused ({why})"));
            return Ok(Actions::default());
        }
        let lot_before = self.decisions.held.clone();
        let stats = self.stats;
        // A repair-held deletion is the deletion repair held while both sides hold what
        // they held then; once either side changes the path, it is another question.
        {
            let ((w, wd), (l, ld)) = (self.w.view(None), self.l.view(None));
            self.repair_held.retain(|(_, path), states| {
                [scanned(&w, &wd, path), scanned(&l, &ld, path)] == *states
            });
        }
        let resolving = round.resolve.as_ref().map(|(path, keep)| {
            let record = self.decisions.frozen.get(path).cloned();
            (path.clone(), *keep, record)
        });
        let (scope, old_hints) = match &resolving {
            // Targeted at the path's folder; the watchers' hints wait for the next round.
            Some((path, _, _)) => {
                let mut scope = Scope::default();
                scope.add_shallow(path.rsplit_once('/').map_or("", |(dir, _)| dir));
                (Some(scope), Pending::default())
            }
            None => {
                let scope = (round.scoped && !round.approve && !self.hints.everything)
                    .then(|| self.hints.scope.clone());
                // The scan consumes the hints; a crash before the state is saved keeps them.
                (scope, std::mem::take(&mut self.hints))
            }
        };
        let ((mut wf, mut wd), (mut lf, mut ld)) =
            (self.w.view(scope.as_ref()), self.l.view(scope.as_ref()));
        // Paths a scan could not read, held at their agreed entry on both sides as the
        // controller does (`hold_unreadable`).
        let unreadable = if round.unreadable {
            self.unreadable(rng, [(&wf, &wd), (&lf, &ld)], resolving.is_none())
        } else {
            Vec::new()
        };
        // The frozen records of paths the scans cannot read: the round must keep them.
        let frozen_unread: Vec<FrozenRecord> = (unreadable.iter())
            .filter_map(|p| self.decisions.frozen.get(p).cloned())
            .collect();
        if !unreadable.is_empty() {
            count(&self.stats.unreadable, 1);
            self.log.push(format!("  unreadable {unreadable:?}"));
            let mut w = View {
                files: wf,
                dirs: wd,
            };
            let mut l = View {
                files: lf,
                dirs: ld,
            };
            hold_unreadable(
                self.agreed.as_ref(),
                &mut w,
                &mut l,
                unreadable.iter().map(String::as_str),
            );
            (wf, wd, lf, ld) = (w.files, w.dirs, l.files, l.dirs);
        }
        // What the disk holds before the round (after a reset, the state forgotten in
        // memory is still there until the round writes).
        let on_disk = self.read_back()?.0;
        let before = self.agreed.clone();
        // Recovery of interrupted lots, after full scans, with the controller's code.
        let mut recovered: Vec<Change> = Vec::new();
        let mut closes = 0;
        let mut recovered_lot = 0;
        if scope.is_none()
            && !self.open.is_empty()
            && let Some(agreed) = self.agreed.as_mut()
        {
            let view = |files: &Manifest, dirs: &BTreeSet<String>| View {
                files: files.clone(),
                dirs: dirs.clone(),
            };
            let lots = std::mem::take(&mut self.open);
            let ids: Vec<u64> = lots.iter().map(|l| l.lot).collect();
            let held: Vec<&str> = unreadable.iter().map(String::as_str).collect();
            let recovery =
                journal::recover_lots(lots, agreed, &view(&wf, &wd), &view(&lf, &ld), &held);
            count(&self.stats.lots_recovered, ids.len() - recovery.open.len());
            count(&self.stats.lots_kept_open, recovery.open.len());
            count(&self.stats.entries_recovered, recovery.entries.len());
            self.log.push(format!(
                "  recovered {ids:?}: {:?}, closes {}, still open {:?}",
                recovery.entries,
                recovery.closes,
                recovery.open.iter().map(|l| l.lot).collect::<Vec<_>>()
            ));
            (recovered, closes, recovered_lot) = (recovery.entries, recovery.closes, recovery.last);
            self.store.keep_open(&recovery.open);
            self.open = recovery.open;
        }
        let agreed = self.agreed.clone();
        let protection = Rc::clone(&self.protection);
        let rules = match &resolving {
            Some((path, keep, _)) => Rc::new((*self.rules).clone().resolve(
                path,
                match keep {
                    Side::Windows => Policy::AlphaWins,
                    Side::Wsl => Policy::BetaWins,
                },
            )),
            None => Rc::clone(&self.rules),
        };
        let only = resolving.as_ref().map(|(path, _, _)| path.as_str());
        if let Some((path, _, record)) = &resolving {
            // The controller checks the conflict is still as reported, changing nothing
            // otherwise.
            let Some(record) = record else {
                return Err(format!("resolve of {path}, which is not frozen"));
            };
            if !record.still_holds(&wf, &lf, agreed.as_ref()) {
                count(&self.stats.resolves_refused, 1);
                self.refused = true;
                self.log.push(format!("resolve {path}: refused (changed)"));
                return Ok(Actions::default());
            }
            count(&self.stats.resolves, 1);
        }
        let approved: Option<Approved> = if round.approve {
            self.decisions.held.as_ref().map(|h| h.approved())
        } else {
            None
        };
        if approved.is_some() {
            count(&self.stats.approvals, 1);
        }
        let pinned: Option<Approved> = self.decisions.held.as_ref().and_then(|h| h.pinned());
        if round.repair {
            count(&self.stats.repairs, 1);
        }
        let inputs = Inputs {
            agreed: agreed.as_ref(),
            windows: SideView {
                files: &wf,
                dirs: &wd,
            },
            wsl: SideView {
                files: &lf,
                dirs: &ld,
            },
            direction: round.direction,
            rules: &rules,
            only,
            approved: approved.as_ref(),
            pinned: pinned.as_ref(),
            protection: &protection,
            scope: scope.as_ref(),
            mass: if round.repair {
                MassDelete {
                    count: 0,
                    fraction: 0.0,
                }
            } else {
                self.mass
            },
            allow_mass_delete: round.allow,
        };
        let mut actions = reconcile(&inputs);
        // Settings files come from Windows (SPEC §9, ADR 0007): whatever the rule, mode
        // or round, no action writes a protected path on Windows.
        count(&stats.protected_checked, 1);
        let contested =
            (wf.keys().chain(lf.keys())).any(|p| protection.covers(p) && wf.get(p) != lf.get(p));
        count(&stats.protected_contested, usize::from(contested));
        if let Some(p) = (actions.displace_windows.iter().map(|d| d.path.as_str()))
            .chain((actions.move_windows.iter()).flat_map(|m| [m.from.as_str(), m.to.as_str()]))
            .chain(actions.rmdir_windows.iter().map(String::as_str))
            .chain(actions.mkdir_windows.iter().map(String::as_str))
            .chain(actions.pull.iter().map(|(p, _)| p.as_str()))
            .find(|p| protection.covers(p))
        {
            return Err(format!("a protected path is written on Windows: {p}"));
        }
        // Every deletion `jumelle repair` held, also of a lot replaced since: applied only
        // by an approval of a lot that holds it (or the option), never by the threshold.
        for ((side, path), states) in &self.repair_held {
            count(&stats.repair_held_checked, 1);
            let approved_here =
                (approved.as_ref()).is_some_and(|a| a.get(&(*side, path.clone())) == Some(states));
            if round.allow || approved_here {
                continue;
            }
            let displaced = match side {
                Side::Windows => &actions.displace_windows,
                Side::Wsl => &actions.displace_wsl,
            };
            if displaced.iter().any(|d| &d.path == path) {
                return Err(format!(
                    "a deletion repair held was applied unapproved: {path} on {side:?} (the \
                     lot waiting: {:?})",
                    self.decisions.held
                ));
            }
        }
        // A deletion `jumelle repair` held is applied by an approval (or the option) only:
        // while both sides hold what they held then, a round keeps it, whatever the
        // threshold (a normal round would apply those below it).
        if let Some(pinned) = &pinned
            && approved.is_none()
            && !round.allow
        {
            for ((side, path), states) in pinned {
                let now = [scanned(&wf, &wd, path), scanned(&lf, &ld, path)];
                if now != *states {
                    continue;
                }
                let (displaced, held_side) = match side {
                    Side::Windows => (&actions.displace_windows, Side::Windows),
                    Side::Wsl => (&actions.displace_wsl, Side::Wsl),
                };
                if displaced.iter().any(|d| &d.path == path) {
                    return Err(format!(
                        "a deletion repair held was applied unapproved: {path} on {side:?}"
                    ));
                }
                if actions
                    .held
                    .iter()
                    .any(|h| h.side == held_side && &h.path == path)
                {
                    count(&self.stats.pinned_kept, 1);
                }
            }
        }
        count(&self.stats.rounds, 1);
        count(&self.stats.actions, action_count(&actions));
        count(&self.stats.conflicts, actions.conflicts.len());
        count(
            &self.stats.rmdirs,
            actions.rmdir_windows.len() + actions.rmdir_wsl.len(),
        );
        count(
            &self.stats.moves,
            actions.move_windows.len() + actions.move_wsl.len(),
        );
        for d in actions.displace_windows.iter().chain(&actions.displace_wsl) {
            match d.store {
                Store::Trash => count(&self.stats.displaced_trash, 1),
                Store::Conflicts => count(&self.stats.displaced_conflicts, 1),
            }
        }
        count(
            &self.stats.mass_held,
            actions
                .skipped
                .iter()
                .filter(|s| s.reason == SkipReason::MassDeletion)
                .count(),
        );

        if scope.is_none()
            && self.agreed.is_none()
            && wd == self.w.dirs_of_unprotected(&protection)
            && ld == self.l.dirs_of_unprotected(&protection)
        {
            let p = plan(&wf, &lf, round.direction, &protection);
            count(&self.stats.first_sync_compared, 1);
            if (&p.pull, &p.push, &p.conflicts, &p.skipped)
                != (
                    &actions.pull,
                    &actions.push,
                    &actions.conflicts,
                    &actions.skipped,
                )
            {
                return Err(format!(
                    "first sync differs from plan():\n plan {p:?}\n reconcile {actions:?}"
                ));
            }
        }
        if let Some(agreed) = &agreed {
            let limit = self.mass.threshold(agreed.files.len());
            let now = |path: &str| [scanned(&wf, &wd, path), scanned(&lf, &ld, path)];
            let mut over = false;
            let mut exempt_applied = false;
            for (side, list, copied, mkdirs) in [
                (
                    Side::Windows,
                    &actions.displace_windows,
                    &actions.pull,
                    &actions.mkdir_windows,
                ),
                (
                    Side::Wsl,
                    &actions.displace_wsl,
                    &actions.push,
                    &actions.mkdir_wsl,
                ),
            ] {
                let replaced = |d: &&Displace| {
                    copied.iter().any(|(p, _)| *p == d.path) || mkdirs.contains(&d.path)
                };
                let deletions: Vec<&String> = list
                    .iter()
                    .filter(|d| !replaced(d))
                    .map(|d| &d.path)
                    .collect();
                // Approved: held by the lot, and both sides still hold what was held.
                let exempt = |path: &String| {
                    approved
                        .as_ref()
                        .is_some_and(|a| a.get(&(side, path.clone())) == Some(&now(path)))
                };
                let counted = deletions.iter().filter(|p| !exempt(p)).count();
                let approved_here = deletions.len() - counted;
                count(&self.stats.approved_deletions, approved_here);
                if !round.allow && counted > limit {
                    return Err(format!(
                        "I6: {counted} unapproved deletions on {side}, limit {limit}"
                    ));
                }
                // ADR 0021: on Windows, every displaced file counts (deleted or overwritten
                // by WSL's version or a folder; a move is no displacement).
                let guarded: Vec<&String> = if side == Side::Windows {
                    list.iter().map(|d| &d.path).collect()
                } else {
                    deletions
                };
                let counted = guarded.iter().filter(|p| !exempt(p)).count();
                let approved_here = guarded.len() - counted;
                if side == Side::Windows {
                    let overwrites = list.iter().filter(replaced);
                    count(
                        &self.stats.approved_overwrites,
                        overwrites.filter(|d| exempt(&d.path)).count(),
                    );
                }
                if !round.allow && counted > limit {
                    return Err(format!(
                        "mass-change guard: {counted} unapproved Windows files displaced \
                         (deleted or overwritten) on {side}, limit {limit}"
                    ));
                }
                over |= guarded.len() > limit;
                exempt_applied |= approved_here > 0 && guarded.len() > limit;
            }
            if actions.mass_approved && !(round.allow || approved.is_some()) {
                return Err("mass_approved without approval".into());
            }
            if !round.allow && !actions.mass_approved && exempt_applied {
                return Err("approved deletions past the threshold, mass_approved false".into());
            }
            if round.allow && over && !actions.mass_approved {
                return Err("deletions past the threshold approved, mass_approved false".into());
            }
            // The option applying a change `jumelle repair` held is an approval too: the
            // intent records it, and a one-round approval is used up (ADR 0021).
            let pinned_applied = (pinned.iter().flatten()).any(|((side, path), states)| {
                let displaced = match side {
                    Side::Windows => &actions.displace_windows,
                    Side::Wsl => &actions.displace_wsl,
                };
                *states == now(path) && displaced.iter().any(|d| &d.path == path)
            });
            if round.allow && pinned_applied && !actions.mass_approved {
                return Err(
                    "a repair-held change applied by the option, mass_approved false".into(),
                );
            }
            // Held changes name what both sides hold now, and what they would have done.
            for h in &actions.held {
                if h.states != now(&h.path) {
                    return Err(format!("held {h:?}: the sides hold {:?}", now(&h.path)));
                }
                if h.kind == HeldKind::Overwrite {
                    count(&self.stats.held_overwrites, 1);
                    if h.states[1] == Some(Entry::Dir) {
                        count(&self.stats.held_folder_replacements, 1);
                    }
                    if h.side != Side::Windows || h.states[1].is_none() {
                        return Err(format!("held overwrite {h:?} of no Windows file"));
                    }
                }
            }
            // A held overwrite leaves both sides as they are (so the agreed entry too).
            for h in actions
                .held
                .iter()
                .filter(|h| h.kind == HeldKind::Overwrite)
            {
                if action_paths(&actions).any(|p| p == h.path) {
                    return Err(format!("held overwrite {h:?}, yet the round acts there"));
                }
            }
            if !actions.held.is_empty() {
                self.check_never_half_held(&inputs, &actions)?;
            }
            // An approval that finds a held overwrite's WSL version changed does not
            // apply that version as approved.
            if let Some(lot) = self.decisions.held.as_ref().filter(|_| approved.is_some()) {
                for p in lot.paths.iter().filter(|p| p.kind == HeldKind::Overwrite) {
                    if now(&p.path)[1] != p.states[1] {
                        count(&self.stats.changed_before_approval, 1);
                    }
                }
            }
            // Rounds the guard held because of overwrites: the deletions alone were within
            // the threshold.
            let windows_held = actions.held.iter().filter(|h| h.side == Side::Windows);
            let deletions_held = (windows_held.clone())
                .filter(|h| h.kind == HeldKind::Deletion)
                .count();
            if !round.repair && windows_held.count() > limit && deletions_held <= limit {
                count(&self.stats.overwrites_past_limit, 1);
            }
            if round.allow && !actions.held.is_empty() {
                return Err("deletions held although approved".into());
            }
            // Frozen conflicts follow their rule and name both versions.
            for f in &actions.frozen {
                let versions = [wf.get(&f.path), lf.get(&f.path)];
                if versions != [Some(&f.versions[0]), Some(&f.versions[1])]
                    || rules.decide(&f.path).0 != Policy::Freeze
                    || f.agreed != agreed_state(Some(agreed), &f.path)
                {
                    return Err(format!("frozen {f:?}: sides hold {versions:?}"));
                }
            }
            count(&self.stats.frozen, actions.frozen.len());
        } else if actions.mass_approved || !actions.held.is_empty() || !actions.frozen.is_empty() {
            return Err("a first sync approved, held or froze something".into());
        }
        if self.agreed.is_none()
            && !(actions.displace_windows.is_empty()
                && actions.displace_wsl.is_empty()
                && actions.move_windows.is_empty()
                && actions.move_wsl.is_empty())
        {
            return Err("displacement or move without agreed state".into());
        }

        // The journal, as the controller writes it: recovery, then the intent before any
        // action. A crash may hit any write or fall between any two actions.
        let total = action_count(&actions);
        let decided = Decided::new(scope.as_ref(), only, unreadable.iter().map(String::as_str));
        let held = held_round(
            self.decisions.held.as_ref(),
            &actions,
            scope.is_none(),
            round.direction,
            &decided,
            |path| [scanned(&wf, &wd, path), scanned(&lf, &ld, path)],
            round.repair,
        );
        if round.crash {
            // Each action, the recovery, intent and commit writes, the progress batches,
            // and the decisions file.
            let events = total + 4 + actions.pull.len() / self.progress_batch;
            let disk = self.store.disk_mut();
            disk.crash_in = Some(rng.below(events + 1));
            disk.tear = rng.next();
            // Half the crashes are power cuts: what this round wrote to the journal without
            // flushing it is lost (what earlier rounds wrote is taken as written back by
            // the system since).
            disk.power_cut = rng.chance(50);
            disk.flushed = disk.journal.clone();
        }
        let snapshots = self.store.disk_mut().snapshots;
        let first = agreed.is_none();
        let targets = if first {
            Vec::new()
        } else {
            journal::changes(agreed.as_ref(), &actions, &HashSet::new())
        };
        let (mut early, now) = Early::new(&actions, &targets);
        let mut crash: Option<&AtomicUsize> = None;
        if self.store.progress(recovered_lot, &recovered).is_err() {
            crash = Some(&self.stats.crash_early);
        }
        let mut lot = None;
        // Held deletions other than the waiting lot's make a new lot, numbered by an
        // intent written even if nothing else changes.
        if crash.is_none() && (total > 0 || held.change == HeldChange::New) {
            let intent = Intent {
                first,
                mass_approved: actions.mass_approved,
                summary: Summary::of(&actions),
                targets: targets.clone(),
            };
            match self
                .store
                .begin(agreed.clone().map(saved).as_ref(), intent, &now)
            {
                Ok(l) => {
                    if l <= self.max_lot {
                        return Err(format!(
                            "lot id {l} issued again (ids up to {} were issued)",
                            self.max_lot
                        ));
                    }
                    self.max_lot = l;
                    lot = Some(l);
                }
                Err(_) => crash = Some(&self.stats.crash_early),
            }
        }

        if round.concurrent {
            let windows = rng.chance(50);
            self.outside(rng, windows);
            self.log.push("  (concurrent with the round)".into());
        }
        let strict = !round.concurrent;
        let tracker = (lot.is_some() && !first).then_some(&mut early);
        let outcome = if crash.is_some() {
            None
        } else {
            self.apply(&actions, strict, rng, tracker, lot.unwrap_or(0))
                .map_err(|e| {
                    let ids = |m: &Manifest| -> Vec<(String, u64)> {
                        m.iter().map(|(p, v)| (p.clone(), v.len)).collect()
                    };
                    format!(
                        "{e}
 scope {:?}
 real windows {:?} {:?}
 real wsl {:?} {:?}
                  windows {:?} {:?}
 wsl {:?} {:?}
 agreed {:?}
 actions {:?}",
                        scope,
                        self.w.files,
                        self.w.dirs,
                        self.l.files,
                        self.l.dirs,
                        ids(&wf),
                        wd,
                        ids(&lf),
                        ld,
                        agreed.as_ref().map(|a| (ids(&a.files), &a.dirs)),
                        (
                            &actions.displace_windows,
                            &actions.displace_wsl,
                            &actions.move_windows,
                            &actions.move_wsl,
                            &actions.rmdir_windows,
                            &actions.rmdir_wsl,
                            &actions.mkdir_windows,
                            &actions.mkdir_wsl,
                            ids(&actions.pull.iter().cloned().collect()),
                            ids(&actions.push.iter().cloned().collect()),
                            &actions.skipped
                        ),
                    )
                })?
        };
        if outcome.is_none() && crash.is_none() {
            crash = Some(&self.stats.crash_apply);
        }
        let mut next = None;
        let mut failed = HashSet::new();
        // Folders released from the agreed state although they stay on one side.
        let mut released: BTreeSet<String> = BTreeSet::new();
        if let Some((done_failed, reported)) = outcome {
            released.extend(
                (reported.iter())
                    .filter(|k| k.detail == KEPT_FOLDER)
                    .map(|k| k.path.clone()),
            );
            failed = done_failed;
            count(&self.stats.refused_concurrent, failed.len());
            // As the controller does after `settle`: an unreadable path keeps its entry.
            failed.extend(unreadable.iter().cloned());
            actions.skipped.extend(
                (unreadable.iter())
                    .map(|p| Skipped::new(p, Side::Windows, SkipReason::Io, "unreadable")),
            );
            // Reported as the controller does (a released folder only this once).
            actions.skipped.extend(reported);
            let entries = journal::changes(agreed.as_ref(), &actions, &failed);
            let n = next_agreed(&inputs, &actions, &failed);
            let mut check = agreed.clone().unwrap_or_default();
            journal::apply(&mut check, &entries);
            if check != n {
                return Err(format!(
                    "journal: the round's entries {entries:?} do not give next_agreed"
                ));
            }
            if self
                .store
                .commit(first, lot, closes, &entries, &saved(n.clone()))
                .is_err()
            {
                crash = Some(&self.stats.crash_commit);
            }
            next = Some(n);
        }
        if crash.is_none() {
            // As the controller does after the commit, with the same function.
            let mut d = self.decisions.clone();
            let mut no_lot = false;
            let new_id = || {
                no_lot = lot.is_none();
                lot.unwrap_or(0)
            };
            let changed = d.record_round(&rules, &actions, &held, new_id, 0, &decided)
                || self.decisions_dirty;
            if no_lot {
                return Err("a new held lot without an intent".into());
            }
            if changed && self.store.save_decisions(&d).is_err() {
                crash = Some(&self.stats.crash_commit);
            } else {
                if held.change == HeldChange::New {
                    count(&self.stats.lots_held, 1);
                    self.max_held = self.max_held.max(lot.unwrap_or(0));
                }
                self.decisions = d;
                self.decisions_dirty = false;
                if let Some(lot) = self.decisions.held.as_ref().filter(|h| h.pinned) {
                    for p in &lot.paths {
                        self.repair_held.insert((p.side, p.path.clone()), p.states);
                    }
                }
                for f in &frozen_unread {
                    if self.decisions.frozen.get(&f.path) != Some(f) {
                        return Err(format!(
                            "frozen conflict {} dropped by a round that could not read it: {:?}",
                            f.path,
                            self.decisions.frozen.get(&f.path)
                        ));
                    }
                    count(&self.stats.frozen_kept_unreadable, 1);
                }
                // A restricted mode neither applies nor forgets the lot's deletions on the
                // side it does not write: while all of them stay queued and the guard held
                // exactly the rest again, the lot keeps its id for a later approval.
                if let Some(before) = &lot_before {
                    let (written, waiting): (Vec<_>, Vec<_>) =
                        (before.paths.iter()).partition(|p| round.direction.allows(p.side));
                    let queued = |p: &&crate::decisions::HeldPath| {
                        actions.queued.contains(&(p.side, p.path.clone()))
                    };
                    if scope.is_none()
                        && !waiting.is_empty()
                        && waiting.iter().all(queued)
                        && written.into_iter().eq(actions.held.iter())
                    {
                        if self.decisions.held.as_ref().map(|h| h.id) != Some(before.id) {
                            return Err(format!(
                                "held lot {} dropped while its deletions were only queued \
                                 ({:?}): now {:?}",
                                before.id,
                                round.direction,
                                self.decisions.held.as_ref().map(|h| h.id)
                            ));
                        }
                        count(&self.stats.lots_kept_queued, 1);
                    }
                }
            }
        }
        self.store.disk_mut().crash_in = None;
        self.log.push(format!(
            "round {:?}{} allow={} -> {} actions, lot {lot:?}{}{}",
            round.direction,
            match &scope {
                Some(s) => format!(" scope {:?} {:?}", s.shallow, s.deep),
                None => String::new(),
            },
            round.allow,
            total,
            match crash {
                Some(c) if std::ptr::eq(c, &self.stats.crash_early) =>
                    " (crashed before the actions)",
                Some(c) if std::ptr::eq(c, &self.stats.crash_apply) =>
                    " (crashed during the apply)",
                Some(_) => " (crashed after the actions)",
                None => "",
            },
            if failed.is_empty() {
                String::new()
            } else {
                format!(" failed {failed:?}")
            }
        ));
        count(
            &stats.compactions,
            (self.store.disk_mut().snapshots).saturating_sub(snapshots),
        );
        match crash {
            Some(point) => {
                count(&self.stats.crashes, 1);
                count(point, 1);
                count(
                    &self.stats.power_cuts,
                    usize::from(self.store.disk_mut().power_cut),
                );
                self.hints.merge(&old_hints);
                // A restarted controller reads the state back from the disk.
                let (back, open, store, torn, decisions) = self.read_back()?;
                count(&self.stats.torn, usize::from(torn));
                check_read_back(
                    back.as_ref(),
                    first,
                    [on_disk.as_ref(), before.as_ref()],
                    &targets,
                    &recovered,
                    next.as_ref(),
                )?;
                if !round.concurrent && !first {
                    count(&self.stats.checked_true, 1);
                    let (w, l) = (self.w.view(None), self.l.view(None));
                    check_true(
                        back.as_ref(),
                        [on_disk.as_ref(), before.as_ref()],
                        [(&w.0, &w.1), (&l.0, &l.1)],
                        &released,
                    )?;
                }
                self.log.push(format!(
                    "  read back: open lots {:?}",
                    open.iter().map(|l| l.lot).collect::<Vec<_>>()
                ));
                self.agreed = back;
                self.open = open;
                self.store = store;
                self.decisions = decisions;
                self.decisions_dirty = false;
            }
            None => {
                self.agreed = next;
                let (back, open, store, _, decisions) = self.read_back()?;
                if decisions != self.decisions {
                    return Err(format!(
                        "decisions: read back {decisions:?}, in memory {:?}",
                        self.decisions
                    ));
                }
                if back != self.agreed {
                    return Err(format!(
                        "journal: read back {back:?}, in memory {:?}",
                        self.agreed
                    ));
                }
                let lots = |o: &[OpenLot]| o.iter().map(|l| l.lot).collect::<Vec<_>>();
                if lots(&open) != lots(&self.open) {
                    return Err(format!(
                        "journal: open lots read back {:?}, in memory {:?}",
                        lots(&open),
                        lots(&self.open)
                    ));
                }
                // Sometimes the controller restarts between rounds.
                if rng.chance(20) {
                    self.store = store;
                }
            }
        }
        self.w.check_no_loss("windows")?;
        self.l.check_no_loss("wsl")?;
        if crash.is_none() && !round.concurrent && round.direction == Direction::Both {
            self.check_conflict_winners(&rules, &actions, &wf, &lf, agreed.is_none())?;
        }
        if let Some((path, keep, Some(record))) = &resolving
            && crash.is_none()
            && !round.concurrent
        {
            let kept = id_of(&record.versions[usize::from(*keep == Side::Wsl)]);
            let both = (self.w.files.get(path), self.l.files.get(path));
            if both != (Some(&kept), Some(&kept)) || self.decisions.frozen.contains_key(path) {
                return Err(format!(
                    "resolve {path} keeping {keep}: sides hold {both:?}, frozen {:?}",
                    self.decisions.frozen.get(path)
                ));
            }
        }
        Ok(actions)
    }

    /// Sometimes, the paths a full scan could not read: the whole tree or some entries
    /// (and what is below them), where both trees hold exactly the agreed state, so that no
    /// action the round plans meets content the scans missed (the controller reports
    /// that case as a failure the model does not reproduce).
    ///
    /// With `frozen`, sometimes also the path of a frozen conflict (a hostile peer can
    /// report any path as unreadable): no action meets it either way, its two versions
    /// stay where they are, and the round must keep its record.
    fn unreadable(
        &self,
        rng: &mut Rng,
        views: [(&Manifest, &BTreeSet<String>); 2],
        frozen: bool,
    ) -> Vec<String> {
        let Some(agreed) = &self.agreed else {
            return Vec::new();
        };
        if frozen && rng.chance(80) {
            // Only where no action can meet the hidden file either: no other path in any
            // spelling of it or below one (a creation there clashes with the file the
            // scan missed, which the controller reports as a failure).
            let clash = |p: &str| {
                let (k, below) = (fold(p), format!("{}/", fold(p)));
                (agreed.files.keys().chain(&agreed.dirs))
                    .chain(views.iter().flat_map(|(f, d)| f.keys().chain(d.iter())))
                    .any(|q| q != p && (fold(q) == k || fold(q).starts_with(&below)))
            };
            let files: Vec<&String> = (self.decisions.frozen.keys())
                .filter(|p| views.iter().all(|(f, _)| f.contains_key(*p)) && !clash(p))
                .collect();
            if let Some(p) = rng.pick(&files) {
                return vec![p.clone()];
            }
        }
        let quiet = |p: &str| {
            let below = |q: &str| p.is_empty() || q == p || under(q, p);
            let all = (agreed.files.keys().chain(&agreed.dirs))
                .chain(views.iter().flat_map(|(f, d)| f.keys().chain(d.iter())))
                .filter(|q| below(q));
            all.into_iter().all(|q| {
                let want = agreed_state(Some(agreed), q);
                views.iter().all(|(f, d)| scanned(f, d, q) == want)
            })
        };
        if rng.chance(20) {
            return if quiet("") {
                vec![String::new()]
            } else {
                Vec::new()
            };
        }
        let paths: Vec<&String> = agreed.files.keys().chain(&agreed.dirs).collect();
        let mut out = Vec::new();
        for _ in 0..1 + rng.below(2) {
            if let Some(p) = rng.pick(&paths).filter(|p| quiet(p)) {
                out.push(p.clone());
            }
        }
        out
    }

    /// Reads the state back from the simulated disk, as a restarted controller would:
    /// the agreed state, the open lots, a store to continue with, and whether something
    /// was ignored (a torn or damaged tail).
    fn read_back(&self) -> Result<ReadBack, String> {
        let mut disk = self.store.clone().into_disk();
        disk.crash_in = None;
        let (mut store, loaded) =
            StateStore::open(disk).map_err(|e| format!("journal: state unreadable: {e}"))?;
        store.compact_at = self.store.compact_at;
        if let Some(s) = &loaded.saved
            && (s.windows_id, s.wsl_id) != IDS
        {
            return Err("journal: tree identities changed".into());
        }
        let torn = loaded.note.is_some();
        let (decisions, dirty) = store
            .load_decisions(loaded.saved.is_some())
            .map_err(|e| format!("decisions unreadable: {e}"))?;
        if dirty {
            // As the controller does when it opens: what no longer applies is dropped.
            store
                .save_decisions(&decisions)
                .map_err(|e| format!("decisions not saved: {e}"))?;
        }
        if let Some(h) = &decisions.held
            && h.id >= store.next_seq()
        {
            return Err(format!("held lot {} not below the next lot id", h.id));
        }
        Ok((
            loaded.saved.map(|s| s.agreed),
            loaded.open,
            store,
            torn,
            decisions,
        ))
    }

    /// Damages a file between rounds, then restarts the controller. A flipped byte in
    /// a journal record's checksum or body keeps the numbers of the complete records
    /// after it; damage elsewhere (a record's length, the header, the snapshot, an
    /// outside truncation) may lose numbers, but never those of held lots (the decisions
    /// file keeps the highest).
    fn damage(&mut self, rng: &mut Rng) -> Result<(), String> {
        let kind = rng.below(4);
        let disk = self.store.disk_mut();
        let file = match kind {
            0 | 1 => &mut disk.journal,
            2 => &mut disk.snapshot,
            _ => &mut disk.decisions,
        };
        let Some(bytes) = file.as_mut().filter(|b| !b.is_empty()) else {
            return Ok(());
        };
        let i = rng.below(bytes.len());
        if i == 7 && kind != 1 {
            // A format version byte: a newer format is refused, by design.
            return Ok(());
        }
        // The numbers that must not be issued again: below every record that stays
        // readable or is walked past.
        let mut floor = self.max_held;
        if kind == 1 {
            bytes.truncate(i);
        } else {
            if kind == 0 {
                let layout = journal_layout(bytes);
                let seqs = |records: &[(usize, usize, u64, bool)]| {
                    (records.iter().filter(|r| r.3))
                        .map(|r| r.2)
                        .max()
                        .unwrap_or(0)
                };
                floor = floor.max(
                    match layout
                        .iter()
                        .position(|&(start, end, _, _)| start <= i && i < end)
                    {
                        // In a record's checksum or body: walked past, the records after
                        // it still count.
                        Some(h) if i >= layout[h].0 + 4 => {
                            seqs(&layout[..h]).max(seqs(&layout[h + 1..]))
                        }
                        // In its length: what follows cannot be framed.
                        Some(h) => seqs(&layout[..h]),
                        // The header: counted as all it could hide.
                        None => seqs(&layout),
                    },
                );
            }
            bytes[i] ^= 1 << rng.below(8);
        }
        // Damage from outside is on the disk: a later power cut does not undo it.
        disk.flushed = disk.journal.clone();
        count(&self.stats.damaged, 1);
        self.log.push(format!(
            "-- damaged the {} at byte {i}",
            ["journal", "journal (truncated)", "snapshot", "decisions"][kind]
        ));
        let (back, open, store, _, decisions) = self.read_back()?;
        if store.next_seq() <= floor {
            return Err(format!(
                "after damage the next lot id {} is not above {floor} (held lots up to {})",
                store.next_seq(),
                self.max_held
            ));
        }
        if kind == 3 {
            // The decisions file no longer protects held lot ids; the journal still does.
            self.max_held = decisions.last_lot;
        } else {
            self.max_lot = floor;
        }
        // A repair-held deletion is protected by the decisions file: lost with it.
        let pinned = decisions.held.as_ref().filter(|h| h.pinned);
        self.repair_held.retain(|(side, path), states| {
            pinned.is_some_and(|h| {
                (h.paths.iter()).any(|p| (p.side, &p.path, &p.states) == (*side, path, &*states))
            })
        });
        self.agreed = back;
        self.open = open;
        self.store = store;
        self.decisions = decisions;
        self.decisions_dirty = false;
        Ok(())
    }

    /// `--reset-state`: no agreed state in memory; the files are only replaced by the
    /// next round's writes.
    fn reset_state(&mut self) {
        let compact_at = self.store.compact_at;
        let disk = self.store.clone().into_disk();
        self.store = StateStore::open_fresh(disk).unwrap();
        self.store.compact_at = compact_at;
        self.agreed = None;
        self.open.clear();
        // As at the opening of a session with `--reset-state`: only the lot numbering of
        // what waited for the user is kept.
        let (decisions, dirty) = self.store.load_decisions(false).unwrap();
        self.decisions = decisions;
        self.decisions_dirty = dirty;
        self.repair_held.clear();
    }

    /// A file conflict decided by the policy leaves the winner on both sides and the
    /// loser in the loser's conflicts store.
    /// A file/folder replacement is never half held: the plan without the guard (the same
    /// inputs, approved) tells which paths change type on each side; a held change at or
    /// below such a path means that side displaces nothing at or below it.
    fn check_never_half_held(&self, inputs: &Inputs, actions: &Actions) -> Result<(), String> {
        let unguarded = reconcile(&Inputs {
            allow_mass_delete: true,
            ..*inputs
        });
        for (side, displaced, rmdir, mkdir, copies) in [
            (
                Side::Windows,
                &unguarded.displace_windows,
                &unguarded.rmdir_windows,
                &unguarded.mkdir_windows,
                &unguarded.pull,
            ),
            (
                Side::Wsl,
                &unguarded.displace_wsl,
                &unguarded.rmdir_wsl,
                &unguarded.mkdir_wsl,
                &unguarded.push,
            ),
        ] {
            // A folder becoming a file, or a file becoming a folder.
            let roots: BTreeSet<&str> = (rmdir.iter())
                .filter(|p| copies.iter().any(|(c, _)| c == *p))
                .map(String::as_str)
                .chain(
                    (displaced.iter())
                        .filter(|d| mkdir.contains(&d.path))
                        .map(|d| d.path.as_str()),
                )
                .collect();
            let done = match side {
                Side::Windows => &actions.displace_windows,
                Side::Wsl => &actions.displace_wsl,
            };
            for h in actions.held.iter().filter(|h| h.side == side) {
                for root in ancestors(&h.path).chain([h.path.as_str()]) {
                    if !roots.contains(root) {
                        continue;
                    }
                    count(&self.stats.half_held_checked, 1);
                    if let Some(d) = done.iter().find(|d| d.path == root || under(&d.path, root)) {
                        return Err(format!(
                            "half held: {h:?} is held below {root}, whose type changes on \
                             {side:?}, yet {} is displaced there",
                            d.path
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn check_conflict_winners(
        &self,
        rules: &Rules,
        a: &Actions,
        wf: &Manifest,
        lf: &Manifest,
        first: bool,
    ) -> Result<(), String> {
        for path in &a.conflicts {
            let (Some(w), Some(l)) = (wf.get(path), lf.get(path)) else {
                continue;
            };
            // Reported instead (a protected file restored from Windows, a refused copy).
            if a.skipped.iter().any(|s| s.path == *path) {
                continue;
            }
            // Without agreed state conflicts are left alone, as in 0.2.
            let policy = if first {
                Policy::Freeze
            } else {
                rules.decide(path).0
            };
            let (winner, loser, loser_side) = match policy {
                Policy::AlphaWins => (w, l, &self.l),
                Policy::BetaWins => (l, w, &self.w),
                Policy::Freeze => {
                    if self.w.files.get(path) != Some(&id_of(w))
                        || self.l.files.get(path) != Some(&id_of(l))
                    {
                        return Err(format!("frozen conflict {path} was written"));
                    }
                    continue;
                }
            };
            let both = (self.w.files.get(path), self.l.files.get(path));
            if both != (Some(&id_of(winner)), Some(&id_of(winner))) {
                return Err(format!(
                    "conflict {path}: winner {} expected on both sides, found {both:?}",
                    id_of(winner)
                ));
            }
            if !loser_side
                .conflicts
                .iter()
                .any(|(p, id)| p == path && *id == id_of(loser))
            {
                return Err(format!(
                    "conflict {path}: loser {} not preserved",
                    id_of(loser)
                ));
            }
        }
        Ok(())
    }

    /// Applies the actions in the documented order on each side, the two sides
    /// interleaved at random (they run concurrently), and journals the Windows side's
    /// progress like the controller: once its steps before copies are done, then per
    /// batch of copies to Windows. `Ok(None)`: a crash stopped it.
    fn apply(
        &mut self,
        a: &Actions,
        strict: bool,
        rng: &mut Rng,
        mut tracker: Option<&mut Early>,
        lot: u64,
    ) -> Result<Option<Executed>, String> {
        enum Op<'a> {
            Displace(bool, &'a Displace),
            Move(bool, &'a Move),
            Rmdir(bool, usize, &'a str),
            Mkdir(bool, &'a str),
            Publish(bool, &'a str, &'a Version),
        }
        let side_ops = |w: bool| -> Vec<Op> {
            let (displace, moves, rmdir, mkdir, copies) = if w {
                (
                    &a.displace_windows,
                    &a.move_windows,
                    &a.rmdir_windows,
                    &a.mkdir_windows,
                    &a.pull,
                )
            } else {
                (
                    &a.displace_wsl,
                    &a.move_wsl,
                    &a.rmdir_wsl,
                    &a.mkdir_wsl,
                    &a.push,
                )
            };
            (displace.iter().map(|d| Op::Displace(w, d)))
                .chain(moves.iter().map(|m| Op::Move(w, m)))
                .chain(rmdir.iter().enumerate().map(|(i, p)| Op::Rmdir(w, i, p)))
                .chain(mkdir.iter().map(|p| Op::Mkdir(w, p)))
                .chain(copies.iter().map(|(p, v)| Op::Publish(w, p, v)))
                .collect()
        };
        let (mut windows_ops, mut wsl_ops) =
            (side_ops(true).into_iter(), side_ops(false).into_iter());
        let mut ops = Vec::new();
        loop {
            let op = if rng.chance(50) {
                windows_ops.next().or_else(|| wsl_ops.next())
            } else {
                wsl_ops.next().or_else(|| windows_ops.next())
            };
            match op {
                Some(op) => ops.push(op),
                None => break,
            }
        }
        let structural = a.displace_windows.len()
            + a.move_windows.len()
            + a.rmdir_windows.len()
            + a.mkdir_windows.len();
        // The outcomes of both sides, as the controller gets them (`Applied` from the
        // Windows steps, the peer's lists), for `settle`.
        let mut done = Done {
            displaced: [Vec::new(), Vec::new()],
            moved: [Vec::new(), Vec::new()],
            rmdir: [Vec::new(), Vec::new()],
            mkdir: [Vec::new(), Vec::new()],
            copied: [Vec::new(), Vec::new()],
        };
        let applied = |done: &Done| Applied {
            displaced: done.displaced[0].clone(),
            moved: done.moved[0].clone(),
            rmdir: done.rmdir[0].clone(),
            mkdir: done.mkdir[0].clone(),
        };
        let structural_done = |done: &Done| {
            done.displaced[0].len()
                + done.moved[0].len()
                + done.rmdir[0].len()
                + done.mkdir[0].len()
        };
        let mut pending: Vec<Change> = Vec::new();
        let mut pulls_left = a.pull.len();
        // What the model expects `settle` to find.
        let mut failed = HashSet::new();
        // Per side (`[windows, wsl]`): removals refused because the folder is not empty.
        let mut not_empty: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
        for op in ops {
            if self.store.disk_mut().tick() {
                // Sometimes the Windows steps stopped part way: what completed is
                // recorded from the partial outcomes before the process dies (the
                // controller's `Early::after_apply` handles steps without an outcome).
                let so_far = structural_done(&done);
                if let Some(t) = tracker.as_deref_mut()
                    && so_far > 0
                    && so_far < structural
                    && rng.chance(50)
                {
                    let entries = t.after_apply(a, &applied(&done));
                    count(&self.stats.partial_applied, 1);
                    if !entries.is_empty() {
                        count(&self.stats.progress_records, 1);
                        let _ = self.store.progress(lot, &entries);
                    }
                }
                return Ok(None);
            }
            let windows = match op {
                Op::Displace(w, _)
                | Op::Move(w, _)
                | Op::Rmdir(w, ..)
                | Op::Mkdir(w, _)
                | Op::Publish(w, ..) => w,
            };
            let rmdir_index = match op {
                Op::Rmdir(_, i, _) => Some(i),
                _ => None,
            };
            // A race with a concurrent change, possible only when there is one.
            let race = !strict && rng.chance(40);
            let (path, did) = match op {
                Op::Displace(w, d) => (d.path.as_str(), self.side(w).displace(d, race)),
                Op::Move(w, m) => {
                    let did = self.side(w).mv(m, race);
                    if !matches!(did, Did::Done) {
                        // Both halves of a failed move keep their previous state.
                        failed.insert(m.to.clone());
                        failed.insert(m.from.clone());
                    }
                    (m.from.as_str(), did)
                }
                Op::Rmdir(w, _, p) => (p, self.side(w).rmdir(p).into()),
                Op::Mkdir(w, p) => (p, self.side(w).mkdir(p).into()),
                Op::Publish(w, p, v) => (p, self.side(w).publish(p, v).into()),
            };
            let s = usize::from(!windows);
            let outcome: Outcome = match &did {
                // Every refused removal of a folder that is not empty reads the same.
                Did::Refused(e) if e.contains("not empty") => {
                    Some((SkipReason::Changed, NOT_EMPTY.into()))
                }
                // The reasons the executors give (`apply::create_one`, publishing).
                Did::Refused(e) if e.contains("case clash") => {
                    Some((SkipReason::CaseCollision, e.clone()))
                }
                Did::Refused(e) if e.contains("a file is") => {
                    Some((SkipReason::TypeConflict, e.clone()))
                }
                Did::Refused(e) if e.ends_with(": exists") => Some((SkipReason::Exists, e.clone())),
                Did::Refused(e) => Some((SkipReason::Changed, e.clone())),
                _ => None,
            };
            let kept = format!(".jumelle/conflicts/b/{path}");
            match op {
                Op::Displace(..) => done.displaced[s].push(match &did {
                    Did::Done => DisplaceReply::Moved(kept),
                    Did::Gone => DisplaceReply::Gone,
                    Did::Unexpected => DisplaceReply::Unexpected(kept),
                    Did::Refused(e) => DisplaceReply::Failed(SkipReason::Changed, e.clone()),
                }),
                Op::Move(..) => done.moved[s].push(match &did {
                    Did::Done | Did::Gone => MoveReply::Moved,
                    Did::Unexpected => MoveReply::Unexpected,
                    Did::Refused(e) => MoveReply::Failed(SkipReason::Changed, e.clone()),
                }),
                Op::Rmdir(..) => done.rmdir[s].push(outcome),
                Op::Mkdir(..) => done.mkdir[s].push(outcome),
                Op::Publish(..) => {
                    done.copied[s].push(outcome);
                    if windows {
                        pulls_left -= 1;
                        if matches!(did, Did::Done)
                            && let Some(entry) = tracker.as_ref().and_then(|t| t.after_pull(path))
                        {
                            pending.push(entry);
                        }
                    }
                }
            }
            if let Did::Unexpected = did {
                // Preserved, but not the version planned for: the next round decides.
                failed.insert(path.to_owned());
            }
            'refused: {
                let Did::Refused(e) = did else {
                    break 'refused;
                };
                let list = if windows {
                    &a.rmdir_windows
                } else {
                    &a.rmdir_wsl
                };
                if let Some(i) = rmdir_index
                    && e.contains("not empty")
                {
                    // Without a concurrent change, only hidden entries keep a folder.
                    let hidden = self.side(windows).hidden.iter().any(|h| under(h, path));
                    if strict && !hidden {
                        return Err(format!("planned action refused: {e}"));
                    }
                    not_empty[s].push(i);
                    break 'refused;
                }
                // Planned at or below a folder that stays (in any spelling on Windows).
                let kept = not_empty[s].iter().any(|&i| {
                    let k = fold(&list[i]);
                    ancestors(path)
                        .chain(std::iter::once(path))
                        .any(|p| p == list[i] || (windows && fold(p) == k))
                });
                if strict && !kept {
                    return Err(format!("planned action refused: {e}"));
                }
                failed.insert(path.to_owned());
            }
            // The controller's progress records.
            let Some(t) = tracker.as_deref_mut() else {
                continue;
            };
            if windows
                && structural > 0
                && structural_done(&done) == structural
                && !matches!(op, Op::Publish(..))
            {
                let entries = t.after_apply(a, &applied(&done));
                if !entries.is_empty() {
                    count(&self.stats.progress_records, 1);
                    if self.store.progress(lot, &entries).is_err() {
                        return Ok(None);
                    }
                }
            }
            // A batch is full, the copies to Windows are done, or the controller's timer
            // (`PROGRESS_INTERVAL`) fires, at any step of either side.
            let timer = !pending.is_empty() && rng.chance(15);
            if timer
                || (windows
                    && matches!(op, Op::Publish(..))
                    && (pending.len() >= self.progress_batch
                        || (pulls_left == 0 && !pending.is_empty())))
            {
                count(&self.stats.progress_records, 1);
                count(&self.stats.timer_records, usize::from(timer));
                if self
                    .store
                    .progress(lot, &std::mem::take(&mut pending))
                    .is_err()
                {
                    return Ok(None);
                }
            }
        }
        // Release what only hidden entries keep (the model's own reading of the
        // outcomes), then cross-check it with the controller's `settle`, whose failures
        // and report the round uses.
        for (s, list) in [&a.rmdir_windows, &a.rmdir_wsl].into_iter().enumerate() {
            let free = released_folders(list, |i| not_empty[s].contains(&i), &failed);
            for &i in &not_empty[s] {
                if !free.contains(&i) {
                    failed.insert(list[i].clone());
                }
            }
        }
        let mut report = SyncReport::default();
        let mut settled = HashSet::new();
        settle(a, &done, &mut report, &mut settled);
        if settled != failed {
            return Err(format!(
                "settle: failed {settled:?}, the model expects {failed:?}"
            ));
        }
        count(
            &self.stats.released,
            (report.skipped.iter())
                .filter(|k| k.detail == KEPT_FOLDER)
                .count(),
        );
        count(
            &self.stats.raced,
            (done.displaced.iter().flatten())
                .filter(|r| matches!(r, DisplaceReply::Gone | DisplaceReply::Unexpected(_)))
                .count()
                + (done.moved.iter().flatten())
                    .filter(|r| **r == MoveReply::Unexpected)
                    .count(),
        );
        Ok(Some((settled, report.skipped)))
    }

    /// Paths both trees may differ on, from a round's report.
    fn excluded(&self, a: &Actions) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = a.skipped.iter().map(|s| s.path.clone()).collect();
        out.extend(
            (a.conflicts.iter())
                .filter(|p| self.rules.decide(p).0 == Policy::Freeze)
                .cloned(),
        );
        out
    }

    /// Both trees are equal except at, below and above the excluded paths.
    fn equal_except(&self, excluded: &BTreeSet<String>) -> Result<(), String> {
        let out = |p: &str| {
            excluded.contains(p)
                || ancestors(p).any(|a| excluded.contains(a))
                || excluded.iter().any(|e| under(e, p))
        };
        for p in self.w.files.keys().chain(self.l.files.keys()) {
            if !out(p) && self.w.files.get(p) != self.l.files.get(p) {
                return Err(format!(
                    "I2: file {p} differs: windows {:?}, wsl {:?}",
                    self.w.files.get(p),
                    self.l.files.get(p)
                ));
            }
        }
        for d in self.w.dirs.iter().chain(&self.l.dirs) {
            if !out(d) && self.w.dirs.contains(d) != self.l.dirs.contains(d) {
                return Err(format!("I2: folder {d} is on one side only"));
            }
        }
        Ok(())
    }

    /// Everything a round can change.
    fn snapshot(&self) -> Snapshot {
        let side = |m: &ModelSide| {
            (
                m.files.clone(),
                m.dirs.clone(),
                m.trash.len(),
                m.conflicts.len(),
            )
        };
        (side(&self.w), side(&self.l), self.agreed.clone())
    }

    fn agreed_matches_trees(&self) -> bool {
        let Some(agreed) = &self.agreed else {
            return false;
        };
        agreed.files == self.w.manifest()
            && agreed.files == self.l.manifest()
            && agreed.dirs == self.w.dirs
            && agreed.dirs == self.l.dirs
    }
}

/// After a crash, every agreed entry read back must be one the path had before the round
/// (in memory or on disk), one the round intended, or one recovery recorded: the journal
/// invents nothing. A first sync reads back as no state, or the state on disk before it,
/// or the round's complete result.
fn check_read_back(
    back: Option<&Agreed>,
    first: bool,
    before: [Option<&Agreed>; 2],
    targets: &[Change],
    recovered: &[Change],
    next: Option<&Agreed>,
) -> Result<(), String> {
    if first {
        return if back.is_none() || back == before[0] || back == next {
            Ok(())
        } else {
            Err(format!(
                "journal: an interrupted first sync read back as {back:?}"
            ))
        };
    }
    let Some(back) = back else {
        return if before[0].is_none() {
            Ok(())
        } else {
            Err("journal: the agreed state was lost".into())
        };
    };
    let targets: BTreeMap<&str, Option<Entry>> =
        targets.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    let recovered: BTreeMap<&str, Option<Entry>> =
        recovered.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    let mut paths: BTreeSet<&str> = back
        .files
        .keys()
        .chain(&back.dirs)
        .map(String::as_str)
        .collect();
    for a in before.into_iter().flatten() {
        paths.extend(a.files.keys().chain(&a.dirs).map(String::as_str));
    }
    for path in paths {
        let now = agreed_state(Some(back), path);
        let allowed = before.iter().any(|a| agreed_state(*a, path) == now)
            || targets.get(path) == Some(&now)
            || recovered.get(path) == Some(&now);
        if !allowed {
            return Err(format!(
                "journal: {path} read back as {now:?}, never intended"
            ));
        }
    }
    Ok(())
}

/// After a crash in a round without concurrent changes: every agreed entry read back that
/// differs from the state before the round (in memory and on disk) was written only once
/// true, so both trees hold it now (the full views of each side at the crash). A folder
/// the round released from the agreed state stays on its side (`released`).
fn check_true(
    back: Option<&Agreed>,
    before: [Option<&Agreed>; 2],
    views: [(&Manifest, &BTreeSet<String>); 2],
    released: &BTreeSet<String>,
) -> Result<(), String> {
    let Some(back) = back else {
        return Ok(());
    };
    let mut paths: BTreeSet<&str> = back
        .files
        .keys()
        .chain(&back.dirs)
        .map(String::as_str)
        .collect();
    for a in before.into_iter().flatten() {
        paths.extend(a.files.keys().chain(&a.dirs).map(String::as_str));
    }
    for path in paths {
        let now = agreed_state(Some(back), path);
        if before.iter().any(|a| agreed_state(*a, path) == now)
            || (now.is_none() && released.contains(path))
        {
            continue;
        }
        let held = views.map(|(files, dirs)| scanned(files, dirs, path));
        if held != [now, now] {
            return Err(format!(
                "journal: {path} read back as {now:?}, but the sides hold {held:?}: an \
                 entry was written before it was true"
            ));
        }
    }
    Ok(())
}

/// The records of a journal: start, end, sequence number, and whether the checksum holds
/// (read here without the journal's own code: length u32, BLAKE3 of length and body,
/// body starting with the number). Earlier damage may still be there.
fn journal_layout(bytes: &[u8]) -> Vec<(usize, usize, u64, bool)> {
    let mut out = Vec::new();
    let mut at = journal::HEADER.len();
    while let Some(len) = bytes.get(at..at + 4) {
        let body = at + 36;
        let end = body + u32::from_le_bytes(len.try_into().unwrap()) as usize;
        let Some(seq) = bytes.get(body..body + 8).filter(|_| end <= bytes.len()) else {
            break;
        };
        let mut h = blake3::Hasher::new();
        h.update(len);
        h.update(&bytes[body..end]);
        let valid = h.finalize().as_bytes() == &bytes[at + 4..body];
        out.push((at, end, u64::from_le_bytes(seq.try_into().unwrap()), valid));
        at = end;
    }
    out
}

/// What a restarted controller reads: agreed state, open lots, a store to continue with,
/// and whether something was ignored.
type ReadBack = (
    Option<Agreed>,
    Vec<OpenLot>,
    StateStore<MemDisk>,
    bool,
    Decisions,
);
/// What an apply that ran to its end gives: the failed paths and what to report.
type Executed = (HashSet<String>, Vec<Skipped>);

type SideSnapshot = (BTreeMap<String, u32>, BTreeSet<String>, usize, usize);
type Snapshot = (SideSnapshot, SideSnapshot, Option<Agreed>);

fn side_of(windows: bool) -> Side {
    if windows { Side::Windows } else { Side::Wsl }
}

/// Every path an action of `a` writes or removes.
fn action_paths(a: &Actions) -> impl Iterator<Item = &str> {
    let displaced = a.displace_windows.iter().chain(&a.displace_wsl);
    let moved = a.move_windows.iter().chain(&a.move_wsl);
    let folders = (a.rmdir_windows.iter().chain(&a.rmdir_wsl))
        .chain(a.mkdir_windows.iter().chain(&a.mkdir_wsl));
    let copies = a.pull.iter().chain(&a.push).map(|(p, _)| p);
    displaced
        .map(|d| d.path.as_str())
        .chain(moved.flat_map(|m| [m.from.as_str(), m.to.as_str()]))
        .chain(folders.map(String::as_str))
        .chain(copies.map(String::as_str))
}

fn action_count(a: &Actions) -> usize {
    a.displace_windows.len()
        + a.displace_wsl.len()
        + a.move_windows.len()
        + a.move_wsl.len()
        + a.rmdir_windows.len()
        + a.rmdir_wsl.len()
        + a.mkdir_windows.len()
        + a.mkdir_wsl.len()
        + a.pull.len()
        + a.push.len()
}

/// Convergence, idempotence and one-sided propagation, on a copy of the world.
fn check_quiescent(world: &World, rng: &mut Rng) -> Result<(), String> {
    let mut q = world.clone();
    q.log.push("-- quiescent".into());
    let ctx = |q: &World, e: String| format!("{e}\n{}", q.log.join("\n"));
    q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    let second = q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    let excluded = q.excluded(&second);
    q.equal_except(&excluded).map_err(|e| ctx(&q, e))?;
    let before = q.snapshot();
    let third = q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    // A change that hidden entries block (a folder that holds them cannot become a file)
    // is tried and reported every round, and changes nothing.
    let reported = q.excluded(&third);
    let blocked = q.snapshot() == before
        && third.skipped.iter().any(|s| s.detail == NOT_EMPTY)
        && action_paths(&third).all(|p| reported.contains(p));
    if action_count(&third) != 0 && !blocked {
        return Err(ctx(&q, format!("I3: a third round still acts: {third:?}")));
    }

    // From a clean state, one-sided changes are mirrored by one round.
    if !excluded.is_empty() || !q.excluded(&third).is_empty() || !q.agreed_matches_trees() {
        return Ok(());
    }
    let windows = rng.chance(50);
    q.log.push(format!(
        "-- one-sided ({})",
        if windows { "windows" } else { "wsl" }
    ));
    for _ in 0..1 + rng.below(3) {
        q.outside(rng, windows);
    }
    let scoped = rng.chance(50);
    let round = q
        .round(
            rng,
            Round {
                scoped,
                ..Round::clean(true)
            },
        )
        .map_err(|e| ctx(&q, e))?;
    count(&q.stats.one_sided_checked, 1);
    // A protected file edited in WSL is restored from Windows: its WSL version goes to the
    // conflicts store, and the path is reported.
    let conflicts: Vec<&String> = round
        .conflicts
        .iter()
        .filter(|c| !round.skipped.iter().any(|s| s.path == **c))
        .collect();
    if !conflicts.is_empty() {
        return Err(ctx(
            &q,
            format!("one-sided change gave conflicts {conflicts:?}"),
        ));
    }
    let kept_folder = |k: &Skipped| {
        k.reason == SkipReason::Changed && [KEPT_FOLDER, NOT_EMPTY].contains(&k.detail.as_str())
    };
    let skipped_ok = round.skipped.iter().all(|s| {
        matches!(
            s.reason,
            SkipReason::CaseCollision | SkipReason::Protected | SkipReason::TypeConflict
        ) || kept_folder(s)
            // A file that cannot replace a folder kept by hidden entries.
            || (s.reason == SkipReason::Exists
                && round
                    .skipped
                    .iter()
                    .any(|k| kept_folder(k) && k.side == s.side && k.path == s.path))
    });
    if !skipped_ok {
        return Err(ctx(&q, format!("unexpected skips {:?}", round.skipped)));
    }
    q.equal_except(&q.excluded(&round))
        .map_err(|e| ctx(&q, format!("propagation: {e}")))
}

fn run_seed(seed: u64, steps: usize, stats: &'static Stats) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut world = World::new(&mut rng, stats);
    for _ in 0..rng.below(6) {
        world.outside(&mut rng, true);
        world.outside(&mut rng, false);
    }
    for _ in 0..steps {
        if rng.chance(70) {
            let burst = if rng.chance(5) {
                6 + rng.below(8)
            } else {
                rng.below(4)
            };
            for _ in 0..burst {
                let windows = rng.chance(50);
                world.outside(&mut rng, windows);
            }
            if rng.chance(10) {
                world.same_edit(&mut rng);
            }
            if rng.chance(12) {
                let windows = rng.chance(50);
                world.mass_delete(&mut rng, windows);
            }
            if rng.chance(12) {
                // Mostly in WSL: overwrites of Windows files are what the guard counts.
                let windows = rng.chance(25);
                world.mass_edit(&mut rng, windows);
            }
        }
        // Not only in the bursts: a repair's lot often waits a single step.
        if rng.chance(40) {
            world.replace_around_pinned(&mut rng);
        }
        if rng.chance(2) {
            world.reset_state();
            world.log.push("-- agreed state reset".into());
        }
        if rng.chance(3) {
            world
                .damage(&mut rng)
                .map_err(|e| format!("{e}\n{}", world.log.join("\n")))?;
        }
        let restricted = [Direction::ToWsl, Direction::ToWindows, Direction::Neither];
        let direction = match rng.below(20) {
            // While a lot waits, often a restricted mode: it must neither apply the lot's
            // deletions on the side it does not write nor forget them.
            _ if world.decisions.held.is_some() && rng.chance(35) => {
                restricted[rng.below(restricted.len())]
            }
            0 | 1 => Direction::ToWsl,
            2 | 3 => Direction::ToWindows,
            4 => Direction::Neither,
            _ => Direction::Both,
        };
        let mut round = Round {
            direction,
            allow: rng.chance(30),
            crash: rng.chance(10),
            concurrent: rng.chance(10),
            scoped: rng.chance(30),
            approve: false,
            approve_lot: None,
            resolve: None,
            // Often while a conflict is frozen: its record must survive a round that cannot
            // read it.
            unreadable: rng.chance(if world.decisions.frozen.is_empty() {
                15
            } else {
                80
            }),
            repair: false,
        };
        let frozen: Vec<FrozenRecord> = world.decisions.frozen.values().cloned().collect();
        let mut changed_first = false;
        let held_id = world.decisions.held.as_ref().map(|h| h.id);
        let mut wrong_lot = false;
        let mut mode_refused = false;
        if (held_id.is_some() && rng.chance(60)) || rng.chance(1) {
            round.approve = true;
            round.allow = false;
            // `jumelle approve <id>`: usually the lot waiting, sometimes an old, a future
            // or a made-up id, which must be refused.
            let named = match held_id {
                Some(id) if rng.chance(80) => id,
                Some(id) if rng.chance(50) => id.saturating_sub(1 + rng.below(3) as u64),
                Some(id) => id + 1 + rng.below(3) as u64,
                None => 1 + rng.below(50) as u64,
            };
            wrong_lot = Some(named) != held_id;
            // A lot with deletions on a side this round's mode does not write is refused
            // too (the sim's own reading of the rule).
            mode_refused = !wrong_lot
                && world
                    .decisions
                    .held
                    .as_ref()
                    .is_some_and(|h| h.paths.iter().any(|p| !round.direction.allows(p.side)));
            round.approve_lot = Some(named);
            world
                .log
                .push(format!("-- approve {named} (held {held_id:?})"));
        } else if rng.chance(4) {
            // `jumelle repair`: a full round in the mode that holds every deletion.
            round.repair = true;
            round.allow = false;
            round.scoped = false;
            world.log.push("-- repair".into());
        } else if let Some(record) = rng.pick(&frozen).filter(|_| rng.chance(50)) {
            let path = record.path;
            let mut keep = if rng.chance(50) {
                Side::Windows
            } else {
                Side::Wsl
            };
            if keep == Side::Wsl && world.protection.covers(&path) {
                keep = Side::Windows;
            }
            let windows = rng.chance(50);
            if rng.chance(25) && world.side(windows).can_create_file(&path) {
                // One side changes it after it was reported: the resolve must refuse.
                let id = world.fresh();
                world.side(windows).write(&path, id);
                world.hints.file(&path);
                world
                    .log
                    .push(format!("{}: write {path}={id}", side_of(windows)));
                changed_first = true;
            }
            world.log.push(format!("-- resolve {path} --keep {keep}"));
            round = Round {
                resolve: Some((path, keep)),
                allow: false,
                direction: Direction::Both,
                ..round
            };
        }
        let approving = round.approve;
        world
            .round(&mut rng, round)
            .map_err(|e| format!("{e}\n{}", world.log.join("\n")))?;
        if approving && (wrong_lot || mode_refused) != world.refused {
            return Err(format!(
                "approve of a lot {} waiting{} was {}\n{}",
                if wrong_lot { "not" } else { "that is" },
                if mode_refused {
                    ", on a side the mode does not write,"
                } else {
                    ""
                },
                if world.refused { "refused" } else { "run" },
                world.log.join("\n")
            ));
        }
        if changed_first && !world.refused {
            return Err(format!(
                "a resolve applied although the conflict changed\n{}",
                world.log.join("\n")
            ));
        }
        check_quiescent(&world, &mut rng)?;
    }
    Ok(())
}

// Coverage floors of the general scenario, per 1000 seeds of 50 steps (see `run_seeds`).
const FLOOR_LOTS_HELD: u64 = 100;
const FLOOR_APPROVALS: u64 = 60;
const FLOOR_APPROVALS_REFUSED: u64 = 190;
const FLOOR_APPROVALS_REFUSED_MODE: u64 = 37;
const FLOOR_LOTS_KEPT_QUEUED: u64 = 14;
const FLOOR_REPAIRS: u64 = 680;
const FLOOR_PINNED_KEPT: u64 = 600;
const FLOOR_REPAIR_HELD_CHECKED: u64 = 700;
const FLOOR_FROZEN: u64 = 160;
const FLOOR_RESOLVES: u64 = 5;
const FLOOR_RESOLVES_REFUSED: u64 = 11;
const FLOOR_UNREADABLE: u64 = 1000;
const FLOOR_FROZEN_KEPT_UNREADABLE: u64 = 7;
const FLOOR_LOTS_KEPT_OPEN: u64 = 6;
const FLOOR_CRASHES: u64 = 500;
const FLOOR_POWER_CUTS: u64 = 240;
const FLOOR_TORN: u64 = 130;
const FLOOR_COMPACTIONS: u64 = 3800;
const FLOOR_DISPLACED_CONFLICTS: u64 = 620;
const FLOOR_PROTECTED_CONTESTED: u64 = 6400;
const FLOOR_HELD_OVERWRITES: u64 = 500;
const FLOOR_HELD_FOLDER_REPLACEMENTS: u64 = 200;
const FLOOR_APPROVED_OVERWRITES: u64 = 15;
const FLOOR_CHANGED_BEFORE_APPROVAL: u64 = 20;
const FLOOR_HALF_HELD_CHECKED: u64 = 250;
const FLOOR_OVERWRITES_PAST_LIMIT: u64 = 110;
const FLOOR_REPLACED_AROUND_PINNED: u64 = 30;

/// Runs the seeds on every core; the smallest failing seed is reported.
fn run_seeds(seeds: std::ops::Range<u64>, steps: usize) {
    let stats = Stats::leaked();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let failure = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|k| {
                let seeds = seeds.clone();
                scope.spawn(move || {
                    seeds
                        .filter(|seed| seed % threads == k)
                        .find_map(|seed| run_seed(seed, steps, stats).err().map(|e| (seed, e)))
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|w| w.join().unwrap())
            .min_by_key(|(seed, _)| *seed)
    });
    if let Some((seed, e)) = failure {
        panic!("reconcile simulation failed, JUMELLE_RECONCILE_SEED={seed}\n{e}");
    }
    let s = stats;
    let n = |c: &AtomicUsize| c.load(Relaxed);
    // Coverage floors: a generator change must not make the checks vacuous or thin. Each
    // is a count per 1000 seeds of 50 steps, about a third of what the fixed seeds reach.
    let runs = (seeds.end - seeds.start) * steps as u64 / 50;
    if runs >= 100 {
        for (what, c, per_1000) in [
            ("lots held", &s.lots_held, FLOOR_LOTS_HELD),
            ("approvals", &s.approvals, FLOOR_APPROVALS),
            (
                "approvals refused (wrong lot id)",
                &s.approvals_refused,
                FLOOR_APPROVALS_REFUSED,
            ),
            (
                "approvals refused (mode)",
                &s.approvals_refused_mode,
                FLOOR_APPROVALS_REFUSED_MODE,
            ),
            (
                "lots kept while queued",
                &s.lots_kept_queued,
                FLOOR_LOTS_KEPT_QUEUED,
            ),
            ("repairs", &s.repairs, FLOOR_REPAIRS),
            (
                "repair-held deletions kept",
                &s.pinned_kept,
                FLOOR_PINNED_KEPT,
            ),
            (
                "repair-held deletions checked in later rounds",
                &s.repair_held_checked,
                FLOOR_REPAIR_HELD_CHECKED,
            ),
            ("frozen conflicts", &s.frozen, FLOOR_FROZEN),
            ("resolves", &s.resolves, FLOOR_RESOLVES),
            (
                "resolves refused",
                &s.resolves_refused,
                FLOOR_RESOLVES_REFUSED,
            ),
            (
                "rounds with unreadable paths",
                &s.unreadable,
                FLOOR_UNREADABLE,
            ),
            (
                "frozen records kept while unreadable",
                &s.frozen_kept_unreadable,
                FLOOR_FROZEN_KEPT_UNREADABLE,
            ),
            ("lots kept open", &s.lots_kept_open, FLOOR_LOTS_KEPT_OPEN),
            ("crashes", &s.crashes, FLOOR_CRASHES),
            ("power cuts", &s.power_cuts, FLOOR_POWER_CUTS),
            ("torn or damaged journals", &s.torn, FLOOR_TORN),
            ("compactions", &s.compactions, FLOOR_COMPACTIONS),
            (
                "displacements to a conflicts store",
                &s.displaced_conflicts,
                FLOOR_DISPLACED_CONFLICTS,
            ),
            (
                "rounds with a protected path contested",
                &s.protected_contested,
                FLOOR_PROTECTED_CONTESTED,
            ),
            (
                "held overwrites of Windows files",
                &s.held_overwrites,
                FLOOR_HELD_OVERWRITES,
            ),
            (
                "held replacements of a Windows file by a folder",
                &s.held_folder_replacements,
                FLOOR_HELD_FOLDER_REPLACEMENTS,
            ),
            (
                "held overwrites applied by an approval",
                &s.approved_overwrites,
                FLOOR_APPROVED_OVERWRITES,
            ),
            (
                "held overwrites changed in WSL before the approval",
                &s.changed_before_approval,
                FLOOR_CHANGED_BEFORE_APPROVAL,
            ),
            (
                "held changes below a replaced path",
                &s.half_held_checked,
                FLOOR_HALF_HELD_CHECKED,
            ),
            (
                "rounds past the threshold only with overwrites",
                &s.overwrites_past_limit,
                FLOOR_OVERWRITES_PAST_LIMIT,
            ),
            (
                "folders replaced around a repair-held change",
                &s.replaced_around_pinned,
                FLOOR_REPLACED_AROUND_PINNED,
            ),
        ] {
            let floor = (per_1000 * runs / 1000).max(1);
            assert!(
                n(c) as u64 >= floor,
                "the simulation exercised {} {what}, fewer than {floor}: the check is thin or \
                 vacuous",
                n(c)
            );
        }
    }
    eprintln!(
        "reconcile sim: {} rounds ({} compared with plan), {} actions, {} trashed, \
         {} to conflicts, {} moves, {} folder removals, {} conflicts, {} held by the mass guard, \
         {} crashes ({} before the actions, {} during the apply, {} after them), \
         {} torn or damaged journals read back, {} lots recovered ({} entries), {} kept open \
         by {} rounds with unreadable paths, \
         {} progress records ({} by the timer), {} actions refused under concurrent changes, \
         {} one-sided checks, {} folders released, {} lots held, {} approvals \
         ({} deletions approved, {} refused as naming another lot, {} by the mode), \
         {} lots kept while a restricted mode queued them, {} repairs ({} held deletions \
         kept unapproved), {} frozen conflicts \
         ({} kept while unreadable), {} resolves ({} refused as changed), {} files damaged, {} partial Windows outcomes recorded, {} races (gone or \
         unexpected), {} crashes checked against the trees, {} power cuts, {} snapshots \
         written, {} rounds with a protected path contested, {} repair-held deletions \
         checked in later rounds, {} held overwrites ({} by a folder, {} approved, {} changed \
         before approval), {} held changes below a replaced path, {} rounds past the \
         threshold only with overwrites, {} folders replaced around a repair-held change",
        n(&s.rounds),
        n(&s.first_sync_compared),
        n(&s.actions),
        n(&s.displaced_trash),
        n(&s.displaced_conflicts),
        n(&s.moves),
        n(&s.rmdirs),
        n(&s.conflicts),
        n(&s.mass_held),
        n(&s.crashes),
        n(&s.crash_early),
        n(&s.crash_apply),
        n(&s.crash_commit),
        n(&s.torn),
        n(&s.lots_recovered),
        n(&s.entries_recovered),
        n(&s.lots_kept_open),
        n(&s.unreadable),
        n(&s.progress_records),
        n(&s.timer_records),
        n(&s.refused_concurrent),
        n(&s.one_sided_checked),
        n(&s.released),
        n(&s.lots_held),
        n(&s.approvals),
        n(&s.approved_deletions),
        n(&s.approvals_refused),
        n(&s.approvals_refused_mode),
        n(&s.lots_kept_queued),
        n(&s.repairs),
        n(&s.pinned_kept),
        n(&s.frozen),
        n(&s.frozen_kept_unreadable),
        n(&s.resolves),
        n(&s.resolves_refused),
        n(&s.damaged),
        n(&s.partial_applied),
        n(&s.raced),
        n(&s.checked_true),
        n(&s.power_cuts),
        n(&s.compactions),
        n(&s.protected_contested),
        n(&s.repair_held_checked),
        n(&s.held_overwrites),
        n(&s.held_folder_replacements),
        n(&s.approved_overwrites),
        n(&s.changed_before_approval),
        n(&s.half_held_checked),
        n(&s.overwrites_past_limit),
        n(&s.replaced_around_pinned),
    );
}

#[test]
fn reconcile_sim_fixed_seeds() {
    match std::env::var("JUMELLE_RECONCILE_SEED") {
        Ok(seed) => {
            let seed: u64 = seed.parse().unwrap();
            run_seeds(seed..seed + 1, 50)
        }
        Err(_) => run_seeds(0..500, 50),
    }
}

#[test]
#[ignore = "long run; set JUMELLE_RECONCILE_SEEDS"]
fn reconcile_sim_long() {
    let n: u64 = std::env::var("JUMELLE_RECONCILE_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let steps: usize = std::env::var("JUMELLE_RECONCILE_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50);
    run_seeds(1_000_000..1_000_000 + n, steps);
}

// ---------------------------------------------------------------------------------------
// Direction modes (SPEC §4.1, ADR 0020): `two-way`, `push-only`, `pull-only`, `paused`
// and the triggers `flush`, `checkpoint`, `pull-now`, as the engine maps them onto the
// direction of each round. Kept apart from the scenarios above.
//
// A session runs a random sequence of modes: outside changes, rounds in the current mode
// (targeted or full, some crashing), triggers (`flush` in the mode, `checkpoint` in both
// directions, `pull-now` towards WSL only), and mode switches (a switch to a mode that
// applies more makes the next round full, as the engine does). Checked:
//
// * **mode respected**: a round never plans an action on a side its direction does not
//   write (paused: no action at all), crash or not;
// * everything the general scenario checks inside a round (I1, I6, journal, decisions);
// * **queued, not lost**: from a converged state, changes the mode does not apply are
//   neither applied nor reverted by any number of rounds in that mode (crashes
//   included), and a switch to `two-way` mirrors them (I2 within two rounds);
// * **I2/I3** on a copy after every step, as in the general scenario.

/// The direction of each mode (`Mode::direction`).
const MODES: [Direction; 4] = [
    Direction::Both,
    Direction::ToWindows,
    Direction::ToWsl,
    Direction::Neither,
];

/// A round whose direction is `d` plans nothing on a side `d` does not write.
fn check_mode_respected(d: Direction, a: &Actions) -> Result<(), String> {
    let windows = a.displace_windows.is_empty()
        && a.move_windows.is_empty()
        && a.rmdir_windows.is_empty()
        && a.mkdir_windows.is_empty()
        && a.pull.is_empty();
    let wsl = a.displace_wsl.is_empty()
        && a.move_wsl.is_empty()
        && a.rmdir_wsl.is_empty()
        && a.mkdir_wsl.is_empty()
        && a.push.is_empty();
    if (!d.allows(Side::Windows) && !windows) || (!d.allows(Side::Wsl) && !wsl) {
        return Err(format!(
            "mode {d:?}: a round writes a side it may not: {a:?}"
        ));
    }
    if a.queued.iter().any(|(side, _)| d.allows(*side)) {
        return Err(format!(
            "mode {d:?}: queued for a side it writes: {:?}",
            a.queued
        ));
    }
    Ok(())
}

/// Runs a round in direction `d` and checks it respects `d`.
fn mode_round(
    world: &mut World,
    rng: &mut Rng,
    d: Direction,
    round: Round,
) -> Result<Actions, String> {
    let round = Round {
        direction: d,
        ..round
    };
    let actions = world.round(rng, round)?;
    count(&world.stats.mode_rounds, 1);
    count(&world.stats.queued_paths, actions.queued.len());
    check_mode_respected(d, &actions)?;
    Ok(actions)
}

/// From a converged copy of `world`: changes that the restricted direction `d` does not
/// apply stay queued (neither applied nor reverted) through rounds in `d`, crashes
/// included, and two-way rounds then mirror them.
fn check_queue(world: &World, rng: &mut Rng, d: Direction) -> Result<(), String> {
    let mut q = world.clone();
    q.log.push(format!("-- queue check in {d:?}"));
    let ctx = |q: &World, e: String| format!("{e}\n{}", q.log.join("\n"));
    for _ in 0..2 {
        q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    }
    let third = q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    if !q.excluded(&third).is_empty() || !q.agreed_matches_trees() || !q.open.is_empty() {
        return Ok(());
    }
    // The side whose changes `d` keeps queued (paused: either).
    let windows = match d {
        Direction::ToWindows => true,
        Direction::ToWsl => false,
        _ => rng.chance(50),
    };
    for _ in 0..1 + rng.below(4) {
        q.outside(rng, windows);
    }
    let before = (
        q.w.files.clone(),
        q.w.dirs.clone(),
        q.l.files.clone(),
        q.l.dirs.clone(),
    );
    let protection = Rc::clone(&q.protection);
    let source = |q: &World| {
        let m = if windows { &q.w } else { &q.l };
        let files: BTreeMap<String, u32> = (m.files.iter())
            .filter(|(p, _)| !protection.covers(p))
            .map(|(p, v)| (p.clone(), *v))
            .collect();
        (files, m.dirs.clone())
    };
    let changed = source(&q);
    for _ in 0..1 + rng.below(3) {
        let round = Round {
            crash: rng.chance(25),
            scoped: rng.chance(50),
            ..Round::clean(false)
        };
        let a = mode_round(&mut q, rng, d, round).map_err(|e| ctx(&q, e))?;
        if d == Direction::Neither {
            let now = (
                q.w.files.clone(),
                q.w.dirs.clone(),
                q.l.files.clone(),
                q.l.dirs.clone(),
            );
            if now != before {
                return Err(ctx(&q, "paused: a round changed a tree".into()));
            }
        } else if source(&q) != changed {
            return Err(ctx(
                &q,
                format!("mode {d:?}: queued changes were reverted ({a:?})"),
            ));
        }
    }
    count(&q.stats.queue_checks, 1);
    // The mode now allows them: two-way rounds converge (I2).
    q.log.push("-- switch to two-way".into());
    q.round(rng, Round::clean(true)).map_err(|e| ctx(&q, e))?;
    let second = q.round(rng, Round::clean(true)).map_err(|e| ctx(&q, e))?;
    q.equal_except(&q.excluded(&second))
        .map_err(|e| ctx(&q, format!("queued changes not mirrored: {e}")))
}

fn run_mode_seed(seed: u64, steps: usize, stats: &'static Stats) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut world = World::new(&mut rng, stats);
    let fail = |world: &World, e: String| format!("{e}\n{}", world.log.join("\n"));
    let mut mode = MODES[rng.below(4)];
    // A full round is due after a switch to a mode that applies more.
    let mut widened = false;
    world.log.push(format!("-- mode {mode:?}"));
    for _ in 0..steps {
        if rng.chance(70) {
            for _ in 0..rng.below(4) {
                let windows = rng.chance(50);
                world.outside(&mut rng, windows);
            }
        }
        if rng.chance(8) {
            let windows = rng.chance(25);
            world.mass_edit(&mut rng, windows);
        }
        if rng.chance(15) {
            let next = MODES[rng.below(4)];
            widened |= !next.within(mode);
            world.log.push(format!("-- mode {mode:?} -> {next:?}"));
            count(&world.stats.switches, 1);
            mode = next;
        }
        // The engine runs the full round a wider mode asks for before any trigger.
        let (direction, full) = match rng.below(10) {
            _ if widened => (mode, true),
            0 => (mode, true),             // flush
            1 => (Direction::Both, true),  // checkpoint
            2 => (Direction::ToWsl, true), // pull-now
            _ => (mode, false),
        };
        if full && !widened {
            count(&world.stats.triggers, 1);
        }
        widened = false;
        let round = Round {
            allow: rng.chance(20),
            crash: rng.chance(10),
            concurrent: rng.chance(10),
            scoped: !full && rng.chance(40),
            ..Round::clean(false)
        };
        // A crashed round is recovered by the next full one; open lots survive the scoped
        // rounds in between (ADR 0016, review fixes).
        mode_round(&mut world, &mut rng, direction, round).map_err(|e| fail(&world, e))?;
        // A trigger narrower than the mode (pull-now in two-way) is followed at once by a
        // full round in the mode, as the engine does (`Run::execute`).
        if full && !mode.within(direction) {
            widened = true;
        }
        check_quiescent(&world, &mut rng)?;
        if rng.chance(30) {
            let restricted = MODES[1 + rng.below(3)];
            check_queue(&world, &mut rng, restricted)?;
        }
    }
    Ok(())
}

fn run_mode_seeds(seeds: std::ops::Range<u64>, steps: usize) {
    let stats = Stats::leaked();
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let failure = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|k| {
                let seeds = seeds.clone();
                scope.spawn(move || {
                    seeds
                        .filter(|seed| seed % threads == k)
                        .find_map(|seed| run_mode_seed(seed, steps, stats).err().map(|e| (seed, e)))
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|w| w.join().unwrap())
            .min_by_key(|(seed, _)| *seed)
    });
    if let Some((seed, e)) = failure {
        panic!("mode simulation failed, JUMELLE_MODES_SEED={seed}\n{e}");
    }
    let s = stats;
    let n = |c: &AtomicUsize| c.load(Relaxed);
    if seeds.end - seeds.start >= 100 {
        for (what, c) in [
            ("rounds in a mode", &s.mode_rounds),
            ("mode switches", &s.switches),
            ("triggers", &s.triggers),
            ("queue checks", &s.queue_checks),
            ("queued paths", &s.queued_paths),
            // Counted by this test alone: rounds of the mode scenario crash too.
            ("crashes", &s.crashes),
            ("power cuts", &s.power_cuts),
            (
                "rounds with a protected path contested",
                &s.protected_contested,
            ),
            // The modes with the mass-change guard counting overwrites (ADR 0021).
            ("held overwrites", &s.held_overwrites),
        ] {
            assert!(
                n(c) > 0,
                "the mode simulation exercised no {what}: the check is vacuous"
            );
        }
    }
    eprintln!(
        "mode sim: {} rounds in a mode ({} total with the convergence checks), {} mode \
         switches, {} triggers, {} queue checks, {} paths queued",
        n(&s.mode_rounds),
        n(&s.rounds),
        n(&s.switches),
        n(&s.triggers),
        n(&s.queue_checks),
        n(&s.queued_paths),
    );
}

#[test]
fn reconcile_sim_modes_fixed_seeds() {
    match std::env::var("JUMELLE_MODES_SEED") {
        Ok(seed) => {
            let seed: u64 = seed.parse().unwrap();
            run_mode_seeds(seed..seed + 1, 40)
        }
        Err(_) => run_mode_seeds(0..300, 40),
    }
}

#[test]
#[ignore = "long run; set JUMELLE_MODES_SEEDS"]
fn reconcile_sim_modes_long() {
    let n: u64 = std::env::var("JUMELLE_MODES_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5_000);
    let steps: usize = std::env::var("JUMELLE_MODES_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(40);
    run_mode_seeds(2_000_000..2_000_000 + n, steps);
}
