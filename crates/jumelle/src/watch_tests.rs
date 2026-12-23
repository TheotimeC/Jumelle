//! The watching engine against real folders, an in-process peer and real change
//! notifications. Missed events are simulated by muting a hint accumulator.

#![allow(clippy::field_reassign_with_default, clippy::type_complexity)]

use super::*;
use crate::{
    SyncOptions,
    peer::{DirtyTap, Duplex, serve_with},
};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// What a test needs to know about a [`WatchEvent`].
#[derive(Debug)]
enum Seen {
    Mode(WatchMode),
    Round {
        cause: RoundCause,
        targeted: bool,
        copied: Vec<String>,
        conflicts: Vec<String>,
        skipped: Vec<(String, SkipReason)>,
        latency: Option<Duration>,
    },
    Disconnected,
}

/// A controller-side writer that can be cut, so that the peer sees the stream end.
struct Cuttable(Arc<Mutex<Option<std::io::PipeWriter>>>);

impl Write for Cuttable {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.0.lock().unwrap().as_mut() {
            Some(w) => w.write(buf),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self.0.lock().unwrap().as_mut() {
            Some(w) => w.flush(),
            None => Ok(()),
        }
    }
}

struct Harness {
    _tmp: tempfile::TempDir,
    local: PathBuf,
    remote: PathBuf,
    stop: StopToken,
    events: mpsc::Receiver<Seen>,
    watcher: Option<JoinHandle<io::Result<()>>>,
    peers: Arc<Mutex<Vec<JoinHandle<io::Result<()>>>>>,
    cut: Arc<Mutex<Option<Arc<Mutex<Option<std::io::PipeWriter>>>>>>,
    local_dirty: DirtyTap,
    peer_dirty: DirtyTap,
    connections: Arc<Mutex<u32>>,
}

fn fast() -> WatchOptions {
    let mut o = WatchOptions::default();
    o.debounce = Duration::from_millis(40);
    o.max_delay = Duration::from_millis(400);
    o.rescan = None;
    o.poll_interval = Duration::from_millis(100);
    o.min_full_gap = Duration::from_millis(200);
    o
}

impl Harness {
    fn start(options: WatchOptions) -> Self {
        Self::start_with(options, SyncOptions::default())
    }

