//! The metadata folder inside each root: tree identity, trash and conflicts stores.
//!
//! ```text
//! <root>/.jumelle/id                                  tree identity (32 hex digits)
//! <root>/.jumelle/trash/<batch>/<tree path>           versions a sync deleted or replaced
//! <root>/.jumelle/conflicts/<batch>/<tree path>       versions that lost a conflict or
//!                                                     changed under us
//! ```
//!
//! No version is destroyed (SPEC §3 I1, ADR 0011): a file that a sync deletes or replaces is
//! *moved* into a store on the same volume, never unlinked, and only if it is still the
//! version the side's own scan saw ([`Meta::displace`]). Pruning old trash batches
//! ([`Meta::prune_trash`]) is the only place in the design that unlinks files, and it never
//! leaves `.jumelle/trash`.
//!
//! Everything is reached through directory handles, one component at a time, without
//! following symbolic links, junctions or other reparse points: the Linux root is
//! untrusted, and so is whatever it put in its own `.jumelle/`.
//!
//! Platform code (handle-relative opens, rename through a handle, conditional checks) is
//! in `store/windows.rs` and `store/unix.rs`. With `store-dir` the Windows side keeps the
//! same layout outside its root, in `<store-dir>\<pair>\` (`store/external.rs`, ADR 0022);
//! with `wsl-store-dir` so does the WSL side (`store/placed.rs`, ADR 0027).

pub(crate) mod external;
pub(crate) mod placed;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(unix)]
use unix as imp;
#[cfg(windows)]
use windows as imp;

use crate::{
    Durability,
    publish::{Incoming, Publisher},
    scan::{MAX_PATH, Stamp},
    tree::{Kind, Tree, Unreadable, kind, lock, open_regular},
    wire::{invalid, random},
};
use cap_fs_ext::DirExt;
use cap_std::fs::Dir;
use jumelle_path::TreePath;
use std::{
    collections::HashMap,
    ffi::{OsStr, OsString},
    fmt,
    io::{self, Read},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

/// Name of the metadata folder at the top of each root. Protected by `jumelle-path`, so it
/// is never scanned, synced or watched.
pub(crate) const META_DIR: &str = ".jumelle";
/// Name of the tree identity file inside [`META_DIR`].
const ID_FILE: &str = "id";
/// Name of the root binding file of an external store (ADR 0022).
const BINDING_FILE: &str = "root";
/// Most alternative names tried when a displaced version's name is already taken in its
/// batch (the same path displaced twice in one round).
const MAX_NAME_TRIES: usize = 100;

/// One of the two stores of displaced versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Bin {
    /// Versions a sync deleted or replaced as expected. Pruned by age and size.
    Trash,
    /// Versions that lost a conflict or changed under us. Never pruned automatically.
    Conflicts,
}

impl Bin {
    /// The folder name of the store inside [`META_DIR`].
    pub fn dir_name(self) -> &'static str {
        match self {
            Bin::Trash => "trash",
            Bin::Conflicts => "conflicts",
        }
    }
}

/// The open metadata folder of one root. Cheap to share between threads: it only holds
/// directory handles.
pub(crate) struct Meta {
    /// `<root>/.jumelle`, or the pair's folder in `store-dir` (ADR 0022)
    dir: Arc<Dir>,
    /// How kept paths are reported: `None`, relative to the root (`.jumelle/...`); or the
    /// absolute path of an external store, under which they are shown as Windows paths.
    shown: Option<String>,
    /// `<root>/.jumelle/trash`
    trash: Arc<Dir>,
    /// `<root>/.jumelle/conflicts`
    conflicts: Arc<Dir>,
}

/// Where [`Meta::displace`] put a version. The path is relative to the root, starting with
/// `.jumelle/`, for the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Displaced {
    /// The expected version is now at `to`.
    Moved { to: String },
    /// Something was moved to `to`, but it is not (or no longer) the expected version: the
    /// file was swapped or written between the check and the rename (Linux only, where no
    /// share mode excludes writers). It stays where it is; count it as a conflict.
    Unexpected { to: String },
}

/// Why [`Meta::displace`] moved nothing. In every case the tree is left as it was.
#[derive(Debug)]
pub(crate) enum DisplaceError {
    /// The entry is not the expected version any more (other size, times or file id, or
    /// not a regular file). Left in place; the next round decides.
    Changed,
    /// Nothing at that path: there is nothing to preserve.
    Gone,
    /// Another program has the file open for writing or deletion, or without sharing
    /// deletion (Windows). Left in place.
    #[cfg_attr(not(windows), allow(dead_code))]
    InUse,
    /// The destination of a [`move_file`] exists (a move never replaces anything). Left
    /// in place.
    Exists,
    /// Any other failure.
    Io(io::Error),
}

