//! What waits for the user's decision (ADR 0017): changes the mass-change guard held back
//! (deletions, and overwrites of Windows files, ADR 0021: a *held lot*, approved with
//! `jumelle approve <lot-id>`) and conflicts frozen by their policy (resolved with
//! `jumelle resolve`). Pure: no I/O, no time; [`crate::state`] reads and writes the file.
//!
//! Kept per folder pair, next to the agreed state, as `<pair>.decisions`, replaced
//! atomically (temporary file, flush, rename) only when its content changes:
//!
//! ```text
//! "JUMLDC\0" | version u8 (2) | u64 last lot id ever issued for the pair
//! | u8 held lot: 0 none, 1 a lot, 2 a lot `jumelle repair` held
//!   [ u64 lot id | u64 created (seconds since 1970, controller clock)
//!   | u64 paths | per path: u8 side (0 Windows, 1 WSL),
//!                           u8 kind (0 deletion, 1 overwrite of a Windows file),
//!                           u32 length, path, state on Windows, state in WSL ]
//! | u64 frozen | per conflict: u32 length, path, Windows version (u64 length, hash),
//!                              WSL version, agreed state, u32 length, rule (UTF-8)
//! | BLAKE3 of everything above (32)
//! ```
//!
//! States are encoded as in the journal (`0` absent, `1` folder, `2` file + length +
//! hash). Version 1 (0.4 builds before ADR 0021) has no kind byte: its held paths are all
//! deletions; it is read as such and rewritten as version 2 at the next change. A damaged
//! file reads as "nothing waiting" (approving then fails with "unknown lot" and the next
//! round holds the changes again); a newer version is refused.
//!
//! Nothing here is ever trusted over the trees: approving re-checks every held path
//! against both scans (an overwrite is approved only while WSL still holds the version
//! it held, so an edit made after the review is not let through), and resolving re-checks
//! both versions of the frozen path.

use crate::{
    Direction, Side,
    journal::{Cursor, MAX_SEQ, Newer, State, agreed_state, put_path, put_state},
    reconcile::{Agreed, Entry},
    scan::Manifest,
    tree::Version,
};
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, SystemTime},
};

const PREFIX: &[u8; 7] = b"JUMLDC\x00";
/// The format this build writes, and the newest it reads (1 is read too).
pub(crate) const VERSION: u8 = 2;
/// Longest rule label kept.
const MAX_RULE: usize = 4096;

/// What a change the guard held back would have done (ADR 0021).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum HeldKind {
    /// The file would have been deleted (moved to the trash).
    Deletion,
    /// The Windows file would have been replaced by WSL's version or by a folder (moved
    /// to the trash or the conflicts store first).
    Overwrite,
}

/// A change the guard held back: the side it would have happened on, what it would have
/// done, and what both sides held then (`[Windows, WSL]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldPath {
    pub side: Side,
    pub path: String,
    pub kind: HeldKind,
    pub states: [State; 2],
}

/// The changes one round held back. Its id is the journal sequence number of that
/// round's intent (ADR 0016's lot id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldLotRecord {
    pub id: u64,
    /// Seconds since 1970 on the controller's clock.
    pub created: u64,
    /// Sorted by side, then path.
    pub paths: Vec<HeldPath>,
    /// Held by `jumelle repair`: its changes wait for approval whatever the threshold of
    /// later rounds (a normal round would apply those below it, unasked).
    pub pinned: bool,
}

/// A conflict left in place by its policy (`freeze`): both versions as reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrozenRecord {
    pub path: String,
    /// `[Windows, WSL]`.
    pub versions: [Version; 2],
    pub agreed: State,
    /// The rule that froze it, as shown to the user.
    pub rule: String,
}

impl FrozenRecord {
    /// The conflict's id: the same per-path id as in `status.json` and `events.jsonl`
    /// ([`crate::status::conflict_id`]), so one id names a conflict everywhere. Whether a
    /// version changed is told by the sizes and hashes listed beside it.
    pub(crate) fn id(&self) -> String {
        crate::status::conflict_id(&self.path)
    }

    /// Whether the conflict is still as reported, so that a resolve may apply: both sides
    /// hold the reported versions (each compared with the record, never with the other
    /// side's metadata) and the agreed state did not change for the path.
    pub(crate) fn still_holds(
        &self,
        windows: &Manifest,
        wsl: &Manifest,
        agreed: Option<&Agreed>,
    ) -> bool {
        let path = self.path.as_str();
        [windows.get(path), wsl.get(path)] == [Some(&self.versions[0]), Some(&self.versions[1])]
            && agreed.map(|a| agreed_state(a, path)) == Some(self.agreed)
    }
}

/// Everything waiting for the user, for one folder pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Decisions {
    /// The latest held lot; a newer one supersedes it.
    pub held: Option<HeldLotRecord>,
    pub frozen: BTreeMap<String, FrozenRecord>,
    /// The highest lot id ever given to held changes on this pair (0: none). The
    /// journal never numbers a record at or below it again, even after losing records,
    /// so an id a report showed never names another lot.
    pub last_lot: u64,
}