    fn start_with(options: WatchOptions, sync: SyncOptions) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let (local, remote) = (tmp.path().join("windows"), tmp.path().join("wsl"));
        fs::create_dir(&local).unwrap();
        fs::create_dir(&remote).unwrap();
        let stop = StopToken::new();
        let (tx, events) = mpsc::channel();
        let peers: Arc<Mutex<Vec<JoinHandle<io::Result<()>>>>> = Arc::default();
        let cut: Arc<Mutex<Option<Arc<Mutex<Option<std::io::PipeWriter>>>>>> = Arc::default();
        let (local_dirty, peer_dirty): (DirtyTap, DirtyTap) = (Arc::default(), Arc::default());
        let connections = Arc::new(Mutex::new(0));
        let connect = {
            let (local, remote) = (local.clone(), remote.clone());
            let (peers, cut, peer_dirty, connections) = (
                peers.clone(),
                cut.clone(),
                peer_dirty.clone(),
                connections.clone(),
            );
            move || {
                *connections.lock().unwrap() += 1;
                let (from_peer, to_controller) = io::pipe()?;
                let (from_controller, to_peer) = io::pipe()?;
                let (root, tap) = (remote.clone(), peer_dirty.clone());
                peers.lock().unwrap().push(std::thread::spawn(move || {
                    serve_with(
                        &root,
                        None,
                        from_controller,
                        to_controller,
                        Duplex::Full,
                        Some(tap),
                        None,
                    )
                }));
                let writer = Arc::new(Mutex::new(Some(to_peer)));
                *cut.lock().unwrap() = Some(writer.clone());
                Session::from_streams(&local, from_peer, Cuttable(writer), sync.clone())
            }
        };
        let tap = local_dirty.clone();
        let token = stop.clone();
        let watcher = std::thread::spawn(move || {
            LOCAL_TAP.with(|t| *t.borrow_mut() = Some(tap));
            watch(connect, &options, &token, move |event| {
                let seen = match event {
                    WatchEvent::Mode(m) => Seen::Mode(m.clone()),
                    WatchEvent::Round(r) => Seen::Round {
                        cause: r.cause,
                        targeted: r.report.targeted,
                        copied: r.report.copied.iter().map(|c| c.path.clone()).collect(),
                        conflicts: r.conflicts.clone(),
                        skipped: r
                            .skipped
                            .iter()
                            .map(|s| (s.path.clone(), s.reason))
                            .collect(),
                        latency: r.latency,
                    },
                    WatchEvent::Disconnected { .. } => Seen::Disconnected,
                    // No peer started by this side: no limits warning.
                    WatchEvent::Warning(_) => return,
                };
                let _ = tx.send(seen);
            })
        });
        Self {
            _tmp: tmp,
            local,
            remote,
            stop,
            events,
            watcher: Some(watcher),
            peers,
            cut,
            local_dirty,
            peer_dirty,
            connections,
        }
    }

    /// Waits for the first event that `pick` accepts.
    fn wait<T>(&self, what: &str, mut pick: impl FnMut(&Seen) -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.events.recv_timeout(left) {
                Ok(seen) => {
                    if let Some(found) = pick(&seen) {
                        return found;
                    }
                }
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    fn settle(&self) {
        self.wait("the startup round", |s| {
            matches!(
                s,
                Seen::Round {
                    cause: RoundCause::Startup,
                    ..
                }
            )
            .then_some(())
        });
    }

    /// Waits for a round that copied `path`.
    fn copied(&self, path: &str) -> (RoundCause, bool, Option<Duration>) {
        self.wait(&format!("{path} to be copied"), |s| match s {
            Seen::Round {
                cause,
                targeted,
                copied,
                latency,
                ..
            } if copied.iter().any(|c| c == path) => Some((*cause, *targeted, *latency)),
            _ => None,
        })
    }

    fn quiet_for(&self, time: Duration) -> Vec<Seen> {
        std::thread::sleep(time);
        self.events.try_iter().collect()
    }

    /// Waits until a whole `window` passes with no event, so that late notifications
    /// (and the rounds they cause) are over: a fixed sleep is not enough on a loaded
    /// machine. Gives up after 30 s.
    fn until_quiet(&self, window: Duration) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.quiet_for(window).is_empty() {
            assert!(Instant::now() < deadline, "the watch never went quiet");
        }
    }

    fn write(root: &Path, path: &str, data: &[u8]) {
        let p = root.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    fn finish(mut self) {
        self.stop.stop();
        let result = self.watcher.take().unwrap().join().unwrap();
        result.unwrap();
        // The harness keeps a handle on the pipe (to cut it): let go so the peer sees EOF.
        if let Some(writer) = self.cut.lock().unwrap().take() {
            writer.lock().unwrap().take();
        }
        // Dropping the sessions ended the peers.
        for peer in self.peers.lock().unwrap().drain(..) {
            let _ = peer.join();
        }
    }
}

/// The latency a test accepts for one change. It only catches a change that is stuck
/// (waiting for the periodic rescan, for instance): the latency targets of SPEC §7.5 are
/// measured with `jumelle-bench`, not asserted here, since a loaded machine (the whole
/// suite in parallel) easily takes more than 3 s.
const LATENCY_CEILING: Duration = Duration::from_secs(15);

#[test]
fn changes_flow_both_ways_through_targeted_rounds() {
    let h = Harness::start(fast());
    h.wait("event mode", |s| {
        matches!(s, Seen::Mode(WatchMode::Events)).then_some(())
    });
    h.settle();

    Harness::write(&h.local, "docs/notes/a.txt", b"from windows");
    let (cause, targeted, latency) = h.copied("docs/notes/a.txt");
    assert_eq!((cause, targeted), (RoundCause::Changes, true));
    assert_eq!(
        fs::read(h.remote.join("docs/notes/a.txt")).unwrap(),
        b"from windows"
    );
    println!("windows -> wsl latency {latency:?}");
    assert!(latency.unwrap() < LATENCY_CEILING);

    Harness::write(&h.remote, "src/lib/b.txt", b"from linux");
    let (cause, targeted, latency) = h.copied("src/lib/b.txt");
    assert_eq!((cause, targeted), (RoundCause::Changes, true));
    assert_eq!(
        fs::read(h.local.join("src/lib/b.txt")).unwrap(),
        b"from linux"
    );
    println!("wsl -> windows latency {latency:?}");
    assert!(latency.unwrap() < LATENCY_CEILING);
    h.finish();
}

#[test]
fn an_idle_watch_does_no_work() {
    let h = Harness::start(fast());
    h.settle();
    // Echoes of the startup round, if any, die out; then nothing at all.
    let _ = h.quiet_for(Duration::from_millis(600));
    let later = h.quiet_for(Duration::from_millis(1500));
    assert!(later.is_empty(), "rounds while idle: {later:?}");
    h.finish();
}

#[test]
fn a_single_change_does_not_wait_for_the_debounce() {
    let mut options = fast();
    options.debounce = Duration::from_secs(20);
    options.max_delay = Duration::from_secs(60);
    let h = Harness::start(options.clone());
    h.settle();
    let quick = Duration::from_secs(10);
    for i in 0..3 {
        Harness::write(&h.local, "a/w.txt", format!("windows {i}").as_bytes());
        let (cause, targeted, latency) = h.copied("a/w.txt");
        assert!(cause == RoundCause::Changes && targeted);
        assert!(latency.is_some_and(|l| l < quick), "{latency:?}");
        Harness::write(&h.remote, "b/l.txt", format!("wsl {i}").as_bytes());
        let (_, _, latency) = h.copied("b/l.txt");
        assert!(latency.is_some_and(|l| l < quick), "{latency:?}");
    }
    h.finish();
    // Unless asked to.
    options.instant = false;
    options.debounce = Duration::from_millis(600);
    let h = Harness::start(options);
    h.settle();
    Harness::write(&h.local, "w.txt", b"windows");
    let (_, _, latency) = h.copied("w.txt");
    assert!(
        latency.is_some_and(|l| l >= Duration::from_millis(600)),
        "{latency:?}"
    );
    h.finish();
}

#[test]
fn a_burst_of_changes_is_batched_and_a_new_tree_arrives_whole() {
    let h = Harness::start(fast());
    h.settle();
    for i in 0..60 {
        Harness::write(
            &h.local,
            &format!("burst/{}/f{i}.txt", i % 6),
            format!("{i}").as_bytes(),
        );
    }
    // A whole tree appearing at once, as with a checkout or an unpacked archive.
    let outside = h._tmp.path().join("outside");
    for i in 0..10 {
        Harness::write(&outside, &format!("pkg/d{i}/f.txt"), b"pkg");
    }
    fs::rename(outside.join("pkg"), h.remote.join("pkg")).unwrap();
    let mut rounds = 0;
    let mut have = std::collections::BTreeSet::new();
    h.wait("the burst and the tree", |s| {
        if let Seen::Round { copied, .. } = s {
            rounds += 1;
            have.extend(copied.iter().cloned());
        }
        (have.len() >= 70).then_some(())
    });
    assert!(rounds <= 8, "{rounds} rounds for one burst");
    assert_eq!(fs::read(h.remote.join("burst/3/f9.txt")).unwrap(), b"9");
    assert_eq!(fs::read(h.local.join("pkg/d7/f.txt")).unwrap(), b"pkg");
    h.finish();
}

#[test]
fn events_the_watchers_missed_are_found_by_the_periodic_rescan() {
    let mut options = fast();
    options.rescan = Some(Duration::from_millis(700));
    let h = Harness::start(options);
    h.settle();
    h.local_dirty
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_muted(true);
    h.peer_dirty
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_muted(true);
    Harness::write(&h.local, "quiet/w.txt", b"windows, unseen");
    Harness::write(&h.remote, "quiet/l.txt", b"linux, unseen");
    let mut seen = std::collections::BTreeSet::new();
    h.wait("both unseen files", |s| {
        if let Seen::Round {
            cause,
            targeted,
            copied,
            ..
        } = s
        {
            assert_eq!((*cause, *targeted), (RoundCause::Rescan, false), "{s:?}");
            seen.extend(copied.iter().cloned());
        }
        (seen.len() == 2).then_some(())
    });
    assert_eq!(
        fs::read(h.local.join("quiet/l.txt")).unwrap(),
        b"linux, unseen"
    );
    h.finish();
}

#[test]
fn a_peer_that_lost_events_triggers_a_full_scan_not_a_targeted_one() {
    let h = Harness::start(fast());
    h.settle();
    let _ = h.quiet_for(Duration::from_millis(400));
    h.peer_dirty
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_muted(true);
    Harness::write(&h.remote, "lost/x.txt", b"x");
    // Let the write's own (muted, so lost) notifications arrive before unmuting.
    std::thread::sleep(Duration::from_millis(300));
    h.peer_dirty
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_muted(false);
    // What the kernel does on IN_Q_OVERFLOW, or the buffer on a 0-byte completion.
    h.peer_dirty.lock().unwrap().as_ref().unwrap().everything();
    let (cause, targeted, _) = h.copied("lost/x.txt");
    assert_eq!((cause, targeted), (RoundCause::Lost, false));
    // And the same for the local side, in another folder (a pending hint for "lost/"
    // would legitimately make a targeted round pick the file up) once echoes died out.
    let _ = h.quiet_for(Duration::from_millis(800));
    h.local_dirty
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_muted(true);
    Harness::write(&h.local, "lost-local/y.txt", b"y");
    std::thread::sleep(Duration::from_millis(300));
    h.local_dirty
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .set_muted(false);
    h.local_dirty.lock().unwrap().as_ref().unwrap().everything();
    let (cause, targeted, _) = h.copied("lost-local/y.txt");
    assert_eq!((cause, targeted), (RoundCause::Lost, false));
    h.finish();
}

#[test]
fn full_scans_caused_by_lost_events_are_rate_limited() {
    let mut options = fast();
    options.min_full_gap = Duration::from_millis(2000);
    let h = Harness::start(options);
    h.settle();
    let started = Instant::now();
    let dirty = h.peer_dirty.lock().unwrap().clone().unwrap();
    let mut fulls = 0;
    while started.elapsed() < Duration::from_millis(800) {
        dirty.everything();
        std::thread::sleep(Duration::from_millis(20));
        fulls += h
            .events
            .try_iter()
            .filter(|s| {
                matches!(
                    s,
                    Seen::Round {
                        targeted: false,
                        cause: RoundCause::Lost,
                        ..
                    }
                )
            })
            .count();
    }
    // About 40 overflow reports in 800 ms, with a 2 s minimum gap: at most one full scan
    // (the first may be due if the startup round was slow).
    assert!(
        fulls <= 1,
        "{fulls} full scans for a flood of overflow reports"
    );
    h.finish();
}

#[test]
fn the_watch_reconnects_after_the_peer_dies_and_catches_up() {
    let h = Harness::start(fast());
    h.settle();
    Harness::write(&h.local, "before.txt", b"1");
    h.copied("before.txt");
    // Kill the connection: the peer sees the stream end and exits.
    h.cut
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .lock()
        .unwrap()
        .take();
    h.wait("the disconnection", |s| {
        matches!(s, Seen::Disconnected).then_some(())
    });
    // Changes made while the peer was away are found by the full scan of the new session.
    Harness::write(&h.local, "while-away.txt", b"2");
    let startup = h.wait("the new startup round", |s| match s {
        Seen::Round {
            cause: RoundCause::Startup,
            copied,
            ..
        } => Some(copied.clone()),
        _ => None,
    });
    assert_eq!(*h.connections.lock().unwrap(), 2);
    assert_eq!(startup, ["while-away.txt"]);
    Harness::write(&h.remote, "after.txt", b"3");
    let (cause, targeted, _) = h.copied("after.txt");
    assert_eq!((cause, targeted), (RoundCause::Changes, true));
    h.finish();
}

#[test]
fn changing_the_ignore_file_restarts_the_watchers_and_rescans() {
    let h = Harness::start(fast());
    h.settle();
    Harness::write(&h.local, "keep.tmp", b"copied while not excluded");
    h.copied("keep.tmp");
    Harness::write(&h.local, ".jumelleignore", b"*.tmp\n");
    h.wait("the settings round", |s| {
        matches!(
            s,
            Seen::Round {
                cause: RoundCause::Settings,
                targeted: false,
                ..
            }
        )
        .then_some(())
    });
    Harness::write(&h.local, "new.tmp", b"excluded");
    Harness::write(&h.local, "new.txt", b"included");
    h.copied("new.txt");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        !h.remote.join("new.tmp").exists(),
        "excluded files are neither watched nor copied"
    );
    h.finish();
}

