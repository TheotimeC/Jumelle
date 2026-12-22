//! The IPC over real named pipes. Each test uses its own pipe name, so they run in
//! parallel and never meet a real daemon.

use super::conn::{Stream, client_handshake, client_request, read_frame};
use super::protocol::{ClientHello, MAGIC, decode_reply};
use super::windows::{Listener, tests as raw};
use super::*;
use std::{
    io::{Read, Write},
    sync::{Condvar, Mutex, atomic::AtomicU32},
    thread,
};

fn endpoint() -> Endpoint {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    Endpoint::with_suffix(&format!("test-{}-{n}-{nanos}", std::process::id())).unwrap()
}

#[derive(Default)]
struct Shared {
    events: Mutex<Vec<ServerEvent>>,
    /// Handlers of `Status` running at once, and how many to wait for.
    running: Mutex<usize>,
    wake: Condvar,
    rendezvous: usize,
}

#[derive(Clone, Default)]
struct TestHandler(Arc<Shared>);

impl TestHandler {
    fn rendezvous(n: usize) -> Self {
        Self(Arc::new(Shared {
            rendezvous: n,
            ..Shared::default()
        }))
    }

    /// Waits until an event matches, at most 10 s.
    fn wait_event(&self, matches: impl Fn(&ServerEvent) -> bool) -> ServerEvent {
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(e) = self.0.events.lock().unwrap().iter().find(|e| matches(e)) {
                return e.clone();
            }
            assert!(Instant::now() < end, "{:?}", self.0.events.lock().unwrap());
            thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Handler for TestHandler {
    fn handle(&self, request: Request, client: ClientInfo) -> Reply {
        assert_eq!(client.pid, std::process::id());
        match request {
            Request::Status { .. } if self.0.rendezvous > 0 => {
                let mut running = self.0.running.lock().unwrap();
                *running += 1;
                self.0.wake.notify_all();
                let (running, timeout) = self
                    .0
                    .wake
                    .wait_timeout_while(running, Duration::from_secs(10), |r| {
                        *r < self.0.rendezvous
                    })
                    .unwrap();
                drop(running);
                if timeout.timed_out() {
                    Reply::error(ReplyKind::Timeout, "alone")
                } else {
                    Reply::ok("together")
                }
            }
            Request::Flush { .. } => Reply::ok("big").with_body(&"y".repeat(900 << 10)),
            Request::Stop => Reply::ok("stopping"),
            other => Reply::ok(other.name()),
        }
    }

    fn event(&self, event: ServerEvent) {
        self.0.events.lock().unwrap().push(event);
    }
}

struct Running {
    endpoint: Endpoint,
    stop: ShutdownHandle,
    thread: thread::JoinHandle<Result<(), Error>>,
}

impl Running {
    fn start(handler: TestHandler, options: ServerOptions) -> Running {
        let endpoint = endpoint();
        let server = Server::bind(&endpoint, options).unwrap();
        let stop = server.shutdown_handle();
        let thread = thread::spawn(move || server.serve(handler));
        Running {
            endpoint,
            stop,
            thread,
        }
    }

    fn client(&self) -> Client {
        Client::connect(&self.endpoint, ClientOptions::default()).unwrap()
    }

    /// Stops the server and checks `serve` returns promptly and cleanly.
    fn finish(self) {
        self.stop.shutdown();
        join_soon(self.thread).unwrap();
    }
}

fn join_soon<T>(t: thread::JoinHandle<T>) -> T {
    let end = Instant::now() + Duration::from_secs(10);
    while !t.is_finished() {
        assert!(Instant::now() < end, "the thread did not end");
        thread::sleep(Duration::from_millis(10));
    }
    t.join().unwrap()
}

#[test]
fn the_pipe_grants_the_current_user_only_with_a_label_at_its_level() {
    let me = sys::own_identity().unwrap();
    let ep = endpoint();
    let listener = Listener::bind(ep.path(), &me, 4).unwrap();
    let sddl = listener.read_sddl().unwrap();
    // O:<sid>D:P(A;;FA;;;<sid>)S:(ML;;NWNR;;;ME), with the rights possibly spelled out.
    let owner = sddl
        .strip_prefix("O:")
        .and_then(|r| r.split("D:").next())
        .unwrap_or_default();
    assert_eq!(owner, me.user_sid, "{sddl}");
    let dacl = sddl.split("D:").nth(1).unwrap().split("S:").next().unwrap();
    assert!(dacl.starts_with('P'), "protected DACL: {sddl}");
    let aces: Vec<&str> = dacl
        .split('(')
        .skip(1)
        .map(|a| a.trim_end_matches(')'))
        .collect();
    assert_eq!(aces.len(), 1, "{sddl}");
    let fields: Vec<&str> = aces[0].split(';').collect();
    assert_eq!(fields[0], "A", "an allow ACE: {sddl}");
    // (Windows writes the built-in Administrator, account 500, as an alias there.)
    let administrator = me.user_sid.ends_with("-500") && fields[5] == "LA";
    assert!(fields[5] == me.user_sid || administrator, "trustee: {sddl}");
    for foreign in [";WD)", ";AU)", ";BU)", ";SY)", ";BA)", ";AN)", ";AC)"] {
        assert!(!sddl.contains(foreign), "{foreign} in {sddl}");
    }
    // Control flags (the kernel adds `AI`), then exactly the label ACE.
    let sacl = sddl.split("S:").nth(1).unwrap();
    let label = &sacl[sacl.find('(').unwrap_or(sacl.len())..];
    // High when the tests run elevated, as on GitHub's Windows machines.
    let level = if me.integrity >= INTEGRITY_HIGH {
        "HI"
    } else {
        "ME"
    };
    assert_eq!(label, format!("(ML;;NWNR;;;{level})"), "{sddl}");
}

/// The built-in Administrator owns the pipe of its daemon: Windows writes that owner as
/// `LA` in SDDL, and its clients must still recognise the pipe as theirs.
#[test]
fn a_pipe_of_the_built_in_administrator_is_read_with_its_full_sid() {
    let text = raw::read_back("O:LAD:P(A;;GA;;;LA)S:(ML;;NWNR;;;HI)").unwrap();
    let id = sddl_identity(&text).unwrap_or_else(|| panic!("not read: {text}"));
    assert!(
        id.user_sid.starts_with("S-1-5-21-") && id.user_sid.ends_with("-500"),
        "{text}"
    );
    assert_eq!(id.integrity, INTEGRITY_HIGH);
    // Another well-known owner is itself, not the user.
    let text = raw::read_back("O:BAD:(A;;GA;;;WD)").unwrap();
    assert_eq!(sddl_identity(&text).unwrap().user_sid, "S-1-5-32-544");
    // No owner: refused.
    assert!(raw::read_back("D:(A;;GA;;;WD)").is_err());
}

#[test]
fn lower_integrity_processes_of_the_same_user_cannot_open_the_pipe() {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_READ, GENERIC_WRITE};
    let denied =
        |r: std::io::Result<()>| r.unwrap_err().raw_os_error() == Some(ERROR_ACCESS_DENIED as i32);
    let r = Running::start(TestHandler::default(), ServerOptions::default());
    let path = r.endpoint.path();
    // The control: the same steps at the token's own level open it.
    raw::open_impersonating(path, GENERIC_READ | GENERIC_WRITE, false).unwrap();
    // At low integrity, neither read-write nor read-only access is granted.
    assert!(denied(raw::open_impersonating(
        path,
        GENERIC_READ | GENERIC_WRITE,
        true
    )));
    assert!(denied(raw::open_impersonating(path, GENERIC_READ, true)));
    r.finish();

    // Without the explicit label (implicit medium, no-write-up only), a low-integrity
    // process could still open the pipe for reading and hold an instance: the label's
    // `NR` is what refuses it.
    let ep = endpoint();
    let me = sys::own_identity().unwrap();
    let dacl_only = format!("D:P(A;;GA;;;{})", me.user_sid);
    let instance = raw::raw_instance(ep.path(), &dacl_only, true).unwrap();
    assert!(raw::open_impersonating(ep.path(), GENERIC_READ, true).is_ok());
    drop(instance);
}

#[test]
fn the_endpoint_names_the_user() {
    let me = sys::own_identity().unwrap();
    assert!(me.user_sid.starts_with("S-1-5-"), "{}", me.user_sid);
    assert!(me.integrity >= INTEGRITY_MEDIUM);
    let ep = Endpoint::current_user().unwrap();
    assert_eq!(ep.path(), format!(r"\\.\pipe\jumelle-{}", me.user_sid));
}

#[test]
fn a_second_server_or_a_squatter_makes_bind_fail() {
    let r = Running::start(TestHandler::default(), ServerOptions::default());
    let e = Server::bind(&r.endpoint, ServerOptions::default()).unwrap_err();
    assert!(matches!(e, Error::AddrInUse { .. }), "{e:?}");
    assert!(e.to_string().contains("already exists"));
    // The first server is unharmed.
    let mut c = r.client();
    assert_eq!(c.request(&Request::Ping).unwrap().kind, ReplyKind::Ok);
    drop(c);
    r.finish();

    // Another program of this user that took the name first, with a permissive descriptor.
    // (Its owner is spelled out: left out, Windows gives an elevated process's objects to
    // the Administrators group, which is not this user.)
    let ep = endpoint();
    let me = sys::own_identity().unwrap();
    let permissive = format!("O:{}D:(A;;GA;;;WD)", me.user_sid);
    let _squat = raw::raw_instance(ep.path(), &permissive, true).unwrap();
    let e = Server::bind(&ep, ServerOptions::default()).unwrap_err();
    assert!(matches!(e, Error::AddrInUse { .. }), "{e:?}");

    // A squatter whose descriptor keeps this user out (as another user's would): named
    // as such, not taken for a running daemon of this user.
    let ep = endpoint();
    let _squat = raw::raw_instance(ep.path(), "D:P(A;;GA;;;SY)", true).unwrap();
    let e = Server::bind(&ep, ServerOptions::default()).unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e:?}");
    let shown = e.to_string();
    assert!(
        shown.contains("denied") && shown.contains("another program holds the name"),
        "{shown}"
    );
}

