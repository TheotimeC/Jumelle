//! What a sync did.

use crate::Side;
use serde::{Deserialize, Serialize};
use std::{fmt, time::Duration};

/// Why a path was not synced. Nothing was written for it; other paths continued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SkipReason {
    /// A symbolic link, junction or other reparse point. Links are never followed.
    Symlink,
    /// A FIFO, socket or device.
    Special,
    /// A file with several hard links.
    HardLink,
    /// A name Windows cannot store (`a:b`, `CON`, trailing dot...).
    InvalidName,
    /// A name that is not valid UTF-8.
    NonUtf8Name,
    /// Larger than [`SyncOptions::max_file_size`](crate::SyncOptions::max_file_size).
    TooLarge,
    /// A cloud placeholder (OneDrive "online-only" file). Reading it would download it.
    Placeholder,
    /// The other side has a path equal to this one except for letter case. Windows
    /// folders are case-insensitive, so both cannot coexist there.
    CaseCollision,
    /// One side has a file where the other has a folder (or a file on its parent path).
    TypeConflict,
    /// The file changed while it was being copied. The next sync retries it.
    Changed,
    /// The destination appeared during the sync. The existing file was left untouched.
    Exists,
    /// An I/O error, such as a file locked by another program.
    Io,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Symlink => "symbolic link or reparse point",
            Self::Special => "special file",
            Self::HardLink => "file with several hard links",
            Self::InvalidName => "name not allowed on Windows",
            Self::NonUtf8Name => "name is not valid UTF-8",
            Self::TooLarge => "file larger than the size limit",
            Self::Placeholder => "cloud placeholder",
            Self::CaseCollision => "differs only by letter case from another path",
            Self::TypeConflict => "file on one side, folder on the other",
            Self::Changed => "changed during the sync",
            Self::Exists => "destination appeared during the sync",
            Self::Io => "I/O error",
        })
    }
}

/// A path that was not synced, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    /// Tree-relative path, `/`-separated (lossy if the name is not UTF-8).
    pub path: String,
    /// The side where the problem was found.
    pub side: Side,
    /// Machine-readable reason.
    pub reason: SkipReason,
    /// Human-readable detail (may be empty).
    pub detail: String,
}

impl Skipped {
    pub(crate) fn new(
        path: impl Into<String>,
        side: Side,
        reason: SkipReason,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            side,
            reason,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for Skipped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.path, self.side, self.reason)?;
        if !self.detail.is_empty() {
            write!(f, " ({})", self.detail)?;
        }
        Ok(())
    }
}

/// One copied (or, in a dry run, planned) file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copied {
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// Where it was written.
    pub to: Side,
    /// Its size in bytes.
    pub bytes: u64,
}

/// Outcome of one sync.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct SyncReport {
    /// Files copied from WSL to Windows.
    pub to_windows: usize,
    /// Files copied from Windows to WSL.
    pub to_wsl: usize,
    /// Bytes copied from WSL to Windows.
    pub bytes_to_windows: u64,
    /// Bytes copied from Windows to WSL.
    pub bytes_to_wsl: u64,
    /// Every copied file (planned files in a dry run), sorted by path.
    pub copied: Vec<Copied>,
    /// Paths present on both sides with different contents. Both copies are kept.
    pub conflicts: Vec<String>,
    /// Paths that could not be synced, with the reason. Sorted by path.
    pub skipped: Vec<Skipped>,
    /// Files seen in the Windows folder (after exclusions).
    pub windows_files: usize,
    /// Files seen in the WSL folder (after exclusions).
    pub wsl_files: usize,
    /// True if nothing was written because of [`SyncOptions::dry_run`](crate::SyncOptions::dry_run).
    pub dry_run: bool,
    /// Wall-clock duration of the sync.
    pub elapsed: Duration,
}

impl SyncReport {
    /// True when, after this sync, both folders hold the same files (modulo exclusions and
    /// the copy direction): no conflict, nothing skipped, and in a dry run nothing to copy.
    pub fn is_converged(&self) -> bool {
        self.conflicts.is_empty()
            && self.skipped.is_empty()
            && (!self.dry_run || self.copied.is_empty())
    }
}

impl fmt::Display for SyncReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let verb = if self.dry_run { "would copy" } else { "copied" };
        write!(
            f,
            "{verb} {} file(s) to Windows ({}), {} file(s) to WSL ({}); {} conflict(s), {} skipped, in {:.2?}",
            self.to_windows,
            human_bytes(self.bytes_to_windows),
            self.to_wsl,
            human_bytes(self.bytes_to_wsl),
            self.conflicts.len(),
            self.skipped.len(),
            self.elapsed
        )
    }
}

/// Formats a byte count for humans (`1.5 MiB`).
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}
