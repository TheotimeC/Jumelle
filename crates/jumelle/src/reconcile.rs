//! Decides a round from the agreed state and a scan of each side. Pure: no I/O, no time.
//!
//! The *agreed state* ([`Agreed`]) is, per path, the last version both sides were known
//! to hold (ADR 0011, SPEC §4.2). Each side is compared with **its** agreed entry, never
//! with the other side (the only cross-side comparison is content equality):
//!
//! | Windows            | WSL                | Decision                                      |
//! |--------------------|--------------------|-----------------------------------------------|
//! | unchanged          | unchanged          | nothing                                       |
//! | changed            | unchanged          | Windows' state goes to WSL                    |
//! | unchanged          | changed            | WSL's state goes to Windows                   |
//! | changed to X       | changed to X       | nothing to write; X becomes agreed            |
//! | deleted            | modified/created   | the modification wins (copied back)           |
//! | modified/created   | deleted            | the modification wins (copied back)           |
//! | file               | file, other content| conflict, decided by the [`Policy`] of its rule|
//! | file               | folder (or reverse)| the folder wins; the file is displaced        |
//!
//! "Changed" covers creation, modification, deletion and a type change, for files and
//! folders alike (empty folders are propagated too). A folder that one side deleted
//! while the other added or modified something inside is recreated: anything present
//! below a path forces that path to be a folder.
//!
//! Nothing is ever overwritten or unlinked: a file that must go is *displaced* (moved
//! into a store on its own side) first. A displaced version that is the agreed one goes
//! to [`Store::Trash`]; any other version (a conflict loser, a modified file that lost
//! against a folder) goes to [`Store::Conflicts`].
//!
//! On top of the decisions, the destination is checked as it will be *after* the round:
//!
//! * nothing is created on Windows at a [`Protection`] path, and a protected Windows
//!   file is never displaced because of WSL ([`SkipReason::Protected`]); when WSL edited
//!   or deleted a protected file that was agreed, the Windows state is restored in WSL
//!   (settings come from Windows), reported once with the same reason;
//! * a round that would displace more files on one side than the [`MassDelete`]
//!   threshold displaces none of them there (the *mass-change guard*, ADR 0021): on
//!   Windows it counts deletions and overwrites (a Windows file replaced by WSL's version
//!   or by a folder, a conflict WSL wins), reported as [`SkipReason::MassDeletion`] and
//!   [`SkipReason::MassOverwrite`]; in WSL, deletions only;
//! * a new path is refused below a file that stays ([`SkipReason::TypeConflict`]), and
//!   when it differs only by letter case from a path that stays or that is created in
//!   the same round ([`SkipReason::CaseCollision`]); a case-only rename converges because
//!   the old spelling is displaced first.
//!
//! [`Direction`] limits which side may be written: changes that would go the other way
//! stay queued (their agreed entries are kept). A targeted round ([`Scope`]) only decides
//! the paths its scope covers, and a resolve ([`Inputs::only`]) only its one path.
//!
//! # Conflict rules and decisions waiting for the user (ADR 0017)
//!
//! The policy of a file conflict comes from the first matching per-path rule, or the
//! session default ([`Rules`]). A frozen conflict is listed in [`Actions::frozen`] with
//! both versions, so that `jumelle resolve` can later check that nothing changed since.
//! Changes the mass-change guard holds back are listed in [`Actions::held`] with what
//! both sides held; approving them later ([`Inputs::approved`]) exempts exactly those
//! changes from the guard, and only where both sides still hold what was held (an
//! overwrite whose WSL version changed since is not approved). A held overwrite leaves
//! both sides as they are, so the agreed entry stays too. A file/folder replacement is
//! never half held: when one change at or below a path whose type the round changes on a
//! side is held, every change the guard counts there below it is held too.
//!
//! # Moves (ADR 0012)
//!
//! Once every target is known, a side that would *delete* an agreed file `A` (its version
//! `V` is the agreed one, so it would go to the trash) and *create* a file `B` with the
//! same version `V` renames `A` to `B` instead ([`Move`]): no data crosses the stream and
//! nothing goes to the trash, since `V` lives on at `B`. This is how a rename or a move on
//! one side, and therefore a folder move, reaches the other side. Pairs are made per
//! version in path order, one to one; leftovers stay deletions and copies. Empty files
//! are paired only when a single one is deleted and a single one created. Because pairing
//! works on the final targets, every check above (protection, case collisions, a file in
//! the way, direction, scope) has already applied: a move exists only if both halves were
//! accepted on their own. On Windows, a destination that reuses the spelling of another
//! entry present now (other than the source itself, for a case-only rename), or that
//! needs a folder whose spelling differs from an existing one, is not paired: the old
//! spelling must be displaced or removed first, which only the delete-and-copy path
//! orders correctly. Moves are not counted by the mass-change guard.
//!
//! Without an agreed state (first sync, reset or damaged state) the round behaves like
//! 0.2's planner: union of both trees, different contents are
//! conflicts left in place, a file against a folder is a type conflict, nothing is
//! deleted. Empty folders are created on the other side as well.
//!
//! # Executing a round
//!
//! [`Actions`] are applied in this order: displacements, moves (each creates the folders
//! above its destination), folder removals (deepest first, only if empty), folder
//! creations (shallowest first), then file copies. Moves come after displacements (a file
//! in the way of a destination folder is moved aside first) and before folder removals
//! (a folder whose files moved out can then be removed). Folder removals come before
//! creations and copies so that a folder can become a file and a folder can be renamed
//! by letter case only. Then [`next_agreed`] gives the state to save.

use crate::{
    Direction, Side, SkipReason, Skipped,
    conflict_rules::{Rule, Rules},
    decisions::{Approved, HeldKind, HeldPath},
    plan::{Protection, ancestors, fold, spread_folders},
    scan::Manifest,
    scope::Scope,
    tree::Version,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The last state both sides were known to hold.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Agreed {
    /// Every agreed file and its version.
    pub files: BTreeMap<String, Version>,
    /// Every agreed folder (not only empty ones). The root is not listed.
    pub dirs: BTreeSet<String>,
}

/// How a conflict (both sides changed a file differently) is decided.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Policy {
    /// Windows' version goes to WSL; WSL's version goes to the WSL conflicts store.
    #[default]
    AlphaWins,
    /// WSL's version goes to Windows; Windows' version goes to its conflicts store.
    BetaWins,
    /// Nothing is written; the path is reported until one side changes.
    Freeze,
}

impl Policy {
    /// The name used in `jumelle.toml`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::AlphaWins => "alpha-wins",
            Self::BetaWins => "beta-wins",
            Self::Freeze => "freeze",
        }
    }
}

/// Mass-change guard (I6, ADR 0021): most files a round may displace on one side
/// unapproved (Windows: deletions and overwrites; WSL: deletions).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct MassDelete {
    pub count: usize,
    pub fraction: f64,
}

impl Default for MassDelete {
    fn default() -> Self {
        Self {
            count: 1000,
            fraction: 0.2,
        }
    }
}

impl MassDelete {
    /// `max(count, ceil(fraction * agreed_files))`.
    pub(crate) fn threshold(&self, agreed_files: usize) -> usize {
        // `as` saturates: a NaN or negative fraction gives 0, so `count` applies.
        let share = (self.fraction * agreed_files as f64).ceil() as usize;
        self.count.max(share)
    }
}

/// Where a displaced file goes, on its own side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) enum Store {
    /// The agreed version, deleted or replaced by the other side's change.
    Trash,
    /// A version that lost a conflict (or that nobody else had).
    Conflicts,
}

/// Move the file at `path` into `store`, only if it is still `expected`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Displace {
    pub path: String,
    pub expected: Version,
    pub store: Store,
}

/// Rename the file at `from` to `to` on one side, only if `from` is still `expected` and
/// nothing is at `to` (never replacing). The folders above `to` are created as needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Move {
    pub from: String,
    pub to: String,
    pub expected: Version,
}

/// What a scan found on one side.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SideView<'a> {
    pub files: &'a Manifest,
    /// Every folder the scan saw (not only empty ones). In a targeted round, this
    /// includes the folders the scan started from and every folder above a listed
    /// entry. The root `""` is not listed.
    pub dirs: &'a BTreeSet<String>,
}

pub(crate) struct Inputs<'a> {
    /// `None`: no agreed state, behave like 0.2.
    pub agreed: Option<&'a Agreed>,
    pub windows: SideView<'a>,
    pub wsl: SideView<'a>,
    pub direction: Direction,
    /// The policy of each conflict.
    pub rules: &'a Rules,
    pub protection: &'a Protection,
    /// `Some` for a targeted round: only the paths it covers are decided.
    pub scope: Option<&'a Scope>,
    /// `Some` for a resolve: only this path (inside the scope) is decided.
    pub only: Option<&'a str>,
    pub mass: MassDelete,
    pub allow_mass_delete: bool,
    /// Changes approved by the user: each one is exempt from the mass-change guard if
    /// both sides still hold exactly what they held when it was held back.
    pub approved: Option<&'a Approved>,
    /// The changes of the lot waiting for approval (ADR 0021): each one the guard would
    /// count is held again whatever the threshold and whatever both sides hold now, unless
    /// it is approved (and still as approved), the round has `allow_mass_delete`, or it is
    /// the path of a resolve (`only`). Only the keys matter.
    pub waiting: Option<&'a Approved>,
}

/// A conflict left in place by a `freeze` policy.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Frozen {
    pub path: String,
    /// `[Windows, WSL]`.
    pub versions: [Version; 2],
    pub agreed: Option<Entry>,
    pub rule: Rule,
}

/// What lives at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    File(Version),
    Dir,
}

/// What a round does. Apply in this order: displacements, moves, folder removals, folder
/// creations, copies (see the module documentation).
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct Actions {
    pub displace_windows: Vec<Displace>,
    pub displace_wsl: Vec<Displace>,
    /// Renames on one side, in path order of their source. Neither half is listed
    /// elsewhere (no displacement of `from`, no copy of `to`).
    pub move_windows: Vec<Move>,
    pub move_wsl: Vec<Move>,
    /// Deepest first. Remove only if empty; a folder that is not empty is a failure.
    pub rmdir_windows: Vec<String>,
    pub rmdir_wsl: Vec<String>,
    /// Shallowest first. A folder that already exists (same spelling) is a success.
    pub mkdir_windows: Vec<String>,
    pub mkdir_wsl: Vec<String>,
    /// WSL -> Windows, create-if-absent (a replaced file is in `displace_windows`).
    pub pull: Vec<(String, Version)>,
    /// Windows -> WSL, create-if-absent (a replaced file is in `displace_wsl`).
    pub push: Vec<(String, Version)>,
    /// Every path that was a conflict, decided or frozen. Sorted.
    pub conflicts: Vec<String>,
    pub skipped: Vec<Skipped>,
    /// Files deleted by deletion propagation (not replacements), per side.
    pub deleted_windows: usize,
    pub deleted_wsl: usize,
    /// File conflicts decided by a policy (not on a first sync), with the rule that chose
    /// it, in path order. A decision may still be refused later (protection, direction).
    pub decided: Vec<(String, Policy, Rule)>,
    /// Conflicts frozen by their policy, in path order.
    pub frozen: Vec<Frozen>,
    /// Changes held back by the mass-change guard, sorted by side then path (their
    /// `since` is 0: the decisions number them).
    pub held: Vec<HeldPath>,
    /// Changes of the waiting lot ([`Inputs::waiting`]) the round looked at and whose
    /// change its policy still wants, but that another check refused (a mode that does
    /// not write that side, a protection, a destination check, a folder whose content the
    /// round did not scan): the lot keeps them as recorded. Sorted by side then path.
    pub still_waiting: Vec<(Side, String)>,
    /// Changes exempt from the guard because they were approved, and applied.
    pub approved: usize,
    /// Decided changes the [`Direction`] kept back: the side that would be written and
    /// the path, sorted by side then path. They stay queued (their agreed entries are
    /// kept), so a later round whose direction allows them applies them.
    pub queued: Vec<(Side, String)>,
    /// The round displaces more files on one side than the mass-change threshold (as the
    /// guard counts them), or a change of the waiting lot, and does so because of an
    /// approval (`allow_mass_delete`, or approved changes).
    pub mass_approved: bool,
    /// Decided paths that both sides hold in the same state once every action succeeds,
    /// and that state (`None`: absent). Used by [`next_agreed`].
    settled: Vec<(String, Option<Entry>)>,
}

impl Actions {
    /// Decided paths that both sides hold in the same state once every action succeeds,
    /// with that state (`None`: absent), in path order.
    pub(crate) fn settled(&self) -> &[(String, Option<Entry>)] {
        &self.settled
    }

    /// True if the round writes nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.displace_windows.is_empty()
            && self.displace_wsl.is_empty()
            && self.move_windows.is_empty()
            && self.move_wsl.is_empty()
            && self.rmdir_windows.is_empty()
            && self.rmdir_wsl.is_empty()
            && self.mkdir_windows.is_empty()
            && self.mkdir_wsl.is_empty()
            && self.pull.is_empty()
            && self.push.is_empty()
    }
}

type State = Option<Entry>;

const SIDES: [Side; 2] = [Side::Windows, Side::Wsl];

fn ix(side: Side) -> usize {
    match side {
        Side::Windows => 0,
        Side::Wsl => 1,
    }
}

/// One path of the union of the agreed state and both scans.
struct Row<'a> {
    path: &'a str,
    parent: Option<usize>,
    /// Decided in this round (inside the scope).
    scoped: bool,
    /// What is inside this path (if it is a folder) was scanned too.
    content_scanned: bool,
    agreed: State,
    /// Current state, indexed by [`ix`].
    current: [State; 2],
    /// What both sides should hold; `None` leaves both as they are.
    decision: Option<State>,
    /// What each side will hold after the round.
    target: [State; 2],
}