/// Changes the mass-change guard held back on one side (SPEC §8.6, ADR 0017, ADR 0021),
/// waiting for approval: `jumelle approve <id>`, or
/// [`Session::approve`](crate::Session::approve). A round that holds other changes makes a
/// new lot, which supersedes this one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeldLot {
    /// The lot id: the journal sequence number of the round that held the changes
    /// (ADR 0016). A lot holding changes on both sides is listed once per side.
    pub id: u64,
    /// Where the changes would happen.
    pub side: Side,
    /// How many files: `deletions + overwrites`.
    pub count: usize,
    /// Files that would be deleted.
    pub deletions: usize,
    /// Windows files that would be replaced by WSL's version or by a folder (always 0 in
    /// WSL: the guard counts only deletions there).
    pub overwrites: usize,
    /// When the round that held them ran (controller clock).
    pub created: SystemTime,
}

impl HeldLot {
    /// The held changes in words: `3 deletion(s)`, `2 overwrite(s)` or
    /// `3 deletion(s) and 2 overwrite(s)`.
    pub fn changes(&self) -> String {
        describe(self.deletions, self.overwrites)
    }
}

/// A conflict left in place by its policy (`freeze`), as the last round that looked at it
/// found it, waiting for `jumelle resolve <path> --keep windows|wsl` (or
/// [`Session::resolve`](crate::Session::resolve)).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrozenConflict {
    /// The per-path conflict id, the same as in `status.json` and `events.jsonl`
    /// (16 hex digits; see [`crate::status::conflict_id`]).
    pub id: String,
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// Size of the Windows version.
    pub windows_size: u64,
    /// BLAKE3 of the Windows version, in hex.
    pub windows_hash: String,
    /// Size of the WSL version.
    pub wsl_size: u64,
    /// BLAKE3 of the WSL version, in hex.
    pub wsl_hash: String,
    /// The rule that froze it: `default (freeze)` or `rules[N] "pattern" (freeze)`.
    pub rule: String,
}

/// What waits for the user on a folder pair: frozen conflicts and held changes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PendingDecisions {
    /// Sorted by path.
    pub frozen: Vec<FrozenConflict>,
    /// At most one lot, listed once per side that holds changes (Windows first).
    pub held: Vec<HeldLot>,
    /// Set when read from the saved files
    /// ([`FolderPair::pending_decisions`](crate::FolderPair::pending_decisions)) and one
    /// of them is damaged: what it held is not listed. For a warning.
    pub warning: Option<String>,
}

impl From<&Decisions> for PendingDecisions {
    fn from(d: &Decisions) -> Self {
        let hex = |h: &[u8; 32]| blake3::Hash::from_bytes(*h).to_hex().to_string();
        let frozen = d
            .frozen
            .values()
            .map(|f| FrozenConflict {
                id: f.id(),
                path: f.path.clone(),
                windows_size: f.versions[0].len,
                windows_hash: hex(&f.versions[0].hash),
                wsl_size: f.versions[1].len,
                wsl_hash: hex(&f.versions[1].hash),
                rule: f.rule.clone(),
            })
            .collect();
        let mut held = Vec::new();
        if let Some(lot) = &d.held {
            for side in [Side::Windows, Side::Wsl] {
                let count = lot.count(side);
                if count > 0 {
                    held.push(HeldLot {
                        id: lot.id,
                        side,
                        count,
                        deletions: lot.count_kind(side, HeldKind::Deletion),
                        overwrites: lot.count_kind(side, HeldKind::Overwrite),
                        created: SystemTime::UNIX_EPOCH
                            .checked_add(Duration::from_secs(lot.created))
                            .unwrap_or(SystemTime::UNIX_EPOCH),
                    });
                }
            }
        }
        Self {
            frozen,
            held,
            warning: None,
        }
    }
}

/// Approved changes, by side and path, with what both sides held when they were held.
pub(crate) type Approved = HashMap<(Side, String), [State; 2]>;

impl HeldPath {
    /// The order of a lot's paths: side, then path.
    pub(crate) fn key(&self) -> (Side, &str) {
        (self.side, &self.path)
    }
}

impl HeldLotRecord {
    pub(crate) fn approved(&self) -> Approved {
        self.paths
            .iter()
            .map(|p| ((p.side, p.path.clone()), p.states))
            .collect()
    }

    /// How many changes it holds on `side`.
    pub(crate) fn count(&self, side: Side) -> usize {
        self.paths.iter().filter(|p| p.side == side).count()
    }

    /// How many changes of `kind` it holds on `side`.
    pub(crate) fn count_kind(&self, side: Side, kind: HeldKind) -> usize {
        (self.paths.iter())
            .filter(|p| p.side == side && p.kind == kind)
            .count()
    }

    /// Its changes on `side` in words: `3 deletion(s)`, `2 overwrite(s)` or `3
    /// deletion(s) and 2 overwrite(s)`.
    pub(crate) fn describe(&self, side: Side) -> String {
        describe(
            self.count_kind(side, HeldKind::Deletion),
            self.count_kind(side, HeldKind::Overwrite),
        )
    }

    /// The changes a round must hold whatever its threshold: those of a lot `jumelle
    /// repair` held ([`Inputs::pinned`](crate::reconcile::Inputs::pinned)).
    pub(crate) fn pinned(&self) -> Option<Approved> {
        self.pinned.then(|| self.approved())
    }
}

/// `deletions` and `overwrites` in words (see [`HeldLotRecord::describe`]).
pub(crate) fn describe(deletions: usize, overwrites: usize) -> String {
    match (deletions, overwrites) {
        (d, 0) => format!("{d} deletion(s)"),
        (0, o) => format!("{o} overwrite(s)"),
        (d, o) => format!("{d} deletion(s) and {o} overwrite(s)"),
    }
}