impl From<io::Error> for DisplaceError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl fmt::Display for DisplaceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed => f.write_str("changed since it was scanned"),
            Self::Gone => f.write_str("no longer exists"),
            Self::InUse => f.write_str("in use by another program"),
            Self::Exists => f.write_str("the destination exists"),
            Self::Io(e) => e.fmt(f),
        }
    }
}

/// What the platform code did once the source was checked (also what [`move_file`]
/// returns).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The checked version was moved.
    Moved,
    /// Something was moved, but not (or no longer) the checked version: swapped or
    /// written between the check and the rename. Only on Linux, where no share mode
    /// excludes writers during the move. It stays where it was moved to.
    #[cfg_attr(windows, allow(dead_code))]
    Unexpected,
}

/// Trash batches younger than this are never deleted for size by [`Meta::prune_trash`]
/// (only for their age): a constant of the controller and of the peer alike, so the wire
/// protocol does not carry it.
pub(crate) const KEEP_RECENT: Duration = Duration::from_secs(24 * 3600);

/// What [`Meta::prune_trash`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PruneStats {
    /// Trash batches deleted.
    pub batches: usize,
    /// Bytes of regular files in the deleted batches.
    pub bytes: u64,
    /// Bytes of regular files left in the trash's batches.
    pub kept_bytes: u64,
    /// Batches that could not be deleted (or only partly); they are tried again next time.
    pub failed: usize,
}

/// One round's folder in each store, `<bin>/<batch>/`, created on its first displacement.
/// Shared by the worker threads of a round.
pub(crate) struct Batch {
    name: String,
    trash: Arc<Dir>,
    conflicts: Arc<Dir>,
    /// Folders already resolved inside the batch, by store and path (`""` is the batch).
    dirs: Mutex<HashMap<(Bin, String), Arc<Dir>>>,
}

impl Batch {
    /// The batch folder name, e.g. `20261214T153012Z-3fa9`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The folder `path` (`""` is the batch itself) inside this batch of `bin`, created as
    /// needed, never through a link.
    fn dir(&self, bin: Bin, path: &str) -> io::Result<Arc<Dir>> {
        if let Some(dir) = lock(&self.dirs).get(&(bin, path.to_owned())) {
            return Ok(dir.clone());
        }
        let (parent, name) = if path.is_empty() {
            let store = match bin {
                Bin::Trash => &self.trash,
                Bin::Conflicts => &self.conflicts,
            };
            (store.clone(), self.name.as_str())
        } else {
            let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
            (self.dir(bin, parent)?, name)
        };
        let dir = Arc::new(open_or_create_dir(&parent, name)?);
        lock(&self.dirs).insert((bin, path.to_owned()), dir.clone());
        Ok(dir)
    }
}

impl Meta {
    /// Opens `<root>/.jumelle` with its `trash/` and `conflicts/` folders, creating what is
    /// missing. Refuses a `.jumelle` (or store) that is a link, junction or other reparse
    /// point, or not a folder. On Windows the folder is marked hidden.
    pub fn open(tree: &Tree) -> io::Result<Self> {
        let root = tree.root();
        let dir = open_or_create_dir(root, META_DIR)?;
        #[cfg(windows)]
        {
            // Cosmetic: a folder that cannot be hidden is still a valid store.
            let _ = imp::hide(root, OsStr::new(META_DIR));
        }
        Self::from_dir(dir, None)
    }

    /// The metadata folder `dir` (already opened and checked), with its `trash/` and
    /// `conflicts/` folders created as needed. `shown`: see [`Meta::shown`].
    pub(crate) fn from_dir(dir: Dir, shown: Option<String>) -> io::Result<Self> {
        let trash = open_or_create_dir(&dir, Bin::Trash.dir_name())?;
        let conflicts = open_or_create_dir(&dir, Bin::Conflicts.dir_name())?;
        Ok(Self {
            dir: Arc::new(dir),
            shown,
            trash: Arc::new(trash),
            conflicts: Arc::new(conflicts),
        })
    }

    /// The root's tree identity, or `None` if `.jumelle/id` does not exist. The file holds
    /// 16 random bytes as 32 lowercase hex digits (and an optional line end); anything else,
    /// or an id that is a link or not a regular file, is an error.
    pub fn identity(&self) -> io::Result<Option<[u8; 16]>> {
        read_identity(&self.dir)
    }

