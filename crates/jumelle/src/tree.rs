//! Capability-based access to one synced folder.
//!
//! Every path is resolved component by component from the root directory handle, without
//! following symbolic links, junctions or other reparse points. On Windows each directory
//! component is also checked against its parent's listing, so case variants (`.GIT`) and
//! 8.3 aliases (`GIT~1`) of a protected name can never be used to reach it.

use crate::wire::invalid;
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::{
    ambient_authority,
    fs::{Dir, File, Metadata, OpenOptions},
};
use jumelle_path::TreePath;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io,
    path::Path,
    sync::{Arc, Mutex},
};

/// Content identity of a file: size and BLAKE3 hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct Version {
    pub len: u64,
    pub hash: [u8; 32],
}

/// How an entry may be treated, from its metadata alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Dir,
    File,
    Symlink,
    /// Cloud placeholder (Windows only).
    #[cfg_attr(not(windows), allow(dead_code))]
    Placeholder,
    Special,
}

pub(crate) fn kind(m: &Metadata) -> Kind {
    #[cfg(windows)]
    {
        use cap_std::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        const OFFLINE: u32 = 0x1000;
        const RECALL_ON_OPEN: u32 = 0x4_0000;
        const RECALL_ON_DATA_ACCESS: u32 = 0x40_0000;
        let attributes = m.file_attributes();
        if attributes & REPARSE_POINT != 0 {
            return Kind::Symlink;
        }
        if attributes & (OFFLINE | RECALL_ON_OPEN | RECALL_ON_DATA_ACCESS) != 0 {
            return Kind::Placeholder;
        }
    }
    let t = m.file_type();
    if t.is_symlink() {
        Kind::Symlink
    } else if t.is_dir() {
        Kind::Dir
    } else if t.is_file() {
        Kind::File
    } else {
        Kind::Special
    }
}

pub(crate) struct Tree {
    root: Arc<Dir>,
    /// Directories already resolved (and verified) during this round.
    dirs: Mutex<HashMap<String, Arc<Dir>>>,
    /// Most directory handles kept in `dirs`: each one is an open descriptor.
    max_dirs: usize,
    /// Names listed in a directory, used to verify on-disk spelling (Windows).
    #[cfg(windows)]
    listings: Mutex<HashMap<String, Arc<std::collections::HashSet<std::ffi::OsString>>>>,
}

