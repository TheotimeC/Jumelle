//! The agreed state saved between sessions (ADR 0011): what both folders held after the
//! last completed round, and the tree identity of each folder.
//!
//! One file per folder pair, in a folder of the controller's own (never inside a synced
//! tree: the WSL side is untrusted and could otherwise forge the state to make Windows
//! delete files). The file is named after a hash of the pair's identity
//! ([`pair_key`]). Format, like the hash cache (ADR 0009):
//!
//! ```text
//! magic (8) | windows id (16) | wsl id (16)
//! u64 files | per file: u32 path length, path, u64 length, hash (32)
//! u64 dirs  | per folder: u32 path length, path
//! BLAKE3 of everything above (32)
//! ```
//!
//! It is written to a temporary file, flushed to disk, then renamed over the old one. A
//! missing, damaged or foreign file reads as "no agreed state": the next round behaves
//! like a first sync (union of both trees, nothing deleted), which is always safe.

use crate::{reconcile::Agreed, scan::MAX_PATH, tree::Version};
use jumelle_path::TreePath;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    path::{Path, PathBuf},
    time::Duration,
};

/// A tree identity: 16 random bytes stored in `.jumelle/id` of each root.
pub(crate) type TreeId = [u8; 16];

/// Start of a state file: name and format version.
const MAGIC: &[u8; 8] = b"JUMLST\x00\x01";
/// Most files, and most folders, a state file may claim, so that a damaged file cannot
/// make us allocate without limit.
const MAX_ENTRIES: usize = 10_000_000;

/// What is saved for a folder pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Saved {
    pub agreed: Agreed,
    pub windows_id: TreeId,
    pub wsl_id: TreeId,
}

/// Identifies a folder pair: the fields, each length-prefixed so that no two different
/// pairs give the same bytes.
pub(crate) fn pair_key(fields: &[&[u8]]) -> Vec<u8> {
    let mut key = b"jumelle-pair".to_vec();
    for field in fields {
        key.extend_from_slice(&(field.len() as u64).to_le_bytes());
        key.extend_from_slice(field);
    }
    key
}

/// The state file of the pair `key` inside `dir`.
pub(crate) fn state_file(dir: &Path, key: &[u8]) -> PathBuf {
    let digest = blake3::hash(key);
    dir.join(format!("{}.state", &digest.to_hex()[..32]))
}

/// The lock file of the state file `state`: same name, `.lock` extension (see
/// [`crate::lock`]).
pub(crate) fn lock_file(state: &Path) -> PathBuf {
    state.with_extension("lock")
}

impl Saved {
    /// Reads a state written by [`save`](Self::save). `None` if the file is missing,
    /// damaged or of another format.
    pub(crate) fn load(path: &Path) -> Option<Self> {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| Self::decode(&bytes))
    }

    /// Writes the state atomically: temporary file, flushed to disk, then renamed.
    pub(crate) fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let temp = path.with_extension(format!("tmp-{}", std::process::id()));
        let written = (|| {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(&self.encode())?;
            file.sync_all()?;
            drop(file);
            rename_retrying(&temp, path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        written
    }

    fn encode(&self) -> Vec<u8> {
        let files = &self.agreed.files;
        let dirs = &self.agreed.dirs;
        let mut out = Vec::with_capacity(48 + files.len() * 100 + dirs.len() * 40);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.windows_id);
        out.extend_from_slice(&self.wsl_id);
        out.extend_from_slice(&(files.len() as u64).to_le_bytes());
        for (path, v) in files {
            put_path(&mut out, path);
            out.extend_from_slice(&v.len.to_le_bytes());
            out.extend_from_slice(&v.hash);
        }
        out.extend_from_slice(&(dirs.len() as u64).to_le_bytes());
        for path in dirs {
            put_path(&mut out, path);
        }
        let checksum = *blake3::hash(&out).as_bytes();
        out.extend_from_slice(&checksum);
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
        if blake3::hash(body).as_bytes() != checksum {
            return None;
        }
        let mut r = Cursor(body);
        if r.take(MAGIC.len())? != MAGIC {
            return None;
        }
        let windows_id = r.array()?;
        let wsl_id = r.array()?;
        let mut files = BTreeMap::new();
        for _ in 0..r.count()? {
            let path = r.path()?;
            let version = Version {
                len: u64::from_le_bytes(r.array()?),
                hash: r.array()?,
            };
            if files.insert(path, version).is_some() {
                return None;
            }
        }
        let mut dirs = BTreeSet::new();
        for _ in 0..r.count()? {
            if !dirs.insert(r.path()?) {
                return None;
            }
        }
        if !r.0.is_empty() || files.keys().any(|f| dirs.contains(f)) {
            return None;
        }
        Some(Self {
            agreed: Agreed { files, dirs },
            windows_id,
            wsl_id,
        })
    }
}

