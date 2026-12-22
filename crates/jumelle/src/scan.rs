//! Parallel tree scan with exclusions, per-entry skip reasons and a hash cache.
//!
//! On Windows a directory is listed in batches through its handle, with each entry's file id
//! and change time (see [`ntfs`]); elsewhere, or where the file system cannot do that, the
//! portable listing of `cap-std` is used.

#[cfg(windows)]
mod ntfs;

use crate::{
    SkipReason, Skipped,
    limits::{Pacer, Worker},
    options::Side,
    scope::{Scope, is_ignored},
    trace::trace,
    tree::{Kind, Tree, Unreadable, Version, kind, lock, open_regular},
    wire::{CHUNK, invalid},
};
use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, Metadata};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use jumelle_path::{PathError, TreePath};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::{self, Read},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

/// Maximum path length in bytes accepted from either side.
pub(crate) const MAX_PATH: usize = 4096;

pub(crate) type Manifest = BTreeMap<String, Version>;

pub(crate) struct ScanConfig {
    pub ignore: Option<Gitignore>,
    pub max_file_size: u64,
    pub max_entries: usize,
    pub workers: usize,
    /// Scan only these directories (a targeted round); `None` scans the whole tree.
    pub scope: Option<Scope>,
    /// The session's resource limits (ADR 0023): listing and hashing are calm work.
    pub pace: Option<Arc<Pacer>>,
}

/// Builds a case-insensitive gitignore matcher from patterns.
pub(crate) fn matcher(patterns: &[String]) -> io::Result<Option<Gitignore>> {
    if patterns.iter().all(|p| p.trim().is_empty()) {
        return Ok(None);
    }
    let mut builder = GitignoreBuilder::new("");
    builder
        .case_insensitive(true)
        .map_err(|e| invalid(e.to_string()))?;
    for line in patterns {
        builder
            .add_line(None, line)
            .map_err(|e| invalid(format!("invalid ignore pattern {line:?}: {e}")))?;
    }
    builder
        .build()
        .map(Some)
        .map_err(|e| invalid(e.to_string()))
}

pub(crate) struct ScanResult {
    pub files: Manifest,
    /// Every folder seen (the root `""` is not listed): in a full scan, every folder of
    /// the tree that was not excluded or skipped; in a targeted scan, the folders the scan
    /// started from, the folders listed in them, and every folder above a listed entry.
    /// This is the contract of [`SideView::dirs`](crate::reconcile::SideView).
    pub dirs: BTreeSet<String>,
    pub skipped: Vec<Skipped>,
    #[cfg_attr(not(test), allow(dead_code))]
    pub stats: ScanStats,
}

/// What a scan did, to tell a cache that works from one that does not.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ScanStats {
    /// Directories listed.
    pub dirs: usize,
    /// Directory queries sent to the kernel by the batched listing (0 when portable).
    pub queries: usize,
    /// Directories listed by the portable code because the batched listing was refused.
    pub fallback_dirs: usize,
    /// Entries seen.
    pub entries: usize,
    /// Files whose hash came from the cache.
    pub hits: usize,
    /// Files opened and hashed.
    pub hashed: usize,
}

/// Which directory listing a scan uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Listing {
    /// Batched on Windows, portable elsewhere.
    Auto,
    /// The portable listing, also on Windows.
    #[cfg_attr(not(test), allow(dead_code))]
    Portable,
}

/// Metadata that, when unchanged, lets a cached hash be reused. Every field is compared;
/// an unknown one is 0, so entries made by a listing that knows less never match one that
/// knows more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stamp {
    pub(crate) len: u64,
    pub(crate) modified: Option<SystemTime>,
    /// Last change of the file or of its metadata, in nanoseconds since the Unix epoch
    /// (ctime on Unix, ChangeTime on Windows). Users cannot set it. 0 if unknown.
    pub(crate) changed: i128,
    /// Creation time as Windows FILETIME ticks. 0 elsewhere.
    pub(crate) created: i128,
    /// Inode number on Unix, 128-bit file id on Windows. A file replaced by another with
    /// the same size and times (an editor's rename-over save) has another one. 0 if unknown.
    pub(crate) file_id: u128,
}

/// A time given as nanoseconds since the Unix epoch (negative before it).
pub(crate) fn time_from_ns(ns: i128) -> Option<SystemTime> {
    let magnitude = ns.unsigned_abs();
    let d = Duration::new(
        u64::try_from(magnitude / 1_000_000_000).ok()?,
        (magnitude % 1_000_000_000) as u32,
    );
    if ns >= 0 {
        SystemTime::UNIX_EPOCH.checked_add(d)
    } else {
        SystemTime::UNIX_EPOCH.checked_sub(d)
    }
}

impl Stamp {
    /// The later of the content and metadata change times, or `None` if either is unusable.
    fn newest(&self) -> Option<SystemTime> {
        let modified = self.modified?;
        if self.changed == 0 {
            return Some(modified);
        }
        // A change time that does not fit a SystemTime cannot be trusted either.
        time_from_ns(self.changed).map(|c| c.max(modified))
    }
}

/// Entry metadata, as one listing reports it.
struct Meta {
    kind: Kind,
    len: u64,
    stamp: Stamp,
}

struct Item {
    name: OsString,
    meta: io::Result<Meta>,
}

/// The stamp of an entry from its portable metadata (no change time or file id on Windows).
pub(crate) fn stamp(m: &Metadata) -> Stamp {
    #[cfg(unix)]
    let (changed, created, file_id) = {
        use cap_std::fs::MetadataExt;
        (
            i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
            0,
            u128::from(m.ino()),
        )
    };
    // The portable listing has neither the change time nor the file id of an entry.
    #[cfg(windows)]
    let (changed, created, file_id) = {
        use cap_std::fs::MetadataExt;
        (0, i128::from(m.creation_time()), 0)
    };
    Stamp {
        len: m.len(),
        modified: m.modified().ok().map(|t| t.into_std()),
        changed,
        created,
        file_id,
    }
}

/// Lists one directory with the portable code.
fn list_portable(dir: &Dir) -> io::Result<Vec<Result<Item, io::Error>>> {
    let mut items = Vec::new();
    for entry in dir.entries()? {
        items.push(entry.map(|entry| Item {
            name: entry.file_name(),
            meta: entry.metadata().map(|m| Meta {
                kind: kind(&m),
                len: m.len(),
                stamp: stamp(&m),
            }),
        }));
    }
    Ok(items)
}

/// Directory listings of one scan.
struct Lister {
    #[cfg(windows)]
    batched: Option<ntfs::Lister>,
    stats: ScanStats,
}

