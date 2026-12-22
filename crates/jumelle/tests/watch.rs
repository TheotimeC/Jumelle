//! `jumelle::watch` through its public API, against an in-process peer over OS pipes
//! and the real change notifications of the OS the tests run on (NTFS on Windows CI,
//! ext4 on Linux CI).

use jumelle::{Session, StopToken, SyncOptions, WatchEvent, WatchMode, WatchOptions, serve, watch};
use std::{
    fs, io,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

#[test]
fn watch_follows_changes_on_both_sides_and_stops_on_request() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let (local, remote) = (tmp.path().join("windows"), tmp.path().join("wsl"));
    fs::create_dir(&local)?;
    fs::create_dir(&remote)?;
    let stop = StopToken::new();
    let (tx, events) = mpsc::channel();
    let mut peers = Vec::new();
    let mut options = WatchOptions::default();
    options.debounce = Duration::from_millis(30);
    options.rescan = None;

    let watcher = {
        let (local, remote, stop) = (local.clone(), remote.clone(), stop.clone());
        let (peer_tx, peer_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            let handle = scope.spawn(|| {
                watch(
                    || {
                        let (from_peer, to_controller) = io::pipe()?;
                        let (from_controller, to_peer) = io::pipe()?;
                        let root = remote.clone();
                        peer_tx
                            .send(std::thread::spawn(move || {
                                serve(&root, from_controller, to_controller)
                            }))
                            .unwrap();
                        Session::from_streams(&local, from_peer, to_peer, SyncOptions::default())
                    },
                    &options,
                    &stop,
                    |event| match event {
                        WatchEvent::Mode(mode) => tx.send(format!("mode {mode:?}")).unwrap(),
                        WatchEvent::Round(round) => {
                            for c in &round.report.copied {
                                tx.send(format!(
                                    "copied {} targeted={}",
                                    c.path, round.report.targeted
                                ))
                                .unwrap();
                            }
                            if round.report.copied.is_empty() {
                                tx.send("empty round".into()).unwrap();
                            }
                        }
                        _ => {}
                    },
                )
            });
            let wait_for = |needle: &str| {
                let deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    let left = deadline.saturating_duration_since(Instant::now());
                    let line: String = events
                        .recv_timeout(left)
                        .unwrap_or_else(|_| panic!("no {needle:?}"));
                    if line.contains(needle) {
                        return line;
                    }
                }
            };
            assert!(wait_for("mode").contains(&format!("{:?}", WatchMode::Events)));
            wait_for("empty round");

            fs::write(local.join("from-windows.txt"), b"w").unwrap();
            assert!(wait_for("copied from-windows.txt").ends_with("targeted=true"));
            fs::create_dir_all(remote.join("deep/er")).unwrap();
            fs::write(remote.join("deep/er/from-linux.txt"), b"l").unwrap();
            wait_for("copied deep/er/from-linux.txt");
            assert_eq!(
                fs::read(local.join("deep/er/from-linux.txt")).unwrap(),
                b"l"
            );
            assert_eq!(fs::read(remote.join("from-windows.txt")).unwrap(), b"w");

            stop.stop();
            let result = handle.join().unwrap();
            peers.extend(peer_rx.try_iter());
            result
        })
    };
    watcher?;
    for peer in peers {
        peer.join().unwrap()?;
    }
    Ok(())
}

/// Stops a watcher when dropped, including during a panic.
struct StopOnDrop(StopToken);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

/// Waits until `done` holds, failing with `what` after a while.
fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !done() {
        assert!(Instant::now() < deadline, "never happened: {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Deletes a folder like a user would. On Windows CI the "WSL" folder is on NTFS too,
/// where a round reading a folder makes its deletion fail for a moment. A real one is on
/// ext4, where an open folder can be deleted.
fn remove_folder(path: &Path) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match fs::remove_dir_all(path) {
            Err(e)
                if cfg!(windows)
                    && matches!(e.raw_os_error(), Some(5 | 32 | 145))
                    && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            result => return result,
        }
    }
}