/// Whether the new lot a round holds (`now`) is one only an approval applies: held by
/// `jumelle repair` (`repair`), or holding a deletion of such a lot (`current`), which
/// must not lose that protection when the lot changes.
pub(crate) fn lot_pinned(current: Option<&HeldLotRecord>, now: &[HeldPath], repair: bool) -> bool {
    repair || current.is_some_and(|lot| lot.pinned && now.iter().any(|p| lot.paths.contains(p)))
}

/// What a round does to the held lot, decided before its intent (a new lot takes the
/// intent's sequence number) and recorded after its commit
/// ([`Decisions::record_round`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldRound {
    pub change: HeldChange,
    /// The deletions the lot holds after the round: those the round held, and those of a
    /// pinned lot that are still waiting (see [`held_round`]). Sorted.
    pub paths: Vec<HeldPath>,
    /// Only an approval applies the new lot (see [`lot_pinned`]).
    pub pinned: bool,
}

/// What a round does to the held lot `current`, from its `actions`: see [`held_change`]
/// for the deletions it held. A lot `jumelle repair` held (pinned) keeps every deletion
/// the round did not apply and whose path both sides still hold as held (`now` gives
/// what both scans found at a path; a path outside the round's scope or held unreadable
/// counts as unchanged, see [`Decided::covers`]), or that is still queued on a side the
/// mode does not write (as [`held_change`] keeps any lot): a targeted round, a mode that does not
/// write that side, a round whose plan for the path changed with its mode, or an
/// `--allow-mass-delete` round that did not delete it neither applies nor forgets such a
/// deletion. The new lot then holds those deletions with the round's own, and stays
/// pinned: approving it approves every deletion it lists, as for any lot.
pub(crate) fn held_round(
    current: Option<&HeldLotRecord>,
    actions: &crate::reconcile::Actions,
    full: bool,
    direction: Direction,
    decided: &Decided<'_>,
    now: impl Fn(&str) -> [State; 2],
    repair: bool,
) -> HeldRound {
    let mut paths = actions.held.clone();
    if let Some(lot) = current.filter(|lot| lot.pinned) {
        let deleted = |p: &HeldPath| {
            let displaced = match p.side {
                Side::Windows => &actions.displace_windows,
                Side::Wsl => &actions.displace_wsl,
            };
            displaced.iter().any(|d| d.path == p.path)
        };
        let queued = |p: &HeldPath| {
            !direction.allows(p.side)
                && (actions.queued)
                    .binary_search_by(|(side, path)| (*side, path.as_str()).cmp(&p.key()))
                    .is_ok()
        };
        for p in &lot.paths {
            let waiting = !decided.covers(&p.path) || now(&p.path) == p.states || queued(p);
            if waiting
                && !deleted(p)
                && let Err(at) = paths.binary_search_by(|h| h.key().cmp(&p.key()))
            {
                paths.insert(at, p.clone());
            }
        }
    }
    let change = if actions.held.is_empty() && !full {
        // A targeted round that held nothing: the lot as it was.
        HeldChange::Keep
    } else {
        held_change(current, &paths, full, direction, &actions.queued)
    };
    let pinned = lot_pinned(current, &paths, repair);
    HeldRound {
        change,
        paths,
        pinned,
    }
}

/// What a round does to the held lot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldChange {
    /// Nothing held before or now (or a targeted round that held nothing): no change.
    Keep,
    /// The round held exactly the deletions of the current lot: it keeps its id.
    Same,
    /// The round held other deletions: a new lot supersedes the current one.
    New,
    /// A full round held nothing: the current lot is dropped.
    Clear,
}

/// The change a round makes to the held lot `current`, from the deletions it held (`now`,
/// sorted). A targeted round (`full` false) that holds nothing leaves the lot alone: it
/// did not look at the paths the lot names.
///
/// The guard only counts deletions on the sides the round's `direction` writes; the
/// others are `queued` (sorted). The lot's deletions on a side the round does not write
/// stay in the lot while each is still queued: a restricted mode (`push-only`, `paused`)
/// neither applies nor forgets them, and the lot keeps its id for a later approval.
pub(crate) fn held_change(
    current: Option<&HeldLotRecord>,
    now: &[HeldPath],
    full: bool,
    direction: Direction,
    queued: &[(Side, String)],
) -> HeldChange {
    let Some(lot) = current else {
        return if now.is_empty() {
            HeldChange::Keep
        } else {
            HeldChange::New
        };
    };
    if lot.paths == now {
        return HeldChange::Same;
    }
    let still_queued = |p: &HeldPath| {
        queued
            .binary_search_by(|(side, path)| (*side, path.as_str()).cmp(&(p.side, &p.path)))
            .is_ok()
    };
    let written = lot.paths.iter().filter(|p| direction.allows(p.side));
    let waiting = lot.paths.iter().filter(|p| !direction.allows(p.side));
    // What the guard saw of the lot is all it held, and the rest waits in the queue.
    let unchanged = written.eq(now.iter()) && waiting.clone().all(still_queued);
    let partial = waiting.count() > 0;
    match now.is_empty() {
        false if partial && unchanged => HeldChange::Same,
        false => HeldChange::New,
        true if !full => HeldChange::Keep,
        true if partial && unchanged => HeldChange::Keep,
        true => HeldChange::Clear,
    }
}

