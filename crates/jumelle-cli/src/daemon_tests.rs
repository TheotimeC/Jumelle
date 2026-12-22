//! The daemon's host and IPC handler against in-process peers (the "fake engine" is the
//! connector: real sessions, real folders, a peer on a thread instead of WSL), over a
//! real named pipe with a name of the test's own. Nothing here touches the user's
//! daemon, registry or state: the registry and the state folder are temporary.

use super::*;
use std::sync::atomic::AtomicUsize;

const WAIT: Duration = Duration::from_secs(30);

/// A temporary world: sessions' folders, their configs, a registry, a state folder.
struct World {
    tmp: tempfile::TempDir,
    state: PathBuf,
    registry: PathBuf,
}

impl World {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let registry = tmp.path().join("sessions.json");
        Self {
            tmp,
            state,
            registry,
        }
    }

    fn windows(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name).join("windows")
    }

    fn wsl(&self, name: &str) -> PathBuf {
        self.tmp.path().join(name).join("wsl")
    }

    /// Writes a session's folders and config (its "linux" folder is a local folder the
    /// in-process peer serves); returns the config's path.
    fn config(&self, name: &str, extra: &str) -> PathBuf {
        fs::create_dir_all(self.windows(name)).unwrap();
        fs::create_dir_all(self.wsl(name)).unwrap();
        let path = self.tmp.path().join(format!("{name}.toml"));
        fs::write(
            &path,
            format!(
                "windows = '{}'\nlinux = '{}'\n{extra}\n[watch]\nevents = false\n\
                 interval = \"200ms\"\nrescan = \"never\"\n",
                self.windows(name).display(),
                self.wsl(name).display()
            ),
        )
        .unwrap();
        path
    }

    /// Registers sessions in the world's registry.
    fn register(&self, sessions: &[(&str, &Path)]) {
        let mut registry = Registry::load(&self.registry).unwrap();
        for (name, config) in sessions {
            registry.add(name, config.to_path_buf()).unwrap();
        }
        registry.save(&self.registry).unwrap();
    }

    fn host(&self, connector: Connector) -> Arc<Host> {
        self.host_with(connector, Duration::ZERO)
    }

    /// With this take-over hold-off.
    fn host_with(&self, connector: Connector, hold_off: Duration) -> Arc<Host> {
        let log = Arc::new(Log::open(Some(self.tmp.path().join("daemon.log"))));
        Arc::new(Host::new(self.registry.clone(), connector, log).with_hold_off(hold_off))
    }

    fn log(&self) -> String {
        fs::read_to_string(self.tmp.path().join("daemon.log")).unwrap_or_default()
    }
}

/// Opens the session of `r` against an in-process peer serving its "linux" folder, with
/// the world's state folder and no hash cache.
fn local(state: &Path, r: &Resolved, options: SyncOptions) -> io::Result<Session> {
    let options = options
        .state_dir(Some(state.to_owned()))
        .hash_cache_dir(None);
    let (from_peer, to_controller) = io::pipe()?;
    let (from_controller, to_peer) = io::pipe()?;
    let root = PathBuf::from(&r.pair.linux_root);
    std::thread::spawn(move || jumelle::serve(&root, from_controller, to_controller));
    Session::from_streams(&r.pair.windows_root, from_peer, to_peer, options)
}

fn connector(state: &Path) -> Connector {
    let state = state.to_owned();
    Arc::new(move |r: &Resolved, options: SyncOptions| local(&state, r, options))
}

fn client_info() -> ClientInfo {
    ClientInfo {
        pid: std::process::id(),
        user_sid: "S-1-5-21-0".into(),
        version: jumelle::VERSION.into(),
        protocol: ipc::IPC_PROTOCOL,
    }
}

/// Waits until `f` holds.
fn until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn note(host: &Host, name: &str) -> String {
    host.list()
        .into_iter()
        .find(|e| e.name == name)
        .map(|e| e.host)
        .unwrap_or_default()
}

fn running(host: &Host, name: &str) {
    until(&format!("{name} running"), || note(host, name) == "running");
}

fn flush(session: &str) -> Request {
    Request::Flush {
        session: Some(session.into()),
        timeout_ms: WAIT.as_millis() as u64,
    }
}

/// A daemon serving `host` on a pipe of its own.
struct Served {
    endpoint: ipc::Endpoint,
    thread: Option<JoinHandle<Result<(), ipc::Error>>>,
    shutdown: ipc::ShutdownHandle,
}

