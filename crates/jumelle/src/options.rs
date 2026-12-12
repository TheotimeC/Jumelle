//! User-facing configuration.

use serde::{Deserialize, Serialize};
use std::{fmt, sync::Arc, time::Duration};

/// One side of a folder pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Side {
    /// The controller's folder (the Windows folder for [`FolderPair`](crate::FolderPair)).
    Windows,
    /// The peer's folder (the WSL / Linux folder).
    Wsl,
}

impl fmt::Display for Side {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Windows => "Windows",
            Self::Wsl => "WSL",
        })
    }
}

/// Which way files may be copied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Direction {
    /// Copy missing files both ways (default).
    #[default]
    Both,
    /// Only copy Windows files that WSL lacks. Files only present in WSL stay there.
    ToWsl,
    /// Only copy WSL files that Windows lacks. Files only present on Windows stay there.
    ToWindows,
}

impl Direction {
    pub(crate) fn allows(self, destination: Side) -> bool {
        match self {
            Self::Both => true,
            Self::ToWsl => destination == Side::Wsl,
            Self::ToWindows => destination == Side::Windows,
        }
    }
}

/// What a copied file survives.
///
/// In both modes a file only appears under its final name once it is complete, so an
/// interrupted sync (killed process, closed terminal, lost connection) never leaves a
/// truncated file behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum Durability {
    /// Also survive power loss and OS crashes: data reaches the disk before the file is
    /// published. On Linux this costs one `syncfs` per batch; on Windows one flush per
    /// file, run in parallel. (default)
    #[default]
    Durable,
    /// Skip the flushes. Several times faster for many small files on Windows. After a power
    /// loss, files copied in the last seconds may be empty or truncated; the next sync
    /// then reports them as conflicts instead of overwriting anything.
    Fast,
}

/// Progress notifications, delivered from worker threads while a sync runs.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Progress<'a> {
    /// Both folders have been scanned.
    Scanned {
        /// Files found in the Windows folder (after exclusions).
        windows_files: usize,
        /// Files found in the WSL folder (after exclusions).
        wsl_files: usize,
    },
    /// The transfer plan is known.
    Planned {
        /// Files about to be copied to Windows.
        to_windows: usize,
        /// Files about to be copied to WSL.
        to_wsl: usize,
        /// Total bytes about to be copied.
        bytes: u64,
    },
    /// One file was copied and published.
    Copied {
        /// Tree-relative path, `/`-separated.
        path: &'a str,
        /// Where it was written.
        to: Side,
        /// Its size.
        bytes: u64,
    },
}

/// Callback receiving [`Progress`] notifications.
pub type ProgressFn = Arc<dyn Fn(&Progress<'_>) + Send + Sync>;

/// Tuning and behaviour of a sync. Every field has a sensible default.
///
/// ```
/// use jumelle::{Direction, Durability, SyncOptions};
///
/// let options = SyncOptions::default()
///     .ignore(["node_modules/", "target/", "*.log"])
///     .direction(Direction::Both)
///     .durability(Durability::Fast)
///     .max_file_size(512 << 20);
/// # let _ = options;
/// ```
#[derive(Clone)]
pub struct SyncOptions {
    pub(crate) ignore: Vec<String>,
    pub(crate) ignore_file: Option<String>,
    pub(crate) direction: Direction,
    pub(crate) durability: Durability,
    pub(crate) max_file_size: u64,
    pub(crate) max_entries: usize,
    pub(crate) workers: usize,
    pub(crate) dry_run: bool,
    pub(crate) idle_timeout: Option<Duration>,
    pub(crate) progress: Option<ProgressFn>,
}

/// Name of the optional exclusion file read at the root of the Windows folder.
pub const DEFAULT_IGNORE_FILE: &str = ".jumelleignore";

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            ignore: Vec::new(),
            ignore_file: Some(DEFAULT_IGNORE_FILE.into()),
            direction: Direction::Both,
            durability: Durability::Durable,
            max_file_size: 2 << 30,
            max_entries: 1_000_000,
            workers: std::thread::available_parallelism()
                .map_or(4, |n| n.get())
                .clamp(2, 8),
            dry_run: false,
            idle_timeout: Some(Duration::from_secs(120)),
            progress: None,
        }
    }
}

impl SyncOptions {
    /// Adds exclusion patterns, in gitignore syntax (`target/`, `*.log`, `!keep.log`,
    /// `/build`, `**/cache`). Matching is case-insensitive and applies to both folders:
    /// an excluded path is never scanned, copied or reported.
    pub fn ignore<I, S>(mut self, patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ignore.extend(patterns.into_iter().map(Into::into));
        self
    }

    /// Reads more exclusion patterns from this file, relative to the Windows folder
    /// (default [`.jumelleignore`](DEFAULT_IGNORE_FILE); a missing file is fine). `None`
    /// disables it.
    pub fn ignore_file(mut self, name: Option<&str>) -> Self {
        self.ignore_file = name.map(Into::into);
        self
    }

    /// Restricts the copy direction. Default [`Direction::Both`].
    pub fn direction(mut self, direction: Direction) -> Self {
        self.direction = direction;
        self
    }

    /// Chooses between crash-proof and fast publishing. Default [`Durability::Durable`].
    pub fn durability(mut self, durability: Durability) -> Self {
        self.durability = durability;
        self
    }

    /// Files larger than this are skipped and reported. Default 2 GiB.
    pub fn max_file_size(mut self, bytes: u64) -> Self {
        self.max_file_size = bytes;
        self
    }

    /// A folder with more entries than this aborts the sync (protects against runaway
    /// trees such as an unexcluded `node_modules`). Default 1 000 000.
    pub fn max_entries(mut self, entries: usize) -> Self {
        self.max_entries = entries;
        self
    }

    /// Threads used on each side to hash and to write files. Default: CPU count, 2 to 8.
    pub fn workers(mut self, workers: usize) -> Self {
        self.workers = workers.clamp(1, 64);
        self
    }

    /// Plans without copying: the report lists what would be copied.
    pub fn dry_run(mut self, dry_run: bool) -> Self {
        self.dry_run = dry_run;
        self
    }

    /// Aborts when the peer makes no progress for this long. `None` waits forever.
    /// Default 120 s.
    pub fn idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Receives [`Progress`] notifications. Called from several threads.
    pub fn on_progress(mut self, f: impl Fn(&Progress<'_>) + Send + Sync + 'static) -> Self {
        self.progress = Some(Arc::new(f));
        self
    }

    pub(crate) fn notify(&self, event: Progress<'_>) {
        if let Some(f) = &self.progress {
            f(&event);
        }
    }
}

impl fmt::Debug for SyncOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncOptions")
            .field("ignore", &self.ignore)
            .field("ignore_file", &self.ignore_file)
            .field("direction", &self.direction)
            .field("durability", &self.durability)
            .field("max_file_size", &self.max_file_size)
            .field("max_entries", &self.max_entries)
            .field("workers", &self.workers)
            .field("dry_run", &self.dry_run)
            .field("idle_timeout", &self.idle_timeout)
            .field("progress", &self.progress.is_some())
            .finish()
    }
}