/// Why `jumelle approve` refuses `lot` in a round that writes only `direction`: approving
/// deletions on a side the mode does not write would apply none of them there and look
/// like success. `None`: it may be approved.
pub(crate) fn mode_refuses(lot: &HeldLotRecord, direction: Direction) -> Option<String> {
    let side = [Side::Windows, Side::Wsl]
        .into_iter()
        .find(|&side| !direction.allows(side) && lot.count(side) > 0)?;
    Some(format!(
        "lot {} holds {} {}, which the current mode does not write: approve it in a mode \
         that writes there (`jumelle mode two-way`); the lot waits until then",
        lot.id,
        lot.describe(side),
        match side {
            Side::Windows => "on Windows",
            Side::Wsl => "in WSL",
        }
    ))
}

/// Where a committed round decided, for [`Decisions::record_round`]: inside its scope (and
/// on the one path of a `jumelle resolve`), and not on a path its scans could not read.
pub(crate) struct Decided<'a> {
    /// The round's scope (`None`: a full round).
    pub scope: Option<&'a crate::scope::Scope>,
    /// The one path a `jumelle resolve` decides.
    pub only: Option<&'a str>,
    /// Paths the scans skipped (held at their agreed state by `hold_unreadable`, with
    /// everything below them; `""` holds the whole tree).
    unreadable: std::collections::BTreeSet<&'a str>,
}

impl<'a> Decided<'a> {
    pub(crate) fn new(
        scope: Option<&'a crate::scope::Scope>,
        only: Option<&'a str>,
        unreadable: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        Self {
            scope,
            only,
            unreadable: (unreadable.into_iter())
                .map(|p| p.trim_end_matches('/'))
                .collect(),
        }
    }

    /// True if the round decided `path`: a frozen record there is replaced by what the
    /// round found (or dropped). A path held unreadable was not looked at: its record
    /// stays, as a hostile peer could otherwise erase it by reporting a skip.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.scope.is_none_or(|s| s.covers(path))
            && self.only.is_none_or(|o| o == path)
            && !self.held_unreadable(path)
    }

    fn held_unreadable(&self, path: &str) -> bool {
        if self.unreadable.is_empty() {
            return false;
        }
        self.unreadable.contains("")
            || self.unreadable.contains(path)
            || (path.match_indices('/')).any(|(i, _)| self.unreadable.contains(&path[..i]))
    }
}

impl Decisions {
    /// The held lot `lot` names, if it is the one waiting for approval; otherwise why not
    /// (unknown, applied, or superseded by a newer lot), naming the lot that waits. The
    /// rule of `jumelle approve <lot>`, shared by the session and the simulation.
    pub(crate) fn waiting_lot(&self, lot: u64) -> Result<&HeldLotRecord, String> {
        match &self.held {
            Some(h) if h.id == lot => Ok(h),
            waiting => Err(format!(
                "lot {lot} is not waiting for approval (unknown, already applied or \
                 superseded by a newer sync); {}",
                match waiting {
                    Some(h) => format!(
                        "the lot waiting for approval is {} ({} on Windows, {} in WSL)",
                        h.id,
                        h.describe(Side::Windows),
                        h.describe(Side::Wsl)
                    ),
                    None => "no changes are waiting for approval".to_owned(),
                }
            )),
        }
    }

    /// Records what a committed round decided, after its commit: the change to the held
    /// lot (`held`, from [`held_round`]) and the frozen conflicts of `actions` where the
    /// round decided (`decided`). True if anything changed. The one place both the
    /// session and the simulation do it.
    pub(crate) fn record_round(
        &mut self,
        rules: &crate::conflict_rules::Rules,
        actions: &crate::reconcile::Actions,
        held: &HeldRound,
        new_id: impl FnOnce() -> u64,
        created: u64,
        decided: &Decided<'_>,
    ) -> bool {
        let frozen: Vec<FrozenRecord> = (actions.frozen.iter())
            .map(|f| FrozenRecord {
                path: f.path.clone(),
                versions: f.versions,
                agreed: f.agreed,
                rule: rules.label(f.rule),
            })
            .collect();
        self.record(
            held.change,
            &held.paths,
            new_id,
            created,
            held.pinned,
            frozen,
            |path| decided.covers(path),
        )
    }