/// What a refused creation is reported as.
struct Refusal {
    /// `None`: deferred to a later round without a report.
    reason: Option<SkipReason>,
    detail: String,
}

fn state(files: &Manifest, dirs: &BTreeSet<String>, path: &str) -> State {
    match files.get(path) {
        Some(v) => Some(Entry::File(*v)),
        None if dirs.contains(path) => Some(Entry::Dir),
        None => None,
    }
}

fn is_file(s: State) -> bool {
    matches!(s, Some(Entry::File(_)))
}

/// True if `target` puts something at a path that `current` does not already hold
/// (a creation or a type change).
fn creates(target: State, current: State) -> bool {
    match (target, current) {
        (Some(Entry::Dir), Some(Entry::Dir)) | (Some(Entry::File(_)), Some(Entry::File(_))) => {
            false
        }
        (Some(_), _) => true,
        (None, _) => false,
    }
}

/// Decides one round.
pub(crate) fn reconcile(inputs: &Inputs) -> Actions {
    let empty = Agreed::default();
    let agreed = inputs.agreed.unwrap_or(&empty);
    let mut known: BTreeSet<&str> = BTreeSet::new();
    match inputs.scope {
        // What a targeted round did not look at changes nothing it decides: with 40 000
        // files, going over all of them took longer than the rest of the round.
        Some(scope) => {
            scope.covered(
                |s| agreed.files.range::<str, _>(s).map(|(k, _)| k),
                |k| _ = known.insert(k),
            );
            scope.covered(|s| agreed.dirs.range::<str, _>(s), |k| _ = known.insert(k));
        }
        None => known.extend(agreed.files.keys().chain(&agreed.dirs).map(String::as_str)),
    }
    reconcile_known(inputs, agreed, known)
}

/// [`reconcile`] going over every agreed path, whatever the scope: the same result, which
/// the simulation checks.
#[cfg(test)]
pub(crate) fn reconcile_whole(inputs: &Inputs) -> Actions {
    let empty = Agreed::default();
    let agreed = inputs.agreed.unwrap_or(&empty);
    let known = agreed.files.keys().chain(&agreed.dirs);
    reconcile_known(inputs, agreed, known.map(String::as_str).collect())
}

fn reconcile_known<'a>(
    inputs: &Inputs<'a>,
    agreed: &'a Agreed,
    known: BTreeSet<&'a str>,
) -> Actions {
    let first = inputs.agreed.is_none();
    let mut rows = rows(inputs, agreed, known);
    let mut out = Actions::default();
    // Refused folder creations are reported only if nothing below them is: one line
    // per refused file, like 0.2, and one line for an empty folder.
    let mut dir_skips: Vec<Skipped> = Vec::new();
    let mut conflicts: BTreeSet<&str> = BTreeSet::new();

    decide(inputs, first, &mut rows, &mut out, &mut conflicts);
    folders_win(&mut rows);
    // Which files the round would displace in two-way mode, before any check refuses it:
    // a change of the waiting lot that is still wanted stays in the lot when it is refused.
    let wants: Vec<[bool; 2]> = (rows.iter())
        .map(|r| {
            [
                wants_displacement(r, Side::Windows),
                wants_displacement(r, Side::Wsl) || restores_absence(inputs, first, r),
            ]
        })
        .collect();
    // A targeted round that saw a folder but not its content cannot remove it or turn it
    // into a file: leave that to a round that scans it.
    for row in rows.iter_mut().filter(|r| !r.content_scanned) {
        if row.current.contains(&Some(Entry::Dir)) && row.decision != Some(Some(Entry::Dir)) {
            row.decision = None;
        }
    }
    for row in &mut rows {
        for side in SIDES {
            let s = ix(side);
            row.target[s] = match row.decision {
                Some(d) if row.scoped && inputs.direction.allows(side) => d,
                Some(d) if row.scoped && d != row.current[s] => {
                    out.queued.push((side, row.path.to_owned()));
                    row.current[s]
                }
                _ => row.current[s],
            };
        }
    }
    out.queued.sort();
    protect(inputs, first, &mut rows, &mut out.skipped, &mut dir_skips);
    for side in SIDES {
        check_destination(side, &mut rows, &mut out.skipped, &mut dir_skips);
    }
    // After the destination checks, so that a deletion paired with an accepted creation
    // (a move) is known not to be a deletion.
    if !first && inputs.allow_mass_delete {
        let threshold = inputs.mass.threshold(agreed.files.len());
        // Approved by the option: past the threshold, or a change of the waiting lot,
        // which only an approval applies.
        let waiting = |side: Side, row: &Row| {
            (inputs.waiting).is_some_and(|w| w.contains_key(&key(side, row)))
        };
        out.mass_approved = SIDES.into_iter().any(|side| {
            let counted = guarded(&rows, side);
            counted.len() > threshold || counted.iter().any(|&i| waiting(side, &rows[i]))
        });
    } else if !first {
        let threshold = inputs.mass.threshold(agreed.files.len());
        for side in SIDES {
            hold_mass_changes(
                side,
                threshold,
                [inputs.approved, inputs.waiting],
                inputs.only,
                &mut rows,
                &mut out,
                &mut dir_skips,
            );
        }
        out.held.sort_by(|a, b| a.key().cmp(&b.key()));
    }
    if let Some(waiting) = inputs.waiting.filter(|w| !w.is_empty()) {
        let at: HashMap<&str, usize> = (rows.iter().enumerate())
            .map(|(i, r)| (r.path, i))
            .collect();
        for (side, path) in waiting.keys() {
            let held = (out.held)
                .binary_search_by(|h| h.key().cmp(&(*side, path.as_str())))
                .is_ok();
            if let Some(&i) = at.get(path.as_str())
                && !held
                && rows[i].scoped
                && wants[i][ix(*side)]
                && rows[i].target[ix(*side)] == rows[i].current[ix(*side)]
            {
                out.still_waiting.push((*side, path.clone()));
            }
        }
        out.still_waiting.sort();
    }
    emit(&rows, &mut out, &mut conflicts);

    let mut reported: [Vec<String>; 2] = [Vec::new(), Vec::new()];
    for s in &out.skipped {
        reported[ix(s.side)].push(s.path.clone());
    }
    for list in &mut reported {
        list.sort();
    }
    for skip in dir_skips {
        let below = format!("{}/", skip.path);
        let list = &reported[ix(skip.side)];
        let first = list.partition_point(|p| p.as_str() < below.as_str());
        if !list.get(first).is_some_and(|p| p.starts_with(&below)) {
            out.skipped.push(skip);
        }
    }
    out.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    out.conflicts = conflicts.into_iter().map(str::to_owned).collect();
    out
}

/// The union of the agreed paths to go over (`known`) and of every path of either scan,
/// with all their ancestors, in path order (a folder comes before what is inside it).
fn rows<'a>(inputs: &Inputs<'a>, agreed: &'a Agreed, known: BTreeSet<&'a str>) -> Vec<Row<'a>> {
    let mut paths: BTreeSet<&'a str> = BTreeSet::new();
    let scanned = (inputs.windows.files.keys())
        .chain(inputs.windows.dirs)
        .chain(inputs.wsl.files.keys())
        .chain(inputs.wsl.dirs);
    let keys = known.into_iter().chain(scanned.map(String::as_str));
    for path in keys {
        if path.is_empty() {
            continue;
        }
        paths.insert(path);
        paths.extend(ancestors(path));
    }
    let index: HashMap<&str, usize> = paths.iter().enumerate().map(|(i, p)| (*p, i)).collect();
    paths
        .into_iter()
        .map(|path| {
            let current = [
                state(inputs.windows.files, inputs.windows.dirs, path),
                state(inputs.wsl.files, inputs.wsl.dirs, path),
            ];
            Row {
                path,
                parent: path
                    .rsplit_once('/')
                    .and_then(|(parent, _)| index.get(parent).copied()),
                scoped: inputs.scope.is_none_or(|scope| scope.covers(path))
                    && inputs.only.is_none_or(|only| only == path),
                // A child of `path` is covered exactly when `path`'s listing was scanned.
                content_scanned: inputs
                    .scope
                    .is_none_or(|scope| scope.covers(&format!("{path}/-"))),
                agreed: state(&agreed.files, &agreed.dirs, path),
                current,
                decision: None,
                target: current,
            }
        })
        .collect()
}

/// The three-way rules, path by path.
fn decide<'a>(
    inputs: &Inputs,
    first: bool,
    rows: &mut [Row<'a>],
    out: &mut Actions,
    conflicts: &mut BTreeSet<&'a str>,
) {
    let skipped = &mut out.skipped;
    for row in rows.iter_mut().filter(|r| r.scoped) {
        let [w, l] = row.current;
        let a = row.agreed;
        if w == l {
            row.decision = Some(w);
            continue;
        }
        let both_changed = w != a && l != a;
        row.decision = match (w, l) {
            _ if !both_changed => Some(if w == a { l } else { w }),
            // Deleted against modified or created: the modification wins.
            (None, x) | (x, None) => Some(x),
            (Some(Entry::File(wv)), Some(Entry::File(lv))) => {
                conflicts.insert(row.path);
                if first {
                    None
                } else {
                    let (policy, rule) = inputs.rules.decide(row.path);
                    out.decided.push((row.path.to_owned(), policy, rule));
                    match policy {
                        Policy::AlphaWins => Some(w),
                        Policy::BetaWins => Some(l),
                        Policy::Freeze => {
                            out.frozen.push(Frozen {
                                path: row.path.to_owned(),
                                versions: [wv, lv],
                                agreed: a,
                                rule,
                            });
                            None
                        }
                    }
                }
            }
            // A file against a folder.
            _ if first => {
                let folder_side = if l == Some(Entry::Dir) {
                    Side::Wsl
                } else {
                    Side::Windows
                };
                if inputs.direction.allows(folder_side) {
                    // Same precedence as 0.2: protection first.
                    let (reason, detail) =
                        if folder_side == Side::Windows && inputs.protection.covers(row.path) {
                            (
                                SkipReason::Protected,
                                "create or edit it on the Windows side".to_owned(),
                            )
                        } else {
                            (
                                SkipReason::TypeConflict,
                                format!("{} is a folder there", row.path),
                            )
                        };
                    skipped.push(Skipped::new(row.path, folder_side, reason, detail));
                }
                None
            }
            _ => {
                conflicts.insert(row.path);
                Some(Some(Entry::Dir))
            }
        };
    }
}

/// Anything decided below a path makes that path a folder: a folder wins against a
/// file, and against its own deletion when something inside was added or modified.
fn folders_win(rows: &mut [Row]) {
    let mut below = vec![false; rows.len()];
    for i in (0..rows.len()).rev() {
        if below[i]
            && let Some(d) = &mut rows[i].decision
        {
            *d = Some(Entry::Dir);
        }
        let present = below[i] || matches!(rows[i].decision, Some(Some(_)));
        if let (true, Some(parent)) = (present, rows[i].parent) {
            below[parent] = true;
        }
    }
}

/// The WSL side never creates, replaces or deletes anything at a protected Windows path.
///
/// Settings come from Windows (ADR 0011, as built): when a protected file that Windows
/// holds (or deleted after it was agreed) was edited, deleted or replaced on WSL, the
/// Windows state is restored on WSL instead of being reported every round: a WSL version
/// that is not the agreed one goes to the WSL conflicts store, and the Windows file is
/// copied back. This needs an agreed state, a decided path, a direction that writes WSL,
/// and no folder at that path in WSL; otherwise the change is only refused and reported.
fn protect(
    inputs: &Inputs,
    first: bool,
    rows: &mut [Row],
    skipped: &mut Vec<Skipped>,
    dir_skips: &mut Vec<Skipped>,
) {
    let (w, l) = (ix(Side::Windows), ix(Side::Wsl));
    for row in rows.iter_mut() {
        if row.target[w] == row.current[w] || !inputs.protection.covers(row.path) {
            continue;
        }
        let restore = !first
            && row.scoped
            && inputs.direction.allows(Side::Wsl)
            && (is_file(row.current[w]) || (row.current[w].is_none() && is_file(row.agreed)))
            && row.current[l] != Some(Entry::Dir);
        if restore {
            let detail = match (row.current[w], row.current[l]) {
                (Some(_), None) => {
                    "deleted in WSL; settings files come from Windows, so it is restored in WSL"
                }
                (Some(_), Some(_)) => {
                    "changed in WSL; settings files come from Windows, so the Windows version \
                     is restored in WSL (the WSL version is kept in .jumelle/conflicts)"
                }
                _ => {
                    "deleted on Windows and changed in WSL; settings files come from Windows, \
                     so it is removed in WSL (kept in .jumelle/conflicts)"
                }
            };
            skipped.push(Skipped::new(
                row.path,
                Side::Wsl,
                SkipReason::Protected,
                detail,
            ));
            row.target[w] = row.current[w];
            row.target[l] = row.current[w];
            continue;
        }
        let skip = Skipped::new(
            row.path,
            Side::Windows,
            SkipReason::Protected,
            "create or edit it on the Windows side",
        );
        if row.target[w] == Some(Entry::Dir) {
            dir_skips.push(skip);
        } else {
            skipped.push(skip);
        }
        row.target[w] = row.current[w];
    }
}

/// Checks what `side` can hold after the round: first for what stays (so that creations
/// are checked against the folders that remain), then for the creations that were
/// accepted. Running it again after more entries were kept is safe: it only refuses more.
fn check_destination(
    side: Side,
    rows: &mut [Row],
    skipped: &mut Vec<Skipped>,
    dir_skips: &mut Vec<Skipped>,
) {
    keep_parents(side, true, rows, skipped);
    refuse_creations(side, rows, skipped, dir_skips);
    keep_parents(side, false, rows, skipped);
}

/// The key of a row's change on `side`, as held lots name it.
fn key(side: Side, row: &Row) -> (Side, String) {
    (side, row.path.to_owned())
}

