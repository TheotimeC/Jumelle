//! Messages of the daemon IPC and their encoding (ADR 0019).
//!
//! ```text
//! stream  = MAGIC frame*            (each direction)
//! frame   = u32 length (little endian, at most MAX_FRAME) | JSON document
//! ```
//!
//! The first frame each way is a hello ([`ClientHello`], [`ServerHello`]); then the client
//! sends one [`Request`] at a time and reads one [`Reply`] for each. The magic, both
//! hellos, [`Request::Ping`] and [`Request::Stop`] are frozen across protocol versions, so
//! a newer CLI can always reach, identify and stop an older daemon.
//!
//! JSON, not postcard: requests and replies are few and small, a frame can be read in a
//! debugger or a log, and serde's JSON decoding ignores unknown fields, which makes
//! additions (a field, a reply kind) compatible in both directions. Unknown request names
//! are recognised and answered with [`ReplyKind::Unsupported`].

use crate::{Side, printable};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Sent first by both sides, before any frame. The last byte is the version of the
/// framing itself, which never changes within IPC protocol 1.
pub(crate) const MAGIC: &[u8; 8] = b"JUMLIPC1";

/// Version of the request and reply set. Bumped only for an incompatible change; additions
/// (a request, a field, a reply kind) keep it.
pub const IPC_PROTOCOL: u32 = 1;

/// Largest frame either side accepts, in bytes. A longer length prefix ends the connection
/// before anything is allocated.
pub const MAX_FRAME: usize = 1 << 20;

/// Longest session name a request may carry, in bytes.
pub const MAX_SESSION_NAME: usize = 255;
/// Longest relative path a request may carry, in bytes (the paths Jumelle syncs are
/// bounded to 4 KiB).
pub const MAX_REQUEST_PATH: usize = 4096;
/// Longest configuration file path a request may carry, in bytes.
pub const MAX_CONFIG_PATH: usize = 32 << 10;
/// Longest wait a request may ask for: one day. Longer values are refused, so a handler
/// can add the timeout to an `Instant` without overflow.
pub const MAX_TIMEOUT_MS: u64 = 24 * 60 * 60 * 1000;
/// Default wait of `Flush`, `Checkpoint` and `PullNow` when a request omits it (the CLI's
/// `--timeout` default, SPEC §12.1).
pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
/// Longest version string a hello may carry.
const MAX_VERSION: usize = 64;
/// Longest id of a kept version: its path, after the names of its store and batch.
const MAX_KEPT_ID: usize = MAX_REQUEST_PATH + 64;

/// The first frame a client sends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ClientHello {
    pub protocol: u32,
    pub version: String,
}

/// The first frame the server sends, right after it verified the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ServerHello {
    pub protocol: u32,
    pub version: String,
    /// The daemon serves as many clients as it is configured to; this one is told so and
    /// disconnected.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub busy: bool,
}

impl ClientHello {
    pub(crate) fn ours() -> Self {
        Self {
            protocol: IPC_PROTOCOL,
            version: crate::VERSION.to_owned(),
        }
    }
}

/// True if a hello's version string is acceptable: short, printable ASCII.
pub(crate) fn valid_version(v: &str) -> bool {
    !v.is_empty() && v.len() <= MAX_VERSION && v.bytes().all(|b| b.is_ascii_graphic())
}

/// Synchronisation mode of a session (`jumelle mode`, SPEC §12.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    TwoWay,
    PushOnly,
    PullOnly,
    Paused,
}

/// Which side's version `jumelle resolve <path> --keep` keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Keep {
    /// The Windows version.
    Alpha,
    /// The WSL version.
    Beta,
}

/// A kept version: the same id can exist on both sides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptKey {
    pub side: Side,
    pub id: String,
}