impl Served {
    fn start(host: &Arc<Host>) -> Self {
        let suffix = format!(
            "test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let endpoint = ipc::Endpoint::with_suffix(&suffix).unwrap();
        let server = ipc::Server::bind(&endpoint, ipc::ServerOptions::default()).unwrap();
        let shutdown = server.shutdown_handle();
        let daemon = Daemon { host: host.clone() };
        let thread = std::thread::spawn(move || server.serve(daemon));
        Self {
            endpoint,
            thread: Some(thread),
            shutdown,
        }
    }

    fn client(&self) -> ipc::Client {
        ipc::Client::connect(&self.endpoint, ipc::ClientOptions::default()).unwrap()
    }

    /// Waits for `serve` to return (after a `Stop`).
    fn join(mut self) {
        let thread = self.thread.take().unwrap();
        let deadline = Instant::now() + WAIT;
        while !thread.is_finished() {
            assert!(Instant::now() < deadline, "the server did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        thread.join().unwrap().unwrap();
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        self.shutdown.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// The status of the sessions, between two rounds (they poll every 200 ms).
fn settled(client: &mut ipc::Client, session: Option<&str>) -> StatusBody {
    let deadline = Instant::now() + WAIT;
    loop {
        let reply = client
            .request(&Request::Status {
                session: session.map(str::to_owned),
            })
            .unwrap();
        let body: StatusBody = reply.body_as().unwrap();
        let busy = body.sessions.iter().any(|s| {
            s.status
                .as_ref()
                .is_none_or(|s| s.state.as_str() == "syncing")
        });
        if !busy {
            return body;
        }
        assert!(Instant::now() < deadline, "always syncing");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn report_of(reply: &Reply) -> SyncReport {
    let body: ReportBody = reply.body_as().unwrap();
    config::report_from_value(&body.report).unwrap()
}

#[test]
fn hosts_two_sessions_and_serves_status_flush_and_mode() {
    let world = World::new();
    let (a, b) = (world.config("a", ""), world.config("b", ""));
    world.register(&[("a", &a), ("b", &b)]);
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    running(&host, "a");
    running(&host, "b");
    let served = Served::start(&host);
    let mut client = served.client();

    // Each session is its own pair.
    fs::write(world.windows("a").join("one.txt"), "1").unwrap();
    fs::write(world.wsl("b").join("two.txt"), "2").unwrap();
    for name in ["a", "b"] {
        let reply = client.request(&flush(name)).unwrap();
        assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
        let body: ReportBody = reply.body_as().unwrap();
        assert_eq!((body.session.as_str(), body.mode), (name, Mode::TwoWay));
    }
    assert_eq!(fs::read(world.wsl("a").join("one.txt")).unwrap(), b"1");
    assert_eq!(fs::read(world.windows("b").join("two.txt")).unwrap(), b"2");
    assert!(!world.wsl("b").join("one.txt").exists());

    // With two sessions a request must name one.
    let reply = client
        .request(&Request::Flush {
            session: None,
            timeout_ms: 1000,
        })
        .unwrap();
    assert_eq!(reply.kind, ReplyKind::InvalidRequest, "{reply}");
    let reply = client.request(&flush("nope")).unwrap();
    assert_eq!(reply.kind, ReplyKind::UnknownSession, "{reply}");

    // Status: every session, then one, as status.json would say.
    let body = settled(&mut client, None);
    assert_eq!(body.sessions.len(), 2);
    let status = body.sessions[0].status.as_ref().unwrap();
    assert_eq!(status.state.as_str(), "synced");
    assert_eq!(status.mode.as_deref(), Some("two-way"));
    assert_eq!(status.command, "daemon");

    // Push-only: Windows' change waits, queued, until pull-now brings it over.
    let reply = client
        .request(&Request::SetMode {
            session: Some("a".into()),
            mode: ipc::Mode::PushOnly,
        })
        .unwrap();
    let body: ModeBody = reply.body_as().unwrap();
    assert_eq!((body.mode, body.previous), (Mode::PushOnly, Mode::TwoWay));
    fs::write(world.windows("a").join("held.txt"), "h").unwrap();
    let reply = client.request(&flush("a")).unwrap();
    let report = report_of(&reply);
    assert_eq!(report.queued.len(), 1, "{report}");
    assert!(!world.wsl("a").join("held.txt").exists());
    let body = settled(&mut client, Some("a"));
    let status = body.sessions[0].status.as_ref().unwrap();
    assert_eq!(status.mode.as_deref(), Some("push-only"));
    assert_eq!(status.counts.queued_to_wsl, 1);
    assert_eq!(status.state.as_str(), "pending");
    let list = host.list();
    assert_eq!(list[0].mode, Mode::PushOnly);
    assert_eq!(list[1].mode, Mode::TwoWay);

    let reply = client
        .request(&Request::PullNow {
            session: Some("a".into()),
            timeout_ms: WAIT.as_millis() as u64,
        })
        .unwrap();
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    assert_eq!(fs::read(world.wsl("a").join("held.txt")).unwrap(), b"h");
    // Still push-only afterwards.
    assert_eq!(host.list()[0].mode, Mode::PushOnly);

    let reply = client.request(&Request::Stop).unwrap();
    assert_ne!(reply.exit, ExitClass::Failure, "{reply}");
    served.join();
    assert!(world.log().contains("mode two-way -> push-only"));
}

#[test]
fn stop_flushes_every_session_and_reports_what_stays_unpublished() {
    let world = World::new();
    // In b, files over 8 bytes are skipped: what is left unpublished.
    let (a, b) = (
        world.config("a", ""),
        world.config("b", "max-file-size = \"8\""),
    );
    world.register(&[("a", &a), ("b", &b)]);
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    running(&host, "a");
    running(&host, "b");
    let served = Served::start(&host);

    // Changes no round has seen yet: only the final flush can carry them.
    fs::write(world.windows("a").join("late.txt"), "late").unwrap();
    fs::write(world.wsl("b").join("big.txt"), "far too big").unwrap();
    let reply = served.client().request(&Request::Stop).unwrap();
    assert_eq!(reply.exit, ExitClass::Pending, "{reply}");
    let body: StopBody = reply.body_as().unwrap();
    let exits: Vec<(&str, u8)> = body
        .sessions
        .iter()
        .map(|s| (s.name.as_str(), s.exit))
        .collect();
    assert_eq!(exits, [("a", 0), ("b", 1)]);
    assert!(body.sessions.iter().all(|s| s.report.is_some()));
    assert_eq!(fs::read(world.wsl("a").join("late.txt")).unwrap(), b"late");
    served.join();
    // Afterwards nothing is hosted, and nothing more is accepted.
    assert!(host.list().is_empty());
    let reply = Daemon { host }.handle(Request::Ping, client_info());
    assert_eq!(reply.kind, ReplyKind::ShuttingDown);
}

#[test]
fn a_second_daemon_is_refused() {
    let endpoint = ipc::Endpoint::with_suffix(&format!("test-{}-dup", std::process::id())).unwrap();
    let _first = ipc::Server::bind(&endpoint, ipc::ServerOptions::default()).unwrap();
    match ipc::Server::bind(&endpoint, ipc::ServerOptions::default()) {
        Err(ipc::Error::AddrInUse { .. }) => {}
        other => panic!("expected AddrInUse, got {other:?}"),
    }
}

#[test]
fn take_over_releases_the_pair_and_takes_it_back_afterwards() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    // Long enough for the foreground run below to take the pair first.
    let host = world.host_with(connector(&world.state), Duration::from_secs(3));
    host.load().unwrap();
    running(&host, "a");
    fs::write(world.windows("a").join("before.txt"), "b").unwrap();
    let daemon = Daemon { host: host.clone() };
    let reply = daemon.handle(
        Request::TakeOver {
            session: "a".into(),
        },
        client_info(),
    );
    // Released after a final flush that carried the pending change.
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    assert_eq!(fs::read(world.wsl("a").join("before.txt")).unwrap(), b"b");

    // A foreground run holds the pair now: the daemon waits for it.
    let r = config::resolve(&SyncArgs {
        config: Some(a.clone()),
        ..SyncArgs::default()
    })
    .unwrap();
    let mut foreground = local(&world.state, &r, r.options.clone()).unwrap();
    until("the daemon waiting", || {
        note(&host, "a").starts_with(crate::route::WAITING)
    });
    fs::write(world.windows("a").join("during.txt"), "d").unwrap();
    assert!(foreground.sync().unwrap().is_converged());
    drop(foreground);

    // Once it ends, the daemon syncs the pair again.
    running(&host, "a");
    fs::write(world.windows("a").join("after.txt"), "a").unwrap();
    let reply = daemon.handle(flush("a"), client_info());
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    assert_eq!(fs::read(world.wsl("a").join("after.txt")).unwrap(), b"a");
    host.stop_all();
}

#[test]
fn after_a_take_over_the_daemon_waits_for_a_slow_foreground_run_to_come_and_go() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    let calls = Arc::new(AtomicUsize::new(0));
    let inner = connector(&world.state);
    let counted = calls.clone();
    // What another process's status.json would say: set while the foreground run owns
    // the pair. The longest wait is far longer than the test: the daemon must follow the
    // foreground run, not a delay.
    let owner = Arc::new(AtomicBool::new(false));
    let seen = owner.clone();
    let host = Arc::new(
        Host::new(
            world.registry.clone(),
            Arc::new(move |r: &Resolved, o: SyncOptions| {
                counted.fetch_add(1, Ordering::SeqCst);
                inner(r, o)
            }),
            Arc::new(Log::open(None)),
        )
        .with_hold_off(Duration::from_secs(600))
        .with_owner(Arc::new(move |_: &Resolved, _| {
            if seen.load(Ordering::SeqCst) {
                Foreground::Running(4242)
            } else {
                Foreground::NotSeen
            }
        })),
    );
    host.load().unwrap();
    running(&host, "a");
    let daemon = Daemon { host: host.clone() };
    let reply = daemon.handle(
        Request::TakeOver {
            session: "a".into(),
        },
        client_info(),
    );
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    let before = calls.load(Ordering::SeqCst);

    // The foreground run takes a while to own the pair (a cold WSL start, a scan).
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        before,
        "the daemon must not race a foreground run that has not started yet"
    );
    assert!(note(&host, "a").starts_with(crate::route::WAITING));
    owner.store(true, Ordering::SeqCst);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        before,
        "still owned elsewhere"
    );

    // Once it has gone, the daemon syncs the pair again.
    owner.store(false, Ordering::SeqCst);
    running(&host, "a");
    assert!(calls.load(Ordering::SeqCst) > before);
    host.stop_all();
}

#[test]
fn a_foreground_run_that_came_and_went_between_two_looks_gives_the_pair_back_at_once() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    // Its status.json, at the daemon's first look: started after the take-over, stopped.
    let host = Arc::new(
        Host::new(
            world.registry.clone(),
            connector(&world.state),
            Arc::new(Log::open(None)),
        )
        .with_hold_off(Duration::from_secs(600))
        .with_owner(Arc::new(|_: &Resolved, _| Foreground::Ended)),
    );
    host.load().unwrap();
    running(&host, "a");
    let reply = Daemon { host: host.clone() }.handle(
        Request::TakeOver {
            session: "a".into(),
        },
        client_info(),
    );
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    running(&host, "a");
    host.stop_all();
}

/// The time a foreground run is compared with is never later than the take-over's reply,
/// however late the session's new thread starts (here 20 ms): a quick run would
/// look older than the take-over, and the daemon would wait out the whole hold-off.
#[test]
fn a_take_over_is_timed_before_its_reply() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    let seen = Arc::new(Mutex::new(None));
    let probe = seen.clone();
    let host = Arc::new(
        Host::new(
            world.registry.clone(),
            connector(&world.state),
            Arc::new(Log::open(None)),
        )
        .with_hold_off(Duration::from_secs(600))
        .with_owner(Arc::new(move |_: &Resolved, since| {
            *probe.lock().unwrap() = Some(since);
            Foreground::Ended
        })),
    );
    host.load().unwrap();
    running(&host, "a");
    let daemon = Daemon { host: host.clone() };
    let mut late = Vec::new();
    for _ in 0..3 {
        *seen.lock().unwrap() = None;
        let take_over = Request::TakeOver {
            session: "a".into(),
        };
        daemon.handle(take_over, client_info());
        let replied = Timestamp::now();
        let since = loop {
            if let Some(since) = *seen.lock().unwrap() {
                break since;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        if since > replied {
            late.push(since.millis() - replied.millis());
        }
    }
    host.stop_all();
    assert!(late.is_empty(), "timed after the reply, by {late:?} ms");
}

#[test]
fn a_status_tells_a_foreground_run_that_came_and_went() {
    use jumelle::status::Heartbeat;
    let since = Timestamp(1_000_000);
    let other = std::process::id().wrapping_add(1);
    let run = |running: bool, started: u64| Status {
        schema: 1,
        running,
        pid: other,
        started: Timestamp(started),
        heartbeat: Heartbeat {
            at: Timestamp(since.millis() + 500),
            interval_ms: 5000,
        },
        ..Status::default()
    };
    let now = Timestamp(since.millis() + 1000);
    assert_eq!(
        foreground_of(&run(true, since.millis() + 100), now, Some(true), since),
        Foreground::Running(other)
    );
    assert_eq!(
        foreground_of(&run(false, since.millis() + 100), now, Some(true), since),
        Foreground::Ended
    );
    // The file of a run from before the take-over (the daemon's own, or an older run).
    assert_eq!(
        foreground_of(&run(false, since.millis() - 100), now, Some(true), since),
        Foreground::NotSeen
    );
    let mine = Status {
        pid: std::process::id(),
        ..run(false, since.millis() + 100)
    };
    assert_eq!(
        foreground_of(&mine, now, Some(true), since),
        Foreground::NotSeen
    );
    // A run that died without saying so: its heartbeat went stale.
    let late = Timestamp(since.millis() + 3_600_000);
    assert_eq!(
        foreground_of(&run(true, since.millis() + 100), late, Some(true), since),
        Foreground::Ended
    );
}

#[test]
fn a_foreground_run_that_never_shows_up_gives_the_pair_back_after_the_hold_off() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    let host = Arc::new(
        Host::new(
            world.registry.clone(),
            connector(&world.state),
            Arc::new(Log::open(None)),
        )
        .with_hold_off(Duration::from_millis(300))
        .with_owner(Arc::new(|_: &Resolved, _| Foreground::NotSeen)),
    );
    host.load().unwrap();
    running(&host, "a");
    let daemon = Daemon { host: host.clone() };
    let reply = daemon.handle(
        Request::TakeOver {
            session: "a".into(),
        },
        client_info(),
    );
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    running(&host, "a");
    host.stop_all();
}

#[test]
fn a_session_removed_during_a_take_over_is_not_hosted_again() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    running(&host, "a");
    // Removed from the registry while the take-over's final flush runs.
    let mut registry = Registry::load(&world.registry).unwrap();
    registry.remove("a").unwrap();
    registry.save(&world.registry).unwrap();
    let daemon = Daemon { host: host.clone() };
    let reply = daemon.handle(
        Request::TakeOver {
            session: "a".into(),
        },
        client_info(),
    );
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    assert!(host.list().is_empty(), "{:?}", host.list());

    // Racing for real: whichever comes first, nothing is left hosted.
    world.register(&[("a", &a)]);
    host.load().unwrap();
    running(&host, "a");
    let taking = {
        let daemon = Daemon { host: host.clone() };
        std::thread::spawn(move || {
            daemon.handle(
                Request::TakeOver {
                    session: "a".into(),
                },
                client_info(),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(5));
    let removed = daemon.handle(Request::SessionRemove { name: "a".into() }, client_info());
    let taken = taking.join().unwrap();
    assert!(
        removed.is_success() || removed.kind == ReplyKind::UnknownSession,
        "{removed}"
    );
    assert!(
        taken.is_success() || taken.kind == ReplyKind::UnknownSession,
        "{taken}"
    );
    assert!(host.list().is_empty(), "{:?}", host.list());
    assert!(Registry::load(&world.registry).unwrap().sessions.is_empty());
    host.stop_all();
}

#[test]
fn a_config_the_wsl_side_could_rewrite_is_neither_added_nor_loaded() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    // b's config inside a's Windows folder: a's WSL side could change it.
    let b_source = world.config("b", "");
    let exposed = world.windows("a").join("b.toml");
    fs::copy(&b_source, &exposed).unwrap();
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    running(&host, "a");
    let daemon = Daemon { host: host.clone() };
    let reply = daemon.handle(
        Request::SessionAdd {
            name: "b".into(),
            config_path: exposed.display().to_string(),
        },
        client_info(),
    );
    assert_eq!(reply.kind, ReplyKind::Refused, "{reply}");
    assert!(reply.message.contains("session `a`"), "{reply}");
    assert!(host.pick(Some("b")).is_err());
    // Out of the way, it is accepted.
    let reply = daemon.handle(
        Request::SessionAdd {
            name: "b".into(),
            config_path: b_source.display().to_string(),
        },
        client_info(),
    );
    assert!(reply.is_success(), "{reply}");
    host.stop_all();

    // Registered by hand anyway (an older jumelle, an edited registry): not loaded.
    let world = World::new();
    let a = world.config("a", "");
    let b_source = world.config("b", "");
    let exposed = world.windows("a").join("b.toml");
    fs::copy(&b_source, &exposed).unwrap();
    world.register(&[("a", &a), ("b", &exposed)]);
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    running(&host, "a");
    until("b refused", || note(&host, "b").contains("session `a`"));
    assert!(
        note(&host, "b").starts_with("error:"),
        "{}",
        note(&host, "b")
    );
    assert!(world.log().contains("not started"), "{}", world.log());
    host.stop_all();
}

#[test]
fn a_name_already_hosted_is_not_hosted_twice() {
    let world = World::new();
    let a = world.config("a", "");
    let host = world.host(connector(&world.state));
    assert!(host.host_in("a", a.clone(), None, None));
    assert!(!host.host_in("A", a.clone(), None, None));
    assert_eq!(host.list().len(), 1);
    host.stop_all();
    assert!(!host.host_in("a", a, None, None), "the daemon is stopping");
}

#[test]
fn a_crashed_session_is_restarted_and_reported() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    let calls = Arc::new(AtomicUsize::new(0));
    let inner = connector(&world.state);
    let counted = calls.clone();
    let host = world.host(Arc::new(move |r: &Resolved, o: SyncOptions| {
        if counted.fetch_add(1, Ordering::SeqCst) == 0 {
            panic!("simulated crash");
        }
        inner(r, o)
    }));
    host.load().unwrap();
    running(&host, "a");
    assert!(calls.load(Ordering::SeqCst) >= 2);
    assert!(
        world
            .log()
            .contains("stopped unexpectedly (simulated crash)")
    );
    fs::write(world.windows("a").join("x.txt"), "x").unwrap();
    let reply = Daemon { host: host.clone() }.handle(flush("a"), client_info());
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    host.stop_all();
}

#[test]
fn a_lost_peer_is_reconnected_and_reported() {
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    let calls = Arc::new(AtomicUsize::new(0));
    let inner = connector(&world.state);
    let counted = calls.clone();
    let host = world.host(Arc::new(move |r: &Resolved, o: SyncOptions| {
        if counted.fetch_add(1, Ordering::SeqCst) < 2 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "the peer went away",
            ));
        }
        inner(r, o)
    }));
    host.load().unwrap();
    running(&host, "a");
    let log = world.log();
    assert!(
        log.contains("disconnected: the peer went away; retrying in"),
        "{log}"
    );
    host.stop_all();
}

