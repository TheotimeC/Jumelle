//! Pure steps of a round around [`reconcile`](crate::reconcile): what a scan could not
//! read is held at its agreed state, tree identities are checked, the peer's outcomes are
//! validated (the peer is untrusted), and the outcomes of both sides become the report and
//! the set of paths whose action did not complete. No I/O.

use crate::{
    Copied, Deleted, Moved, Resolved, Side, SkipReason, Skipped, SyncReport,
    apply::is_not_empty,
    protocol::{DisplaceOutcome, DisplaceReply, Failure, Identity, MoveOutcome, MoveReply},
    reconcile::{Actions, Agreed, Displace, Move, Store, released_folders},
    scan::{MAX_PATH, Manifest},
    state::{Saved, TreeId},
    store::{Bin, META_DIR},
    transfer::Outcome,
    tree::Version,
    wire::invalid,
};
use jumelle_path::TreePath;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    io,
};

/// What one side holds, as the reconciliation sees it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct View {
    pub files: Manifest,
    pub dirs: BTreeSet<String>,
}

/// Holds every path a scan skipped (and everything below it) at its agreed state, on
/// both sides: a file that could not be read (locked, too large, turned into a link...)
/// is not a deletion, and a change on the other side is not applied to it either. The
/// path is already reported with its reason, and nothing is written for it (SPEC §4.2,
/// "target blocked"). Without an agreed state the path is simply left out.
///
/// A skip at the root (`""`, an entry the root listing could not read) holds the whole
/// tree. A hostile peer can use this to stop its own sync, never to cause a write.
pub(crate) fn hold_unreadable<'a>(
    agreed: Option<&Agreed>,
    windows: &mut View,
    wsl: &mut View,
    skipped: impl Iterator<Item = &'a str>,
) {
    let empty = Agreed::default();
    let agreed = agreed.unwrap_or(&empty);
    let mut prefixes: Vec<&str> = skipped.map(|p| p.trim_end_matches('/')).collect();
    prefixes.sort_unstable();
    prefixes.dedup();
    for prefix in prefixes {
        for view in [&mut *windows, &mut *wsl] {
            hold(view, agreed, prefix);
        }
    }
}

fn hold(view: &mut View, agreed: &Agreed, prefix: &str) {
    if prefix.is_empty() {
        view.files = agreed.files.clone();
        view.dirs = agreed.dirs.clone();
        return;
    }
    let (low, high) = (format!("{prefix}/"), format!("{prefix}0"));
    view.files.remove(prefix);
    view.dirs.remove(prefix);
    let files: Vec<String> = view
        .files
        .range(low.clone()..high.clone())
        .map(|(k, _)| k.clone())
        .collect();
    for k in files {
        view.files.remove(&k);
    }
    let dirs: Vec<String> = view
        .dirs
        .range(low.clone()..high.clone())
        .cloned()
        .collect();
    for k in dirs {
        view.dirs.remove(&k);
    }
    if let Some(v) = agreed.files.get(prefix) {
        view.files.insert(prefix.to_owned(), *v);
    }
    if agreed.dirs.contains(prefix) {
        view.dirs.insert(prefix.to_owned());
    }
    let below: BTreeMap<String, Version> = agreed
        .files
        .range(low.clone()..high.clone())
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    view.files.extend(below);
    view.dirs.extend(agreed.dirs.range(low..high).cloned());
}

/// Checks both tree identities against the agreed state (SPEC I7, ADR 0011) and returns
/// the identities to record. Without an agreed state, any identity is accepted (they
/// were just created, except in a dry run, where they may be missing: `None`).
pub(crate) fn check_identity(
    saved: Option<&Saved>,
    windows: Option<TreeId>,
    windows_marker: &str,
    wsl: &Identity,
    wsl_marker: &str,
    dry_run: bool,
) -> io::Result<Option<(TreeId, TreeId)>> {
    let wsl = match wsl {
        Identity::Broken(why) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("WSL folder: {}", crate::printable(why)),
            ));
        }
        Identity::Missing => None,
        Identity::Present(id) | Identity::Hollow(id) => Some(*id),
    };
    let Some(saved) = saved else {
        return match (windows, wsl) {
            (Some(w), Some(l)) => Ok(Some((w, l))),
            _ if dry_run => Ok(None),
            _ => Err(io::Error::other("a tree identity could not be created")),
        };
    };
    for (side, now, recorded, marker) in [
        (Side::Windows, windows, saved.windows_id, windows_marker),
        (Side::Wsl, wsl, saved.wsl_id, wsl_marker),
    ] {
        let problem = match now {
            None => "is missing",
            Some(id) if id != recorded => "differs from the one recorded at the last sync",
            Some(_) => continue,
        };
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "the {side} folder's tree identity ({marker}) {problem}: the folder may \
                 have been emptied, replaced or re-created, so its missing files are not \
                 treated as deletions and nothing was changed. If this is intended, run again \
                 with --reset-state (that sync copies what each side lacks and deletes nothing)"
            ),
        ));
    }
    Ok(Some((saved.windows_id, saved.wsl_id)))
}