impl Tree {
    pub fn open(root: &Path) -> io::Result<Self> {
        if !root.is_absolute() {
            return Err(invalid(format!(
                "{} is not an absolute path",
                root.display()
            )));
        }
        if root.parent().is_none() {
            return Err(invalid("a filesystem root cannot be synced"));
        }
        // A missing root is created, so that the first sync of a new pair just works. The
        // root path comes from the user's own configuration, not from the synced tree.
        if matches!(std::fs::symlink_metadata(root), Err(e) if e.kind() == io::ErrorKind::NotFound)
        {
            std::fs::create_dir_all(root).map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!("cannot create folder {}: {e}", root.display()),
                )
            })?;
        }
        let meta = std::fs::symlink_metadata(root).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("cannot open folder {}: {e}", root.display()),
            )
        })?;
        if meta.is_symlink() || !meta.is_dir() {
            return Err(invalid(format!(
                "{} must be a real directory (not a file or link)",
                root.display()
            )));
        }
        let dir = Dir::open_ambient_dir(root, ambient_authority())?;
        if kind(&dir.dir_metadata()?) != Kind::Dir {
            return Err(invalid(format!(
                "{} is a junction or reparse point",
                root.display()
            )));
        }
        Ok(Self {
            root: Arc::new(dir),
            dirs: Mutex::default(),
            max_dirs: (crate::publish::open_file_budget() / 4).max(64),
            #[cfg(windows)]
            listings: Mutex::default(),
        })
    }

    pub fn root(&self) -> &Arc<Dir> {
        &self.root
    }

    /// Forgets resolved directories. Called at the start of every round, because the
    /// tree may have changed in between.
    pub fn reset(&self) {
        // Closed after the lock is released: a slow (low-priority) thread closing many
        // handles must not hold back the others.
        let dirs = std::mem::take(&mut *lock(&self.dirs));
        #[cfg(windows)]
        let listings = std::mem::take(&mut *lock(&self.listings));
        drop(dirs);
        #[cfg(windows)]
        drop(listings);
    }

    /// Forgets the resolved directory `path` and everything below it, so that no handle
    /// of ours keeps it open: Windows refuses to delete a folder that is open.
    pub fn forget(&self, path: &str) {
        let below = format!("{path}/");
        let gone = |key: &String| key == path || key.starts_with(&below);
        lock(&self.dirs).retain(|key, _| !gone(key));
        #[cfg(windows)]
        lock(&self.listings).retain(|key, _| !gone(key));
    }

    /// Resolves the directory `path` (`""` is the root), creating missing components
    /// when `create` is set.
    pub fn dir(&self, path: &str, create: bool) -> io::Result<Arc<Dir>> {
        if path.is_empty() {
            return Ok(self.root.clone());
        }
        if let Some(dir) = lock(&self.dirs).get(path) {
            return Ok(dir.clone());
        }
        let (parent_path, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = self.dir(parent_path, create)?;
        let dir = match parent.open_dir_nofollow(name) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound && create => {
                match parent.create_dir(name) {
                    Ok(()) => {}
                    // Another worker created it first.
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                parent.open_dir_nofollow(name)?
            }
            Err(e) => return Err(e),
        };
        match kind(&dir.dir_metadata()?) {
            Kind::Dir => {}
            Kind::Symlink => return Err(invalid(format!("{path} is a link or junction"))),
            _ => return Err(invalid(format!("{path} is not a directory"))),
        }
        #[cfg(windows)]
        self.verify_spelling(parent_path, &parent, name)?;
        let dir = Arc::new(dir);
        let mut dirs = lock(&self.dirs);
        if dirs.len() >= self.max_dirs {
            // Over budget: start again. Handles in use stay valid (they are shared), and
            // forgotten directories are resolved again on demand.
            dirs.clear();
        }
        dirs.insert(path.to_owned(), dir.clone());
        Ok(dir)
    }

    /// Requires `name` to be listed with this exact spelling in `parent`, which defeats
    /// case variants and 8.3 short-name aliases on case-insensitive volumes.
    #[cfg(windows)]
    fn verify_spelling(&self, parent_path: &str, parent: &Dir, name: &str) -> io::Result<()> {
        use std::{collections::HashSet, ffi::OsString};
        let list = |dir: &Dir| -> io::Result<Arc<HashSet<OsString>>> {
            let mut names = HashSet::new();
            for entry in dir.entries()? {
                names.insert(entry?.file_name());
            }
            Ok(Arc::new(names))
        };
        let cached = lock(&self.listings).get(parent_path).cloned();
        let names = match cached {
            Some(names) if names.contains(std::ffi::OsStr::new(name)) => return Ok(()),
            // Either never listed, or listed before this directory was created.
            _ => list(parent)?,
        };
        lock(&self.listings).insert(parent_path.to_owned(), names.clone());
        if names.contains(std::ffi::OsStr::new(name)) {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{name:?} resolves to an entry with a different spelling"),
            ))
        }
    }

    /// Opens a file of the tree for reading.
    pub fn open_read(&self, p: &TreePath) -> io::Result<File> {
        let (parent, name) = p.split_parent();
        read_file(&*self.dir(parent, false)?, name)
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Error kinds used to classify a file that cannot be read for transfer.
#[derive(Debug)]
pub(crate) enum Unreadable {
    Kind(Kind),
    HardLink,
    Io(io::Error),
}

impl From<io::Error> for Unreadable {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Opens a regular, singly linked file without following links and without blocking on a
/// FIFO swapped in since the scan.
pub(crate) fn read_file(dir: &Dir, name: &str) -> io::Result<File> {
    open_regular(dir, name).map_err(|e| match e {
        Unreadable::Io(e) => e,
        Unreadable::HardLink => invalid(format!("{name:?} has several hard links")),
        Unreadable::Kind(k) => invalid(format!("{name:?} is not a regular file ({k:?})")),
    })
}

pub(crate) fn open_regular(dir: &Dir, name: &str) -> Result<File, Unreadable> {
    let mut opts = OpenOptions::new();
    opts.read(true).follow(FollowSymlinks::No);
    #[cfg(unix)]
    {
        use cap_std::fs::OpenOptionsExt;
        opts.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = dir.open_with(name, &opts)?;
    let m = file.metadata()?;
    match kind(&m) {
        Kind::File => {}
        other => return Err(Unreadable::Kind(other)),
    }
    if cap_fs_ext::MetadataExt::nlink(&m) != 1 {
        return Err(Unreadable::HardLink);
    }
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_nested_directories_once_and_refuses_files_on_the_way() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let tree = Tree::open(tmp.path())?;
        let a = tree.dir("a/b/c", true)?;
        assert!(tmp.path().join("a/b/c").is_dir());
        assert!(Arc::ptr_eq(&a, &tree.dir("a/b/c", true)?));
        std::fs::write(tmp.path().join("file"), b"x")?;
        assert!(tree.dir("file/sub", true).is_err());
        assert!(tree.dir("missing", false).is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn case_variants_of_existing_directories_are_refused() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        std::fs::create_dir(tmp.path().join(".git"))?;
        std::fs::create_dir(tmp.path().join("Docs"))?;
        let tree = Tree::open(tmp.path())?;
        assert!(tree.dir("docs", true).is_err());
        assert!(tree.dir(".GIT", true).is_err());
        assert!(tree.dir("Docs", true).is_ok());
        Ok(())
    }

    #[test]
    fn relative_roots_are_refused_and_missing_ones_created() {
        assert!(Tree::open(Path::new("relative")).is_err());
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("new").join("root");
        assert!(Tree::open(&missing).is_ok());
        assert!(missing.is_dir());
        std::fs::write(tmp.path().join("file"), b"x").unwrap();
        assert!(Tree::open(&tmp.path().join("file")).is_err());
    }
}