#[test]
fn handler_dispatch() {
    let world = World::new();
    let a = world.config("a", "");
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    let daemon = Daemon { host: host.clone() };
    let ask = |r: Request| daemon.handle(r, client_info());

    assert_eq!(ask(Request::Ping).kind, ReplyKind::Ok);
    // Nothing hosted yet.
    assert_eq!(
        ask(Request::Flush {
            session: None,
            timeout_ms: 10
        })
        .kind,
        ReplyKind::UnknownSession
    );
    let reply = ask(Request::SessionAdd {
        name: "a".into(),
        config_path: "relative.toml".into(),
    });
    assert_eq!(reply.kind, ReplyKind::Refused, "{reply}");
    let reply = ask(Request::SessionAdd {
        name: "a".into(),
        config_path: world.tmp.path().join("missing.toml").display().to_string(),
    });
    assert_eq!(reply.kind, ReplyKind::Refused, "{reply}");
    let reply = ask(Request::SessionAdd {
        name: "a".into(),
        config_path: a.display().to_string(),
    });
    assert_eq!(reply.kind, ReplyKind::Ok, "{reply}");
    assert_eq!(Registry::load(&world.registry).unwrap().sessions.len(), 1);
    let reply = ask(Request::SessionAdd {
        name: "A".into(),
        config_path: a.display().to_string(),
    });
    assert_eq!(reply.kind, ReplyKind::Refused, "{reply}");
    running(&host, "a");

    // The only session is the default one.
    fs::write(world.windows("a").join("f.txt"), "f").unwrap();
    let reply = ask(Request::Checkpoint {
        session: None,
        timeout_ms: WAIT.as_millis() as u64,
    });
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    assert_eq!(fs::read(world.wsl("a").join("f.txt")).unwrap(), b"f");

    // Paused: approving is refused, flushing moves nothing.
    let reply = ask(Request::SetMode {
        session: None,
        mode: ipc::Mode::Paused,
    });
    assert_eq!(reply.kind, ReplyKind::Ok, "{reply}");
    fs::write(world.wsl("a").join("g.txt"), "g").unwrap();
    let reply = ask(flush("a"));
    assert_eq!(report_of(&reply).queued.len(), 1, "{reply}");
    assert!(!world.windows("a").join("g.txt").exists());
    let reply = ask(Request::Approve {
        session: None,
        lot: 1,
    });
    assert_eq!(reply.exit, ExitClass::Failure, "{reply}");

    let list: ListBody = ask(Request::SessionList).body_as().unwrap();
    assert_eq!(list.sessions.len(), 1);
    assert_eq!(list.sessions[0].mode, Mode::Paused);

    // Removing stops it with a final flush, in its mode (paused: nothing moves).
    let reply = ask(Request::SessionRemove { name: "a".into() });
    assert_ne!(reply.exit, ExitClass::Failure, "{reply}");
    let body: StopBody = reply.body_as().unwrap();
    assert_eq!(body.sessions.len(), 1);
    assert!(Registry::load(&world.registry).unwrap().sessions.is_empty());
    assert!(host.list().is_empty());
    assert_eq!(
        ask(Request::SessionRemove { name: "a".into() }).kind,
        ReplyKind::UnknownSession
    );
}