fn put_path(out: &mut Vec<u8>, path: &str) {
    out.extend_from_slice(&(path.len() as u32).to_le_bytes());
    out.extend_from_slice(path.as_bytes());
}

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

    fn count(&mut self) -> Option<usize> {
        let n = usize::try_from(u64::from_le_bytes(self.array()?)).ok()?;
        (n <= MAX_ENTRIES).then_some(n)
    }

    /// A tree path, checked like any path coming from a tree.
    fn path(&mut self) -> Option<String> {
        let len = u32::from_le_bytes(self.array()?) as usize;
        if len > MAX_PATH {
            return None;
        }
        let bytes = self.take(len)?;
        TreePath::parse(bytes, MAX_PATH)
            .ok()
            .map(|p| p.as_str().to_owned())
    }
}

/// Renames `from` over `to`. On Windows a rename over a file that another process has
/// open (an antivirus scanning the state just written) fails for a moment: retry briefly.
fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            r => return r,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Saved {
        let v = |n: u8| Version {
            len: u64::from(n) * 1000,
            hash: [n; 32],
        };
        Saved {
            agreed: Agreed {
                files: [
                    ("a.txt".to_owned(), v(1)),
                    ("dir/é 文件".to_owned(), v(2)),
                    ("dir/sub/x".to_owned(), v(3)),
                ]
                .into_iter()
                .collect(),
                dirs: ["dir", "dir/sub", "empty"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            },
            windows_id: [0xaa; 16],
            wsl_id: [0x55; 16],
        }
    }

    #[test]
    fn round_trips_through_a_file_and_replaces_the_old_one() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = state_file(&tmp.path().join("state"), b"pair");
        assert_eq!(Saved::load(&path), None, "missing file: no state");
        let saved = sample();
        saved.save(&path)?;
        assert_eq!(Saved::load(&path), Some(saved.clone()));
        let empty = Saved {
            agreed: Agreed::default(),
            ..saved
        };
        empty.save(&path)?;
        assert_eq!(Saved::load(&path), Some(empty));
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())?
            .map(|e| e.map(|e| e.file_name()))
            .collect::<io::Result<_>>()?;
        assert_eq!(names.len(), 1, "no temporary file left: {names:?}");
        Ok(())
    }

    #[test]
    fn every_truncation_and_byte_flip_reads_as_no_state() {
        let bytes = sample().encode();
        assert_eq!(Saved::decode(&bytes), Some(sample()));
        for len in 0..bytes.len() {
            assert_eq!(Saved::decode(&bytes[..len]), None, "truncated to {len}");
        }
        for i in 0..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[i] ^= 0x01;
            assert_eq!(Saved::decode(&damaged), None, "byte {i} flipped");
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert_eq!(Saved::decode(&longer), None);
    }

    #[test]
    fn hostile_contents_with_a_valid_checksum_are_refused() {
        let seal = |mut body: Vec<u8>| {
            let checksum = *blake3::hash(&body).as_bytes();
            body.extend_from_slice(&checksum);
            body
        };
        let header = || {
            let mut b = MAGIC.to_vec();
            b.extend_from_slice(&[1; 32]);
            b
        };
        // A count far larger than the data.
        let mut huge = header();
        huge.extend_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(Saved::decode(&seal(huge)), None);
        // A path that escapes the tree, then a protected one.
        for bad in ["../outside", ".git/config", ".jumelle/id", "a//b"] {
            let mut b = header();
            b.extend_from_slice(&1u64.to_le_bytes());
            put_path(&mut b, bad);
            b.extend_from_slice(&[0; 40]);
            b.extend_from_slice(&0u64.to_le_bytes());
            assert_eq!(Saved::decode(&seal(b)), None, "{bad}");
        }
        // The same path as a file and as a folder.
        let mut both = header();
        both.extend_from_slice(&1u64.to_le_bytes());
        put_path(&mut both, "x");
        both.extend_from_slice(&[0; 40]);
        both.extend_from_slice(&1u64.to_le_bytes());
        put_path(&mut both, "x");
        assert_eq!(Saved::decode(&seal(both)), None);
        // Another format version.
        let mut other = sample().encode();
        other.truncate(other.len() - 32);
        other[7] = 2;
        assert_eq!(Saved::decode(&seal(other)), None);
    }

    #[test]
    fn pairs_have_distinct_files() {
        let dir = Path::new("state");
        let a = state_file(dir, &pair_key(&[b"C:\\x", b"~/a", b"Ubuntu"]));
        let b = state_file(dir, &pair_key(&[b"C:\\x", b"~/a", b"Debian"]));
        let c = state_file(dir, &pair_key(&[b"C:\\x~/a", b"", b"Ubuntu"]));
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            a,
            state_file(dir, &pair_key(&[b"C:\\x", b"~/a", b"Ubuntu"]))
        );
    }
}
