//! The IPC protocol over in-memory streams: runs on every platform.

use super::conn::{
    Ended, FrameError, MemStream, client_bytes, client_handshake, client_request, read_frame,
    serve, server_bytes,
};
use super::protocol::{ClientHello, MAGIC, decode_reply};
use super::*;
use std::sync::Mutex;

#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<Request>>,
    events: Mutex<Vec<ServerEvent>>,
}

impl Handler for Recorder {
    fn handle(&self, request: Request, client: ClientInfo) -> Reply {
        assert_eq!(client.pid, 42);
        assert_eq!(client.user_sid, "S-1-5-21-1");
        self.seen.lock().unwrap().push(request.clone());
        match request {
            Request::Approve { lot: 13, .. } => panic!("handler bug"),
            Request::Approve { lot: 14, .. } => Reply::ok("huge").with_body(&"x".repeat(MAX_FRAME)),
            Request::Stop => Reply::ok("stopping"),
            Request::Status {
                session: Some(ref s),
            } if s == "refuse-stop" => Reply::ok("status"),
            other => Reply::pending(format!("{} done", other.name())),
        }
    }
    fn event(&self, event: ServerEvent) {
        self.events.lock().unwrap().push(event);
    }
}

fn ours() -> ClientHello {
    ClientHello::ours()
}

/// Serves `input` as client bytes; returns how it ended and the replies after the
/// server's hello.
fn run(handler: &Recorder, input: Vec<u8>) -> (Result<Ended, Error>, Vec<Reply>) {
    let mut s = MemStream::new(input);
    let ended = serve(&mut s, handler, 42, "S-1-5-21-1", &ServerOptions::default());
    let mut out = MemStream::new(s.output);
    let hello = client_handshake(&mut out, None).expect("server hello");
    assert_eq!(hello.version, crate::VERSION);
    let mut replies = Vec::new();
    loop {
        match read_frame(&mut out) {
            Ok(f) => replies.push(decode_reply(&f).expect("reply decodes")),
            Err(FrameError::Closed) => break,
            Err(e) => panic!("{e:?}"),
        }
    }
    (ended, replies)
}

fn frame(body: &[u8]) -> Vec<u8> {
    let mut v = (body.len() as u32).to_le_bytes().to_vec();
    v.extend_from_slice(body);
    v
}

#[test]
fn requests_reach_the_handler_and_ping_does_not() {
    let h = Recorder::default();
    let requests = vec![
        Request::Ping,
        Request::Status { session: None },
        Request::SetMode {
            session: Some("w".into()),
            mode: Mode::Paused,
        },
    ];
    let (ended, replies) = run(&h, client_bytes(&ours(), &requests));
    assert_eq!(ended.unwrap(), Ended::Closed);
    assert_eq!(replies.len(), 3);
    let pong: Pong = replies[0].body_as().unwrap();
    assert_eq!(pong.version, crate::VERSION);
    assert_eq!(pong.protocol, IPC_PROTOCOL);
    assert_eq!(replies[1].kind, ReplyKind::Pending);
    assert_eq!(replies[1].exit, ExitClass::Pending);
    assert_eq!(*h.seen.lock().unwrap(), requests[1..]);
}

#[test]
fn an_accepted_stop_ends_the_connection_and_a_refused_one_does_not() {
    let h = Recorder::default();
    let (ended, replies) = run(
        &h,
        client_bytes(&ours(), &[Request::Stop, Request::SessionList]),
    );
    assert_eq!(ended.unwrap(), Ended::Stop);
    assert_eq!(replies.len(), 1, "nothing is read after an accepted stop");

    struct NoStop;
    impl Handler for NoStop {
        fn handle(&self, _: Request, _: ClientInfo) -> Reply {
            Reply::error(ReplyKind::SessionBusy, "a flush is running")
        }
    }
    let mut s = MemStream::new(client_bytes(&ours(), &[Request::Stop, Request::Stop]));
    let ended = serve(&mut s, &NoStop, 1, "S", &ServerOptions::default());
    assert_eq!(ended.unwrap(), Ended::Closed);
}