#[test]
fn a_squatted_pipe_means_working_locally_after_a_warning() {
    let mut warned = Vec::new();
    let squatted = ipc::Error::Squatted {
        endpoint: r"\.\pipe\jumelle-test".into(),
        pid: 4242,
        integrity: ipc::INTEGRITY_LOW,
        reason: "the jumelle pipe is at integrity level 0x1000".into(),
    };
    let got = without_daemon::<()>(squatted, &mut warned).unwrap();
    assert!(got.is_none());
    let text = String::from_utf8(warned).unwrap();
    assert!(
        text.starts_with("warning: ")
            && text.contains("pid 4242")
            && text.contains("without the daemon"),
        "{text}"
    );
    // No daemon: silently local. Refused: an error.
    let mut quiet = Vec::new();
    let none = ipc::Error::NoDaemon {
        endpoint: "x".into(),
    };
    assert!(without_daemon::<()>(none, &mut quiet).unwrap().is_none());
    assert!(quiet.is_empty());
    let refused = without_daemon::<()>(ipc::Error::Refused("no".into()), &mut quiet).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn a_stale_status_does_not_name_an_owner() {
    use jumelle::status::Heartbeat;
    let at = Timestamp(1_000_000);
    let status = Status {
        schema: 1,
        running: true,
        pid: std::process::id().wrapping_add(1),
        heartbeat: Heartbeat {
            at,
            interval_ms: 5000,
        },
        ..Status::default()
    };
    let later = |ms: u64| Timestamp(at.millis() + ms);
    assert_eq!(
        live_owner(&status, later(1000), Some(true)),
        Some(status.pid)
    );
    // A dead daemon's file after a logoff: its pid reused by another program.
    assert_eq!(live_owner(&status, later(3_600_000), Some(true)), None);
    assert_eq!(live_owner(&status, later(1000), Some(false)), None);
    assert_eq!(live_owner(&status, later(1000), None), None);
    let stopped = Status {
        running: false,
        ..status.clone()
    };
    assert_eq!(live_owner(&stopped, later(1000), Some(true)), None);
    let mine = Status {
        pid: std::process::id(),
        ..status
    };
    assert_eq!(live_owner(&mine, later(1000), Some(true)), None);
}

#[test]
fn exit_codes_of_final_flushes_follow_the_documentation() {
    let failed = || {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the round failed",
        ))
    };
    let unreachable = || Err(io::Error::new(io::ErrorKind::NotConnected, "no peer"));
    assert_eq!(final_exit(&failed()), 2);
    assert_eq!(final_exit(&unreachable()), 1);
    // No flush ran (waiting, restarting): nothing says the pair is in sync.
    assert_eq!(final_exit(&Ok(None)), 1);
    assert!(describe_final(&Ok(None)).contains("no final flush"));

    // The reply that stopped them is never a failure; the command exits with the worst.
    let body = StopBody {
        sessions: vec![stopped("a", &Ok(None)), stopped("b", &failed())],
    };
    let reply = Reply::new(ExitClass::Pending, ReplyKind::Pending, "stopped").with_body(&body);
    assert!(reply.is_success());
    assert_eq!(stop_exit(&reply), 2);
    let body = StopBody {
        sessions: vec![stopped("a", &unreachable())],
    };
    let reply = Reply::new(ExitClass::Pending, ReplyKind::Pending, "stopped").with_body(&body);
    assert_eq!(stop_exit(&reply), 1);
    let none = Reply::new(ExitClass::Converged, ReplyKind::Ok, "stopped")
        .with_body(&StopBody { sessions: vec![] });
    assert_eq!(stop_exit(&none), 0);
}