/// A request from a CLI process to the daemon. New variants and fields may be added
/// within [`IPC_PROTOCOL`]; an older daemon answers an unknown request with
/// [`ReplyKind::Unsupported`].
///
/// `session: None` means "the only session" (the handler refuses when there are several).
/// Strings are checked only for length and control characters by [`Request::validate`];
/// the handler parses paths with `jumelle-path` and looks names up in its registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "kebab-case")]
pub enum Request {
    /// Liveness. Answered by the IPC server itself (body: [`Pong`]), also across versions.
    Ping,
    /// The status of one session or all (body: opaque JSON chosen by the handler, e.g. the
    /// `status.json` documents).
    Status {
        #[serde(default)]
        session: Option<String>,
    },
    /// Run a full round now in the session's mode, waiting at most `timeout_ms`.
    Flush {
        #[serde(default)]
        session: Option<String>,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
    },
    /// A full round in both directions now, whatever the mode (SPEC §4.1).
    Checkpoint {
        #[serde(default)]
        session: Option<String>,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
    },
    /// Bring the Windows side's changes to WSL now (alpha → beta, SPEC §4.1).
    PullNow {
        #[serde(default)]
        session: Option<String>,
        #[serde(default = "default_timeout")]
        timeout_ms: u64,
    },
    SetMode {
        #[serde(default)]
        session: Option<String>,
        mode: Mode,
    },
    /// Host a session described by a configuration file (absolute path, UTF-8).
    SessionAdd {
        name: String,
        config_path: String,
    },
    SessionRemove {
        name: String,
    },
    /// Body: opaque JSON list chosen by the handler.
    SessionList,
    /// A foreground `jumelle run --take-over` asks the daemon to release the session (and
    /// its lock).
    TakeOver {
        session: String,
    },
    /// Settle a frozen conflict (ADR 0017). `path` is relative to the roots, as listed.
    Resolve {
        #[serde(default)]
        session: Option<String>,
        path: String,
        keep: Keep,
    },
    /// Approve the held lot of the mass-change guard (ADR 0017, ADR 0021).
    Approve {
        #[serde(default)]
        session: Option<String>,
        lot: u64,
    },
    /// The versions kept in the trash and conflicts stores (ADR 0026), in listing order.
    /// One reply holds as many as fit; `after` is the last one of the previous reply.
    Kept {
        #[serde(default)]
        session: Option<String>,
        /// Only this side's.
        #[serde(default)]
        side: Option<Side>,
        /// Only those of this path, or below it.
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        after: Option<KeptKey>,
    },
    /// Copy a kept version back into its side's folder, replacing nothing (ADR 0026).
    Restore {
        #[serde(default)]
        session: Option<String>,
        side: Side,
        /// `<store>/<batch>/<path>`, as [`Request::Kept`] gives it.
        id: String,
        /// Where to, inside the same folder; its original path without it.
        #[serde(default)]
        to: Option<String>,
    },
    /// Stop the daemon: the handler flushes and releases its sessions; a reply other than
    /// a failure makes the server stop accepting and return once its connections end.
    /// The server waits for the client to close after that reply (at most its write
    /// timeout), so a client should drop its connection once it has read it.
    Stop,
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_MS
}

