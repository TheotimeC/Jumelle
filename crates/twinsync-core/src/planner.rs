use crate::{
    path::TreePath,
    reconcile::{Decision, Disposition, Entry, Policy, Side, decide},
};
use std::collections::BTreeMap;

pub type TreeIds = [[u8; 16]; 2];

#[derive(Clone, Copy)]
pub enum Mode {
    TwoWay,
    PushOnly,
    PullOnly,
    Paused,
}

impl Mode {
    fn allows(self, source: Side) -> bool {
        matches!(
            (self, source),
            (Self::TwoWay, _) | (Self::PushOnly, Side::Beta) | (Self::PullOnly, Side::Alpha)
        )
    }
}

pub struct Observation {
    pub base: Option<Entry>,
    pub alpha: Option<Entry>,
    pub beta: Option<Entry>,
    pub policy: Policy,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Outcome {
    Record(Option<Entry>),
    Frozen,
    Queued,
    Apply {
        source: Side,
        expected: Option<Entry>,
        next: Option<Entry>,
        preserve: Disposition,
    },
}

pub struct DeletionLimit {
    pub count: usize,
    pub fraction: f64,
}

impl Default for DeletionLimit {
    fn default() -> Self {
        Self {
            count: 1000,
            fraction: 0.2,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum Halt {
    Identity,
    InvalidFraction,
}

pub struct Lot {
    pub paths: BTreeMap<TreePath, Outcome>,
    pub needs_approval: bool,
}

/// Plans one complete lot. Tree sizes are the populations of the two destination
/// trees before the cycle, including paths outside this lot.
pub fn plan(
    expected_ids: TreeIds,
    observed_ids: [Option<[u8; 16]>; 2],
    observations: BTreeMap<TreePath, Observation>,
    mode: Mode,
    sizes: [usize; 2],
    limit: DeletionLimit,
) -> Result<Lot, Halt> {
    if expected_ids.map(Some) != observed_ids {
        return Err(Halt::Identity);
    }
    if !(0.0..=1.0).contains(&limit.fraction) {
        return Err(Halt::InvalidFraction);
    }
    let mut deletions = [0usize; 2];
    let mut paths = BTreeMap::new();
    for (path, obs) in observations {
        let outcome = match decide(obs.base, obs.alpha, obs.beta, obs.policy) {
            Decision::Agreed => Outcome::Record(obs.alpha),
            Decision::Frozen => Outcome::Frozen,
            Decision::Apply { source, .. } if !mode.allows(source) => Outcome::Queued,
            Decision::Apply { source, preserve } => {
                let (index, expected, next) = match source {
                    Side::Alpha => (1, obs.beta, obs.alpha),
                    Side::Beta => (0, obs.alpha, obs.beta),
                };
                if next.is_none() {
                    deletions[index] += 1;
                }
                Outcome::Apply {
                    source,
                    expected,
                    next,
                    preserve,
                }
            }
        };
        paths.insert(path, outcome);
    }
    let needs_approval = deletions
        .into_iter()
        .zip(sizes)
        .any(|(n, size)| n > limit.count && n as f64 > size as f64 * limit.fraction);
    Ok(Lot {
        paths,
        needs_approval,
    })
}
