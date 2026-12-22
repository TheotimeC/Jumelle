//! Which part of the tree a targeted round looks at, and the dirty set that change hints
//! accumulate into.
//!
//! Hints are never trusted to be complete: they only say *where to look first*. A path
//! that no hint mentioned is still found by the periodic full rescan. Everything here is
//! pure data and logic; the OS watchers live in [`events`](crate::events).

use crate::{
    scan::MAX_PATH,
    tempo::{Mark, Tempo, Timing},
};
use ignore::gitignore::Gitignore;
use jumelle_path::{PathError, TreePath};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    ops::Bound,
    sync::{
        Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Most directories a scope may name. Past this, one full scan is cheaper than the
/// targeted ones, and a hostile peer cannot make the controller walk an unbounded list.
pub(crate) const MAX_ITEMS: usize = 1024;

/// A set of directories to rescan. `""` is the tree root.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Scope {
    /// Directories whose direct entries are rescanned; sub-directories are not entered.
    pub shallow: BTreeSet<String>,
    /// Directories rescanned with everything below them.
    pub deep: BTreeSet<String>,
}

fn parent(dir: &str) -> &str {
    dir.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// `dir` itself, then each ancestor, up to and including the root `""`.
fn ancestors_or_self(dir: &str) -> impl Iterator<Item = &str> {
    let mut next = Some(dir);
    std::iter::from_fn(move || {
        let current = next?;
        next = if current.is_empty() {
            None
        } else {
            Some(parent(current))
        };
        Some(current)
    })
}

impl Scope {
    pub fn is_empty(&self) -> bool {
        self.shallow.is_empty() && self.deep.is_empty()
    }

    pub fn len(&self) -> usize {
        self.shallow.len() + self.deep.len()
    }

    fn under_deep(&self, dir: &str) -> bool {
        ancestors_or_self(dir).any(|a| self.deep.contains(a))
    }

    /// Rescan the entries directly inside `dir`.
    pub fn add_shallow(&mut self, dir: &str) {
        if !self.under_deep(dir) {
            self.shallow.insert(dir.to_owned());
        }
    }

    /// Rescan `dir` and everything below it.
    pub fn add_deep(&mut self, dir: &str) {
        if self.under_deep(dir) {
            return;
        }
        let below = |p: &String| dir.is_empty() || p == dir || p.starts_with(&format!("{dir}/"));
        self.deep.retain(|p| !below(p));
        self.shallow.retain(|p| !below(p));
        self.deep.insert(dir.to_owned());
    }

    pub fn merge(&mut self, other: &Scope) {
        for d in &other.deep {
            self.add_deep(d);
        }
        for d in &other.shallow {
            self.add_shallow(d);
        }
    }

    /// True if a file at `path` is inside what this scope scans.
    pub fn covers(&self, path: &str) -> bool {
        let dir = parent(path);
        self.shallow.contains(dir) || self.under_deep(dir)
    }

    /// Calls `each` with the keys this scope [`covers`](Self::covers) in an ordered
    /// collection (and the folders they imply, whether they are keys or not), some maybe
    /// twice. `from` iterates over its keys from the given one on.
    /// Costs what it finds, not the size of the collection.
    pub fn covered<'a, I: Iterator<Item = &'a String>>(
        &self,
        from: impl Fn((Bound<&str>, Bound<&str>)) -> I,
        mut each: impl FnMut(&'a str),
    ) {
        let below = |dir: &str| {
            if dir.is_empty() {
                String::new()
            } else {
                format!("{dir}/")
            }
        };
        for dir in &self.deep {
            let prefix = below(dir);
            from((Bound::Included(&prefix), Bound::Unbounded))
                .take_while(|k| k.starts_with(&prefix))
                .for_each(|k| each(k));
        }
        for dir in &self.shallow {
            let prefix = below(dir);
            let mut start = prefix.clone();
            'folders: loop {
                for key in from((Bound::Included(&start), Bound::Unbounded)) {
                    let Some(rest) = key.strip_prefix(&prefix) else {
                        break;
                    };
                    if let Some((folder, _)) = rest.split_once('/') {
                        each(&key[..prefix.len() + folder.len()]);
                        // Over what this folder holds: `0` follows `/`.
                        start = format!("{prefix}{folder}0");
                        continue 'folders;
                    }
                    each(key);
                }
                break;
            }
        }
    }

    /// `(directory, recursive)` for every directory to scan.
    pub fn items(&self) -> impl Iterator<Item = (&str, bool)> {
        self.deep
            .iter()
            .map(|d| (d.as_str(), true))
            .chain(self.shallow.iter().map(|d| (d.as_str(), false)))
    }

    /// Drops names that are not valid tree paths (or are protected), and keeps the scope
    /// within [`MAX_ITEMS`]. Returns false if it had to give up, meaning "scan it all".
    pub fn sanitize(&mut self) -> bool {
        let valid = |p: &String| p.is_empty() || TreePath::parse(p.as_bytes(), MAX_PATH).is_ok();
        self.shallow.retain(valid);
        self.deep.retain(valid);
        self.len() <= MAX_ITEMS
    }
}

/// Everything the hints said since the last time they were taken.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    /// Something was lost (queue overflow, watch limit...): only a full scan is sound.
    pub everything: bool,
    /// The source cannot be relied upon for the rest of the session (for example the
    /// inotify watch limit was reached): fall back to timed full scans.
    pub unreliable: bool,
    pub scope: Scope,
}