    /// The tree identity of `tree` without creating anything (for a dry run): `None` if
    /// there is no `.jumelle` folder or no identity in it. Same checks as
    /// [`open`](Self::open) and [`identity`](Self::identity).
    pub fn peek_identity(tree: &Tree) -> io::Result<Option<[u8; 16]>> {
        match open_dir_checked(tree.root(), META_DIR) {
            Ok(dir) => read_identity(&dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Returns the root's tree identity, creating a random one if there is none. The file
    /// is written completely, then published without replacing anything: if another
    /// process created one meanwhile, that one is returned.
    pub fn create_identity(&self) -> io::Result<[u8; 16]> {
        if let Some(id) = self.identity()? {
            return Ok(id);
        }
        let id: [u8; 16] = random()?;
        let mut file = Incoming::begin(&self.dir, ID_FILE)?;
        file.write_all(format!("{}\n", hex(&id)).as_bytes())?;
        let published = Publisher::with_max_pending(Durability::Durable, 1)
            .commit(0, file)
            .pop()
            .map_or_else(
                || Err(io::Error::other("identity not published")),
                |(_, r)| r,
            );
        match published {
            Ok(()) => Ok(id),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => self
                .identity()?
                .ok_or_else(|| invalid(format!("{META_DIR}/{ID_FILE} disappeared"))),
            Err(e) => Err(e),
        }
    }

    /// Starts a batch named after `now` (UTC, to the second) plus 4 random hex digits. Its
    /// folders are created on first use, so a round that displaces nothing leaves nothing.
    pub fn begin_batch(&self, now: SystemTime) -> io::Result<Batch> {
        let suffix: [u8; 2] = random()?;
        Ok(Batch {
            name: format!("{}-{}", utc_stamp(now), hex(&suffix)),
            trash: self.trash.clone(),
            conflicts: self.conflicts.clone(),
            dirs: Mutex::default(),
        })
    }

    /// Moves the file at tree path `path` into `bin` of `batch`, at
    /// `.jumelle/<bin>/<batch>/<path>`, only if it is still the version described by
    /// `expected` (the stamp this side's scan recorded, see `HashCache::stamp`).
    ///
    /// * Windows: the file is opened relative to its parent's handle for `DELETE` with a
    ///   share mode that only allows readers (no writer, no other rename or deletion can
    ///   hold or get the file meanwhile), without following a reparse point; the stamp is
    ///   read from that handle and compared; the file is renamed through that same handle,
    ///   without replacing anything. A writer holding the file gives
    ///   [`DisplaceError::InUse`].
    /// * Linux: an `O_PATH | O_NOFOLLOW` descriptor is checked with `fstat`, the name is
    ///   moved with `renameat2(RENAME_NOREPLACE)`, then the moved entry is compared with
    ///   the descriptor. If it is another file (swapped in between) or the file was written
    ///   meanwhile, it stays in the store and the result is [`Displaced::Unexpected`].
    ///
    /// Nothing is ever deleted. If the name is taken in the batch (the same path displaced
    /// twice in one round), `<name>~1`, `<name>~2`... are used.
    pub fn displace(
        &self,
        batch: &Batch,
        tree: &Tree,
        path: &str,
        expected: &Stamp,
        bin: Bin,
    ) -> Result<Displaced, DisplaceError> {
        let p = TreePath::parse(path.as_bytes(), MAX_PATH)
            .map_err(|e| DisplaceError::Io(invalid(format!("{path:?}: {e}"))))?;
        let (parent, name) = p.split_parent();
        let dir = match tree.dir(parent, false) {
            Ok(dir) => dir,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                return Err(DisplaceError::Gone);
            }
            Err(e) => return Err(DisplaceError::Io(e)),
        };
        let dest = || batch.dir(bin, parent);
        let candidate = |n: usize| {
            if n == 0 {
                name.to_owned()
            } else {
                format!("{name}~{n}")
            }
        };
        let (outcome, leaf) = imp::displace(&dir, name, expected, &dest, &candidate)?;
        let to = kept_path(self.shown.as_deref(), bin, &batch.name, parent, &leaf);
        Ok(match outcome {
            Outcome::Moved => Displaced::Moved { to },
            Outcome::Unexpected => Displaced::Unexpected { to },
        })
    }

    /// Deletes trash batches older than `max_age`, then the oldest ones until the trash
    /// holds at most `max_bytes` of regular files. A batch less than [`KEEP_RECENT`] old
    /// (24 hours), or dated in the future (the clock was moved back), and the newest batch
    /// are only deleted for their age, never for size: a round that displaces many files
    /// (an agent rewriting a tree) cannot push the versions of the last day out of the
    /// trash, at the cost of a trash that may exceed `max_bytes` for a day. Entries whose
    /// name is not a batch name, and entries that are not folders, are left alone. The
    /// conflicts store is never touched.
    ///
    /// Deletion never follows a link: a link inside a batch is removed itself, its target
    /// is not visited.
    ///
    /// Drop the round's [`Batch`] first: it holds handles to its folders, and Windows does
    /// not delete a folder that is open. A batch that cannot be deleted is counted in
    /// [`PruneStats::failed`] and tried again next time.
    pub fn prune_trash(
        &self,
        now: SystemTime,
        max_age: Duration,
        max_bytes: u64,
    ) -> io::Result<PruneStats> {
        let mut batches = Vec::new();
        for entry in self.trash.entries()? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(time) = name.to_str().and_then(parse_batch_name) else {
                continue;
            };
            if kind(&entry.metadata()?) != Kind::Dir {
                continue;
            }
            // A batch that cannot be measured counts as empty; deleting it may still work.
            let bytes = tree_bytes(&self.trash, &name).unwrap_or(0);
            batches.push((time, name, bytes));
        }
        batches.sort();
        let mut stats = PruneStats::default();
        let mut total: u64 = batches.iter().map(|b| b.2).sum();
        let newest = batches.len().saturating_sub(1);
        for (i, (time, name, bytes)) in batches.iter().enumerate() {
            let age = now.duration_since(*time).ok();
            let expired = age.is_some_and(|age| age > max_age);
            let recent = age.is_none_or(|age| age < KEEP_RECENT);
            let over = total > max_bytes && i != newest && !recent;
            if !expired && !over {
                continue;
            }
            match remove_tree(&self.trash, name) {
                Ok(()) => {
                    stats.batches += 1;
                    stats.bytes += bytes;
                    total -= bytes;
                }
                Err(_) => stats.failed += 1,
            }
        }
        stats.kept_bytes = total;
        Ok(stats)
    }
}

/// Where a version displaced into `<bin>/<batch>/<parent>/<leaf>` is reported to be:
/// `.jumelle/<bin>/<batch>/<path>` relative to the root (`shown` is `None`), or, in an
/// external store at `shown`, the absolute Windows path `<shown>\<bin>\<batch>\<path>`
/// with backslashes (ADR 0022). The two never look alike: one is relative and starts with
/// `.jumelle/`, the other is absolute.
fn kept_path(shown: Option<&str>, bin: Bin, batch: &str, parent: &str, leaf: &str) -> String {
    let (base, sep) = match shown {
        None => (META_DIR, '/'),
        Some(base) => (base, '\\'),
    };
    let mut to = format!("{base}{sep}{}{sep}{batch}{sep}", bin.dir_name());
    for part in parent.split('/').filter(|p| !p.is_empty()) {
        to.push_str(part);
        to.push(sep);
    }
    to.push_str(leaf);
    to
}

/// Reads `id` in the metadata folder `dir`. See [`Meta::identity`].
fn read_identity(dir: &Dir) -> io::Result<Option<[u8; 16]>> {
    let file = match open_regular(dir, ID_FILE) {
        Ok(file) => file,
        Err(Unreadable::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(Unreadable::Io(e)) => return Err(e),
        Err(Unreadable::HardLink) => {
            return Err(invalid(format!(
                "{META_DIR}/{ID_FILE} has several hard links"
            )));
        }
        Err(Unreadable::Kind(k)) => {
            return Err(invalid(format!(
                "{META_DIR}/{ID_FILE} is not a regular file ({k:?})"
            )));
        }
    };
    let mut text = Vec::with_capacity(40);
    file.take(64).read_to_end(&mut text)?;
    parse_identity(&text)
        .map(Some)
        .ok_or_else(|| invalid(format!("{META_DIR}/{ID_FILE} is not a valid tree identity")))
}

/// Renames the file at tree path `from` to `to` (ADR 0012), only if it is still the
/// version described by `expected` (the stamp this side's scan recorded, see
/// `HashCache::stamp`), and only if nothing is at `to`: a move never replaces anything.
/// The folders above `to` are created as needed, through the tree (never through a link,
/// with the exact spelling on Windows).
///
/// The source is checked exactly as for [`Meta::displace`] (Windows: opened for `DELETE`
/// sharing only reading, stamp read from that handle, renamed through it with
/// `ReplaceIfExists = FALSE` relative to the destination folder's handle; Linux: `O_PATH |
/// O_NOFOLLOW` descriptor checked with `fstat`, `renameat2(RENAME_NOREPLACE)`, then the
/// moved entry compared with the descriptor: [`Outcome::Unexpected`] if it is not the
/// checked version). A case-only rename (same folder, `to` differs from `from` only by
/// letter case) works on Windows too.
///
/// Errors leave the tree as it was (except folders created above `to`): `Changed`, `Gone`
/// (no source), `InUse`, `Exists` (something at `to`), `Io`.
pub(crate) fn move_file(
    tree: &Tree,
    from: &str,
    to: &str,
    expected: &Stamp,
) -> Result<Outcome, DisplaceError> {
    let src = TreePath::parse(from.as_bytes(), MAX_PATH)
        .map_err(|e| DisplaceError::Io(invalid(format!("{from:?}: {e}"))))?;
    let dst = TreePath::parse(to.as_bytes(), MAX_PATH)
        .map_err(|e| DisplaceError::Io(invalid(format!("{to:?}: {e}"))))?;
    let (parent, name) = src.split_parent();
    let (to_parent, to_name) = dst.split_parent();
    let dir = match tree.dir(parent, false) {
        Ok(dir) => dir,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Err(DisplaceError::Gone);
        }
        Err(e) => return Err(DisplaceError::Io(e)),
    };
    let dest = || tree.dir(to_parent, true);
    imp::move_to(&dir, name, expected, &dest, to_name)
}

/// Removes the folder at tree path `path` if it is empty. Never recursive and never
/// through a link: a link, junction or file at `path` is an error and is left alone. A
/// folder that does not exist (or whose parent does not) is success.
pub(crate) fn remove_empty_dir(tree: &Tree, path: &str) -> io::Result<()> {
    let p = TreePath::parse(path.as_bytes(), MAX_PATH)
        .map_err(|e| invalid(format!("{path:?}: {e}")))?;
    let (parent, name) = p.split_parent();
    // Removing a subfolder first cached a handle on this folder; drop it, or Windows
    // refuses the removal with a sharing violation.
    tree.forget(path);
    let dir = match tree.dir(parent, false) {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    match imp::remove_empty_dir(&dir, OsStr::new(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

/// One version kept in a store, as [`list_kept`] finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Kept {
    pub bin: Bin,
    /// The batch folder name (see [`Meta::begin_batch`]).
    pub batch: String,
    /// The tree path the version had, as stored below its batch (a path displaced twice
    /// in one round has a `~N` suffix, see [`Meta::displace`]).
    pub path: String,
    pub size: u64,
}

/// Lists the regular files kept in both stores of `tree`, newest batch first, then by
/// path. With `prefix`, only the versions of that path or of paths below it. Nothing is
/// created: a root without a metadata folder has nothing kept. Links and other special
/// entries, entries outside a batch folder and names that are not valid tree paths are
/// left out. More than `limit` versions is an error (give a narrower prefix).
pub(crate) fn list_kept(tree: &Tree, prefix: Option<&str>, limit: usize) -> io::Result<Vec<Kept>> {
    let meta = match open_dir_checked(tree.root(), META_DIR) {
        Ok(dir) => Some(dir),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    list_kept_in(meta, prefix, limit)
}

/// [`list_kept`] in the metadata folder `meta` (`None`: there is none, nothing is kept).
pub(crate) fn list_kept_in(
    meta: Option<Dir>,
    prefix: Option<&str>,
    limit: usize,
) -> io::Result<Vec<Kept>> {
    let prefix = match prefix {
        Some(p) => Some(
            TreePath::parse(p.as_bytes(), MAX_PATH).map_err(|e| invalid(format!("{p:?}: {e}")))?,
        ),
        None => None,
    };
    let Some(meta) = meta.map(Arc::new) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for bin in [Bin::Trash, Bin::Conflicts] {
        let store = match open_dir_checked(&meta, bin.dir_name()) {
            Ok(dir) => Arc::new(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in store.entries()? {
            let entry = entry?;
            let Some(batch) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if parse_batch_name(&batch).is_none() || kind(&entry.metadata()?) != Kind::Dir {
                continue;
            }
            let Ok(batch_dir) = open_dir_checked(&store, &batch) else {
                continue;
            };
            let mut found = Vec::new();
            match &prefix {
                None => walk_kept(Arc::new(batch_dir), String::new(), limit, &mut found)?,
                Some(p) => kept_under(batch_dir, p.as_str(), limit, &mut found)?,
            }
            for (path, size) in found {
                if out.len() >= limit {
                    return Err(too_many(limit));
                }
                out.push(Kept {
                    bin,
                    batch: batch.clone(),
                    path,
                    size,
                });
            }
        }
    }
    out.sort_by(|a, b| b.batch.cmp(&a.batch).then_with(|| a.path.cmp(&b.path)));
    Ok(out)
}

fn too_many(limit: usize) -> io::Error {
    invalid(format!(
        "more than {limit} preserved versions: give a path to list fewer"
    ))
}

/// The versions at `path` or below it inside one batch folder.
fn kept_under(
    batch: Dir,
    path: &str,
    limit: usize,
    out: &mut Vec<(String, u64)>,
) -> io::Result<()> {
    let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
    let mut dir = batch;
    if !parent.is_empty() {
        for component in parent.split('/') {
            dir = match open_dir_checked(&dir, component) {
                Ok(d) => d,
                Err(_) => return Ok(()),
            };
        }
    }
    let m = match dir.symlink_metadata(name) {
        Ok(m) => m,
        Err(_) => return Ok(()),
    };
    match kind(&m) {
        Kind::File => out.push((path.to_owned(), m.len())),
        Kind::Dir => {
            if let Ok(sub) = open_dir_checked(&dir, name) {
                walk_kept(Arc::new(sub), path.to_owned(), limit, out)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Every regular file below `dir` (whose tree path is `rel`), without following links.
/// Iterative, like [`tree_bytes`].
fn walk_kept(
    dir: Arc<Dir>,
    rel: String,
    limit: usize,
    out: &mut Vec<(String, u64)>,
) -> io::Result<()> {
    let mut work = vec![(dir, rel)];
    while let Some((dir, rel)) = work.pop() {
        for entry in dir.entries()? {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let child = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if TreePath::parse(child.as_bytes(), MAX_PATH).is_err() {
                continue;
            }
            let m = entry.metadata()?;
            match kind(&m) {
                Kind::Dir => {
                    if let Ok(sub) = open_dir_checked(&dir, &name) {
                        work.push((Arc::new(sub), child));
                    }
                }
                Kind::File => {
                    if out.len() >= limit {
                        return Err(too_many(limit));
                    }
                    out.push((child, m.len()));
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Why [`restore_kept`] restored nothing. The tree is left as it was (except folders
/// created above the destination).
#[derive(Debug)]
pub(crate) enum RestoreError {
    /// No such version in the store.
    NotFound,
    /// Something else is at the destination; nothing is ever replaced.
    Exists,
    Io(io::Error),
}

impl From<io::Error> for RestoreError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// What [`restore_kept`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Restored {
    /// The version was copied to the destination: this many bytes.
    Copied(u64),
    /// The destination already holds a file with the same content: nothing to do.
    AlreadyThere,
}

/// Copies the version kept at `.jumelle/<bin>/<batch>/<path>` to the tree path `to`, with
/// the create-if-absent publication of incoming files: an existing destination is never
/// replaced ([`RestoreError::Exists`], or [`Restored::AlreadyThere`] if it holds the same
/// content). The kept version stays in its store. Every folder is opened one component
/// at a time without following links; the folders above `to` are created through the
/// tree (exact spelling on Windows).
pub(crate) fn restore_kept(
    tree: &Tree,
    bin: Bin,
    batch: &str,
    path: &str,
    to: &str,
    durability: Durability,
) -> Result<Restored, RestoreError> {
    let meta = match open_dir_checked(tree.root(), META_DIR) {
        Ok(dir) => Some(dir),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            None
        }
        Err(e) => return Err(RestoreError::Io(e)),
    };
    restore_kept_from(meta, tree, bin, batch, path, to, durability)
}

/// [`restore_kept`] from the metadata folder `meta` (`None`: there is none).
pub(crate) fn restore_kept_from(
    meta: Option<Dir>,
    tree: &Tree,
    bin: Bin,
    batch: &str,
    path: &str,
    to: &str,
    durability: Durability,
) -> Result<Restored, RestoreError> {
    if parse_batch_name(batch).is_none() {
        return Err(RestoreError::Io(invalid(format!(
            "{batch:?} is not a batch name"
        ))));
    }
    let src = TreePath::parse(path.as_bytes(), MAX_PATH)
        .map_err(|e| RestoreError::Io(invalid(format!("{path:?}: {e}"))))?;
    let dst = TreePath::parse(to.as_bytes(), MAX_PATH)
        .map_err(|e| RestoreError::Io(invalid(format!("{to:?}: {e}"))))?;
    let missing = |e: io::Error| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => RestoreError::NotFound,
        _ => RestoreError::Io(e),
    };
    let mut dir = meta.ok_or(RestoreError::NotFound)?;
    let (parent, name) = src.split_parent();
    let components = [bin.dir_name(), batch]
        .into_iter()
        .chain(parent.split('/').filter(|c| !c.is_empty()));
    for component in components {
        dir = open_dir_checked(&dir, component).map_err(missing)?;
    }
    let mut source = match open_regular(&dir, name) {
        Ok(file) => file,
        Err(Unreadable::Io(e)) => return Err(missing(e)),
        Err(Unreadable::HardLink) => {
            return Err(RestoreError::Io(invalid(
                "the kept file has several hard links",
            )));
        }
        Err(Unreadable::Kind(_)) => return Err(RestoreError::NotFound),
    };
    let (to_parent, to_name) = dst.split_parent();
    let target = tree.dir(to_parent, true)?;
    if exists(&target, to_name)? {
        return same_content(&dir, name, &target, to_name);
    }
    let mut incoming = Incoming::begin(&target, to_name)?;
    let mut buffer = vec![0; 256 << 10];
    let mut bytes = 0u64;
    loop {
        let n = source.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        incoming.write_all(&buffer[..n])?;
        bytes += n as u64;
    }
    let mut publisher = Publisher::with_max_pending(durability, 1);
    let mut published = publisher.commit(0, incoming);
    published.extend(publisher.flush());
    match published.pop().map(|(_, r)| r) {
        Some(Ok(())) => Ok(Restored::Copied(bytes)),
        // Created meanwhile: never replaced.
        Some(Err(e)) if e.kind() == io::ErrorKind::AlreadyExists => {
            same_content(&dir, name, &target, to_name)
        }
        Some(Err(e)) => Err(RestoreError::Io(e)),
        None => Err(RestoreError::Io(io::Error::other("not published"))),
    }
}

/// True if `name` exists in `dir` (whatever it is; a link is not followed).
fn exists(dir: &Dir, name: &str) -> io::Result<bool> {
    match dir.symlink_metadata(name) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// [`Restored::AlreadyThere`] if the destination is a regular file with the same content
/// as the kept one, [`RestoreError::Exists`] otherwise.
fn same_content(
    kept_dir: &Dir,
    kept: &str,
    dir: &Dir,
    name: &str,
) -> Result<Restored, RestoreError> {
    let hash = |dir: &Dir, name: &str| -> Option<blake3::Hash> {
        let file = open_regular(dir, name).ok()?;
        let mut hasher = blake3::Hasher::new();
        hasher.update_reader(file).ok()?;
        Some(hasher.finalize())
    };
    match (hash(kept_dir, kept), hash(dir, name)) {
        (Some(a), Some(b)) if a == b => Ok(Restored::AlreadyThere),
        _ => Err(RestoreError::Exists),
    }
}

/// Whether the entry described by `actual` is the version the scan recorded in
/// `expected`. Size and modification time always count; change time, creation time and
/// file id count when the scan knew them (0 means unknown, see [`Stamp`]).
fn same_version(expected: &Stamp, actual: &Stamp) -> bool {
    let known_equal = |e: i128, a: i128| e == 0 || e == a;
    expected.len == actual.len
        && expected.modified == actual.modified
        && known_equal(expected.changed, actual.changed)
        && known_equal(expected.created, actual.created)
        && (expected.file_id == 0 || expected.file_id == actual.file_id)
}

/// Opens the folder `name` of `parent` without following a link, and checks that the
/// handle is a plain folder (not a junction or other reparse point).
fn open_dir_checked(parent: &Dir, name: impl AsRef<Path>) -> io::Result<Dir> {
    let name = name.as_ref();
    let dir = parent.open_dir_nofollow(name)?;
    match kind(&dir.dir_metadata()?) {
        Kind::Dir => Ok(dir),
        Kind::Symlink => Err(invalid(format!("{} is a link or junction", name.display()))),
        _ => Err(invalid(format!("{} is not a folder", name.display()))),
    }
}

/// [`open_dir_checked`], creating the folder first if it is missing.
fn open_or_create_dir(parent: &Dir, name: &str) -> io::Result<Dir> {
    match open_dir_checked(parent, name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match parent.create_dir(name) {
                Ok(()) => {}
                // Another worker created it first.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            open_dir_checked(parent, name)
        }
        r => r,
    }
}

/// Bytes of regular files under the folder `name` of `parent`, without following links.
/// Folders are opened one at a time from a work list, so a deep or wide tree holds few
/// handles and no deep recursion.
fn tree_bytes(parent: &Arc<Dir>, name: &OsStr) -> io::Result<u64> {
    let mut total = 0u64;
    let mut work = vec![(parent.clone(), name.to_owned())];
    while let Some((parent, name)) = work.pop() {
        let dir = Arc::new(open_dir_checked(&parent, &name)?);
        for entry in dir.entries()? {
            let entry = entry?;
            let m = entry.metadata()?;
            match kind(&m) {
                Kind::Dir => work.push((dir.clone(), entry.file_name())),
                Kind::File => total = total.saturating_add(m.len()),
                _ => {}
            }
        }
    }
    Ok(total)
}

/// Deletes the folder `name` of `parent` and everything in it, without following links:
/// a link is deleted itself, and a folder is only entered through a handle checked to be
/// a plain folder. Iterative, like [`tree_bytes`].
fn remove_tree(parent: &Arc<Dir>, name: &OsStr) -> io::Result<()> {
    let mut work: Vec<(Arc<Dir>, OsString)> = vec![(parent.clone(), name.to_owned())];
    while let Some((parent, name)) = work.last().cloned() {
        let dir = match open_dir_checked(&parent, &name) {
            Ok(dir) => Arc::new(dir),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                work.pop();
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut subdirs = Vec::new();
        for entry in dir.entries()? {
            let entry = entry?;
            let child = entry.file_name();
            match kind(&entry.metadata()?) {
                Kind::Dir => subdirs.push((dir.clone(), child)),
                _ => match imp::remove_entry(&dir, &child, false) {
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                },
            }
        }
        if subdirs.is_empty() {
            drop(dir);
            match imp::remove_entry(&parent, &name, true) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                _ => {}
            }
            work.pop();
        } else {
            work.extend(subdirs);
        }
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Reads 32 lowercase hex digits, optionally followed by `\n` or `\r\n`.
fn parse_identity(text: &[u8]) -> Option<[u8; 16]> {
    let text = text
        .strip_suffix(b"\n")
        .map(|t| t.strip_suffix(b"\r").unwrap_or(t))
        .unwrap_or(text);
    if text.len() != 32 {
        return None;
    }
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let mut id = [0u8; 16];
    for (i, pair) in text.as_chunks::<2>().0.iter().enumerate() {
        id[i] = digit(pair[0])? << 4 | digit(pair[1])?;
    }
    Some(id)
}

/// Days since 1970-01-01 of a proleptic Gregorian date (H. Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The date of a day number from [`days_from_civil`].
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// `now` in UTC as `YYYYMMDDTHHMMSSZ`. Times before 1970 or after 9999 are clamped.
pub(crate) fn utc_stamp(now: SystemTime) -> String {
    const MAX_SECS: u64 = 253_402_300_799; // 9999-12-31T23:59:59Z
    let secs = now
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        .min(MAX_SECS) as i64;
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let rest = secs.rem_euclid(86_400);
    format!(
        "{year:04}{month:02}{day:02}T{:02}{:02}{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

/// The time of a batch name made by [`Meta::begin_batch`], or `None` if `name` is not one.
pub(crate) fn parse_batch_name(name: &str) -> Option<SystemTime> {
    let b = name.as_bytes();
    if b.len() != 21 || b[8] != b'T' || b[15] != b'Z' || b[16] != b'-' {
        return None;
    }
    if !b[17..]
        .iter()
        .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let digits = &b[range];
        if !digits.iter().all(u8::is_ascii_digit) {
            return None;
        }
        digits
            .iter()
            .try_fold(0i64, |n, d| Some(n * 10 + i64::from(d - b'0')))
    };
    let (year, month, day) = (num(0..4)?, num(4..6)?, num(6..8)?);
    let (hour, minute, second) = (num(9..11)?, num(11..13)?, num(13..15)?);
    if year < 1970 || !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    // Rejects days that do not exist (February 30th...).
    if day < 1 || civil_from_days(days) != (year, month, day) {
        return None;
    }
    let secs = u64::try_from(days * 86_400 + hour * 3600 + minute * 60 + second).ok()?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests;
