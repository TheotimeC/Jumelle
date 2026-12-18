//! Deterministic model-based simulation of [`reconcile`](crate::reconcile).
//!
//! Two in-memory trees (Windows is case-insensitive, WSL is not), each with a trash and a
//! conflicts store. Each step makes random changes on either side (create, edit, delete,
//! rename, folder moves, folders, file <-> folder, case-only renames, the same edit on
//! both sides),
//! then runs a round: reconcile, a model executor that applies the actions in the
//! documented order with the real preconditions (displace or move only the expected
//! version, move and publish without replacing, remove a folder only if empty,
//! case-insensitive names on Windows),
//! then `next_agreed`. Faults: a crash applies a random prefix of the actions and keeps
//! the previous agreed state; a concurrent change lands between the scan and the apply;
//! the agreed state is sometimes lost (reset).
//!
//! Checked after every round:
//!
//! * **I1 no loss**: every version a side ever held is still on that side, in one of its
//!   stores, or was removed by an outside writer;
//! * **executability**: without a concurrent change, every planned action succeeds,
//!   except where *hidden* entries (excluded or unsyncable content, which no scan lists)
//!   keep a folder from being removed: that folder is released from the agreed state
//!   ([`released_folders`]), as the controller does, and reported;
//! * **I6**: no side loses more files than the threshold unless approved;
//! * **0.2 compatibility**: without agreed state, the files decided match `plan()`.
//!
//! And on a copy of the world, with no more outside changes:
//!
//! * **I2 convergence**: after two rounds both trees are equal, except paths reported
//!   (skipped, or frozen conflicts);
//! * **I3 idempotence**: a third round has nothing to do;
//! * **propagation**: from a clean converged state, changes made on one side only are
//!   mirrored exactly by one round (except paths reported).
//!
//! A failing seed is printed; rerun it with `JUMELLE_RECONCILE_SEED=<seed>`.
//! `JUMELLE_RECONCILE_SEEDS=<n>` runs more seeds (ignored test `reconcile_sim_long`), with
//! `JUMELLE_RECONCILE_STEPS=<n>` steps each (default 50).

use crate::{
    Direction, Side, SkipReason, Skipped,
    apply::NOT_EMPTY,
    plan::{Protection, ancestors, fold, plan},
    reconcile::{
        Actions, Agreed, Displace, Inputs, MassDelete, Move, Policy, SideView, Store, next_agreed,
        reconcile, released_folders,
    },
    scan::Manifest,
    scope::{Pending, Scope},
    settle::KEPT_FOLDER,
    tree::Version,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

/// What the runs exercised, printed by the tests (`--nocapture`).
#[derive(Default)]
struct Stats {
    rounds: AtomicUsize,
    first_sync_compared: AtomicUsize,
    actions: AtomicUsize,
    displaced_trash: AtomicUsize,
    displaced_conflicts: AtomicUsize,
    moves: AtomicUsize,
    rmdirs: AtomicUsize,
    conflicts: AtomicUsize,
    mass_held: AtomicUsize,
    crashes: AtomicUsize,
    refused_concurrent: AtomicUsize,
    one_sided_checked: AtomicUsize,
    released: AtomicUsize,
}

static STATS: Stats = Stats {
    rounds: AtomicUsize::new(0),
    first_sync_compared: AtomicUsize::new(0),
    actions: AtomicUsize::new(0),
    displaced_trash: AtomicUsize::new(0),
    displaced_conflicts: AtomicUsize::new(0),
    moves: AtomicUsize::new(0),
    rmdirs: AtomicUsize::new(0),
    conflicts: AtomicUsize::new(0),
    mass_held: AtomicUsize::new(0),
    crashes: AtomicUsize::new(0),
    refused_concurrent: AtomicUsize::new(0),
    one_sided_checked: AtomicUsize::new(0),
    released: AtomicUsize::new(0),
};

fn count(counter: &AtomicUsize, n: usize) {
    counter.fetch_add(n, Relaxed);
}

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
    fn pick<T: Clone>(&mut self, items: &[T]) -> Option<T> {
        if items.is_empty() {
            None
        } else {
            Some(items[self.below(items.len())].clone())
        }
    }
}

fn ver(id: u32) -> Version {
    let mut hash = [0; 32];
    hash[..4].copy_from_slice(&id.to_le_bytes());
    Version {
        len: u64::from(id),
        hash,
    }
}

fn id_of(v: &Version) -> u32 {
    v.len as u32
}

fn under(path: &str, dir: &str) -> bool {
    path.len() > dir.len() && path.starts_with(dir) && path.as_bytes()[dir.len()] == b'/'
}

#[derive(Clone, Default)]
struct ModelSide {
    files: BTreeMap<String, u32>,
    dirs: BTreeSet<String>,
    trash: Vec<(String, u32)>,
    conflicts: Vec<(String, u32)>,
    insensitive: bool,
    /// Every version this side ever held.
    ever: BTreeSet<u32>,
    /// Versions removed or overwritten by outside writers.
    outside_removed: BTreeSet<u32>,
    /// Entries no scan lists (excluded or unsyncable files): they keep their folder from
    /// being removed, and the sync never touches them.
    hidden: BTreeSet<String>,
}

impl ModelSide {
    fn exists(&self, path: &str) -> bool {
        self.files.contains_key(path) || self.dirs.contains(path)
    }

    fn file_above(&self, path: &str) -> bool {
        ancestors(path).any(|a| self.files.contains_key(a))
    }