impl Lister {
    fn new(listing: Listing) -> Self {
        let _ = listing;
        Self {
            #[cfg(windows)]
            batched: (listing == Listing::Auto).then(ntfs::Lister::new),
            stats: ScanStats::default(),
        }
    }

    fn list(&mut self, dir: &Dir, is_root: bool) -> io::Result<Vec<Result<Item, io::Error>>> {
        self.stats.dirs += 1;
        #[cfg(windows)]
        if let Some(batched) = &mut self.batched {
            let listed = batched.list(dir);
            self.stats.queries = batched.queries;
            match listed {
                Ok(raw) => return Ok(raw.into_iter().map(|r| Ok(item(r))).collect()),
                Err(ntfs::ListError::Io(e)) => return Err(e),
                Err(ntfs::ListError::Unsupported) => {
                    // A root that cannot be listed this way will not be better inside.
                    if is_root {
                        self.batched = None;
                    }
                    self.stats.fallback_dirs += 1;
                }
            }
        }
        let _ = is_root;
        list_portable(dir)
    }
}

/// Converts a batched entry. Times are FILETIME ticks (100 ns since 1601).
#[cfg(windows)]
fn item(raw: ntfs::Raw) -> Item {
    /// Ticks between 1601-01-01 and the Unix epoch.
    const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;
    let since_epoch = |ticks: i64| i128::from(ticks) - UNIX_EPOCH_TICKS;
    let modified = (raw.modified > 0)
        .then(|| time_from_ns(since_epoch(raw.modified) * 100))
        .flatten();
    Item {
        name: raw.name,
        meta: Ok(Meta {
            kind: ntfs::kind_of(raw.attributes),
            len: raw.len,
            stamp: Stamp {
                len: raw.len,
                modified,
                changed: if raw.changed > 0 {
                    since_epoch(raw.changed) * 100
                } else {
                    0
                },
                created: i128::from(raw.created),
                file_id: raw.file_id,
            },
        }),
    }
}

/// Opens the directory `name` of `dir`, which a listing just showed. On Windows the handle
/// actually opened is checked: it must still be a plain directory, and the one that was
/// listed, not a junction or another directory swapped in since.
fn open_child(dir: &Dir, name: &str, listed: &Stamp) -> Result<Dir, (SkipReason, String)> {
    let child = dir
        .open_dir_nofollow(name)
        .map_err(|e| (SkipReason::Io, e.to_string()))?;
    #[cfg(windows)]
    {
        match child.dir_metadata().map(|m| kind(&m)) {
            Ok(Kind::Dir) => {}
            Ok(Kind::Placeholder) => return Err((SkipReason::Placeholder, String::new())),
            Ok(Kind::Symlink) => return Err((SkipReason::Symlink, String::new())),
            Ok(_) => return Err((SkipReason::Changed, "no longer a folder".into())),
            Err(e) => return Err((SkipReason::Io, e.to_string())),
        }
        if listed.file_id != 0
            && ntfs::handle_file_id(&child).is_some_and(|id| id != listed.file_id)
        {
            return Err((SkipReason::Changed, "replaced during the scan".into()));
        }
    }
    let _ = listed;
    Ok(child)
}

struct Cached {
    stamp: Stamp,
    version: Version,
    recorded: SystemTime,
}

/// Hash cache, kept by a [`Session`](crate::Session) between rounds and, when the options
/// name a cache folder, saved between runs (Windows side only).
#[derive(Default)]
pub(crate) struct HashCache {
    entries: BTreeMap<String, Cached>,
    /// Changed since it was loaded or saved.
    pub(crate) dirty: bool,
}

/// Start of a saved cache: name and format version.
///
/// Version 2 added the Windows file id, change time and creation time to the stamp. A saved
/// cache of another version is not read: every file is hashed again once.
const CACHE_MAGIC: &[u8; 8] = b"JUMLHC\x00\x02";
/// Bounds on what a saved cache may claim, so a damaged file cannot make us allocate
/// without limit.
const CACHE_MAX_ENTRIES: usize = 10_000_000;

/// Timestamps closer than this to the time an entry was recorded are not trusted:
/// a write in the same timestamp tick would not change the metadata ("racy git").
const RACY: Duration = Duration::from_secs(2);

impl HashCache {
    /// The stamp recorded for `path` by the last scan that saw it, i.e. the metadata of the
    /// version whose hash is cached. Used to displace a file only if it is still that
    /// version ([`crate::store`]). Entries outside the scope of a targeted scan keep the
    /// stamp of an earlier scan.
    pub(crate) fn stamp(&self, path: &str) -> Option<Stamp> {
        self.entries.get(path).map(|c| c.stamp)
    }

    /// Drops the entry of `path`, so its next scan hashes the file again. Used when the
    /// cached hash may be stale: the peer refused the copy as changed, or the path is a
    /// conflict.
    pub(crate) fn forget(&mut self, path: &str) {
        if self.entries.remove(path).is_some() {
            self.dirty = true;
        }
    }

    /// Makes the entry of `path` stale: a wrong hash that the racy rule trusts, as if
    /// the file had changed without its metadata changing.
    #[cfg(test)]
    pub(crate) fn make_stale(&mut self, path: &str) {
        let entry = self.entries.get_mut(path).expect("cached path");
        entry.version.hash = [7; 32];
        entry.recorded += Duration::from_secs(10);
    }