#[test]
fn daemon_start_warns_about_a_daemon_of_another_version() {
    let this = ipc::ServerInfo {
        pid: 7,
        version: jumelle::VERSION.into(),
        protocol: ipc::IPC_PROTOCOL,
    };
    assert_eq!(other_version_warning(&this), None);
    let older = ipc::ServerInfo {
        version: "0.2.9".into(),
        ..this.clone()
    };
    let warning = other_version_warning(&older).expect("a warning");
    assert!(
        warning.contains("jumelle 0.2.9") && warning.contains("`jumelle daemon stop`"),
        "{warning}"
    );
    let other_protocol = ipc::ServerInfo {
        protocol: ipc::IPC_PROTOCOL + 1,
        ..this
    };
    assert!(other_version_warning(&other_protocol).is_some());
}

/// With `store-dir`, a daemon session of an emptied Windows folder refuses its rounds
/// until the files are deleted in WSL as the refusal says, then goes on (ADR 0022).
#[test]
fn an_emptied_folder_waits_in_the_daemon_until_wsl_is_emptied_as_told() {
    let world = World::new();
    let a = world.config("a", "store-dir = 'stores'");
    world.register(&[("a", &a)]);
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    running(&host, "a");
    let served = Served::start(&host);
    let mut client = served.client();
    fs::write(world.windows("a").join("one.txt"), "1").unwrap();
    let reply = client.request(&flush("a")).unwrap();
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    assert!(world.wsl("a").join("one.txt").exists());
    assert!(!world.windows("a").join(".jumelle").exists());

    fs::remove_file(world.windows("a").join("one.txt")).unwrap();
    let reply = client.request(&flush("a")).unwrap();
    assert_eq!(reply.exit, ExitClass::Failure, "{reply}");
    let text = reply.to_string();
    assert!(text.contains("delete the files in WSL instead"), "{text}");
    assert!(
        world.wsl("a").join("one.txt").exists(),
        "nothing deleted in WSL"
    );

    // As told. The session reconnects after the failed round (with backoff), and its
    // next round goes through.
    fs::remove_file(world.wsl("a").join("one.txt")).unwrap();
    until("a round that goes through", || {
        let reply = client.request(&flush("a")).unwrap();
        let text = reply.to_string();
        assert!(!text.contains("holds no synced file"), "{text}");
        reply.exit == ExitClass::Converged
    });
    fs::write(world.wsl("a").join("two.txt"), "2").unwrap();
    let reply = client.request(&flush("a")).unwrap();
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    assert_eq!(fs::read(world.windows("a").join("two.txt")).unwrap(), b"2");
    host.stop_all();
}

