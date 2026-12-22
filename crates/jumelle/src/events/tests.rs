//! The native watchers against a real folder (inotify on ext4, `ReadDirectoryChangesExW`
//! on NTFS). Events are asynchronous: every wait has a generous bound.

use super::*;
use crate::{
    Durability,
    publish::{Incoming, Publisher},
    scan::matcher,
    scope::Pending,
    tempo::Timing,
    tree::Tree,
};
use std::{
    fs,
    time::{Duration, Instant},
};

fn watch(root: &Path, patterns: &[&str]) -> (Arc<Dirty>, EventSource) {
    let tree = Tree::open(root).unwrap();
    let dirty = Arc::new(Dirty::new());
    let ignore = matcher(&patterns.iter().map(|p| p.to_string()).collect::<Vec<_>>()).unwrap();
    let source = EventSource::start(root, tree.root(), ignore, dirty.clone()).unwrap();
    (dirty, source)
}

/// Waits until `done` accepts what is pending (without taking it).
fn until(dirty: &Dirty, done: impl Fn(&Pending) -> bool) -> Pending {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let pending = dirty.peek();
        if done(&pending) {
            return pending;
        }
        assert!(
            Instant::now() < deadline,
            "no matching event, got {pending:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn shallow(p: &Pending, dir: &str) -> bool {
    p.scope.shallow.contains(dir) || p.scope.deep.contains(dir) || p.everything
}

#[test]
fn files_at_every_depth_name_their_folder() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("a/b")).unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    fs::write(tmp.path().join("top.txt"), b"1").unwrap();
    fs::write(tmp.path().join("a/b/deep.txt"), b"2").unwrap();
    let p = until(&dirty, |p| {
        p.scope.shallow.contains("") && p.scope.shallow.contains("a/b")
    });
    assert!(!p.everything && p.scope.deep.is_empty(), "{p:?}");
}

#[test]
fn modified_and_deleted_files_are_seen() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("d")).unwrap();
    fs::write(tmp.path().join("d/f"), b"one").unwrap();
    fs::write(tmp.path().join("g"), b"one").unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    fs::write(tmp.path().join("d/f"), b"two, longer").unwrap();
    until(&dirty, |p| shallow(p, "d"));
    dirty.take();
    fs::remove_file(tmp.path().join("g")).unwrap();
    until(&dirty, |p| shallow(p, ""));
}

const TIMING: Timing = Timing {
    quick: Duration::from_millis(5),
    settle: Duration::from_secs(600),
    max_delay: Duration::from_secs(1200),
};

/// Waits until what is pending is worth acting on at once, or not.
fn until_quick(dirty: &Dirty, quick: bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let now = Instant::now();
        let ready = dirty.ready(&TIMING, now, |_, _| Duration::ZERO);
        if ready.is_some_and(|t| (t < now + Duration::from_secs(60)) == quick) {
            return;
        }
        assert!(now < deadline, "not as quick as expected ({quick})");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Lets the events of what was just done arrive.
fn events_arrive() {
    std::thread::sleep(Duration::from_millis(200));
}

#[test]
fn a_finished_save_is_acted_on_at_once() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("f"), b"one").unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    // In place, as a new file, through a temporary file, and a deletion.
    fs::write(tmp.path().join("f"), b"two, longer").unwrap();
    until_quick(&dirty, true);
    dirty.take();
    fs::write(tmp.path().join("g"), b"new").unwrap();
    until_quick(&dirty, true);
    dirty.take();
    fs::write(tmp.path().join("f.tmp"), b"three").unwrap();
    events_arrive();
    dirty.take();
    fs::rename(tmp.path().join("f.tmp"), tmp.path().join("f")).unwrap();
    until_quick(&dirty, true);
    dirty.take();
    fs::remove_file(tmp.path().join("g")).unwrap();
    until_quick(&dirty, true);
}

#[test]
fn a_file_still_being_written_is_not_hurried() {
    use std::io::Write;
    let tmp = tempfile::tempdir().unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    // Linux tells when it is closed; Windows does not, so only a large file waits there.
    let mut file = fs::File::create(tmp.path().join("big")).unwrap();
    file.write_all(&vec![7u8; 2 << 20]).unwrap();
    file.flush().unwrap();
    events_arrive();
    until_quick(&dirty, false);
    drop(file);
    if cfg!(target_os = "linux") {
        until_quick(&dirty, true);
    }
}