    /// On a case-insensitive side: some prefix of `path` names an existing entry with
    /// another spelling.
    fn case_clash(&self, path: &str) -> bool {
        if !self.insensitive {
            return false;
        }
        ancestors(path).chain(std::iter::once(path)).any(|prefix| {
            let f = fold(prefix);
            self.files
                .keys()
                .chain(&self.dirs)
                .any(|e| e.len() == prefix.len() && e != prefix && fold(e) == f)
        })
    }

    fn can_create_file(&self, path: &str) -> bool {
        !self.dirs.contains(path) && !self.file_above(path) && !self.case_clash(path)
    }

    fn add_parents(&mut self, path: &str) {
        for a in ancestors(path) {
            self.dirs.insert(a.to_owned());
        }
    }

    fn write(&mut self, path: &str, id: u32) {
        if let Some(old) = self.files.insert(path.to_owned(), id) {
            self.outside_removed.insert(old);
        }
        self.add_parents(path);
        self.ever.insert(id);
    }

    fn remove_file(&mut self, path: &str) -> Option<u32> {
        let id = self.files.remove(path)?;
        self.outside_removed.insert(id);
        Some(id)
    }

    fn remove_tree(&mut self, dir: &str) {
        let doomed: Vec<String> = self
            .files
            .keys()
            .filter(|p| under(p, dir))
            .cloned()
            .collect();
        for p in doomed {
            self.remove_file(&p);
        }
        self.dirs.retain(|d| d != dir && !under(d, dir));
        self.hidden.retain(|h| !under(h, dir));
    }

    /// Renames the hidden entries below `from` to below `to`.
    fn move_hidden(&mut self, from: &str, to: &str) {
        let moved: Vec<String> = self
            .hidden
            .iter()
            .filter(|h| under(h, from))
            .cloned()
            .collect();
        for h in moved {
            self.hidden.remove(&h);
            self.hidden.insert(format!("{to}{}", &h[from.len()..]));
        }
    }

    fn manifest(&self) -> Manifest {
        self.files
            .iter()
            .map(|(p, id)| (p.clone(), ver(*id)))
            .collect()
    }

    /// What a scan of `scope` (everything if `None`) reports: the covered entries and
    /// the folders above them.
    fn view(&self, scope: Option<&Scope>) -> (Manifest, BTreeSet<String>) {
        let Some(scope) = scope else {
            return (self.manifest(), self.dirs.clone());
        };
        let files: Manifest = self
            .files
            .iter()
            .filter(|(p, _)| scope.covers(p))
            .map(|(p, id)| (p.clone(), ver(*id)))
            .collect();
        let mut dirs: BTreeSet<String> = self
            .dirs
            .iter()
            .filter(|d| scope.covers(d))
            .cloned()
            .collect();
        // The folders the scan started from, when they exist.
        dirs.extend(
            scope
                .items()
                .map(|(d, _)| d)
                .filter(|d| self.dirs.contains(*d))
                .map(str::to_owned),
        );
        let above: Vec<String> = files
            .keys()
            .chain(&dirs)
            .flat_map(|p| ancestors(p).map(str::to_owned))
            .collect();
        dirs.extend(above);
        (files, dirs)
    }

    fn derived_dirs(&self) -> BTreeSet<String> {
        self.files
            .keys()
            .flat_map(|p| ancestors(p).map(str::to_owned))
            .collect()
    }

    fn check_no_loss(&self, side: &str) -> Result<(), String> {
        let live: BTreeSet<u32> = self
            .files
            .values()
            .chain(self.trash.iter().map(|(_, id)| id))
            .chain(self.conflicts.iter().map(|(_, id)| id))
            .copied()
            .collect();
        for id in &self.ever {
            if !live.contains(id) && !self.outside_removed.contains(id) {
                return Err(format!("I1: version {id} lost on {side}"));
            }
        }
        Ok(())
    }

    // Executor operations. `Err` is a refused action.

    fn displace(&mut self, d: &Displace) -> Result<(), String> {
        if self.files.get(&d.path) != Some(&id_of(&d.expected)) {
            return Err(format!("displace {}: not the expected version", d.path));
        }
        let id = self.files.remove(&d.path).unwrap_or_default();
        match d.store {
            Store::Trash => self.trash.push((d.path.clone(), id)),
            Store::Conflicts => self.conflicts.push((d.path.clone(), id)),
        }
        Ok(())
    }

    /// A rename by handle: only the expected version, never over an existing entry
    /// (case-insensitively on Windows, except the source itself), the destination's
    /// folders created as needed.
    fn mv(&mut self, m: &Move) -> Result<(), String> {
        if self.files.get(&m.from) != Some(&id_of(&m.expected)) {
            return Err(format!("move {}: not the expected version", m.from));
        }
        let id = self.files.remove(&m.from).unwrap_or_default();
        let refused = if self.exists(&m.to) {
            Some("exists")
        } else if self.file_above(&m.to) {
            Some("a file is above")
        } else if self.case_clash(&m.to) {
            Some("case clash")
        } else {
            None
        };
        if let Some(why) = refused {
            self.files.insert(m.from.clone(), id);
            return Err(format!("move {} -> {}: {why}", m.from, m.to));
        }
        self.add_parents(&m.to);
        self.files.insert(m.to.clone(), id);
        Ok(())
    }

    fn rmdir(&mut self, path: &str) -> Result<(), String> {
        if !self.dirs.contains(path) {
            return Err(format!("rmdir {path}: not a folder"));
        }
        if self.files.keys().chain(&self.dirs).any(|e| under(e, path)) {
            return Err(format!("rmdir {path}: not empty"));
        }
        if self.hidden.iter().any(|e| under(e, path)) {
            return Err(format!("{HIDDEN_ONLY}: rmdir {path}"));
        }
        self.dirs.remove(path);
        Ok(())
    }