impl Pending {
    pub fn is_empty(&self) -> bool {
        !self.everything && !self.unreliable && self.scope.is_empty()
    }

    fn bound(&mut self) {
        if self.everything {
            self.scope = Scope::default();
        } else if self.scope.len() > MAX_ITEMS {
            self.everything = true;
            self.scope = Scope::default();
        }
    }

    /// A file at `path` appeared, changed, or went away.
    pub fn file(&mut self, path: &str) {
        if !self.everything {
            self.scope.add_shallow(parent(path));
            self.bound();
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    /// Entries of the directory `dir` changed in a way only its listing can tell.
    pub fn folder(&mut self, dir: &str) {
        if !self.everything {
            self.scope.add_shallow(dir);
            self.bound();
        }
    }

    /// A directory at `path` appeared, or was moved in: its content may be new.
    pub fn new_dir(&mut self, path: &str) {
        if !self.everything {
            self.scope.add_shallow(parent(path));
            self.scope.add_deep(path);
            self.bound();
        }
    }

    /// Something at `path` went away, or was renamed from there; file or directory.
    pub fn gone(&mut self, path: &str) {
        self.new_dir(path);
    }

    pub fn merge(&mut self, other: &Pending) {
        self.unreliable |= other.unreliable;
        if other.everything {
            self.everything = true;
        }
        if self.everything {
            self.scope = Scope::default();
        } else {
            self.scope.merge(&other.scope);
        }
        self.bound();
    }

    /// Makes data received from the peer safe to act on.
    pub fn sanitize(&mut self) {
        if !self.scope.sanitize() {
            self.everything = true;
        }
        self.bound();
    }
}

/// Whether `path` (a file, or a directory when `is_dir`) or any directory above it is
/// excluded. Excluded directories are never scanned or watched.
pub(crate) fn is_ignored(gitignore: &Gitignore, path: &str, is_dir: bool) -> bool {
    let mut end = 0;
    while let Some(slash) = path[end..].find('/') {
        end += slash;
        if gitignore.matched(&path[..end], true).is_ignore() {
            return true;
        }
        end += 1;
    }
    gitignore.matched(path, is_dir).is_ignore()
}

/// What an event source saw at a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    /// A file was created, written, or moved in.
    File,
    /// A directory was created or moved in.
    NewDir,
    /// An entry (file or directory) was deleted or renamed away.
    Gone,
}

/// Turns a raw event into a dirty-set update, dropping excluded and protected paths.
/// False if it was dropped.
pub(crate) fn record(
    pending: &mut Pending,
    ignore: Option<&Gitignore>,
    path: &str,
    what: Change,
) -> bool {
    match TreePath::parse(path.as_bytes(), MAX_PATH) {
        Ok(_) => {}
        // Our own temporary files and the tool's protected folders never matter.
        Err(PathError::Protected) => return false,
        // A name the scan will report as skipped: look at its folder.
        Err(_) => {
            pending.file(path);
            return true;
        }
    }
    if let Some(gi) = ignore {
        let ignored = match what {
            Change::File => is_ignored(gi, path, false),
            Change::NewDir => is_ignored(gi, path, true),
            Change::Gone => is_ignored(gi, path, false) && is_ignored(gi, path, true),
        };
        if ignored {
            return false;
        }
    }
    match what {
        Change::File => pending.file(path),
        Change::NewDir => pending.new_dir(path),
        Change::Gone => pending.gone(path),
    }
    true
}

/// Events an [`EventSource`](crate::events) read together.
#[derive(Default)]
pub(crate) struct Batch {
    pub pending: Pending,
    marks: Vec<(String, Mark)>,
}

impl Batch {
    /// [`record`]s an event, with when to act on it.
    pub fn event(&mut self, ignore: Option<&Gitignore>, path: &str, what: Change, mark: Mark) {
        if record(&mut self.pending, ignore, path, what) {
            self.marks.push((path.to_owned(), mark));
        }
    }
}

/// Thread-safe accumulator between an event source and whoever acts on the hints.
pub(crate) struct Dirty {
    state: Mutex<State>,
    cond: Condvar,
    /// Test hook: drop every event, as a source that silently missed them would.
    muted: AtomicBool,
}

#[derive(Default)]
struct State {
    pending: Pending,
    /// When to act on `pending`.
    tempo: Tempo,
    closed: bool,
    held: bool,
    waker: Option<Box<dyn Fn() + Send + Sync>>,
}

/// What [`Dirty::wait`] woke up for.
pub(crate) enum Wake {
    Pending(Pending),
    Idle,
    Closed,
}

impl Dirty {
    pub fn new() -> Self {
        Self {
            state: Mutex::default(),
            cond: Condvar::new(),
            muted: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Calls `waker` whenever hints arrive (from the source's thread; keep it short).
    pub fn set_waker(&self, waker: impl Fn() + Send + Sync + 'static) {
        self.lock().waker = Some(Box::new(waker));
    }

    #[cfg(test)]
    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Applies `update` to the pending set and wakes the consumer.
    pub fn note(&self, update: impl FnOnce(&mut Pending)) {
        if self.muted.load(Ordering::Relaxed) {
            return;
        }
        let mut s = self.lock();
        update(&mut s.pending);
        if s.pending.is_empty() {
            return;
        }
        s.tempo.plain(Instant::now());
        self.wake(&s);
    }

    /// Adds what a source read, and wakes the consumer.
    pub fn add(&self, batch: Batch) {
        if self.muted.load(Ordering::Relaxed) || batch.pending.is_empty() {
            return;
        }
        let now = Instant::now();
        let mut s = self.lock();
        s.pending.merge(&batch.pending);
        for (path, mark) in &batch.marks {
            let (folder, name) = path.rsplit_once('/').unwrap_or(("", path));
            s.tempo.mark(folder, name, *mark, now);
        }
        self.wake(&s);
    }

    fn wake(&self, s: &State) {
        self.cond.notify_all();
        if let Some(waker) = &s.waker {
            waker();
        }
    }

    pub fn everything(&self) {
        self.note(|p| {
            p.everything = true;
            p.scope = Scope::default();
        });
    }

    pub fn unreliable(&self) {
        self.note(|p| p.unreliable = true);
    }

    /// Time of the first and of the latest hint since the last [`take`](Self::take).
    pub fn times(&self) -> Option<(Instant, Instant)> {
        self.lock().tempo.times()
    }

    /// When to act on what is pending (see [`Tempo::ready`]).
    pub fn ready(
        &self,
        timing: &Timing,
        now: Instant,
        quiet: impl Fn(&str, Instant) -> Duration,
    ) -> Option<Instant> {
        self.lock().tempo.ready(timing, now, quiet)
    }

    /// A copy of what is pending, without taking it.
    pub fn peek(&self) -> Pending {
        self.lock().pending.clone()
    }

    pub fn take(&self) -> Pending {
        let mut s = self.lock();
        s.tempo.clear();
        std::mem::take(&mut s.pending)
    }

    /// Takes what is pending, but for the folders where a file is still being written
    /// (see [`Tempo::take`]). Also returns the folders taken with a finished change.
    pub fn take_finished(&self, timing: &Timing, now: Instant) -> (Pending, Vec<String>) {
        take_finished(&mut self.lock(), timing, now)
    }

    /// While held, [`wait`](Self::wait) returns nothing: hints accumulate.
    pub fn hold(&self, held: bool) {
        self.lock().held = held;
        self.cond.notify_all();
    }

    pub fn close(&self) {
        self.lock().closed = true;
        self.cond.notify_all();
    }

    /// Waits for hints worth acting on ([`Tempo::ready`]), then returns them. Gives up
    /// with [`Wake::Idle`] after `idle` without any (to let the caller send a keepalive).
    pub fn wait(&self, idle: Option<Duration>, timing: &Timing) -> Wake {
        let deadline = idle.map(|d| Instant::now() + d);
        let mut s = self.lock();
        loop {
            if s.closed {
                return Wake::Closed;
            }
            let now = Instant::now();
            if !s.pending.is_empty() && !s.held {
                // A source that lost something says so at once.
                let urgent = s.pending.everything || s.pending.unreliable;
                let ready = (s.tempo.ready(timing, now, |_, _| Duration::ZERO))
                    .filter(|_| !urgent)
                    .unwrap_or(now);
                if ready <= now {
                    return Wake::Pending(take_finished(&mut s, timing, now).0);
                }
                s = (self.cond.wait_timeout(s, ready - now))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
            s = match deadline {
                None => self.cond.wait(s).unwrap_or_else(|e| e.into_inner()),
                Some(deadline) => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Wake::Idle;
                    }
                    self.cond
                        .wait_timeout(s, left)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
            };
        }
    }
}

fn take_finished(s: &mut State, timing: &Timing, now: Instant) -> (Pending, Vec<String>) {
    let mut pending = std::mem::take(&mut s.pending);
    // Everything goes, or the folder is part of a larger hint: nothing to leave behind.
    let whole = pending.everything || pending.unreliable;
    let taken = s.tempo.take(timing, now, |dir| {
        whole || !pending.scope.shallow.contains(dir) || pending.scope.under_deep(dir)
    });
    for dir in taken.left {
        pending.scope.shallow.remove(&dir);
        s.pending.scope.shallow.insert(dir);
    }
    (pending, taken.done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::matcher;

    const TIMING: Timing = Timing {
        quick: Duration::from_millis(1),
        settle: Duration::from_millis(5),
        max_delay: Duration::from_millis(50),
    };

    fn dirs(set: &BTreeSet<String>) -> Vec<&str> {
        set.iter().map(String::as_str).collect()
    }

    #[test]
    fn file_events_rescan_only_their_folder() {
        let mut p = Pending::default();
        p.file("a/b/c.txt");
        p.file("a/b/d.txt");
        p.file("top.txt");
        assert_eq!(dirs(&p.scope.shallow), ["", "a/b"]);
        assert!(p.scope.deep.is_empty());
        assert!(p.scope.covers("a/b/zzz"));
        assert!(p.scope.covers("x"));
        assert!(!p.scope.covers("a/b/c/d"), "shallow does not descend");
        assert!(!p.scope.covers("a/x"));
    }

    #[test]
    fn new_directories_are_scanned_deeply_and_absorb_what_is_below() {
        let mut p = Pending::default();
        p.file("src/lib/a.rs");
        p.file("src/lib/deeper/b.rs");
        p.new_dir("src/lib");
        assert_eq!(dirs(&p.scope.deep), ["src/lib"]);
        assert_eq!(dirs(&p.scope.shallow), ["src"]);
        p.file("src/lib/more/c.rs");
        p.file("src/other.rs");
        assert_eq!(dirs(&p.scope.shallow), ["src"]);
        assert!(p.scope.covers("src/lib/more/deep/er/x"));
        assert!(
            !p.scope.covers("src/lib2/x"),
            "prefix match is by component"
        );
        p.new_dir("src");
        assert_eq!(dirs(&p.scope.deep), ["src"]);
        assert_eq!(
            dirs(&p.scope.shallow),
            [""],
            "only its parent listing remains"
        );
    }

    #[test]
    fn the_covered_keys_are_found_without_reading_the_others() {
        let mut keys = BTreeSet::new();
        for a in ["a", "a-b", "a0", "b", "é"] {
            keys.insert(a.to_owned());
            for b in ["a", "b", "b-", "b.txt", "b0"] {
                keys.insert(format!("{a}/{b}"));
                for c in ["x", "y", "y/z"] {
                    keys.insert(format!("{a}/{b}/{c}"));
                }
            }
        }
        let dirs = ["", "a", "a-b", "a/b", "a/b/y", "b", "é", "nothing"];
        for i in 0..dirs.len() * dirs.len() * 4 {
            let mut scope = Scope::default();
            for (n, dir) in [(i, 1), (i / 2, 2)].map(|(i, d)| (i, dirs[i / d / 2 % dirs.len()])) {
                if n % 2 == 0 {
                    scope.add_deep(dir);
                } else {
                    scope.add_shallow(dir);
                }
            }
            let mut found = BTreeSet::new();
            scope.covered(
                |s| keys.range::<str, _>(s),
                |k| {
                    found.insert(k);
                },
            );
            let expected: BTreeSet<_> = (keys.iter().map(String::as_str))
                .filter(|k| scope.covers(k))
                .collect();
            assert_eq!(found, expected, "{scope:?}");
        }
    }

    #[test]
    fn root_events_do_not_become_a_full_scan_by_accident() {
        let mut p = Pending::default();
        p.new_dir("d");
        assert_eq!(dirs(&p.scope.shallow), [""]);
        assert_eq!(dirs(&p.scope.deep), ["d"]);
        assert!(!p.everything);
        assert!(p.scope.covers("d/x/y"));
        assert!(p.scope.covers("root-file"));
        assert!(!p.scope.covers("e/x"));
    }

    #[test]
    fn too_many_directories_degrade_to_a_full_scan() {
        let mut p = Pending::default();
        for i in 0..=MAX_ITEMS {
            p.file(&format!("d{i}/f"));
        }
        assert!(p.everything);
        assert!(p.scope.is_empty());
        p.file("later/x");
        assert!(
            p.scope.is_empty(),
            "nothing accumulates once everything is dirty"
        );
    }

    #[test]
    fn merge_is_a_union_and_everything_wins() {
        let mut a = Pending::default();
        a.file("a/x");
        let mut b = Pending::default();
        b.new_dir("a/sub");
        b.file("b/y");
        a.merge(&b);
        assert_eq!(dirs(&a.scope.shallow), ["a", "b"]);
        assert_eq!(dirs(&a.scope.deep), ["a/sub"]);
        let all = Pending {
            everything: true,
            ..Pending::default()
        };
        a.merge(&all);
        assert!(a.everything && a.scope.is_empty());
        let u = Pending {
            unreliable: true,
            ..Pending::default()
        };
        a.merge(&u);
        assert!(a.unreliable);
    }

    #[test]
    fn hostile_hints_are_cleaned() {
        let mut p = Pending::default();
        p.scope.shallow.insert("../escape".into());
        p.scope.shallow.insert("/abs".into());
        p.scope.deep.insert(".git/hooks".into());
        p.scope.deep.insert("a\\b".into());
        p.scope.deep.insert("ok/dir".into());
        p.scope.shallow.insert(String::new());
        p.sanitize();
        assert_eq!(dirs(&p.scope.deep), ["ok/dir"]);
        assert_eq!(dirs(&p.scope.shallow), [""]);
        let mut flood = Pending::default();
        for i in 0..MAX_ITEMS + 5 {
            flood.scope.shallow.insert(format!("d{i}"));
        }
        flood.sanitize();
        assert!(flood.everything && flood.scope.is_empty());
    }

    #[test]
    fn recorded_events_respect_exclusions_and_protected_names() {
        let ignore =
            matcher(&["node_modules/".into(), "*.log".into(), "!keep.log".into()]).unwrap();
        let ig = ignore.as_ref();
        let mut p = Pending::default();
        record(&mut p, ig, "node_modules/pkg/index.js", Change::File);
        record(&mut p, ig, "node_modules", Change::NewDir);
        record(&mut p, ig, "app.log", Change::File);
        record(&mut p, ig, ".git/index", Change::File);
        record(&mut p, ig, "src/.jumelle-tmp-1234", Change::File);
        // The sync's own metadata folder: trash and conflicts written by a round.
        record(&mut p, ig, ".jumelle", Change::NewDir);
        record(
            &mut p,
            ig,
            ".jumelle/trash/20261214T000000Z-abcd",
            Change::NewDir,
        );
        record(&mut p, ig, ".jumelle/conflicts/b/x.txt", Change::File);
        record(&mut p, ig, ".JUMELLE/id", Change::Gone);
        assert!(p.is_empty(), "{p:?}");
        record(&mut p, ig, "keep.log", Change::File);
        record(&mut p, ig, "src/main.rs", Change::File);
        record(&mut p, ig, "bad:name", Change::File);
        assert_eq!(dirs(&p.scope.shallow), ["", "src"]);
        // A deleted entry named like an excluded directory may have been a file.
        let mut q = Pending::default();
        record(&mut q, ig, "old.log", Change::Gone);
        assert!(q.is_empty(), "excluded as a file or as a directory alike");
        let only_dirs = matcher(&["build/".into()]).unwrap();
        record(&mut q, only_dirs.as_ref(), "build", Change::Gone);
        assert!(!q.is_empty(), "could have been a file named build");
    }

    #[test]
    fn dirty_batches_a_burst_and_reports_times() {
        let dirty = Dirty::new();
        assert!(dirty.times().is_none());
        dirty.note(|p| p.file("a/x"));
        dirty.note(|p| p.file("a/y"));
        let (first, last) = dirty.times().unwrap();
        assert!(first <= last);
        match dirty.wait(Some(Duration::from_secs(1)), &TIMING) {
            Wake::Pending(p) => assert_eq!(dirs(&p.scope.shallow), ["a"]),
            _ => panic!("expected hints"),
        }
        assert!(dirty.times().is_none());
        assert!(matches!(
            dirty.wait(Some(Duration::from_millis(5)), &TIMING),
            Wake::Idle
        ));
        dirty.close();
        assert!(matches!(dirty.wait(None, &TIMING), Wake::Closed));
    }

    #[test]
    fn a_finished_change_leaves_without_the_folder_still_being_written() {
        let dirty = Dirty::new();
        let timing = Timing {
            settle: Duration::from_secs(30),
            max_delay: Duration::from_secs(60),
            ..TIMING
        };
        let mut batch = Batch::default();
        batch.event(None, "big/video", Change::File, Mark::Open);
        batch.event(None, "new/part", Change::File, Mark::Open);
        batch.event(None, "new", Change::NewDir, Mark::Done);
        batch.event(None, "src/main.rs", Change::File, Mark::Done);
        batch.event(None, ".git/index", Change::File, Mark::Done);
        dirty.add(batch);
        match dirty.wait(None, &timing) {
            Wake::Pending(p) => {
                assert_eq!(dirs(&p.scope.shallow), ["", "src"]);
                assert_eq!(dirs(&p.scope.deep), ["new"]);
            }
            _ => panic!("expected hints"),
        }
        assert_eq!(dirs(&dirty.peek().scope.shallow), ["big"]);
        // Closed: it goes too.
        let mut batch = Batch::default();
        batch.event(None, "big/video", Change::File, Mark::Done);
        dirty.add(batch);
        let Wake::Pending(p) = dirty.wait(None, &timing) else {
            panic!("expected hints");
        };
        assert_eq!(dirs(&p.scope.shallow), ["big"]);
        assert!(dirty.peek().is_empty() && dirty.times().is_none());
        // A source that lost track is heard at once, with everything.
        let mut batch = Batch::default();
        batch.event(None, "big/video", Change::File, Mark::Open);
        dirty.add(batch);
        dirty.everything();
        assert!(matches!(dirty.wait(None, &timing), Wake::Pending(p) if p.everything));
        assert!(dirty.peek().is_empty());
    }

    #[test]
    fn muted_dirty_loses_events_like_a_blind_source() {
        let dirty = Dirty::new();
        dirty.set_muted(true);
        dirty.note(|p| p.file("a/x"));
        assert!(dirty.times().is_none() && dirty.take().is_empty());
    }
}