/// Checks the peer's displacement outcomes: exactly one per planned displacement, each
/// path kept inside the store the controller asked for.
pub(crate) fn peer_displaced(
    list: Vec<DisplaceOutcome>,
    planned: &[Displace],
) -> io::Result<Vec<DisplaceReply>> {
    let mut slots: Vec<Option<DisplaceReply>> = vec![None; planned.len()];
    for (index, reply) in list {
        let i = index as usize;
        let slot = slots
            .get_mut(i)
            .ok_or_else(|| invalid("peer reported an unknown displacement"))?;
        if slot.is_some() {
            return Err(invalid("peer reported a displacement twice"));
        }
        if let DisplaceReply::Moved(kept) | DisplaceReply::Unexpected(kept) = &reply
            && !kept_in_store(kept, planned[i].store)
        {
            return Err(invalid(format!(
                "peer kept {:?} outside its store",
                planned[i].path
            )));
        }
        *slot = Some(reply);
    }
    slots
        .into_iter()
        .map(|s| s.ok_or_else(|| invalid("peer left a displacement unreported")))
        .collect()
}

/// Checks the peer's move outcomes: exactly one per planned move.
pub(crate) fn peer_moved(list: Vec<MoveOutcome>, len: usize) -> io::Result<Vec<MoveReply>> {
    let mut slots: Vec<Option<MoveReply>> = vec![None; len];
    for (index, reply) in list {
        let slot = slots
            .get_mut(index as usize)
            .ok_or_else(|| invalid("peer reported an unknown move"))?;
        if slot.is_some() {
            return Err(invalid("peer reported a move twice"));
        }
        *slot = Some(reply);
    }
    slots
        .into_iter()
        .map(|s| s.ok_or_else(|| invalid("peer left a move unreported")))
        .collect()
}

/// True if `kept` is `.jumelle/<store>/<batch>/<valid tree path>`.
fn kept_in_store(kept: &str, store: Store) -> bool {
    let bin = match store {
        Store::Trash => Bin::Trash,
        Store::Conflicts => Bin::Conflicts,
    };
    let prefix = format!("{META_DIR}/{}/", bin.dir_name());
    kept.strip_prefix(&prefix).is_some_and(|rest| {
        rest.contains('/') && TreePath::parse(rest.as_bytes(), MAX_PATH + 64).is_ok()
    })
}

/// The peer's failure list as one outcome per operation of a list of `len`.
pub(crate) fn peer_failures(list: Vec<Failure>, len: usize) -> io::Result<Vec<Outcome>> {
    let mut outcomes = vec![None; len];
    for (index, reason, detail) in list {
        let slot = outcomes
            .get_mut(index as usize)
            .ok_or_else(|| invalid("peer reported an unknown operation"))?;
        *slot = Some((reason, detail));
    }
    Ok(outcomes)
}

/// What both sides did, one outcome per action of [`Actions`], indexed by side
/// (`[Windows, WSL]`).
pub(crate) struct Done {
    pub displaced: [Vec<DisplaceReply>; 2],
    pub moved: [Vec<MoveReply>; 2],
    pub rmdir: [Vec<Outcome>; 2],
    pub mkdir: [Vec<Outcome>; 2],
    /// Pulls (to Windows), then pushes (to WSL).
    pub copied: [Vec<Outcome>; 2],
}

const SIDES: [Side; 2] = [Side::Windows, Side::Wsl];

fn other(side: Side) -> Side {
    match side {
        Side::Windows => Side::Wsl,
        Side::Wsl => Side::Windows,
    }
}

/// Paths that end up holding something on each side (copies and folder creations).
fn written(actions: &Actions) -> [HashSet<&str>; 2] {
    let mut out = [HashSet::new(), HashSet::new()];
    out[0].extend(actions.pull.iter().map(|(p, _)| p.as_str()));
    out[0].extend(actions.mkdir_windows.iter().map(String::as_str));
    out[1].extend(actions.push.iter().map(|(p, _)| p.as_str()));
    out[1].extend(actions.mkdir_wsl.iter().map(String::as_str));
    out
}

