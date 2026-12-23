//! Control messages. See [`wire`](crate::wire) for framing.
//!
//! One round, after the peer's magic:
//!
//! ```text
//! controller                                  peer
//!   Request::Sync(RoundConfig)        ->
//!                                     <-      Reply (Ready | Refused)
//!                                     <-      Identity       (peer tree identity)
//!                                     <-      list<Entry>    (peer manifest: files)
//!                                     <-      list<String>   (peer manifest: folders)
//!                                     <-      list<Skipped>  (peer skips)
//!   list<WireDisplace> displace       ->      (WSL files to move into a store)
//!   list<WireMove> moves              ->      (WSL files to rename, ADR 0012)
//!   list<String> rmdir                ->      (WSL folders to remove if empty)
//!   list<String> mkdir                ->      (WSL folders to create)
//!   list<Entry> pull, list<Entry> push ->
//!                                             peer: displace, move, rmdir, mkdir, in order
//!   push file data ...                ->  <-  pull file data ...   (concurrently)
//!                                     <-      list<DisplaceOutcome> (one per displacement)
//!                                     <-      list<MoveOutcome> (one per move)
//!                                     <-      list<Failure>  (rmdir not done)
//!                                     <-      list<Failure>  (mkdir not done)
//!                                     <-      list<Failure>  (push files not published)
//! ```
//!
//! The controller applies its own displacements, moves, folder removals and creations on the
//! Windows side while the peer applies the WSL ones, then receives the pulled files. A
//! dry run sends empty lists.
//!
//! A controller that keeps syncing can also ask the peer to watch its folder:
//!
//! ```text
//!   Request::Watch(WatchConfig)       ->
//!                                     <-      Reply::Watching (Active | Unavailable)
//!                                     <-      HINT frames, whenever something changes
//!   Request::Ping                     ->      (only between rounds)
//!                                     <-      PONG frame
//!   Request::Unwatch                  ->      (no reply)
//! ```
//!
//! In a targeted round (`RoundConfig::scope`), both sides scan only that scope.
//!
//! Between rounds, `jumelle restore` (ADR 0013) can list and restore the versions the
//! peer keeps in its stores:
//!
//! ```text
//!   Request::Preserved(PreservedQuery) ->
//!                                     <-      Reply (Ready | Refused)
//!                                     <-      list<WireKept> (only after Ready)
//!   Request::Restore(RestoreRequest)  ->
//!                                     <-      RestoreReply
//! ```
//!
//! The controller closes the stream to end the session. Keepalive, hint and pong frames
//! may appear anywhere in the peer's stream.

use crate::{Durability, SkipReason, reconcile::Store, scope::Scope, tree::Version};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Request {
    Sync(RoundConfig),
    /// Start (or restart) watching the peer's folder and sending hints.
    Watch(WatchConfig),
    /// Stop watching and sending hints. No reply.
    Unwatch,
    /// Make an idle peer answer with a PONG frame.
    Ping,
    /// List the versions kept in the peer's stores (ADR 0013).
    Preserved(PreservedQuery),
    /// Copy one kept version back into the peer's tree (ADR 0013).
    Restore(RestoreRequest),
}

/// Which kept versions to list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PreservedQuery {
    /// Only the versions of this tree path or of paths below it.
    pub prefix: Option<String>,
    /// Most versions to send; more is refused (give a narrower prefix).
    pub limit: u64,
}

/// One kept version: store, batch folder name, tree path below the batch, size.
pub(crate) type WireKept = (Store, String, String, u64);

/// Copy `.jumelle/<store>/<batch>/<path>` to the tree path `to`, never replacing anything.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RestoreRequest {
    pub store: Store,
    pub batch: String,
    pub path: String,
    pub to: String,
    pub durability: Durability,
}

/// What became of a [`RestoreRequest`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum RestoreReply {
    /// Copied: this many bytes.
    Restored(u64),
    /// The destination already holds the same content.
    AlreadyThere,
    /// No such kept version.
    NotFound,
    /// Something else is at the destination; nothing was replaced.
    Exists,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RoundConfig {
    /// Exclusion patterns (gitignore syntax), already merged with the ignore file.
    pub ignore: Vec<String>,
    pub max_file_size: u64,
    pub max_entries: u64,
    pub durability: Durability,
    pub workers: u16,
    /// Scan only these directories (a targeted round), or everything when `None`.
    pub scope: Option<Scope>,
    /// Plan only: the peer creates nothing, not even its metadata folder.
    pub dry_run: bool,
    /// Create the peer's tree identity if it has none (no agreed state yet).
    pub create_identity: bool,
    /// Prune the peer's trash after the round, with these limits.
    pub prune: Option<TrashLimits>,
}

/// Retention of the trash (SPEC §8.5).
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub(crate) struct TrashLimits {
    pub max_age_secs: u64,
    pub max_bytes: u64,
}

/// The peer's tree identity, read (or created) at the start of a round.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Identity {
    /// `.jumelle/id` does not exist.
    Missing,
    Present([u8; 16]),
    /// The metadata folder or the identity file cannot be used (a link, garbage...).
    Broken(String),
    /// Present, and no file that could be synced is in the root. Only from a peer whose
    /// store is outside the root (ADR 0027): an emptied root keeps its identity there.
    Hollow([u8; 16]),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct WatchConfig {
    /// Exclusion patterns, as in [`RoundConfig`]: excluded folders are not watched.
    pub ignore: Vec<String>,
    /// Send a keepalive frame after this long without hints; 0 for never.
    pub keepalive_ms: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum WatchStatus {
    Active,
    /// No hints will come (inotify unavailable, watch limit...); the reason is for humans.
    Unavailable(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Ready,
    /// The peer cannot serve this round (missing root, bad pattern...).
    Refused(String),
    /// Answer to [`Request::Watch`].
    Watching(WatchStatus),
}

pub(crate) type Entry = (String, Version);

/// An operation the peer could not do: index in its list, reason, detail.
pub(crate) type Failure = (u32, SkipReason, String);

/// A WSL file to move into a store: path, the version the peer's scan of this round
/// listed, and the store.
pub(crate) type WireDisplace = (String, Version, Store);

/// What became of one displacement on the peer's side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum DisplaceReply {
    /// Moved into its store, at this root-relative path (`.jumelle/...`).
    Moved(String),
    /// Something was moved to this path, but not the expected version (it changed
    /// meanwhile); it is preserved there as a conflict.
    Unexpected(String),
    /// Nothing was at the path any more: nothing to preserve.
    Gone,
    /// Left in place.
    Failed(SkipReason, String),
}

/// Index in the displacement list and its outcome.
pub(crate) type DisplaceOutcome = (u32, DisplaceReply);

/// A WSL file to rename: from, to, and the version the peer's scan of this round listed
/// at `from`. Added to protocol 4 before it was released (ADR 0012).
pub(crate) type WireMove = (String, String, Version);

/// What became of one move on the peer's side.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum MoveReply {
    /// The expected version is now at the destination.
    Moved,
    /// Something was renamed to the destination, but not the expected version (it was
    /// swapped or written meanwhile). It stays there; the next round decides.
    Unexpected,
    /// Nothing was renamed.
    Failed(SkipReason, String),
}

/// Index in the move list and its outcome.
pub(crate) type MoveOutcome = (u32, MoveReply);
