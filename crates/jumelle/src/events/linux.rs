//! inotify, one watch per directory.
//!
//! Directories are opened component by component without following links (cap-std) and
//! watched through `/proc/self/fd/N`, which names the exact directory that was opened: a
//! hostile tree cannot redirect a watch outside the root by swapping a directory for a
//! link while the walk is running.

use super::*;
use crate::{
    scan::MAX_PATH,
    scope::{Batch, Change},
    tempo::Mark,
};
use cap_fs_ext::DirExt;
use jumelle_path::TreePath;
use rustix::{
    event::{EventfdFlags, PollFd, PollFlags, eventfd, poll},
    fd::{AsFd, AsRawFd, OwnedFd},
    fs::inotify::{self, CreateFlags, ReadFlags, WatchFlags},
    io::Errno,
};
use std::{collections::HashMap, mem::MaybeUninit, thread::JoinHandle};

/// More directories than this are not watched, to bound kernel memory; the source then
/// reports itself unreliable and the controller polls with full scans.
const MAX_WATCHES: usize = 200_000;

const MASK: WatchFlags = WatchFlags::CREATE
    .union(WatchFlags::DELETE)
    .union(WatchFlags::MODIFY)
    .union(WatchFlags::CLOSE_WRITE)
    .union(WatchFlags::MOVED_FROM)
    .union(WatchFlags::MOVED_TO)
    .union(WatchFlags::ONLYDIR);