#[test]
fn a_client_refuses_pipes_it_cannot_trust() {
    // No daemon.
    let ep = endpoint();
    let e = Client::connect(&ep, ClientOptions::default()).unwrap_err();
    assert!(e.is_no_daemon(), "{e:?}");

    // A pipe that denies this user (only SYSTEM may open it).
    let ep = endpoint();
    let _squat = raw::raw_instance(ep.path(), "D:P(A;;GA;;;SY)", true).unwrap();
    let e = Client::connect(&ep, ClientOptions::default()).unwrap_err();
    assert!(matches!(e, Error::Refused(_)), "{e:?}");

    // A pipe this user created with a low label, as a sandboxed squatter would: the
    // process checks pass (it is this process), the pipe's label does not.
    let ep = endpoint();
    let me = sys::own_identity().unwrap();
    let low = format!("O:{0}D:P(A;;GA;;;{0})S:(ML;;NW;;;LW)", me.user_sid);
    let instance = raw::raw_instance(ep.path(), &low, true).unwrap();
    let squatter = thread::spawn(move || {
        let mut p = raw::accept_raw(instance).unwrap();
        p.set_deadline(Some(Instant::now() + Duration::from_secs(5)));
        let mut got = Vec::new();
        let _ = p.read_to_end(&mut got);
        got
    });
    let e = Client::connect(&ep, ClientOptions::default()).unwrap_err();
    assert!(
        matches!(&e, Error::Squatted { reason, integrity: INTEGRITY_LOW, pid, .. }
            if reason.contains("sandboxed") && *pid == std::process::id()),
        "{e:?}"
    );
    assert!(e.is_squatted() && !e.is_no_daemon());
    assert!(
        squatter.join().unwrap().is_empty(),
        "nothing was sent to it"
    );

    // A pipe of this user that is not a jumelle daemon.
    let ep = endpoint();
    let instance = raw::raw_instance(ep.path(), &super::windows::sddl(&me), true).unwrap();
    let fake = thread::spawn(move || {
        let mut p = raw::accept_raw(instance).unwrap();
        p.set_deadline(Some(Instant::now() + Duration::from_secs(5)));
        let _ = p.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
        // Hold the pipe until the client gives up: closing it at once could discard the
        // answer before the client reads it.
        let _ = p.read_to_end(&mut Vec::new());
    });
    let e = Client::connect(&ep, ClientOptions::default()).unwrap_err();
    assert!(matches!(e, Error::Protocol(_)), "{e:?}");
    fake.join().unwrap();
}

