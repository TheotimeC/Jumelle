//! When to act on change hints (ADR 0025): at once for a few finished changes, after a
//! quiet time for everything else.
//!
//! A hint says *where* to look ([`Pending`](crate::scope::Pending)); this says *when*. It
//! decides nothing about correctness: acting early or late only changes what a round
//! finds, and every round re-reads both sides. Pure data and logic, time is passed in.
//!
//! * A **finished** change (a file closed after writing, a rename, a deletion) is acted on
//!   after [`Timing::quick`].
//! * A file **being written** holds its folder back until the quiet time
//!   ([`Timing::settle`]), as every change did before, so half-written files are not copied.
//! * What Jumelle itself just published is an **echo**: looked at, but not in a hurry.
//! * **Many** changes at once (a checkout, `rm -rf`) are one batch: the mass-change guard
//!   and move detection need to see them together.
//! * A folder that changes again and again (a log) gets **hot**: its quiet time grows to
//!   the normal one. The other folders stay quick.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

/// More changed paths than this waiting at once are a batch.
const FEW: usize = 32;
/// More deletions than this within [`DELETION_WINDOW`] are a batch.
const FEW_DELETIONS: usize = 8;
const DELETION_WINDOW: Duration = Duration::from_secs(1);

/// What a source saw happen to a path, for when to act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mark {
    /// Complete: closed after writing, or renamed into place.
    Done,
    /// Deleted.
    Deleted,
    /// Being written: more events will follow.
    Open,
    /// Most likely Jumelle's own doing, or half of a rename.
    Echo,
}

/// The delays between a change and the round that handles it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Timing {
    /// After the last finished change of a folder.
    pub quick: Duration,
    /// After the last change, when it may not be finished or there are many.
    pub settle: Duration,
    /// Never later than this after the first change.
    pub max_delay: Duration,
}

struct Folder {
    first: Instant,
    last: Instant,
    /// The latest finished change.
    done_at: Instant,
    /// Finished changes, and whether they are deletions.
    done: HashMap<String, bool>,
    open: HashSet<String>,
}

impl Folder {
    fn ready(&self, t: &Timing, quiet: Duration) -> Instant {
        let ready = if self.open.is_empty() && !self.done.is_empty() {
            self.done_at + t.quick.max(quiet).min(t.settle)
        } else {
            self.last + t.settle
        };
        ready.min(self.first + t.max_delay)
    }
}

/// The changes waiting, by folder. Goes along with a `Pending`, taken together.
#[derive(Default)]
pub(crate) struct Tempo {
    folders: HashMap<String, Folder>,
    /// Paths noted in `folders`.
    paths: usize,
    /// Too many paths, or a change without one: `folders` no longer says it all.
    batch: bool,
    /// Time of the first and of the latest change waiting.
    times: Option<(Instant, Instant)>,
    /// Latest deletions, waiting or handled.
    deletions: VecDeque<Instant>,
}

impl Tempo {
    /// Something changed, no telling what.
    pub fn plain(&mut self, now: Instant) {
        self.batch = true;
        self.touch(now);
    }

    fn touch(&mut self, now: Instant) {
        self.times = Some((self.times.map_or(now, |t| t.0), now));
    }

    /// The entry `name` of `folder` changed.
    pub fn mark(&mut self, folder: &str, name: &str, mark: Mark, now: Instant) {
        self.touch(now);
        if mark == Mark::Deleted {
            self.deletions.push_back(now);
            if self.deletions.len() > FEW_DELETIONS + 1 {
                self.deletions.pop_front();
            }
        }
        if self.batch {
            return;
        }
        if !self.folders.contains_key(folder) {
            let new = Folder {
                first: now,
                last: now,
                done_at: now,
                done: HashMap::new(),
                open: HashSet::new(),
            };
            self.folders.insert(folder.to_owned(), new);
        }
        let Some(f) = self.folders.get_mut(folder) else {
            return;
        };
        f.last = now;
        let before = f.done.remove(name);
        let known = before.is_some() | f.open.remove(name);
        match mark {
            Mark::Done | Mark::Deleted => {
                f.done_at = now;
                f.done.insert(name.to_owned(), mark == Mark::Deleted);
            }
            Mark::Open => {
                f.open.insert(name.to_owned());
            }
            // What was removed is the version Jumelle's copy replaced.
            Mark::Echo if before == Some(true) => {
                self.deletions.pop_back();
            }
            Mark::Echo => {}
        }
        self.paths += usize::from(!known);
        if self.paths > FEW {
            self.batch = true;
            self.folders.clear();
        }
    }

    pub fn times(&self) -> Option<(Instant, Instant)> {
        self.times
    }

    fn mass_deletion(&self, now: Instant) -> bool {
        let recent = |t: &&Instant| now.saturating_duration_since(**t) < DELETION_WINDOW;
        self.deletions.iter().filter(recent).count() > FEW_DELETIONS
    }

