//! Native change notifications: inotify on Linux, `ReadDirectoryChangesExW` on Windows.
//!
//! An [`EventSource`] only produces *hints* into a [`Dirty`](crate::scope::Dirty): the
//! directories to look at first. It is never the source of truth (SPEC §7); a missed or
//! overflowed event is recovered by a full scan, and the source says when it knows it
//! lost something (`Dirty::everything`) or cannot be trusted any more
//! (`Dirty::unreliable`).
//!
//! Excluded folders are not watched on Linux, and their events are dropped on Windows
//! (where one handle watches the whole tree).

use crate::scope::Dirty;
use cap_std::fs::Dir;
use ignore::gitignore::Gitignore;
use std::{io, path::Path, sync::Arc};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as platform;
#[cfg(windows)]
use windows as platform;

#[cfg(not(any(target_os = "linux", windows)))]
mod platform {
    use super::*;

    pub struct Source;

    pub fn start(
        _: &Path,
        _: &Arc<Dir>,
        _: Option<Gitignore>,
        _: Arc<Dirty>,
    ) -> io::Result<Source> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "change notifications are not implemented on this platform",
        ))
    }
}

/// A running watcher. Dropping it stops its thread.
pub(crate) struct EventSource {
    _source: platform::Source,
}

impl EventSource {
    /// Starts watching `root` (also open as `dir`, which is what Linux walks: nothing is
    /// resolved from a path built out of names in the tree). The watches exist when this
    /// returns, so a scan started afterwards cannot miss a change.
    pub fn start(
        root: &Path,
        dir: &Arc<Dir>,
        ignore: Option<Gitignore>,
        dirty: Arc<Dirty>,
    ) -> io::Result<Self> {
        Ok(Self {
            _source: platform::start(root, dir, ignore, dirty)?,
        })
    }
}

#[cfg(test)]
mod tests;