    /// Reads a cache written by [`save`](Self::save). It is only a cache: a missing,
    /// damaged or foreign file gives an empty one.
    pub(crate) fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| Self::decode(&bytes))
            .unwrap_or_default()
    }

    /// Writes the cache atomically (temporary file, then rename) and clears `dirty`.
    pub(crate) fn save(&mut self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        let written =
            std::fs::write(&temp, self.encode()).and_then(|()| std::fs::rename(&temp, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written?;
        self.dirty = false;
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        fn time(out: &mut Vec<u8>, t: Option<SystemTime>) {
            match t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()) {
                Some(d) => {
                    out.extend_from_slice(&d.as_secs().to_le_bytes());
                    out.extend_from_slice(&d.subsec_nanos().to_le_bytes());
                }
                None => {
                    out.extend_from_slice(&u64::MAX.to_le_bytes());
                    out.extend_from_slice(&u32::MAX.to_le_bytes());
                }
            }
        }
        let mut out = Vec::with_capacity(16 + self.entries.len() * 160);
        out.extend_from_slice(CACHE_MAGIC);
        out.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
        for (key, c) in &self.entries {
            out.extend_from_slice(&(key.len() as u32).to_le_bytes());
            out.extend_from_slice(key.as_bytes());
            out.extend_from_slice(&c.stamp.len.to_le_bytes());
            time(&mut out, c.stamp.modified);
            out.extend_from_slice(&c.stamp.changed.to_le_bytes());
            out.extend_from_slice(&c.stamp.created.to_le_bytes());
            out.extend_from_slice(&c.stamp.file_id.to_le_bytes());
            out.extend_from_slice(&c.version.len.to_le_bytes());
            out.extend_from_slice(&c.version.hash);
            time(&mut out, Some(c.recorded));
        }
        let checksum = *blake3::hash(&out).as_bytes();
        out.extend_from_slice(&checksum);
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        struct Cursor<'a>(&'a [u8]);
        impl<'a> Cursor<'a> {
            fn take(&mut self, n: usize) -> Option<&'a [u8]> {
                let (head, tail) = self.0.split_at_checked(n)?;
                self.0 = tail;
                Some(head)
            }
            fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
                self.take(N)?.try_into().ok()
            }
            fn time(&mut self) -> Option<Option<SystemTime>> {
                let secs = u64::from_le_bytes(self.array()?);
                let nanos = u32::from_le_bytes(self.array()?);
                if secs == u64::MAX && nanos == u32::MAX {
                    return Some(None);
                }
                let since = Duration::new(secs, nanos.min(999_999_999));
                Some(SystemTime::UNIX_EPOCH.checked_add(since))
            }
        }
        let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
        if blake3::hash(body).as_bytes() != checksum {
            return None;
        }
        let mut r = Cursor(body);
        if r.take(CACHE_MAGIC.len())? != CACHE_MAGIC {
            return None;
        }
        let count = usize::try_from(u64::from_le_bytes(r.array()?)).ok()?;
        if count > CACHE_MAX_ENTRIES {
            return None;
        }
        let mut entries = BTreeMap::new();
        for _ in 0..count {
            let key_len = u32::from_le_bytes(r.array()?) as usize;
            if key_len > MAX_PATH {
                return None;
            }
            let key = std::str::from_utf8(r.take(key_len)?).ok()?.to_owned();
            let stamp = Stamp {
                len: u64::from_le_bytes(r.array()?),
                modified: r.time()?,
                changed: i128::from_le_bytes(r.array()?),
                created: i128::from_le_bytes(r.array()?),
                file_id: u128::from_le_bytes(r.array()?),
            };
            let version = Version {
                len: u64::from_le_bytes(r.array()?),
                hash: r.array()?,
            };
            let recorded = r.time()??;
            entries.insert(
                key,
                Cached {
                    stamp,
                    version,
                    recorded,
                },
            );
        }
        r.0.is_empty().then_some(Self {
            entries,
            dirty: false,
        })
    }

    fn lookup(&self, key: &str, stamp: &Stamp) -> Option<Version> {
        let c = self.entries.get(key)?;
        // Racy rule: a write in the tick that followed the recording leaves the stamp as
        // it was. Content and metadata changes both count, because a tool can restore the
        // modification time of a file it rewrote, and cannot restore the change time.
        let newest = stamp.newest()?;
        (c.stamp == *stamp && newest + RACY < c.recorded).then_some(c.version)
    }
}

struct Candidate {
    key: String,
    dir: Arc<Dir>,
    name: String,
    stamp: Stamp,
}

/// Scans the whole tree. Only a failure to read the root, or too many entries, is an
/// error; every other problem becomes a [`Skipped`] entry.
pub(crate) fn scan(
    tree: &Tree,
    cfg: &ScanConfig,
    cache: &mut HashCache,
    side: Side,
) -> io::Result<ScanResult> {
    scan_with(tree, cfg, cache, side, Listing::Auto)
}