#[test]
fn another_version_gets_only_ping_and_stop() {
    let h = Recorder::default();
    let old = ClientHello {
        protocol: IPC_PROTOCOL,
        version: "0.0.1".into(),
    };
    let (ended, replies) = run(
        &h,
        client_bytes(
            &old,
            &[
                Request::Status { session: None },
                Request::Ping,
                Request::Stop,
            ],
        ),
    );
    assert_eq!(ended.unwrap(), Ended::Stop);
    assert_eq!(replies[0].kind, ReplyKind::VersionMismatch);
    assert_eq!(replies[0].exit, ExitClass::Failure);
    assert!(
        replies[0].message.contains("jumelle daemon stop"),
        "{}",
        replies[0]
    );
    assert!(replies[0].message.contains("0.0.1"));
    assert_eq!(replies[1].kind, ReplyKind::Ok);
    assert_eq!(*h.seen.lock().unwrap(), vec![Request::Stop]);

    // Another protocol number with the same version string is just as foreign.
    let h = Recorder::default();
    let newer = ClientHello {
        protocol: IPC_PROTOCOL + 1,
        version: crate::VERSION.into(),
    };
    let (_, replies) = run(&h, client_bytes(&newer, &[Request::SessionList]));
    assert_eq!(replies[0].kind, ReplyKind::VersionMismatch);
    assert!(h.seen.lock().unwrap().is_empty());
}