    fn mkdir(&mut self, path: &str) -> Result<(), String> {
        if self.dirs.contains(path) {
            return Ok(());
        }
        if self.files.contains_key(path) || self.file_above(path) {
            return Err(format!("mkdir {path}: a file is in the way"));
        }
        if self.case_clash(path) {
            return Err(format!("mkdir {path}: case clash"));
        }
        self.add_parents(path);
        self.dirs.insert(path.to_owned());
        Ok(())
    }

    fn publish(&mut self, path: &str, v: &Version) -> Result<(), String> {
        if self.exists(path) {
            return Err(format!("publish {path}: exists"));
        }
        if self.file_above(path) {
            return Err(format!("publish {path}: a file is above"));
        }
        if self.case_clash(path) {
            return Err(format!("publish {path}: case clash"));
        }
        self.add_parents(path);
        self.files.insert(path.to_owned(), id_of(v));
        self.ever.insert(id_of(v));
        Ok(())
    }
}

const NAMES: &[&str] = &["a", "A", "b", "c", "jumelle.toml"];

/// Prefix of the error of a folder removal refused only because of hidden entries.
const HIDDEN_ONLY: &str = "not empty (hidden entries)";

fn random_path(rng: &mut Rng) -> String {
    let depth = 1 + rng.below(3);
    (0..depth)
        .map(|i| {
            // The protected name mostly as a leaf, and rarely.
            let n = if i + 1 == depth && rng.chance(5) {
                4
            } else {
                rng.below(4)
            };
            NAMES[n]
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn toggle_case(path: &str) -> String {
    let (head, leaf) = match path.rsplit_once('/') {
        Some((h, l)) => (format!("{h}/"), l),
        None => (String::new(), path),
    };
    let mut chars = leaf.chars();
    let first = chars.next().map_or(String::new(), |c| {
        if c.is_uppercase() {
            c.to_lowercase().collect()
        } else {
            c.to_uppercase().collect()
        }
    });
    format!("{head}{first}{}", chars.as_str())
}

#[derive(Clone)]
struct World {
    w: ModelSide,
    l: ModelSide,
    agreed: Option<Agreed>,
    policy: Policy,
    protection: Rc<Protection>,
    mass: MassDelete,
    next_id: u32,
    /// What watchers would have reported since the last round.
    hints: Pending,
    log: Vec<String>,
}

/// What a watcher reports for one change.
enum Hint {
    File(String),
    NewDir(String),
    Gone(String),
}

/// The hint for writing a file at `path` (or creating a folder there, with `dir`).
fn created(m: &ModelSide, path: &str, dir: bool) -> Hint {
    match ancestors(path).find(|a| !m.dirs.contains(*a)) {
        Some(top) => Hint::NewDir(top.to_owned()),
        None if dir => Hint::NewDir(path.to_owned()),
        None => Hint::File(path.to_owned()),
    }
}

#[derive(Clone, Copy)]
struct Round {
    direction: Direction,
    allow: bool,
    crash: bool,
    concurrent: bool,
    /// A targeted round over the hints (full if the hints overflowed).
    scoped: bool,
}

impl Round {
    fn clean(allow: bool) -> Self {
        Self {
            direction: Direction::Both,
            allow,
            crash: false,
            concurrent: false,
            scoped: false,
        }
    }
}

impl World {
    fn new(rng: &mut Rng) -> Self {
        let policy = [Policy::AlphaWins, Policy::BetaWins, Policy::Freeze][rng.below(3)];
        Self {
            w: ModelSide {
                insensitive: true,
                ..ModelSide::default()
            },
            l: ModelSide::default(),
            agreed: None,
            policy,
            protection: Rc::new(Protection::new(&["jumelle.toml"]).unwrap()),
            mass: MassDelete {
                count: 2 + rng.below(3),
                fraction: 0.2,
            },
            next_id: 1,
            hints: Pending::default(),
            log: vec![format!("policy {policy:?}")],
        }
    }

    fn fresh(&mut self) -> u32 {
        self.next_id += 1;
        self.next_id
    }

    fn side(&mut self, windows: bool) -> &mut ModelSide {
        if windows { &mut self.w } else { &mut self.l }
    }

    /// One outside change on one side.
    fn outside(&mut self, rng: &mut Rng, windows: bool) {
        let id = self.fresh();
        let name = if windows { "windows" } else { "wsl" };
        let m = self.side(windows);
        let files: Vec<String> = m.files.keys().cloned().collect();
        let dirs: Vec<String> = m.dirs.iter().cloned().collect();
        let mut hints = Vec::new();
        let what = match rng.below(10) {
            0 | 1 => {
                let p = rng
                    .pick(&files)
                    .filter(|_| rng.chance(40))
                    .unwrap_or_else(|| random_path(rng));
                if !m.can_create_file(&p) {
                    return;
                }
                hints.push(created(m, &p, false));
                m.write(&p, id);
                format!("write {p}={id}")
            }
            2 => {
                let Some(p) = rng.pick(&files) else { return };
                m.remove_file(&p);
                hints.push(Hint::File(p.clone()));
                format!("rm {p}")
            }
            3 => {
                let Some(from) = rng.pick(&files) else { return };
                let to = random_path(rng);
                let Some(content) = m.files.remove(&from) else {
                    return;
                };
                if m.exists(&to) || !m.can_create_file(&to) {
                    m.files.insert(from, content);
                    return;
                }
                hints.push(Hint::File(from.clone()));
                hints.push(created(m, &to, false));
                m.write(&to, content);
                format!("mv {from} {to}")
            }
            9 => {
                // An excluded or unsyncable entry appears in a folder (a build output, a
                // link), or one goes away. No scan sees it, so no hint either.
                if rng.chance(30)
                    && let Some(h) = rng.pick(&m.hidden.iter().cloned().collect::<Vec<_>>())
                {
                    m.hidden.remove(&h);
                    format!("rm hidden {h}")
                } else {
                    let Some(d) = rng.pick(&dirs) else { return };
                    let h = format!("{d}/junk~");
                    m.hidden.insert(h.clone());
                    format!("hidden {h}")
                }
            }
            8 => {
                // Move a whole folder (git mv, refactor).
                let Some(from) = rng.pick(&dirs) else { return };
                let to = random_path(rng);
                if to == from || under(&to, &from) || m.exists(&to) || m.file_above(&to) {
                    return;
                }
                let moved_files: Vec<(String, u32)> = m
                    .files
                    .iter()
                    .filter(|(p, _)| under(p, &from))
                    .map(|(p, id)| (p.clone(), *id))
                    .collect();
                let moved_dirs: Vec<String> = m
                    .dirs
                    .iter()
                    .filter(|d| **d == from || under(d, &from))
                    .cloned()
                    .collect();
                for (p, _) in &moved_files {
                    m.files.remove(p);
                }
                for d in &moved_dirs {
                    m.dirs.remove(d);
                }
                if m.case_clash(&to) || m.file_above(&to) {
                    for (p, id) in moved_files {
                        m.files.insert(p, id);
                    }
                    m.dirs.extend(moved_dirs);
                    return;
                }
                hints.push(Hint::Gone(from.clone()));
                hints.push(created(m, &to, true));
                let rename = |p: &str| format!("{to}{}", &p[from.len()..]);
                m.add_parents(&to);
                for d in &moved_dirs {
                    m.dirs.insert(rename(d));
                }
                for (p, id) in &moved_files {
                    m.files.insert(rename(p), *id);
                }
                m.move_hidden(&from, &to);
                format!("mv -r {from} {to}")
            }
            4 => {
                let p = random_path(rng);
                if m.exists(&p) || m.file_above(&p) || m.case_clash(&p) {
                    return;
                }
                hints.push(created(m, &p, true));
                m.add_parents(&p);
                m.dirs.insert(p.clone());
                format!("mkdir {p}")
            }
            5 => {
                let Some(d) = rng.pick(&dirs) else { return };
                m.remove_tree(&d);
                hints.push(Hint::Gone(d.clone()));
                format!("rm -r {d}")
            }
            6 => {
                // File <-> folder.
                if rng.chance(50) {
                    let Some(p) = rng.pick(&files) else { return };
                    m.remove_file(&p);
                    m.dirs.insert(p.clone());
                    let child = format!("{p}/b");
                    m.write(&child, id);
                    hints.push(Hint::Gone(p.clone()));
                    format!("file->dir {p} (+{child}={id})")
                } else {
                    let Some(d) = rng.pick(&dirs) else { return };
                    m.remove_tree(&d);
                    m.write(&d, id);
                    hints.push(Hint::Gone(d.clone()));
                    format!("dir->file {d}={id}")
                }
            }
            _ => {
                // Case-only rename of the last component.
                let all: Vec<String> = files.iter().chain(&dirs).cloned().collect();
                let Some(from) = rng.pick(&all) else { return };
                let to = toggle_case(&from);
                if to == from || m.exists(&to) {
                    return;
                }
                let moved_files: Vec<(String, u32)> = m
                    .files
                    .iter()
                    .filter(|(p, _)| **p == from || under(p, &from))
                    .map(|(p, id)| (p.clone(), *id))
                    .collect();
                let moved_dirs: Vec<String> = m
                    .dirs
                    .iter()
                    .filter(|d| **d == from || under(d, &from))
                    .cloned()
                    .collect();
                for (p, _) in &moved_files {
                    m.files.remove(p);
                }
                for d in &moved_dirs {
                    m.dirs.remove(d);
                }
                let rename = |p: &str| format!("{to}{}", &p[from.len()..]);
                if m.case_clash(&to) || m.file_above(&to) {
                    // Put it back: the new spelling clashes with something else.
                    for (p, id) in moved_files {
                        m.files.insert(p, id);
                    }
                    m.dirs.extend(moved_dirs);
                    return;
                }
                for d in &moved_dirs {
                    m.dirs.insert(rename(d));
                }
                for (p, id) in &moved_files {
                    m.files.insert(rename(p), *id);
                }
                m.add_parents(&to);
                m.move_hidden(&from, &to);
                hints.push(Hint::Gone(from.clone()));
                hints.push(Hint::NewDir(to.clone()));
                format!("case-mv {from} {to}")
            }
        };
        self.log.push(format!("{name}: {what}"));
        self.hint(hints);
    }

    fn hint(&mut self, hints: Vec<Hint>) {
        for h in hints {
            match h {
                Hint::File(p) => self.hints.file(&p),
                Hint::NewDir(p) => self.hints.new_dir(&p),
                Hint::Gone(p) => self.hints.gone(&p),
            }
        }
    }

    /// The same new content written on both sides.
    fn same_edit(&mut self, rng: &mut Rng) {
        let p = random_path(rng);
        if !self.w.can_create_file(&p) || !self.l.can_create_file(&p) {
            return;
        }
        let id = self.fresh();
        let hints = vec![created(&self.w, &p, false), created(&self.l, &p, false)];
        self.w.write(&p, id);
        self.l.write(&p, id);
        self.hint(hints);
        self.log.push(format!("both: write {p}={id}"));
    }

    fn round(&mut self, rng: &mut Rng, round: Round) -> Result<Actions, String> {
        let scope: Option<Scope> =
            (round.scoped && !self.hints.everything).then(|| self.hints.scope.clone());
        // The scan consumes the hints; a crash before the state is saved keeps them.
        let old_hints = std::mem::take(&mut self.hints);
        let ((wf, wd), (lf, ld)) = (self.w.view(scope.as_ref()), self.l.view(scope.as_ref()));
        let agreed = self.agreed.clone();
        let protection = Rc::clone(&self.protection);
        let inputs = Inputs {
            agreed: agreed.as_ref(),
            windows: SideView {
                files: &wf,
                dirs: &wd,
            },
            wsl: SideView {
                files: &lf,
                dirs: &ld,
            },
            direction: round.direction,
            policy: self.policy,
            protection: &protection,
            scope: scope.as_ref(),
            mass: self.mass,
            allow_mass_delete: round.allow,
        };
        let mut actions = reconcile(&inputs);
        count(&STATS.rounds, 1);
        count(&STATS.actions, action_count(&actions));
        count(&STATS.conflicts, actions.conflicts.len());
        count(
            &STATS.rmdirs,
            actions.rmdir_windows.len() + actions.rmdir_wsl.len(),
        );
        count(
            &STATS.moves,
            actions.move_windows.len() + actions.move_wsl.len(),
        );
        for d in actions.displace_windows.iter().chain(&actions.displace_wsl) {
            match d.store {
                Store::Trash => count(&STATS.displaced_trash, 1),
                Store::Conflicts => count(&STATS.displaced_conflicts, 1),
            }
        }
        count(
            &STATS.mass_held,
            actions
                .skipped
                .iter()
                .filter(|s| s.reason == SkipReason::MassDeletion)
                .count(),
        );

        if scope.is_none()
            && self.agreed.is_none()
            && wd == self.w.derived_dirs()
            && ld == self.l.derived_dirs()
        {
            let p = plan(&wf, &lf, round.direction, &protection);
            count(&STATS.first_sync_compared, 1);
            if (&p.pull, &p.push, &p.conflicts, &p.skipped)
                != (
                    &actions.pull,
                    &actions.push,
                    &actions.conflicts,
                    &actions.skipped,
                )
            {
                return Err(format!(
                    "first sync differs from plan():\n plan {p:?}\n reconcile {actions:?}"
                ));
            }
        }
        if !round.allow
            && let Some(agreed) = &agreed
        {
            let limit = self.mass.threshold(agreed.files.len());
            for (name, list, copied, mkdirs) in [
                (
                    "windows",
                    &actions.displace_windows,
                    &actions.pull,
                    &actions.mkdir_windows,
                ),
                (
                    "wsl",
                    &actions.displace_wsl,
                    &actions.push,
                    &actions.mkdir_wsl,
                ),
            ] {
                let deleted = list
                    .iter()
                    .filter(|d| {
                        !copied.iter().any(|(p, _)| *p == d.path) && !mkdirs.contains(&d.path)
                    })
                    .count();
                if deleted > limit {
                    return Err(format!("I6: {deleted} deletions on {name}, limit {limit}"));
                }
            }
        }
        if self.agreed.is_none()
            && !(actions.displace_windows.is_empty()
                && actions.displace_wsl.is_empty()
                && actions.move_windows.is_empty()
                && actions.move_wsl.is_empty())
        {
            return Err("displacement or move without agreed state".into());
        }

        if round.concurrent {
            let windows = rng.chance(50);
            self.outside(rng, windows);
            self.log.push("  (concurrent with the round)".into());
        }
        let strict = !round.concurrent;
        let total = action_count(&actions);
        let limit = if round.crash {
            rng.below(total + 1)
        } else {
            total
        };
        let (failed, reported) = self.apply(&actions, limit, strict).map_err(|e| {
            let ids = |m: &Manifest| -> Vec<(String, u64)> {
                m.iter().map(|(p, v)| (p.clone(), v.len)).collect()
            };
            format!(
                "{e}
 scope {:?}
 real windows {:?} {:?}
 real wsl {:?} {:?}
                  windows {:?} {:?}
 wsl {:?} {:?}
 agreed {:?}
 actions {:?}",
                scope,
                self.w.files,
                self.w.dirs,
                self.l.files,
                self.l.dirs,
                ids(&wf),
                wd,
                ids(&lf),
                ld,
                agreed.as_ref().map(|a| (ids(&a.files), &a.dirs)),
                (
                    &actions.displace_windows,
                    &actions.displace_wsl,
                    &actions.move_windows,
                    &actions.move_wsl,
                    &actions.rmdir_windows,
                    &actions.rmdir_wsl,
                    &actions.mkdir_windows,
                    &actions.mkdir_wsl,
                    ids(&actions.pull.iter().cloned().collect()),
                    ids(&actions.push.iter().cloned().collect()),
                    &actions.skipped
                ),
            )
        })?;
        count(&STATS.crashes, usize::from(round.crash));
        // Reported as the controller does (a released folder only this once).
        actions.skipped.extend(reported);
        count(&STATS.refused_concurrent, failed.len());
        self.log.push(format!(
            "round {:?}{} allow={} crash={} -> {} actions{}{}",
            round.direction,
            match &scope {
                Some(s) => format!(" scope {:?} {:?}", s.shallow, s.deep),
                None => String::new(),
            },
            round.allow,
            round.crash,
            total,
            if round.crash {
                format!(" (crashed after {limit})")
            } else {
                String::new()
            },
            if failed.is_empty() {
                String::new()
            } else {
                format!(" failed {failed:?}")
            }
        ));
        if round.crash {
            self.hints.merge(&old_hints);
        } else {
            self.agreed = Some(next_agreed(&inputs, &actions, &failed));
        }
        self.w.check_no_loss("windows")?;
        self.l.check_no_loss("wsl")?;
        if !round.crash && !round.concurrent && round.direction == Direction::Both {
            self.check_conflict_winners(&actions, &wf, &lf, agreed.is_none())?;
        }
        Ok(actions)
    }

    /// A file conflict decided by the policy leaves the winner on both sides and the
    /// loser in the loser's conflicts store.
    fn check_conflict_winners(
        &self,
        a: &Actions,
        wf: &Manifest,
        lf: &Manifest,
        first: bool,
    ) -> Result<(), String> {
        for path in &a.conflicts {
            let (Some(w), Some(l)) = (wf.get(path), lf.get(path)) else {
                continue;
            };
            // Reported instead (a protected file restored from Windows, a refused copy).
            if a.skipped.iter().any(|s| s.path == *path) {
                continue;
            }
            // Without agreed state conflicts are left alone, as in 0.2.
            let policy = if first { Policy::Freeze } else { self.policy };
            let (winner, loser, loser_side) = match policy {
                Policy::AlphaWins => (w, l, &self.l),
                Policy::BetaWins => (l, w, &self.w),
                Policy::Freeze => {
                    if self.w.files.get(path) != Some(&id_of(w))
                        || self.l.files.get(path) != Some(&id_of(l))
                    {
                        return Err(format!("frozen conflict {path} was written"));
                    }
                    continue;
                }
            };
            let both = (self.w.files.get(path), self.l.files.get(path));
            if both != (Some(&id_of(winner)), Some(&id_of(winner))) {
                return Err(format!(
                    "conflict {path}: winner {} expected on both sides, found {both:?}",
                    id_of(winner)
                ));
            }
            if !loser_side
                .conflicts
                .iter()
                .any(|(p, id)| p == path && *id == id_of(loser))
            {
                return Err(format!(
                    "conflict {path}: loser {} not preserved",
                    id_of(loser)
                ));
            }
        }
        Ok(())
    }

    /// Applies the first `limit` actions in the documented order.
    fn apply(
        &mut self,
        a: &Actions,
        limit: usize,
        strict: bool,
    ) -> Result<(HashSet<String>, Vec<Skipped>), String> {
        enum Op<'a> {
            Displace(bool, &'a Displace),
            Move(bool, &'a Move),
            Rmdir(bool, usize, &'a str),
            Mkdir(bool, &'a str),
            Publish(bool, &'a str, &'a Version),
        }
        let ops = (a.displace_windows.iter().map(|d| Op::Displace(true, d)))
            .chain(a.displace_wsl.iter().map(|d| Op::Displace(false, d)))
            .chain(a.move_windows.iter().map(|m| Op::Move(true, m)))
            .chain(a.move_wsl.iter().map(|m| Op::Move(false, m)))
            .chain(
                a.rmdir_windows
                    .iter()
                    .enumerate()
                    .map(|(i, p)| Op::Rmdir(true, i, p)),
            )
            .chain(
                a.rmdir_wsl
                    .iter()
                    .enumerate()
                    .map(|(i, p)| Op::Rmdir(false, i, p)),
            )
            .chain(a.mkdir_windows.iter().map(|p| Op::Mkdir(true, p)))
            .chain(a.mkdir_wsl.iter().map(|p| Op::Mkdir(false, p)))
            .chain(a.pull.iter().map(|(p, v)| Op::Publish(true, p, v)))
            .chain(a.push.iter().map(|(p, v)| Op::Publish(false, p, v)));
        let mut failed = HashSet::new();
        // Per side (`[windows, wsl]`): removals refused because the folder is not empty.
        let mut not_empty: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
        // What the controller reports for the failures that hidden entries cause.
        let mut reported = Vec::new();
        for op in ops.take(limit) {
            let windows = match op {
                Op::Displace(w, _)
                | Op::Move(w, _)
                | Op::Rmdir(w, ..)
                | Op::Mkdir(w, _)
                | Op::Publish(w, ..) => w,
            };
            let rmdir_index = match op {
                Op::Rmdir(_, i, _) => Some(i),
                _ => None,
            };
            let (path, result) = match op {
                Op::Displace(w, d) => (d.path.as_str(), self.side(w).displace(d)),
                Op::Move(w, m) => {
                    let result = self.side(w).mv(m);
                    if result.is_err() {
                        // Both halves of a failed move keep their previous state.
                        failed.insert(m.to.clone());
                    }
                    (m.from.as_str(), result)
                }
                Op::Rmdir(w, _, p) => (p, self.side(w).rmdir(p)),
                Op::Mkdir(w, p) => (p, self.side(w).mkdir(p)),
                Op::Publish(w, p, v) => (p, self.side(w).publish(p, v)),
            };
            if let Err(e) = result {
                let s = usize::from(!windows);
                let list = if windows {
                    &a.rmdir_windows
                } else {
                    &a.rmdir_wsl
                };
                if let Some(i) = rmdir_index
                    && e.contains("not empty")
                {
                    // Without a concurrent change, only hidden entries keep a folder.
                    let hidden = self.side(windows).hidden.iter().any(|h| under(h, path));
                    if strict && !hidden {
                        return Err(format!("planned action refused: {e}"));
                    }
                    not_empty[s].push(i);
                    continue;
                }
                // Planned at or below a folder that stays (in any spelling on Windows).
                let kept = not_empty[s].iter().any(|&i| {
                    let k = fold(&list[i]);
                    ancestors(path)
                        .chain(std::iter::once(path))
                        .any(|p| p == list[i] || (windows && fold(p) == k))
                });
                if strict && !kept {
                    return Err(format!("planned action refused: {e}"));
                }
                if kept {
                    reported.push(Skipped::new(
                        path,
                        side_of(windows),
                        SkipReason::TypeConflict,
                        e,
                    ));
                }
                failed.insert(path.to_owned());
            }
        }
        // As the controller does (`settle`): release what only hidden entries keep.
        let mut released = 0;
        for (s, list) in [&a.rmdir_windows, &a.rmdir_wsl].into_iter().enumerate() {
            let free = released_folders(list, |i| not_empty[s].contains(&i), &failed);
            for &i in &not_empty[s] {
                let (detail, side) = (
                    if free.contains(&i) {
                        KEPT_FOLDER
                    } else {
                        NOT_EMPTY
                    },
                    side_of(s == 0),
                );
                reported.push(Skipped::new(&list[i], side, SkipReason::Changed, detail));
                if free.contains(&i) {
                    released += 1;
                } else {
                    failed.insert(list[i].clone());
                }
            }
        }
        count(&STATS.released, released);
        Ok((failed, reported))
    }

    /// Paths both trees may differ on, from a round's report.
    fn excluded(&self, a: &Actions) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = a.skipped.iter().map(|s| s.path.clone()).collect();
        if self.policy == Policy::Freeze {
            out.extend(a.conflicts.iter().cloned());
        }
        out
    }

    /// Both trees are equal except at, below and above the excluded paths.
    fn equal_except(&self, excluded: &BTreeSet<String>) -> Result<(), String> {
        let out = |p: &str| {
            excluded.contains(p)
                || ancestors(p).any(|a| excluded.contains(a))
                || excluded.iter().any(|e| under(e, p))
        };
        for p in self.w.files.keys().chain(self.l.files.keys()) {
            if !out(p) && self.w.files.get(p) != self.l.files.get(p) {
                return Err(format!(
                    "I2: file {p} differs: windows {:?}, wsl {:?}",
                    self.w.files.get(p),
                    self.l.files.get(p)
                ));
            }
        }
        for d in self.w.dirs.iter().chain(&self.l.dirs) {
            if !out(d) && self.w.dirs.contains(d) != self.l.dirs.contains(d) {
                return Err(format!("I2: folder {d} is on one side only"));
            }
        }
        Ok(())
    }

    /// Everything a round can change.
    fn snapshot(&self) -> Snapshot {
        let side = |m: &ModelSide| {
            (
                m.files.clone(),
                m.dirs.clone(),
                m.trash.len(),
                m.conflicts.len(),
            )
        };
        (side(&self.w), side(&self.l), self.agreed.clone())
    }

    fn agreed_matches_trees(&self) -> bool {
        let Some(agreed) = &self.agreed else {
            return false;
        };
        agreed.files == self.w.manifest()
            && agreed.files == self.l.manifest()
            && agreed.dirs == self.w.dirs
            && agreed.dirs == self.l.dirs
    }
}

type SideSnapshot = (BTreeMap<String, u32>, BTreeSet<String>, usize, usize);
type Snapshot = (SideSnapshot, SideSnapshot, Option<Agreed>);

fn side_of(windows: bool) -> Side {
    if windows { Side::Windows } else { Side::Wsl }
}

/// Every path an action of `a` writes or removes.
fn action_paths(a: &Actions) -> impl Iterator<Item = &str> {
    let displaced = a.displace_windows.iter().chain(&a.displace_wsl);
    let moved = a.move_windows.iter().chain(&a.move_wsl);
    let folders = (a.rmdir_windows.iter().chain(&a.rmdir_wsl))
        .chain(a.mkdir_windows.iter().chain(&a.mkdir_wsl));
    let copies = a.pull.iter().chain(&a.push).map(|(p, _)| p);
    displaced
        .map(|d| d.path.as_str())
        .chain(moved.flat_map(|m| [m.from.as_str(), m.to.as_str()]))
        .chain(folders.map(String::as_str))
        .chain(copies.map(String::as_str))
}

fn action_count(a: &Actions) -> usize {
    a.displace_windows.len()
        + a.displace_wsl.len()
        + a.move_windows.len()
        + a.move_wsl.len()
        + a.rmdir_windows.len()
        + a.rmdir_wsl.len()
        + a.mkdir_windows.len()
        + a.mkdir_wsl.len()
        + a.pull.len()
        + a.push.len()
}

/// Convergence, idempotence and one-sided propagation, on a copy of the world.
fn check_quiescent(world: &World, rng: &mut Rng) -> Result<(), String> {
    let mut q = world.clone();
    q.log.push("-- quiescent".into());
    let ctx = |q: &World, e: String| format!("{e}\n{}", q.log.join("\n"));
    q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    let second = q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    let excluded = q.excluded(&second);
    q.equal_except(&excluded).map_err(|e| ctx(&q, e))?;
    let before = q.snapshot();
    let third = q.round(rng, Round::clean(false)).map_err(|e| ctx(&q, e))?;
    // A change that hidden entries block (a folder that holds them cannot become a file)
    // is tried and reported every round, and changes nothing.
    let reported = q.excluded(&third);
    let blocked = q.snapshot() == before
        && third.skipped.iter().any(|s| s.detail == NOT_EMPTY)
        && action_paths(&third).all(|p| reported.contains(p));
    if action_count(&third) != 0 && !blocked {
        return Err(ctx(&q, format!("I3: a third round still acts: {third:?}")));
    }

    // From a clean state, one-sided changes are mirrored by one round.
    if !excluded.is_empty() || !q.excluded(&third).is_empty() || !q.agreed_matches_trees() {
        return Ok(());
    }
    let windows = rng.chance(50);
    q.log.push(format!(
        "-- one-sided ({})",
        if windows { "windows" } else { "wsl" }
    ));
    for _ in 0..1 + rng.below(3) {
        q.outside(rng, windows);
    }
    let scoped = rng.chance(50);
    let round = q
        .round(
            rng,
            Round {
                scoped,
                ..Round::clean(true)
            },
        )
        .map_err(|e| ctx(&q, e))?;
    count(&STATS.one_sided_checked, 1);
    // A protected file edited in WSL is restored from Windows: its WSL version goes to the
    // conflicts store, and the path is reported.
    let conflicts: Vec<&String> = round
        .conflicts
        .iter()
        .filter(|c| !round.skipped.iter().any(|s| s.path == **c))
        .collect();
    if !conflicts.is_empty() {
        return Err(ctx(
            &q,
            format!("one-sided change gave conflicts {conflicts:?}"),
        ));
    }
    let skipped_ok = round.skipped.iter().all(|s| {
        matches!(
            s.reason,
            SkipReason::CaseCollision | SkipReason::Protected | SkipReason::TypeConflict
        ) || (s.reason == SkipReason::Changed
            && [KEPT_FOLDER, NOT_EMPTY].contains(&s.detail.as_str()))
    });
    if !skipped_ok {
        return Err(ctx(&q, format!("unexpected skips {:?}", round.skipped)));
    }
    q.equal_except(&q.excluded(&round))
        .map_err(|e| ctx(&q, format!("propagation: {e}")))
}

fn run_seed(seed: u64, steps: usize) -> Result<(), String> {
    let mut rng = Rng::new(seed);
    let mut world = World::new(&mut rng);
    for _ in 0..rng.below(6) {
        world.outside(&mut rng, true);
        world.outside(&mut rng, false);
    }
    for _ in 0..steps {
        if rng.chance(70) {
            let burst = if rng.chance(5) {
                6 + rng.below(8)
            } else {
                rng.below(4)
            };
            for _ in 0..burst {
                let windows = rng.chance(50);
                world.outside(&mut rng, windows);
            }
            if rng.chance(10) {
                world.same_edit(&mut rng);
            }
        }
        if rng.chance(2) {
            world.agreed = None;
            world.log.push("-- agreed state lost".into());
        }
        let direction = match rng.below(10) {
            0 => Direction::ToWsl,
            1 => Direction::ToWindows,
            _ => Direction::Both,
        };
        let round = Round {
            direction,
            allow: rng.chance(30),
            crash: rng.chance(10),
            concurrent: rng.chance(10),
            scoped: rng.chance(30),
        };
        world
            .round(&mut rng, round)
            .map_err(|e| format!("{e}\n{}", world.log.join("\n")))?;
        check_quiescent(&world, &mut rng)?;
    }
    Ok(())
}

/// Runs the seeds on every core; the smallest failing seed is reported.
fn run_seeds(seeds: std::ops::Range<u64>, steps: usize) {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()) as u64;
    let failure = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|k| {
                let seeds = seeds.clone();
                scope.spawn(move || {
                    seeds
                        .filter(|seed| seed % threads == k)
                        .find_map(|seed| run_seed(seed, steps).err().map(|e| (seed, e)))
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|w| w.join().unwrap())
            .min_by_key(|(seed, _)| *seed)
    });
    if let Some((seed, e)) = failure {
        panic!("reconcile simulation failed, JUMELLE_RECONCILE_SEED={seed}\n{e}");
    }
    let s = &STATS;
    let n = |c: &AtomicUsize| c.load(Relaxed);
    eprintln!(
        "reconcile sim: {} rounds ({} compared with plan), {} actions, {} trashed, \
         {} to conflicts, {} moves, {} folder removals, {} conflicts, {} held by the mass guard, \
         {} crashes, {} actions refused under concurrent changes, {} one-sided checks, \
         {} folders released",
        n(&s.rounds),
        n(&s.first_sync_compared),
        n(&s.actions),
        n(&s.displaced_trash),
        n(&s.displaced_conflicts),
        n(&s.moves),
        n(&s.rmdirs),
        n(&s.conflicts),
        n(&s.mass_held),
        n(&s.crashes),
        n(&s.refused_concurrent),
        n(&s.one_sided_checked),
        n(&s.released),
    );
}

#[test]
fn reconcile_sim_fixed_seeds() {
    match std::env::var("JUMELLE_RECONCILE_SEED") {
        Ok(seed) => {
            let seed: u64 = seed.parse().unwrap();
            run_seeds(seed..seed + 1, 50)
        }
        Err(_) => run_seeds(0..500, 50),
    }
}

#[test]
#[ignore = "long run; set JUMELLE_RECONCILE_SEEDS"]
fn reconcile_sim_long() {
    let n: u64 = std::env::var("JUMELLE_RECONCILE_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(20_000);
    let steps: usize = std::env::var("JUMELLE_RECONCILE_STEPS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(50);
    run_seeds(1_000_000..1_000_000 + n, steps);
}
