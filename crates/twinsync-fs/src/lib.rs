use std::collections::BTreeMap;
use twinsync_core::{
    path::TreePath,
    reconcile::{Disposition, Entry},
};

/// Metadata model for deterministic simulations. The caller supplies file hashes.
#[derive(Default)]
pub struct MemoryTree {
    entries: BTreeMap<TreePath, Entry>,
    preserved: Vec<(TreePath, Entry, Disposition)>,
    preservation_unavailable: bool,
}

impl MemoryTree {
    pub fn get(&self, path: &TreePath) -> Option<Entry> {
        self.entries.get(path).copied()
    }
    pub fn preserved(&self) -> &[(TreePath, Entry, Disposition)] {
        &self.preserved
    }

    /// External actors edit the tree independently of twinsync's retention store.
    pub fn external_edit(&mut self, path: &TreePath, entry: Option<Entry>) {
        match entry {
            Some(entry) => {
                self.entries.insert(path.clone(), entry);
            }
            None => {
                self.entries.remove(path);
            }
        }
    }

    /// Inject an unavailable retention store for subsequent apply attempts.
    pub fn set_preservation_unavailable(&mut self, unavailable: bool) {
        self.preservation_unavailable = unavailable;
    }

    pub fn replace(
        &mut self,
        path: &TreePath,
        expected: Option<Entry>,
        next: Option<Entry>,
        store: Disposition,
    ) -> Result<(), ApplyError> {
        let current = self.get(path);
        if current != expected {
            return Err(ApplyError::Changed);
        }
        if current == next {
            return Ok(());
        }
        if let Some(old) = current {
            if self.preservation_unavailable {
                return Err(ApplyError::PreservationUnavailable);
            }
            self.preserved.push((path.clone(), old, store));
        }
        match next {
            Some(entry) => {
                self.entries.insert(path.clone(), entry);
            }
            None => {
                self.entries.remove(path);
            }
        }
        Ok(())
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum ApplyError {
    Changed,
    PreservationUnavailable,
}