#[test]
fn unknown_malformed_and_out_of_bounds_requests_are_answered_not_handled() {
    let h = Recorder::default();
    let mut input = client_bytes(&ours(), &[]);
    input.extend(frame(br#"{"request":"rewind","to":"\u001b[2J"}"#));
    input.extend(frame(br#"{"request":"approve","lot":-1}"#));
    input.extend(frame(b"\xff not json"));
    input.extend(frame(
        &serde_json::to_vec(&Request::Flush {
            session: None,
            timeout_ms: u64::MAX,
        })
        .unwrap(),
    ));
    input.extend(frame(&serde_json::to_vec(&Request::SessionList).unwrap()));
    let (ended, replies) = run(&h, input);
    assert_eq!(ended.unwrap(), Ended::Closed);
    let kinds: Vec<_> = replies.iter().map(|r| r.kind).collect();
    assert_eq!(
        kinds,
        [
            ReplyKind::Unsupported,
            ReplyKind::InvalidRequest,
            ReplyKind::InvalidRequest,
            ReplyKind::InvalidRequest,
            ReplyKind::Pending,
        ]
    );
    assert!(replies[0].message.contains("rewind"));
    for r in &replies {
        assert!(!r.message.chars().any(char::is_control), "{:?}", r.message);
    }
    assert_eq!(*h.seen.lock().unwrap(), vec![Request::SessionList]);
}

#[test]
fn an_oversized_frame_is_refused_before_allocation() {
    let h = Recorder::default();
    let mut input = client_bytes(&ours(), &[]);
    input.extend_from_slice(&u32::MAX.to_le_bytes());
    let (ended, replies) = run(&h, input);
    assert!(matches!(ended, Err(Error::Protocol(_))), "{ended:?}");
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].kind, ReplyKind::InvalidRequest);

    // Exactly the cap is a frame (here not JSON), one more byte is not.
    let mut input = client_bytes(&ours(), &[]);
    input.extend(frame(&vec![b' '; MAX_FRAME]));
    let (ended, replies) = run(&h, input);
    assert_eq!(ended.unwrap(), Ended::Closed);
    assert_eq!(replies[0].kind, ReplyKind::InvalidRequest);
}

#[test]
fn a_bad_handshake_ends_the_connection() {
    let h = Recorder::default();
    for input in [
        b"GET / HTTP/1.1\r\n\r\n".to_vec(),
        MAGIC.to_vec(),
        [&MAGIC[..], &frame(b"{}")].concat(),
        [
            &MAGIC[..],
            &frame(br#"{"protocol":1,"version":"\u001b[31m"}"#),
        ]
        .concat(),
        [&MAGIC[..], &u32::MAX.to_le_bytes()].concat(),
        Vec::new(),
    ] {
        let mut s = MemStream::new(input.clone());
        let ended = serve(&mut s, &h, 42, "S-1-5-21-1", &ServerOptions::default());
        assert!(ended.is_err(), "{input:?}: {ended:?}");
    }
    assert!(h.seen.lock().unwrap().is_empty());
}

#[test]
fn a_panicking_handler_and_a_huge_reply_become_internal_errors() {
    let h = Recorder::default();
    let approve = |lot| Request::Approve { session: None, lot };
    let (ended, replies) = run(
        &h,
        client_bytes(&ours(), &[approve(13), approve(14), Request::SessionList]),
    );
    assert_eq!(ended.unwrap(), Ended::Closed);
    assert_eq!(replies[0].kind, ReplyKind::Internal);
    assert_eq!(replies[1].kind, ReplyKind::Internal);
    assert!(replies[1].message.contains("exceeds"));
    assert_eq!(
        replies[2].kind,
        ReplyKind::Pending,
        "the connection goes on"
    );
    assert!(matches!(
        h.events.lock().unwrap()[..],
        [ServerEvent::HandlerPanicked {
            request: "approve",
            ..
        }]
    ));
}

#[test]
fn the_client_reads_the_handshake_and_replies() {
    let reply = Reply::ok("flushed").with_body(&serde_json::json!({"published": 3}));
    let mut s = MemStream::new(server_bytes(crate::VERSION, std::slice::from_ref(&reply)));
    let hello = client_handshake(&mut s, None).unwrap();
    assert_eq!(hello.protocol, IPC_PROTOCOL);
    let got = client_request(&mut s, &Request::SessionList, None).unwrap();
    assert_eq!(got, reply);
    // The client sent its magic, hello, then the request.
    let mut sent = MemStream::new(std::mem::take(&mut s.output));
    let mut magic = [0; 8];
    std::io::Read::read_exact(&mut sent, &mut magic).unwrap();
    assert_eq!(&magic, MAGIC);
    let hello: ClientHello = serde_json::from_slice(&read_frame(&mut sent).unwrap()).unwrap();
    assert_eq!(hello, ours());
    // The server closed after its replies.
    assert!(matches!(
        client_request(&mut s, &Request::Ping, None),
        Err(Error::Closed)
    ));
}

#[test]
fn the_client_refuses_a_bad_server_handshake() {
    let busy = [
        &MAGIC[..],
        &frame(br#"{"protocol":1,"version":"0.3.0","busy":true}"#),
    ]
    .concat();
    type Expect = fn(&Error) -> bool;
    let cases: Vec<(Vec<u8>, Expect)> = vec![
        (Vec::new(), |e| matches!(e, Error::Closed)),
        (busy, |e| matches!(e, Error::Busy)),
        (b"HTTP/1.1 400 Bad".to_vec(), |e| {
            matches!(e, Error::Protocol(_))
        }),
        ([&MAGIC[..], &u32::MAX.to_le_bytes()].concat(), |e| {
            matches!(e, Error::Protocol(_))
        }),
        ([&MAGIC[..], &frame(b"[]")].concat(), |e| {
            matches!(e, Error::Protocol(_))
        }),
        (
            [&MAGIC[..], &frame(br#"{"protocol":1,"version":""}"#)].concat(),
            |e| matches!(e, Error::Protocol(_)),
        ),
        (MAGIC[..5].to_vec(), |e| matches!(e, Error::Closed)),
    ];
    for (input, expected) in cases {
        let e = client_handshake(&mut MemStream::new(input.clone()), None).unwrap_err();
        assert!(expected(&e), "{input:?}: {e:?}");
        assert!(!e.to_string().chars().any(char::is_control));
    }
    // A malformed reply.
    let mut s = MemStream::new([server_bytes("0.3.0", &[]), frame(b"{\"exit\":9}")].concat());
    client_handshake(&mut s, None).unwrap();
    assert!(matches!(
        client_request(&mut s, &Request::Ping, None),
        Err(Error::Protocol(_))
    ));
}

#[test]
fn version_skew_is_refused_unless_allowed() {
    let other = ServerInfo {
        pid: 1,
        version: "9.9.9".into(),
        protocol: IPC_PROTOCOL,
    };
    let e = check_compatible(&other, false).unwrap_err();
    assert!(matches!(e, Error::Incompatible { .. }));
    let text = e.to_string();
    assert!(
        text.contains("9.9.9") && text.contains("jumelle daemon stop"),
        "{text}"
    );
    assert!(check_compatible(&other, true).is_ok());
    let same = ServerInfo {
        version: crate::VERSION.into(),
        ..other
    };
    assert!(same.compatible());
    assert!(check_compatible(&same, false).is_ok());
}

#[test]
fn peers_must_be_the_same_user_at_no_lower_integrity() {
    let me = Identity {
        user_sid: "S-1-5-21-100-200-300-1001".into(),
        integrity: INTEGRITY_MEDIUM,
    };
    let other_user = Identity {
        user_sid: "S-1-5-21-100-200-300-1002".into(),
        ..me.clone()
    };
    let sandboxed = Identity {
        integrity: INTEGRITY_LOW,
        ..me.clone()
    };
    let elevated = Identity {
        integrity: INTEGRITY_HIGH,
        ..me.clone()
    };
    assert_eq!(check_peer(&me, &me, Role::Server), Ok(()));
    let e = check_peer(&me, &other_user, Role::Server).unwrap_err();
    assert!(e.contains("1002") && e.contains("another user"), "{e}");
    assert!(check_peer(&me, &other_user, Role::Client).is_err());
    let e = check_peer(&me, &sandboxed, Role::Server).unwrap_err();
    assert!(e.contains("sandboxed"), "{e}");
    assert!(check_peer(&me, &sandboxed, Role::Client).is_err());
    // An elevated daemon serves an ordinary CLI, and an elevated CLI talks to an
    // ordinary daemon.
    assert_eq!(check_peer(&me, &elevated, Role::Server), Ok(()));
    assert_eq!(check_peer(&elevated, &me, Role::Server), Ok(()));
    assert_eq!(check_peer(&elevated, &me, Role::Pipe), Ok(()));
    // But an elevated daemon refuses an ordinary client: requests do not cross the
    // elevation boundary.
    let e = check_peer(&elevated, &me, Role::Client).unwrap_err();
    assert!(e.contains("elevated"), "{e}");
    assert_eq!(check_peer(&me, &elevated, Role::Client), Ok(()));
    // The pipe object: owner and label.
    assert!(check_peer(&me, &other_user, Role::Pipe).is_err());
    assert!(check_peer(&me, &sandboxed, Role::Pipe).is_err());
    // The floor never exceeds the checker's own level.
    assert_eq!(check_peer(&sandboxed, &sandboxed, Role::Server), Ok(()));
    // A hostile SID string is escaped in the message.
    let weird = Identity {
        user_sid: "S-1\x1b[2J".into(),
        ..me.clone()
    };
    let e = check_peer(&me, &weird, Role::Server).unwrap_err();
    assert!(!e.chars().any(char::is_control));
}

#[test]
fn endpoint_suffixes_are_restricted() {
    for bad in ["", "a/b", r"a\b", "a b", "é", &"x".repeat(65)] {
        let e = Endpoint::with_suffix(bad);
        if cfg!(windows) {
            assert!(e.is_err(), "{bad:?}");
        }
    }
}

#[test]
fn no_daemon_is_recognised() {
    assert!(
        Error::NoDaemon {
            endpoint: "x".into()
        }
        .is_no_daemon()
    );
    assert!(Error::Unsupported.is_no_daemon());
    assert!(!Error::Busy.is_no_daemon());
    assert!(!Error::Refused("x".into()).is_no_daemon());
    if cfg!(not(windows)) {
        assert!(
            connect(ClientOptions::default())
                .unwrap_err()
                .is_no_daemon()
        );
        assert!(matches!(Endpoint::current_user(), Err(Error::Unsupported)));
    }
}

#[test]
fn every_truncation_of_a_client_stream_is_handled() {
    let h = Recorder::default();
    let stream = client_bytes(
        &ours(),
        &[
            Request::Status { session: None },
            Request::Resolve {
                session: Some("w".into()),
                path: "a/b".into(),
                keep: Keep::Alpha,
            },
        ],
    );
    for len in 0..stream.len() {
        let mut s = MemStream::new(stream[..len].to_vec());
        let _ = serve(&mut s, &h, 42, "S-1-5-21-1", &ServerOptions::default());
    }
    let replies = server_bytes(crate::VERSION, &[Reply::ok("a"), Reply::pending("b")]);
    for len in 0..replies.len() {
        let mut s = MemStream::new(replies[..len].to_vec());
        if client_handshake(&mut s, None).is_ok() {
            let _ = client_request(&mut s, &Request::Ping, None);
        }
    }
}

#[test]
fn the_pipe_owner_and_label_are_read_from_sddl() {
    let sid = "S-1-5-21-1-2-3-1001";
    let id = |sddl: &str| sddl_identity(sddl).map(|i| (i.user_sid, i.integrity));
    let ours = format!("O:{sid}D:P(A;;FA;;;{sid})S:AI(ML;;NWNR;;;ME)");
    assert_eq!(id(&ours), Some((sid.to_owned(), INTEGRITY_MEDIUM)));
    assert_eq!(
        id(&format!("O:{sid}D:P(A;;FA;;;{sid})S:(ML;;NWNR;;;HI)")),
        Some((sid.to_owned(), INTEGRITY_HIGH))
    );
    assert_eq!(
        id(&format!(
            "O:{sid}G:{sid}D:(A;;GA;;;WD)S:(ML;;NW;;;S-1-16-4096)"
        )),
        Some((sid.to_owned(), INTEGRITY_LOW))
    );
    // No label: the implicit medium level.
    assert_eq!(
        id(&format!("O:{sid}D:(A;;GA;;;WD)")),
        Some((sid.to_owned(), INTEGRITY_MEDIUM))
    );
    for bad in [
        String::new(),
        "D:(A;;GA;;;WD)".to_owned(),
        // An alias owner (Administrators), not a SID.
        "O:BAD:(A;;GA;;;WD)".to_owned(),
        format!("O:{sid}O:{sid}"),
        // Two labels, an unknown alias, a malformed label.
        format!("O:{sid}S:(ML;;NW;;;LW)(ML;;NW;;;HI)"),
        format!("O:{sid}S:(ML;;NW;;;XX)"),
        format!("O:{sid}S:(ML;;NW;;HI)"),
        // Unbalanced.
        format!("O:{sid}S:(ML;;NW;;;HI"),
        format!("O:{sid}D:(A;;GA;;;WD))"),
    ] {
        assert_eq!(id(&bad), None, "{bad}");
    }
    // A label smuggled inside a conditional or resource-attribute ACE is not a label.
    let low = format!(
        "O:{sid}D:(XA;;FA;;;WD;(@User.x == \"S:(ML;;NW;;;HI)\"))S:(ML;;NW;;;LW)(RA;;;;;WD;(\"n\",TS,0,\"(ML;;;;;SI)\"))"
    );
    assert_eq!(id(&low), Some((sid.to_owned(), INTEGRITY_LOW)), "{low}");
}

#[test]
fn inherit_only_labels_do_not_label_the_pipe() {
    let sid = "S-1-5-21-1-2-3-1001";
    let id = |sddl: &str| sddl_identity(sddl).map(|i| (i.user_sid, i.integrity));
    // A high inherit-only label next to the object's own low label: the object is low.
    assert_eq!(
        id(&format!("O:{sid}S:(ML;OICIIO;NW;;;HI)(ML;;NW;;;LW)")),
        Some((sid.to_owned(), INTEGRITY_LOW))
    );
    // Only inherit-only labels: refused rather than read as the implicit medium level.
    assert_eq!(id(&format!("O:{sid}S:(ML;CIIO;NW;;;SI)")), None);
    assert_eq!(id(&format!("O:{sid}S:(ML;CIIO;NW;;;LW)")), None);
    // `IO` must be a whole flag, and the flags well-formed.
    assert_eq!(
        id(&format!("O:{sid}S:(ML;OI;NW;;;HI)")),
        Some((sid.to_owned(), INTEGRITY_HIGH))
    );
    assert_eq!(id(&format!("O:{sid}S:(ML;CIO;NW;;;HI)")), None);
}

#[test]
fn a_squatted_pipe_is_neither_a_daemon_nor_no_daemon() {
    let e = Error::Squatted {
        endpoint: r"\.\pipe\jumelle-S-1-5-21-1".into(),
        pid: 42,
        integrity: INTEGRITY_LOW,
        reason: "the jumelle pipe is at integrity level 0x1000\u{1b}[2J".into(),
    };
    assert!(e.is_squatted() && !e.is_no_daemon());
    let shown = e.to_string();
    assert!(
        shown.contains("pid 42") && shown.contains("0x1000"),
        "{shown}"
    );
    assert!(!shown.chars().any(char::is_control), "{shown:?}");
    assert!(!Error::Refused("x".into()).is_squatted());
}
