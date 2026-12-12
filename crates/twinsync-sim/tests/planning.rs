use std::collections::BTreeMap;
use twinsync_core::{path::TreePath, planner::*, reconcile::*};

#[test]
fn deletion_requires_identity_direction_and_approval() {
    let ids = [[1; 16], [2; 16]];
    let path = TreePath::parse(b"only-file", 4096).unwrap();
    let run = |observed, mode| {
        let version = Some(Entry::File([7; 32]));
        let observations = BTreeMap::from([(
            path.clone(),
            Observation {
                base: version,
                alpha: None,
                beta: version,
                policy: Policy::AlphaWins,
            },
        )]);
        plan(
            ids,
            observed,
            observations,
            mode,
            [0, 1],
            DeletionLimit {
                count: 0,
                fraction: 0.2,
            },
        )
    };
    assert!(matches!(
        run([Some(ids[0]), None], Mode::TwoWay),
        Err(Halt::Identity)
    ));
    let queued = run(ids.map(Some), Mode::PushOnly).unwrap();
    assert_eq!(queued.paths[&path], Outcome::Queued);
    assert!(!queued.needs_approval);
    let pending = run(ids.map(Some), Mode::TwoWay).unwrap();
    assert!(pending.needs_approval);
    assert!(matches!(
        pending.paths[&path],
        Outcome::Apply {
            next: None,
            preserve: Disposition::Trash,
            ..
        }
    ));
}
