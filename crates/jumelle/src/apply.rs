//! Applies the destructive and folder steps of a round on one side, in the order the
//! reconciliation requires (ADR 0011, 0012): displacements, then moves, then folder
//! removals (deepest first, only if empty), then folder creations (shallowest first). File copies come
//! after, through [`transfer`](crate::transfer). The controller runs it on the Windows
//! side, the peer on its own side; neither decides anything here.

use crate::{
    SkipReason,
    protocol::{DisplaceReply, MoveReply},
    reconcile::{Displace, Move, Store},
    scan::Stamp,
    store::{self, Bin, DisplaceError, Displaced, Meta, remove_empty_dir},
    transfer::Outcome,
    tree::{Tree, lock},
};
use std::{
    io,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::SystemTime,
};

/// The steps of one side, before its copies.
pub(crate) struct LocalPlan<'a> {
    pub displace: &'a [Displace],
    pub moves: &'a [Move],
    pub rmdir: &'a [String],
    pub mkdir: &'a [String],
}

impl LocalPlan<'_> {
    fn is_empty(&self) -> bool {
        self.displace.is_empty()
            && self.moves.is_empty()
            && self.rmdir.is_empty()
            && self.mkdir.is_empty()
    }
}

/// One outcome per step, in plan order. `None`: done.
#[derive(Debug, Default)]
pub(crate) struct Applied {
    pub displaced: Vec<DisplaceReply>,
    pub moved: Vec<MoveReply>,
    pub rmdir: Vec<Outcome>,
    pub mkdir: Vec<Outcome>,
}

/// Applies `plan` on `tree`. `stamp(path)` is the metadata this side's own scan of the
/// round recorded for a file (see `HashCache::stamp`); a file without one is not
/// displaced or moved. Displacements, then moves, run on up to `workers` threads.
pub(crate) fn apply(
    tree: &Tree,
    meta: &Meta,
    plan: &LocalPlan,
    stamp: &(dyn Fn(&str) -> Option<Stamp> + Sync),
    workers: usize,
    now: SystemTime,
) -> io::Result<Applied> {
    if plan.is_empty() {
        return Ok(Applied::default());
    }
    let displaced = if plan.displace.is_empty() {
        Vec::new()
    } else {
        let batch = meta.begin_batch(now)?;
        // Grouped by folder like moves: each is a rename out of its folder (into the
        // batch's copy of that folder).
        by_folder(
            plan.displace,
            |d| &d.path,
            workers,
            |d| displace_one(tree, meta, &batch, d, stamp),
        )
    };
    // Cached folder handles may name folders that just lost their content or that are
    // about to be removed: resolve everything again.
    tree.reset();
    let moved = by_folder(
        plan.moves,
        |m| &m.from,
        workers,
        |m| move_one(tree, m, stamp),
    );
    tree.reset();
    let rmdir = plan.rmdir.iter().map(|p| remove_one(tree, p)).collect();
    tree.reset();
    let mkdir = plan.mkdir.iter().map(|p| create_one(tree, p)).collect();
    Ok(Applied {
        displaced,
        moved,
        rmdir,
        mkdir,
    })
}

fn displace_one(
    tree: &Tree,
    meta: &Meta,
    batch: &crate::store::Batch,
    d: &Displace,
    stamp: &(dyn Fn(&str) -> Option<Stamp> + Sync),
) -> DisplaceReply {
    let Some(expected) = stamp(&d.path) else {
        return DisplaceReply::Failed(SkipReason::Changed, "not scanned in this round".into());
    };
    let bin = match d.store {
        Store::Trash => Bin::Trash,
        Store::Conflicts => Bin::Conflicts,
    };
    match meta.displace(batch, tree, &d.path, &expected, bin) {
        Ok(Displaced::Moved { to }) => DisplaceReply::Moved(to),
        Ok(Displaced::Unexpected { to }) => DisplaceReply::Unexpected(to),
        Err(DisplaceError::Gone) => DisplaceReply::Gone,
        Err(DisplaceError::Changed) => DisplaceReply::Failed(
            SkipReason::Changed,
            "changed since it was scanned; left in place".into(),
        ),
        Err(DisplaceError::InUse) => DisplaceReply::Failed(
            SkipReason::Io,
            "in use by another program; left in place".into(),
        ),
        // Not returned by a displacement (it picks another name in its batch).
        Err(DisplaceError::Exists) => {
            DisplaceReply::Failed(SkipReason::Exists, "the store name is taken".into())
        }
        Err(DisplaceError::Io(e)) => DisplaceReply::Failed(SkipReason::Io, e.to_string()),
    }
}