/// The other remedy for a daemon session, as the refusal words it: `jumelle run <session>
/// --take-over --reset-state` (a take-over, then a foreground session that resets).
#[test]
fn an_emptied_folder_in_the_daemon_comes_back_with_a_take_over_and_reset_state() {
    let world = World::new();
    let a = world.config("a", "store-dir = 'stores'");
    world.register(&[("a", &a)]);
    let host = world.host_with(connector(&world.state), Duration::from_secs(3));
    host.load().unwrap();
    running(&host, "a");
    let daemon = Daemon { host: host.clone() };
    fs::write(world.windows("a").join("one.txt"), "1").unwrap();
    let reply = daemon.handle(flush("a"), client_info());
    assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    fs::remove_file(world.windows("a").join("one.txt")).unwrap();
    let reply = daemon.handle(flush("a"), client_info());
    let text = reply.to_string();
    assert!(text.contains("--take-over --reset-state"), "{text}");

    let reply = daemon.handle(
        Request::TakeOver {
            session: "a".into(),
        },
        client_info(),
    );
    assert_ne!(reply.kind, ReplyKind::UnknownSession, "{reply}");
    let r = config::resolve(&SyncArgs {
        config: Some(a.clone()),
        reset_state: true,
        ..SyncArgs::default()
    })
    .unwrap();
    let mut foreground = local(&world.state, &r, r.options.clone()).unwrap();
    let report = foreground.sync().unwrap();
    assert!(report.deleted.is_empty(), "{report}");
    drop(foreground);
    assert_eq!(fs::read(world.windows("a").join("one.txt")).unwrap(), b"1");
    assert!(world.wsl("a").join("one.txt").exists());

    // The daemon takes the pair back and syncs it as usual.
    running(&host, "a");
    until("the daemon syncing again", || {
        daemon.handle(flush("a"), client_info()).exit == ExitClass::Converged
    });
    host.stop_all();
}

