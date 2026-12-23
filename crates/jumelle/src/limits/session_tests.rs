//! Limits on whole rounds, against real folders and an in-process peer (ADR 0023): the
//! result never changes, the stop lifts the pacing, the peer's budget keeps its paced scan
//! inside the patience, and two sessions keep their own limits.

#![allow(clippy::field_reassign_with_default)]

use super::*;
use crate::{
    Control, Durability, Mode, RoundCause, Session, SyncOptions, SyncReport, WatchEvent,
    WatchOptions,
    peer::{Duplex, serve_with},
    run,
};
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
    thread::JoinHandle,
};

const MIB: usize = 1 << 20;

struct Pair {
    _tmp: tempfile::TempDir,
    windows: PathBuf,
    wsl: PathBuf,
}

impl Pair {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let (windows, wsl) = (tmp.path().join("windows"), tmp.path().join("wsl"));
        fs::create_dir(&windows).unwrap();
        fs::create_dir(&wsl).unwrap();
        Self {
            _tmp: tmp,
            windows,
            wsl,
        }
    }

    /// A session whose in-process peer paces itself with `peer` (if any).
    fn connect(
        &self,
        options: SyncOptions,
        peer: Option<Arc<Pacer>>,
    ) -> io::Result<(Session, JoinHandle<io::Result<()>>)> {
        connect(&self.windows, &self.wsl, options, peer)
    }

    fn fill(root: &Path, prefix: &str, files: usize, size: usize) {
        for i in 0..files {
            let data: Vec<u8> = (0..size).map(|n| (n * 7 + i) as u8).collect();
            fs::write(root.join(format!("{prefix}{i}.bin")), data).unwrap();
        }
    }

    /// Both folders hold the same files with the same bytes (`.jumelle` aside).
    fn assert_same(&self) {
        let list = |root: &Path| -> Vec<(String, Vec<u8>)> {
            let mut all: Vec<_> = fs::read_dir(root)
                .unwrap()
                .map(|e| e.unwrap())
                .filter(|e| e.file_type().unwrap().is_file())
                .map(|e| {
                    (
                        e.file_name().into_string().unwrap(),
                        fs::read(e.path()).unwrap(),
                    )
                })
                .collect();
            all.sort();
            all
        };
        let (w, l) = (list(&self.windows), list(&self.wsl));
        assert_eq!(w.len(), l.len());
        assert!(w == l, "the folders differ");
    }
}

fn connect(
    windows: &Path,
    wsl: &Path,
    options: SyncOptions,
    peer: Option<Arc<Pacer>>,
) -> io::Result<(Session, JoinHandle<io::Result<()>>)> {
    let (from_peer, to_controller) = io::pipe()?;
    let (from_controller, to_peer) = io::pipe()?;
    let root = wsl.to_path_buf();
    let thread = std::thread::spawn(move || {
        serve_with(
            &root,
            None,
            from_controller,
            to_controller,
            Duplex::Full,
            None,
            peer,
        )
    });
    Ok((
        Session::from_streams(windows, from_peer, to_peer, options)?,
        thread,
    ))
}

fn rate(bytes: usize) -> SyncOptions {
    SyncOptions::default().limits(Limits {
        max_rate: Some(bytes as u64),
        ..Limits::default()
    })
}

/// `options` with each file published as soon as it is complete, as on Windows. Elsewhere a
/// durable round publishes in batches of up to 64 MiB (`publish.rs`), so the small rounds of
/// these tests would show their files only at the end.
fn published_one_by_one(options: SyncOptions) -> SyncOptions {
    if cfg!(windows) {
        options
    } else {
        options.durability(Durability::Fast)
    }
}

fn sync(pair: &Pair, options: SyncOptions) -> io::Result<SyncReport> {
    let (mut session, peer) = pair.connect(options, None)?;
    let report = session.sync();
    drop(session);
    // The session's error first: the peer's is then only the closed stream.
    let report = report?;
    peer.join().expect("peer panicked")?;
    Ok(report)
}

