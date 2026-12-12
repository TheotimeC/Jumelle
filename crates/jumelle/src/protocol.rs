//! Control messages. See [`wire`](crate::wire) for framing.
//!
//! One round, after the peer's magic:
//!
//! ```text
//! controller                                  peer
//!   Request::Sync(RoundConfig)        ->
//!                                     <-      Reply (Ready | Refused)
//!                                     <-      list<Entry>    (peer manifest)
//!                                     <-      list<Skipped>  (peer skips)
//!   list<Entry> pull, list<Entry> push ->
//!   push file data ...                ->  <-  pull file data ...   (concurrently)
//!                                     <-      list<Failure>  (push files not published)
//! ```
//!
//! The controller closes the stream to end the session. Keepalive frames may appear
//! anywhere in the peer's stream.

use crate::{Durability, SkipReason, tree::Version};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Request {
    Sync(RoundConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RoundConfig {
    /// Exclusion patterns (gitignore syntax), already merged with the ignore file.
    pub ignore: Vec<String>,
    pub max_file_size: u64,
    pub max_entries: u64,
    pub durability: Durability,
    pub workers: u16,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) enum Reply {
    Ready,
    /// The peer cannot serve this round (missing root, bad pattern...).
    Refused(String),
}

pub(crate) type Entry = (String, Version);

/// A push file the peer could not publish: index in the push list, reason, detail.
pub(crate) type Failure = (u32, SkipReason, String);