fn by_side<T>(windows: T, wsl: T) -> [T; 2] {
    [windows, wsl]
}

/// Fills the report from what both sides did and collects every path whose own action
/// did not complete into `failed` (for [`next_agreed`](crate::reconcile::next_agreed)).
/// `failed` must not hold the scan skips yet: a folder is released only if no action
/// below it failed, while a skipped entry below it is exactly what keeps it non-empty.
pub(crate) fn settle(
    actions: &Actions,
    done: &Done,
    report: &mut SyncReport,
    failed: &mut HashSet<String>,
) {
    let written = written(actions);
    let displace = by_side(&actions.displace_windows, &actions.displace_wsl);
    let moves = by_side(&actions.move_windows, &actions.move_wsl);
    let rmdir = by_side(&actions.rmdir_windows, &actions.rmdir_wsl);
    let mkdir = by_side(&actions.mkdir_windows, &actions.mkdir_wsl);
    let copies = by_side(&actions.pull, &actions.push);
    let mut moved_aside: HashSet<&str> = HashSet::new();
    // Per side: indices in `rmdir` of the removals that failed because the folder is not
    // empty.
    let mut not_empty: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    for (s, side) in SIDES.into_iter().enumerate() {
        // A path whose displacement failed is reported once, not again for the copy or
        // folder creation that then could not happen.
        let mut blocked: HashSet<&str> = HashSet::new();
        for (d, reply) in displace[s].iter().zip(&done.displaced[s]) {
            let (kept, unexpected) = match reply {
                DisplaceReply::Moved(kept) => (kept, false),
                DisplaceReply::Unexpected(kept) => (kept, true),
                DisplaceReply::Gone => continue,
                DisplaceReply::Failed(reason, detail) => {
                    failed.insert(d.path.clone());
                    blocked.insert(&d.path);
                    report
                        .skipped
                        .push(Skipped::new(&d.path, side, *reason, detail.clone()));
                    continue;
                }
            };
            if unexpected {
                // Preserved, but not the version planned for: let the next round decide.
                failed.insert(d.path.clone());
            }
            if d.store == Store::Conflicts || unexpected {
                moved_aside.insert(&d.path);
            }
            record_kept(report, d, side, kept.clone(), &written[s], unexpected);
        }
        for (m, reply) in moves[s].iter().zip(&done.moved[s]) {
            let (path, reason, detail) = match reply {
                MoveReply::Moved => {
                    report.moved.push(moved(m, side));
                    continue;
                }
                // Preserved at the destination, but not the version planned for.
                MoveReply::Unexpected => (
                    &m.to,
                    SkipReason::Changed,
                    format!(
                        "moved from {} but changed meanwhile; the next sync decides",
                        m.from
                    ),
                ),
                MoveReply::Failed(reason, detail) => (&m.from, *reason, detail.clone()),
            };
            // Both halves keep their previous agreed state: the next round decides
            // again from what it finds (a deletion and a copy, or a move again).
            failed.insert(m.from.clone());
            failed.insert(m.to.clone());
            report
                .skipped
                .push(Skipped::new(path, side, reason, detail));
        }
        for (i, (path, outcome)) in rmdir[s].iter().zip(&done.rmdir[s]).enumerate() {
            if is_not_empty(outcome) {
                // Decided once every other failure of the round is known.
                not_empty[s].push(i);
            } else {
                fail(report, failed, &blocked, path, side, outcome);
            }
        }
        for (path, outcome) in mkdir[s].iter().zip(&done.mkdir[s]) {
            if outcome.is_some() {
                failed.insert(path.clone());
            }
        }
        for ((path, v), outcome) in copies[s].iter().zip(&done.copied[s]) {
            match outcome {
                None => report.copied.push(Copied {
                    path: path.clone(),
                    to: side,
                    bytes: v.len,
                }),
                Some(_) => fail(report, failed, &blocked, path, side, outcome),
            }
        }
        // A folder that could not be created is reported only if nothing below it is:
        // the files that could not be copied into it already say why, one line each.
        for (path, outcome) in mkdir[s].iter().zip(&done.mkdir[s]) {
            let below = format!("{path}/");
            let explained = report
                .skipped
                .iter()
                .any(|k| k.side == side && k.path.starts_with(&below));
            if let (Some((reason, detail)), false) =
                (outcome, explained || blocked.contains(path.as_str()))
            {
                report
                    .skipped
                    .push(Skipped::new(path, side, *reason, detail.clone()));
            }
        }
    }
    // Folders that are not empty only because of content no scan syncs are kept on their
    // side and released from the agreed state, reported this once (ADR 0011, as built).
    for (s, side) in SIDES.into_iter().enumerate() {
        let released = released_folders(rmdir[s], |i| not_empty[s].contains(&i), failed);
        for &i in &not_empty[s] {
            let path = &rmdir[s][i];
            if released.contains(&i) {
                report
                    .skipped
                    .push(Skipped::new(path, side, SkipReason::Changed, KEPT_FOLDER));
            } else {
                fail(
                    report,
                    failed,
                    &HashSet::new(),
                    path,
                    side,
                    &done.rmdir[s][i],
                );
            }
        }
    }
    finish(actions, report, &moved_aside);
}

