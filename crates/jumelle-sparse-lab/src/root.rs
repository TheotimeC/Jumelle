//! Lab roots: fresh private directories under a temp parent, removed when done.

use cap_std::{ambient_authority, fs::Dir};
use std::{
    io,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A unique, hard-to-guess name with the given prefix.
pub fn unique_name(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{prefix}{:x}-{:x}-{:x}",
        std::process::id(),
        nanos,
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// A fresh root with `src/` and `dst/`. Dropping it removes everything under it.
pub struct LabRoot {
    pub path: PathBuf,
    dir: Option<Dir>,
}

impl LabRoot {
    /// Creates `<parent>/jumelle-sparse-lab-<unique>`; fails if it already exists.
    pub fn create(parent: &Path) -> io::Result<Self> {
        let path = parent.join(unique_name("jumelle-sparse-lab-"));
        #[allow(unused_mut)] // `mode` below only exists on Unix
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&path)?;
        let dir = Dir::open_ambient_dir(&path, ambient_authority())?;
        dir.create_dir("src")?;
        dir.create_dir("dst")?;
        Ok(Self {
            path,
            dir: Some(dir),
        })
    }

    fn dir(&self) -> io::Result<&Dir> {
        self.dir
            .as_ref()
            .ok_or_else(|| io::Error::other("root already removed"))
    }

    pub fn src(&self) -> io::Result<Dir> {
        self.dir()?.open_dir("src")
    }

    pub fn dst(&self) -> io::Result<Dir> {
        self.dir()?.open_dir("dst")
    }
}

impl Drop for LabRoot {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take() {
            let _ = dir.remove_open_dir_all();
        }
    }
}
