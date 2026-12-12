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
//! * A file present on one side only is copied to the other, in sub-folders too.
//! * A file present on both sides with the same contents is left alone.
//! * A file present on both sides with different contents is a **conflict**: both copies
//!   are kept and the path is listed in [`SyncReport::conflicts`].
//! * Deleting a file on one side does not delete it on the other: the next sync copies
//!   it back. (Propagating deletions and edits needs a persistent common state; see the
//!   roadmap.)
//! * Anything that cannot be synced (links, special files, names Windows forbids, files
//!   locked or changing during the sync...) is listed in [`SyncReport::skipped`] and the
//!   rest of the sync continues.
//!
//! # Safety
//!
//! The Linux side is treated as untrusted. Names are validated by one parser
//! ([`jumelle_path`]); every path is resolved from the root handle without following
//! links or reparse points; protected names (`.git`) are never read or written; files
//! are published atomically and never replace an existing file.

mod options;
mod peer;
mod plan;
mod protocol;
mod publish;
mod report;
mod scan;
mod session;
mod trace;
mod transfer;
mod transport;
mod tree;
mod wire;

pub use options::{
    DEFAULT_IGNORE_FILE, Direction, Durability, Progress, ProgressFn, Side, SyncOptions,
};
pub use peer::{serve, serve_peer};
pub use report::{Copied, SkipReason, Skipped, SyncReport, human_bytes};
pub use session::Session;
pub use transport::{FolderPair, Transport};

/// Version of this crate, also reported by `jumelle-peer --version`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Wire protocol version. Controller and peer must match.
pub const PROTOCOL_VERSION: u8 = wire::PROTOCOL;