    /// When to act on what waits. `quiet` is the quiet time a folder has earned
    /// ([`Heat::quiet`]). `None` if nothing waits.
    pub fn ready(
        &self,
        t: &Timing,
        now: Instant,
        quiet: impl Fn(&str, Instant) -> Duration,
    ) -> Option<Instant> {
        let (first, last) = self.times?;
        if self.batch || self.mass_deletion(now) {
            return Some((last + t.settle).min(first + t.max_delay));
        }
        (self.folders.iter())
            .map(|(dir, f)| f.ready(t, quiet(dir, f.first)))
            .min()
    }

    /// Forgets what waits, except the folders where a file is still being written, which
    /// keep waiting: they are returned, for the caller to keep their hints too. `also`
    /// says that a folder's hints cannot stay (it is part of a larger one).
    pub fn take(&mut self, t: &Timing, now: Instant, also: impl Fn(&str) -> bool) -> Taken {
        let folders = std::mem::take(&mut self.folders);
        let whole = self.batch || self.mass_deletion(now);
        (self.batch, self.paths, self.times) = (false, 0, None);
        let mut taken = Taken::default();
        for (dir, f) in folders {
            let writing = !f.open.is_empty() && f.done.is_empty();
            if !whole && writing && !also(&dir) && f.ready(t, Duration::ZERO) > now {
                self.paths += f.open.len();
                let (first, last) = self.times.unwrap_or((f.first, f.last));
                self.times = Some((first.min(f.first), last.max(f.last)));
                taken.left.push(dir.clone());
                self.folders.insert(dir, f);
            } else if !f.done.is_empty() {
                taken.done.push(dir);
            }
        }
        taken
    }

    /// Forgets everything that waits.
    pub fn clear(&mut self) {
        self.folders.clear();
        (self.batch, self.paths, self.times) = (false, 0, None);
    }
}

/// What [`Tempo::take`] did.
#[derive(Default)]
pub(crate) struct Taken {
    /// Folders that keep waiting.
    pub left: Vec<String>,
    /// Folders taken with a finished change, for [`Heat::ran`].
    pub done: Vec<String>,
}

/// Rounds a folder may trigger in a row before its quiet time grows.
const FREE_ROUNDS: u32 = 20;
/// First quiet time past them, doubled each round.
const HOT_QUIET: Duration = Duration::from_millis(10);
/// Every this long without a change makes up for one round.
const COOL: Duration = Duration::from_millis(100);
const MAX_LEVEL: u32 = FREE_ROUNDS + 12;
/// Folders followed at once.
const MAX_HOT: usize = 1024;

/// Which folders changed again right after each of their latest rounds.
#[derive(Default)]
pub(crate) struct Heat {
    folders: HashMap<String, (u32, Instant)>,
}

impl Heat {
    fn level(&self, dir: &str, changed: Instant) -> u32 {
        self.folders.get(dir).map_or(0, |(level, ran)| {
            let rest = changed.saturating_duration_since(*ran).as_millis() / COOL.as_millis();
            level.saturating_sub(u32::try_from(rest).unwrap_or(u32::MAX))
        })
    }

    /// The quiet time of `dir`, whose first waiting change came at `changed`.
    pub fn quiet(&self, dir: &str, changed: Instant) -> Duration {
        match self.level(dir, changed).checked_sub(FREE_ROUNDS) {
            None | Some(0) => Duration::ZERO,
            Some(past) => HOT_QUIET * (1 << (past - 1).min(12)),
        }
    }

