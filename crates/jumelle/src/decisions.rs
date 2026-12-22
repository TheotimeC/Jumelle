//! What waits for the user's decision (ADR 0017): changes the mass-change guard held back
//! (deletions, and overwrites of Windows files, ADR 0021: the *held lot*, approved with
//! `jumelle approve <lot-id>`) and conflicts frozen by their policy (resolved with
//! `jumelle resolve`). Pure: no I/O, no time; [`crate::state`] reads and writes the file.
//!
//! Kept per folder pair, next to the agreed state, as `<pair>.decisions`, replaced
//! atomically (temporary file, flush, rename) only when its content changes:
//!
//! ```text
//! "JUMLDC\0" | version u8 (3) | u64 last lot id ever issued for the pair
//! | u8 held lot: 0 none, 1 a lot
//!   [ u64 lot id | u64 created (seconds since 1970, controller clock)
//!   | u32 issued | u64 per id issued to the lot while it waits (ascending, the last is
//!                  the lot id; at most MAX_ISSUED, the oldest dropped)
//!   | u64 paths | per path: u8 side (0 Windows, 1 WSL),
//!                           u8 kind (0 deletion, 1 overwrite of a Windows file),
//!                           u64 since (the lot id that first held this state),
//!                           u32 length, path, state on Windows, state in WSL ]
//! | u64 frozen | per conflict: u32 length, path, Windows version (u64 length, hash),
//!                              WSL version, agreed state, u32 length, rule (UTF-8)
//! | BLAKE3 of everything above (32)
//! ```
//!
//! States are encoded as in the journal (`0` absent, `1` folder, `2` file + length +
//! hash). Older versions (0.4 builds before ADR 0021's final form) are read and rewritten
//! in the current one at the next change: version 1 has no kind byte (every held path is a
//! deletion), versions 1 and 2 have no issued ids and no `since` (every path is taken as
//! held at the lot id) and may flag a lot as held by `jumelle repair` (2), which no longer
//! means anything: every held path is sticky. A damaged file reads as "nothing waiting"
//! (approving then fails with "unknown lot" and the next round holds the changes again,
//! past the threshold); a newer version is refused.
//!
//! **Sticky by path** (ADR 0021). Once a change at `(side, path)` is in the lot, every
//! later round holds it whatever the threshold and whatever version WSL now has, until it
//! is approved, applied by `--allow-mass-delete`, decided by `jumelle resolve`, or there is
//! no counted change left there (both sides agree again, Windows changed so that the
//! policy no longer replaces or deletes its file). A round that does not look at a path
//! keeps it as recorded. New held changes join the lot; a lot is never replaced by a
//! subset of itself.
//!
//! **Ids.** A new lot id is issued only when the lot gains a change or records a new state
//! for one (the journal sequence number of that round's intent); a change keeps the id at
//! which its current state was first held (`since`). `jumelle approve N` applies the
//! changes with `since <= N` that both sides still hold as recorded, so an id printed a
//! while ago still approves everything unchanged since, and never a state first held
//! after it.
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
/// The format this build writes, and the newest it reads (1 and 2 are read too).
pub(crate) const VERSION: u8 = 3;
/// Most ids of the waiting lot remembered for `jumelle approve` (the newest): an older id
/// is refused, never misread. An agent saving a held file every second issues one per
/// round, so this keeps about a quarter of an hour of them.
pub(crate) const MAX_ISSUED: usize = 1024;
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
/// done, what both sides held when it was last held (`[Windows, WSL]`), and the lot id at
/// which that state was first held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldPath {
    pub side: Side,
    pub path: String,
    pub kind: HeldKind,
    pub states: [State; 2],
    /// The lot id that first held `states` (`0` in [`Actions::held`](crate::reconcile::Actions::held):
    /// not numbered yet). `jumelle approve N` applies it only if `since <= N`.
    pub since: u64,
}