#[test]
fn a_paced_round_copies_the_same_files_and_takes_the_time_its_rate_asks() {
    let pair = Pair::new();
    Pair::fill(&pair.windows, "w", 3, 2 * MIB);
    Pair::fill(&pair.wsl, "l", 3, 2 * MIB);
    Pair::fill(&pair.wsl, "small", 20, 1000);
    let (mut session, peer) = pair.connect(rate(8 * MIB), None).unwrap();
    let started = Instant::now();
    let report = session.sync().unwrap();
    let took = started.elapsed();
    assert!(report.is_converged(), "{report}");
    assert_eq!((report.to_windows, report.to_wsl), (23, 3));
    pair.assert_same();
    // Windows hashes 6 MiB and copies 12 MiB both ways: 18 MiB at 8 MiB/s, less the burst.
    assert!(took >= Duration::from_millis(1100), "took {took:?}");
    // Edited on both sides afterwards: replacements, paid before the intent.
    Pair::fill(&pair.windows, "w", 3, 2 * MIB + 1);
    Pair::fill(&pair.wsl, "small", 20, 999);
    let report = session.sync().unwrap();
    assert!(report.is_converged(), "{report}");
    assert_eq!((report.to_windows, report.to_wsl), (20, 3));
    assert_eq!(
        report.deleted.len(),
        0,
        "replaced versions are not deletions"
    );
    pair.assert_same();
    drop(session);
    peer.join().unwrap().unwrap();
}

#[cfg(windows)]
#[test]
fn the_round_thread_gets_its_priority_back_after_a_round() {
    let pair = Pair::new();
    Pair::fill(&pair.windows, "w", 5, 300_000);
    Pair::fill(&pair.wsl, "l", 5, 2 * MIB);
    let options = SyncOptions::default().limits(Limits {
        priority: Priority::Low,
        ..Limits::default()
    });
    let (mut session, peer) = pair.connect(options, None).unwrap();
    assert!(!thread_lowered());
    session.sync().unwrap();
    assert!(!thread_lowered(), "restored after a round");
    session.sync().unwrap();
    assert!(!thread_lowered());
    drop(session);
    peer.join().unwrap().unwrap();
    pair.assert_same();
}

#[test]
fn the_peer_budget_keeps_a_throttled_scan_inside_the_patience() {
    // Patience 15 × 0.4 s = 6 s; the peer would need 16 s to hash its 16 MiB at 1 MiB/s.
    let options = SyncOptions::default().idle_timeout(Some(Duration::from_millis(400)));
    let peer_limits = Limits {
        max_rate: Some(MIN_RATE),
        ..Limits::default()
    };
    let budget = peer_budget(&options.clone().limits(peer_limits.clone()));
    assert_eq!(budget, Duration::from_millis(1500));

    // Without the budget the controller gives up (the case the budget exists for).
    let pair = Pair::new();
    Pair::fill(&pair.wsl, "l", 4, 4 * MIB);
    let unbounded = Arc::new(Pacer::peer(peer_limits.clone(), Duration::from_secs(3600)));
    let (mut session, peer) = pair
        .connect(options.clone(), Some(unbounded.clone()))
        .unwrap();
    let e = session.sync().expect_err("out of patience");
    assert!(e.to_string().contains("idle-timeout"), "{e}");
    unbounded.lift();
    drop(session);
    let _ = peer.join();

    // With it, the same round completes, its pacing cut short.
    let pair = Pair::new();
    Pair::fill(&pair.wsl, "l", 4, 4 * MIB);
    let paced = Arc::new(Pacer::peer(peer_limits, budget));
    let (mut session, peer) = pair.connect(options, Some(paced.clone())).unwrap();
    // (Unbounded, it would sleep about 15 s. That it returns at all shows the wait for the peer stayed inside the patience; the
    // time of the whole round also depends on the machine's load.)
    let report = session.sync().unwrap();
    assert_eq!(report.to_windows, 4);
    let slept = paced.slept();
    assert!(
        slept >= Duration::from_millis(1400) && slept <= Duration::from_secs(4),
        "slept {slept:?}"
    );
    drop(session);
    peer.join().unwrap().unwrap();
    pair.assert_same();
}

#[test]
fn a_strongly_throttled_round_trips_neither_the_patience_nor_the_peer() {
    // Patience 6 s; the round needs about 6 s of pacing at 2 MiB/s, in short sleeps.
    let pair = Pair::new();
    Pair::fill(&pair.windows, "w", 3, 2 * MIB);
    Pair::fill(&pair.wsl, "l", 1, 2 * MIB);
    let options = rate(2 * MIB).idle_timeout(Some(Duration::from_millis(400)));
    let started = Instant::now();
    let report = sync(&pair, options).unwrap();
    assert!(report.is_converged(), "{report}");
    assert!(
        started.elapsed() >= Duration::from_secs(5),
        "{:?}",
        started.elapsed()
    );
    pair.assert_same();
}