#[test]
fn watch_propagates_edits_deletions_and_folder_deletions() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let (local, remote) = (tmp.path().join("windows"), tmp.path().join("wsl"));
    fs::create_dir_all(local.join("project/src"))?;
    fs::create_dir(&remote)?;
    fs::write(local.join("project/src/lib.rs"), b"v1")?;
    fs::write(local.join("project/README"), b"readme")?;
    fs::write(local.join("notes.txt"), b"notes")?;
    let stop = StopToken::new();
    let (tx, rounds) = mpsc::channel();
    let mut options = WatchOptions::default();
    options.debounce = Duration::from_millis(30);
    options.rescan = None;
    let (peer_tx, peer_rx) = mpsc::channel();
    let result = std::thread::scope(|scope| {
        let handle = {
            let (local, remote, stop) = (local.clone(), remote.clone(), stop.clone());
            scope.spawn(move || {
                watch(
                    || {
                        let (from_peer, to_controller) = io::pipe()?;
                        let (from_controller, to_peer) = io::pipe()?;
                        let root = remote.clone();
                        peer_tx
                            .send(std::thread::spawn(move || {
                                serve(&root, from_controller, to_controller)
                            }))
                            .unwrap();
                        Session::from_streams(&local, from_peer, to_peer, SyncOptions::default())
                    },
                    &options,
                    &stop,
                    |event| {
                        if let WatchEvent::Round(round) = event {
                            let _ = tx.send(round.report.clone());
                        }
                    },
                )
            })
        };
        // Stops the watcher even when a check panics, or the scope would wait forever.
        let _stop_on_exit = StopOnDrop(stop.clone());
        let check = || -> io::Result<()> {
            eventually("the first round", || {
                fs::read(remote.join("project/src/lib.rs")).is_ok_and(|d| d == b"v1")
            });
            // An edit in WSL reaches Windows.
            fs::write(remote.join("project/src/lib.rs"), b"v2 from wsl")?;
            eventually("the WSL edit on Windows", || {
                fs::read(local.join("project/src/lib.rs")).is_ok_and(|d| d == b"v2 from wsl")
            });
            // A deletion on Windows reaches WSL (into its trash).
            fs::remove_file(local.join("notes.txt"))?;
            eventually("the Windows deletion in WSL", || {
                !remote.join("notes.txt").exists()
            });
            // A folder deleted in WSL disappears from Windows, content and all.
            remove_folder(&remote.join("project"))?;
            eventually("the folder deletion on Windows", || {
                !local.join("project").exists()
            });
            // The files are gone before the round that removed them is reported.
            let expected = ["notes.txt", "project/README", "project/src/lib.rs"];
            let mut deleted = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !expected.iter().all(|e| deleted.iter().any(|p| p == e)) {
                let left = deadline.saturating_duration_since(Instant::now());
                match rounds.recv_timeout(left) {
                    Ok(report) => deleted.extend(report.deleted.into_iter().map(|d| d.path)),
                    Err(_) => panic!("not all reported deleted: {deleted:?}"),
                }
            }
            Ok(())
        };
        let checked = check();
        stop.stop();
        let watched = handle.join().unwrap();
        checked.and(watched)
    });
    for peer in peer_rx.try_iter() {
        peer.join().unwrap()?;
    }
    result
}