pub(crate) fn scan_with(
    tree: &Tree,
    cfg: &ScanConfig,
    cache: &mut HashCache,
    side: Side,
    listing: Listing,
) -> io::Result<ScanResult> {
    let started = SystemTime::now();
    let mut skipped = Vec::new();
    let mut candidates = Vec::new();
    let mut entries = 0usize;
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    let mut lister = Lister::new(listing);
    // `(prefix, directory, whether to descend into its sub-directories)`
    let mut stack: Vec<(String, Arc<Dir>, bool)> = Vec::new();
    let mut walker = Worker::new(cfg.pace.as_deref(), true);
    match &cfg.scope {
        None => stack.push((String::new(), tree.root().clone(), true)),
        Some(scope) => {
            for (path, recursive) in scope.items() {
                // A directory that is gone, is not a directory any more, is excluded
                // (or below an excluded one) simply has nothing to scan.
                let excluded = cfg
                    .ignore
                    .as_ref()
                    .is_some_and(|gi| is_ignored(gi, path, true));
                if excluded
                    || (!path.is_empty() && TreePath::parse(path.as_bytes(), MAX_PATH).is_err())
                {
                    continue;
                }
                match tree.dir(path, false) {
                    Ok(dir) => {
                        if !path.is_empty() {
                            dirs.insert(path.to_owned());
                        }
                        let prefix = if path.is_empty() {
                            String::new()
                        } else {
                            format!("{path}/")
                        };
                        stack.push((prefix, dir, recursive));
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) => {}
                    Err(e) => skipped.push(Skipped::new(path, side, SkipReason::Io, e.to_string())),
                }
            }
        }
    }
    while let Some((prefix, dir, recursive)) = stack.pop() {
        walker.tick();
        let listing = match lister.list(&dir, prefix.is_empty()) {
            Ok(listing) => listing,
            Err(e) if !prefix.is_empty() => {
                skipped.push(Skipped::new(
                    prefix.trim_end_matches('/'),
                    side,
                    SkipReason::Io,
                    e.to_string(),
                ));
                continue;
            }
            Err(e) => return Err(e),
        };
        for entry in listing {
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) => {
                    skipped.push(Skipped::new(
                        prefix.clone(),
                        side,
                        SkipReason::Io,
                        e.to_string(),
                    ));
                    continue;
                }
            };
            entries += 1;
            if entries > cfg.max_entries {
                return Err(invalid(format!(
                    "the {side} folder has more than {} entries; exclude large folders \
                     (node_modules/, target/...) or raise max_entries",
                    cfg.max_entries
                )));
            }
            let name = match entry.name.into_string() {
                Ok(name) => name,
                Err(raw) => {
                    skipped.push(Skipped::new(
                        format!("{prefix}{}", raw.to_string_lossy()),
                        side,
                        SkipReason::NonUtf8Name,
                        "",
                    ));
                    continue;
                }
            };
            let key = format!("{prefix}{name}");
            match TreePath::parse(key.as_bytes(), MAX_PATH) {
                Ok(_) => {}
                Err(PathError::Protected) => continue,
                Err(e) => {
                    skipped.push(Skipped::new(
                        key,
                        side,
                        SkipReason::InvalidName,
                        e.to_string(),
                    ));
                    continue;
                }
            }
            let meta = match entry.meta {
                Ok(meta) => meta,
                Err(e) => {
                    skipped.push(Skipped::new(key, side, SkipReason::Io, e.to_string()));
                    continue;
                }
            };
            let k = meta.kind;
            if let Some(gi) = &cfg.ignore
                && gi.matched(&key, k == Kind::Dir).is_ignore()
            {
                continue;
            }
            match k {
                Kind::Dir if !recursive => {
                    dirs.insert(key);
                }
                Kind::Dir => match open_child(&dir, &name, &meta.stamp) {
                    Ok(child) => {
                        stack.push((format!("{key}/"), Arc::new(child), true));
                        dirs.insert(key);
                    }
                    Err((reason, detail)) => skipped.push(Skipped::new(key, side, reason, detail)),
                },
                Kind::File if meta.len > cfg.max_file_size => skipped.push(Skipped::new(
                    key,
                    side,
                    SkipReason::TooLarge,
                    format!("{} bytes", meta.len),
                )),
                Kind::File => candidates.push(Candidate {
                    key,
                    dir: dir.clone(),
                    name,
                    stamp: meta.stamp,
                }),
                Kind::Symlink => skipped.push(Skipped::new(key, side, SkipReason::Symlink, "")),
                Kind::Placeholder => {
                    skipped.push(Skipped::new(key, side, SkipReason::Placeholder, ""))
                }
                Kind::Special => skipped.push(Skipped::new(key, side, SkipReason::Special, "")),
            }
        }
    }

    drop(walker);
    // Hash cache misses in parallel.
    let mut files = Manifest::new();
    let mut misses = Vec::new();
    let mut stats = lister.stats;
    stats.entries = entries;
    for c in candidates {
        match cache.lookup(&c.key, &c.stamp) {
            Some(v) => {
                files.insert(c.key, v);
            }
            None => misses.push(c),
        }
    }
    stats.hits = files.len();
    stats.hashed = misses.len();
    let results: Vec<Mutex<Option<Result<Version, Skipped>>>> =
        misses.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let workers = hashing_threads(cfg.workers).clamp(1, misses.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut buffer = vec![0u8; CHUNK];
                let mut worker = Worker::new(cfg.pace.as_deref(), true);
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(c) = misses.get(i) else { break };
                    let r = hash_file(c, cfg.max_file_size, &mut buffer, side, &mut worker);
                    *lock(&results[i]) = Some(r);
                }
            });
        }
    });
    let mut fresh = Vec::with_capacity(misses.len());
    for (c, r) in misses.into_iter().zip(results) {
        match r.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(Ok(v)) => {
                fresh.push((
                    c.key.clone(),
                    Cached {
                        stamp: c.stamp,
                        version: v,
                        recorded: started,
                    },
                ));
                files.insert(c.key, v);
            }
            Some(Err(s)) => skipped.push(s),
            None => {}
        }
    }
    // Keep hits, add misses, forget paths that disappeared (within the scanned scope: a
    // targeted scan says nothing about the rest of the tree, and does not go over it).
    let before = cache.entries.len();
    match &cfg.scope {
        None => cache.entries.retain(|k, _| files.contains_key(k)),
        Some(scope) => {
            let mut gone: Vec<String> = Vec::new();
            scope.covered(
                |s| cache.entries.range::<str, _>(s).map(|(k, _)| k),
                |k| {
                    if !files.contains_key(k) {
                        gone.push(k.to_owned());
                    }
                },
            );
            for k in gone {
                cache.entries.remove(&k);
            }
        }
    }
    cache.dirty |= !fresh.is_empty() || cache.entries.len() != before;
    cache.entries.extend(fresh);
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    add_ancestors(&mut dirs, files.keys());
    trace!(
        "scan",
        "{side}: {} entries in {} folders ({} kernel queries, {} listed portably), \
         {} cached hashes, {} files hashed",
        stats.entries,
        stats.dirs,
        stats.queries,
        stats.fallback_dirs,
        stats.hits,
        stats.hashed
    );
    Ok(ScanResult {
        files,
        dirs,
        skipped,
        stats,
    })
}

/// Adds to `dirs` every folder above an entry of `dirs` or of `files`.
pub(crate) fn add_ancestors<'a>(
    dirs: &mut BTreeSet<String>,
    files: impl Iterator<Item = &'a String>,
) {
    let mut missing: BTreeSet<String> = BTreeSet::new();
    let mut note = |path: &str, dirs: &BTreeSet<String>| {
        for (i, _) in path.match_indices('/') {
            let parent = &path[..i];
            if !dirs.contains(parent) && !missing.contains(parent) {
                missing.insert(parent.to_owned());
            }
        }
    };
    for path in files {
        note(path, dirs);
    }
    for path in dirs.iter() {
        note(path, dirs);
    }
    dirs.extend(missing);
}

/// Threads that hash cache misses. On Windows the first read of a file waits for the
/// antivirus to scan it, so threads mostly wait: more of them than cores keep the scanner
/// busy. A 10 000-file source tree Defender had not seen took 18.6-20.4 s to sync at 8
/// threads and 13.9-15.6 s at 32-64. Elsewhere hashing is CPU-bound.
fn hashing_threads(workers: usize) -> usize {
    if cfg!(windows) {
        workers.saturating_mul(4).min(32)
    } else {
        workers
    }
}

