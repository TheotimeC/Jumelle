//! [`run`] driven by a [`Control`]: modes, commands and the final flush, against real
//! folders and an in-process peer. Change events are off and the poll interval is long,
//! so only the startup round and the requested ones run: nothing here depends on timing.

#![allow(clippy::field_reassign_with_default)]

use super::*;
use crate::{ConflictPolicy, SyncOptions, peer::serve};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread::JoinHandle,
};

const WAIT: Duration = Duration::from_secs(30);

struct Engine {
    _tmp: tempfile::TempDir,
    windows: PathBuf,
    wsl: PathBuf,
    control: Control,
    rounds: mpsc::Receiver<(RoundCause, usize)>,
    thread: Option<JoinHandle<io::Result<Option<SyncReport>>>>,
}

impl Engine {
    fn start(mode: Mode, sync: SyncOptions) -> Self {
        let mut options = WatchOptions::default();
        options.events = false;
        options.poll_interval = Duration::from_secs(3600);
        options.rescan = None;
        Self::start_with(mode, sync, options)
    }

    /// With change events on, but slow to act on them (a long debounce): a round that
    /// consumes the events decides alone what happens to them.
    fn start_with_events(mode: Mode) -> Self {
        let mut options = WatchOptions::default();
        options.instant = false;
        options.debounce = Duration::from_secs(20);
        options.max_delay = Duration::from_secs(40);
        options.poll_interval = Duration::from_secs(3600);
        options.rescan = None;
        Self::start_with(mode, SyncOptions::default(), options)
    }

    fn start_with(mode: Mode, sync: SyncOptions, options: WatchOptions) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let (windows, wsl) = (tmp.path().join("windows"), tmp.path().join("wsl"));
        fs::create_dir(&windows).unwrap();
        fs::create_dir(&wsl).unwrap();
        let control = Control::new(mode);
        let (tx, rounds) = mpsc::channel();
        let connect = {
            let (windows, wsl) = (windows.clone(), wsl.clone());
            move || {
                let (from_peer, to_controller) = io::pipe()?;
                let (from_controller, to_peer) = io::pipe()?;
                let root = wsl.clone();
                std::thread::spawn(move || serve(&root, from_controller, to_controller));
                Session::from_streams(&windows, from_peer, to_peer, sync.clone())
            }
        };
        let handle = control.clone();
        let thread = std::thread::spawn(move || {
            run(connect, &options, &handle, move |event| {
                if let WatchEvent::Round(r) = event {
                    let _ = tx.send((r.cause, r.queued.len()));
                }
            })
        });
        let engine = Self {
            _tmp: tmp,
            windows,
            wsl,
            control,
            rounds,
            thread: Some(thread),
        };
        engine.round(RoundCause::Startup);
        engine
    }

    /// Waits for a round of this cause; returns how many changes stand queued after it.
    fn round(&self, cause: RoundCause) -> usize {
        let deadline = Instant::now() + WAIT;
        loop {
            match self
                .rounds
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok((c, queued)) if c == cause => return queued,
                Ok(_) => {}
                Err(_) => panic!("no {cause:?} round"),
            }
        }
    }

    fn request(&self, command: Command) -> SyncReport {
        self.control
            .request(command, WAIT)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    fn join(&mut self) -> io::Result<Option<SyncReport>> {
        self.thread.take().unwrap().join().unwrap()
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(t) = self.thread.take() {
            self.control.stop();
            let _ = t.join();
        }
    }
}

fn write(root: &Path, path: &str, data: &str) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, data).unwrap();
}

fn read(root: &Path, path: &str) -> Option<String> {
    fs::read_to_string(root.join(path)).ok()
}

fn queued(report: &SyncReport) -> Vec<(Side, &str)> {
    report
        .queued
        .iter()
        .map(|q| (q.to, q.path.as_str()))
        .collect()
}