impl Request {
    /// The wire name of the request (`"pull-now"`).
    pub fn name(&self) -> &'static str {
        match self {
            Request::Ping => "ping",
            Request::Status { .. } => "status",
            Request::Flush { .. } => "flush",
            Request::Checkpoint { .. } => "checkpoint",
            Request::PullNow { .. } => "pull-now",
            Request::SetMode { .. } => "set-mode",
            Request::SessionAdd { .. } => "session-add",
            Request::SessionRemove { .. } => "session-remove",
            Request::SessionList => "session-list",
            Request::TakeOver { .. } => "take-over",
            Request::Resolve { .. } => "resolve",
            Request::Approve { .. } => "approve",
            Request::Kept { .. } => "kept",
            Request::Restore { .. } => "restore",
            Request::Stop => "stop",
        }
    }

    /// How long the request asks the daemon to wait, if it does.
    pub fn timeout_ms(&self) -> Option<u64> {
        match self {
            Request::Flush { timeout_ms, .. }
            | Request::Checkpoint { timeout_ms, .. }
            | Request::PullNow { timeout_ms, .. } => Some(*timeout_ms),
            _ => None,
        }
    }

    /// The requests a daemon of another version still serves.
    pub fn crosses_versions(&self) -> bool {
        matches!(self, Request::Ping | Request::Stop)
    }

    /// Checks the bounds every handler relies on: names and paths not empty, not too
    /// long, without NUL (names: without any control character); timeouts at most
    /// [`MAX_TIMEOUT_MS`]. The server refuses a request that fails, so a handler never
    /// sees one.
    pub fn validate(&self) -> Result<(), String> {
        fn name(what: &str, n: &str) -> Result<(), String> {
            if n.is_empty() || n.len() > MAX_SESSION_NAME {
                return Err(format!("{what} must be 1 to {MAX_SESSION_NAME} bytes long"));
            }
            if n.chars().any(crate::report::hostile) {
                return Err(format!(
                    "{what} `{}` contains control characters",
                    printable(n)
                ));
            }
            Ok(())
        }
        fn text(what: &str, t: &str, max: usize) -> Result<(), String> {
            if t.is_empty() || t.len() > max {
                return Err(format!("{what} must be 1 to {max} bytes long"));
            }
            if t.contains('\0') {
                return Err(format!("{what} contains a NUL character"));
            }
            Ok(())
        }
        let session = |s: &Option<String>| match s {
            Some(s) => name("the session name", s),
            None => Ok(()),
        };
        if let Some(t) = self.timeout_ms()
            && t > MAX_TIMEOUT_MS
        {
            return Err(format!(
                "a timeout of {t} ms is longer than the {MAX_TIMEOUT_MS} ms allowed"
            ));
        }
        match self {
            Request::Ping | Request::SessionList | Request::Stop => Ok(()),
            Request::Status { session: s }
            | Request::Flush { session: s, .. }
            | Request::Checkpoint { session: s, .. }
            | Request::PullNow { session: s, .. }
            | Request::SetMode { session: s, .. }
            | Request::Approve { session: s, .. } => session(s),
            Request::SessionAdd {
                name: n,
                config_path,
            } => {
                name("the session name", n)?;
                text("the configuration path", config_path, MAX_CONFIG_PATH)
            }
            Request::SessionRemove { name: n } | Request::TakeOver { session: n } => {
                name("the session name", n)
            }
            Request::Resolve {
                session: s, path, ..
            } => {
                session(s)?;
                text("the path", path, MAX_REQUEST_PATH)
            }
            Request::Kept {
                session: s,
                path,
                after,
                ..
            } => {
                session(s)?;
                if let Some(path) = path {
                    text("the path", path, MAX_REQUEST_PATH)?;
                }
                match after {
                    Some(key) => text("the kept version", &key.id, MAX_KEPT_ID),
                    None => Ok(()),
                }
            }
            Request::Restore {
                session: s, id, to, ..
            } => {
                session(s)?;
                text("the kept version", id, MAX_KEPT_ID)?;
                match to {
                    Some(to) => text("the new path", to, MAX_REQUEST_PATH),
                    None => Ok(()),
                }
            }
        }
    }
}

/// The CLI exit code a reply maps to (SPEC §12.1): 0 converged, 1 pending or conflicts,
/// 2 failure. Encoded as the number.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "u8", try_from = "u8")]
pub enum ExitClass {
    Converged,
    Pending,
    Failure,
}

impl ExitClass {
    /// The process exit code.
    pub fn code(self) -> u8 {
        match self {
            ExitClass::Converged => 0,
            ExitClass::Pending => 1,
            ExitClass::Failure => 2,
        }
    }
}

impl From<ExitClass> for u8 {
    fn from(e: ExitClass) -> u8 {
        e.code()
    }
}

impl TryFrom<u8> for ExitClass {
    type Error = String;
    fn try_from(n: u8) -> Result<Self, String> {
        match n {
            0 => Ok(ExitClass::Converged),
            1 => Ok(ExitClass::Pending),
            2 => Ok(ExitClass::Failure),
            _ => Err(format!("exit class {n} is not 0, 1 or 2")),
        }
    }
}