#[test]
fn polling_is_used_when_events_are_off_and_still_converges() {
    let mut options = fast();
    options.events = false;
    let h = Harness::start(options);
    h.wait("polling mode", |s| {
        matches!(s, Seen::Mode(WatchMode::Polling { .. })).then_some(())
    });
    h.settle();
    Harness::write(&h.local, "p/a.txt", b"a");
    let (cause, targeted, _) = h.copied("p/a.txt");
    assert_eq!((cause, targeted), (RoundCause::Poll, false));
    Harness::write(&h.remote, "p/b.txt", b"b");
    h.copied("p/b.txt");
    h.finish();
}

#[test]
fn conflicts_are_reported_once_and_persist_across_targeted_rounds() {
    let frozen = SyncOptions::default().conflicts(crate::ConflictPolicy::Freeze);
    let h = Harness::start_with(fast(), frozen);
    h.settle();
    Harness::write(&h.local, "c/clash.txt", b"windows version");
    Harness::write(&h.remote, "c/clash.txt", b"linux version!");
    let conflicts = h.wait("the conflict", |s| match s {
        Seen::Round { conflicts, .. } if !conflicts.is_empty() => Some(conflicts.clone()),
        _ => None,
    });
    assert_eq!(conflicts, ["c/clash.txt"]);
    // An unrelated targeted round does not forget it, and neither version is touched.
    Harness::write(&h.local, "other/x.txt", b"x");
    let standing = h.wait("the unrelated round", |s| match s {
        Seen::Round {
            copied, conflicts, ..
        } if copied.iter().any(|c| c == "other/x.txt") => Some(conflicts.clone()),
        _ => None,
    });
    assert_eq!(standing, ["c/clash.txt"]);
    assert_eq!(
        fs::read(h.local.join("c/clash.txt")).unwrap(),
        b"windows version"
    );
    assert_eq!(
        fs::read(h.remote.join("c/clash.txt")).unwrap(),
        b"linux version!"
    );
    h.finish();
}

