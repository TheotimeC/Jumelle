//! The one continuous engine of `jumelle run`, `jumelle watch` and every session the
//! daemon hosts (SPEC §5.4: both ways run the same engine code). It connects (again
//! after failures), keeps the pair locked across reconnections, feeds the status
//! reporter, and runs [`jumelle::run`] under a [`Control`].

use crate::config::Resolved;
use jumelle::{
    Control, Progress, Session, SyncReport, WatchEvent, WatchOptions,
    status::{Reporter, SessionInfo},
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// A terminal progress display, if any.
pub type Show = Arc<dyn Fn(&Progress<'_>) + Send + Sync>;

/// The reporter that keeps the pair's status.json (ADR 0018), unless nothing is saved
/// for the pair (no state folder) or nothing will change (a dry run).
pub fn reporter(r: &Resolved, command: &str) -> Option<Reporter> {
    (r.state_dir.is_some() && !r.dry_run).then(|| {
        Reporter::new(
            SessionInfo::new(
                command,
                &r.pair.windows_root.display().to_string(),
                &r.pair.linux_root,
                &r.pair.distribution,
            ),
            r.status,
        )
    })
}

/// `base` with the terminal display and the reporter's progress hook.
pub fn options(
    base: &jumelle::SyncOptions,
    show: Option<&Show>,
    reporter: Option<&Reporter>,
) -> jumelle::SyncOptions {
    let show = show.cloned();
    let report = reporter.map(Reporter::progress_hook);
    base.clone().on_progress(move |event| {
        if let Some(show) = &show {
            show(event);
        }
        if let Some(report) = &report {
            report(event);
        }
    })
}

/// How a session is opened: `FolderPair::connect` in production.
pub type Connect<'a> = &'a dyn Fn(&Resolved, jumelle::SyncOptions) -> io::Result<Session>;

/// The pair's own transport.
pub fn wsl(r: &Resolved, options: jumelle::SyncOptions) -> io::Result<Session> {
    r.pair.connect(r.transport, options)
}

/// Connects once; the reporter starts writing once the session holds the pair lock.
pub fn connect(
    r: &Resolved,
    options: jumelle::SyncOptions,
    reporter: Option<&Reporter>,
    open: Connect<'_>,
) -> io::Result<Session> {
    let session = open(r, options)?;
    if let Some(reporter) = reporter {
        if let Some(file) = session.status_file() {
            reporter.attach(file);
        }
        reporter.connected();
    }
    Ok(session)
}

/// Runs the continuous session of `r` until `control` stops it; returns the final
/// flush's report when [`Control::shutdown`] stopped it. `on_event` sees every event
/// after the reporter did. The reporter is finished (status.json says `running: false`)
/// before the pair lock is released.
pub fn run(
    r: &Resolved,
    watch: &WatchOptions,
    control: &Control,
    show: Option<&Show>,
    reporter: Option<&Reporter>,
    on_event: impl FnMut(&WatchEvent<'_>),
) -> io::Result<Option<SyncReport>> {
    run_with(r, watch, control, show, reporter, &wsl, on_event)
}

/// [`run`] with another way to open the session.
pub fn run_with(
    r: &Resolved,
    watch: &WatchOptions,
    control: &Control,
    show: Option<&Show>,
    reporter: Option<&Reporter>,
    open: Connect<'_>,
    mut on_event: impl FnMut(&WatchEvent<'_>),
) -> io::Result<Option<SyncReport>> {
    if let Some(reporter) = reporter {
        reporter.set_mode(control.mode());
    }
    // `--reset-state` applies until a connection made it durable (its fresh state wrote
    // the first-sync intent): a reconnection must not forget what the rounds since then
    // agreed on, nor reset again the first round that the journal recovers, but attempts
    // that failed before (WSL still starting, a peer lost before the first round wrote
    // anything) forgot nothing on disk. Both share one lock slot, so a reconnection keeps
    // the pair locked (ADR 0011). `--allow-mass-delete` covers the first full round that
    // completes, in whichever connection, if within 10 minutes of now (ADR 0021): every
    // connection's options share it.
    let base = r.options.clone().keep_pair_lock().allow_mass_delete_once();
    let reset = base.clone();
    let later = base.reset_state(false);
    let mut reset_done = false;
    let mut reset_written: Option<Arc<AtomicBool>> = None;
    let result = jumelle::run(
        || {
            if let Some(written) = &reset_written {
                reset_done |= written.load(Ordering::SeqCst);
            }
            let o = if reset_done { &later } else { &reset };
            let session = connect(r, options(o, show, reporter), reporter, open)?;
            if !reset_done {
                reset_written = Some(session.reset_written());
            }
            Ok(session)
        },
        watch,
        control,
        |event| {
            if let Some(reporter) = reporter {
                reporter.watch_event(&event);
            }
            on_event(&event);
        },
    );
    // While the pair is still locked (the lock slot of `reset` and `later`).
    if let Some(reporter) = reporter {
        reporter.finish();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{self, SyncArgs};
    use std::{io::Write, path::PathBuf, sync::Mutex, time::Duration};

    #[test]
    fn reset_state_waits_for_the_first_connection_that_opens_and_mass_approval_for_one_round() {
        let tmp = tempfile::tempdir().unwrap();
        let toml = tmp.path().join("jumelle.toml");
        let windows = tmp.path().join("w");
        std::fs::write(
            &toml,
            format!(
                "windows = '{}'
linux = '/x'
",
                windows.display()
            ),
        )
        .unwrap();
        let mut r = config::resolve(&SyncArgs {
            config: Some(toml),
            ..SyncArgs::default()
        })
        .unwrap();
        // `--allow-mass-delete` covers one round of a continuous session (ADR 0021).
        r.options = r.options.clone().reset_state(true).allow_mass_delete(true);
        let mut watch = WatchOptions::default();
        watch.poll_interval = Duration::from_millis(100);
        let control = Control::new(jumelle::Mode::TwoWay);
        let seen = Mutex::new(Vec::new());
        let open = |_: &Resolved, o: jumelle::SyncOptions| -> io::Result<Session> {
            let mut seen = seen.lock().unwrap();
            let o = format!("{o:?}");
            assert!(
                o.contains("allow_mass_delete: Once(OnceApproval { left: true"),
                "{o}"
            );
            seen.push(o.contains("reset_state: true"));
            if seen.len() == 2 {
                control.stop();
            }
            // WSL still starting: nothing was opened.
            Err(io::Error::new(io::ErrorKind::NotFound, "cold start"))
        };
        let result = run_with(&r, &watch, &control, None, None, &open, |_| {});
        assert!(matches!(result, Ok(None)), "{result:?}");
        assert_eq!(*seen.lock().unwrap(), [true, true]);
    }

    /// A pair whose agreed state holds `f`, then `f` deleted on Windows: a sync that
    /// reads the old state propagates the deletion, a reset copies `f` back.
    struct Forgotten {
        tmp: tempfile::TempDir,
        r: Resolved,
    }

    impl Forgotten {
        fn new() -> Self {
            Self::with("", true)
        }

        /// With `extra` in the config (`store-dir`...), and `--reset-state` or not.
        fn with(extra: &str, reset: bool) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            for dir in ["w", "l", "state"] {
                std::fs::create_dir(tmp.path().join(dir)).unwrap();
            }
            let toml = tmp.path().join("jumelle.toml");
            let windows = tmp.path().join("w").display().to_string();
            std::fs::write(
                &toml,
                format!("windows = '{windows}'\nlinux = '/x'\n{extra}\n"),
            )
            .unwrap();
            let r = config::resolve(&SyncArgs {
                config: Some(toml),
                ..SyncArgs::default()
            })
            .unwrap();
            let mut pair = Self { tmp, r };
            std::fs::write(pair.dir("w").join("f"), "kept").unwrap();
            let options = pair.local(pair.r.options.clone());
            pair.peer(options).unwrap().sync().unwrap();
            assert!(pair.dir("l").join("f").exists());
            std::fs::remove_file(pair.dir("w").join("f")).unwrap();
            pair.r.options = pair.r.options.clone().reset_state(reset);
            pair
        }

        fn dir(&self, name: &str) -> PathBuf {
            self.tmp.path().join(name)
        }

        fn local(&self, o: jumelle::SyncOptions) -> jumelle::SyncOptions {
            o.state_dir(Some(self.dir("state"))).hash_cache_dir(None)
        }

        /// A session with an in-process peer; `out` wraps what the controller sends.
        fn peer_with(
            &self,
            o: jumelle::SyncOptions,
            out: impl FnOnce(io::PipeWriter) -> Box<dyn Write + Send>,
        ) -> io::Result<Session> {
            let (from_peer, to_controller) = io::pipe()?;
            let (from_controller, to_peer) = io::pipe()?;
            let root = self.dir("l");
            std::thread::spawn(move || jumelle::serve(&root, from_controller, to_controller));
            Session::from_streams(self.dir("w"), from_peer, out(to_peer), o)
        }

        fn peer(&self, o: jumelle::SyncOptions) -> io::Result<Session> {
            self.peer_with(o, |w| Box::new(w))
        }

        /// Runs the engine: `first` opens the first session, the others get a working
        /// peer; stops after the first round that completes. Returns whether each
        /// connection was asked to reset.
        fn run(&self, first: impl Fn(jumelle::SyncOptions) -> io::Result<Session>) -> Vec<bool> {
            let mut watch = WatchOptions::default();
            watch.events = false;
            watch.poll_interval = Duration::from_millis(100);
            watch.rescan = None;
            let control = Control::new(jumelle::Mode::TwoWay);
            let seen = Mutex::new(Vec::new());
            let open = |_: &Resolved, o: jumelle::SyncOptions| -> io::Result<Session> {
                let mut seen = seen.lock().unwrap();
                seen.push(format!("{o:?}").contains("reset_state: true"));
                let o = self.local(o);
                if seen.len() == 1 {
                    first(o)
                } else {
                    self.peer(o)
                }
            };
            let result = run_with(&self.r, &watch, &control, None, None, &open, |event| {
                if let WatchEvent::Round(_) = event {
                    control.stop();
                }
            });
            assert!(matches!(result, Ok(None)), "{result:?}");
            seen.into_inner().unwrap()
        }
    }

    /// Lets the first flush through (the round request), then fails: the round stops
    /// after the controller planned it and wrote its intent.
    struct AfterRequest(io::PipeWriter, bool);

    impl Write for AfterRequest {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.1 {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "cut"));
            }
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            self.1 = true;
            self.0.flush()
        }
    }

    /// `store-dir = 'stores'` (relative to the config, outside `w`).
    #[cfg(windows)]
    const STORE: &str = "store-dir = 'stores'";

    /// With `store-dir`, the engine of `run` and of the daemon refuses the rounds of an
    /// emptied Windows folder until WSL is emptied too, as the refusal tells; then it
    /// records that both sides are empty and goes on.
    #[cfg(windows)]
    #[test]
    fn an_emptied_folder_waits_until_its_files_are_deleted_in_wsl_as_told() {
        let pair = Forgotten::with(STORE, false);
        let mut watch = WatchOptions::default();
        watch.events = false;
        watch.poll_interval = Duration::from_millis(100);
        watch.rescan = None;
        let control = Control::new(jumelle::Mode::TwoWay);
        let refused = Mutex::new(0);
        let open = |_: &Resolved, o: jumelle::SyncOptions| pair.peer(pair.local(o));
        let result = run_with(&pair.r, &watch, &control, None, None, &open, |event| {
            match event {
                WatchEvent::Disconnected { error, .. } => {
                    let text = error.to_string();
                    assert!(text.contains("delete the files in WSL instead"), "{text}");
                    *refused.lock().unwrap() += 1;
                    // What the message says to do.
                    let _ = std::fs::remove_file(pair.dir("l").join("f"));
                }
                WatchEvent::Round(_) => control.stop(),
                _ => {}
            }
        });
        assert!(matches!(result, Ok(None)), "{result:?}");
        assert_eq!(*refused.lock().unwrap(), 1);
        assert!(!pair.dir("w").join("f").exists() && !pair.dir("l").join("f").exists());
        // Recorded: a later session syncs as usual.
        std::fs::write(pair.dir("l").join("g"), "new").unwrap();
        let options = pair.local(pair.r.options.clone());
        let report = pair.peer(options).unwrap().sync().unwrap();
        assert_eq!(report.to_windows, 1, "{report:?}");
    }

    /// The other remedy, under the same engine (`jumelle run --reset-state`, also what a
    /// take-over from the daemon runs).
    #[cfg(windows)]
    #[test]
    fn an_emptied_folder_comes_back_with_reset_state_as_told() {
        let pair = Forgotten::with(STORE, true);
        let seen = pair.run(|o| pair.peer(o));
        assert_eq!(seen, [true]);
        assert!(pair.dir("w").join("f").exists(), "f came back");
        assert!(pair.dir("l").join("f").exists(), "f was not deleted");
        assert!(pair.dir("stores").is_dir() && !pair.dir("w").join(".jumelle").exists());
    }

    #[test]
    fn reset_state_survives_a_first_session_that_wrote_nothing() {
        let pair = Forgotten::new();
        let seen = pair.run(|o| {
            // The peer says hello, then goes away: the first round fails before its
            // intent, and the state on disk is still the old one.
            let (peer_in, closed) = io::pipe()?;
            drop(closed);
            let (from_peer, to_controller) = io::pipe()?;
            let root = pair.dir("l");
            std::thread::spawn(move || jumelle::serve(&root, peer_in, to_controller));
            let (gone, to_peer) = io::pipe()?;
            drop(gone);
            Session::from_streams(pair.dir("w"), from_peer, to_peer, o)
        });
        assert_eq!(seen, [true, true], "the reset is asked for again");
        assert!(pair.dir("w").join("f").exists(), "f came back");
        assert!(pair.dir("l").join("f").exists(), "f was not deleted");
    }

    #[test]
    fn reset_state_is_not_repeated_after_a_first_round_that_wrote_its_intent() {
        let pair = Forgotten::new();
        let seen = pair.run(|o| pair.peer_with(o, |w| Box::new(AfterRequest(w, false))));
        // The journal now holds the reset: the next session recovers from it.
        assert_eq!(seen, [true, false]);
        assert!(pair.dir("w").join("f").exists(), "f came back");
        assert!(pair.dir("l").join("f").exists(), "f was not deleted");
    }
}