#[test]
fn a_stop_during_a_throttled_copy_lifts_the_pacing_and_loses_nothing() {
    let pair = Pair::new();
    Pair::fill(&pair.wsl, "big", 8, 5 * MIB);
    let control = Control::new(Mode::TwoWay);
    let (tx, copies) = mpsc::channel();
    let options = published_one_by_one(rate(MIN_RATE as usize)).on_progress(move |p| {
        if let crate::Progress::Copied { .. } = p {
            let _ = tx.send(());
        }
    });
    let mut watch = WatchOptions::default();
    watch.events = false;
    watch.poll_interval = Duration::from_secs(3600);
    watch.rescan = None;
    let (windows, wsl) = (pair.windows.clone(), pair.wsl.clone());
    let handle = control.clone();
    let (rounds, seen) = mpsc::channel();
    let thread = std::thread::spawn(move || {
        run(
            || connect(&windows, &wsl, options.clone(), None).map(|(s, _)| s),
            &watch,
            &handle,
            move |event| {
                if let WatchEvent::Round(r) = event {
                    let _ = rounds.send(r.cause);
                }
            },
        )
    });
    // The stop comes once the first file landed (after about 4 s), with 35 MiB to go:
    // 35 s more at that rate.
    copies.recv_timeout(Duration::from_secs(30)).unwrap();
    let stopped = Instant::now();
    control.shutdown();
    let result = thread.join().unwrap().unwrap();
    let took = stopped.elapsed();
    assert!(took < Duration::from_secs(10), "the stop took {took:?}");
    let report = result.expect("a final flush");
    assert!(report.is_converged(), "{report}");
    assert_eq!(seen.try_iter().last(), Some(RoundCause::FinalFlush));
    pair.assert_same();
}

#[test]
fn two_sessions_with_different_limits_stay_independent() {
    let (slow, fast) = (Pair::new(), Pair::new());
    for p in [&slow, &fast] {
        Pair::fill(&p.wsl, "l", 4, 2 * MIB);
    }
    let slow_options = SyncOptions::default().limits(Limits {
        max_rate: Some(2 * MIN_RATE),
        cpu: Some(0.05),
        priority: Priority::Low,
    });
    let slow_pacer = slow_options.pacer.clone().unwrap();
    let (slow_session, slow_peer) = slow.connect(slow_options, None).unwrap();
    let (fast_session, fast_peer) = fast.connect(SyncOptions::default(), None).unwrap();
    let time = |mut s: Session| {
        std::thread::spawn(move || {
            let start = Instant::now();
            let report = s.sync();
            #[cfg(windows)]
            let lowered = thread_lowered();
            #[cfg(not(windows))]
            let lowered = false;
            (report.map(|r| r.to_windows), start.elapsed(), lowered)
        })
    };
    let slow_run = time(slow_session);
    let fast_run = time(fast_session);
    let (fast_copied, fast_took, fast_lowered) = fast_run.join().unwrap();
    let (slow_copied, slow_took, slow_lowered) = slow_run.join().unwrap();
    assert_eq!((fast_copied.unwrap(), slow_copied.unwrap()), (4, 4));
    assert!(!fast_lowered && !slow_lowered, "both threads restored");
    // 8 MiB at 2 MiB/s for the slow one: at least 3 s past its burst, partly asleep. The
    // other one has no pacer of its own and shares nothing with it: it never sleeps, so it
    // ends first (wall times alone are too noisy on a loaded machine to say more).
    assert!(
        slow_took >= Duration::from_millis(2900),
        "slow {slow_took:?}"
    );
    // (A machine slower than the rate by itself has nothing to sleep for.)
    assert!(
        slow_pacer.slept() > Duration::ZERO || slow_took >= Duration::from_secs(5),
        "never paced, in {slow_took:?}"
    );
    assert!(
        fast_took < slow_took,
        "fast {fast_took:?}, slow {slow_took:?}"
    );
    fast_peer.join().unwrap().unwrap();
    slow_peer.join().unwrap().unwrap();
    slow.assert_same();
    fast.assert_same();
}