pub struct Source {
    stop: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Source {
    fn drop(&mut self) {
        let _ = rustix::io::write(&self.stop, &1u64.to_ne_bytes());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub fn start(
    _root: &Path,
    dir: &Arc<Dir>,
    ignore: Option<Gitignore>,
    dirty: Arc<Dirty>,
) -> io::Result<Source> {
    let inotify = Arc::new(inotify::init(CreateFlags::CLOEXEC | CreateFlags::NONBLOCK)?);
    let stop = eventfd(0, EventfdFlags::CLOEXEC)?;
    let mut watches = Watches {
        inotify: inotify.clone(),
        root: dir.clone(),
        ignore,
        dirty,
        by_wd: HashMap::new(),
        by_path: HashMap::new(),
    };
    // The root must be watchable (procfs mounted, inotify allowed); otherwise nothing
    // would ever be reported and the caller must not believe in events.
    watches.try_watch("", dir)?;
    watches.add_children("", dir.clone());
    let stopped = stop.try_clone()?;
    let thread = std::thread::Builder::new()
        .name("jumelle-inotify".into())
        .spawn(move || watches.run(&stopped))?;
    Ok(Source {
        stop,
        thread: Some(thread),
    })
}

struct Watches {
    inotify: Arc<OwnedFd>,
    root: Arc<Dir>,
    ignore: Option<Gitignore>,
    dirty: Arc<Dirty>,
    by_wd: HashMap<i32, String>,
    by_path: HashMap<String, i32>,
}

fn join(base: &str, name: &str) -> String {
    if base.is_empty() {
        name.to_owned()
    } else {
        format!("{base}/{name}")
    }
}

/// Whether this is what the kernel calls a file created without a name (`O_TMPFILE`), as
/// Jumelle's are until they are complete: `#` and its inode number. A real file may be
/// called that too; it is only acted on later.
fn unnamed(name: &str) -> bool {
    name.strip_prefix('#')
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl Watches {
    fn try_watch(&mut self, path: &str, dir: &Dir) -> io::Result<()> {
        if self.by_path.contains_key(path) {
            return Ok(());
        }
        if self.by_wd.len() >= MAX_WATCHES {
            self.dirty.unreliable();
            return Ok(());
        }
        let proc = format!("/proc/self/fd/{}", dir.as_fd().as_raw_fd());
        match inotify::add_watch(&*self.inotify, proc.as_str(), MASK) {
            Ok(wd) => {
                if let Some(old) = self.by_wd.insert(wd, path.to_owned()) {
                    self.by_path.remove(&old);
                }
                self.by_path.insert(path.to_owned(), wd);
                Ok(())
            }
            // The kernel's watch limit: events will be missing for the rest of the tree.
            Err(Errno::NOSPC) => {
                self.dirty.unreliable();
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Whether a directory found in the tree is to be watched at all.
    fn admitted(&self, path: &str) -> bool {
        TreePath::parse(path.as_bytes(), MAX_PATH).is_ok()
            && self
                .ignore
                .as_ref()
                .is_none_or(|gi| !crate::scope::is_ignored(gi, path, true))
    }

    /// Watches every directory below `dir` (already watched or not), skipping links,
    /// protected and excluded folders.
    fn add_children(&mut self, path: &str, dir: Arc<Dir>) {
        let mut stack = vec![(path.to_owned(), dir)];
        while let Some((path, dir)) = stack.pop() {
            let Ok(entries) = dir.entries() else { continue };
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let child = join(&path, &name);
                if !self.admitted(&child) {
                    continue;
                }
                let Ok(opened) = dir.open_dir_nofollow(&name) else {
                    continue;
                };
                // A directory that vanished or cannot be watched is simply not watched;
                // the scan after the hint covers what it held.
                if self.try_watch(&child, &opened).is_ok() {
                    stack.push((child, Arc::new(opened)));
                }
            }
        }
    }

    fn open(&self, path: &str) -> io::Result<Arc<Dir>> {
        let mut dir = self.root.clone();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            dir = Arc::new(dir.open_dir_nofollow(part)?);
        }
        Ok(dir)
    }

    fn add_tree(&mut self, path: &str) {
        if !self.admitted(path) {
            return;
        }
        if let Ok(dir) = self.open(path)
            && self.try_watch(path, &dir).is_ok()
        {
            self.add_children(path, dir);
        }
    }

    fn remove_tree(&mut self, path: &str) {
        let below = format!("{path}/");
        let gone: Vec<(i32, String)> = self
            .by_wd
            .iter()
            .filter(|(_, p)| p.as_str() == path || p.starts_with(&below))
            .map(|(wd, p)| (*wd, p.clone()))
            .collect();
        for (wd, p) in gone {
            let _ = inotify::remove_watch(&*self.inotify, wd);
            self.by_wd.remove(&wd);
            self.by_path.remove(&p);
        }
    }

    fn event(&mut self, wd: i32, flags: ReadFlags, name: Option<Vec<u8>>) {
        if flags.contains(ReadFlags::QUEUE_OVERFLOW) {
            self.dirty.everything();
            return;
        }
        if flags.contains(ReadFlags::IGNORED) {
            if let Some(path) = self.by_wd.remove(&wd)
                && self.by_path.get(&path) == Some(&wd)
            {
                self.by_path.remove(&path);
            }
            return;
        }
        let (Some(base), Some(name)) = (self.by_wd.get(&wd).cloned(), name) else {
            return;
        };
        let Ok(name) = String::from_utf8(name) else {
            // Reported as skipped by the scan of its folder.
            self.dirty.note(|p| p.folder(&base));
            return;
        };
        let child = join(&base, &name);
        let (change, mark) = if flags.contains(ReadFlags::ISDIR) {
            if flags.intersects(ReadFlags::CREATE | ReadFlags::MOVED_TO) {
                // Watch it before reporting it, so that what appears in it from now on
                // is seen; what was there before is found by the deep scan.
                self.add_tree(&child);
                (Change::NewDir, Mark::Done)
            } else if flags.intersects(ReadFlags::DELETE | ReadFlags::MOVED_FROM) {
                self.remove_tree(&child);
                (Change::Gone, Mark::Deleted)
            } else {
                return;
            }
        } else {
            // Unlike Windows, the kernel tells when a writer is done with a file. A name
            // that only appears is a file about to be written, or one Jumelle links into
            // place; one renamed away went to Jumelle's stores, or the new name follows.
            let mark = if unnamed(&name) {
                Mark::Echo
            } else if flags.intersects(ReadFlags::CLOSE_WRITE | ReadFlags::MOVED_TO) {
                Mark::Done
            } else if flags.contains(ReadFlags::DELETE) {
                Mark::Deleted
            } else if flags.contains(ReadFlags::MODIFY) {
                Mark::Open
            } else {
                Mark::Echo
            };
            (Change::File, mark)
        };
        let mut batch = Batch::default();
        batch.event(self.ignore.as_ref(), &child, change, mark);
        self.dirty.add(batch);
    }

    fn run(mut self, stop: &OwnedFd) {
        let mut buffer = vec![MaybeUninit::<u8>::uninit(); 1 << 16];
        let fd = self.inotify.clone();
        loop {
            let mut fds = [
                PollFd::new(&*fd, PollFlags::IN),
                PollFd::new(stop, PollFlags::IN),
            ];
            match poll(&mut fds, None) {
                Ok(_) => {}
                Err(Errno::INTR) => continue,
                Err(_) => {
                    self.dirty.unreliable();
                    return;
                }
            }
            if !fds[1].revents().is_empty() {
                return;
            }
            let mut reader = inotify::Reader::new(&*fd, &mut buffer);
            loop {
                let (wd, flags, name) = match reader.next() {
                    Ok(e) => (
                        e.wd(),
                        e.events(),
                        e.file_name().map(|n| n.to_bytes().to_vec()),
                    ),
                    Err(Errno::AGAIN) => break,
                    Err(Errno::INTR) => continue,
                    Err(_) => {
                        self.dirty.unreliable();
                        return;
                    }
                };
                self.event(wd, flags, name);
            }
        }
    }
}