/// A lot held by the mass-change guard is not drained by the targeted rounds of a watch
/// (ADR 0021): six WSL edits in three folders, limit 3, are held by the first round; an
/// edit in WSL of a held file, or a new file next to held ones, triggers a round over that
/// folder only, which holds them still (two per folder, under the limit) and applies the
/// rest.
#[test]
fn targeted_rounds_of_a_watch_never_drain_a_held_lot() -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let (local, remote) = (tmp.path().join("windows"), tmp.path().join("wsl"));
    let state = tmp.path().join("state");
    fs::create_dir(&local)?;
    fs::create_dir(&remote)?;
    let name = |i: usize| format!("d{}/f{i}", i % 3);
    for i in 0..6 {
        fs::create_dir_all(local.join(format!("d{}", i % 3)))?;
        fs::write(local.join(name(i)), b"windows")?;
    }
    let sync_options = SyncOptions::default()
        .state_dir(Some(state))
        .mass_delete(3, 0.0);
    let connect =
        |options: SyncOptions| -> io::Result<(Session, std::thread::JoinHandle<io::Result<()>>)> {
            let (from_peer, to_controller) = io::pipe()?;
            let (from_controller, to_peer) = io::pipe()?;
            let root = remote.clone();
            let peer = std::thread::spawn(move || serve(&root, from_controller, to_controller));
            Ok((
                Session::from_streams(&local, from_peer, to_peer, options)?,
                peer,
            ))
        };
    let (mut session, peer) = connect(sync_options.clone())?;
    session.sync()?;
    drop(session);
    peer.join().unwrap()?;
    for i in 0..6 {
        fs::write(remote.join(name(i)), b"wsl 1")?;
    }
    let stop = StopToken::new();
    let (tx, rounds) = mpsc::channel();
    let mut options = WatchOptions::default();
    options.debounce = Duration::from_millis(30);
    options.rescan = None;
    let (peer_tx, peer_rx) = mpsc::channel();
    let result = std::thread::scope(|scope| {
        let handle = {
            let stop = stop.clone();
            let sync_options = sync_options.clone();
            scope.spawn(move || {
                watch(
                    || {
                        let (session, peer) = connect(sync_options.clone())?;
                        peer_tx.send(peer).unwrap();
                        Ok(session)
                    },
                    &options,
                    &stop,
                    |event| {
                        if let WatchEvent::Round(round) = event {
                            let _ = tx.send(round.report.clone());
                        }
                    },
                )
            })
        };
        let _stop_on_exit = StopOnDrop(stop.clone());
        let check = || -> io::Result<()> {
            let next = |what: &str| {
                rounds
                    .recv_timeout(Duration::from_secs(15))
                    .unwrap_or_else(|_| panic!("no round: {what}"))
            };
            let held = |r: &jumelle::SyncReport| {
                let mut held: Vec<String> = (r.skipped.iter())
                    .filter(|s| s.reason == jumelle::SkipReason::MassOverwrite)
                    .map(|s| s.path.clone())
                    .collect();
                held.sort();
                held
            };
            // The first round is full: all six held.
            let first = next("the first round");
            assert!(!first.targeted && held(&first).len() == 6, "{first:?}");
            let lot = first.held_lot.expect("a held lot");
            // WSL saves a held file again: a round over d0 holds d0's two, with the new
            // version under a new id.
            fs::write(remote.join(name(0)), b"wsl 2")?;
            let mut r = next("the round over d0");
            while held(&r).is_empty() {
                r = next("the round over d0");
            }
            assert!(r.targeted, "{r:?}");
            assert_eq!(held(&r), [name(0), name(3)], "{r:?}");
            assert!(r.held_lot.is_some_and(|id| id > lot), "{r:?}");
            // A new file next to held ones: copied, the held ones kept.
            fs::write(remote.join("d1/new"), b"new")?;
            eventually("the new file on Windows", || local.join("d1/new").exists());
            for i in 0..6 {
                assert_eq!(fs::read(local.join(name(i)))?, b"windows", "{}", name(i));
            }
            Ok(())
        };
        let checked = check();
        stop.stop();
        let watched = handle.join().unwrap();
        checked.and(watched)
    });
    for peer in peer_rx.try_iter() {
        peer.join().unwrap()?;
    }
    result?;
    // A full round after the watch, under the limit for each folder: all still held.
    let (mut session, peer) = connect(sync_options)?;
    let r = session.sync()?;
    assert_eq!(
        r.skipped
            .iter()
            .filter(|s| s.reason == jumelle::SkipReason::MassOverwrite)
            .count(),
        6,
        "{r:?}"
    );
    drop(session);
    peer.join().unwrap()?;
    for i in 0..6 {
        assert_eq!(fs::read(local.join(name(i)))?, b"windows");
    }
    Ok(())
}