#[test]
fn push_only_queues_windows_changes_until_pull_now_or_checkpoint() {
    let e = Engine::start(Mode::PushOnly, SyncOptions::default());
    write(&e.windows, "from-windows", "w");
    write(&e.wsl, "from-wsl", "l");

    let flush = e.request(Command::Flush);
    assert_eq!(read(&e.windows, "from-wsl").as_deref(), Some("l"));
    assert_eq!(
        read(&e.wsl, "from-windows"),
        None,
        "push-only never writes WSL"
    );
    assert_eq!(queued(&flush), [(Side::Wsl, "from-windows")]);
    assert!(flush.is_converged(), "queued changes are not a failure");

    // Turn-based integration: pull-now brings Windows' edits over, WSL's new ones wait.
    write(&e.wsl, "later-wsl", "l2");
    let pull = e.request(Command::PullNow);
    assert_eq!(read(&e.wsl, "from-windows").as_deref(), Some("w"));
    assert_eq!(queued(&pull), [(Side::Windows, "later-wsl")]);
    // pull-now applied one direction only: a round in the mode (push-only, towards
    // Windows) follows at once and applies what it queued.
    e.round(RoundCause::Mode);
    assert_eq!(read(&e.windows, "later-wsl").as_deref(), Some("l2"));

    write(&e.wsl, "last-wsl", "l3");
    let checkpoint = e.request(Command::Checkpoint);
    assert_eq!(read(&e.windows, "last-wsl").as_deref(), Some("l3"));
    assert!(checkpoint.queued.is_empty() && checkpoint.is_converged());
    assert_eq!(
        e.control.mode(),
        Mode::PushOnly,
        "triggers do not change the mode"
    );
}

#[test]
fn pull_now_in_two_way_is_followed_by_a_round_in_the_mode() {
    let e = Engine::start_with_events(Mode::TwoWay);
    write(&e.windows, "from-windows", "w");
    write(&e.wsl, "from-wsl", "l");
    // pull-now applies Windows -> WSL only, and consumes the change events of both.
    let pull = e.request(Command::PullNow);
    assert_eq!(read(&e.wsl, "from-windows").as_deref(), Some("w"));
    assert_eq!(queued(&pull), [(Side::Windows, "from-wsl")]);
    // Two-way applies the rest at once, without waiting for new events or a rescan.
    e.round(RoundCause::Mode);
    assert_eq!(read(&e.windows, "from-wsl").as_deref(), Some("l"));
}

#[test]
fn paused_applies_nothing_and_a_wider_mode_applies_the_queue_at_once() {
    let e = Engine::start(Mode::Paused, SyncOptions::default());
    write(&e.windows, "a", "w");
    write(&e.wsl, "b", "l");
    let flush = e.request(Command::Flush);
    assert_eq!((read(&e.wsl, "a"), read(&e.windows, "b")), (None, None));
    assert_eq!(queued(&flush), [(Side::Windows, "b"), (Side::Wsl, "a")]);
    assert_eq!(e.round(RoundCause::Flush), 2, "the round reports the queue");

    // Narrowing (paused -> pull-only applies more: full round) ...
    assert_eq!(e.control.set_mode(Mode::PullOnly), Mode::Paused);
    assert_eq!(e.round(RoundCause::Mode), 1);
    assert_eq!(read(&e.wsl, "a").as_deref(), Some("w"));
    assert_eq!(read(&e.windows, "b"), None);
    // ... and two-way applies the rest without any new event.
    e.control.set_mode(Mode::TwoWay);
    assert_eq!(e.round(RoundCause::Mode), 0);
    assert_eq!(read(&e.windows, "b").as_deref(), Some("l"));
}

#[test]
fn shutdown_runs_a_final_flush_and_returns_its_report() {
    let mut e = Engine::start(Mode::TwoWay, SyncOptions::default());
    write(&e.windows, "last", "x");
    e.control.shutdown();
    let report = e.join().unwrap().expect("a final flush report");
    assert_eq!(report.to_wsl, 1);
    assert_eq!(read(&e.wsl, "last").as_deref(), Some("x"));
    assert!(matches!(
        e.control.request(Command::Flush, WAIT),
        Err(CommandError::Stopped)
    ));
}