#[test]
fn concurrent_clients_are_served_at_once() {
    const N: usize = 6;
    let r = Running::start(TestHandler::rendezvous(N), ServerOptions::default());
    let clients: Vec<_> = (0..N)
        .map(|_| {
            let ep = r.endpoint.clone();
            thread::spawn(move || {
                let mut c = Client::connect(&ep, ClientOptions::default()).unwrap();
                assert!(c.server().compatible());
                assert_eq!(c.server().pid, std::process::id());
                let reply = c.request(&Request::Status { session: None }).unwrap();
                // More requests on the same connection.
                for _ in 0..5 {
                    assert_eq!(
                        c.request(&Request::SessionList).unwrap().message,
                        "session-list"
                    );
                }
                reply
            })
        })
        .collect();
    for c in clients {
        let reply = join_soon(c);
        assert_eq!(reply.message, "together", "handlers ran concurrently");
    }
    r.finish();
}

#[test]
fn clients_beyond_the_limit_are_told_busy() {
    let handler = TestHandler::default();
    let r = Running::start(
        handler.clone(),
        ServerOptions {
            max_connections: 1,
            ..ServerOptions::default()
        },
    );
    let mut first = r.client();
    let e = Client::connect(&r.endpoint, ClientOptions::default()).unwrap_err();
    assert!(matches!(e, Error::Busy), "{e:?}");
    handler.wait_event(|e| matches!(e, ServerEvent::Busy { .. }));
    assert_eq!(first.request(&Request::Ping).unwrap().kind, ReplyKind::Ok);
    drop(first);
    // The slot comes back once the first client left.
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        match Client::connect(&r.endpoint, ClientOptions::default()) {
            Ok(_) => break,
            Err(Error::Busy) if Instant::now() < end => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("{e:?}"),
        }
    }
    r.finish();
}