    /// Records what a committed round decided: the change to the held lot (`held`, with
    /// the deletions it held, the id a new lot takes and whether only an approval applies
    /// it, see [`lot_pinned`]) and the frozen conflicts it found where it decided (see
    /// [`update_frozen`](Self::update_frozen)). True if anything changed. The session and
    /// the simulation share it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        held: HeldChange,
        held_now: &[HeldPath],
        new_id: impl FnOnce() -> u64,
        created: u64,
        pinned: bool,
        frozen: Vec<FrozenRecord>,
        decided: impl Fn(&str) -> bool,
    ) -> bool {
        let mut changed = false;
        match held {
            HeldChange::New => {
                let id = new_id();
                self.held = Some(HeldLotRecord {
                    id,
                    created,
                    paths: held_now.to_vec(),
                    pinned,
                });
                self.last_lot = self.last_lot.max(id);
                changed = true;
            }
            HeldChange::Clear => {
                self.held = None;
                changed = true;
            }
            // Repair held the deletions of the lot waiting: only an approval applies them now.
            HeldChange::Same => {
                if pinned
                    && let Some(lot) = &mut self.held
                    && !lot.pinned
                {
                    lot.pinned = true;
                    changed = true;
                }
            }
            HeldChange::Keep => {}
        }
        self.update_frozen(frozen, decided) || changed
    }

    /// Records the frozen conflicts a round found: every frozen path that the round
    /// decided (`decided(path)`) is replaced by what it found now. True if anything
    /// changed.
    pub(crate) fn update_frozen(
        &mut self,
        now: Vec<FrozenRecord>,
        decided: impl Fn(&str) -> bool,
    ) -> bool {
        let before = self.frozen.clone();
        self.frozen.retain(|path, _| !decided(path));
        for f in now {
            self.frozen.insert(f.path.clone(), f);
        }
        before != self.frozen
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        self.encode_version(VERSION)
    }

    /// The file in format `version` (1 only for tests: it cannot hold an overwrite).
    fn encode_version(&self, version: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(PREFIX);
        out.push(version);
        out.extend_from_slice(&self.last_lot.to_le_bytes());
        match &self.held {
            None => out.push(0),
            Some(lot) => {
                out.push(if lot.pinned { 2 } else { 1 });
                out.extend_from_slice(&lot.id.to_le_bytes());
                out.extend_from_slice(&lot.created.to_le_bytes());
                out.extend_from_slice(&(lot.paths.len() as u64).to_le_bytes());
                for p in &lot.paths {
                    out.push(match p.side {
                        Side::Windows => 0,
                        Side::Wsl => 1,
                    });
                    if version >= 2 {
                        out.push(match p.kind {
                            HeldKind::Deletion => 0,
                            HeldKind::Overwrite => 1,
                        });
                    }
                    put_path(&mut out, &p.path);
                    put_state(&mut out, p.states[0]);
                    put_state(&mut out, p.states[1]);
                }
            }
        }
        out.extend_from_slice(&(self.frozen.len() as u64).to_le_bytes());
        for f in self.frozen.values() {
            put_path(&mut out, &f.path);
            for v in &f.versions {
                out.extend_from_slice(&v.len.to_le_bytes());
                out.extend_from_slice(&v.hash);
            }
            put_state(&mut out, f.agreed);
            let rule = truncated(&f.rule);
            out.extend_from_slice(&(rule.len() as u32).to_le_bytes());
            out.extend_from_slice(rule.as_bytes());
        }
        let checksum = *blake3::hash(&out).as_bytes();
        out.extend_from_slice(&checksum);
        out
    }

    /// Reads a decisions file. `Ok(None)` if it is damaged or not such a file; an error
    /// only for a newer format version (checked before the checksum).
    pub(crate) fn decode(bytes: &[u8]) -> Result<Option<Self>, Newer> {
        if let Some(head) = bytes.get(..8)
            && head[..7] == PREFIX[..]
            && head[7] > VERSION
        {
            return Err(Newer {
                version: head[7],
                supported: VERSION,
            });
        }
        Ok(decode_known(bytes))
    }
}

/// `rule` cut to [`MAX_RULE`] bytes at a character boundary.
fn truncated(rule: &str) -> &str {
    if rule.len() <= MAX_RULE {
        return rule;
    }
    let mut end = MAX_RULE;
    while !rule.is_char_boundary(end) {
        end -= 1;
    }
    &rule[..end]
}

fn decode_known(bytes: &[u8]) -> Option<Decisions> {
    let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    if blake3::hash(body).as_bytes() != checksum {
        return None;
    }
    let mut r = Cursor(body);
    if r.take(7)? != PREFIX {
        return None;
    }
    let version = r.u8()?;
    if !(1..=VERSION).contains(&version) {
        return None;
    }
    let last_lot = r.u64()?;
    if last_lot > MAX_SEQ {
        return None;
    }
    let held = match r.u8()? {
        0 => None,
        flag @ (1 | 2) => {
            let id = r.u64()?;
            let created = r.u64()?;
            let n = r.count()?;
            let mut paths = Vec::new();
            for _ in 0..n {
                let side = match r.u8()? {
                    0 => Side::Windows,
                    1 => Side::Wsl,
                    _ => return None,
                };
                // Version 1 held deletions only.
                let kind = match if version >= 2 { r.u8()? } else { 0 } {
                    0 => HeldKind::Deletion,
                    1 => HeldKind::Overwrite,
                    _ => return None,
                };
                let path = r.path()?;
                let states = [r.state()?, r.state()?];
                // A held change is of a file that side holds; an overwrite is of a Windows
                // file, by something WSL holds.
                let held_file = match side {
                    Side::Windows => states[0],
                    Side::Wsl => states[1],
                };
                let valid = matches!(held_file, Some(Entry::File(_)))
                    && (kind == HeldKind::Deletion
                        || (side == Side::Windows && states[1].is_some()));
                if !valid {
                    return None;
                }
                paths.push(HeldPath {
                    side,
                    path,
                    kind,
                    states,
                });
            }
            // Sorted and without duplicates, as written; numbered like the journal.
            if id == 0 || id > last_lot || paths.windows(2).any(|w| w[0].key() >= w[1].key()) {
                return None;
            }
            Some(HeldLotRecord {
                id,
                created,
                paths,
                pinned: flag == 2,
            })
        }
        _ => return None,
    };
    let mut frozen = BTreeMap::new();
    for _ in 0..r.count()? {
        let path = r.path()?;
        let versions = [r.version()?, r.version()?];
        let agreed = r.state()?;
        let len = u32::from_le_bytes(r.array()?) as usize;
        if len > MAX_RULE {
            return None;
        }
        let rule = std::str::from_utf8(r.take(len)?).ok()?.to_owned();
        let record = FrozenRecord {
            path: path.clone(),
            versions,
            agreed,
            rule,
        };
        // Sorted and without duplicates, as written: what decodes encodes back the same.
        if frozen
            .last_key_value()
            .is_some_and(|(last, _): (&String, _)| *last >= path)
        {
            return None;
        }
        frozen.insert(path, record);
    }
    if !r.0.is_empty() {
        return None;
    }
    Some(Decisions {
        held,
        frozen,
        last_lot,
    })
}