#[test]
fn stop_without_flush_returns_none() {
    let mut e = Engine::start(Mode::TwoWay, SyncOptions::default());
    write(&e.windows, "not-flushed", "x");
    e.control.stop();
    assert!(e.join().unwrap().is_none());
    assert_eq!(read(&e.wsl, "not-flushed"), None);
}

#[test]
fn resolve_and_approve_run_on_the_session_thread_and_refusals_keep_it_alive() {
    let sync = SyncOptions::default()
        .conflicts(ConflictPolicy::Freeze)
        .mass_delete(1, 0.0);
    let e = Engine::start(Mode::TwoWay, sync);
    write(&e.windows, "c", "base");
    e.request(Command::Flush);
    write(&e.windows, "c", "alpha");
    write(&e.wsl, "c", "beta");
    let flush = e.request(Command::Flush);
    assert_eq!(flush.conflicts, ["c"]);

    // A refusal is an answer, not a lost connection.
    let refused = e.control.request(
        Command::Resolve {
            path: "nope".into(),
            keep: Side::Windows,
        },
        WAIT,
    );
    assert!(
        matches!(refused, Err(CommandError::Failed(_))),
        "{refused:?}"
    );
    let resolved = e.request(Command::Resolve {
        path: "c".into(),
        keep: Side::Wsl,
    });
    assert_eq!(resolved.resolved.len(), 1);
    assert_eq!(read(&e.windows, "c").as_deref(), Some("beta"));
    assert_eq!(e.round(RoundCause::Resolve), 0);

    // Two deletions with a threshold of one: held, then approved by lot id.
    write(&e.windows, "d1", "1");
    write(&e.windows, "d2", "2");
    e.request(Command::Flush);
    fs::remove_file(e.wsl.join("d1")).unwrap();
    fs::remove_file(e.wsl.join("d2")).unwrap();
    let held = e.request(Command::Flush);
    let lot = held.held_lot.expect("a held lot");
    e.control.set_mode(Mode::Paused);
    let paused = e.control.request(Command::Approve { lot }, WAIT);
    assert!(matches!(paused, Err(CommandError::Failed(_))), "{paused:?}");
    // Pull-only writes WSL only, and the lot deletes on Windows: refused, and a round in
    // that mode keeps the lot waiting under its id.
    e.control.set_mode(Mode::PullOnly);
    let refused = e.control.request(Command::Approve { lot }, WAIT);
    match &refused {
        Err(CommandError::Failed(why)) => assert!(why.to_string().contains("on Windows"), "{why}"),
        other => panic!("{other:?}"),
    }
    let queued = e.request(Command::Flush);
    assert_eq!(queued.deleted_windows, 0);
    assert!(e.windows.join("d1").exists());
    e.control.set_mode(Mode::TwoWay);
    let approved = e.request(Command::Approve { lot });
    assert_eq!(approved.deleted_windows, 2);
    assert!(!e.windows.join("d1").exists());
}

