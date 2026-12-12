//! Parallel tree scan with exclusions, per-entry skip reasons and a hash cache.

use crate::{
    SkipReason, Skipped,
    options::Side,
    tree::{Kind, Tree, Unreadable, Version, kind, lock, open_regular},
    wire::{CHUNK, invalid},
};
use cap_fs_ext::DirExt;
use cap_std::fs::{Dir, Metadata};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use jumelle_path::{PathError, TreePath};
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Read},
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
    pub skipped: Vec<Skipped>,
}

/// Metadata that, when unchanged, lets a cached hash be reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    /// ctime on Unix (not settable by users), creation time on Windows.
    changed: i128,
    /// Inode number on Unix.
    inode: u64,
}

fn stamp(m: &Metadata) -> Stamp {
    #[cfg(unix)]
    let (changed, inode) = {
        use cap_std::fs::MetadataExt;
        (
            i128::from(m.ctime()) * 1_000_000_000 + i128::from(m.ctime_nsec()),
            m.ino(),
        )
    };
    #[cfg(windows)]
    let (changed, inode) = {
        use cap_std::fs::MetadataExt;
        (i128::from(m.creation_time()), 0)
    };
    Stamp {
        len: m.len(),
        modified: m.modified().ok().map(|t| t.into_std()),
        changed,
        inode,
    }
}

struct Cached {
    stamp: Stamp,
    version: Version,
    recorded: SystemTime,
}

/// In-memory hash cache, kept by a [`Session`](crate::Session) between rounds.
#[derive(Default)]
pub(crate) struct HashCache {
    entries: HashMap<String, Cached>,
}

/// Timestamps closer than this to the time an entry was recorded are not trusted:
/// a write in the same timestamp tick would not change the metadata ("racy git").
const RACY: Duration = Duration::from_secs(2);

impl HashCache {
    fn lookup(&self, key: &str, stamp: &Stamp) -> Option<Version> {
        let c = self.entries.get(key)?;
        let modified = stamp.modified?;
        let safe = modified + RACY < c.recorded;
        (c.stamp == *stamp && safe).then_some(c.version)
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
    let started = SystemTime::now();
    let mut skipped = Vec::new();
    let mut candidates = Vec::new();
    let mut entries = 0usize;
    let mut stack: Vec<(String, Arc<Dir>)> = vec![(String::new(), tree.root().clone())];
    while let Some((prefix, dir)) = stack.pop() {
        let listing = match dir.entries() {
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
            let name = match entry.file_name().into_string() {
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
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) => {
                    skipped.push(Skipped::new(key, side, SkipReason::Io, e.to_string()));
                    continue;
                }
            };
            let k = kind(&meta);
            if let Some(gi) = &cfg.ignore {
                if gi.matched(&key, k == Kind::Dir).is_ignore() {
                    continue;
                }
            }
            match k {
                Kind::Dir => match dir.open_dir_nofollow(&name) {
                    Ok(child) => stack.push((format!("{key}/"), Arc::new(child))),
                    Err(e) => skipped.push(Skipped::new(key, side, SkipReason::Io, e.to_string())),
                },
                Kind::File if meta.len() > cfg.max_file_size => skipped.push(Skipped::new(
                    key,
                    side,
                    SkipReason::TooLarge,
                    format!("{} bytes", meta.len()),
                )),
                Kind::File => candidates.push(Candidate {
                    key,
                    dir: dir.clone(),
                    name,
                    stamp: stamp(&meta),
                }),
                Kind::Symlink => skipped.push(Skipped::new(key, side, SkipReason::Symlink, "")),
                Kind::Placeholder => {
                    skipped.push(Skipped::new(key, side, SkipReason::Placeholder, ""))
                }
                Kind::Special => skipped.push(Skipped::new(key, side, SkipReason::Special, "")),
            }
        }
    }

    // Hash cache misses in parallel.
    let mut files = Manifest::new();
    let mut misses = Vec::new();
    for c in candidates {
        match cache.lookup(&c.key, &c.stamp) {
            Some(v) => {
                files.insert(c.key, v);
            }
            None => misses.push(c),
        }
    }
    let results: Vec<Mutex<Option<Result<Version, Skipped>>>> =
        misses.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let workers = cfg.workers.clamp(1, misses.len().max(1));
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                let mut buffer = vec![0u8; CHUNK];
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(c) = misses.get(i) else { break };
                    let r = hash_file(c, cfg.max_file_size, &mut buffer, side);
                    *lock(&results[i]) = Some(r);
                }
            });
        }
    });
    let mut fresh = HashMap::with_capacity(files.len() + misses.len());
    for (c, r) in misses.into_iter().zip(results) {
        match r.into_inner().unwrap_or_else(|e| e.into_inner()) {
            Some(Ok(v)) => {
                fresh.insert(
                    c.key.clone(),
                    Cached {
                        stamp: c.stamp,
                        version: v,
                        recorded: started,
                    },
                );
                files.insert(c.key, v);
            }
            Some(Err(s)) => skipped.push(s),
            None => {}
        }
    }
    // Keep hits, add misses, forget paths that disappeared.
    let mut kept: HashMap<String, Cached> = cache
        .entries
        .drain()
        .filter(|(k, _)| files.contains_key(k) && !fresh.contains_key(k))
        .collect();
    kept.extend(fresh);
    cache.entries = kept;
    skipped.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ScanResult { files, skipped })
}

fn hash_file(c: &Candidate, max: u64, buffer: &mut [u8], side: Side) -> Result<Version, Skipped> {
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
    let mut hasher = blake3::Hasher::new();
    let mut len = 0u64;
    loop {
        match file.read(buffer) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buffer[..n]);
                len += n as u64;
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
        }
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