/// How a released folder (see `reconcile::released_folders`) is reported.
pub(crate) const KEPT_FOLDER: &str = "kept: it still holds entries that are not synced     (excluded, unsyncable or new), so it is no longer treated as deleted; the next sync     creates it again on the other side";

fn moved(m: &Move, side: Side) -> Moved {
    Moved {
        from: m.from.clone(),
        to: m.to.clone(),
        side,
    }
}

fn fail(
    report: &mut SyncReport,
    failed: &mut HashSet<String>,
    blocked: &HashSet<&str>,
    path: &str,
    side: Side,
    outcome: &Outcome,
) {
    if let Some((reason, detail)) = outcome {
        failed.insert(path.to_owned());
        if !blocked.contains(path) {
            report
                .skipped
                .push(Skipped::new(path, side, *reason, detail.clone()));
        }
    }
}

/// A displaced version: a deletion if nothing is written at its path on that side, a
/// resolved conflict if it went to the conflicts store (or was not the version planned
/// for), otherwise an edit from the other side (its old version is in the trash).
fn record_kept(
    report: &mut SyncReport,
    d: &Displace,
    side: Side,
    kept: String,
    written: &HashSet<&str>,
    unexpected: bool,
) {
    if !written.contains(d.path.as_str()) {
        report.deleted.push(Deleted {
            path: d.path.clone(),
            side,
            kept,
        });
    } else if d.store == Store::Conflicts || unexpected {
        report.resolved.push(Resolved {
            path: d.path.clone(),
            winner: other(side),
            kept,
        });
    }
}

/// What a dry run would do, in the report.
pub(crate) fn planned(actions: &Actions, report: &mut SyncReport) {
    let written = written(actions);
    let displace = by_side(&actions.displace_windows, &actions.displace_wsl);
    let mut moved_aside: HashSet<&str> = HashSet::new();
    for (s, side) in SIDES.into_iter().enumerate() {
        for d in displace[s] {
            if d.store == Store::Conflicts {
                moved_aside.insert(&d.path);
            }
            record_kept(report, d, side, String::new(), &written[s], false);
        }
    }
    for (side, list) in [
        (Side::Windows, &actions.move_windows),
        (Side::Wsl, &actions.move_wsl),
    ] {
        report.moved.extend(list.iter().map(|m| moved(m, side)));
    }
    for (path, v) in &actions.pull {
        report.copied.push(copied(path, Side::Windows, v));
    }
    for (path, v) in &actions.push {
        report.copied.push(copied(path, Side::Wsl, v));
    }
    report.planned_folders = actions.mkdir_windows.len()
        + actions.mkdir_wsl.len()
        + actions.rmdir_windows.len()
        + actions.rmdir_wsl.len();
    finish(actions, report, &moved_aside);
}

fn copied(path: &str, to: Side, v: &Version) -> Copied {
    Copied {
        path: path.to_owned(),
        to,
        bytes: v.len,
    }
}