/// Kept versions are listed and restored between rounds; a refusal is an answer, and the
/// running session then copies the restored file by itself.
#[test]
fn kept_versions_are_restored_in_a_running_session() {
    let mut options = WatchOptions::default();
    options.debounce = Duration::from_millis(30);
    options.rescan = None;
    let e = Engine::start_with(Mode::TwoWay, SyncOptions::default(), options);
    for (kept_on, deleted_on) in [(&e.wsl, &e.windows), (&e.windows, &e.wsl)] {
        write(deleted_on, "a", "first");
        e.request(Command::Flush);
        fs::remove_file(deleted_on.join("a")).unwrap();
        e.request(Command::Flush);
        assert!(!kept_on.join("a").exists());

        let side = if std::ptr::eq(kept_on, &e.wsl) {
            Side::Wsl
        } else {
            Side::Windows
        };
        let list = e
            .control
            .preserved(Some(side), Some("a".into()), WAIT)
            .unwrap();
        assert_eq!(list.len(), 1, "{list:?}");
        let id = list[0].id.clone();

        // Refused: nothing kept under that id, a path that leaves the folder, another file.
        let missing = PreservedId {
            path: "b".into(),
            ..id.clone()
        };
        write(deleted_on, "taken", "other");
        e.request(Command::Flush);
        for (id, to) in [(&missing, "a"), (&id, "../a"), (&id, "taken")] {
            let refused = e
                .control
                .restore(side, id.clone(), Some(to.into()), WAIT)
                .unwrap_err();
            assert!(matches!(refused, CommandError::Failed(_)), "{refused:?}");
        }
        // A restore nobody waits for is not run.
        let late = (e.control).restore(side, id.clone(), Some("late".into()), Duration::ZERO);
        assert!(matches!(late, Err(CommandError::TimedOut)), "{late:?}");

        let done = e.control.restore(side, id.clone(), None, WAIT).unwrap();
        assert_eq!(done, RestoreOutcome::Restored { bytes: 5 });
        let deadline = Instant::now() + WAIT;
        while read(deleted_on, "a").as_deref() != Some("first") {
            assert!(Instant::now() < deadline, "not copied from {side}");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!kept_on.join("late").exists());
        for root in [&e.wsl, &e.windows] {
            fs::remove_file(root.join("a")).unwrap();
        }
        fs::remove_file(e.wsl.join("taken")).unwrap();
        e.request(Command::Flush);
    }
    // One connection from start to end: no refusal made it start again.
    let startups = (e.rounds.try_iter())
        .filter(|(cause, _)| *cause == RoundCause::Startup)
        .count();
    assert_eq!(startups, 0);
}

#[test]
fn a_command_whose_caller_gave_up_is_not_run() {
    let e = Engine::start(Mode::TwoWay, SyncOptions::default());
    write(&e.windows, "late", "x");
    // The caller stops waiting at once: by the time the session thread takes the command,
    // its deadline has passed, and it is dropped instead of run.
    let r = e.control.request(Command::Flush, Duration::ZERO);
    assert!(matches!(r, Err(CommandError::TimedOut)), "{r:?}");
    std::thread::sleep(Duration::from_millis(500));
    let rounds: Vec<RoundCause> = e.rounds.try_iter().map(|(c, _)| c).collect();
    assert!(rounds.is_empty(), "{rounds:?}");
    assert_eq!(read(&e.wsl, "late"), None);
    // A command given time runs.
    let flush = e.request(Command::Flush);
    assert_eq!(flush.to_wsl, 1);
}

#[test]
fn a_final_flush_that_failed_is_not_reported_as_a_lost_peer() {
    for kind in [
        io::ErrorKind::BrokenPipe,
        io::ErrorKind::UnexpectedEof,
        io::ErrorKind::TimedOut,
        io::ErrorKind::NotConnected,
    ] {
        let e = not_flushed(&io::Error::new(kind, "x"), true);
        assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{kind:?}");
    }
    // A peer that never started (not jumelle-peer, no distribution): not reachable.
    let e = not_flushed(&io::Error::new(io::ErrorKind::InvalidData, "bytes"), false);
    assert_eq!(e.kind(), io::ErrorKind::NotConnected);
    for kind in [
        io::ErrorKind::InvalidData,
        io::ErrorKind::PermissionDenied,
        io::ErrorKind::Other,
    ] {
        let e = not_flushed(&io::Error::new(kind, "the round failed"), true);
        assert_eq!(e.kind(), kind);
        assert!(e.to_string().contains("the round failed"), "{e}");
    }
}

