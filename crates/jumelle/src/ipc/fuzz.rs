//! Entry points for `crate::fuzzing::ipc_decode`.

pub(crate) use super::conn::MemStream;
use super::conn::{client_bytes, server_bytes};
use super::protocol::ClientHello;
use super::{Error, Handler, Keep, Mode, Reply, ReplyKind, Request, ServerOptions};

/// Answers every request with a reply that echoes it.
pub struct Echo;

impl Handler for Echo {
    fn handle(&self, request: Request, _: super::ClientInfo) -> Reply {
        Reply::pending(request.name()).with_body(&request)
    }
}

pub fn decode_request(frame: &[u8]) -> Result<Request, String> {
    super::protocol::decode_request(frame).map_err(|e| format!("{e:?}"))
}

pub fn decode_reply(frame: &[u8]) -> Result<Reply, String> {
    super::protocol::decode_reply(frame)
}

/// Serves `s` as one verified client.
pub fn serve<H: Handler>(
    s: &mut MemStream,
    handler: &H,
    pid: u32,
    user_sid: &str,
    options: &ServerOptions,
) -> Result<(), Error> {
    super::conn::serve(s, handler, pid, user_sid, options).map(drop)
}

pub fn client_handshake(
    s: &mut MemStream,
    deadline: Option<std::time::Instant>,
) -> Result<(), Error> {
    super::conn::client_handshake(s, deadline).map(drop)
}

pub fn client_request(
    s: &mut MemStream,
    request: &Request,
    deadline: Option<std::time::Instant>,
) -> Result<Reply, Error> {
    super::conn::client_request(s, request, deadline)
}

pub fn sample_client() -> Vec<u8> {
    let s = Some("work".to_owned());
    client_bytes(
        &ClientHello::ours(),
        &[
            Request::Ping,
            Request::Status { session: None },
            Request::Flush {
                session: s.clone(),
                timeout_ms: 1500,
            },
            Request::Checkpoint {
                session: None,
                timeout_ms: 0,
            },
            Request::PullNow {
                session: s.clone(),
                timeout_ms: 10,
            },
            Request::SetMode {
                session: s.clone(),
                mode: Mode::PushOnly,
            },
            Request::SessionAdd {
                name: "work".into(),
                config_path: r"C:\work\jumelle.toml".into(),
            },
            Request::SessionRemove { name: "old".into() },
            Request::SessionList,
            Request::TakeOver {
                session: "work".into(),
            },
            Request::Resolve {
                session: s.clone(),
                path: "src/main.rs".into(),
                keep: Keep::Alpha,
            },
            Request::Approve {
                session: s.clone(),
                lot: 7,
            },
            Request::Kept {
                session: s.clone(),
                side: None,
                path: Some("src".into()),
                after: None,
            },
            Request::Restore {
                session: s,
                side: crate::Side::Wsl,
                id: "trash/20261214T153012Z-3fa9/src/main.rs".into(),
                to: Some("src/old.rs".into()),
            },
            Request::Stop,
        ],
    )
}

pub fn sample_server() -> Vec<u8> {
    server_bytes(
        crate::VERSION,
        &[
            Reply::ok("the jumelle daemon is running").with_body(&serde_json::json!({
                "pid": 4242, "version": crate::VERSION, "protocol": 1
            })),
            Reply::pending("2 paths wait").with_body(&serde_json::json!([
                {"name": "work", "state": "pending", "blocked": ["a/b", "c"]}
            ])),
            Reply::error(ReplyKind::SessionBusy, "owned by `jumelle run` (pid 7)"),
        ],
    )
}