/// Unresolved conflicts, counts and order.
fn finish(actions: &Actions, report: &mut SyncReport, moved_aside: &HashSet<&str>) {
    report.conflicts = actions
        .conflicts
        .iter()
        .filter(|p| !moved_aside.contains(p.as_str()))
        .cloned()
        .collect();
    report.skipped.extend(actions.skipped.iter().cloned());
    report.to_windows = 0;
    report.to_wsl = 0;
    report.bytes_to_windows = 0;
    report.bytes_to_wsl = 0;
    for c in &report.copied {
        match c.to {
            Side::Windows => {
                report.to_windows += 1;
                report.bytes_to_windows += c.bytes;
            }
            Side::Wsl => {
                report.to_wsl += 1;
                report.bytes_to_wsl += c.bytes;
            }
        }
    }
    report.deleted_windows = report
        .deleted
        .iter()
        .filter(|d| d.side == Side::Windows)
        .count();
    report.deleted_wsl = report.deleted.len() - report.deleted_windows;
    report.moved_windows = report
        .moved
        .iter()
        .filter(|m| m.side == Side::Windows)
        .count();
    report.moved_wsl = report.moved.len() - report.moved_windows;
    report.moved.sort_by(|a, b| a.from.cmp(&b.from));
    report.copied.sort_by(|a, b| a.path.cmp(&b.path));
    report.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    report.deleted.sort_by(|a, b| a.path.cmp(&b.path));
    report.resolved.sort_by(|a, b| a.path.cmp(&b.path));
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

    fn view(files: &[(&str, u8)], dirs: &[&str]) -> View {
        View {
            files: files.iter().map(|(p, n)| (p.to_string(), v(*n))).collect(),
            dirs: dirs.iter().map(|d| d.to_string()).collect(),
        }
    }

    #[test]
    fn unreadable_paths_are_held_at_their_agreed_state_on_both_sides() {
        let agreed = Agreed {
            files: [
                ("locked", 1),
                ("d/a", 2),
                ("d/sub/b", 3),
                ("d0", 4),
                ("keep", 5),
            ]
            .iter()
            .map(|(p, n)| (p.to_string(), v(*n)))
            .collect(),
            dirs: ["d", "d/sub"].iter().map(|d| d.to_string()).collect(),
        };
        // Windows could not read `locked` nor list `d`; WSL changed both.
        let mut windows = view(&[("d0", 4), ("keep", 5)], &[]);
        let mut wsl = view(
            &[("locked", 9), ("d/new", 9), ("d0", 4), ("keep", 6)],
            &["d"],
        );
        hold_unreadable(
            Some(&agreed),
            &mut windows,
            &mut wsl,
            ["locked", "d/"].into_iter(),
        );
        let expected = view(
            &[
                ("locked", 1),
                ("d/a", 2),
                ("d/sub/b", 3),
                ("d0", 4),
                ("keep", 5),
            ],
            &["d", "d/sub"],
        );
        assert_eq!(windows, expected);
        let mut expected_wsl = expected.clone();
        expected_wsl.files.insert("keep".into(), v(6));
        assert_eq!(wsl, expected_wsl, "only the unreadable paths are held");

        // Without an agreed state the path is left out; a root skip holds everything.
        let mut a = view(&[("x", 1), ("y", 1)], &[]);
        let mut b = view(&[("x", 2)], &[]);
        hold_unreadable(None, &mut a, &mut b, ["x"].into_iter());
        assert_eq!((a.files.len(), b.files.len()), (1, 0));
        hold_unreadable(Some(&agreed), &mut a, &mut b, [""].into_iter());
        assert_eq!(a.files, agreed.files);
        assert_eq!(b.dirs, agreed.dirs);
    }

    #[test]
    fn identities_are_checked_against_the_agreed_state() {
        let saved = Saved {
            agreed: Agreed::default(),
            windows_id: [1; 16],
            wsl_id: [2; 16],
        };
        let ok = check_identity(
            Some(&saved),
            Some([1; 16]),
            ".jumelle/id",
            &Identity::Present([2; 16]),
            ".jumelle/id",
            false,
        );
        assert_eq!(ok.unwrap(), Some(([1; 16], [2; 16])));
        for (windows, wsl, side) in [
            (Some([1; 16]), Identity::Missing, "WSL"),
            (Some([1; 16]), Identity::Present([3; 16]), "WSL"),
            (None, Identity::Present([2; 16]), "Windows"),
            (Some([9; 16]), Identity::Present([2; 16]), "Windows"),
        ] {
            let e = check_identity(Some(&saved), windows, ".jumelle/id", &wsl, "marker", false)
                .unwrap_err();
            let text = e.to_string();
            assert!(text.contains(&format!("the {side} folder")), "{text}");
            assert!(text.contains("--reset-state"), "{text}");
        }
        let broken = Identity::Broken("a link\x1b[2J".into());
        let e = check_identity(None, Some([1; 16]), ".jumelle/id", &broken, "marker", false)
            .unwrap_err();
        assert!(!e.to_string().chars().any(char::is_control));
        assert_eq!(
            check_identity(
                None,
                Some([1; 16]),
                ".jumelle/id",
                &Identity::Present([5; 16]),
                ".jumelle/id",
                false
            )
            .unwrap(),
            Some(([1; 16], [5; 16]))
        );
        assert_eq!(
            check_identity(
                None,
                None,
                ".jumelle/id",
                &Identity::Missing,
                "marker",
                true
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn hostile_displacement_outcomes_are_refused() {
        let planned = vec![
            Displace {
                path: "a".into(),
                expected: v(1),
                store: Store::Trash,
            },
            Displace {
                path: "b".into(),
                expected: v(2),
                store: Store::Conflicts,
            },
        ];
        let good = || {
            vec![
                (
                    1,
                    DisplaceReply::Moved(".jumelle/conflicts/20261214T000000Z-abcd/b".into()),
                ),
                (0, DisplaceReply::Gone),
            ]
        };
        assert_eq!(peer_displaced(good(), &planned).unwrap().len(), 2);
        let mut twice = good();
        twice.push((0, DisplaceReply::Gone));
        let mut unknown = good();
        unknown.push((7, DisplaceReply::Gone));
        let mut missing = good();
        missing.pop();
        for (name, list) in [("twice", twice), ("unknown", unknown), ("missing", missing)] {
            assert!(peer_displaced(list, &planned).is_err(), "{name}");
        }
        for kept in [
            ".jumelle/trash/20261214T000000Z-abcd/b",
            ".jumelle/conflicts/../../etc/passwd",
            ".jumelle/conflicts/b",
            "b",
            ".jumelle/conflicts/x/\x1b[2J",
        ] {
            let list = vec![
                (0, DisplaceReply::Gone),
                (1, DisplaceReply::Unexpected(kept.into())),
            ];
            assert!(peer_displaced(list, &planned).is_err(), "{kept:?}");
        }
        assert!(peer_failures(vec![(3, SkipReason::Io, String::new())], 3).is_err());
    }

    #[test]
    fn outcomes_become_the_report_and_the_failed_paths() {
        let mut actions = Actions::default();
        actions.displace_windows = vec![Displace {
            path: "gone-on-wsl".into(),
            expected: v(1),
            store: Store::Trash,
        }];
        actions.displace_wsl = vec![
            Displace {
                path: "clash".into(),
                expected: v(2),
                store: Store::Conflicts,
            },
            Displace {
                path: "edited".into(),
                expected: v(3),
                store: Store::Trash,
            },
            Displace {
                path: "busy".into(),
                expected: v(4),
                store: Store::Trash,
            },
        ];
        actions.push = vec![
            ("clash".into(), v(5)),
            ("edited".into(), v(6)),
            ("busy".into(), v(7)),
        ];
        actions.conflicts = vec!["clash".into(), "frozen".into()];
        let done = Done {
            displaced: [
                vec![DisplaceReply::Moved(".jumelle/trash/B/gone-on-wsl".into())],
                vec![
                    DisplaceReply::Moved(".jumelle/conflicts/B/clash".into()),
                    DisplaceReply::Moved(".jumelle/trash/B/edited".into()),
                    DisplaceReply::Failed(SkipReason::Io, "in use".into()),
                ],
            ],
            moved: [vec![], vec![]],
            rmdir: [vec![], vec![]],
            mkdir: [vec![], vec![]],
            copied: [
                vec![],
                vec![None, None, Some((SkipReason::Exists, "exists".into()))],
            ],
        };
        let mut report = SyncReport::default();
        let mut failed = HashSet::new();
        settle(&actions, &done, &mut report, &mut failed);
        assert_eq!(failed, HashSet::from(["busy".to_owned()]));
        assert_eq!(report.conflicts, ["frozen"]);
        assert_eq!(report.deleted_windows, 1);
        assert_eq!(report.deleted[0].kept, ".jumelle/trash/B/gone-on-wsl");
        assert_eq!(report.resolved.len(), 1);
        assert_eq!(
            (report.resolved[0].path.as_str(), report.resolved[0].winner),
            ("clash", Side::Windows)
        );
        assert_eq!(report.to_wsl, 2);
        assert_eq!(report.skipped.len(), 1, "one line for the busy file");

        let mut dry = SyncReport::default();
        planned(&actions, &mut dry);
        assert_eq!(dry.to_wsl, 3);
        assert_eq!((dry.deleted.len(), dry.resolved.len()), (1, 1));
        assert_eq!(dry.conflicts, ["frozen"]);
    }
}