/// `jumelle watch` keeps status.json fresh while nothing happens (SPEC §12.3: at least
/// every heartbeat), with a short heartbeat injected so the test is fast.
#[test]
fn an_idle_watch_keeps_its_status_heartbeat_fresh() -> io::Result<()> {
    use jumelle::status::{self, Reporter, ReporterOptions, SessionInfo, State};
    let tmp = tempfile::tempdir()?;
    let (local, remote) = (tmp.path().join("windows"), tmp.path().join("wsl"));
    fs::create_dir(&local)?;
    fs::create_dir(&remote)?;
    fs::write(local.join("a.txt"), b"a")?;
    let state = tmp.path().join("state");
    let stop = StopToken::new();
    let mut options = WatchOptions::default();
    options.rescan = None;
    let heartbeat = Duration::from_millis(100);
    let reporter = Reporter::new(
        SessionInfo::new("watch", "w", "l", ""),
        ReporterOptions::default().heartbeat(heartbeat),
    );
    let (peer_tx, peer_rx) = mpsc::channel();
    let (round_tx, rounds) = mpsc::channel();
    let result = std::thread::scope(|scope| {
        let handle = scope.spawn(|| {
            watch(
                || {
                    let (from_peer, to_controller) = io::pipe()?;
                    let (from_controller, to_peer) = io::pipe()?;
                    let root = remote.clone();
                    peer_tx
                        .send(std::thread::spawn(move || {
                            serve(&root, from_controller, to_controller)
                        }))
                        .unwrap();
                    let options = SyncOptions::default()
                        .state_dir(Some(state.clone()))
                        .on_progress(reporter.progress_hook());
                    let session = Session::from_streams(&local, from_peer, to_peer, options)?;
                    reporter.attach(session.status_file().unwrap());
                    reporter.connected();
                    Ok(session)
                },
                &options,
                &stop,
                |event| {
                    reporter.watch_event(&event);
                    if let WatchEvent::Round(_) = event {
                        let _ = round_tx.send(());
                    }
                },
            )
        });
        let _guard = StopOnDrop(stop.clone());
        rounds
            .recv_timeout(Duration::from_secs(15))
            .expect("no first round");
        // The first round's own copy is seen by the watchers: wait for the echo rounds
        // to settle.
        let mut seen = 1;
        while rounds.recv_timeout(Duration::from_millis(700)).is_ok() {
            seen += 1;
        }
        let file = reporter.status_file().unwrap();
        let read = || status::read_status(&file).ok();
        eventually("the last round is in status.json", || {
            read().is_some_and(|s| s.last_cycle.as_ref().is_some_and(|c| c.number == seen))
        });
        let first = read().unwrap();
        assert_eq!((first.state, first.running), (State::Synced, true));
        assert_eq!(first.command, "watch");
        assert_eq!(first.heartbeat.interval_ms, 100);
        assert!(first.last_cycle.as_ref().unwrap().cause.is_some());
        // Three more heartbeats, with no round in between.
        let mut at = first.heartbeat.at;
        for _ in 0..3 {
            eventually("a newer heartbeat", || {
                read().is_some_and(|s| s.heartbeat.at > at)
            });
            let s = read().unwrap();
            assert_eq!(s.last_cycle, first.last_cycle, "no round ran");
            // Well within the 5 s of SPEC §12.3 (a loaded machine may stretch 100 ms).
            assert!(s.heartbeat.at.millis() - at.millis() < 5000);
            at = s.heartbeat.at;
        }
        assert!(rounds.try_recv().is_err(), "idle: no round");
        stop.stop();
        let result = handle.join().unwrap();
        reporter.finish();
        let last = read().unwrap();
        assert!(!last.running);
        assert_eq!(
            status::observe(&last, status::Timestamp::now(), None).offline,
            Some(status::OfflineReason::Stopped)
        );
        result
    });
    for peer in peer_rx.try_iter() {
        peer.join().unwrap()?;
    }
    result
}