fn move_one(tree: &Tree, m: &Move, stamp: &(dyn Fn(&str) -> Option<Stamp> + Sync)) -> MoveReply {
    let Some(expected) = stamp(&m.from) else {
        return MoveReply::Failed(SkipReason::Changed, "not scanned in this round".into());
    };
    let failed =
        |reason, why: &str| MoveReply::Failed(reason, format!("not moved to {}: {why}", m.to));
    match store::move_file(tree, &m.from, &m.to, &expected) {
        Ok(store::Outcome::Moved) => MoveReply::Moved,
        Ok(store::Outcome::Unexpected) => MoveReply::Unexpected,
        Err(DisplaceError::Gone) => failed(SkipReason::Changed, "no longer exists"),
        Err(DisplaceError::Changed) => failed(
            SkipReason::Changed,
            "changed since it was scanned; left in place",
        ),
        Err(DisplaceError::InUse) => {
            failed(SkipReason::Io, "in use by another program; left in place")
        }
        Err(DisplaceError::Exists) => failed(
            SkipReason::Exists,
            "the destination appeared during the sync; left in place",
        ),
        Err(DisplaceError::Io(e)) => failed(SkipReason::Io, &e.to_string()),
    }
}

/// The detail of a folder removal that failed because the folder is not empty. Both sides
/// report it with [`SkipReason::Changed`]; the controller recognises it to release folders
/// that only hold content no scan syncs (`reconcile::released_folders`).
pub(crate) const NOT_EMPTY: &str =
    "the folder is not empty (new, excluded or unsyncable entries); left in place";

/// True if a folder removal failed only because the folder is not empty.
pub(crate) fn is_not_empty(outcome: &Outcome) -> bool {
    matches!(outcome, Some((SkipReason::Changed, detail)) if detail == NOT_EMPTY)
}

fn remove_one(tree: &Tree, path: &str) -> Outcome {
    match remove_empty_dir(tree, path) {
        Ok(()) => None,
        Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => {
            Some((SkipReason::Changed, NOT_EMPTY.into()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotADirectory => {
            Some((SkipReason::TypeConflict, e.to_string()))
        }
        Err(e) => Some((SkipReason::Io, e.to_string())),
    }
}

/// Creates the folder `path`. One that already exists with this exact spelling is a
/// success; the tree refuses another spelling and anything that is not a plain folder.
fn create_one(tree: &Tree, path: &str) -> Outcome {
    match tree.dir(path, true) {
        Ok(_) => None,
        Err(e) => Some((
            match e.kind() {
                io::ErrorKind::AlreadyExists => SkipReason::CaseCollision,
                io::ErrorKind::NotADirectory => SkipReason::TypeConflict,
                _ => SkipReason::Io,
            },
            e.to_string(),
        )),
    }
}

/// `f` applied to every item (a rename out of the folder of `path(item)`) on up to
/// `workers` threads, each thread taking all the items of one folder at a time; results
/// in item order. Renames out of (and into) the same folders from several threads at once
/// contend on those folders: measured on NTFS with 1 906 files in 245 folders, 6.5 s
/// interleaved on 8 threads, 2.0 s on one thread, 0.9 s grouped by folder on 8 threads.
fn by_folder<T: Sync, R: Send>(
    items: &[T],
    path: impl Fn(&T) -> &str,
    workers: usize,
    f: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    let mut slot: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (i, item) in items.iter().enumerate() {
        let parent = path(item).rsplit_once('/').map_or("", |(parent, _)| parent);
        let g = *slot.entry(parent).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[g].push(i);
    }
    let done = parallel(&groups, workers, |group| {
        group.iter().map(|&i| (i, f(&items[i]))).collect::<Vec<_>>()
    });
    let mut out: Vec<Option<R>> = (0..items.len()).map(|_| None).collect();
    for (i, r) in done.into_iter().flatten() {
        out[i] = Some(r);
    }
    out.into_iter().flatten().collect()
}

/// `f` applied to every item on up to `workers` threads; results in item order.
fn parallel<T: Sync, R: Send>(items: &[T], workers: usize, f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let results: Vec<Mutex<Option<R>>> = items.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let threads = workers.clamp(1, items.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let r = f(item);
                    *lock(&results[i]) = Some(r);
                }
            });
        }
    });
    results
        .into_iter()
        .map(|r| r.into_inner().unwrap_or_else(|e| e.into_inner()))
        .collect::<Option<Vec<R>>>()
        .unwrap_or_default()
}