/// A connection opened without the client library: handshake done by hand.
fn raw_client(ep: &Endpoint, version: &str) -> sys::Pipe {
    let mut p = raw::open_raw(ep.path()).unwrap();
    p.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let hello = ClientHello {
        protocol: IPC_PROTOCOL,
        version: version.into(),
    };
    p.write_all(MAGIC).unwrap();
    super::conn::write_frame(&mut p, &serde_json::to_vec(&hello).unwrap()).unwrap();
    let mut magic = [0; 8];
    p.read_exact(&mut magic).unwrap();
    assert_eq!(&magic, MAGIC);
    read_frame(&mut p).unwrap();
    p
}

/// True once the server closed `p` (EOF), within 10 s.
fn closed_by_server(p: &mut sys::Pipe) -> bool {
    p.set_deadline(Some(Instant::now() + Duration::from_secs(10)));
    let mut buf = [0; 4096];
    loop {
        match p.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

#[test]
fn an_oversized_frame_is_answered_and_the_connection_closed() {
    let handler = TestHandler::default();
    let r = Running::start(handler.clone(), ServerOptions::default());
    let mut p = raw_client(&r.endpoint, crate::VERSION);
    p.write_all(&((MAX_FRAME as u32) + 1).to_le_bytes())
        .unwrap();
    let reply = decode_reply(&read_frame(&mut p).unwrap()).unwrap();
    assert_eq!(reply.kind, ReplyKind::InvalidRequest);
    // The server waits for the client to close after its last word.
    drop(p);
    handler.wait_event(
        |e| matches!(e, ServerEvent::Failed { error, .. } if error.contains("exceeds")),
    );
    r.finish();
}

#[test]
fn another_version_is_served_ping_and_stop_only() {
    let r = Running::start(TestHandler::default(), ServerOptions::default());
    let mut p = raw_client(&r.endpoint, "0.0.1");
    let deadline = Some(Instant::now() + Duration::from_secs(10));
    let status = client_request(&mut p, &Request::Status { session: None }, deadline).unwrap();
    assert_eq!(status.kind, ReplyKind::VersionMismatch);
    assert!(status.to_string().contains("jumelle daemon stop"));
    let pong = client_request(&mut p, &Request::Ping, deadline).unwrap();
    assert_eq!(pong.body_as::<Pong>().unwrap().pid, std::process::id());
    let stop = client_request(&mut p, &Request::Stop, deadline).unwrap();
    assert!(stop.is_success());
    drop(p);
    join_soon(r.thread).unwrap();
}

#[test]
fn silent_and_idle_clients_are_dropped_without_blocking_others() {
    let handler = TestHandler::default();
    let r = Running::start(
        handler.clone(),
        ServerOptions {
            handshake_timeout: Duration::from_millis(200),
            idle_timeout: Duration::from_millis(300),
            ..ServerOptions::default()
        },
    );
    // Connects and says nothing.
    let mut silent = raw::open_raw(r.endpoint.path()).unwrap();
    // Says hello, then nothing.
    let mut idle = raw_client(&r.endpoint, crate::VERSION);
    // Others are served meanwhile.
    let mut c = r.client();
    assert_eq!(
        c.request(&Request::SessionList).unwrap().kind,
        ReplyKind::Ok
    );
    drop(c);
    assert!(closed_by_server(&mut idle));
    assert!(closed_by_server(&mut silent));
    handler.wait_event(
        |e| matches!(e, ServerEvent::Failed { error, .. } if error.contains("handshake")),
    );
    handler.wait_event(
        |e| matches!(e, ServerEvent::Failed { error, .. } if error.contains("request")),
    );
    r.finish();
}

#[test]
fn a_client_that_stops_reading_cannot_hold_a_thread() {
    let handler = TestHandler::default();
    let r = Running::start(
        handler.clone(),
        ServerOptions {
            write_timeout: Duration::from_millis(300),
            ..ServerOptions::default()
        },
    );
    let mut p = raw_client(&r.endpoint, crate::VERSION);
    let flush = Request::Flush {
        session: None,
        timeout_ms: 0,
    };
    // A reply far larger than the pipe buffer, never read.
    super::conn::write_frame(&mut p, &serde_json::to_vec(&flush).unwrap()).unwrap();
    handler
        .wait_event(|e| matches!(e, ServerEvent::Failed { error, .. } if error.contains("reply")));
    drop(p);
    r.finish();
}

#[test]
fn stop_ends_the_server_after_replying() {
    let r = Running::start(TestHandler::default(), ServerOptions::default());
    let mut idle = r.client();
    let mut c = r.client();
    let reply = c.request(&Request::Stop).unwrap();
    assert_eq!(reply.message, "stopping");
    drop(c);
    join_soon(r.thread).unwrap();
    // Idle connections were closed, and the name is free.
    assert!(matches!(
        idle.request(&Request::Ping),
        Err(Error::Closed | Error::Io(_))
    ));
    let e = Client::connect(&r.endpoint, ClientOptions::default()).unwrap_err();
    assert!(e.is_no_daemon(), "{e:?}");
    // It can be bound again.
    drop(Server::bind(&r.endpoint, ServerOptions::default()).unwrap());
}

#[test]
fn the_shutdown_handle_stops_a_server_with_connected_clients() {
    let r = Running::start(TestHandler::default(), ServerOptions::default());
    let mut idle = r.client();
    let stop = r.stop.clone();
    assert!(!stop.is_shutdown());
    r.finish();
    assert!(stop.is_shutdown());
    assert!(idle.request(&Request::Ping).is_err());
}

#[test]
fn client_timeouts_bound_every_wait() {
    // A server that accepts and answers nothing: connect times out instead of hanging.
    let ep = endpoint();
    let me = sys::own_identity().unwrap();
    let instance = raw::raw_instance(ep.path(), &super::windows::sddl(&me), true).unwrap();
    let mute = thread::spawn(move || {
        let mut p = raw::accept_raw(instance).unwrap();
        p.set_deadline(Some(Instant::now() + Duration::from_secs(5)));
        let mut sink = [0; 64];
        while matches!(p.read(&mut sink), Ok(n) if n > 0) {}
    });
    let options = ClientOptions {
        connect_timeout: Duration::from_millis(200),
        ..ClientOptions::default()
    };
    let started = Instant::now();
    let e = Client::connect(&ep, options).unwrap_err();
    assert!(matches!(e, Error::TimedOut(_)), "{e:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    mute.join().unwrap();
}

#[test]
fn the_client_handshake_reaches_a_real_server() {
    let r = Running::start(TestHandler::default(), ServerOptions::default());
    let mut p = raw::open_raw(r.endpoint.path()).unwrap();
    let hello = client_handshake(&mut p, Some(Instant::now() + Duration::from_secs(5))).unwrap();
    assert_eq!(hello.version, crate::VERSION);
    drop(p);
    r.finish();
}

#[test]
fn clients_that_leave_at_once_do_not_disturb_the_server() {
    let handler = TestHandler::default();
    let r = Running::start(handler.clone(), ServerOptions::default());
    for _ in 0..100 {
        drop(raw::open_raw(r.endpoint.path()).unwrap());
    }
    // The burst may hold every slot for a moment: busy then, never refused.
    let end = Instant::now() + Duration::from_secs(10);
    let mut c = loop {
        match Client::connect(&r.endpoint, ClientOptions::default()) {
            Ok(c) => break c,
            Err(Error::Busy) if Instant::now() < end => thread::sleep(Duration::from_millis(10)),
            Err(e) => {
                let events = handler.0.events.lock().unwrap().clone();
                panic!("{e:?}: {events:?}")
            }
        }
    };
    assert_eq!(
        c.request(&Request::SessionList).unwrap().kind,
        ReplyKind::Ok
    );
    drop(c);
    assert!(!r.thread.is_finished());
    r.finish();
}

#[test]
fn bind_names_a_squatter_that_fails_the_client_checks() {
    // A pipe of this user with a low label, as a sandboxed process would create it.
    let ep = endpoint();
    let me = sys::own_identity().unwrap();
    let low = format!("O:{0}D:P(A;;GA;;;{0})S:(ML;;NW;;;LW)", me.user_sid);
    let instance = raw::raw_instance(ep.path(), &low, true).unwrap();
    let squatter = thread::spawn(move || {
        let mut p = raw::accept_raw(instance).unwrap();
        p.set_deadline(Some(Instant::now() + Duration::from_secs(5)));
        let mut got = Vec::new();
        let _ = p.read_to_end(&mut got);
        got
    });
    let e = Server::bind(&ep, ServerOptions::default()).unwrap_err();
    match &e {
        Error::Squatted {
            pid,
            integrity,
            reason,
            ..
        } => {
            assert_eq!(*pid, std::process::id());
            assert_eq!(*integrity, INTEGRITY_LOW);
            assert!(reason.contains("sandboxed"), "{reason}");
        }
        other => panic!("expected Squatted, got {other:?}"),
    }
    let shown = e.to_string();
    assert!(
        shown.contains(&format!("pid {}", std::process::id())) && shown.contains("0x1000"),
        "{shown}"
    );
    assert!(
        join_soon(squatter).is_empty(),
        "nothing was sent to the squatter"
    );
}

#[test]
fn a_full_instance_limit_turns_clients_away_without_stopping_the_listener() {
    let me = sys::own_identity().unwrap();
    let ep = endpoint();
    // Room for one connection and the listening instance.
    let mut listener = Listener::bind(ep.path(), &me, 2).unwrap();
    let shutdown = Arc::new(sys::Signal::new().unwrap());
    let failures = Arc::new(Mutex::new(Vec::<String>::new()));
    let accepting = {
        let (shutdown, failures) = (shutdown.clone(), failures.clone());
        thread::spawn(move || {
            let mut first = Some(
                listener
                    .accept(&shutdown, &mut |e| panic!("{e}"))
                    .unwrap()
                    .unwrap(),
            );
            // The next client fills the limit: its replacement cannot be created. After
            // the first failure the first connection ends, freeing an instance.
            let mut report = |e: &std::io::Error| {
                failures.lock().unwrap().push(e.to_string());
                first.take();
            };
            listener.accept(&shutdown, &mut report).map(|p| p.is_some())
        })
    };
    let deadline = || Some(Instant::now() + Duration::from_secs(5));
    let (_held, _, _) = sys::connect(ep.path(), deadline()).unwrap();
    // Connect until a client is accepted: the first attempt(s) are turned away, then the
    // same listener serves.
    let end = Instant::now() + Duration::from_secs(10);
    let mut clients = Vec::new();
    while !accepting.is_finished() {
        assert!(Instant::now() < end, "accept never returned");
        if let Ok((p, _, _)) = sys::connect(ep.path(), deadline()) {
            clients.push(p);
        }
        thread::sleep(Duration::from_millis(50));
    }
    let second = join_soon(accepting);
    assert!(matches!(second, Ok(true)), "{second:?}");
    let failures = failures.lock().unwrap();
    assert!(!failures.is_empty() && failures.len() < 64, "{failures:?}");
}

/// A handler whose `event` panics: logging must not stop the server.
struct PanickyEvents;

impl Handler for PanickyEvents {
    fn handle(&self, request: Request, _client: ClientInfo) -> Reply {
        Reply::ok(request.name())
    }
    fn event(&self, _event: ServerEvent) {
        panic!("the log is broken");
    }
}

#[test]
fn a_panicking_event_handler_does_not_stop_the_server() {
    let ep = endpoint();
    let server = Server::bind(
        &ep,
        ServerOptions {
            max_connections: 1,
            ..ServerOptions::default()
        },
    )
    .unwrap();
    let stop = server.shutdown_handle();
    let serving = thread::spawn(move || server.serve(PanickyEvents));
    let mut first = Client::connect(&ep, ClientOptions::default()).unwrap();
    // Busy is reported from the accept loop: its `event` panics there.
    for _ in 0..3 {
        let e = Client::connect(&ep, ClientOptions::default()).unwrap_err();
        assert!(matches!(e, Error::Busy), "{e:?}");
    }
    assert_eq!(first.request(&Request::Ping).unwrap().kind, ReplyKind::Ok);
    drop(first);
    // The slot is given back and the server still accepts.
    let end = Instant::now() + Duration::from_secs(10);
    let mut c = loop {
        match Client::connect(&ep, ClientOptions::default()) {
            Ok(c) => break c,
            Err(Error::Busy) if Instant::now() < end => thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("{e:?}"),
        }
    };
    assert_eq!(
        c.request(&Request::SessionList).unwrap().message,
        "session-list"
    );
    drop(c);
    assert!(!serving.is_finished());
    stop.shutdown();
    join_soon(serving).unwrap();
}