/// Rounds that run back to back (here a poll interval of 1 ms, shorter than any round)
/// must not keep the loop from reading commands and the stop.
#[test]
fn commands_and_stop_are_served_while_rounds_run_back_to_back() {
    let mut options = WatchOptions::default();
    options.events = false;
    options.poll_interval = Duration::from_millis(1);
    options.rescan = None;
    let mut e = Engine::start_with(Mode::TwoWay, SyncOptions::default(), options);
    for i in 0..200 {
        write(&e.windows, &format!("d/f{i}"), "x");
    }
    e.round(RoundCause::Poll);
    let flush = e.control.request(Command::Flush, Duration::from_secs(10));

    let started = Instant::now();
    e.control.shutdown();
    let thread = e.thread.take().unwrap();
    while !thread.is_finished() && started.elapsed() < WAIT {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !thread.is_finished() {
        // Joining would hang the test run: report instead.
        e.control.stop();
        std::mem::forget(thread);
        panic!(
            "shutdown not honoured in {WAIT:?} (flush: {:?})",
            flush.map(|_| ())
        );
    }
    assert!(flush.is_ok(), "flush: {:?}", flush.map(|_| ()));
    let report = thread.join().unwrap().unwrap();
    assert!(report.is_some(), "the final flush ran");
}

/// A peer that sends its magic, then keepalives every 100 ms and nothing else (it never
/// answers), until `alive` turns false; then it closes the connection.
fn pretending_peer(alive: impl Fn() -> bool + Send + 'static) -> (io::PipeReader, io::PipeWriter) {
    use std::io::{Read, Write};
    let (from_peer, mut to_controller) = io::pipe().unwrap();
    let (mut from_controller, to_peer) = io::pipe().unwrap();
    std::thread::spawn(move || {
        let mut b = [0u8; 4096];
        while from_controller.read(&mut b).is_ok_and(|n| n > 0) {}
    });
    std::thread::spawn(move || {
        if to_controller.write_all(crate::wire::MAGIC).is_err() {
            return;
        }
        while alive() && to_controller.write_all(&[4, 0, 0, 0, 0]).is_ok() {
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    (from_peer, to_peer)
}

#[test]
fn keepalives_alone_cannot_hold_a_round_forever() {
    let tmp = tempfile::tempdir().unwrap();
    let (from_peer, to_peer) = pretending_peer(|| true);
    // Patience: 15 idle timeouts, here 3 s.
    let options = SyncOptions::default().idle_timeout(Some(Duration::from_millis(200)));
    let mut s = Session::from_streams(tmp.path(), from_peer, to_peer, options).unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(s.sync().map(|_| ()));
    });
    let got = rx.recv_timeout(WAIT).expect("the round still waits");
    let e = got.expect_err("the peer never answered");
    assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
}

/// A stop cuts the connection of a round whose peer keeps it waiting (here with
/// keepalives, which reset the idle watchdog) once the grace period has passed, even with
/// a patience far longer: `daemon stop` and Ctrl+C do not hang on such a peer.
#[test]
fn a_stop_cuts_a_round_its_peer_keeps_waiting() {
    let tmp = tempfile::tempdir().unwrap();
    let windows = tmp.path().to_owned();
    let mut options = WatchOptions::default();
    options.events = false;
    options.poll_interval = Duration::from_secs(3600);
    options.rescan = None;
    options.stop_grace = Duration::from_millis(300);
    let control = Control::new(Mode::TwoWay);
    let (connected_tx, connected) = mpsc::channel();
    let connect = move || {
        let mut child = crate::transport::long_running_child()?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let link = crate::transport::Link::new(child, stderr.expect("piped"));
        // The pretender lives as long as the process (its output ends when it is stopped).
        let alive = Arc::new(AtomicBool::new(true));
        let flag = alive.clone();
        std::thread::spawn(move || {
            if let Some(mut out) = stdout {
                let _ = io::copy(&mut out, &mut io::sink());
            }
            flag.store(false, Ordering::SeqCst);
        });
        let (from_peer, to_peer) = pretending_peer(move || alive.load(Ordering::SeqCst));
        let session = Session::open(
            &windows,
            Box::new(from_peer),
            Box::new(to_peer),
            SyncOptions::default(),
            Some(link),
            None,
        );
        let _ = connected_tx.send(());
        session
    };
    let handle = control.clone();
    let thread = std::thread::spawn(move || run(connect, &options, &handle, |_| {}));
    connected.recv_timeout(WAIT).expect("connected");
    // The startup round now waits for a manifest that never comes.
    std::thread::sleep(Duration::from_millis(200));
    let started = Instant::now();
    control.shutdown();
    while !thread.is_finished() && started.elapsed() < WAIT {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !thread.is_finished() {
        std::mem::forget(thread);
        panic!("the stop did not cut the connection in {WAIT:?}");
    }
    let e = thread
        .join()
        .unwrap()
        .expect_err("no final flush could run");
    assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
    assert!(
        started.elapsed() >= Duration::from_millis(300),
        "cut before the grace"
    );
}

/// What the relay in front of [`relayed_peer`] does with what the controller sends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Relay {
    Pass,
    /// Each chunk waits this long: a peer that answers late.
    Delay(Duration),
    /// Nothing gets through: a peer that stalled.
    Hold,
}

/// Opens sessions to an in-process peer behind a relay, with a real process standing for
/// `wsl.exe`: when a stop cuts the link (stops the process), the connection ends.
fn relayed_peer(
    windows: PathBuf,
    wsl: PathBuf,
    relay: Arc<Mutex<Relay>>,
) -> impl FnMut() -> io::Result<Session> + Send + 'static {
    use std::io::{Read, Write};
    move || {
        let mut child = crate::transport::long_running_child()?;
        let (stdout, stderr) = (child.stdout.take(), child.stderr.take());
        let link = crate::transport::Link::new(child, stderr.expect("piped"));
        let (from_peer, peer_out) = io::pipe()?;
        let (controller_in, to_controller) = io::pipe()?;
        let (from_controller, controller_out) = io::pipe()?;
        let (peer_in, mut to_peer) = io::pipe()?;
        let to_controller = Arc::new(Mutex::new(Some(to_controller)));
        let dead = Arc::new(AtomicBool::new(false));
        let root = wsl.clone();
        std::thread::spawn(move || serve(&root, peer_in, peer_out));
        let (relay, gone) = (relay.clone(), dead.clone());
        std::thread::spawn(move || {
            let (mut from, mut buf) = (from_controller, vec![0u8; 64 << 10]);
            while let Ok(n @ 1..) = from.read(&mut buf) {
                loop {
                    if gone.load(Ordering::SeqCst) {
                        return;
                    }
                    match *relay.lock().unwrap() {
                        Relay::Pass => break,
                        Relay::Delay(d) => {
                            std::thread::sleep(d);
                            break;
                        }
                        Relay::Hold => {}
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                if to_peer.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
        });
        let out = to_controller.clone();
        std::thread::spawn(move || {
            let (mut from, mut buf) = (from_peer, vec![0u8; 64 << 10]);
            while let Ok(n @ 1..) = from.read(&mut buf) {
                let mut out = out.lock().unwrap();
                let written = out.as_mut().map(|w| w.write_all(&buf[..n]));
                if !matches!(written, Some(Ok(()))) {
                    return;
                }
            }
        });
        std::thread::spawn(move || {
            if let Some(mut out) = stdout {
                let _ = io::copy(&mut out, &mut io::sink());
            }
            dead.store(true, Ordering::SeqCst);
            to_controller.lock().unwrap().take();
        });
        Session::open(
            &windows,
            Box::new(controller_in),
            Box::new(controller_out),
            SyncOptions::default(),
            Some(link),
            None,
        )
    }
}

/// Runs a session against [`relayed_peer`] with a short stop grace; returns the folders,
/// the relay, the control, the startup round's arrival and the thread.
#[allow(clippy::type_complexity)]
fn relayed_engine(
    final_flush_wait: Duration,
) -> (
    tempfile::TempDir,
    Arc<Mutex<Relay>>,
    Control,
    JoinHandle<io::Result<Option<SyncReport>>>,
) {
    let tmp = tempfile::tempdir().unwrap();
    let (windows, wsl) = (tmp.path().join("windows"), tmp.path().join("wsl"));
    fs::create_dir(&windows).unwrap();
    fs::create_dir(&wsl).unwrap();
    let mut options = WatchOptions::default();
    options.events = false;
    options.poll_interval = Duration::from_secs(3600);
    options.rescan = None;
    options.stop_grace = Duration::from_millis(300);
    options.final_flush_wait = final_flush_wait;
    let relay = Arc::new(Mutex::new(Relay::Pass));
    let control = Control::new(Mode::TwoWay);
    let (tx, started) = mpsc::channel();
    let connect = relayed_peer(windows, wsl, relay.clone());
    let handle = control.clone();
    let thread = std::thread::spawn(move || {
        run(connect, &options, &handle, move |event| {
            if let WatchEvent::Round(r) = event {
                let _ = tx.send(r.cause);
            }
        })
    });
    assert_eq!(started.recv_timeout(WAIT).ok(), Some(RoundCause::Startup));
    (tmp, relay, control, thread)
}

fn join_within(
    thread: JoinHandle<io::Result<Option<SyncReport>>>,
) -> io::Result<Option<SyncReport>> {
    let started = Instant::now();
    while !thread.is_finished() && started.elapsed() < WAIT {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !thread.is_finished() {
        std::mem::forget(thread);
        panic!("the session did not stop in {WAIT:?}");
    }
    thread.join().unwrap()
}

/// The stop grace is for the round in progress: a final flush whose peer answers late
/// (as while it rescans a large folder) runs to the end.
#[test]
fn a_final_flush_with_a_slow_peer_is_not_cut_by_the_stop_grace() {
    let (tmp, relay, control, thread) = relayed_engine(Duration::from_secs(300));
    write(&tmp.path().join("windows"), "last", "x");
    *relay.lock().unwrap() = Relay::Delay(Duration::from_millis(1500));
    control.shutdown();
    let report = join_within(thread)
        .expect("the final flush ran")
        .expect("a report");
    assert_eq!(report.to_wsl, 1);
    assert_eq!(read(&tmp.path().join("wsl"), "last").as_deref(), Some("x"));
}

/// ... but it has a bound of its own: a peer that stalls cannot keep `daemon stop`
/// waiting forever.
#[test]
fn a_final_flush_whose_peer_stalls_is_cut_after_its_own_bound() {
    let (tmp, relay, control, thread) = relayed_engine(Duration::from_millis(500));
    write(&tmp.path().join("windows"), "last", "x");
    *relay.lock().unwrap() = Relay::Hold;
    let started = Instant::now();
    control.shutdown();
    let e = join_within(thread).expect_err("the flush was cut");
    assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
    assert!(started.elapsed() >= Duration::from_millis(500));
    assert_eq!(read(&tmp.path().join("wsl"), "last"), None);
}

/// Every wait counts, however short: a peer that answers each request a little under a
/// second late cannot stretch a stop forever.
#[test]
fn a_final_flush_whose_peer_answers_each_request_late_is_cut_too() {
    let (tmp, relay, control, thread) = relayed_engine(Duration::from_secs(1));
    write(&tmp.path().join("windows"), "last", "x");
    *relay.lock().unwrap() = Relay::Delay(Duration::from_millis(900));
    control.shutdown();
    let e = join_within(thread).expect_err("the flush was cut");
    assert_eq!(e.kind(), io::ErrorKind::NotConnected, "{e}");
}