/// The changes waiting for approval on a pair (ADR 0017, ADR 0021).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldLotRecord {
    /// The lot id: the last id issued to it, when it gained a change or recorded a new
    /// state for one. A journal sequence number (ADR 0016).
    pub id: u64,
    /// When the lot was first held (seconds since 1970 on the controller's clock); kept
    /// while it waits.
    pub created: u64,
    /// The ids issued to this lot while it waited, ascending, the last one `id`; at most
    /// [`MAX_ISSUED`], the oldest dropped. `jumelle approve` accepts only these.
    pub issued: Vec<u64>,
    /// Sorted by side, then path.
    pub paths: Vec<HeldPath>,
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
/// [`Session::approve`](crate::Session::approve). Changes held later join the lot, which
/// then takes a new id; an earlier id still approves what was held at it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeldLot {
    /// The lot id: the journal sequence number (ADR 0016) of the last round that added a
    /// change to the lot or recorded a new state for one. A lot holding changes on both
    /// sides is listed once per side.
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
    /// When the lot was first held (controller clock).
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
    /// Every change of the lot, with what both sides held when it was last held: the
    /// changes a round holds whatever its threshold ([`Inputs::waiting`](crate::reconcile::Inputs::waiting)),
    /// or approves.
    pub(crate) fn approved(&self) -> Approved {
        self.paths
            .iter()
            .map(|p| ((p.side, p.path.clone()), p.states))
            .collect()
    }

    /// The lot as id `n` showed it: its changes whose current state was first held at or
    /// before `n`, under the id `n`.
    pub(crate) fn at(&self, n: u64) -> HeldLotRecord {
        HeldLotRecord {
            id: n,
            created: self.created,
            issued: vec![n],
            paths: (self.paths.iter())
                .filter(|p| p.since <= n)
                .cloned()
                .collect(),
        }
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
}

/// `deletions` and `overwrites` in words (see [`HeldLotRecord::describe`]).
pub(crate) fn describe(deletions: usize, overwrites: usize) -> String {
    match (deletions, overwrites) {
        (d, 0) => format!("{d} deletion(s)"),
        (0, o) => format!("{o} overwrite(s)"),
        (d, o) => format!("{d} deletion(s) and {o} overwrite(s)"),
    }
}

/// What a round does to the held lot, decided before its intent (a new id is the intent's
/// sequence number) and recorded after its commit ([`Decisions::record_round`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldRound {
    pub change: HeldChange,
    /// The changes the lot holds after the round, sorted; `since == 0` for those to be
    /// numbered with the new id.
    pub paths: Vec<HeldPath>,
}

/// What a round does to the held lot `current` (ADR 0021): the lot keeps every change the
/// round did not look at (`decided`: outside its scope, held unreadable, another path than
/// a resolve's) and every change the round still wants but refused for another reason
/// ([`Actions::still_waiting`](crate::reconcile::Actions::still_waiting): a mode that does
/// not write that side, a protection, a destination check), as recorded; it holds every
/// change the round held ([`Actions::held`](crate::reconcile::Actions::held)), keeping
/// the `since` of one whose kind and states did not change. Any other change of the lot
/// leaves it: the round applied it (approved, `--allow-mass-delete`, a resolve) or there
/// is no counted change left there.
pub(crate) fn held_round(
    current: Option<&HeldLotRecord>,
    actions: &crate::reconcile::Actions,
    decided: &Decided<'_>,
) -> HeldRound {
    let mut paths: Vec<HeldPath> = Vec::new();
    let held_now = |p: &HeldPath| {
        (actions.held)
            .binary_search_by(|h| h.key().cmp(&p.key()))
            .is_ok()
    };
    if let Some(lot) = current {
        for p in &lot.paths {
            let waiting = !decided.covers(&p.path)
                || (actions.still_waiting)
                    .binary_search_by(|(side, path)| (*side, path.as_str()).cmp(&p.key()))
                    .is_ok();
            if waiting && !held_now(p) {
                paths.push(p.clone());
            }
        }
    }
    for h in &actions.held {
        let before = current.and_then(|lot| {
            (lot.paths.binary_search_by(|p| p.key().cmp(&h.key())).ok()).map(|i| &lot.paths[i])
        });
        let since = match before {
            Some(p) if p.kind == h.kind && p.states == h.states => p.since,
            _ => 0,
        };
        paths.push(HeldPath { since, ..h.clone() });
    }
    paths.sort_by(|a, b| a.key().cmp(&b.key()));
    let change = match current {
        _ if paths.iter().any(|p| p.since == 0) => HeldChange::New,
        Some(lot) if lot.paths == paths => HeldChange::Keep,
        None => HeldChange::Keep,
        Some(_) if paths.is_empty() => HeldChange::Clear,
        Some(_) => HeldChange::Update,
    };
    HeldRound { change, paths }
}