/// True if the policy's decision for `row` displaces the file `side` holds there, as the
/// guard would count it: on Windows any other state, in WSL nothing.
fn wants_displacement(row: &Row, side: Side) -> bool {
    let s = ix(side);
    let Some(decision) = row
        .decision
        .filter(|_| row.scoped && is_file(row.current[s]))
    else {
        return false;
    };
    match side {
        Side::Windows => decision != row.current[s],
        Side::Wsl => decision.is_none(),
    }
}

/// True if [`protect`] would remove the WSL file at `row` in two-way mode: a settings file
/// Windows deleted after it was agreed, which WSL changed, is removed in WSL (kept in its
/// conflicts store) rather than copied to Windows.
fn restores_absence(inputs: &Inputs, first: bool, row: &Row) -> bool {
    let (w, l) = (ix(Side::Windows), ix(Side::Wsl));
    !first
        && row.scoped
        && inputs.protection.covers(row.path)
        && row.current[w].is_none()
        && is_file(row.agreed)
        && is_file(row.current[l])
        && row.decision.is_some_and(|d| d != row.current[w])
}

/// Keeps every change the guard counts on `side` ([`guarded`]) if there are more than
/// `threshold`, and every change of the waiting lot (`waiting`) whatever the threshold
/// (ADR 0021: held is sticky by path). A file that is moved (see [`pair_moves`]) is not
/// counted; a mass rename is therefore never held. Keeping files can refuse creations (a
/// kept file is in the way) and so break a move, whose source is then a deletion too: it
/// is kept as well.
///
/// An approved change (`approved`, from a held lot) is neither counted nor kept when both
/// sides hold exactly what they held when it was held back, nor is the path of a resolve
/// (`only`): the user decided it. A change of the waiting lot that is not exempt is kept,
/// whatever both sides hold now, and is not counted against the threshold: a lot that
/// waits does not hold back small unrelated changes, and a round never applies more than
/// the threshold of changes nobody approved. A kept overwrite keeps both sides as they
/// are. When a kept change lies at or below a path whose type the round changes on `side`
/// (a folder becoming a file, or the reverse), every counted change below that path is
/// kept with it, approved or not: a replacement is never half applied. Every kept change
/// is listed in [`Actions::held`].
fn hold_mass_changes(
    side: Side,
    threshold: usize,
    [approved, waiting]: [Option<&Approved>; 2],
    only: Option<&str>,
    rows: &mut [Row],
    out: &mut Actions,
    dir_skips: &mut Vec<Skipped>,
) {
    let s = ix(side);
    let other = match side {
        Side::Windows => Side::Wsl,
        Side::Wsl => Side::Windows,
    };
    let mut detail: Option<String> = None;
    let is_approved =
        |row: &Row| approved.is_some_and(|a| a.get(&key(side, row)) == Some(&row.current));
    let exempt = |row: &Row| is_approved(row) || only == Some(row.path);
    let sticky = |row: &Row| waiting.is_some_and(|w| w.contains_key(&key(side, row)));
    // The paths whose type the round changes on this side, as decided before anything is
    // kept: what is below one of them is applied or kept together.
    let changes_type: Vec<bool> = (rows.iter())
        .map(|r| {
            matches!(
                (r.current[s], r.target[s]),
                (Some(Entry::Dir), Some(Entry::File(_))) | (Some(Entry::File(_)), Some(Entry::Dir))
            )
        })
        .collect();
    let replaced_above = |rows: &[Row], i: usize| -> Vec<usize> {
        let mut out = Vec::new();
        let mut at = Some(i);
        while let Some(j) = at {
            if changes_type[j] {
                out.push(j);
            }
            at = rows[j].parent;
        }
        out
    };
    // Under the threshold, only the changes of the waiting lot are kept, and the
    // deletions keeping them turns into (a move broken by a kept file): `spared` are the
    // others.
    let mut spared: Option<HashSet<usize>> = None;
    let first = guarded(rows, side);
    loop {
        let counting = guarded(rows, side);
        let mut doomed: Vec<usize> = (counting.iter().copied())
            .filter(|&i| !exempt(&rows[i]))
            .collect();
        let text = match &detail {
            Some(text) => text.clone(),
            None if doomed.iter().filter(|&&i| !sticky(&rows[i])).count() <= threshold => {
                let (kept, others): (Vec<usize>, Vec<usize>) =
                    doomed.iter().partition(|&&i| sticky(&rows[i]));
                if kept.is_empty() {
                    break;
                }
                spared = Some(others.into_iter().collect());
                doomed = kept;
                detail
                    .insert(
                        "held until approved, whatever the limit: it waits in the held lot"
                            .to_owned(),
                    )
                    .clone()
            }
            None => {
                let overwrites = (doomed.iter())
                    .filter(|&&i| rows[i].target[s].is_some())
                    .count();
                let what = crate::decisions::describe(doomed.len() - overwrites, overwrites);
                detail
                    .insert(match side {
                        Side::Windows => format!(
                            "{what} of Windows files in one sync, more than the limit of \
                             {threshold}"
                        ),
                        Side::Wsl => {
                            format!("{what} in one sync, more than the limit of {threshold}")
                        }
                    })
                    .clone()
            }
        };
        if let Some(spared) = &spared {
            doomed.retain(|i| !spared.contains(i));
        }
        // Never half a replacement: what the guard counts below a replaced path that holds
        // a kept change is kept too.
        let roots: HashSet<usize> = (doomed.iter())
            .flat_map(|&i| replaced_above(rows, i))
            .collect();
        if !roots.is_empty() {
            let kept: HashSet<usize> = doomed.iter().copied().collect();
            for &i in &counting {
                if !kept.contains(&i) && replaced_above(rows, i).iter().any(|r| roots.contains(r)) {
                    doomed.push(i);
                }
            }
        }
        if doomed.is_empty() {
            break;
        }
        let mut other_changed = false;
        for i in doomed {
            let row = &mut rows[i];
            let (kind, reason) = if row.target[s].is_none() {
                (HeldKind::Deletion, SkipReason::MassDeletion)
            } else {
                (HeldKind::Overwrite, SkipReason::MassOverwrite)
            };
            out.held.push(HeldPath {
                side,
                path: row.path.to_owned(),
                kind,
                states: row.current,
                since: 0,
            });
            row.target[s] = row.current[s];
            if kind == HeldKind::Overwrite && row.target[ix(other)] != row.current[ix(other)] {
                // Both sides stay as they are (the other one normally already does).
                row.target[ix(other)] = row.current[ix(other)];
                other_changed = true;
            }
            out.skipped
                .push(Skipped::new(row.path, side, reason, text.clone()));
        }
        check_destination(side, rows, &mut out.skipped, dir_skips);
        if other_changed {
            check_destination(other, rows, &mut out.skipped, dir_skips);
        }
    }
    // Approved changes the round applies: all of them are changes of the waiting lot,
    // which the round would have held without the approval.
    let applied = (first.iter())
        .filter(|&&i| is_approved(&rows[i]) && rows[i].target[s] != rows[i].current[s])
        .count();
    out.approved += applied;
    out.mass_approved |= applied > 0;
}

/// The rows whose file the guard counts on `side` (a move never counts, ADR 0021): on
/// Windows every file the round displaces (deleted, replaced by WSL's version or by a
/// folder, a conflict WSL wins), in WSL its deletions only.
fn guarded(rows: &[Row], side: Side) -> Vec<usize> {
    let s = ix(side);
    let moved: HashSet<usize> = pair_moves(rows, side).into_iter().map(|m| m.0).collect();
    (0..rows.len())
        .filter(|&i| {
            let row = &rows[i];
            let counted = match side {
                Side::Windows => row.target[s] != row.current[s],
                Side::Wsl => row.target[s].is_none(),
            };
            counted && is_file(row.current[s]) && !moved.contains(&i)
        })
        .collect()
}

/// The renames `side` can do instead of deleting and copying: `(source row, destination
/// row)`, sorted. A source is an agreed file that would be deleted (it would go to the
/// trash); a destination is a file that would be created where nothing is now, with the
/// same version. Per version, sources and destinations are paired in path order, one to
/// one. Empty files are all alike: they are paired only if there is one of each.
fn pair_moves(rows: &[Row], side: Side) -> Vec<(usize, usize)> {
    let s = ix(side);
    let mut gone: HashMap<Version, Vec<usize>> = HashMap::new();
    let mut new: HashMap<Version, Vec<usize>> = HashMap::new();
    for (i, row) in rows.iter().enumerate() {
        match (row.current[s], row.target[s]) {
            (Some(Entry::File(v)), None) if row.agreed == row.current[s] => {
                gone.entry(v).or_default().push(i);
            }
            (None, Some(Entry::File(v))) => new.entry(v).or_default().push(i),
            _ => {}
        }
    }
    // Windows: folded spelling of every entry present now.
    let mut folded: HashMap<String, Vec<usize>> = HashMap::new();
    if side == Side::Windows && !gone.is_empty() {
        for (i, row) in rows.iter().enumerate() {
            if row.current[s].is_some() {
                folded.entry(fold(row.path)).or_default().push(i);
            }
        }
    }
    let mut pairs = Vec::new();
    for (v, from) in &gone {
        let Some(to) = new.get(v) else { continue };
        if v.len == 0 && (from.len() != 1 || to.len() != 1) {
            continue;
        }
        for (&a, &b) in from.iter().zip(to) {
            if side == Side::Windows && reuses_spelling(rows, &folded, a, b) {
                continue;
            }
            pairs.push((a, b));
        }
    }
    pairs.sort_unstable();
    pairs
}

/// On a case-insensitive side: true if the destination row `b`, or a folder above it
/// that does not exist with that exact spelling, folds to the same name as another entry
/// present now (other than the source row `a` itself for the destination: a case-only
/// rename).
fn reuses_spelling(rows: &[Row], folded: &HashMap<String, Vec<usize>>, a: usize, b: usize) -> bool {
    let s = ix(Side::Windows);
    let mut at = Some(b);
    while let Some(i) = at {
        let row = &rows[i];
        if i != b && row.current[s] == Some(Entry::Dir) {
            // This folder and everything above it exist with this spelling.
            return false;
        }
        let clash = folded
            .get(&fold(row.path))
            .is_some_and(|same| same.iter().any(|&j| j != i && !(i == b && j == a)));
        if clash {
            return true;
        }
        at = row.parent;
    }
    false
}

/// A folder that keeps something inside stays a folder on that side. With `kept_only`,
/// only entries that exist now and stay count; creations are not checked yet.
fn keep_parents(side: Side, kept_only: bool, rows: &mut [Row], skipped: &mut Vec<Skipped>) {
    let s = ix(side);
    let mut below = vec![false; rows.len()];
    for i in (0..rows.len()).rev() {
        let row = &mut rows[i];
        if below[i] && row.scoped && row.target[s] != Some(Entry::Dir) {
            if is_file(row.target[s]) && row.target[s] != row.current[s] {
                skipped.push(Skipped::new(
                    row.path,
                    side,
                    SkipReason::TypeConflict,
                    format!("{} is a folder that keeps content there", row.path),
                ));
            }
            row.target[s] = Some(Entry::Dir);
        }
        let stays = row.target[s].is_some() && (!kept_only || row.current[s].is_some());
        if let (true, Some(parent)) = (below[i] || stays, row.parent) {
            below[parent] = true;
        }
    }
}

/// Refuses creations the destination cannot hold: below a file that stays, or differing
/// only by letter case from a path that stays or is created first.
fn refuse_creations(
    side: Side,
    rows: &mut [Row],
    skipped: &mut Vec<Skipped>,
    dir_skips: &mut Vec<Skipped>,
) {
    let s = ix(side);
    // Folded path to (spelling, created in this round).
    let mut folded: HashMap<String, (&str, bool)> = HashMap::new();
    for row in rows.iter() {
        if row.target[s].is_some() && row.current[s].is_some() {
            folded.entry(fold(row.path)).or_insert((row.path, false));
        }
    }
    let mut refused: Vec<Option<Refusal>> = (0..rows.len()).map(|_| None).collect();
    for i in 0..rows.len() {
        let (path, target, current) = (rows[i].path, rows[i].target[s], rows[i].current[s]);
        if !creates(target, current) {
            continue;
        }
        let mut why = None;
        let mut up = rows[i].parent;
        while let Some(j) = up {
            if let Some(r) = &refused[j] {
                why = Some(Refusal {
                    reason: r.reason,
                    detail: r.detail.clone(),
                });
                break;
            }
            if is_file(rows[j].target[s]) {
                why = Some(Refusal {
                    reason: Some(SkipReason::TypeConflict),
                    detail: format!("{} is a file there", rows[j].path),
                });
                break;
            }
            if !rows[j].scoped && rows[j].target[s].is_none() {
                // A targeted round that did not list this folder's parent: creating it
                // implicitly would skip its own checks. A full round decides.
                why = Some(Refusal {
                    reason: None,
                    detail: String::new(),
                });
                break;
            }
            up = rows[j].parent;
        }
        if why.is_none() {
            why = ancestors(path)
                .chain(std::iter::once(path))
                .find_map(|prefix| match folded.get(&fold(prefix)) {
                    Some((other, new)) if *other != prefix => Some(Refusal {
                        reason: Some(SkipReason::CaseCollision),
                        detail: if *new {
                            format!("{other} is copied in the same sync")
                        } else {
                            format!("{other} already exists there")
                        },
                    }),
                    _ => None,
                });
        }
        match why {
            Some(refusal) => {
                if let Some(reason) = refusal.reason {
                    let skip = Skipped::new(path, side, reason, refusal.detail.clone());
                    if target == Some(Entry::Dir) {
                        dir_skips.push(skip);
                    } else {
                        skipped.push(skip);
                    }
                }
                rows[i].target[s] = current;
                refused[i] = Some(refusal);
            }
            None => {
                folded.entry(fold(path)).or_insert((path, true));
            }
        }
    }
}