    /// A round handled a finished change of `dir`.
    pub fn ran(&mut self, dir: &str, now: Instant) {
        let level = (self.level(dir, now) + 1).min(MAX_LEVEL);
        if self.folders.len() >= MAX_HOT && !self.folders.contains_key(dir) {
            self.folders.retain(|_, (level, ran)| {
                now.saturating_duration_since(*ran) < COOL * *level && *level > 1
            });
            if self.folders.len() >= MAX_HOT {
                return;
            }
        }
        self.folders.insert(dir.to_owned(), (level, now));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Timing = Timing {
        quick: Duration::from_millis(10),
        settle: Duration::from_millis(100),
        max_delay: Duration::from_secs(1),
    };

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn none(_: &str, _: Instant) -> Duration {
        Duration::ZERO
    }

    #[test]
    fn a_finished_change_is_quick_and_an_unfinished_one_waits_for_quiet() {
        let t0 = Instant::now();
        let mut t = Tempo::default();
        assert_eq!(t.ready(&T, t0, none), None);
        t.mark("a", "f", Mark::Open, t0);
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(100)));
        t.mark("a", "f", Mark::Open, t0 + ms(50));
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(150)));
        t.mark("a", "f", Mark::Done, t0 + ms(60));
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(70)));
        // A neighbour still being written holds the folder back, but only that folder.
        t.mark("a", "g", Mark::Open, t0 + ms(61));
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(161)));
        t.mark("b", "x", Mark::Deleted, t0 + ms(62));
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(72)));
    }

    #[test]
    fn an_echo_neither_hurries_nor_delays() {
        let t0 = Instant::now();
        let mut t = Tempo::default();
        t.mark("a", "copied", Mark::Echo, t0);
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(100)));
        t.mark("a", "edited", Mark::Done, t0 + ms(5));
        t.mark("a", "copied", Mark::Echo, t0 + ms(6));
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(15)));
        // The removal of the version a copy replaced is part of the echo.
        t.clear();
        t.mark("a", "f", Mark::Deleted, t0);
        t.mark("a", "f", Mark::Echo, t0 + ms(1));
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(101)));
        for i in 0..3 * FEW_DELETIONS {
            t.mark("a", &format!("f{i}"), Mark::Deleted, t0);
            t.mark("a", &format!("f{i}"), Mark::Echo, t0);
        }
        assert!(!t.mass_deletion(t0), "replacements are not deletions");
    }

    #[test]
    fn a_file_that_never_stops_changing_is_taken_after_the_longest_delay() {
        let t0 = Instant::now();
        let mut t = Tempo::default();
        for i in 0..40 {
            t.mark("a", "log", Mark::Open, t0 + ms(i * 50));
        }
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(1000)));
    }

    #[test]
    fn many_changes_are_one_batch() {
        let t0 = Instant::now();
        let mut t = Tempo::default();
        for i in 0..=FEW {
            t.mark(&format!("d{i}"), "f", Mark::Done, t0);
        }
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(100)));
        t.take(&T, t0 + ms(100), |_| false);
        t.mark("d", "f", Mark::Done, t0);
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(10)), "the next is not");
        t.plain(t0);
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(100)));
    }

    #[test]
    fn deletions_already_handled_count_towards_a_mass_deletion() {
        let t0 = Instant::now();
        let mut t = Tempo::default();
        for i in 0..=FEW_DELETIONS as u64 {
            let now = t0 + ms(i * 20);
            t.mark("d", &format!("f{i}"), Mark::Deleted, now);
            let quick = t.ready(&T, now, none) == Some(now + ms(10));
            assert_eq!(quick, i < FEW_DELETIONS as u64, "deletion {i}");
            t.take(&T, now, |_| false);
        }
        let later = t0 + ms(2000);
        t.mark("d", "last", Mark::Deleted, later);
        assert_eq!(t.ready(&T, later, none), Some(later + ms(10)));
    }

    #[test]
    fn a_folder_being_written_is_left_waiting_with_its_own_clock() {
        let t0 = Instant::now();
        let mut t = Tempo::default();
        t.mark("big", "video", Mark::Open, t0);
        t.mark("part", "of a larger hint", Mark::Open, t0);
        t.mark("src", "f", Mark::Done, t0 + ms(20));
        t.mark("echo", "f", Mark::Echo, t0 + ms(20));
        let taken = t.take(&T, t0 + ms(30), |d| d == "part");
        assert_eq!(taken.left, ["big"]);
        assert_eq!(taken.done, ["src"]);
        assert_eq!(t.times(), Some((t0, t0)));
        assert_eq!(t.ready(&T, t0, none), Some(t0 + ms(100)));
        let taken = t.take(&T, t0 + ms(100), |_| false);
        assert!(taken.left.is_empty() && t.times().is_none());
    }

    #[test]
    fn a_folder_that_never_rests_gets_slower_and_recovers() {
        let mut now = Instant::now();
        let mut heat = Heat::default();
        for _ in 0..FREE_ROUNDS {
            assert_eq!(heat.quiet("logs", now), Duration::ZERO);
            now += ms(50);
            heat.ran("logs", now);
        }
        let mut last = Duration::ZERO;
        for _ in 0..6 {
            now += ms(50);
            heat.ran("logs", now);
            assert!(heat.quiet("logs", now + ms(50)) > last);
            last = heat.quiet("logs", now + ms(50));
        }
        assert!(last > T.settle, "{last:?}: as slow as the setting allows");
        assert_eq!(heat.quiet("src", now), Duration::ZERO, "others stay quick");
        assert_eq!(heat.quiet("logs", now + ms(1000)), Duration::ZERO);
        // Edits a tenth of a second apart never heat a folder.
        for _ in 0..100 {
            now += ms(110);
            assert_eq!(heat.quiet("edited", now), Duration::ZERO);
            heat.ran("edited", now);
        }
    }

    #[test]
    fn heat_is_bounded() {
        let now = Instant::now();
        let mut heat = Heat::default();
        for i in 0..3 * MAX_HOT {
            heat.ran(&format!("d{i}"), now);
        }
        assert!(heat.folders.len() <= MAX_HOT);
    }
}