/// What a round does to the held lot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldChange {
    /// The lot is unchanged (or there is none, and nothing was held).
    Keep,
    /// Changes left the lot and none joined it, nor took a new state: it keeps its id.
    Update,
    /// A change joined the lot, or took a new state: the lot takes a new id (a new lot
    /// if none was waiting).
    New,
    /// The last changes left the lot: nothing waits any more.
    Clear,
}

/// Why `jumelle approve` refuses `lot` (as [`Decisions::waiting_lot`] gives it) in a round
/// that writes only `direction`: approving changes on a side the mode does not write
/// would apply none of them there and look like success. `None`: it may be approved.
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
    /// What `jumelle approve <n>` approves: the waiting lot as id `n` showed it (its
    /// changes first held at or before `n`, see [`HeldLotRecord::at`]); otherwise why not
    /// (`n` was not issued to the waiting lot, is too old to be remembered, or nothing held
    /// then still waits as it was), naming the lot that waits. The rule of `jumelle
    /// approve`, shared by the session and the simulation.
    pub(crate) fn waiting_lot(&self, n: u64) -> Result<HeldLotRecord, String> {
        let Some(lot) = &self.held else {
            return Err(format!(
                "lot {n} is not waiting for approval: no changes are waiting for approval"
            ));
        };
        let waiting = format!(
            "the lot waiting for approval is {} ({} on Windows, {} in WSL)",
            lot.id,
            lot.describe(Side::Windows),
            lot.describe(Side::Wsl)
        );
        if lot.issued.binary_search(&n).is_err() {
            return Err(format!(
                "lot {n} is not waiting for approval (unknown, already applied, or too old: \
                 list the held changes again with `jumelle conflicts`); {waiting}"
            ));
        }
        let at = lot.at(n);
        if at.paths.is_empty() {
            return Err(format!(
                "nothing held at lot {n} still waits as it was then (every change was held \
                 again later, with a new version, or left the lot); {waiting}"
            ));
        }
        Ok(at)
    }

    /// Records what a committed round decided, after its commit: the change to the held
    /// lot (`held`, from [`held_round`]; a new id from `new_id`) and the frozen conflicts
    /// of `actions` where the round decided (`decided`). True if anything changed. The one
    /// place both the session and the simulation do it.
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
        self.record(held.change, &held.paths, new_id, created, frozen, |path| {
            decided.covers(path)
        })
    }

    /// Records what a committed round decided: the change to the held lot (`held`, with
    /// the changes it holds after the round and the id a new state takes) and the frozen
    /// conflicts it found where it decided (see [`update_frozen`](Self::update_frozen)).
    /// True if anything changed. The session and the simulation share it.
    pub(crate) fn record(
        &mut self,
        held: HeldChange,
        held_now: &[HeldPath],
        new_id: impl FnOnce() -> u64,
        created: u64,
        frozen: Vec<FrozenRecord>,
        decided: impl Fn(&str) -> bool,
    ) -> bool {
        let mut changed = true;
        match held {
            HeldChange::New => {
                let id = new_id();
                let paths = (held_now.iter())
                    .map(|p| HeldPath {
                        since: if p.since == 0 { id } else { p.since },
                        ..p.clone()
                    })
                    .collect();
                let lot = match self.held.take() {
                    Some(mut lot) => {
                        lot.id = id;
                        lot.issued.push(id);
                        let extra = lot.issued.len().saturating_sub(MAX_ISSUED);
                        lot.issued.drain(..extra);
                        lot.paths = paths;
                        lot
                    }
                    None => HeldLotRecord {
                        id,
                        created,
                        issued: vec![id],
                        paths,
                    },
                };
                self.held = Some(lot);
                self.last_lot = self.last_lot.max(id);
            }
            HeldChange::Update => match &mut self.held {
                Some(lot) => lot.paths = held_now.to_vec(),
                None => changed = false,
            },
            HeldChange::Clear => changed = self.held.take().is_some(),
            HeldChange::Keep => changed = false,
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

    /// The file in format `version` (1 and 2 only for tests: they cannot hold every lot).
    fn encode_version(&self, version: u8) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(PREFIX);
        out.push(version);
        out.extend_from_slice(&self.last_lot.to_le_bytes());
        match &self.held {
            None => out.push(0),
            Some(lot) => {
                out.push(1);
                out.extend_from_slice(&lot.id.to_le_bytes());
                out.extend_from_slice(&lot.created.to_le_bytes());
                if version >= 3 {
                    out.extend_from_slice(&(lot.issued.len() as u32).to_le_bytes());
                    for id in &lot.issued {
                        out.extend_from_slice(&id.to_le_bytes());
                    }
                }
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
                    if version >= 3 {
                        out.extend_from_slice(&p.since.to_le_bytes());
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
        // 2: held by `jumelle repair`, in versions 1 and 2 only; every lot is sticky now.
        flag @ (1 | 2) if flag == 1 || version < 3 => {
            let id = r.u64()?;
            let created = r.u64()?;
            let issued = if version >= 3 {
                let n = u32::from_le_bytes(r.array()?) as usize;
                if n == 0 || n > MAX_ISSUED {
                    return None;
                }
                let mut issued = Vec::with_capacity(n);
                for _ in 0..n {
                    issued.push(r.u64()?);
                }
                // Ascending, the last one the lot id.
                if issued.windows(2).any(|w| w[0] >= w[1]) || issued.last() != Some(&id) {
                    return None;
                }
                issued
            } else {
                vec![id]
            };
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
                let since = if version >= 3 { r.u64()? } else { id };
                if since == 0 || since > id {
                    return None;
                }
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
                    since,
                });
            }
            // Sorted and without duplicates, as written; numbered like the journal.
            if id == 0 || id > last_lot || paths.windows(2).any(|w| w[0].key() >= w[1].key()) {
                return None;
            }
            Some(HeldLotRecord {
                id,
                created,
                issued,
                paths,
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
    old_sample(1)
}

/// [`sample`] in the format of version 2 (0.4 builds with overwrites but before `since`),
/// without its checksum: for tests and a fuzz seed.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn sample_v2() -> (Decisions, Vec<u8>) {
    old_sample(2)
}

/// [`sample`] as an older `version` holds it (every change held at the lot id), with the
/// bytes of that version, checksum cut off.
#[cfg(any(test, feature = "fuzzing"))]
fn old_sample(version: u8) -> (Decisions, Vec<u8>) {
    let mut d = sample();
    if let Some(lot) = &mut d.held {
        if version < 2 {
            lot.paths.retain(|p| p.kind == HeldKind::Deletion);
        }
        lot.issued = vec![lot.id];
        for p in &mut lot.paths {
            p.since = lot.id;
        }
    }
    let bytes = d.encode_version(version);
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
            issued: vec![17, 30, 42],
            paths: vec![
                HeldPath {
                    side: Side::Windows,
                    path: "o".into(),
                    kind: HeldKind::Overwrite,
                    states: [file(6), file(7)],
                    since: 42,
                },
                HeldPath {
                    side: Side::Windows,
                    path: "x".into(),
                    kind: HeldKind::Deletion,
                    states: [file(4), None],
                    since: 17,
                },
                HeldPath {
                    side: Side::Wsl,
                    path: "d/y".into(),
                    kind: HeldKind::Deletion,
                    states: [Some(Entry::Dir), file(5)],
                    since: 30,
                },
            ],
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
    fn older_versions_are_read_and_rewritten_in_the_current_format() {
        for (version, (d, body)) in [(1, sample_v1()), (2, sample_v2())] {
            assert_eq!(body[7], version);
            let file = [&body[..], blake3::hash(&body).as_bytes()].concat();
            let read = Decisions::decode(&file)
                .unwrap()
                .expect("an older file reads");
            assert_eq!(read, d, "version {version}");
            let lot = read.held.as_ref().unwrap();
            // Every change taken as held at the lot id, the only id remembered.
            assert_eq!(lot.issued, [lot.id]);
            assert!(lot.paths.iter().all(|p| p.since == lot.id));
            if version == 1 {
                assert_eq!(lot.paths.len(), 2);
                assert!(lot.paths.iter().all(|p| p.kind == HeldKind::Deletion));
            }
            let again = read.encode();
            assert_eq!(again[7], VERSION);
            assert_eq!(Decisions::decode(&again), Ok(Some(d)));
            for cut in 0..file.len() {
                assert_eq!(Decisions::decode(&file[..cut]), Ok(None), "cut at {cut}");
            }
            // A lot `jumelle repair` held (flag 2) reads as any lot.
            let mut repair = body.clone();
            let flag = 8 + 8;
            assert_eq!(repair[flag], 1);
            repair[flag] = 2;
            let file = [&repair[..], blake3::hash(&repair).as_bytes()].concat();
            assert!(Decisions::decode(&file).unwrap().is_some());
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
        // An unknown kind: after the header, the lot's id, creation, 3 issued ids, its path
        // count and the first path's side.
        let bytes = sample().encode();
        let at = 8 + 8 + 1 + 8 + 8 + 4 + 3 * 8 + 8 + 1;
        assert_eq!(bytes[at], 1, "the sample's first path is an overwrite");
        let mut unknown = bytes.clone();
        unknown[at] = 2;
        assert_eq!(Decisions::decode(&seal(unknown)), Ok(None));
        // The flag of a lot `jumelle repair` held, gone in version 3.
        let mut repair = bytes.clone();
        repair[8 + 8] = 2;
        assert_eq!(Decisions::decode(&seal(repair)), Ok(None));
        // Ids issued out of order, none, one past the lot id, or a `since` of 0 or past
        // the lot id.
        let broken: [fn(&mut HeldLotRecord); 6] = [
            |l| l.issued.reverse(),
            |l| l.issued.clear(),
            |l| l.issued.push(43),
            |l| l.issued.insert(1, 17),
            |l| l.paths[0].since = 0,
            |l| l.paths[1].since = 43,
        ];
        for (n, f) in broken.into_iter().enumerate() {
            let mut d = sample();
            d.last_lot = 50;
            if let Some(lot) = &mut d.held {
                f(lot);
            }
            assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None), "case {n}");
        }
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

    /// Actions holding `held` (with `since` 0, as reconciliation gives them) and keeping
    /// `still_waiting`.
    fn actions(held: &[HeldPath], still_waiting: &[(Side, &str)]) -> crate::reconcile::Actions {
        let mut a = crate::reconcile::Actions::default();
        a.held = (held.iter())
            .map(|h| HeldPath {
                since: 0,
                ..h.clone()
            })
            .collect();
        a.held.sort_by(|a, b| a.key().cmp(&b.key()));
        a.still_waiting = (still_waiting.iter())
            .map(|(side, path)| (*side, (*path).to_owned()))
            .collect();
        a.still_waiting.sort();
        a
    }

    fn keys(paths: &[HeldPath]) -> Vec<(Side, &str, u64)> {
        paths
            .iter()
            .map(|p| (p.side, p.path.as_str(), p.since))
            .collect()
    }

    /// Held is sticky by path (ADR 0021): what the round did not look at, or still wants
    /// but refused, stays as recorded; what it held again keeps its `since` unless its
    /// state changed; anything else leaves the lot.
    #[test]
    fn a_round_keeps_what_it_did_not_look_at_and_numbers_new_states() {
        let d = sample();
        let lot = d.held.as_ref().unwrap();
        let full = Decided::new(None, None, std::iter::empty());
        // Held again as recorded: the same lot.
        let r = held_round(Some(lot), &actions(&lot.paths, &[]), &full);
        assert_eq!((r.change, &r.paths), (HeldChange::Keep, &lot.paths));
        // A full round that holds nothing and keeps nothing: the lot is cleared.
        let r = held_round(Some(lot), &actions(&[], &[]), &full);
        assert_eq!((r.change, r.paths.len()), (HeldChange::Clear, 0));
        // A round over folder "d" only, holding nothing: "o" and "x" were not looked at.
        let mut scope = crate::scope::Scope::default();
        scope.add_shallow("d");
        let d_only = Decided::new(Some(&scope), None, std::iter::empty());
        let r = held_round(Some(lot), &actions(&[], &[]), &d_only);
        assert_eq!(r.change, HeldChange::Update);
        assert_eq!(
            keys(&r.paths),
            [(Side::Windows, "o", 42), (Side::Windows, "x", 17)]
        );
        // The same round, with "d/y" refused (a mode that does not write WSL): kept.
        let r = held_round(Some(lot), &actions(&[], &[(Side::Wsl, "d/y")]), &d_only);
        assert_eq!((r.change, &r.paths), (HeldChange::Keep, &lot.paths));
        // WSL saved "o" again: held with its new state, to be numbered; the rest kept.
        let mut o = lot.paths[0].clone();
        o.states[1] = file(9);
        let r = held_round(
            Some(lot),
            &actions(&[o.clone()], &[]),
            &Decided::new(None, Some("o"), []),
        );
        assert_eq!(r.change, HeldChange::New);
        assert_eq!(
            keys(&r.paths),
            [
                (Side::Windows, "o", 0),
                (Side::Windows, "x", 17),
                (Side::Wsl, "d/y", 30)
            ]
        );
        // A deletion that became an overwrite (WSL wrote the file back): a new state too.
        let mut x = lot.paths[1].clone();
        (x.kind, x.states[1]) = (HeldKind::Overwrite, file(8));
        let r = held_round(
            Some(lot),
            &actions(&[x], &[]),
            &Decided::new(None, Some("x"), []),
        );
        assert_eq!(r.change, HeldChange::New);
        assert_eq!(r.paths[1].since, 0);
        // A new change joins the lot; nothing is replaced by a subset.
        let z = HeldPath {
            side: Side::Windows,
            path: "z".into(),
            kind: HeldKind::Deletion,
            states: [file(3), None],
            since: 0,
        };
        let r = held_round(
            Some(lot),
            &actions(std::slice::from_ref(&z), &[]),
            &Decided::new(None, Some("z"), []),
        );
        assert_eq!(r.change, HeldChange::New);
        assert_eq!(r.paths.len(), 4);
        // No lot yet: what the round held is a new lot; nothing held, nothing to do.
        let r = held_round(None, &actions(&[z], &[]), &full);
        assert_eq!(r.change, HeldChange::New);
        let r = held_round(None, &actions(&[], &[]), &full);
        assert_eq!(r.change, HeldChange::Keep);
    }

    #[test]
    fn a_new_state_takes_a_new_id_and_older_ids_approve_what_they_showed() {
        let mut d = sample();
        let lot = d.held.clone().unwrap();
        // WSL saved "o" again: lot 50, "o" since 50, the others keep theirs.
        let mut o = lot.paths[0].clone();
        o.states[1] = file(9);
        let r = held_round(
            Some(&lot),
            &actions(&[o], &[]),
            &Decided::new(None, Some("o"), []),
        );
        assert!(d.record(r.change, &r.paths, || 50, 7, Vec::new(), |_| false));
        let now = d.held.clone().unwrap();
        assert_eq!(
            (now.id, now.created, &now.issued[..]),
            (50, 1_800_000_000, &[17, 30, 42, 50][..])
        );
        assert_eq!(
            keys(&now.paths),
            [
                (Side::Windows, "o", 50),
                (Side::Windows, "x", 17),
                (Side::Wsl, "d/y", 30)
            ]
        );
        assert_eq!(d.last_lot, 50);
        assert_eq!(Decisions::decode(&d.encode()), Ok(Some(d.clone())));
        // Lot 42 (printed before the save) approves "x" and "d/y", not WSL's new "o".
        let at = d.waiting_lot(42).unwrap();
        assert_eq!(
            keys(&at.paths),
            [(Side::Windows, "x", 17), (Side::Wsl, "d/y", 30)]
        );
        assert_eq!(at.id, 42);
        assert_eq!(
            keys(&d.waiting_lot(17).unwrap().paths),
            [(Side::Windows, "x", 17)]
        );
        assert_eq!(d.waiting_lot(50).unwrap().paths.len(), 3);
        // Never issued to this lot, or after it: refused, naming the lot waiting.
        for n in [16, 20, 51] {
            let why = d.waiting_lot(n).unwrap_err();
            assert!(why.contains("the lot waiting for approval is 50"), "{why}");
        }
        // "x" left the lot (both sides agree again): the lot keeps its id; lot 17 now
        // names nothing that still waits, and is refused.
        let r = held_round(
            d.held.as_ref(),
            &actions(&[], &[]),
            &Decided::new(None, Some("x"), []),
        );
        assert_eq!(r.change, HeldChange::Update);
        assert!(d.record(
            r.change,
            &r.paths,
            || unreachable!(),
            8,
            Vec::new(),
            |_| false
        ));
        assert_eq!(d.held.as_ref().unwrap().id, 50);
        let why = d.waiting_lot(17).unwrap_err();
        assert!(why.contains("nothing held at lot 17"), "{why}");
        // v1 -> v2 -> v1: a new `since` each time, never the old one back.
        let mut back = d.held.as_ref().unwrap().paths[0].clone();
        back.states[1] = file(7);
        let r = held_round(
            d.held.as_ref(),
            &actions(&[back], &[]),
            &Decided::new(None, Some("o"), []),
        );
        d.record(r.change, &r.paths, || 60, 9, Vec::new(), |_| false);
        assert_eq!(d.held.as_ref().unwrap().paths[0].since, 60);
        assert!(
            d.waiting_lot(50)
                .unwrap()
                .paths
                .iter()
                .all(|p| p.path != "o")
        );
        // Cleared: every id is refused.
        assert!(d.record(
            HeldChange::Clear,
            &[],
            || unreachable!(),
            10,
            Vec::new(),
            |_| false
        ));
        let why = d.waiting_lot(60).unwrap_err();
        assert!(why.contains("no changes are waiting"), "{why}");
    }

    #[test]
    fn a_lot_remembers_its_newest_ids_only() {
        let mut d = sample();
        let mut paths = d.held.as_ref().unwrap().paths.clone();
        for id in 100..100 + MAX_ISSUED as u64 {
            paths[0].since = 0;
            paths[0].states[1] = Some(Entry::File(Version {
                len: id,
                hash: [1; 32],
            }));
            assert!(d.record(HeldChange::New, &paths, || id, 0, Vec::new(), |_| false));
            paths = d.held.as_ref().unwrap().paths.clone();
        }
        let lot = d.held.as_ref().unwrap();
        assert_eq!(lot.issued.len(), MAX_ISSUED);
        assert_eq!(lot.issued[0], 100);
        assert_eq!(Decisions::decode(&d.encode()), Ok(Some(d.clone())));
        // 42 fell out: refused, though "x" was held at 17 and still waits.
        assert!(d.waiting_lot(42).is_err());
        assert!(
            d.waiting_lot(100)
                .unwrap()
                .paths
                .iter()
                .any(|p| p.path == "x")
        );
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

    #[test]
    fn approve_refuses_by_mode_only_what_the_id_showed() {
        let d = sample();
        // Lot 17 showed only "x" on Windows: push-only (writes Windows) may approve it.
        let at = d.waiting_lot(17).unwrap();
        assert_eq!(mode_refuses(&at, Direction::ToWindows), None);
        assert!(mode_refuses(&d.waiting_lot(30).unwrap(), Direction::ToWindows).is_some());
    }
}