/// What happened, for programs (`--json`) and for the CLI to choose a message. Kinds may
/// be added; an older client reads a newer kind as [`ReplyKind::Unknown`] and still has
/// the exit class and the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReplyKind {
    /// Done; the exit class says whether the session converged.
    Ok,
    /// Done, but paths remain unpublished, blocked or in conflict (exit class 1).
    Pending,
    /// The request's own timeout passed before it completed.
    Timeout,
    UnknownSession,
    /// The session is owned by someone else, or busy with an operation that excludes this
    /// one.
    SessionBusy,
    /// The request was malformed or out of bounds ([`Request::validate`]).
    InvalidRequest,
    /// The daemon does not know this request (it is older than the client).
    Unsupported,
    /// Client and daemon run different versions: only `Ping` and `Stop` are served.
    VersionMismatch,
    /// The daemon refuses to do it (e.g. approving a lot that does not wait).
    Refused,
    /// The daemon is stopping.
    ShuttingDown,
    /// The operation failed.
    Failed,
    /// A bug in the daemon (a handler panicked, a reply too large to send).
    Internal,
    /// A kind this client does not know.
    #[serde(other)]
    Unknown,
}

/// The daemon's answer to one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reply {
    /// Exit code class for the CLI.
    pub exit: ExitClass,
    /// Machine-readable outcome.
    pub kind: ReplyKind,
    /// Human-readable text. It may quote paths from the WSL side: print it through
    /// [`printable`] (the `Display` impl does).
    pub message: String,
    /// Request-specific payload (status documents, session lists...), chosen by the
    /// handler; `null` when there is none.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub body: serde_json::Value,
}

impl Reply {
    pub fn new(exit: ExitClass, kind: ReplyKind, message: impl Into<String>) -> Self {
        Self {
            exit,
            kind,
            message: message.into(),
            body: serde_json::Value::Null,
        }
    }

    /// Done, converged (exit 0).
    pub fn ok(message: impl Into<String>) -> Self {
        Self::new(ExitClass::Converged, ReplyKind::Ok, message)
    }

    /// Done, with paths pending (exit 1).
    pub fn pending(message: impl Into<String>) -> Self {
        Self::new(ExitClass::Pending, ReplyKind::Pending, message)
    }

    /// A failure of the given kind (exit 2).
    pub fn error(kind: ReplyKind, message: impl Into<String>) -> Self {
        Self::new(ExitClass::Failure, kind, message)
    }

    /// Attaches a payload, serialised to JSON (a value that cannot be serialised becomes
    /// an [`ReplyKind::Internal`] failure).
    pub fn with_body<T: Serialize>(mut self, body: &T) -> Self {
        match serde_json::to_value(body) {
            Ok(v) => {
                self.body = v;
                self
            }
            Err(e) => Reply::error(
                ReplyKind::Internal,
                format!("the reply body cannot be encoded: {e}"),
            ),
        }
    }

    /// The payload as a typed value.
    pub fn body_as<T: serde::de::DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        T::deserialize(&self.body)
    }

    pub fn is_success(&self) -> bool {
        self.exit != ExitClass::Failure
    }
}

impl fmt::Display for Reply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&printable(&self.message))
    }
}

/// Body of the reply to [`Request::Ping`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    pub pid: u32,
    pub version: String,
    pub protocol: u32,
}

/// Why a request frame was not decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DecodeError {
    /// Well-formed JSON naming a request this version does not know.
    Unknown(String),
    /// Anything else.
    Invalid(String),
}

/// Decodes a request frame. Never panics; allocation is bounded by the frame size.
pub(crate) fn decode_request(frame: &[u8]) -> Result<Request, DecodeError> {
    match serde_json::from_slice::<Request>(frame) {
        Ok(r) => Ok(r),
        Err(e) => {
            #[derive(Deserialize)]
            struct Tag {
                request: String,
            }
            match serde_json::from_slice::<Tag>(frame) {
                Ok(t) if !KNOWN.contains(&t.request.as_str()) => {
                    Err(DecodeError::Unknown(t.request))
                }
                _ => Err(DecodeError::Invalid(e.to_string())),
            }
        }
    }
}