#[test]
fn what_jumelle_publishes_is_a_hint_but_not_an_urgent_one() {
    let tmp = tempfile::tempdir().unwrap();
    let tree = Tree::open(tmp.path()).unwrap();
    fs::create_dir(tmp.path().join(".jumelle")).unwrap();
    fs::write(tmp.path().join("f"), b"old").unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    // As a round replaces a file: the old version moves to a store, the new one appears.
    fs::rename(tmp.path().join("f"), tmp.path().join(".jumelle/f")).unwrap();
    for durability in [Durability::Durable, Durability::Fast] {
        let name = format!(
            "f{}",
            if durability == Durability::Fast {
                "2"
            } else {
                ""
            }
        );
        let mut file = Incoming::begin(tree.root(), &name).unwrap();
        file.write_all(b"new content").unwrap();
        let mut publisher = Publisher::new(durability);
        let mut done = publisher.commit(0, file);
        done.extend(publisher.flush());
        assert!(done.iter().all(|(_, r)| r.is_ok()));
    }
    events_arrive();
    until_quick(&dirty, false);
    // Someone else's write to the same file is.
    fs::write(tmp.path().join("f"), b"edited").unwrap();
    until_quick(&dirty, true);
}

#[test]
fn a_new_folder_is_scanned_deeply_and_watched_from_then_on() {
    let tmp = tempfile::tempdir().unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    fs::create_dir_all(tmp.path().join("new/inner")).unwrap();
    until(&dirty, |p| p.scope.deep.contains("new") || p.everything);
    dirty.take();
    // The folder created after the watch started must report its own changes.
    std::thread::sleep(Duration::from_millis(200));
    fs::write(tmp.path().join("new/inner/late.txt"), b"x").unwrap();
    until(&dirty, |p| shallow(p, "new/inner"));
}

#[test]
fn a_folder_moved_in_with_content_is_one_deep_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = tmp.path().join("root");
    fs::create_dir(&root).unwrap();
    fs::create_dir_all(outside.path().join("pkg/src")).unwrap();
    fs::write(outside.path().join("pkg/src/lib.rs"), b"x").unwrap();
    let (dirty, _source) = watch(&root, &[]);
    // Same volume: a rename, which reports one event for the whole subtree.
    if fs::rename(outside.path().join("pkg"), root.join("pkg")).is_err() {
        return; // different volumes: nothing to test
    }
    until(&dirty, |p| p.scope.deep.contains("pkg") || p.everything);
}

#[test]
fn renamed_and_removed_folders_report_both_names() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("old/sub")).unwrap();
    fs::write(tmp.path().join("old/sub/f"), b"x").unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    fs::rename(tmp.path().join("old"), tmp.path().join("renamed")).unwrap();
    until(&dirty, |p| {
        p.everything || (p.scope.deep.contains("old") && p.scope.deep.contains("renamed"))
    });
    dirty.take();
    std::thread::sleep(Duration::from_millis(200));
    // The moved tree keeps being watched under its new name.
    fs::write(tmp.path().join("renamed/sub/g"), b"y").unwrap();
    until(&dirty, |p| shallow(p, "renamed/sub"));
    dirty.take();
    fs::remove_dir_all(tmp.path().join("renamed")).unwrap();
    until(&dirty, |p| {
        p.everything || p.scope.deep.contains("renamed") || p.scope.deep.contains("renamed/sub")
    });
}

#[test]
fn excluded_and_protected_paths_stay_silent() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("node_modules/pkg")).unwrap();
    fs::create_dir_all(tmp.path().join(".git")).unwrap();
    let (dirty, _source) = watch(tmp.path(), &["node_modules/", "*.log"]);
    fs::write(tmp.path().join("node_modules/pkg/index.js"), b"x").unwrap();
    fs::write(tmp.path().join(".git/HEAD"), b"x").unwrap();
    fs::write(tmp.path().join("debug.log"), b"x").unwrap();
    fs::create_dir(tmp.path().join("node_modules/pkg/sub")).unwrap();
    // A canary that must show up proves the watcher is alive and has caught up.
    fs::write(tmp.path().join("canary.txt"), b"x").unwrap();
    let p = until(&dirty, |p| shallow(p, ""));
    std::thread::sleep(Duration::from_millis(300));
    let p2 = dirty.peek();
    assert!(!p.everything, "{p:?}");
    assert_eq!(p2.scope.shallow.iter().collect::<Vec<_>>(), [""], "{p2:?}");
    assert!(p2.scope.deep.is_empty(), "{p2:?}");
}

#[test]
fn dropping_the_source_stops_it_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    let (dirty, source) = watch(tmp.path(), &[]);
    let started = Instant::now();
    drop(source);
    assert!(started.elapsed() < Duration::from_secs(3));
    fs::write(tmp.path().join("after"), b"x").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(dirty.peek().is_empty(), "no event after the source is gone");
}

#[test]
fn a_busy_folder_is_followed_without_losing_the_last_change() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir(tmp.path().join("busy")).unwrap();
    let (dirty, _source) = watch(tmp.path(), &[]);
    for i in 0..2000 {
        fs::write(tmp.path().join("busy").join(format!("f{i}")), b"x").unwrap();
    }
    until(&dirty, |p| shallow(p, "busy"));
    dirty.take();
    fs::write(tmp.path().join("busy/last"), b"y").unwrap();
    until(&dirty, |p| shallow(p, "busy"));
}
