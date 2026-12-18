//! The native watchers against a real folder (inotify on ext4, `ReadDirectoryChangesExW`
//! on NTFS). Events are asynchronous: every wait has a generous bound.

use super::*;
use crate::{scan::matcher, scope::Pending, tree::Tree};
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