/// Turns targets into actions.
fn emit<'a>(rows: &[Row<'a>], out: &mut Actions, conflicts: &mut BTreeSet<&'a str>) {
    let mut pull = Vec::new();
    // Per side: source row to destination row, and the destination rows.
    let mut moving: [HashMap<usize, usize>; 2] = [HashMap::new(), HashMap::new()];
    let mut arriving: [HashSet<usize>; 2] = [HashSet::new(), HashSet::new()];
    for side in SIDES {
        for (a, b) in pair_moves(rows, side) {
            moving[ix(side)].insert(a, b);
            arriving[ix(side)].insert(b);
        }
    }
    for (i, row) in rows.iter().enumerate() {
        for side in SIDES {
            let s = ix(side);
            let (target, current) = (row.target[s], row.current[s]);
            if target == current || arriving[s].contains(&i) {
                continue;
            }
            let windows = side == Side::Windows;
            if let (Some(&b), Some(Entry::File(expected))) = (moving[s].get(&i), current) {
                let m = Move {
                    from: row.path.to_owned(),
                    to: rows[b].path.to_owned(),
                    expected,
                };
                if windows {
                    out.move_windows.push(m);
                } else {
                    out.move_wsl.push(m);
                }
                continue;
            }
            if let Some(Entry::File(expected)) = current {
                let store = if row.agreed == current {
                    Store::Trash
                } else {
                    conflicts.insert(row.path);
                    Store::Conflicts
                };
                let displace = Displace {
                    path: row.path.to_owned(),
                    expected,
                    store,
                };
                match (windows, target.is_none()) {
                    (true, deleted) => {
                        out.displace_windows.push(displace);
                        out.deleted_windows += usize::from(deleted);
                    }
                    (false, deleted) => {
                        out.displace_wsl.push(displace);
                        out.deleted_wsl += usize::from(deleted);
                    }
                }
            }
            if current == Some(Entry::Dir) {
                let list = if windows {
                    &mut out.rmdir_windows
                } else {
                    &mut out.rmdir_wsl
                };
                list.push(row.path.to_owned());
            }
            match target {
                Some(Entry::Dir) if windows => out.mkdir_windows.push(row.path.to_owned()),
                Some(Entry::Dir) => out.mkdir_wsl.push(row.path.to_owned()),
                Some(Entry::File(v)) if windows => pull.push((row.path.to_owned(), v)),
                Some(Entry::File(v)) => out.push.push((row.path.to_owned(), v)),
                None => {}
            }
        }
        if row.scoped && row.target[0] == row.target[1] {
            out.settled.push((row.path.to_owned(), row.target[0]));
        }
    }
    // Rows are in path order, where a folder precedes its content.
    out.rmdir_windows.reverse();
    out.rmdir_wsl.reverse();
    out.pull = spread_folders(pull);
}

/// The folders of one side's removal list (`rmdir`, deepest first) to *release*: the
/// removal failed only because the folder is not empty (`not_empty(i)`), the folder itself
/// has no other failed action, and no action at a path below it failed in this round
/// (`failed`, the action failures of the round, not the scan skips). Since every synced
/// entry below such a folder was dealt with, what is left inside is content no scan syncs
/// (excluded or unsyncable entries).
///
/// A released folder stays on that side and is not marked failed, so [`next_agreed`]
/// drops it from the agreed folders: it is no longer "to delete", and the next round
/// sees it as a folder created on that side (copied, empty, to the other side) instead of
/// failing to remove it every round (ADR 0011, as built).
pub(crate) fn released_folders(
    rmdir: &[String],
    not_empty: impl Fn(usize) -> bool,
    failed: &HashSet<String>,
) -> Vec<usize> {
    let sorted: BTreeSet<&str> = failed.iter().map(String::as_str).collect();
    let failed_below = |dir: &str| {
        let low = format!("{dir}/");
        sorted
            .range(low.as_str()..)
            .next()
            .is_some_and(|p| p.starts_with(&low))
    };
    (0..rmdir.len())
        .filter(|&i| not_empty(i) && !failed.contains(&rmdir[i]) && !failed_below(&rmdir[i]))
        .collect()
}

