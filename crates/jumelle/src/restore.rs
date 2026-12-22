//! Versions kept in the stores, and putting one back (`jumelle restore`, ADR 0013).
//!
//! Every version a sync deletes or replaces is moved into `.jumelle/trash/<batch>/` or
//! `.jumelle/conflicts/<batch>/` on its own side (ADR 0011). [`Session::preserved`] lists
//! them on both sides, [`Session::restore`] copies one back into its side's folder without
//! ever replacing anything. The next sync then treats the restored file like any file
//! created on that side.
//!
//! [`Session::preserved`]: crate::Session::preserved
//! [`Session::restore`]: crate::Session::restore

use crate::{Side, scan::MAX_PATH, store::parse_batch_name};
use jumelle_path::TreePath;
use serde::Serialize;
use std::{cmp::Ordering, fmt, time::SystemTime};

/// One of the two stores of a side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PreservedStore {
    /// Versions a sync deleted or replaced (kept 7 days, at most 2 GiB per side).
    Trash,
    /// Versions that lost a conflict or changed during a sync (never pruned).
    Conflicts,
}

impl PreservedStore {
    /// The folder name inside `.jumelle/`, also the first part of an ID.
    pub fn name(self) -> &'static str {
        match self {
            Self::Trash => "trash",
            Self::Conflicts => "conflicts",
        }
    }
}

impl fmt::Display for PreservedStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Identifies one kept version on one side: `<store>/<batch>/<path>`, which is also where
/// it is below the side's `.jumelle/` folder, e.g.
/// `trash/20261214T153012Z-3fa9/src/main.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PreservedId {
    pub store: PreservedStore,
    /// The batch folder: the UTC time of the sync that kept it, and a random suffix.
    pub batch: String,
    /// The tree path the version had (`/`-separated).
    pub path: String,
}

impl PreservedId {
    /// Parses an ID. `None` if `text` is not one (it may be a plain path instead).
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.replace('\\', "/");
        let mut parts = text.splitn(3, '/');
        let store = match parts.next()? {
            "trash" => PreservedStore::Trash,
            "conflicts" => PreservedStore::Conflicts,
            _ => return None,
        };
        let batch = parts.next()?;
        parse_batch_name(batch)?;
        let path = parts.next()?;
        TreePath::parse(path.as_bytes(), MAX_PATH).ok()?;
        Some(Self {
            store,
            batch: batch.to_owned(),
            path: path.to_owned(),
        })
    }

    /// When the sync that kept this version ran (its batch time, UTC, to the second).
    pub fn time(&self) -> Option<SystemTime> {
        parse_batch_name(&self.batch)
    }
}

impl fmt::Display for PreservedId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.store, self.batch, self.path)
    }
}

/// A version kept in a store of one side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preserved {
    pub side: Side,
    pub id: PreservedId,
    /// Size in bytes.
    pub size: u64,
}

impl Preserved {
    /// The order of a listing: newest batch first, then side, path and store. Two versions
    /// of one listing never compare equal.
    pub fn listing_order(&self, other: &Self) -> Ordering {
        (other.id.batch.cmp(&self.id.batch))
            .then(self.side.cmp(&other.side))
            .then_with(|| self.id.path.cmp(&other.id.path))
            .then(self.id.store.cmp(&other.id.store))
    }
}

/// What [`Session::restore`](crate::Session::restore) did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreOutcome {
    /// The version was copied to its destination: this many bytes.
    Restored { bytes: u64 },
    /// The destination already holds the same content: nothing was written.
    AlreadyThere,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_reject_what_is_not_one() {
        let id = PreservedId::parse("trash/20261214T153012Z-3fa9/src/main.rs").unwrap();
        assert_eq!(id.store, PreservedStore::Trash);
        assert_eq!(id.batch, "20261214T153012Z-3fa9");
        assert_eq!(id.path, "src/main.rs");
        assert_eq!(id.to_string(), "trash/20261214T153012Z-3fa9/src/main.rs");
        assert!(id.time().is_some());
        // Copied from a Windows prompt.
        let id = PreservedId::parse(r"conflicts\20261214T153012Z-3fa9\a b\c~1").unwrap();
        assert_eq!(
            (id.store, id.path.as_str()),
            (PreservedStore::Conflicts, "a b/c~1")
        );
        for not_an_id in [
            "src/main.rs",
            "trash",
            "trash/20261214T153012Z-3fa9",
            "trash/20261214T153012Z-3fa9/",
            "trash/not-a-batch/a",
            "trash/20261332T153012Z-3fa9/a",
            "trash/20261214T153012Z-3fa9/../escape",
            "trash/20261214T153012Z-3fa9/.git/config",
            "trash/20261214T153012Z-3fa9//a",
            "Trash/20261214T153012Z-3fa9/a",
            "attic/20261214T153012Z-3fa9/a",
        ] {
            assert_eq!(PreservedId::parse(not_an_id), None, "{not_an_id}");
        }
    }
}