fn hash_file(
    c: &Candidate,
    max: u64,
    buffer: &mut [u8],
    side: Side,
    worker: &mut Worker<'_>,
) -> Result<Version, Skipped> {
    let skip = |reason, detail: String| Skipped::new(c.key.clone(), side, reason, detail);
    let mut file = match open_regular(&c.dir, &c.name) {
        Ok(f) => f,
        Err(Unreadable::HardLink) => return Err(skip(SkipReason::HardLink, String::new())),
        Err(Unreadable::Kind(Kind::Symlink)) => {
            return Err(skip(SkipReason::Symlink, String::new()));
        }
        Err(Unreadable::Kind(Kind::Placeholder)) => {
            return Err(skip(SkipReason::Placeholder, String::new()));
        }
        Err(Unreadable::Kind(_)) => return Err(skip(SkipReason::Special, String::new())),
        Err(Unreadable::Io(e)) => return Err(skip(SkipReason::Io, e.to_string())),
    };
    // The listing named a file; the handle just opened must be that very file, not one
    // renamed over it since.
    #[cfg(windows)]
    if c.stamp.file_id != 0 && ntfs::handle_file_id(&file).is_some_and(|id| id != c.stamp.file_id) {
        return Err(skip(SkipReason::Changed, "replaced during the scan".into()));
    }
    let mut hasher = blake3::Hasher::new();
    let mut len = 0u64;
    loop {
        match file.read(buffer) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buffer[..n]);
                len += n as u64;
                // A shared read handle (others may write, rename, delete): pacing here
                // holds nothing anyone waits for.
                worker.content(n as u64);
                worker.tick();
                if len > max {
                    return Err(skip(SkipReason::TooLarge, format!("more than {max} bytes")));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(skip(SkipReason::Io, e.to_string())),
        }
    }
    Ok(Version {
        len,
        hash: *hasher.finalize().as_bytes(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn cfg(patterns: &[&str]) -> ScanConfig {
        ScanConfig {
            ignore: matcher(&patterns.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap(),
            max_file_size: 1 << 20,
            max_entries: 1000,
            workers: 4,
            scope: None,
            pace: None,
        }
    }

    #[test]
    fn folders_are_listed_with_their_ancestors_and_the_metadata_folder_never() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        for dir in [
            "a/b/c",
            "a/empty",
            "skip/inner",
            ".jumelle/trash/x",
            "s/t/u",
        ] {
            fs::create_dir_all(root.join(dir))?;
        }
        fs::write(root.join("a/b/c/file"), b"x")?;
        fs::write(root.join(".jumelle/id"), b"x")?;
        fs::write(root.join("s/t/u/f"), b"x")?;
        let tree = Tree::open(root)?;
        let dirs = |r: &ScanResult| r.dirs.iter().cloned().collect::<Vec<_>>();
        let full = scan(
            &tree,
            &cfg(&["skip/"]),
            &mut HashCache::default(),
            Side::Wsl,
        )?;
        assert_eq!(
            dirs(&full),
            ["a", "a/b", "a/b/c", "a/empty", "s", "s/t", "s/t/u"]
        );
        assert!(full.skipped.is_empty(), "{:?}", full.skipped);

        // Targeted: the start folders, what they list, and every folder above them.
        let mut targeted = cfg(&[]);
        let mut scope = Scope::default();
        scope.add_shallow("a/b");
        scope.add_deep("s/t");
        targeted.scope = Some(scope);
        let r = scan(&tree, &targeted, &mut HashCache::default(), Side::Wsl)?;
        assert_eq!(dirs(&r), ["a", "a/b", "a/b/c", "s", "s/t", "s/t/u"]);
        assert_eq!(r.files.keys().collect::<Vec<_>>(), ["s/t/u/f"]);
        Ok(())
    }

    #[test]
    fn ignore_patterns_prune_and_negate() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = tmp.path();
        for d in ["node_modules/x", "src", "logs", "Build"] {
            fs::create_dir_all(p.join(d))?;
        }
        for f in [
            "node_modules/x/a.js",
            "src/main.rs",
            "src/debug.log",
            "logs/keep.log",
            "logs/drop.log",
            "Build/out.o",
            ".git",
        ] {
            fs::write(p.join(f), f)?;
        }
        let tree = Tree::open(p)?;
        let r = scan(
            &tree,
            &cfg(&["node_modules/", "*.log", "!keep.log", "/build"]),
            &mut HashCache::default(),
            Side::Windows,
        )?;
        let names: Vec<_> = r.files.keys().cloned().collect();
        assert_eq!(names, ["logs/keep.log", "src/main.rs"]);
        assert!(r.skipped.is_empty());
        Ok(())
    }

    #[test]
    fn too_large_and_entry_limit() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join("big"), vec![0u8; (1 << 20) + 1])?;
        fs::write(tmp.path().join("small"), b"x")?;
        let tree = Tree::open(tmp.path())?;
        let r = scan(&tree, &cfg(&[]), &mut HashCache::default(), Side::Wsl)?;
        assert_eq!(r.files.len(), 1);
        assert_eq!(r.skipped[0].reason, SkipReason::TooLarge);
        let mut tight = cfg(&[]);
        tight.max_entries = 1;
        assert!(scan(&tree, &tight, &mut HashCache::default(), Side::Wsl).is_err());
        Ok(())
    }

    #[test]
    fn cache_is_reused_only_for_old_unchanged_files() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("f");
        fs::write(&file, b"one")?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        let first = scan(&tree, &cfg(&[]), &mut cache, Side::Windows)?;
        // A same-size rewrite within the racy window must be detected.
        fs::write(&file, b"two")?;
        let second = scan(&tree, &cfg(&[]), &mut cache, Side::Windows)?;
        assert_ne!(first.files["f"], second.files["f"]);
        // An old entry with unchanged metadata is served from the cache, even if the
        // bytes were (illegitimately) altered behind its back.
        let entry = cache.entries.get_mut("f").unwrap();
        entry.recorded += Duration::from_secs(10);
        entry.version.hash = [9; 32];
        let third = scan(&tree, &cfg(&[]), &mut cache, Side::Windows)?;
        assert_eq!(third.files["f"].hash, [9; 32]);
        Ok(())
    }

    #[test]
    fn a_saved_cache_survives_a_new_process_with_its_racy_rule() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = tempfile::tempdir()?;
        let saved = store.path().join("sub").join("tree.hashcache");
        fs::write(tmp.path().join("old"), b"old")?;
        fs::write(tmp.path().join("new"), b"new")?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        scan(&tree, &cfg(&[]), &mut cache, Side::Windows)?;
        assert!(cache.dirty);
        // "old" was recorded long after its last write; "new" was not.
        cache.entries.get_mut("old").unwrap().recorded += Duration::from_secs(10);
        cache.entries.get_mut("old").unwrap().version.hash = [7; 32];
        cache.entries.get_mut("new").unwrap().version.hash = [7; 32];
        cache.save(&saved)?;
        assert!(!cache.dirty);

        let mut reloaded = HashCache::load(&saved);
        assert_eq!(reloaded.entries.len(), 2);
        let r = scan(&tree, &cfg(&[]), &mut reloaded, Side::Windows)?;
        assert_eq!(
            r.files["old"].hash, [7; 32],
            "trusted entry reused across runs"
        );
        assert_ne!(
            r.files["new"].hash, [7; 32],
            "racy entry re-hashed across runs"
        );
        assert!(reloaded.dirty);
        // Once every entry is trusted and nothing changed, a scan leaves the cache clean,
        // so an unchanged tree does not rewrite the cache file.
        for entry in reloaded.entries.values_mut() {
            entry.recorded += Duration::from_secs(10);
        }
        reloaded.dirty = false;
        scan(&tree, &cfg(&[]), &mut reloaded, Side::Windows)?;
        assert!(!reloaded.dirty);
        Ok(())
    }

    #[test]
    fn a_damaged_or_foreign_cache_file_is_an_empty_cache() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join("f"), b"data")?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        scan(&tree, &cfg(&[]), &mut cache, Side::Windows)?;
        let good = cache.encode();
        assert_eq!(HashCache::decode(&good).map(|c| c.entries.len()), Some(1));
        // Every truncation and every single-byte change is refused, never a panic.
        for cut in 0..good.len() {
            assert!(
                HashCache::decode(&good[..cut]).is_none(),
                "truncated at {cut}"
            );
        }
        for i in 0..good.len() {
            let mut bad = good.clone();
            bad[i] ^= 0x40;
            assert!(HashCache::decode(&bad).is_none(), "byte {i} flipped");
        }
        let path = tmp.path().join("cache");
        fs::write(&path, b"not a cache")?;
        assert!(HashCache::load(&path).entries.is_empty());
        assert!(
            HashCache::load(&tmp.path().join("missing"))
                .entries
                .is_empty()
        );
        Ok(())
    }

    /// Makes every cached entry trusted by the racy rule, as if the scan that recorded it
    /// had run long after the files were written. What is then left to invalidate an entry
    /// is the stamp alone.
    ///
    /// It also lets the clock move on: with the racy rule off, a change made in the same
    /// tick of the kernel's coarse clock as the first scan (Linux updates ctime once per
    /// tick, every 1 to 10 ms, and ext4 reuses a freed inode number at once) would leave the
    /// whole stamp unchanged. That case is exactly what the racy rule is for.
    fn trust(cache: &mut HashCache) {
        for entry in cache.entries.values_mut() {
            entry.recorded += Duration::from_secs(10);
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    fn long_ago() -> SystemTime {
        SystemTime::now() - Duration::from_secs(3600)
    }

    fn set_modified(path: &Path, t: SystemTime) -> io::Result<()> {
        fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_modified(t)
    }

    fn scan_cached(tree: &Tree, cache: &mut HashCache) -> io::Result<ScanResult> {
        scan(tree, &cfg(&[]), cache, Side::Windows)
    }

    #[test]
    fn an_unchanged_tree_is_served_from_the_cache_without_opening_files() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        for d in ["a", "a/b", "c"] {
            fs::create_dir_all(tmp.path().join(d))?;
        }
        for f in ["x", "a/y", "a/b/z", "c/w"] {
            fs::write(tmp.path().join(f), f)?;
            set_modified(&tmp.path().join(f), long_ago())?;
        }
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        let first = scan_cached(&tree, &mut cache)?;
        assert_eq!((first.stats.entries, first.stats.dirs), (7, 4));
        assert_eq!((first.stats.hits, first.stats.hashed), (0, 4));
        trust(&mut cache);
        cache.dirty = false;
        let second = scan_cached(&tree, &mut cache)?;
        assert_eq!(second.files, first.files);
        assert_eq!((second.stats.hits, second.stats.hashed), (4, 0));
        assert!(!cache.dirty, "nothing changed, nothing to save");
        #[cfg(windows)]
        assert!(
            second.stats.queries >= second.stats.dirs && second.stats.fallback_dirs == 0,
            "batched listing: {:?}",
            second.stats
        );
        Ok(())
    }

    #[test]
    fn a_same_size_rewrite_with_the_modification_time_restored_is_noticed() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("f");
        let then = long_ago();
        fs::write(&file, b"aaaa")?;
        set_modified(&file, then)?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        let first = scan_cached(&tree, &mut cache)?;
        trust(&mut cache);
        fs::write(&file, b"bbbb")?;
        set_modified(&file, then)?;
        let second = scan_cached(&tree, &mut cache)?;
        assert_ne!(first.files["f"], second.files["f"]);
        assert_eq!(second.files["f"].hash, *blake3::hash(b"bbbb").as_bytes());
        assert_eq!(second.stats.hashed, 1);
        Ok(())
    }

    #[test]
    fn a_file_renamed_over_another_is_noticed_even_with_the_same_size_and_times() -> io::Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("f");
        let then = long_ago();
        fs::write(&file, b"aaaa")?;
        set_modified(&file, then)?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        scan_cached(&tree, &mut cache)?;
        trust(&mut cache);
        // An editor's safe save: write a temporary file, then rename it over the original.
        let staged = tmp.path().join("f.tmp");
        fs::write(&staged, b"bbbb")?;
        set_modified(&staged, then)?;
        fs::rename(&staged, &file)?;
        let second = scan_cached(&tree, &mut cache)?;
        assert_eq!(second.files["f"].hash, *blake3::hash(b"bbbb").as_bytes());
        assert_eq!(second.stats.hashed, 1);
        Ok(())
    }

    #[test]
    fn a_file_deleted_and_recreated_at_once_is_noticed() -> io::Result<()> {
        // NTFS "tunnels" the creation time of a name that is recreated within seconds of
        // being deleted, so the new file looks as old as the previous one.
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("f");
        let then = long_ago();
        fs::write(&file, b"aaaa")?;
        set_modified(&file, then)?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        scan_cached(&tree, &mut cache)?;
        trust(&mut cache);
        fs::remove_file(&file)?;
        fs::write(&file, b"bbbb")?;
        set_modified(&file, then)?;
        let second = scan_cached(&tree, &mut cache)?;
        assert_eq!(second.files["f"].hash, *blake3::hash(b"bbbb").as_bytes());
        Ok(())
    }

    #[test]
    fn a_replaced_directory_is_rescanned_even_if_its_files_look_alike() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let then = long_ago();
        let make = |content: &[u8]| -> io::Result<()> {
            fs::create_dir(tmp.path().join("d"))?;
            fs::write(tmp.path().join("d/f"), content)?;
            set_modified(&tmp.path().join("d/f"), then)
        };
        make(b"aaaa")?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        scan_cached(&tree, &mut cache)?;
        trust(&mut cache);
        fs::remove_dir_all(tmp.path().join("d"))?;
        make(b"bbbb")?;
        let second = scan_cached(&tree, &mut cache)?;
        assert_eq!(second.files["d/f"].hash, *blake3::hash(b"bbbb").as_bytes());
        Ok(())
    }

    #[test]
    fn a_hard_link_added_after_caching_is_noticed() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("f");
        fs::write(&file, b"data")?;
        set_modified(&file, long_ago())?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        scan_cached(&tree, &mut cache)?;
        trust(&mut cache);
        fs::hard_link(&file, tmp.path().join("g"))?;
        let second = scan_cached(&tree, &mut cache)?;
        let skipped: Vec<_> = second
            .skipped
            .iter()
            .map(|s| (&*s.path, s.reason))
            .collect();
        assert_eq!(
            skipped,
            [("f", SkipReason::HardLink), ("g", SkipReason::HardLink)]
        );
        Ok(())
    }

    #[test]
    fn every_field_of_the_stamp_invalidates_an_entry() {
        let now = SystemTime::now();
        let base = Stamp {
            len: 4,
            modified: Some(now - Duration::from_secs(3600)),
            changed: 0,
            created: 5,
            file_id: 6,
        };
        let base = Stamp {
            changed: 1_000_000_000 * 1_700_000_000,
            ..base
        };
        let version = Version {
            len: 4,
            hash: [3; 32],
        };
        let mut cache = HashCache::default();
        cache.entries.insert(
            "f".into(),
            Cached {
                stamp: base,
                version,
                recorded: now,
            },
        );
        assert_eq!(cache.lookup("f", &base), Some(version));
        let variants = [
            Stamp { len: 5, ..base },
            Stamp {
                modified: base.modified.map(|t| t + Duration::from_secs(1)),
                ..base
            },
            Stamp {
                changed: base.changed + 1,
                ..base
            },
            Stamp { created: 6, ..base },
            Stamp { file_id: 7, ..base },
        ];
        for (i, v) in variants.iter().enumerate() {
            assert_eq!(cache.lookup("f", v), None, "variant {i}");
        }
        assert_eq!(cache.lookup("g", &base), None);
    }

    #[test]
    fn a_recent_change_time_is_racy_even_when_the_modification_time_is_old() {
        let recorded = SystemTime::now();
        let ns = |t: SystemTime| {
            let d = t.duration_since(SystemTime::UNIX_EPOCH).unwrap();
            d.as_nanos() as i128
        };
        let version = Version {
            len: 1,
            hash: [1; 32],
        };
        for (age, trusted) in [(1, false), (10, true)] {
            let stamp = Stamp {
                len: 1,
                modified: Some(recorded - Duration::from_secs(3600)),
                changed: ns(recorded - Duration::from_secs(age)),
                created: 0,
                file_id: 1,
            };
            let mut cache = HashCache::default();
            cache.entries.insert(
                "f".into(),
                Cached {
                    stamp,
                    version,
                    recorded,
                },
            );
            assert_eq!(cache.lookup("f", &stamp).is_some(), trusted, "age {age}s");
        }
    }

    #[test]
    fn a_saved_cache_of_another_version_is_an_empty_cache() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join("f"), b"data")?;
        let tree = Tree::open(tmp.path())?;
        let mut cache = HashCache::default();
        scan_cached(&tree, &mut cache)?;
        let mut bytes = cache.encode();
        assert!(HashCache::decode(&bytes).is_some());
        // The previous format, with a valid checksum: only the version differs.
        let body = bytes.len() - 32;
        bytes[CACHE_MAGIC.len() - 1] = 1;
        let checksum = *blake3::hash(&bytes[..body]).as_bytes();
        bytes[body..].copy_from_slice(&checksum);
        assert!(HashCache::decode(&bytes).is_none());
        Ok(())
    }

    #[cfg(windows)]
    mod windows {
        use super::*;

        fn junction(link: &Path, target: &Path) -> io::Result<()> {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .status()?;
            status
                .success()
                .then_some(())
                .ok_or_else(|| io::Error::other("mklink /J failed"))
        }

        #[test]
        fn the_batched_and_the_portable_listing_report_the_same_tree() -> io::Result<()> {
            let tmp = tempfile::tempdir()?;
            let p = tmp.path();
            for d in ["src/deep/er", "empty", "node_modules/x", ".git", "Docs"] {
                fs::create_dir_all(p.join(d))?;
            }
            for i in 0..300 {
                fs::write(p.join("src").join(format!("file-{i}.rs")), format!("{i}"))?;
            }
            for f in [
                "src/deep/er/leaf.txt",
                "top.txt",
                "node_modules/x/a.js",
                ".git/config",
                "Docs/readme.md",
                "né ü ñ.txt",
                "big.bin",
            ] {
                fs::write(p.join(f), f)?;
            }
            fs::write(p.join("big.bin"), vec![1u8; (1 << 20) + 1])?;
            junction(&p.join("junction"), &p.join("src"))?;
            fs::write(p.join("linked"), b"x")?;
            fs::hard_link(p.join("linked"), p.join("linked2"))?;
            let tree = Tree::open(p)?;
            let config = cfg(&["node_modules/"]);
            let run = |listing| -> io::Result<_> {
                let r = scan_with(
                    &tree,
                    &config,
                    &mut HashCache::default(),
                    Side::Windows,
                    listing,
                )?;
                let skipped: Vec<_> = r
                    .skipped
                    .iter()
                    .map(|s| (s.path.clone(), s.reason))
                    .collect();
                Ok((r.files, skipped, r.stats))
            };
            let (batched_files, batched_skipped, batched) = run(Listing::Auto)?;
            let (portable_files, portable_skipped, portable) = run(Listing::Portable)?;
            assert_eq!(batched_files, portable_files);
            assert_eq!(batched_skipped, portable_skipped);
            assert_eq!(batched.entries, portable.entries);
            assert_eq!(batched.dirs, portable.dirs);
            assert!(batched.queries >= batched.dirs && portable.queries == 0);
            assert_eq!(batched.fallback_dirs, 0);
            assert!(batched_files.contains_key("né ü ñ.txt"));
            assert!(!batched_files.keys().any(|k| k.starts_with(".git")));
            assert!(batched_skipped.contains(&("junction".into(), SkipReason::Symlink)));
            assert!(batched_skipped.contains(&("big.bin".into(), SkipReason::TooLarge)));
            Ok(())
        }

        #[test]
        fn an_entry_swapped_after_the_listing_is_refused_not_trusted() -> io::Result<()> {
            let tmp = tempfile::tempdir()?;
            fs::create_dir(tmp.path().join("d"))?;
            fs::write(tmp.path().join("f"), b"data")?;
            let tree = Tree::open(tmp.path())?;
            let Ok(mut listed) = ntfs::Lister::new().list(tree.root()) else {
                panic!("batched listing unavailable");
            };
            listed.sort_by(|a, b| a.name.cmp(&b.name));
            let (d, f) = (item(listed.remove(0)), item(listed.remove(0)));
            let (Ok(d), Ok(f)) = (d.meta, f.meta) else {
                panic!("entries listed without metadata");
            };
            // The listed ids are right...
            assert!(open_child(tree.root(), "d", &d.stamp).is_ok());
            let candidate = |stamp| Candidate {
                key: "f".into(),
                dir: tree.root().clone(),
                name: "f".into(),
                stamp,
            };
            let mut buffer = vec![0u8; CHUNK];
            assert!(
                hash_file(
                    &candidate(f.stamp),
                    1 << 20,
                    &mut buffer,
                    Side::Windows,
                    &mut Worker::none()
                )
                .is_ok()
            );
            // ...and a stale one means another file or folder is now behind the name.
            let stale = Stamp {
                file_id: f.stamp.file_id ^ 1,
                ..f.stamp
            };
            let refused = hash_file(
                &candidate(stale),
                1 << 20,
                &mut buffer,
                Side::Windows,
                &mut Worker::none(),
            );
            assert_eq!(refused.unwrap_err().reason, SkipReason::Changed);
            let stale = Stamp {
                file_id: d.stamp.file_id ^ 1,
                ..d.stamp
            };
            let refused = open_child(tree.root(), "d", &stale);
            assert_eq!(refused.unwrap_err().0, SkipReason::Changed);
            Ok(())
        }

        #[test]
        fn a_directory_turned_into_a_junction_after_the_listing_is_not_entered() -> io::Result<()> {
            let tmp = tempfile::tempdir()?;
            let outside = tempfile::tempdir()?;
            fs::write(outside.path().join("secret"), b"s")?;
            fs::create_dir(tmp.path().join("d"))?;
            let tree = Tree::open(tmp.path())?;
            let Ok(raw) = ntfs::Lister::new().list(tree.root()) else {
                panic!("batched listing unavailable");
            };
            let Ok(meta) = item(raw.into_iter().next().unwrap()).meta else {
                panic!("no metadata");
            };
            assert_eq!(meta.kind, Kind::Dir);
            // Between the listing and the open, the folder becomes a junction.
            fs::remove_dir(tmp.path().join("d"))?;
            junction(&tmp.path().join("d"), outside.path())?;
            let refused = open_child(tree.root(), "d", &meta.stamp);
            assert!(refused.is_err(), "a junction must not be entered");
            Ok(())
        }
    }

    /// Not a test: a benchmark of the two listings over a real tree.
    /// `JUMELLE_SCAN_BENCH_DIR=<folder> JUMELLE_SCAN_BENCH_ROUNDS=<n> cargo test --release
    /// -p jumelle --lib scan_bench -- --ignored --nocapture`
    #[test]
    #[ignore = "benchmark: needs JUMELLE_SCAN_BENCH_DIR"]
    fn scan_bench() -> io::Result<()> {
        use std::time::Instant;
        let Some(dir) = std::env::var_os("JUMELLE_SCAN_BENCH_DIR") else {
            return Ok(());
        };
        let rounds: usize = std::env::var("JUMELLE_SCAN_BENCH_ROUNDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(5);
        // The same canary as jumelle-bench: fixed CPU and I/O work, to judge the machine.
        let canary = || -> io::Result<String> {
            let data = vec![7u8; 256 << 20];
            let start = Instant::now();
            std::hint::black_box(blake3::hash(&data));
            let cpu = start.elapsed().as_secs_f64();
            let scratch = tempfile::tempdir()?;
            let start = Instant::now();
            for i in 0..500 {
                fs::write(scratch.path().join(i.to_string()), [i as u8; 4096])?;
            }
            for i in 0..500 {
                std::hint::black_box(fs::read(scratch.path().join(i.to_string()))?);
            }
            Ok(format!(
                "canary: cpu {:.0} ms, io {:.0} ms",
                cpu * 1e3,
                start.elapsed().as_secs_f64() * 1e3
            ))
        };
        println!("{} (before)", canary()?);
        let tree = Tree::open(Path::new(&dir))?;
        let config = ScanConfig {
            ignore: None,
            max_file_size: 1 << 32,
            max_entries: 50_000_000,
            workers: 8,
            scope: None,
            pace: None,
        };
        let variants = [("portable", Listing::Portable), ("batched", Listing::Auto)];
        let mut caches = [HashCache::default(), HashCache::default()];
        // Warm-up: hash every file once with each listing, so Defender has seen them.
        for (cache, (name, listing)) in caches.iter_mut().zip(variants) {
            let t = Instant::now();
            let r = scan_with(&tree, &config, cache, Side::Windows, listing)?;
            println!(
                "warm-up {name}: {:.2}s, {:?}, {} skipped",
                t.elapsed().as_secs_f64(),
                r.stats,
                r.skipped.len()
            );
        }
        for cache in &mut caches {
            trust(cache);
        }
        let mut times = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
        for round in 0..rounds {
            // Alternate, and swap who goes first every round.
            let order = if round % 2 == 0 { [0, 1] } else { [1, 0] };
            for v in order {
                let t = Instant::now();
                let r = scan_with(&tree, &config, &mut caches[v], Side::Windows, variants[v].1)?;
                times[v].push(t.elapsed().as_secs_f64());
                assert_eq!(r.stats.hashed, 0, "{}: {:?}", variants[v].0, r.stats);
                if round == 0 {
                    println!("{}: {:?}", variants[v].0, r.stats);
                }
            }
            for v in order {
                let t = Instant::now();
                let r = scan_with(
                    &tree,
                    &config,
                    &mut HashCache::default(),
                    Side::Windows,
                    variants[v].1,
                )?;
                times[2 + v].push(t.elapsed().as_secs_f64());
                assert_eq!(r.stats.hits, 0);
            }
        }
        let summary = |t: &mut Vec<f64>| {
            t.sort_by(f64::total_cmp);
            format!(
                "median {:.3}s, min {:.3}s, max {:.3}s",
                t[t.len() / 2],
                t[0],
                t[t.len() - 1]
            )
        };
        for (i, label) in [
            "warm no-op, portable",
            "warm no-op, batched",
            "empty cache (all hashed), portable",
            "empty cache (all hashed), batched",
        ]
        .iter()
        .enumerate()
        {
            println!("{label}: {}", summary(&mut times[i]));
        }
        println!("{} (after)", canary()?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn special_entries_are_reported_not_fatal() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let p = tmp.path();
        fs::write(p.join("a"), b"a")?;
        fs::hard_link(p.join("a"), p.join("b"))?;
        std::os::unix::fs::symlink("/etc/passwd", p.join("link"))?;
        fs::write(p.join("bad:name"), b"x")?;
        fs::write(p.join("ok"), b"ok")?;
        rustix::fs::mknodat(
            rustix::fs::CWD,
            p.join("fifo").as_path(),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )?;
        let tree = Tree::open(p)?;
        let r = scan(&tree, &cfg(&[]), &mut HashCache::default(), Side::Wsl)?;
        assert_eq!(r.files.keys().collect::<Vec<_>>(), ["ok"]);
        let reasons: Vec<_> = r
            .skipped
            .iter()
            .map(|s| (s.path.as_str(), s.reason))
            .collect();
        assert_eq!(
            reasons,
            [
                ("a", SkipReason::HardLink),
                ("b", SkipReason::HardLink),
                ("bad:name", SkipReason::InvalidName),
                ("fifo", SkipReason::Special),
                ("link", SkipReason::Symlink),
            ]
        );
        Ok(())
    }
}