/// The agreed state to save after a round whose actions were applied.
///
/// `failed` holds every path (file or folder) whose action failed or was skipped by the
/// executor, including copies refused because a parent folder could not be created and
/// folders that could not be removed because they were not empty, and both paths of a
/// move that did not complete (its source keeps its agreed entry, its destination is not
/// added: the next round decides again from what it finds). A decided path that
/// both sides now hold in the same state gets that state; every other path keeps its
/// previous entry (or stays absent): failed, frozen, refused, held back by the
/// mass-change guard or by the direction, or outside the scope.
///
/// Do not call it after an interrupted round: the previous state, plus the entries the
/// journal recorded as they became true, is what makes a partial round reconcile
/// correctly next time (ADR 0011, ADR 0016).
pub(crate) fn next_agreed(
    agreed: Option<Agreed>,
    actions: &Actions,
    failed: &HashSet<String>,
) -> Agreed {
    let mut next = agreed.unwrap_or_default();
    for (path, state) in &actions.settled {
        if failed.contains(path) {
            continue;
        }
        next.files.remove(path);
        next.dirs.remove(path);
        match state {
            Some(Entry::File(v)) => {
                next.files.insert(path.clone(), *v);
            }
            Some(Entry::Dir) => {
                next.dirs.insert(path.clone());
            }
            None => {}
        }
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::plan;

    fn v(n: u8) -> Version {
        Version {
            len: n as u64,
            hash: [n; 32],
        }
    }

    /// A tree from `("path", n)` files (`n` = content) and `"path/"` folders. Ancestors
    /// are added as folders, as a scan reports them.
    #[derive(Default, Clone)]
    struct Tree {
        files: Manifest,
        dirs: BTreeSet<String>,
    }

    fn tree(files: &[(&str, u8)], dirs: &[&str]) -> Tree {
        let mut t = Tree::default();
        for (p, n) in files {
            t.files.insert(p.to_string(), v(*n));
            t.dirs.extend(ancestors(p).map(str::to_owned));
        }
        for d in dirs {
            t.dirs.insert(d.to_string());
            t.dirs.extend(ancestors(d).map(str::to_owned));
        }
        t
    }

    fn agreed_of(t: &Tree) -> Agreed {
        Agreed {
            files: t.files.clone(),
            dirs: t.dirs.clone(),
        }
    }

    struct Case {
        agreed: Option<Agreed>,
        windows: Tree,
        wsl: Tree,
        direction: Direction,
        policy: Policy,
        /// Per-path rules before the default `policy`.
        rules: Vec<(&'static str, Policy)>,
        protection: Protection,
        scope: Option<Scope>,
        only: Option<String>,
        mass: MassDelete,
        allow: bool,
        approved: Option<Approved>,
        waiting: Option<Approved>,
    }

    impl Case {
        fn new(agreed: Option<&Tree>, windows: Tree, wsl: Tree) -> Self {
            Self {
                agreed: agreed.map(agreed_of),
                windows,
                wsl,
                direction: Direction::Both,
                policy: Policy::AlphaWins,
                rules: Vec::new(),
                protection: Protection::new::<&str>(&[]).unwrap(),
                scope: None,
                only: None,
                mass: MassDelete::default(),
                allow: false,
                approved: None,
                waiting: None,
            }
        }

        fn rules(&self) -> Rules {
            Rules::new(self.policy, &self.rules).unwrap()
        }

        fn inputs<'a>(&'a self, rules: &'a Rules) -> Inputs<'a> {
            Inputs {
                agreed: self.agreed.as_ref(),
                windows: SideView {
                    files: &self.windows.files,
                    dirs: &self.windows.dirs,
                },
                wsl: SideView {
                    files: &self.wsl.files,
                    dirs: &self.wsl.dirs,
                },
                direction: self.direction,
                rules,
                protection: &self.protection,
                scope: self.scope.as_ref(),
                only: self.only.as_deref(),
                mass: self.mass,
                allow_mass_delete: self.allow,
                approved: self.approved.as_ref(),
                waiting: self.waiting.as_ref(),
            }
        }

        fn run(&self) -> Actions {
            reconcile(&self.inputs(&self.rules()))
        }

        fn next(&self, actions: &Actions) -> Agreed {
            next_agreed(
                self.inputs(&self.rules()).agreed.cloned(),
                actions,
                &HashSet::new(),
            )
        }
    }

    fn paths(list: &[(String, Version)]) -> Vec<&str> {
        list.iter().map(|(p, _)| p.as_str()).collect()
    }

    fn displaced(list: &[Displace]) -> Vec<(&str, Store)> {
        list.iter().map(|d| (d.path.as_str(), d.store)).collect()
    }

    fn skips(a: &Actions) -> Vec<(&str, Side, SkipReason)> {
        a.skipped
            .iter()
            .map(|s| (s.path.as_str(), s.side, s.reason))
            .collect()
    }

    #[test]
    fn in_sync_does_nothing_and_agrees() {
        let t = tree(&[("a", 1), ("d/b", 2)], &["empty"]);
        let case = Case::new(Some(&t), t.clone(), t.clone());
        let a = case.run();
        assert!(a.is_empty() && a.conflicts.is_empty() && a.skipped.is_empty());
        assert_eq!(case.next(&a), agreed_of(&t));
    }

    #[test]
    fn one_sided_edit_replaces_and_trashes_the_old_version() {
        let base = tree(&[("a", 1)], &[]);
        let case = Case::new(Some(&base), tree(&[("a", 2)], &[]), base.clone());
        let a = case.run();
        assert_eq!(paths(&a.push), ["a"]);
        assert_eq!(displaced(&a.displace_wsl), [("a", Store::Trash)]);
        assert_eq!(a.displace_wsl[0].expected, v(1));
        assert_eq!(a.deleted_wsl, 0, "a replacement is not a deletion");
        assert_eq!(case.next(&a).files["a"], v(2));

        let case = Case::new(Some(&base), base.clone(), tree(&[("a", 3)], &[]));
        let a = case.run();
        assert_eq!(paths(&a.pull), ["a"]);
        assert_eq!(displaced(&a.displace_windows), [("a", Store::Trash)]);
    }

    #[test]
    fn one_sided_creation_is_copied() {
        let base = tree(&[], &[]);
        let case = Case::new(
            Some(&base),
            tree(&[("new", 1)], &["empty"]),
            tree(&[("d/other", 2)], &[]),
        );
        let a = case.run();
        assert_eq!(paths(&a.push), ["new"]);
        assert_eq!(paths(&a.pull), ["d/other"]);
        assert_eq!(a.mkdir_wsl, ["empty"]);
        assert_eq!(a.mkdir_windows, ["d"]);
        assert!(a.displace_windows.is_empty() && a.displace_wsl.is_empty());
        let next = case.next(&a);
        assert_eq!(next.files.len(), 2);
        assert!(next.dirs.contains("empty") && next.dirs.contains("d"));
    }

    #[test]
    fn deletion_propagates_to_the_trash() {
        let base = tree(&[("a", 1), ("b", 2)], &[]);
        let case = Case::new(Some(&base), tree(&[("b", 2)], &[]), base.clone());
        let a = case.run();
        assert_eq!(displaced(&a.displace_wsl), [("a", Store::Trash)]);
        assert_eq!(a.deleted_wsl, 1);
        assert!(a.push.is_empty() && a.pull.is_empty());
        assert!(!case.next(&a).files.contains_key("a"));

        let case = Case::new(Some(&base), base.clone(), tree(&[("a", 1)], &[]));
        let a = case.run();
        assert_eq!(displaced(&a.displace_windows), [("b", Store::Trash)]);
        assert_eq!(a.deleted_windows, 1);
    }

    #[test]
    fn modification_wins_against_deletion() {
        let base = tree(&[("a", 1)], &[]);
        let case = Case::new(Some(&base), tree(&[], &[]), tree(&[("a", 2)], &[]));
        let a = case.run();
        assert_eq!(paths(&a.pull), ["a"]);
        assert!(a.displace_wsl.is_empty() && a.conflicts.is_empty());

        let case = Case::new(Some(&base), tree(&[("a", 3)], &[]), tree(&[], &[]));
        assert_eq!(paths(&case.run().push), ["a"]);
    }

    #[test]
    fn same_change_on_both_sides_converges_without_writing() {
        let base = tree(&[("a", 1), ("gone", 1)], &[]);
        let both = tree(&[("a", 2), ("new", 3)], &[]);
        let case = Case::new(Some(&base), both.clone(), both.clone());
        let a = case.run();
        assert!(a.is_empty() && a.conflicts.is_empty());
        assert_eq!(case.next(&a), agreed_of(&both));
    }

    #[test]
    fn conflicts_follow_the_policy_and_keep_the_loser() {
        let base = tree(&[("a", 1)], &[]);
        let mut case = Case::new(Some(&base), tree(&[("a", 2)], &[]), tree(&[("a", 3)], &[]));
        let a = case.run();
        assert_eq!(a.conflicts, ["a"]);
        assert_eq!(paths(&a.push), ["a"]);
        assert_eq!(displaced(&a.displace_wsl), [("a", Store::Conflicts)]);
        assert_eq!(a.displace_wsl[0].expected, v(3));
        assert_eq!(case.next(&a).files["a"], v(2));

        case.policy = Policy::BetaWins;
        let a = case.run();
        assert_eq!(paths(&a.pull), ["a"]);
        assert_eq!(displaced(&a.displace_windows), [("a", Store::Conflicts)]);

        case.policy = Policy::Freeze;
        let a = case.run();
        assert!(a.is_empty());
        assert_eq!(a.conflicts, ["a"]);
        assert_eq!(case.next(&a).files["a"], v(1), "frozen keeps the old entry");

        // Both created differently with no agreed entry: also a conflict.
        let mut case = Case::new(
            Some(&tree(&[], &[])),
            tree(&[("n", 1)], &[]),
            tree(&[("n", 2)], &[]),
        );
        case.policy = Policy::AlphaWins;
        let a = case.run();
        assert_eq!(displaced(&a.displace_wsl), [("n", Store::Conflicts)]);
    }

    #[test]
    fn a_file_replaced_by_a_folder_on_one_side() {
        // Unchanged file on Windows, folder on WSL: one-sided type change, trash.
        let base = tree(&[("x", 1)], &[]);
        let case = Case::new(Some(&base), base.clone(), tree(&[("x/in", 2)], &[]));
        let a = case.run();
        assert_eq!(displaced(&a.displace_windows), [("x", Store::Trash)]);
        assert_eq!(a.deleted_windows, 0);
        assert_eq!(a.mkdir_windows, ["x"]);
        assert_eq!(paths(&a.pull), ["x/in"]);
        assert!(a.conflicts.is_empty());
        let next = case.next(&a);
        assert!(next.dirs.contains("x") && next.files.contains_key("x/in"));
        assert!(!next.files.contains_key("x"));

        // A folder replaced by a file on Windows: the folder's files go to the trash.
        let base = tree(&[("y/in", 1)], &["y/empty"]);
        let case = Case::new(Some(&base), tree(&[("y", 3)], &[]), base.clone());
        let a = case.run();
        assert_eq!(displaced(&a.displace_wsl), [("y/in", Store::Trash)]);
        assert_eq!(a.rmdir_wsl, ["y/empty", "y"]);
        assert_eq!(paths(&a.push), ["y"]);
    }

    #[test]
    fn folder_wins_against_a_modified_file() {
        // Windows modified the file, WSL turned it into a folder: conflict, folder wins.
        let base = tree(&[("x", 1)], &[]);
        for policy in [Policy::AlphaWins, Policy::BetaWins, Policy::Freeze] {
            let mut case = Case::new(
                Some(&base),
                tree(&[("x", 2)], &[]),
                tree(&[("x/in", 3)], &[]),
            );
            case.policy = policy;
            let a = case.run();
            assert_eq!(a.conflicts, ["x"]);
            assert_eq!(displaced(&a.displace_windows), [("x", Store::Conflicts)]);
            assert_eq!(paths(&a.pull), ["x/in"]);
        }
        // Reverse: the folder is on Windows and WSL created a file inside a folder that
        // Windows replaced by a file.
        let base = tree(&[], &["d"]);
        let case = Case::new(
            Some(&base),
            tree(&[("d", 1)], &[]),
            tree(&[("d/new", 2)], &[]),
        );
        let a = case.run();
        assert_eq!(displaced(&a.displace_windows), [("d", Store::Conflicts)]);
        assert_eq!(a.mkdir_windows, ["d"]);
        assert_eq!(paths(&a.pull), ["d/new"]);
        assert!(a.conflicts.contains(&"d".to_owned()));
    }

    #[test]
    fn deleted_folder_is_removed_unless_the_other_side_added_inside() {
        let base = tree(&[("d/a", 1), ("d/sub/b", 2)], &["d/empty"]);
        let case = Case::new(Some(&base), tree(&[], &[]), base.clone());
        let a = case.run();
        assert_eq!(
            displaced(&a.displace_wsl),
            [("d/a", Store::Trash), ("d/sub/b", Store::Trash)]
        );
        assert_eq!(a.rmdir_wsl, ["d/sub", "d/empty", "d"]);
        assert_eq!(a.deleted_wsl, 2);
        let next = case.next(&a);
        assert!(next.files.is_empty() && next.dirs.is_empty());

        // WSL added a file inside: the folder comes back with only that file.
        let mut wsl = base.clone();
        wsl.files.insert("d/sub/new".into(), v(9));
        let case = Case::new(Some(&base), tree(&[], &[]), wsl);
        let a = case.run();
        assert_eq!(
            displaced(&a.displace_wsl),
            [("d/a", Store::Trash), ("d/sub/b", Store::Trash)]
        );
        assert_eq!(a.rmdir_wsl, ["d/empty"]);
        assert_eq!(a.mkdir_windows, ["d", "d/sub"]);
        assert_eq!(paths(&a.pull), ["d/sub/new"]);
    }

    #[test]
    fn empty_folders_are_created_and_removed() {
        let base = tree(&[], &["old", "keep"]);
        let case = Case::new(
            Some(&base),
            tree(&[], &["keep", "new/inner"]),
            tree(&[], &["old", "keep"]),
        );
        let a = case.run();
        assert_eq!(a.rmdir_wsl, ["old"]);
        assert_eq!(a.mkdir_wsl, ["new", "new/inner"]);
        let next = case.next(&a);
        assert_eq!(
            next.dirs.iter().map(String::as_str).collect::<Vec<_>>(),
            ["keep", "new", "new/inner"]
        );
    }

    #[test]
    fn case_only_rename_converges() {
        // To WSL (case-sensitive): plain moves.
        let base = tree(&[("Readme", 1), ("Docs/a", 2)], &[]);
        let windows = tree(&[("README", 1), ("docs/a", 2)], &[]);
        let case = Case::new(Some(&base), windows, base.clone());
        let a = case.run();
        assert!(a.skipped.is_empty(), "{:?}", a.skipped);
        assert!(a.displace_wsl.is_empty() && a.push.is_empty());
        assert_eq!(
            moves(&a.move_wsl),
            [("Docs/a", "docs/a"), ("Readme", "README")]
        );
        assert_eq!(a.rmdir_wsl, ["Docs"]);
        assert_eq!(a.mkdir_wsl, ["docs"]);
        assert_eq!(case.next(&a), agreed_of(&case.windows));

        // To Windows: the file is renamed to its new spelling in place.
        let wsl = tree(&[("README", 1)], &[]);
        let base = tree(&[("Readme", 1)], &[]);
        let case = Case::new(Some(&base), base.clone(), wsl);
        let a = case.run();
        assert_eq!(moves(&a.move_windows), [("Readme", "README")]);
        assert!(a.displace_windows.is_empty() && a.pull.is_empty());

        // A folder renamed by letter case only on WSL: the new spelling of the folder
        // cannot be created on Windows while the old one exists, so the old spelling is
        // displaced and removed first, and the file copied (no move).
        let base = tree(&[("Docs/a", 2)], &[]);
        let case = Case::new(Some(&base), base.clone(), tree(&[("docs/a", 2)], &[]));
        let a = case.run();
        assert!(a.move_windows.is_empty());
        assert_eq!(displaced(&a.displace_windows), [("Docs/a", Store::Trash)]);
        assert_eq!(a.rmdir_windows, ["Docs"]);
        assert_eq!(paths(&a.pull), ["docs/a"]);
    }

    fn moves(list: &[Move]) -> Vec<(&str, &str)> {
        list.iter()
            .map(|m| (m.from.as_str(), m.to.as_str()))
            .collect()
    }

    #[test]
    fn a_rename_on_one_side_is_a_rename_on_the_other() {
        let base = tree(&[("a", 1), ("keep", 2)], &[]);
        let renamed = tree(&[("b", 1), ("keep", 2)], &[]);
        for windows_renamed in [true, false] {
            let (w, l) = if windows_renamed {
                (renamed.clone(), base.clone())
            } else {
                (base.clone(), renamed.clone())
            };
            let case = Case::new(Some(&base), w, l);
            let a = case.run();
            let (moved, other) = if windows_renamed {
                (&a.move_wsl, &a.move_windows)
            } else {
                (&a.move_windows, &a.move_wsl)
            };
            assert_eq!(moves(moved), [("a", "b")]);
            assert_eq!(moved[0].expected, v(1));
            assert!(other.is_empty());
            assert!(a.displace_windows.is_empty() && a.displace_wsl.is_empty());
            assert!(a.push.is_empty() && a.pull.is_empty());
            assert_eq!((a.deleted_windows, a.deleted_wsl), (0, 0));
            assert!(a.skipped.is_empty() && a.conflicts.is_empty());
            assert_eq!(case.next(&a), agreed_of(&renamed));

            // A move that failed keeps the source's entry and adds no destination.
            let failed: HashSet<String> = ["a".to_owned(), "b".to_owned()].into();
            let next = next_agreed(case.inputs(&case.rules()).agreed.cloned(), &a, &failed);
            assert_eq!(next, agreed_of(&base));
        }
    }

    #[test]
    fn a_folder_move_is_file_moves_and_folder_steps() {
        let base = tree(&[("old/x", 1), ("old/sub/y", 2)], &["old/empty"]);
        let moved = tree(&[("new/x", 1), ("new/sub/y", 2)], &["new/empty"]);
        let case = Case::new(Some(&base), moved.clone(), base.clone());
        let a = case.run();
        assert_eq!(
            moves(&a.move_wsl),
            [("old/sub/y", "new/sub/y"), ("old/x", "new/x")]
        );
        assert!(a.displace_wsl.is_empty() && a.push.is_empty());
        assert_eq!(a.rmdir_wsl, ["old/sub", "old/empty", "old"]);
        assert_eq!(a.mkdir_wsl, ["new", "new/empty", "new/sub"]);
        assert_eq!(a.deleted_wsl, 0);
        assert_eq!(case.next(&a), agreed_of(&moved));

        // Into a subfolder of itself, from WSL.
        let nested = tree(
            &[("old/inner/x", 1), ("old/inner/sub/y", 2)],
            &["old/inner/empty"],
        );
        let case = Case::new(Some(&base), base.clone(), nested.clone());
        let a = case.run();
        assert_eq!(
            moves(&a.move_windows),
            [("old/sub/y", "old/inner/sub/y"), ("old/x", "old/inner/x")]
        );
        assert_eq!(a.rmdir_windows, ["old/sub", "old/empty"]);
        assert_eq!(case.next(&a), agreed_of(&nested));
    }

    #[test]
    fn same_content_is_paired_in_path_order_one_to_one() {
        let base = tree(&[("a1", 5), ("a2", 5), ("a3", 5)], &[]);
        let windows = tree(&[("b1", 5), ("b2", 5)], &[]);
        let case = Case::new(Some(&base), windows, base.clone());
        let a = case.run();
        assert_eq!(moves(&a.move_wsl), [("a1", "b1"), ("a2", "b2")]);
        assert_eq!(displaced(&a.displace_wsl), [("a3", Store::Trash)]);
        assert_eq!(a.deleted_wsl, 1);
        assert_eq!(case.run(), a, "deterministic");

        // More destinations than sources: the extra one is copied.
        let windows = tree(&[("b1", 5), ("b2", 5), ("b3", 5), ("b4", 5)], &[]);
        let a = Case::new(Some(&base), windows, base.clone()).run();
        assert_eq!(
            moves(&a.move_wsl),
            [("a1", "b1"), ("a2", "b2"), ("a3", "b3")]
        );
        assert_eq!(paths(&a.push), ["b4"]);

        // Empty files: only a unique pair is a move.
        let base = tree(&[("e1", 0)], &[]);
        let a = Case::new(Some(&base), tree(&[("f1", 0)], &[]), base.clone()).run();
        assert_eq!(moves(&a.move_wsl), [("e1", "f1")]);
        let base = tree(&[("e1", 0), ("e2", 0)], &[]);
        let windows = tree(&[("f1", 0), ("f2", 0)], &[]);
        let a = Case::new(Some(&base), windows, base.clone()).run();
        assert!(a.move_wsl.is_empty());
        assert_eq!(a.displace_wsl.len(), 2);
        assert_eq!(paths(&a.push), ["f1", "f2"]);
    }

    #[test]
    fn a_rename_with_an_edit_or_against_an_edit_is_not_a_move() {
        // Renamed and edited: other content, a deletion and a copy.
        let base = tree(&[("a", 1)], &[]);
        let a = Case::new(Some(&base), tree(&[("b", 2)], &[]), base.clone()).run();
        assert!(a.move_wsl.is_empty());
        assert_eq!(displaced(&a.displace_wsl), [("a", Store::Trash)]);
        assert_eq!(paths(&a.push), ["b"]);

        // Renamed on Windows while WSL edited the old path: the edit wins over the
        // deletion and comes back to Windows; the new path is copied to WSL.
        let case = Case::new(Some(&base), tree(&[("b", 1)], &[]), tree(&[("a", 2)], &[]));
        let a = case.run();
        assert!(a.move_wsl.is_empty() && a.move_windows.is_empty());
        assert_eq!(paths(&a.pull), ["a"]);
        assert_eq!(paths(&a.push), ["b"]);
        assert!(a.displace_wsl.is_empty());
    }

    #[test]
    fn an_occupied_or_refused_destination_is_not_a_move() {
        // WSL created its own `b` meanwhile: a conflict at `b`, a deletion of `a`.
        let base = tree(&[("a", 1)], &[]);
        let case = Case::new(
            Some(&base),
            tree(&[("b", 1)], &[]),
            tree(&[("a", 1), ("b", 3)], &[]),
        );
        let a = case.run();
        assert!(a.move_wsl.is_empty());
        assert_eq!(
            displaced(&a.displace_wsl),
            [("a", Store::Trash), ("b", Store::Conflicts)]
        );
        assert_eq!(paths(&a.push), ["b"]);

        // A folder at `b` on WSL: the folder wins, no move.
        let case = Case::new(
            Some(&base),
            tree(&[("b", 1)], &[]),
            tree(&[("a", 1), ("b/in", 3)], &[]),
        );
        assert!(case.run().move_wsl.is_empty());

        // Renamed on WSL to a protected name: refused on Windows, no move.
        let base = tree(&[("x", 1)], &[]);
        let mut case = Case::new(Some(&base), base.clone(), tree(&[("jumelle.toml", 1)], &[]));
        case.protection = Protection::new(&["jumelle.toml"]).unwrap();
        let a = case.run();
        assert!(a.move_windows.is_empty());
        assert!(a.pull.is_empty());
        assert_eq!(
            skips(&a),
            [("jumelle.toml", Side::Windows, SkipReason::Protected)]
        );

        // Renamed on WSL to a case variant of a Windows file that stays.
        let base = tree(&[("x", 1), ("Other", 2)], &[]);
        let wsl = tree(&[("Other", 2), ("other", 1)], &[]);
        let a = Case::new(Some(&base), base.clone(), wsl).run();
        assert!(a.move_windows.is_empty());
        assert_eq!(
            skips(&a),
            [("other", Side::Windows, SkipReason::CaseCollision)]
        );
    }

    #[test]
    fn a_move_needs_both_paths_in_the_scope() {
        let base = tree(&[("in/a", 1)], &["out"]);
        let windows = tree(&[("out/a", 1)], &["in"]);
        let mut case = Case::new(Some(&base), windows, base.clone());
        let mut scope = Scope::default();
        scope.add_shallow("in");
        case.scope = Some(scope.clone());
        let a = case.run();
        assert!(
            a.move_wsl.is_empty(),
            "half of the move is outside the scope"
        );
        assert_eq!(displaced(&a.displace_wsl), [("in/a", Store::Trash)]);
        assert!(a.push.is_empty());

        scope.add_shallow("out");
        case.scope = Some(scope);
        let a = case.run();
        assert_eq!(moves(&a.move_wsl), [("in/a", "out/a")]);
    }

    #[test]
    fn moves_follow_the_direction() {
        let base = tree(&[("a", 1)], &[]);
        let renamed = tree(&[("b", 1)], &[]);
        let mut case = Case::new(Some(&base), renamed.clone(), base.clone());
        case.direction = Direction::ToWsl;
        assert_eq!(moves(&case.run().move_wsl), [("a", "b")]);
        case.direction = Direction::ToWindows;
        let a = case.run();
        assert!(a.is_empty());
        assert_eq!(case.next(&a), agreed_of(&base), "queued");

        let mut case = Case::new(Some(&base), base.clone(), renamed);
        case.direction = Direction::ToWindows;
        assert_eq!(moves(&case.run().move_windows), [("a", "b")]);
        case.direction = Direction::ToWsl;
        assert!(case.run().is_empty());
    }

    #[test]
    fn a_mass_rename_is_not_a_mass_deletion() {
        let names: Vec<(String, String)> = (0..10)
            .map(|i| (format!("f{i}"), format!("g{i}")))
            .collect();
        let old: Vec<(&str, u8)> = names
            .iter()
            .enumerate()
            .map(|(i, (f, _))| (f.as_str(), i as u8 + 1))
            .collect();
        let new: Vec<(&str, u8)> = names
            .iter()
            .enumerate()
            .map(|(i, (_, g))| (g.as_str(), i as u8 + 1))
            .collect();
        let base = tree(&old, &[]);
        let mut case = Case::new(Some(&base), tree(&new, &[]), base.clone());
        case.mass = MassDelete {
            count: 3,
            fraction: 0.2,
        };
        let a = case.run();
        assert_eq!(a.move_wsl.len(), 10);
        assert!(a.skipped.is_empty(), "{:?}", a.skipped);

        // Renamed and edited: real deletions, held.
        let edited: Vec<(&str, u8)> = names
            .iter()
            .enumerate()
            .map(|(i, (_, g))| (g.as_str(), i as u8 + 50))
            .collect();
        case.windows = tree(&edited, &[]);
        let a = case.run();
        assert!(a.move_wsl.is_empty() && a.displace_wsl.is_empty());
        assert_eq!(a.push.len(), 10);
        assert_eq!(a.skipped.len(), 10);
    }

    #[test]
    fn case_variants_that_stay_are_refused() {
        // WSL holds both spellings: Windows can take only the one it has.
        let base = tree(&[("Case", 1)], &[]);
        let wsl = tree(&[("Case", 1), ("case", 2)], &[]);
        let case = Case::new(Some(&base), base.clone(), wsl);
        let a = case.run();
        assert!(a.is_empty());
        assert_eq!(
            skips(&a),
            [("case", Side::Windows, SkipReason::CaseCollision)]
        );
        assert!(!case.next(&a).files.contains_key("case"));
    }

    #[test]
    fn mass_deletion_is_held_back_but_copies_run() {
        let files: Vec<(String, u8)> = (0..10).map(|i| (format!("f{i}"), 1)).collect();
        let refs: Vec<(&str, u8)> = files.iter().map(|(p, n)| (p.as_str(), *n)).collect();
        let base = tree(&refs, &[]);
        let mut windows = tree(&[("new", 5)], &[]);
        windows.files.insert("f0".into(), v(1));
        let mut case = Case::new(Some(&base), windows, base.clone());
        case.mass = MassDelete {
            count: 3,
            fraction: 0.2,
        };
        assert_eq!(case.mass.threshold(10), 3);
        assert_eq!(case.mass.threshold(100), 20);
        let a = case.run();
        assert!(a.displace_wsl.is_empty());
        assert_eq!(a.deleted_wsl, 0);
        assert_eq!(paths(&a.push), ["new"]);
        assert_eq!(a.skipped.len(), 9);
        assert!(
            a.skipped
                .iter()
                .all(|s| s.reason == SkipReason::MassDeletion)
        );
        let next = case.next(&a);
        assert_eq!(next.files.len(), 11, "held deletions keep their entries");

        case.allow = true;
        let a = case.run();
        assert_eq!(a.deleted_wsl, 9);
        assert!(a.skipped.is_empty());

        // At the threshold exactly: applied.
        case.allow = false;
        case.mass.count = 9;
        assert_eq!(case.run().deleted_wsl, 9);
    }

    #[test]
    fn per_path_rules_choose_the_policy_and_frozen_conflicts_are_listed() {
        let base = tree(&[("gen/a", 1), ("x.lock", 1), ("src", 1)], &[]);
        let windows = tree(&[("gen/a", 2), ("x.lock", 2), ("src", 2)], &[]);
        let wsl = tree(&[("gen/a", 3), ("x.lock", 3), ("src", 3)], &[]);
        let mut case = Case::new(Some(&base), windows, wsl);
        case.rules = vec![("gen/", Policy::BetaWins), ("*.LOCK", Policy::Freeze)];
        let a = case.run();
        assert_eq!(a.conflicts, ["gen/a", "src", "x.lock"]);
        assert_eq!(paths(&a.pull), ["gen/a"], "beta-wins by rule 0");
        assert_eq!(paths(&a.push), ["src"], "the default (alpha-wins)");
        assert_eq!(
            a.decided,
            [
                ("gen/a".to_owned(), Policy::BetaWins, Rule::Pattern(0)),
                ("src".to_owned(), Policy::AlphaWins, Rule::Default),
                ("x.lock".to_owned(), Policy::Freeze, Rule::Pattern(1)),
            ]
        );
        assert_eq!(
            a.frozen,
            [Frozen {
                path: "x.lock".into(),
                versions: [v(2), v(3)],
                agreed: Some(Entry::File(v(1))),
                rule: Rule::Pattern(1),
            }]
        );
        assert_eq!(
            case.next(&a).files["x.lock"],
            v(1),
            "frozen keeps its entry"
        );

        // No conflict policy applies on a first sync: nothing is decided or frozen.
        case.agreed = None;
        let a = case.run();
        assert!(a.decided.is_empty() && a.frozen.is_empty());
        assert_eq!(a.conflicts.len(), 3);
    }

    #[test]
    fn a_resolve_decides_only_its_path() {
        let base = tree(&[("a", 1), ("b", 1), ("c", 1)], &[]);
        let windows = tree(&[("a", 2), ("b", 2), ("c", 1), ("new", 4)], &[]);
        let wsl = tree(&[("a", 3), ("b", 3)], &[]);
        let mut case = Case::new(Some(&base), windows, wsl);
        case.policy = Policy::Freeze;
        let a = case.run();
        assert_eq!(a.frozen.len(), 2);
        let mut rules = case.rules().resolve("a", Policy::BetaWins);
        case.only = Some("a".into());
        let mut inputs = case.inputs(&rules);
        let a = reconcile(&inputs);
        assert_eq!(paths(&a.pull), ["a"]);
        assert_eq!(displaced(&a.displace_windows), [("a", Store::Conflicts)]);
        assert!(a.push.is_empty() && a.displace_wsl.is_empty(), "{a:?}");
        assert_eq!(a.conflicts, ["a"]);
        assert_eq!(
            a.decided,
            [("a".to_owned(), Policy::BetaWins, Rule::Resolve)]
        );
        assert!(a.frozen.is_empty());
        let next = next_agreed(inputs.agreed.cloned(), &a, &HashSet::new());
        assert_eq!(next.files["a"], v(3));
        assert_eq!((next.files["b"], next.files["c"]), (v(1), v(1)));
        assert!(!next.files.contains_key("new"));

        rules = case.rules().resolve("b", Policy::AlphaWins);
        inputs = case.inputs(&rules);
        inputs.only = Some("b");
        let a = reconcile(&inputs);
        assert_eq!(paths(&a.push), ["b"]);
        assert_eq!(displaced(&a.displace_wsl), [("b", Store::Conflicts)]);
    }

    /// Regression (mode sim seed 2017233): WSL renamed a file whose deletion on Windows
    /// waits in the held lot. A mode that does not write Windows plans no rename there:
    /// the change stays queued and the lot keeps it, as recorded. The next round that
    /// writes Windows renames it (a rename is never counted), and it leaves the lot.
    #[test]
    fn a_held_deletion_that_became_a_rename_waits_while_its_side_is_not_written() {
        let base = tree(&[("A/A", 1), ("x", 2)], &[]);
        let wsl = tree(&[("b/A", 1), ("x", 2)], &[]);
        let mut case = Case::new(Some(&base), base.clone(), wsl);
        case.waiting = Some(
            [(
                (Side::Windows, "A/A".to_owned()),
                [Some(Entry::File(v(1))), None],
            )]
            .into_iter()
            .collect(),
        );
        case.direction = Direction::ToWsl;
        let a = case.run();
        assert!(a.held.is_empty() && a.displace_windows.is_empty(), "{a:?}");
        assert!(a.move_windows.is_empty(), "{a:?}");
        assert_eq!(a.still_waiting, [(Side::Windows, "A/A".to_owned())]);
        case.direction = Direction::Both;
        let a = case.run();
        assert_eq!(moves(&a.move_windows), [("A/A", "b/A")]);
        assert!(a.held.is_empty() && a.still_waiting.is_empty(), "{a:?}");
    }

    #[test]
    fn changes_of_the_waiting_lot_are_held_whatever_the_threshold_and_the_version() {
        let base = tree(&[("a", 1), ("b", 1), ("c", 1), ("d", 1)], &[]);
        // WSL deleted a, b and c: under the default threshold, a normal round applies them.
        let wsl = tree(&[("d", 1)], &[]);
        let mut case = Case::new(Some(&base), base.clone(), wsl);
        assert_eq!(case.run().deleted_windows, 3);
        // a and b wait in the held lot: only c is applied now.
        let lot: Approved = ["a", "b"]
            .into_iter()
            .map(|p| {
                (
                    (Side::Windows, p.to_owned()),
                    [Some(Entry::File(v(1))), None],
                )
            })
            .collect();
        case.waiting = Some(lot.clone());
        let a = case.run();
        assert_eq!(displaced(&a.displace_windows), [("c", Store::Trash)]);
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["a", "b"]);
        assert!(a.still_waiting.is_empty());
        assert!(
            a.skipped
                .iter()
                .all(|s| s.reason == SkipReason::MassDeletion
                    && s.detail.contains("waits in the held lot")),
            "{:?}",
            a.skipped
        );
        // WSL writes b back with other content (review finding: a new version released
        // a held change): still held, now as an overwrite with its new state.
        case.wsl.files.insert("b".into(), v(5));
        let a = case.run();
        assert_eq!(held_paths(&a)[1], (Side::Windows, "b", HeldKind::Overwrite));
        assert_eq!(
            a.held[1].states,
            [Some(Entry::File(v(1))), Some(Entry::File(v(5)))]
        );
        assert!(a.pull.is_empty());
        // Windows edited a: the edit wins (alpha-wins), nothing replaces or deletes the
        // Windows file any more, so a leaves the lot.
        case.windows.files.insert("a".into(), v(7));
        let a = case.run();
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["b"]);
        assert_eq!(paths(&a.push), ["a"]);
        // Approved as recorded: a applies; b's approval names the deletion, not WSL's new
        // version: still held.
        case.windows.files.insert("a".into(), v(1));
        case.approved = Some(lot.clone());
        let a = case.run();
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["b"]);
        assert_eq!((a.approved, a.mass_approved), (1, true));
        // `--allow-mass-delete` applies them, under the threshold: recorded as an approval
        // (and it uses up a one-round approval, ADR 0021).
        case.approved = None;
        case.allow = true;
        let a = case.run();
        assert_eq!(a.deleted_windows, 2);
        assert_eq!(paths(&a.pull), ["b"]);
        assert!(a.mass_approved);
        // Push-only does not write WSL... and pull-only does not write Windows: the lot's
        // changes there are refused by the mode, and stay in the lot as recorded.
        case.allow = false;
        case.direction = Direction::ToWsl;
        let a = case.run();
        assert!(a.held.is_empty() && a.displace_windows.is_empty(), "{a:?}");
        assert_eq!(
            a.still_waiting,
            [
                (Side::Windows, "a".to_owned()),
                (Side::Windows, "b".to_owned())
            ]
        );
        // A resolve of b decides it: not held (the user chose).
        case.direction = Direction::Both;
        case.only = Some("b".into());
        let a = case.run();
        assert!(a.held.is_empty(), "{:?}", a.held);
        assert_eq!(paths(&a.pull), ["b"]);
    }

    /// Review finding 1: watch rounds over one folder each recounted only that folder's
    /// held changes, found them under the limit and applied them, draining the lot
    /// without approval; a full round then applied the rest.
    #[test]
    fn scoped_rounds_never_drain_the_held_lot() {
        use crate::decisions::{Decided, Decisions, HeldChange, held_round};
        let names: Vec<String> = ["d1", "d2", "d3"]
            .iter()
            .flat_map(|d| [format!("{d}/a"), format!("{d}/b")])
            .chain((0..10).map(|i| format!("z{i}")))
            .collect();
        let refs: Vec<(&str, u8)> = names.iter().map(|p| (p.as_str(), 1)).collect();
        let base = tree(&refs, &["d1", "d2", "d3"]);
        // WSL rewrote the six files in d1..d3: six overwrites, limit 3.
        let mut wsl = base.clone();
        for p in &names[..6] {
            wsl.files.insert(p.clone(), v(2));
        }
        let mut case = Case::new(Some(&base), base.clone(), wsl);
        case.mass = MassDelete {
            count: 3,
            fraction: 0.0,
        };
        let rules = Rules::new::<&str>(Policy::AlphaWins, &[]).unwrap();
        let mut decisions = Decisions::default();
        let round = |case: &mut Case, decisions: &mut Decisions, id: u64| {
            case.waiting = decisions.held.as_ref().map(|h| h.approved());
            let actions = case.run();
            let decided = Decided::new(case.scope.as_ref(), None, std::iter::empty());
            let held = held_round(decisions.held.as_ref(), &actions, &decided);
            decisions.record_round(&rules, &actions, &held, || id, 0, &decided);
            (actions, held.change, decisions.held.clone())
        };
        let (a, change, lot) = round(&mut case, &mut decisions, 5);
        assert_eq!((a.held.len(), change), (6, HeldChange::New));
        assert_eq!(lot.as_ref().map(|l| l.id), Some(5));
        // Rounds over d1, then d2: two held changes each, under the limit, still held.
        for (dir, id) in [("d1", 6), ("d2", 7)] {
            let mut scope = Scope::default();
            scope.add_shallow(dir);
            case.scope = Some(scope);
            let (a, change, lot) = round(&mut case, &mut decisions, id);
            assert!(
                a.pull.is_empty() && a.displace_windows.is_empty(),
                "{dir}: {a:?}"
            );
            assert_eq!(a.held.len(), 2, "{dir}");
            assert_eq!(change, HeldChange::Keep, "{dir}: the lot as it was");
            assert_eq!(lot.map(|l| (l.id, l.paths.len())), Some((5, 6)));
        }
        // A folder round holding more than the limit (the agent rewrote z0..z4 too, seen
        // by a round over the root's files) adds to the lot, never replaces it.
        for i in 0..5 {
            case.wsl.files.insert(format!("z{i}"), v(3));
        }
        let mut scope = Scope::default();
        scope.add_shallow("");
        case.scope = Some(scope);
        let (a, change, lot) = round(&mut case, &mut decisions, 8);
        assert_eq!((a.held.len(), change), (5, HeldChange::New));
        assert_eq!(lot.as_ref().map(|l| (l.id, l.paths.len())), Some((8, 11)));
        // A full round: everything still held, nothing applied.
        case.scope = None;
        let (a, change, _) = round(&mut case, &mut decisions, 9);
        assert!(a.pull.is_empty() && a.displace_windows.is_empty(), "{a:?}");
        assert_eq!((a.held.len(), change), (11, HeldChange::Keep));
        // Approving lot 5 applies the six it showed; z0..z4 (held at 8) stay.
        case.approved = decisions.waiting_lot(5).ok().map(|l| l.approved());
        let (a, change, lot) = round(&mut case, &mut decisions, 10);
        assert_eq!(a.pull.len(), 6);
        assert_eq!((a.held.len(), change), (5, HeldChange::Update));
        assert_eq!(lot.map(|l| (l.id, l.paths.len())), Some((8, 5)));
    }

    fn held_paths(a: &Actions) -> Vec<(Side, &str, HeldKind)> {
        a.held
            .iter()
            .map(|h| (h.side, h.path.as_str(), h.kind))
            .collect()
    }

    /// ADR 0021: overwrites of Windows files count with the deletions on Windows; above
    /// the threshold neither side changes, and the agreed entries stay.
    #[test]
    fn mass_overwrites_of_windows_files_are_held_with_the_deletions() {
        let base = tree(&[("a", 1), ("b", 1), ("c", 1), ("d", 1), ("e", 1)], &[]);
        // WSL rewrote a and b, replaced c by a folder, deleted d: 4 changes on Windows.
        let wsl = tree(&[("a", 2), ("b", 2), ("c/x", 3), ("e", 1)], &["c"]);
        let mut case = Case::new(Some(&base), base.clone(), wsl);
        case.mass = MassDelete {
            count: 3,
            fraction: 0.0,
        };
        let a = case.run();
        assert!(a.displace_windows.is_empty() && a.pull.is_empty(), "{a:?}");
        assert!(a.mkdir_windows.is_empty() && a.is_empty(), "{a:?}");
        assert_eq!(
            held_paths(&a),
            [
                (Side::Windows, "a", HeldKind::Overwrite),
                (Side::Windows, "b", HeldKind::Overwrite),
                (Side::Windows, "c", HeldKind::Overwrite),
                (Side::Windows, "d", HeldKind::Deletion),
            ]
        );
        assert_eq!(
            a.held[2].states,
            [Some(Entry::File(v(1))), Some(Entry::Dir)]
        );
        let reasons: Vec<(&str, SkipReason)> = a
            .skipped
            .iter()
            .map(|s| (s.path.as_str(), s.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                ("a", SkipReason::MassOverwrite),
                ("b", SkipReason::MassOverwrite),
                ("c", SkipReason::MassOverwrite),
                // Inside the folder that replaces c: c stays a file on Windows.
                ("c/x", SkipReason::TypeConflict),
                ("d", SkipReason::MassDeletion),
            ]
        );
        assert!(
            a.skipped[0]
                .detail
                .contains("1 deletion(s) and 3 overwrite(s) of Windows files"),
            "{:?}",
            a.skipped[0]
        );
        assert_eq!(case.next(&a), *case.agreed.as_ref().unwrap(), "agreed kept");
        // At the threshold, everything applies (new files and moves never count).
        case.mass.count = 4;
        let a = case.run();
        assert!(a.held.is_empty(), "{:?}", a.held);
        assert_eq!(a.displace_windows.len(), 4);
        // The WSL side counts deletions only: Windows rewriting everything is not held.
        let windows = tree(&[("a", 5), ("b", 5), ("c", 5), ("d", 5), ("e", 5)], &[]);
        let mut case = Case::new(Some(&base), windows, base.clone());
        case.mass.count = 1;
        let a = case.run();
        assert!(a.held.is_empty() && a.displace_wsl.len() == 5, "{a:?}");
    }

    #[test]
    fn a_conflict_wsl_wins_counts_as_an_overwrite_and_approval_needs_the_held_version() {
        let base = tree(&[("a", 1), ("b", 1), ("c", 1)], &[]);
        let windows = tree(&[("a", 2), ("b", 1), ("c", 1)], &[]);
        let wsl = tree(&[("a", 3), ("b", 3), ("c", 3)], &[]);
        let mut case = Case::new(Some(&base), windows, wsl);
        case.policy = Policy::BetaWins;
        case.mass = MassDelete {
            count: 2,
            fraction: 0.0,
        };
        let a = case.run();
        assert_eq!(a.held.len(), 3, "{:?}", a.held);
        assert!(a.held.iter().all(|h| h.kind == HeldKind::Overwrite));
        let approved: Approved = (a.held.iter())
            .map(|h| ((h.side, h.path.clone()), h.states))
            .collect();
        // WSL edits b once more before the approval: a and c are applied, b is not
        // approved, and stays held (it waits in the lot, ADR 0021).
        case.wsl.files.insert("b".into(), v(4));
        case.approved = Some(approved.clone());
        case.waiting = Some(approved.clone());
        let a = case.run();
        assert_eq!(a.approved, 2);
        assert!(a.mass_approved, "applied by the approval");
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["b"]);
        // Two edits past the review: b and c changed are held again.
        case.wsl.files.insert("c".into(), v(5));
        let a = case.run();
        assert_eq!(a.approved, 1);
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["b", "c"]);
        assert_eq!(displaced(&a.displace_windows), [("a", Store::Conflicts)]);
    }

    /// A file/folder replacement is never half held: a held change below a path whose type
    /// changes holds every counted change there.
    #[test]
    fn a_replacement_is_never_half_held() {
        let base = tree(&[("d/a", 1), ("d/b", 1), ("d/c", 1), ("z", 1)], &[]);
        // The lot holds the deletion of d/a; then WSL replaced the folder d by a file:
        // d/b and d/c are deletions the threshold would let through.
        let wsl = tree(&[("d", 9), ("z", 1)], &[]);
        let mut case = Case::new(Some(&base), base.clone(), wsl);
        case.waiting = Some(
            [(
                (Side::Windows, "d/a".to_owned()),
                [Some(Entry::File(v(1))), None],
            )]
            .into_iter()
            .collect(),
        );
        let a = case.run();
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["d/a", "d/b", "d/c"], "{a:?}");
        assert!(a.displace_windows.is_empty() && a.pull.is_empty(), "{a:?}");
        // Approving only part of it (d/b's approval no longer matches): the rest is held
        // with what is not approved, over a threshold of 0.
        case.waiting = None;
        case.mass = MassDelete {
            count: 0,
            fraction: 0.0,
        };
        let stale = [Some(Entry::File(v(7))), None];
        case.approved = Some(
            [("d/a", [Some(Entry::File(v(1))), None]), ("d/b", stale)]
                .into_iter()
                .chain([("d/c", [Some(Entry::File(v(1))), None])])
                .map(|(p, s)| ((Side::Windows, p.to_owned()), s))
                .collect(),
        );
        let a = case.run();
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["d/a", "d/b", "d/c"], "{a:?}");
        assert!(a.displace_windows.is_empty(), "{a:?}");
        assert_eq!(a.approved, 0);
    }

    /// Review finding: a targeted (watch) round that held other deletions replaced the lot
    /// `jumelle repair` held, and the repair-held deletion was then applied by the next
    /// full round under the threshold, unapproved. Every lot is sticky now.
    #[test]
    fn a_round_that_holds_other_deletions_keeps_the_waiting_ones() {
        use crate::decisions::{Decided, Decisions, HeldChange, HeldRound, held_round};
        let mut files: Vec<(String, u8)> = vec![("a".into(), 1)];
        files.extend((0..5).map(|i| (format!("big/f{i}"), 1)));
        files.extend((0..20).map(|i| (format!("z{i}"), 1)));
        let refs: Vec<(&str, u8)> = files.iter().map(|(p, n)| (p.as_str(), *n)).collect();
        let base = tree(&refs, &[]);
        let without = |gone: &[&str]| {
            let mut t = base.clone();
            t.files.retain(|p, _| !gone.contains(&p.as_str()));
            t
        };
        let mut decisions = Decisions::default();
        let rules = Rules::new::<&str>(Policy::AlphaWins, &[]).unwrap();
        let round = |case: &mut Case, decisions: &mut Decisions, id: u64| {
            case.waiting = decisions.held.as_ref().map(|h| h.approved());
            let actions = case.run();
            let decided = Decided::new(case.scope.as_ref(), None, std::iter::empty());
            let held: HeldRound = held_round(decisions.held.as_ref(), &actions, &decided);
            decisions.record_round(&rules, &actions, &held, || id, 0, &decided);
            (actions, held)
        };

        // WSL deleted a; `jumelle repair` (threshold 0) holds it as lot 7.
        let mut case = Case::new(Some(&base), base.clone(), without(&["a"]));
        case.mass = MassDelete {
            count: 0,
            fraction: 0.0,
        };
        let (a, _) = round(&mut case, &mut decisions, 7);
        assert_eq!(a.deleted_windows, 0);
        let lot = decisions.held.clone().unwrap();
        assert!(lot.id == 7 && lot.paths.len() == 1, "{lot:?}");

        // A watch round over big/ only, where the agent deleted every file (more than
        // the limit of 3): they join the lot, which keeps a (outside its scope).
        case.mass = MassDelete {
            count: 3,
            fraction: 0.0,
        };
        case.wsl = without(&["a", "big/f0", "big/f1", "big/f2", "big/f3", "big/f4"]);
        let mut scope = Scope::default();
        scope.add_deep("big");
        case.scope = Some(scope);
        let (a, held) = round(&mut case, &mut decisions, 12);
        assert_eq!(a.held.len(), 5);
        assert_eq!(held.change, HeldChange::New);
        let lot = decisions.held.clone().unwrap();
        let listed: Vec<&str> = lot.paths.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(listed[0], "a", "{listed:?}");
        assert!(lot.id == 12 && lot.paths.len() == 6, "{lot:?}");
        assert_eq!((lot.issued.clone(), lot.paths[0].since), (vec![7, 12], 7));

        // The agent puts big/ back: they leave the lot; a full round under the threshold
        // still holds a, under the same id.
        case.scope = None;
        case.wsl = without(&["a"]);
        let (a, held) = round(&mut case, &mut decisions, 13);
        assert!(a.displace_windows.is_empty(), "{a:?}");
        assert_eq!((a.held.len(), held.change), (1, HeldChange::Update));
        let lot = decisions.held.clone().unwrap();
        assert!(lot.id == 12 && lot.paths.len() == 1, "{lot:?}");

        // A pull-only round (writes WSL only, so it neither applies nor sees a's deletion
        // on Windows as its own) with --allow-mass-delete keeps the lot as it is.
        case.direction = Direction::ToWsl;
        case.allow = true;
        let (a, held) = round(&mut case, &mut decisions, 14);
        assert!(a.displace_windows.is_empty(), "{a:?}");
        assert_eq!(held.change, HeldChange::Keep);
        assert!(decisions.held.as_ref().is_some_and(|h| h.id == 12));

        // Approved: applied, and the lot is gone.
        case.direction = Direction::Both;
        case.allow = false;
        case.approved = decisions.waiting_lot(7).ok().map(|h| h.approved());
        let (a, held) = round(&mut case, &mut decisions, 15);
        assert_eq!(displaced(&a.displace_windows), [("a", Store::Trash)]);
        assert_eq!(held.change, HeldChange::Clear);
        assert!(decisions.held.is_none());
    }

    #[test]
    fn held_deletions_are_listed_and_an_approval_exempts_only_unchanged_ones() {
        let files: Vec<(String, u8)> = (0..6).map(|i| (format!("f{i}"), 1)).collect();
        let refs: Vec<(&str, u8)> = files.iter().map(|(p, n)| (p.as_str(), *n)).collect();
        let base = tree(&refs, &[]);
        // WSL deleted f0..f4; f5 stays.
        let wsl = tree(&[("f5", 1)], &[]);
        let mut case = Case::new(Some(&base), base.clone(), wsl);
        case.mass = MassDelete {
            count: 2,
            fraction: 0.0,
        };
        let a = case.run();
        assert_eq!(a.deleted_windows, 0);
        assert!(!a.mass_approved, "held, not approved");
        let held: Vec<(&str, Side)> = a.held.iter().map(|h| (h.path.as_str(), h.side)).collect();
        assert_eq!(
            held,
            (0..5)
                .map(|i| (refs[i].0, Side::Windows))
                .collect::<Vec<_>>()
        );
        assert_eq!(a.held[0].states, [Some(Entry::File(v(1))), None]);
        let approved: Approved = a
            .held
            .iter()
            .map(|h| ((h.side, h.path.clone()), h.states))
            .collect();

        // Meanwhile Windows edited f0 and WSL brought f1 back: only f2..f4 still match.
        case.windows.files.insert("f0".into(), v(7));
        case.wsl.files.insert("f1".into(), v(1));
        case.approved = Some(approved.clone());
        let a = case.run();
        assert_eq!(a.approved, 3);
        assert!(
            a.mass_approved,
            "3 deletions past the limit of 2, applied by the approval"
        );
        assert_eq!(
            displaced(&a.displace_windows),
            [
                ("f2", Store::Trash),
                ("f3", Store::Trash),
                ("f4", Store::Trash)
            ]
        );
        assert_eq!(paths(&a.push), ["f0"], "the edit wins against the deletion");
        assert!(a.held.is_empty() && a.skipped.is_empty(), "{a:?}");

        // Other deletions are counted against the threshold on their own.
        let many: Vec<(String, u8)> = (0..10).map(|i| (format!("f{i}"), 1)).collect();
        let refs: Vec<(&str, u8)> = many.iter().map(|(p, n)| (p.as_str(), *n)).collect();
        let base = tree(&refs, &[]);
        let mut case = Case::new(Some(&base), base.clone(), tree(&[], &[]));
        case.mass = MassDelete {
            count: 2,
            fraction: 0.0,
        };
        case.approved = Some(approved.clone());
        let a = case.run();
        assert_eq!((a.approved, a.deleted_windows), (5, 5));
        assert!(a.mass_approved);
        let held: Vec<&str> = a.held.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(held, ["f5", "f6", "f7", "f8", "f9"]);
        // Two more are within the limit: applied.
        for i in 7..10 {
            case.wsl.files.insert(format!("f{i}"), v(1));
        }
        let a = case.run();
        assert_eq!((a.approved, a.deleted_windows), (5, 7));
        assert!(a.held.is_empty());
        // An approval for the other side exempts nothing here.
        let other: Approved = approved
            .into_iter()
            .map(|((_, p), [w, l])| ((Side::Wsl, p), [w, l]))
            .collect();
        case.approved = Some(other);
        let a = case.run();
        assert_eq!(a.approved, 0);
        assert!(!a.mass_approved, "nothing applied because of the approval");
    }

    #[test]
    fn mass_approved_records_the_decision_not_the_option() {
        let base = tree(&[("a", 1), ("b", 1), ("c", 1), ("d", 1)], &[]);
        let mut case = Case::new(Some(&base), base.clone(), tree(&[("c", 1), ("d", 1)], &[]));
        case.mass = MassDelete {
            count: 2,
            fraction: 0.0,
        };
        case.allow = true;
        // Two deletions: within the limit, approval not needed.
        let a = case.run();
        assert_eq!(a.deleted_windows, 2);
        assert!(!a.mass_approved);
        // Three: past it, applied because of the option.
        case.wsl.files.remove("c");
        let a = case.run();
        assert_eq!(a.deleted_windows, 3);
        assert!(a.mass_approved);
        // Without the option they are held, and nothing is approved.
        case.allow = false;
        let a = case.run();
        assert_eq!((a.deleted_windows, a.held.len()), (0, 3));
        assert!(!a.mass_approved);
        // A first sync deletes nothing.
        let mut first = Case::new(None, base.clone(), tree(&[], &[]));
        first.allow = true;
        assert!(!first.run().mass_approved);
    }

    #[test]
    fn one_way_directions_queue_the_other_side() {
        let base = tree(&[("a", 1), ("b", 1)], &[]);
        // Windows edited a, WSL deleted b.
        let mut case = Case::new(
            Some(&base),
            tree(&[("a", 2), ("b", 1)], &[]),
            tree(&[("a", 1)], &[]),
        );
        case.direction = Direction::ToWsl;
        let a = case.run();
        assert_eq!(paths(&a.push), ["a"]);
        assert!(a.displace_windows.is_empty() && a.pull.is_empty());
        let next = case.next(&a);
        assert_eq!(next.files["a"], v(2));
        assert_eq!(next.files["b"], v(1), "queued deletion keeps its entry");

        case.direction = Direction::ToWindows;
        let a = case.run();
        assert_eq!(displaced(&a.displace_windows), [("b", Store::Trash)]);
        assert!(a.push.is_empty() && a.displace_wsl.is_empty());
        let next = case.next(&a);
        assert_eq!(next.files["a"], v(1), "queued edit keeps its entry");
        assert!(!next.files.contains_key("b"));
    }

    #[test]
    fn queued_changes_are_listed_and_neither_writes_nothing() {
        let base = tree(&[("a", 1), ("b", 1)], &[]);
        // Windows edited a and created d/c; WSL deleted b.
        let mut case = Case::new(
            Some(&base),
            tree(&[("a", 2), ("b", 1), ("d/c", 3)], &["d"]),
            tree(&[("a", 1)], &[]),
        );
        fn queued(a: &Actions) -> Vec<(Side, &str)> {
            a.queued.iter().map(|(s, p)| (*s, p.as_str())).collect()
        }
        assert!(case.run().queued.is_empty(), "two-way queues nothing");
        case.direction = Direction::ToWsl;
        assert_eq!(queued(&case.run()), [(Side::Windows, "b")]);
        case.direction = Direction::ToWindows;
        assert_eq!(
            queued(&case.run()),
            [(Side::Wsl, "a"), (Side::Wsl, "d"), (Side::Wsl, "d/c")]
        );
        case.direction = Direction::Neither;
        let a = case.run();
        assert!(a.is_empty(), "paused writes nothing: {a:?}");
        assert_eq!(
            queued(&a),
            [
                (Side::Windows, "b"),
                (Side::Wsl, "a"),
                (Side::Wsl, "d"),
                (Side::Wsl, "d/c")
            ]
        );
        assert_eq!(case.next(&a), agreed_of(&base), "everything stays queued");
    }

    #[test]
    fn direction_within() {
        use Direction::*;
        assert!(Neither.within(ToWsl) && ToWsl.within(Both) && Both.within(Both));
        assert!(!ToWsl.within(ToWindows) && !Both.within(ToWsl) && !ToWindows.within(Neither));
    }

    #[test]
    fn scope_limits_what_is_decided() {
        let base = tree(&[("in/a", 1), ("out/b", 1)], &[]);
        let mut case = Case::new(Some(&base), tree(&[("in/a", 2)], &["in"]), base.clone());
        let mut scope = Scope::default();
        scope.add_shallow("in");
        case.scope = Some(scope);
        let a = case.run();
        assert_eq!(paths(&a.push), ["in/a"]);
        assert!(a.displace_wsl.iter().all(|d| d.path == "in/a"));
        let next = case.next(&a);
        assert_eq!(next.files["in/a"], v(2));
        assert_eq!(next.files["out/b"], v(1), "outside the scope: untouched");
        assert!(next.dirs.contains("out"));
    }

    #[test]
    fn protected_paths_are_never_written_on_windows() {
        let base = tree(&[("jumelle.toml", 1), ("x", 1)], &[]);
        let mut case = Case::new(
            Some(&base),
            base.clone(),
            tree(&[("jumelle.toml", 2), ("sub/Jumelle.Toml", 2)], &[]),
        );
        case.protection = Protection::new(&["jumelle.toml"]).unwrap();
        let a = case.run();
        assert!(a.displace_windows.iter().all(|d| d.path == "x"));
        assert!(a.pull.is_empty());
        // Edited in WSL: the Windows version is restored there, the WSL one is kept. A
        // file WSL created at a protected path is only refused.
        assert_eq!(
            skips(&a),
            [
                ("jumelle.toml", Side::Wsl, SkipReason::Protected),
                ("sub/Jumelle.Toml", Side::Windows, SkipReason::Protected),
            ]
        );
        assert_eq!(
            displaced(&a.displace_wsl),
            [("jumelle.toml", Store::Conflicts)]
        );
        assert_eq!(a.push, [("jumelle.toml".to_owned(), v(1))]);
        assert_eq!(case.next(&a).files["jumelle.toml"], v(1));
        // WSL deletes it: Windows keeps it, and it is restored in WSL, reported once.
        let case2 = Case {
            wsl: tree(&[("x", 1)], &[]),
            ..case
        };
        let a = case2.run();
        assert!(a.displace_windows.is_empty() && a.displace_wsl.is_empty());
        assert_eq!(
            skips(&a),
            [("jumelle.toml", Side::Wsl, SkipReason::Protected)]
        );
        assert_eq!(a.push, [("jumelle.toml".to_owned(), v(1))]);
        assert_eq!(case2.next(&a).files["jumelle.toml"], v(1));
        // Deleted with its folder in WSL: the folder comes back for it.
        let base = tree(&[("sub/jumelle.toml", 1), ("sub/x", 1)], &[]);
        let mut case3 = Case::new(Some(&base), base.clone(), tree(&[], &[]));
        case3.protection = Protection::new(&["jumelle.toml"]).unwrap();
        let a = case3.run();
        assert_eq!(displaced(&a.displace_windows), [("sub/x", Store::Trash)]);
        assert_eq!(a.mkdir_wsl, ["sub"]);
        assert_eq!(paths(&a.push), ["sub/jumelle.toml"]);
        let next = case3.next(&a);
        assert!(next.dirs.contains("sub") && !next.files.contains_key("sub/x"));
        // Only towards Windows: nothing may be written in WSL, so it is only refused.
        case3.direction = Direction::ToWindows;
        let a = case3.run();
        assert!(a.push.is_empty() && a.mkdir_wsl.is_empty());
        assert_eq!(
            skips(&a),
            [("sub/jumelle.toml", Side::Windows, SkipReason::Protected)]
        );
        assert_eq!(case3.next(&a).files["sub/jumelle.toml"], v(1));
    }

    #[test]
    fn failed_actions_keep_their_entries() {
        let base = tree(&[("a", 1), ("b", 1)], &[]);
        let case = Case::new(Some(&base), tree(&[("a", 2), ("b", 2)], &[]), base.clone());
        let a = case.run();
        let failed: HashSet<String> = ["b".to_owned()].into();
        let next = next_agreed(case.inputs(&case.rules()).agreed.cloned(), &a, &failed);
        assert_eq!(next.files["a"], v(2));
        assert_eq!(next.files["b"], v(1));
    }

    #[test]
    fn without_agreed_state_it_behaves_like_plan() {
        let protection = Protection::new(&["jumelle.toml"]).unwrap();
        let cases = [
            (
                tree(&[("same", 1), ("conflict", 1), ("only-windows", 2)], &[]),
                tree(&[("same", 1), ("conflict", 2), ("dir/only-wsl", 3)], &[]),
            ),
            (tree(&[("shape", 1)], &[]), tree(&[("shape/child", 2)], &[])),
            (
                tree(&[("Readme.md", 1), ("docs/a", 1)], &[]),
                tree(&[("README.md", 1), ("Docs/b", 2)], &[]),
            ),
            (
                tree(&[], &[]),
                tree(&[("Case", 1), ("case", 2), ("X/a", 3), ("x/b", 4)], &[]),
            ),
            (
                tree(&[("jumelle.toml", 1)], &[]),
                tree(
                    &[("JUMELLE.toml", 2), ("sub/jumelle.toml", 2), ("ok", 1)],
                    &[],
                ),
            ),
        ];
        for direction in [Direction::Both, Direction::ToWsl, Direction::ToWindows] {
            for (w, l) in &cases {
                let mut case = Case::new(None, w.clone(), l.clone());
                case.direction = direction;
                case.protection = Protection::new(&["jumelle.toml"]).unwrap();
                let a = case.run();
                let p = plan(&w.files, &l.files, direction, &protection);
                assert_eq!(a.pull, p.pull);
                assert_eq!(a.push, p.push);
                assert_eq!(a.conflicts, p.conflicts);
                assert_eq!(a.skipped, p.skipped);
                assert!(a.displace_windows.is_empty() && a.displace_wsl.is_empty());
                assert!(a.rmdir_windows.is_empty() && a.rmdir_wsl.is_empty());
            }
        }
        // Plus empty folders, and still nothing deleted.
        let case = Case::new(None, tree(&[], &["e"]), tree(&[("f", 1)], &[]));
        let a = case.run();
        assert_eq!(a.mkdir_wsl, ["e"]);
        assert_eq!(paths(&a.pull), ["f"]);
    }
}