/// [`sample`] without its overwrite, in the format of version 1 (0.4 builds before ADR
/// 0021), without its checksum: for tests and a fuzz seed.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn sample_v1() -> (Decisions, Vec<u8>) {
    let mut d = sample();
    if let Some(lot) = &mut d.held {
        lot.paths.retain(|p| p.kind == HeldKind::Deletion);
    }
    let bytes = d.encode_version(1);
    let body = bytes[..bytes.len() - 32].to_vec();
    (d, body)
}

/// A file of every kind of content: for tests and the fuzz seeds.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn sample() -> Decisions {
    let v = |n: u8| Version {
        len: u64::from(n),
        hash: [n; 32],
    };
    let file = |n: u8| Some(Entry::File(v(n)));
    let frozen = FrozenRecord {
        path: "a/clash.txt".into(),
        versions: [v(2), v(3)],
        agreed: file(1),
        rule: "default (freeze)".into(),
    };
    Decisions {
        last_lot: 42,
        held: Some(HeldLotRecord {
            id: 42,
            created: 1_800_000_000,
            paths: vec![
                HeldPath {
                    side: Side::Windows,
                    path: "o".into(),
                    kind: HeldKind::Overwrite,
                    states: [file(6), file(7)],
                },
                HeldPath {
                    side: Side::Windows,
                    path: "x".into(),
                    kind: HeldKind::Deletion,
                    states: [file(4), None],
                },
                HeldPath {
                    side: Side::Wsl,
                    path: "d/y".into(),
                    kind: HeldKind::Deletion,
                    states: [Some(Entry::Dir), file(5)],
                },
            ],
            pinned: false,
        }),
        frozen: [(frozen.path.clone(), frozen)].into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(n: u8) -> Version {
        Version {
            len: u64::from(n),
            hash: [n; 32],
        }
    }

    fn file(n: u8) -> State {
        Some(Entry::File(v(n)))
    }

    #[test]
    fn round_trip_and_damage() {
        let d = sample();
        let bytes = d.encode();
        assert_eq!(Decisions::decode(&bytes), Ok(Some(d.clone())));
        assert_eq!(
            Decisions::decode(&Decisions::default().encode()),
            Ok(Some(Decisions::default()))
        );
        for cut in 0..bytes.len() {
            assert_eq!(Decisions::decode(&bytes[..cut]), Ok(None), "cut at {cut}");
        }
        let mut flipped = bytes.clone();
        flipped[20] ^= 1;
        assert_eq!(Decisions::decode(&flipped), Ok(None));
        let mut newer = bytes;
        newer[7] = VERSION + 1;
        assert!(
            Decisions::decode(&newer).is_err(),
            "a newer format is refused"
        );
    }

    #[test]
    fn version_1_is_read_as_deletions_and_rewritten_in_the_current_format() {
        let (d, body) = sample_v1();
        assert_eq!(body[7], 1);
        let file = [&body[..], blake3::hash(&body).as_bytes()].concat();
        let read = Decisions::decode(&file)
            .unwrap()
            .expect("a version 1 file reads");
        assert_eq!(read, d);
        let lot = read.held.as_ref().unwrap();
        assert_eq!(lot.paths.len(), 2);
        assert!(lot.paths.iter().all(|p| p.kind == HeldKind::Deletion));
        let again = read.encode();
        assert_eq!(again[7], VERSION);
        assert_eq!(Decisions::decode(&again), Ok(Some(d)));
        for cut in 0..file.len() {
            assert_eq!(Decisions::decode(&file[..cut]), Ok(None), "cut at {cut}");
        }
    }

    #[test]
    fn a_lot_counts_its_deletions_and_overwrites() {
        let d = sample();
        let lot = d.held.as_ref().unwrap();
        assert_eq!(lot.count(Side::Windows), 2);
        assert_eq!(lot.count_kind(Side::Windows, HeldKind::Overwrite), 1);
        assert_eq!(
            lot.describe(Side::Windows),
            "1 deletion(s) and 1 overwrite(s)"
        );
        assert_eq!(lot.describe(Side::Wsl), "1 deletion(s)");
        assert_eq!(describe(0, 3), "3 overwrite(s)");
        let pending = PendingDecisions::from(&d);
        let windows = &pending.held[0];
        assert_eq!(
            (
                windows.side,
                windows.count,
                windows.deletions,
                windows.overwrites
            ),
            (Side::Windows, 2, 1, 1)
        );
        let wsl = &pending.held[1];
        assert_eq!((wsl.count, wsl.deletions, wsl.overwrites), (1, 1, 0));
    }

    #[test]
    fn invalid_contents_behind_a_valid_checksum_are_refused() {
        let seal = |mut body: Vec<u8>| {
            body.truncate(body.len() - 32);
            let c = *blake3::hash(&body).as_bytes();
            body.extend_from_slice(&c);
            body
        };
        // A held "deletion" of a file the side does not hold.
        let mut d = sample();
        if let Some(lot) = &mut d.held {
            lot.paths[1].states = [None, file(4)];
        }
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        // An overwrite of a WSL file (the guard counts only deletions there), of a file
        // Windows does not hold, or by nothing.
        for (side, states) in [
            (Side::Wsl, [file(6), file(7)]),
            (Side::Windows, [Some(Entry::Dir), file(7)]),
            (Side::Windows, [file(6), None]),
        ] {
            let mut d = sample();
            if let Some(lot) = &mut d.held {
                (lot.paths[0].side, lot.paths[0].states) = (side, states);
                lot.paths.sort_by(|a, b| a.key().cmp(&b.key()));
            }
            assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None), "{side:?}");
        }
        // An unknown kind.
        let bytes = sample().encode();
        let at = 8 + 8 + 1 + 8 + 8 + 8 + 1;
        assert_eq!(bytes[at], 1, "the sample's first path is an overwrite");
        let mut unknown = bytes.clone();
        unknown[at] = 2;
        assert_eq!(Decisions::decode(&seal(unknown)), Ok(None));
        // Unsorted paths.
        let mut d = sample();
        if let Some(lot) = &mut d.held {
            lot.paths.reverse();
        }
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        // A lot numbered past the last lot id.
        let mut d = sample();
        d.last_lot = 41;
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        let mut d = sample();
        d.last_lot = u64::MAX;
        if let Some(lot) = &mut d.held {
            lot.id = u64::MAX;
        }
        assert_eq!(
            Decisions::decode(&seal(d.encode())),
            Ok(None),
            "no overflow"
        );
        // A path the tree parser refuses.
        let mut d = sample();
        if let Some(lot) = &mut d.held {
            lot.paths[0].path = "../x".into();
        }
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        // Frozen conflicts out of order or repeated (found by fuzzing: such a file
        // decoded, then encoded back to other bytes).
        let only = |path: &str| {
            let record = FrozenRecord {
                path: path.into(),
                versions: [v(2), v(3)],
                agreed: file(1),
                rule: "default (freeze)".into(),
            };
            let d = Decisions {
                frozen: [(path.to_owned(), record)].into_iter().collect(),
                ..Decisions::default()
            };
            let bytes = d.encode();
            // Header, last lot, no held lot, count: then the record, then the checksum.
            bytes[8 + 8 + 1 + 8..bytes.len() - 32].to_vec()
        };
        let mut both = Decisions::default().encode();
        both.truncate(8 + 8 + 1);
        both.extend_from_slice(&2u64.to_le_bytes());
        let sorted = [only("a"), only("b")].concat();
        let well_formed = seal([both.clone(), sorted, vec![0; 32]].concat());
        let decoded = Decisions::decode(&well_formed).unwrap().unwrap();
        assert_eq!(decoded.encode(), well_formed);
        for records in [[only("b"), only("a")], [only("a"), only("a")]] {
            let bytes = seal([both.clone(), records.concat(), vec![0; 32]].concat());
            assert_eq!(Decisions::decode(&bytes), Ok(None));
        }
    }

    #[test]
    fn the_frozen_id_is_the_status_conflict_id() {
        let d = sample();
        let f = &d.frozen["a/clash.txt"];
        assert_eq!(f.id(), crate::status::conflict_id("a/clash.txt"));
        assert_eq!(f.id().len(), 16);
        // It names the path: a new version keeps the id, so every output agrees on it.
        let mut other = f.clone();
        other.versions[1] = v(9);
        assert_eq!(other.id(), f.id());
    }

    #[test]
    fn held_changes() {
        let d = sample();
        let lot = d.held.as_ref().unwrap();
        let both = |current, now, full| held_change(current, now, full, Direction::Both, &[]);
        assert_eq!(both(Some(lot), &lot.paths, true), HeldChange::Same);
        assert_eq!(both(Some(lot), &lot.paths[..2], false), HeldChange::New);
        assert_eq!(both(None, &lot.paths, false), HeldChange::New);
        assert_eq!(both(Some(lot), &[], false), HeldChange::Keep);
        assert_eq!(both(Some(lot), &[], true), HeldChange::Clear);
        assert_eq!(both(None, &[], true), HeldChange::Keep);
    }

    #[test]
    fn a_lot_waits_while_a_restricted_mode_only_queues_its_deletions() {
        let d = sample();
        let lot = d.held.as_ref().unwrap();
        // The lot: "o" and "x" on Windows, "d/y" in WSL.
        let (windows, wsl) = (&lot.paths[..2], &lot.paths[2..]);
        let queued_wsl = [(Side::Wsl, "d/y".to_owned())];
        let queued_both = [
            (Side::Windows, "o".to_owned()),
            (Side::Windows, "x".to_owned()),
            (Side::Wsl, "d/y".to_owned()),
        ];
        // Push-only writes Windows: the guard holds "o" and "x" again, "d/y" is queued.
        let push = Direction::ToWindows;
        assert_eq!(
            held_change(Some(lot), windows, true, push, &queued_wsl),
            HeldChange::Same
        );
        // Paused writes nothing: both queued, nothing held, the lot stays.
        let paused = Direction::Neither;
        assert_eq!(
            held_change(Some(lot), &[], true, paused, &queued_both),
            HeldChange::Keep
        );
        // A deletion no longer queued (its file changed, or it was done by hand): the lot
        // is not the same any more.
        assert_eq!(
            held_change(Some(lot), windows, true, push, &[]),
            HeldChange::New
        );
        assert_eq!(
            held_change(Some(lot), &[], true, paused, &queued_wsl),
            HeldChange::Clear
        );
        // Pull-only writes WSL: holding "d/y" only, with "o" and "x" queued, is the same
        // lot.
        let queued_windows = [
            (Side::Windows, "o".to_owned()),
            (Side::Windows, "x".to_owned()),
        ];
        assert_eq!(
            held_change(Some(lot), wsl, true, Direction::ToWsl, &queued_windows),
            HeldChange::Same
        );
        // Push-only, and the guard held nothing on Windows: "x" was deleted by hand or
        // changed; the WSL part alone does not keep the lot.
        assert_eq!(
            held_change(Some(lot), &[], true, push, &queued_wsl),
            HeldChange::Clear
        );
    }

    #[test]
    fn a_lot_repair_held_stays_pinned_and_round_trips() {
        let mut d = sample();
        let lot = d.held.as_mut().unwrap();
        assert_eq!(lot.pinned(), None);
        lot.pinned = true;
        assert_eq!(lot.pinned(), Some(lot.approved()));
        let bytes = d.encode();
        assert_eq!(Decisions::decode(&bytes), Ok(Some(d.clone())));
        let lot = d.held.as_ref().unwrap();
        // A new lot that keeps one of its deletions keeps the protection; one that holds
        // none of them does not, unless repair held it.
        assert!(lot_pinned(Some(lot), &lot.paths[..1], false));
        let other = HeldPath {
            side: Side::Windows,
            path: "z".into(),
            kind: HeldKind::Deletion,
            states: [file(7), None],
        };
        assert!(!lot_pinned(Some(lot), std::slice::from_ref(&other), false));
        assert!(lot_pinned(None, &[other], true));
        let mut plain = lot.clone();
        plain.pinned = false;
        assert!(!lot_pinned(Some(&plain), &plain.paths, false));
    }

    #[test]
    fn approve_refuses_a_lot_on_a_side_the_mode_does_not_write() {
        let d = sample();
        let lot = d.held.as_ref().unwrap();
        assert_eq!(mode_refuses(lot, Direction::Both), None);
        let why = mode_refuses(lot, Direction::ToWindows).unwrap();
        assert!(why.contains("1 deletion(s) in WSL"), "{why}");
        let why = mode_refuses(lot, Direction::ToWsl).unwrap();
        assert!(
            why.contains("1 deletion(s) and 1 overwrite(s) on Windows"),
            "{why}"
        );
        assert!(mode_refuses(lot, Direction::Neither).is_some());
        let mut windows_only = lot.clone();
        windows_only.paths.retain(|p| p.side == Side::Windows);
        assert_eq!(mode_refuses(&windows_only, Direction::ToWindows), None);
    }

    #[test]
    fn frozen_conflicts_are_replaced_where_the_round_decided() {
        let mut d = sample();
        assert!(!d.update_frozen(Vec::new(), |p| p.starts_with("elsewhere/")));
        assert!(d.update_frozen(Vec::new(), |_| true));
        assert!(d.frozen.is_empty());
        let f = sample().frozen.into_values().next().unwrap();
        assert!(d.update_frozen(vec![f.clone()], |_| true));
        assert!(!d.update_frozen(vec![f], |_| true));
    }

    #[test]
    fn paths_held_unreadable_are_not_decided() {
        let full = Decided::new(None, None, ["a/b/", "c"]);
        for (path, decided) in [
            ("a/b", false),
            ("a/b/c", false),
            ("a/bc", true),
            ("a", true),
            ("c", false),
            ("c/d/e", false),
            ("cd", true),
            ("x", true),
        ] {
            assert_eq!(full.covers(path), decided, "{path}");
        }
        assert!(!Decided::new(None, None, [""]).covers("anything/at/all"));
        let resolve = Decided::new(None, Some("x"), std::iter::empty());
        assert!(resolve.covers("x") && !resolve.covers("y"));
        let mut scope = crate::scope::Scope::default();
        scope.add_shallow("s");
        let scoped = Decided::new(Some(&scope), None, ["s/held"]);
        assert!(scoped.covers("s/f") && !scoped.covers("s/held") && !scoped.covers("t/f"));
    }

    #[test]
    fn approve_must_name_the_waiting_lot() {
        let mut d = sample();
        let id = d.held.as_ref().unwrap().id;
        assert_eq!(d.waiting_lot(id).map(|h| h.id), Ok(id));
        let why = d.waiting_lot(id + 1).unwrap_err();
        assert!(why.contains(&format!("is {id} (")), "{why}");
        d.held = None;
        let why = d.waiting_lot(id).unwrap_err();
        assert!(why.contains("no changes are waiting"), "{why}");
    }
}