/// `jumelle restore` on a session the daemon runs: the same choice and refusals as here.
#[test]
fn a_kept_version_is_listed_and_restored_through_the_daemon() {
    use crate::restore::{Kept, choose};
    let world = World::new();
    let a = world.config("a", "");
    world.register(&[("a", &a)]);
    let host = world.host(connector(&world.state));
    host.load().unwrap();
    running(&host, "a");
    let served = Served::start(&host);
    let mut client = served.client();
    let (windows, wsl) = (world.windows("a"), world.wsl("a"));
    let sync = |client: &mut ipc::Client| {
        let reply = client.request(&flush("a")).unwrap();
        assert_eq!(reply.exit, ExitClass::Converged, "{reply}");
    };

    fs::create_dir(wsl.join("src")).unwrap();
    for text in ["one", "two", "three"] {
        fs::write(wsl.join("src/x"), text).unwrap();
        sync(&mut client);
    }
    fs::write(wsl.join("y"), "y").unwrap();
    sync(&mut client);
    fs::remove_file(wsl.join("y")).unwrap();
    sync(&mut client);

    let mut kept = Kept::Daemon(client, "a".into());
    assert_eq!(kept.list(None, None).unwrap().len(), 3);
    assert_eq!(kept.list(Some(Side::Wsl), None).unwrap().len(), 0);
    // As typed at a prompt.
    assert_eq!(kept.list(None, Some("src\\")).unwrap().len(), 2);

    let none = choose(&mut kept, None, "nope").unwrap_err();
    assert_eq!(none.kind(), io::ErrorKind::NotFound, "{none}");
    let (side, id) = choose(&mut kept, None, "src/x").unwrap();
    assert_eq!(side, Side::Windows);
    let taken = kept.restore(side, &id, "src/x").unwrap_err();
    assert!(taken.to_string().contains("--to NEW-PATH"), "{taken}");
    assert_eq!(fs::read(windows.join("src/x")).unwrap(), b"three");

    let (side, id) = choose(&mut kept, None, "y").unwrap();
    let done = kept.restore(side, &id, "y").unwrap();
    assert_eq!(
        done,
        (RestoreOutcome::Restored { bytes: 1 }, Some(Mode::TwoWay))
    );
    until("the restored file in WSL", || {
        fs::read(wsl.join("y")).is_ok_and(|d| d == b"y")
    });
    let again = kept.restore(side, &id, "y").unwrap();
    assert_eq!(again.0, RestoreOutcome::AlreadyThere);

    // What is not an id is refused before it reaches the session.
    let Kept::Daemon(mut client, _) = kept else {
        unreachable!()
    };
    for id in ["src/x", "trash/../../x", "trash/20261214T101500Z-3f2a/../x"] {
        let reply = client
            .request(&Request::Restore {
                session: Some("a".into()),
                side: Side::Windows,
                id: id.into(),
                to: None,
            })
            .unwrap();
        assert_eq!(reply.kind, ReplyKind::InvalidRequest, "{id}: {reply}");
    }
    client.request(&Request::Stop).unwrap();
    served.join();
    assert!(world.log().contains("restored on Windows"));
}

