//! Fast, safe file synchronization between a Windows folder and a WSL (Linux) folder.
//!
//! The controller (this library, on Windows) starts a small native peer
//! (`jumelle-peer`) inside a WSL distribution and talks to it over one byte stream.
//! Each sync scans both folders in parallel, copies the files that one side lacks, and
//! reports everything it did not do, with a reason.
//!
//! ```no_run
//! use jumelle::{FolderPair, SyncOptions, Transport};
//!
//! let pair = FolderPair {
//!     windows_root: r"C:\work\notes".into(),
//!     distribution: "Ubuntu".into(),
//!     linux_root: "~/notes".into(),
//!     peer: "/home/alice/.local/bin/jumelle-peer".into(),
//! };
//!
//! // One-shot sync.
//! let report = pair.sync(Transport::WslStdio)?;
//! println!("{report}");
//!
//! // Repeated syncs: keep the peer running and its caches warm.
//! let options = SyncOptions::default().ignore(["node_modules/", "target/"]);
//! let mut session = pair.connect(Transport::WslStdio, options)?;
//! for _ in 0..3 {
//!     let report = session.sync()?;
//!     for conflict in &report.conflicts {
//!         println!("differs on both sides: {conflict}");
//!     }
//! }
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! # What a sync does
//!
//! Each side is compared with the *agreed state*: what both folders held after the last
//! completed sync (kept in memory by a [`Session`], and on disk with
//! [`SyncOptions::state_dir`]). Each side is only compared with its own previous state.
//!
//! * A file or folder created, edited or deleted on one side gets the same change on the
//!   other, in sub-folders too. A file renamed or moved on one side (a whole folder
//!   too) is renamed on the other side, without copying it again ([`SyncReport::moved`]).
//! * A file edited on both sides is a **conflict**, decided by the [`ConflictPolicy`]
//!   (Windows wins by default) and listed in [`SyncReport::resolved`]; with
//!   [`ConflictPolicy::Freeze`] both copies are kept and the path is listed in
//!   [`SyncReport::conflicts`]. An edit wins over a deletion.
//! * Nothing is destroyed: a replaced or deleted file is moved to `.jumelle/trash/` on its
//!   own side, a conflict loser to `.jumelle/conflicts/` ([`SyncReport::deleted`],
//!   [`SyncReport::resolved`]). A round deleting many files on one side, or replacing
//!   many Windows files, is held back ([`SkipReason::MassDeletion`],
//!   [`SkipReason::MassOverwrite`]), and a root whose tree identity (`.jumelle/id`) does
//!   not match the saved state stops the round with an error. On Windows,
//!   [`SyncOptions::windows_store`] moves `.jumelle` out of the folder (ADR 0022),
//!   [`SyncOptions::wsl_store`] does so on the WSL side (ADR 0027).
//! * Without an agreed state (first sync), files present on one side are copied, different
//!   contents are reported as conflicts and nothing is deleted.
//! * Anything that cannot be synced (links, special files, names Windows forbids, files
//!   locked or changing during the sync...) is listed in [`SyncReport::skipped`] and the
//!   rest of the sync continues.
//!
//! # Safety
//!
//! The Linux side is treated as untrusted. Names are validated by one parser
//! ([`jumelle_path`]); every path is resolved from the root handle without following
//! links or reparse points; protected names (`.git`) are never read or written; files
//! are published atomically and never replace an existing file; a file that must go is
//! moved into the trash or conflicts store first.

mod apply;
mod conflict_rules;
mod decisions;
mod events;
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub mod fuzzing;
pub mod ipc;
mod journal;
mod limits;
mod lock;
mod options;
mod peer;
mod plan;
mod protocol;
mod publish;
mod reconcile;
#[cfg(test)]
mod reconcile_sim;
mod report;
mod restore;
mod scan;
mod scope;
mod session;
mod settle;
mod state;
pub mod status;
mod store;
mod tempo;
mod trace;
mod transfer;
mod transport;
mod tree;
mod watch;
mod wire;

pub use decisions::{FrozenConflict, HeldLot, PendingDecisions};
pub use limits::{Limits, MIN_RATE, PEER_BUDGET, Priority};
pub use options::{
    ConflictPolicy, DEFAULT_IGNORE_FILE, Direction, Durability, Mode, Progress, ProgressFn, Side,
    SyncOptions,
};
pub use peer::{serve, serve_peer, serve_with_store};
pub use report::{
    Copied, Deleted, Moved, Queued, Resolved, SkipReason, Skipped, SyncReport, human_bytes,
    printable,
};
pub use restore::{Preserved, PreservedId, PreservedStore, RestoreOutcome};
pub use session::Session;
pub use transport::{FolderPair, Transport};
pub use watch::{
    Command, CommandError, Control, Round, RoundCause, StopToken, WatchEvent, WatchMode,
    WatchOptions, run, watch,
};
pub use wire::process_text;

/// Version of this crate, also reported by `jumelle-peer --version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Wire protocol version. Controller and peer must match.
pub const PROTOCOL_VERSION: u8 = wire::PROTOCOL;
