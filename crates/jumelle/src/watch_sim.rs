//! Deterministic simulation of targeted rounds: random changes on both sides, hints
//! derived from them the way the watchers derive theirs, some hints dropped, and the
//! invariants that make targeted rounds sound:
//!
//! * **no extra action**: a targeted round only does what a full round would have done
//!   at that moment (never a copy, a deletion or a conflict a full scan would not report);
//! * **completeness**: when no hint was lost, after a targeted round a full scan has
//!   nothing left to copy or delete;
//! * **convergence**: whatever was lost, a full scan finishes the job, and a second one
//!   finds nothing to do.
//!
//! A failing seed is printed; rerun it with `JUMELLE_SIM_SEED=<seed>`.
//! `JUMELLE_SIM_SEEDS=<n>` runs more seeds.

use crate::{
    Session, Side, SyncOptions,
    peer::{Duplex, serve_with},
    scope::{Change, Pending, record},
};
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
    fn pick<'a>(&mut self, items: &'a [&'a str]) -> &'a str {
        items[self.below(items.len() as u64) as usize]
    }
}

const DIRS: [&str; 4] = ["a", "b", "c", "d"];
const FILES: [&str; 4] = ["f.t", "g.t", "h.t", "i.t"];

fn random_dir(rng: &mut Rng) -> String {
    let depth = rng.below(3);
    (0..depth)
        .map(|_| rng.pick(&DIRS))
        .collect::<Vec<_>>()
        .join("/")
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// The topmost ancestor directory of `dir` that does not exist yet, if any.
fn first_missing(root: &Path, dir: &str) -> Option<String> {
    let mut path = String::new();
    for part in dir.split('/').filter(|p| !p.is_empty()) {
        path = join(&path, part);
        if !root.join(&path).exists() {
            return Some(path);
        }
    }
    None
}

struct Side2 {
    root: PathBuf,
    hints: Pending,
}

impl Side2 {
    fn event(&mut self, rng: &mut Rng, lost: &mut bool, path: &str, what: Change) {
        // About one event in twelve is lost, like on a watcher that missed it.
        if rng.below(12) == 0 {
            *lost = true;
        } else {
            record(&mut self.hints, None, path, what);
        }
    }

    fn mutate(&mut self, rng: &mut Rng, lost: &mut bool, tag: u64) {
        match rng.below(10) {
            // create or overwrite a file (its folders appear with it)
            0..=4 => {
                let dir = random_dir(rng);
                let path = join(&dir, rng.pick(&FILES));
                let missing = first_missing(&self.root, &dir);
                // A file cannot be created where a directory is.
                if self.root.join(&path).is_dir()
                    || missing.is_none() && self.root.join(&dir).is_file()
                {
                    return;
                }
                if fs::create_dir_all(self.root.join(&dir)).is_err() {
                    return;
                }
                let content = format!("{}-{}", rng.below(3), tag);
                fs::write(self.root.join(&path), content).unwrap();
                match missing {
                    Some(top) => self.event(rng, lost, &top, Change::NewDir),
                    None => self.event(rng, lost, &path, Change::File),
                }
            }
            // delete a file
            5 => {
                let path = join(&random_dir(rng), rng.pick(&FILES));
                if fs::remove_file(self.root.join(&path)).is_ok() {
                    self.event(rng, lost, &path, Change::File);
                }
            }
            // a whole tree appears at once (checkout, unpacked archive)
            6 | 7 => {
                let dir = join(&random_dir(rng), rng.pick(&DIRS));
                if self.root.join(&dir).exists()
                    || first_missing(&self.root, &dir) != Some(dir.clone())
                {
                    // keep it simple: only into an existing parent
                    let parent = dir.rsplit_once('/').map_or("", |(p, _)| p);
                    if self.root.join(&dir).exists() || !self.root.join(parent).is_dir() {
                        return;
                    }
                }
                let staging = self.root.parent().unwrap().join(format!("staging-{tag}"));
                for sub in ["", "x", "x/y"] {
                    fs::create_dir_all(staging.join(sub)).unwrap();
                    fs::write(staging.join(sub).join("n.t"), format!("tree-{tag}-{sub}")).unwrap();
                }
                if fs::rename(&staging, self.root.join(&dir)).is_ok() {
                    self.event(rng, lost, &dir, Change::NewDir);
                }
            }
            // rename a directory
            8 => {
                let from = join(&random_dir(rng), rng.pick(&DIRS));
                let to = join(&random_dir(rng), rng.pick(&DIRS));
                let target_parent = to.rsplit_once('/').map_or("", |(p, _)| p);
                if from == to
                    || to.starts_with(&format!("{from}/"))
                    || !self.root.join(&from).is_dir()
                    || self.root.join(&to).exists()
                    || !self.root.join(target_parent).is_dir()
                {
                    return;
                }
                if fs::rename(self.root.join(&from), self.root.join(&to)).is_ok() {
                    self.event(rng, lost, &from, Change::Gone);
                    self.event(rng, lost, &to, Change::NewDir);
                }
            }
            // delete a directory
            _ => {
                let dir = join(&random_dir(rng), rng.pick(&DIRS));
                if !dir.is_empty()
                    && self.root.join(&dir).is_dir()
                    && fs::remove_dir_all(self.root.join(&dir)).is_ok()
                {
                    self.event(rng, lost, &dir, Change::Gone);
                }
            }
        }
    }
}

/// What a round wrote: copies and deletions (`(path, side, deleted)`), and conflicts. A
/// move counts as the deletion of its source and the copy of its destination, which is
/// what it replaces (a targeted round that sees only half of a move does that half).
fn actions(r: &crate::SyncReport) -> (BTreeSet<(String, Side, bool)>, BTreeSet<String>) {
    let copies = r.copied.iter().map(|c| (c.path.clone(), c.to, false));
    let deletions = r.deleted.iter().map(|d| (d.path.clone(), d.side, true));
    let moves = r.moved.iter().flat_map(|m| {
        [
            (m.from.clone(), m.side, true),
            (m.to.clone(), m.side, false),
        ]
    });
    (
        copies.chain(deletions).chain(moves).collect(),
        r.conflicts.iter().cloned().collect(),
    )
}

fn run(seed: u64) -> io::Result<()> {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let tmp = tempfile::tempdir()?;
    let (windows, wsl) = (tmp.path().join("windows"), tmp.path().join("wsl"));
    fs::create_dir(&windows)?;
    fs::create_dir(&wsl)?;
    let (from_peer, to_controller) = io::pipe()?;
    let (from_controller, to_peer) = io::pipe()?;
    let root = wsl.clone();
    let peer = std::thread::spawn(move || {
        serve_with(
            &root,
            None,
            from_controller,
            to_controller,
            Duplex::Full,
            None,
            None,
        )
    });
    let mut session = Session::from_streams(&windows, from_peer, to_peer, SyncOptions::default())?;
    // Conflicts stay frozen: with a resolving policy, a conflict found by the first sync
    // (which never resolves) is resolved by the next round, which is not what this
    // simulation checks.
    let real = SyncOptions::default().conflicts(crate::ConflictPolicy::Freeze);
    let dry = real.clone().dry_run(true);
    let mut sides = [
        Side2 {
            root: windows.clone(),
            hints: Pending::default(),
        },
        Side2 {
            root: wsl.clone(),
            hints: Pending::default(),
        },
    ];
    let mut lost = false;
    for step in 0..30u64 {
        for _ in 0..1 + rng.below(4) {
            let i = rng.below(2) as usize;
            sides[i].mutate(&mut rng, &mut lost, step * 10 + i as u64);
        }
        if rng.below(3) != 0 {
            continue;
        }
        // What would a full round do right now?
        session.set_options(dry.clone());
        let full = session.sync()?;
        session.set_options(real.clone());
        let (full_copies, full_conflicts) = actions(&full);

        let mut hints = std::mem::take(&mut sides[0].hints);
        hints.merge(&std::mem::take(&mut sides[1].hints));
        let report = if hints.everything || rng.below(8) == 0 {
            session.sync()?
        } else {
            session.sync_scoped(Some(&hints.scope))?
        };
        let (copies, conflicts) = actions(&report);
        assert!(
            copies.is_subset(&full_copies),
            "seed {seed} step {step}: extra copies {copies:?} vs {full_copies:?}"
        );
        assert!(
            conflicts.is_subset(&full_conflicts),
            "seed {seed} step {step}: extra conflicts"
        );
        if !report.targeted {
            lost = false;
        }
        if !lost {
            session.set_options(dry.clone());
            let after = session.sync()?;
            session.set_options(real.clone());
            assert!(
                after.copied.is_empty() && after.deleted.is_empty() && after.moved.is_empty(),
                "seed {seed} step {step}: hints were complete but {:?} {:?} was left to do \
                 (scope {:?})",
                after.copied,
                after.deleted,
                hints.scope
            );
        }
    }
    // Whatever was lost, a full round finishes the job.
    session.sync()?;
    session.set_options(dry);
    let last = session.sync()?;
    assert!(
        last.copied.is_empty() && last.deleted.is_empty() && last.moved.is_empty(),
        "seed {seed}: not converged"
    );
    drop(session);
    peer.join().unwrap()?;
    Ok(())
}

#[test]
fn targeted_rounds_are_sound_and_full_rounds_converge() -> io::Result<()> {
    if let Some(seed) = std::env::var("JUMELLE_SIM_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return run(seed);
    }
    let seeds: u64 = std::env::var("JUMELLE_SIM_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(6);
    for seed in 1..=seeds {
        run(seed)?;
    }
    Ok(())
}