/// Every request name, for [`decode_request`] to tell an unknown request from a malformed
/// known one.
const KNOWN: &[&str] = &[
    "ping",
    "status",
    "flush",
    "checkpoint",
    "pull-now",
    "set-mode",
    "session-add",
    "session-remove",
    "session-list",
    "take-over",
    "resolve",
    "approve",
    "kept",
    "restore",
    "stop",
];

pub(crate) fn decode_reply(frame: &[u8]) -> Result<Reply, String> {
    serde_json::from_slice(frame).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_requests() -> Vec<Request> {
        let s = Some("work".to_owned());
        vec![
            Request::Ping,
            Request::Status { session: None },
            Request::Flush {
                session: s.clone(),
                timeout_ms: 1,
            },
            Request::Checkpoint {
                session: s.clone(),
                timeout_ms: 2,
            },
            Request::PullNow {
                session: None,
                timeout_ms: 3,
            },
            Request::SetMode {
                session: s.clone(),
                mode: Mode::PullOnly,
            },
            Request::SessionAdd {
                name: "work".into(),
                config_path: r"C:\w\jumelle.toml".into(),
            },
            Request::SessionRemove {
                name: "work".into(),
            },
            Request::SessionList,
            Request::TakeOver {
                session: "work".into(),
            },
            Request::Resolve {
                session: s.clone(),
                path: "a/b.txt".into(),
                keep: Keep::Beta,
            },
            Request::Approve {
                session: s.clone(),
                lot: u64::MAX,
            },
            Request::Kept {
                session: s.clone(),
                side: Some(Side::Wsl),
                path: Some("src".into()),
                after: Some(KeptKey {
                    side: Side::Windows,
                    id: "trash/20261214T153012Z-3fa9/src/main.rs".into(),
                }),
            },
            Request::Restore {
                session: s,
                side: Side::Windows,
                id: "conflicts/20261214T153012Z-3fa9/a".into(),
                to: None,
            },
            Request::Stop,
        ]
    }

    #[test]
    fn requests_round_trip_and_names_match_the_wire() {
        let all = all_requests();
        assert_eq!(all.len(), KNOWN.len());
        for r in all {
            let json = serde_json::to_vec(&r).unwrap();
            assert_eq!(decode_request(&json), Ok(r.clone()));
            let v: serde_json::Value = serde_json::from_slice(&json).unwrap();
            assert_eq!(v["request"], r.name(), "{v}");
            assert!(KNOWN.contains(&r.name()));
            assert_eq!(r.validate(), Ok(()));
        }
    }

    #[test]
    fn wire_format_is_stable() {
        let json = serde_json::to_string(&Request::SetMode {
            session: None,
            mode: Mode::TwoWay,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"request":"set-mode","session":null,"mode":"two-way"}"#
        );
        let reply = Reply::pending("2 paths wait");
        assert_eq!(
            serde_json::to_string(&reply).unwrap(),
            r#"{"exit":1,"kind":"pending","message":"2 paths wait"}"#
        );
    }

    #[test]
    fn additions_are_compatible() {
        // A newer client: unknown fields are ignored, defaults fill omitted ones.
        let r = decode_request(br#"{"request":"flush","extra":[1,{"x":2}]}"#).unwrap();
        assert_eq!(
            r,
            Request::Flush {
                session: None,
                timeout_ms: DEFAULT_TIMEOUT_MS
            }
        );
        // A request this version does not know.
        assert_eq!(
            decode_request(br#"{"request":"rewind","to":3}"#),
            Err(DecodeError::Unknown("rewind".into()))
        );
        // A known request, malformed.
        assert!(matches!(
            decode_request(br#"{"request":"approve","lot":"x"}"#),
            Err(DecodeError::Invalid(_))
        ));
        // A newer daemon: unknown reply kinds and fields.
        let reply =
            decode_reply(br#"{"exit":1,"kind":"quarantined","message":"m","new":true}"#).unwrap();
        assert_eq!(reply.kind, ReplyKind::Unknown);
        assert_eq!(reply.exit, ExitClass::Pending);
        assert!(decode_reply(br#"{"exit":3,"kind":"ok","message":""}"#).is_err());
    }

    #[test]
    fn garbage_is_refused_without_panic() {
        for bad in [
            &b""[..],
            b"null",
            b"[]",
            b"{\"request\":7}",
            b"\xff\xfe",
            b"{\"request\":\"resolve\",\"path\":\"a\",\"keep\":\"gamma\"}",
        ] {
            assert!(decode_request(bad).is_err(), "{bad:?}");
        }
        let deep = format!("{}{}", "[".repeat(100_000), "]".repeat(100_000));
        assert!(decode_request(deep.as_bytes()).is_err());
        assert!(decode_reply(deep.as_bytes()).is_err());
        let deep_body = format!(
            r#"{{"exit":0,"kind":"ok","message":"","body":{}{}}}"#,
            "[".repeat(10_000),
            "]".repeat(10_000)
        );
        assert!(decode_reply(deep_body.as_bytes()).is_err());
    }

    #[test]
    fn validation_bounds_strings_and_timeouts() {
        let long = "x".repeat(MAX_SESSION_NAME + 1);
        for bad in [
            Request::Status {
                session: Some(String::new()),
            },
            Request::Status {
                session: Some(long.clone()),
            },
            Request::SessionRemove {
                name: "a\x1b[2Jb".into(),
            },
            Request::TakeOver {
                session: "rtl\u{202e}".into(),
            },
            Request::Resolve {
                session: None,
                path: "a\0b".into(),
                keep: Keep::Alpha,
            },
            Request::Resolve {
                session: None,
                path: "p".repeat(MAX_REQUEST_PATH + 1),
                keep: Keep::Alpha,
            },
            Request::Kept {
                session: None,
                side: None,
                path: Some(String::new()),
                after: None,
            },
            Request::Restore {
                session: None,
                side: Side::Wsl,
                id: "i".repeat(MAX_KEPT_ID + 1),
                to: None,
            },
            Request::Restore {
                session: None,
                side: Side::Wsl,
                id: "trash/x/y".into(),
                to: Some("a\0b".into()),
            },
            Request::SessionAdd {
                name: "w".into(),
                config_path: String::new(),
            },
            Request::Flush {
                session: None,
                timeout_ms: MAX_TIMEOUT_MS + 1,
            },
            Request::PullNow {
                session: None,
                timeout_ms: u64::MAX,
            },
        ] {
            let e = bad.validate().unwrap_err();
            assert!(!e.chars().any(char::is_control), "{e:?}");
        }
        assert!(
            Request::Resolve {
                session: None,
                path: "café/中文 x".into(),
                keep: Keep::Alpha
            }
            .validate()
            .is_ok()
        );
    }

    #[test]
    fn reply_display_escapes_terminal_controls() {
        let r = Reply::error(ReplyKind::Failed, "bad \x1b]0;pwned\x07 name");
        assert!(!r.to_string().chars().any(char::is_control));
        assert_eq!(r.exit.code(), 2);
        let body = Reply::ok("x").with_body(&Pong {
            pid: 1,
            version: "0.3.0".into(),
            protocol: 1,
        });
        assert_eq!(body.body_as::<Pong>().unwrap().pid, 1);
    }

    #[test]
    fn versions_are_checked() {
        assert!(valid_version("0.3.0"));
        assert!(valid_version("0.4.0-rc.1+abc"));
        assert!(!valid_version(""));
        assert!(!valid_version("0.3 0"));
        assert!(!valid_version("\x1b[31m"));
        assert!(!valid_version(&"9".repeat(65)));
    }
}