/// Makes `path` unreadable for a while, so a scan reports an I/O error for it.
struct Locked(Option<Box<dyn FnOnce()>>);

impl Locked {
    fn new(path: &Path) -> Option<Self> {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let file = fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(path)
                .ok()?;
            Some(Self(Some(Box::new(move || drop(file)))))
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let p = path.to_owned();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).ok()?;
            // Root reads anything: the test cannot make the file unreadable.
            if fs::read(&p).is_ok() {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).ok()?;
                return None;
            }
            Some(Self(Some(Box::new(move || {
                let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o644));
            }))))
        }
    }

    fn release(mut self) {
        (self.0.take().unwrap())();
    }
}

#[test]
fn a_file_that_was_locked_is_retried_without_new_events() {
    let h = Harness::start(fast());
    h.settle();
    // The folder first, so that creating it on the other side (which the peer's watcher
    // reports) is over before the file is locked.
    fs::create_dir(h.local.join("locked")).unwrap();
    h.until_quiet(Duration::from_millis(800));
    Harness::write(&h.local, "locked/data.bin", b"payload");
    let Some(lock) = Locked::new(&h.local.join("locked/data.bin")) else {
        h.finish();
        return;
    };
    let skipped = h.wait("the skip", |s| match s {
        Seen::Round { skipped, .. } if !skipped.is_empty() => Some(skipped.clone()),
        _ => None,
    });
    assert_eq!(skipped[0].1, SkipReason::Io, "{skipped:?}");
    // While the file stays locked it is tried again on a timer, without any new event
    // (each attempt fails and plans the next one, whatever late notifications do).
    h.wait("a retry round", |s| match s {
        Seen::Round {
            cause: RoundCause::Retry,
            ..
        } => Some(()),
        _ => None,
    });
    lock.release();
    // The next round copies it: a retry, or one caused by a late notification of the
    // write (Windows may report it twice; on a loaded machine, late). Asserting which
    // one would depend on timing.
    h.copied("locked/data.bin");
    assert_eq!(
        fs::read(h.remote.join("locked/data.bin")).unwrap(),
        b"payload"
    );
    h.finish();
}

#[test]
fn stopping_returns_promptly_from_idle() {
    let h = Harness::start(fast());
    h.settle();
    let started = Instant::now();
    h.finish();
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn legacy_peers_are_refused_with_a_clear_message() {
    // A peer of the previous protocol says JUMELLE2: the controller must explain.
    let (from_peer, mut to_controller) = io::pipe().unwrap();
    let (_from_controller, to_peer) = io::pipe().unwrap();
    to_controller.write_all(b"JUMELLE2").unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let error = Session::from_streams(tmp.path(), from_peer, to_peer, SyncOptions::default())
        .err()
        .expect("must refuse");
    assert!(error.to_string().contains("protocol 2"), "{error}");
}