/// Recovering an interrupted round journals what both sides hold of its targets; with
/// `priority = "low"` that write runs at normal priority, like every journal write (the
/// store's `append` asserts it in tests on Windows).
#[test]
fn recovery_journals_at_normal_priority() {
    use crate::{
        journal::Intent,
        reconcile::Entry,
        session::session_key,
        state::{FileDisk, StateStore, state_file},
        tree::Version,
    };
    let pair = Pair::new();
    let state = tempfile::tempdir().unwrap();
    let with_state = || SyncOptions::default().state_dir(Some(state.path().to_path_buf()));
    Pair::fill(&pair.windows, "w", 3, 1000);
    sync(&pair, with_state()).unwrap();
    // A round interrupted after its intent: both sides hold its target, nothing recorded.
    let data = b"recovered".to_vec();
    fs::write(pair.windows.join("new.bin"), &data).unwrap();
    fs::write(pair.wsl.join("new.bin"), &data).unwrap();
    let file = state_file(state.path(), &session_key(&pair.windows, None));
    let (mut store, loaded) = StateStore::open(FileDisk::new(&file)).unwrap();
    let saved = loaded.saved.expect("a saved state");
    let version = Version {
        len: data.len() as u64,
        hash: *blake3::hash(&data).as_bytes(),
    };
    let intent = Intent {
        targets: vec![("new.bin".into(), Some(Entry::File(version)))],
        ..Intent::default()
    };
    store.begin(Some(&saved), intent, &[]).unwrap();
    drop(store);
    let low = with_state().limits(Limits {
        priority: Priority::Low,
        ..Limits::default()
    });
    let report = sync(&pair, low).unwrap();
    assert!(report.is_converged(), "{report}");
    let (_, loaded) = StateStore::open(FileDisk::new(&file)).unwrap();
    assert!(
        loaded.saved.unwrap().agreed.files.contains_key("new.bin"),
        "recovered"
    );
    assert!(loaded.open.is_empty(), "the interrupted round is closed");
}

/// A paced copy sleeps for seconds; meanwhile a Windows folder it is not writing to can
/// be renamed (Windows refuses while a handle below it is open, and the round cached one
/// when it wrote there). Nothing is lost: the next round sees a rename like any other.
#[test]
fn a_folder_not_being_written_can_be_renamed_during_a_paced_round() {
    let pair = Pair::new();
    fs::create_dir(pair.windows.join("idle")).unwrap();
    fs::write(pair.windows.join("idle/a.bin"), b"first").unwrap();
    let state = tempfile::tempdir().unwrap();
    let with_state = || published_one_by_one(rate(MIB)).state_dir(Some(state.path().to_path_buf()));
    assert!(sync(&pair, with_state()).unwrap().is_converged());
    // Pulled smallest first: idle/b.bin (its Windows folder then resolved and cached),
    // then a big file into another folder, about 7 s at 1 MiB/s.
    fs::write(pair.wsl.join("idle/b.bin"), b"second").unwrap();
    fs::create_dir(pair.wsl.join("busy")).unwrap();
    let big: Vec<u8> = (0..8 * MIB).map(|n| (n % 251) as u8).collect();
    fs::write(pair.wsl.join("busy/big.bin"), &big).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let renamer = {
        let (windows, done) = (pair.windows.clone(), done.clone());
        std::thread::spawn(move || {
            while !windows.join("idle/b.bin").exists() {
                if done.load(Ordering::SeqCst) {
                    return Err("idle/b.bin never arrived during the round".to_string());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let mut last = None;
            while !done.load(Ordering::SeqCst) {
                match fs::rename(windows.join("idle"), windows.join("idle2")) {
                    Ok(()) => return Ok(()),
                    Err(e) => last = Some(e.to_string()),
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(format!("still locked when the round ended: {last:?}"))
        })
    };
    let report = sync(&pair, with_state());
    done.store(true, Ordering::SeqCst);
    let renamed = renamer.join().unwrap();
    let report = report.unwrap();
    assert!(report.is_converged(), "{report}");
    renamed.unwrap();
    assert_eq!(fs::read(pair.windows.join("busy/big.bin")).unwrap(), big);
    assert_eq!(
        fs::read(pair.windows.join("idle2/a.bin")).unwrap(),
        b"first"
    );
    assert_eq!(
        fs::read(pair.windows.join("idle2/b.bin")).unwrap(),
        b"second"
    );
    // The next round carries the rename over; both versions are still there.
    let report = sync(&pair, with_state()).unwrap();
    assert!(report.is_converged(), "{report}");
    assert_eq!(fs::read(pair.wsl.join("idle2/a.bin")).unwrap(), b"first");
    assert_eq!(fs::read(pair.wsl.join("idle2/b.bin")).unwrap(), b"second");
    assert!(!pair.wsl.join("idle").exists());
}