/// More kept versions than a reply holds come in pages, each one once and in order.
#[test]
fn kept_versions_come_in_pages() {
    let version = |i: usize| Preserved {
        side: if i.is_multiple_of(3) {
            Side::Wsl
        } else {
            Side::Windows
        },
        id: PreservedId::parse(&format!(
            "{}/20261214T10{:02}00Z-3f2a/dir/file {}",
            if i.is_multiple_of(2) {
                "trash"
            } else {
                "conflicts"
            },
            i % 7,
            i / 4
        ))
        .unwrap(),
        size: i as u64,
    };
    let mut all: Vec<Preserved> = (0..200).map(version).collect();
    all.sort_by(Preserved::listing_order);
    all.dedup_by(|a, b| a.listing_order(b).is_eq());
    // Down to a budget that no version fits in.
    for budget in [1, 500, 1 << 20] {
        let (mut got, mut pages) = (Vec::<Preserved>::new(), 0);
        loop {
            let (page, more) = kept_page(all.clone(), got.last(), budget);
            pages += 1;
            assert!(!page.is_empty());
            got.extend(page.into_iter().map(|v| Preserved {
                side: v.side,
                id: PreservedId::parse(&v.id).unwrap(),
                size: v.size,
            }));
            if !more {
                break;
            }
        }
        assert_eq!(got, all);
        assert_eq!(pages == 1, budget == 1 << 20, "{budget}: {pages}");
    }
}
