//! The per-user daemon's IPC: CLI processes of the same Windows user send requests to the
//! daemon over a named pipe, `\\.\pipe\jumelle-<user SID>` (SPEC §5.4, ADR 0019).
//!
//! This module only moves requests and replies, and checks who is talking; it holds no
//! business logic. The daemon implements [`Handler`] and runs a [`Server`]; a CLI process
//! calls [`connect`] and [`Client::request`].
//!
//! ```no_run
//! # #[cfg(windows)] fn main() -> Result<(), jumelle::ipc::Error> {
//! use jumelle::ipc::{self, ClientInfo, Handler, Reply, Request};
//!
//! struct Daemon;
//! impl Handler for Daemon {
//!     fn handle(&self, request: Request, _client: ClientInfo) -> Reply {
//!         match request {
//!             Request::Stop => Reply::ok("stopped"),
//!             other => Reply::ok(format!("{} done", other.name())),
//!         }
//!     }
//! }
//!
//! // Daemon side: fails with `Error::AddrInUse` if the pipe name is already taken.
//! let server = ipc::Server::bind(&ipc::Endpoint::current_user()?, ipc::ServerOptions::default())?;
//! let stop = server.shutdown_handle();
//! std::thread::spawn(move || server.serve(Daemon));
//!
//! // CLI side.
//! match ipc::connect(ipc::ClientOptions::default()) {
//!     Ok(mut client) => println!("{}", client.request(&Request::Status { session: None })?),
//!     Err(e) if e.is_no_daemon() => { /* run the command locally */ }
//!     Err(e) => return Err(e),
//! }
//! stop.shutdown();
//! # Ok(()) }
//! # #[cfg(not(windows))] fn main() {}
//! ```
//!
//! # Security
//!
//! * The pipe's security descriptor grants access to the current user's SID only (no
//!   SYSTEM, no Everyone), with owner that SID and a mandatory label at the daemon's
//!   level (medium, or high when elevated) that denies lower-integrity processes both
//!   reading and writing (`NW`, `NR`).
//! * The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, so the daemon
//!   fails ([`Error::AddrInUse`]) rather than share a name someone else created first;
//!   remote clients are rejected (`PIPE_REJECT_REMOTE_CLIENTS`); a listening instance
//!   always exists while the server runs, so the name is never free to take.
//! * Each side checks the other's process token before trusting it ([`check_peer`]): same
//!   user SID; a server at an integrity level of at least `min(own, medium)`, a client at
//!   least at the daemon's level. The client also checks the pipe object's owner and label
//!   (a reused process id cannot fool it), all before sending a byte, and opens the pipe
//!   with an identification-only impersonation level, so a squatting server cannot act as
//!   the user.
//! * Bytes are still untrusted: frames are capped at [`MAX_FRAME`], decoding returns
//!   typed errors, requests are bounded by [`Request::validate`] before the handler sees
//!   them, every read and write has a deadline, and the server serves a bounded number of
//!   connections at once.
//!
//! # Platforms
//!
//! The named pipe exists on Windows only. Elsewhere (the Linux peer is built from this
//! crate) the types compile, [`connect`] and [`Client::connect`] report
//! [`Error::Unsupported`] (for which [`Error::is_no_daemon`] is true, so a CLI falls back
//! to local operation), and [`Server::bind`] fails with it.

mod conn;
/// The decoders and an in-memory stream, for `crate::fuzzing`.
#[cfg(feature = "fuzzing")]
pub(crate) mod fuzz;
mod protocol;
#[cfg(test)]
mod tests;
#[cfg(all(test, windows))]
mod windows_tests;

#[cfg(not(windows))]
#[path = "other.rs"]
mod sys;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as sys;

pub use protocol::{
    DEFAULT_TIMEOUT_MS, ExitClass, IPC_PROTOCOL, Keep, KeptKey, MAX_CONFIG_PATH, MAX_FRAME,
    MAX_REQUEST_PATH, MAX_SESSION_NAME, MAX_TIMEOUT_MS, Mode, Pong, Reply, ReplyKind, Request,
};

use crate::printable;
use std::{
    fmt, io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// The daemon's request handler. Called from one thread per connection, so it must be
/// `Send + Sync`; it may block for as long as the request asks (`timeout_ms`), not
/// longer: a stopping server waits for running handlers.
pub trait Handler: Send + Sync + 'static {
    /// Answers one request. Requests are already validated ([`Request::validate`]) and,
    /// when client and daemon versions differ, only `Stop` reaches the handler. `Ping` is
    /// answered by the server itself. A panic becomes a [`ReplyKind::Internal`] reply.
    fn handle(&self, request: Request, client: ClientInfo) -> Reply;

    /// Something the daemon may want to log. The default ignores it.
    fn event(&self, event: ServerEvent) {
        let _ = event;
    }
}

/// Who sent a request: the process and user come from the operating system, the version
/// from the client's handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub pid: u32,
    /// The client process's user SID (`S-1-5-21-…`), equal to the daemon's.
    pub user_sid: String,
    /// The client's jumelle version, as it says (printable ASCII, at most 64 bytes).
    pub version: String,
    pub protocol: u32,
}

/// Notable things the server did on its own, for the daemon's log.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServerEvent {
    /// A connection was closed before the handshake because its process could not be
    /// verified as the daemon's user (`pid` 0 if even that was unknown).
    Refused { pid: u32, reason: String },
    /// A verified client was turned away: `max_connections` were being served.
    Busy { pid: u32 },
    /// A connection ended on an error (timeout, malformed frames...).
    Failed { pid: u32, error: String },
    /// The handler panicked on a request; the client got an `Internal` reply.
    HandlerPanicked { pid: u32, request: &'static str },
    /// A client connected but the listening instance that should replace its own could
    /// not be created (instance limit, resources): the client was turned away and the
    /// server goes on listening, after a pause. Many in a row stop the server.
    AcceptFailed { error: String },
}

/// What a client learnt about the daemon it connected to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    /// The daemon's process id, from the operating system.
    pub pid: u32,
    /// The daemon's jumelle version (printable ASCII, at most 64 bytes).
    pub version: String,
    pub protocol: u32,
}

impl ServerInfo {
    /// True if the daemon runs this very version: every request is served. Otherwise only
    /// `Ping` and `Stop` are.
    pub fn compatible(&self) -> bool {
        self.protocol == IPC_PROTOCOL && self.version == crate::VERSION
    }
}

/// Errors of the IPC layer (not of a request: those are [`Reply`]s).
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// No daemon listens on the pipe: the CLI should operate locally.
    NoDaemon {
        endpoint: String,
    },
    /// The daemon exists but serves as many clients as it allows; try again.
    Busy,
    /// One side does not trust the other: the pipe or its server process belongs to
    /// another user or runs at a lower integrity level, access was denied, or the daemon
    /// closed the connection before the handshake.
    Refused(String),
    /// The daemon runs another version; only `Ping` and `Stop` would be served.
    Incompatible {
        server_version: String,
        server_protocol: u32,
    },
    /// [`Server::bind`]: the pipe name already exists and its server passes the checks a
    /// client makes ([`check_peer`]): a daemon runs already (or the server could not be
    /// examined).
    AddrInUse {
        endpoint: String,
    },
    /// The pipe name is held by a process the checks of [`check_peer`] reject: another
    /// user, or a process of this user at a lower integrity level (a sandboxed program),
    /// created it first. Nothing was sent to it. [`Client::connect`] returns it instead of
    /// trusting the pipe; [`Server::bind`] instead of [`Error::AddrInUse`]. A CLI warns and
    /// works locally ([`Error::is_squatted`]).
    Squatted {
        endpoint: String,
        /// The process serving the pipe, from the operating system.
        pid: u32,
        /// The integrity level that failed the check: the serving process's or the pipe
        /// label's.
        integrity: u32,
        /// What the check found.
        reason: String,
    },
    /// The other side broke the protocol (bad magic, malformed or oversized frame).
    Protocol(String),
    /// A deadline passed while doing the named thing.
    TimedOut(&'static str),
    /// The other side closed the connection.
    Closed,
    /// No named pipes on this platform.
    Unsupported,
    Io(io::Error),
}

impl Error {
    /// True when there is no daemon to talk to (none running, or none possible on this
    /// platform): the CLI should do the work itself.
    pub fn is_no_daemon(&self) -> bool {
        matches!(self, Error::NoDaemon { .. } | Error::Unsupported)
    }

    /// True when an untrusted process holds the daemon's pipe name ([`Error::Squatted`]):
    /// no daemon can be used, but none is needed to work. The CLI should warn and do the
    /// work itself (the pair lock still keeps one owner per pair).
    pub fn is_squatted(&self) -> bool {
        matches!(self, Error::Squatted { .. })
    }

    /// The CLI exit class: always a failure.
    pub fn exit_class(&self) -> ExitClass {
        ExitClass::Failure
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NoDaemon { endpoint } => {
                write!(
                    f,
                    "no jumelle daemon is running (nothing listens on {endpoint})"
                )
            }
            Error::Busy => f.write_str(
                "the jumelle daemon is serving as many commands as it allows: try again",
            ),
            Error::Refused(why) => write!(f, "refused: {}", printable(why)),
            Error::Incompatible {
                server_version,
                server_protocol,
            } => write!(
                f,
                "the jumelle daemon runs version {} (IPC protocol {server_protocol}) and this \
                 command version {} (IPC protocol {IPC_PROTOCOL}): restart the daemon \
                 (`jumelle daemon stop`, then `jumelle daemon start`)",
                printable(server_version),
                crate::VERSION,
            ),
            Error::AddrInUse { endpoint } => write!(
                f,
                "{endpoint} already exists: a jumelle daemon is probably running already \
                 (`jumelle daemon status`); if not, another program holds the name and the \
                 daemon will not share it"
            ),
            Error::Squatted {
                endpoint,
                pid,
                integrity,
                reason,
            } => write!(
                f,
                "{endpoint} is held by a process jumelle does not trust (pid {pid}, integrity \
                 level {integrity:#x}): {}; end that process, then start the daemon again",
                printable(reason)
            ),
            Error::Protocol(why) => write!(f, "IPC protocol error: {}", printable(why)),
            Error::TimedOut(what) => write!(f, "timed out {what}"),
            Error::Closed => f.write_str("the other side closed the IPC connection"),
            Error::Unsupported => f.write_str("the jumelle daemon is only available on Windows"),
            Error::Io(e) => write!(f, "IPC I/O error: {e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

/// Where the daemon listens: a named pipe path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoint {
    path: String,
}

impl Endpoint {
    /// `\\.\pipe\jumelle-<SID>` for the user running this process.
    pub fn current_user() -> Result<Endpoint, Error> {
        let me = sys::own_identity()?;
        Ok(Endpoint {
            path: format!(r"\\.\pipe\jumelle-{}", me.user_sid),
        })
    }

    /// `\\.\pipe\jumelle-<SID>-<suffix>`, for tests and side-by-side instances. The suffix
    /// is 1 to 64 ASCII letters, digits, `.`, `_` or `-`.
    pub fn with_suffix(suffix: &str) -> Result<Endpoint, Error> {
        let ok = !suffix.is_empty()
            && suffix.len() <= 64
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !ok {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{}` is not a valid endpoint suffix", printable(suffix)),
            )));
        }
        let me = sys::own_identity()?;
        Ok(Endpoint {
            path: format!(r"\\.\pipe\jumelle-{}-{suffix}", me.user_sid),
        })
    }

    /// The pipe path.
    pub fn path(&self) -> &str {
        &self.path
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

/// The identity of a process, from its token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    /// User SID, as a string.
    pub user_sid: String,
    /// Mandatory integrity level: the last sub-authority of the token's label SID
    /// ([`INTEGRITY_MEDIUM`] for an ordinary process).
    pub integrity: u32,
}

/// `SECURITY_MANDATORY_LOW_RID`.
pub const INTEGRITY_LOW: u32 = 0x1000;
/// `SECURITY_MANDATORY_MEDIUM_RID`: ordinary user processes.
pub const INTEGRITY_MEDIUM: u32 = 0x2000;
/// `SECURITY_MANDATORY_HIGH_RID`: elevated processes.
pub const INTEGRITY_HIGH: u32 = 0x3000;

/// What [`check_peer`] checks, for its rule and messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The process serving the pipe, checked by a client.
    Server,
    /// The pipe object itself (its owner and mandatory label), checked by a client.
    Pipe,
    /// A connecting process, checked by the server.
    Client,
}

/// Whether `peer` may be trusted by a process whose identity is `own`.
///
/// * Always the same user SID (for [`Role::Pipe`], as the pipe's owner).
/// * [`Role::Server`] and [`Role::Pipe`]: an integrity level of at least
///   `min(own, medium)`. This catches a lower-integrity process of the same user (a
///   sandboxed one) that created the pipe name before the daemon, while an elevated CLI
///   still talks to an ordinary daemon. The pipe's label cannot be forged: a process
///   cannot label an object above its own level, nor give it another user as owner.
/// * [`Role::Client`]: at least the daemon's own level, so an elevated daemon never
///   carries out requests of non-elevated processes (it also labels its pipe so they
///   cannot open it).
pub fn check_peer(own: &Identity, peer: &Identity, role: Role) -> Result<(), String> {
    let (what, belongs) = match role {
        Role::Server => ("the process serving the jumelle pipe", "runs as"),
        Role::Pipe => ("the jumelle pipe", "is owned by"),
        Role::Client => ("the connecting process", "runs as"),
    };
    let squatted = |why: &str| match role {
        Role::Server | Role::Pipe => format!(": {why} may have taken the pipe name"),
        Role::Client => String::new(),
    };
    if peer.user_sid != own.user_sid {
        return Err(format!(
            "{what} {belongs} {}, not this user ({}){}",
            printable(&peer.user_sid),
            own.user_sid,
            squatted("another user")
        ));
    }
    let floor = match role {
        Role::Server | Role::Pipe => own.integrity.min(INTEGRITY_MEDIUM),
        Role::Client => own.integrity,
    };
    if peer.integrity < floor {
        return Err(format!(
            "{what} is at integrity level {:#x}, below {floor:#x}{}",
            peer.integrity,
            match role {
                Role::Client => {
                    ": a daemon running elevated only serves elevated commands".to_owned()
                }
                _ => squatted("a sandboxed process"),
            }
        ));
    }
    Ok(())
}

/// Reads the owner and mandatory label of an object from its SDDL text (as
/// `ConvertSecurityDescriptorToStringSecurityDescriptorW` writes it). The owner must be a
/// SID string; the label, if any, one top-level `ML` ACE of the SACL whose trustee is an
/// integrity alias or `S-1-16-<level>`; no label means the implicit medium level. An
/// inherit-only `ML` ACE does not label the object: it is skipped next to the object's own
/// label, and a SACL with only such labels is refused (fail closed rather than read it as
/// the implicit medium level).
/// Components and ACEs are only recognised at the top level, outside quotes, so text
/// inside a conditional or resource-attribute ACE cannot pose as either. `None` if the
/// text is not read so.
pub(crate) fn sddl_identity(sddl: &str) -> Option<Identity> {
    let b = sddl.as_bytes();
    // (tag, body start, tag start) of each top-level `O:`, `G:`, `D:`, `S:`.
    let mut parts: Vec<(u8, usize, usize)> = Vec::new();
    let (mut depth, mut quoted, mut i) = (0usize, false, 0);
    while i < b.len() {
        match b[i] {
            b'"' => quoted = !quoted,
            _ if quoted => {}
            b'(' => depth += 1,
            b')' => depth = depth.checked_sub(1)?,
            t @ (b'O' | b'G' | b'D' | b'S') if depth == 0 && b.get(i + 1) == Some(&b':') => {
                if parts.iter().any(|p| p.0 == t) {
                    return None;
                }
                parts.push((t, i + 2, i));
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    if quoted || depth != 0 {
        return None;
    }
    let body = |tag: u8| {
        let k = parts.iter().position(|p| p.0 == tag)?;
        let end = parts.get(k + 1).map_or(b.len(), |p| p.2);
        sddl.get(parts[k].1..end)
    };
    let owner = body(b'O')?;
    let digits = owner.strip_prefix("S-1-")?;
    if digits.is_empty() || !digits.bytes().all(|c| c.is_ascii_digit() || c == b'-') {
        return None;
    }
    let mut integrity = INTEGRITY_MEDIUM;
    let (mut labels, mut inherit_only) = (0, 0);
    for ace in top_level_groups(body(b'S').unwrap_or(""))? {
        let fields: Vec<&str> = ace.split(';').collect();
        if fields.first() != Some(&"ML") {
            continue;
        }
        if fields.len() != 6 {
            return None;
        }
        // Flags are two-letter codes; an inherit-only (`IO`) label is for objects created
        // inside this one, not for the object itself.
        let flags = fields[1].as_bytes();
        if !flags.len().is_multiple_of(2) {
            return None;
        }
        if flags.chunks(2).any(|f| f == b"IO") {
            inherit_only += 1;
            continue;
        }
        labels += 1;
        integrity = match fields[5] {
            "LW" => INTEGRITY_LOW,
            "ME" => INTEGRITY_MEDIUM,
            "MP" => 0x2100,
            "HI" => INTEGRITY_HIGH,
            "SI" => 0x4000,
            sid => sid.strip_prefix("S-1-16-")?.parse().ok()?,
        };
    }
    (labels <= 1 && (labels == 1 || inherit_only == 0)).then(|| Identity {
        user_sid: owner.to_owned(),
        integrity,
    })
}

/// The contents of the top-level parenthesised groups of an ACL's SDDL (its ACEs).
fn top_level_groups(acl: &str) -> Option<Vec<&str>> {
    let mut groups = Vec::new();
    let (mut depth, mut quoted, mut start) = (0usize, false, 0);
    for (i, c) in acl.char_indices() {
        match c {
            '"' => quoted = !quoted,
            _ if quoted => {}
            '(' => {
                if depth == 0 {
                    start = i + 1;
                }
                depth += 1;
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    groups.push(&acl[start..i]);
                }
            }
            _ => {}
        }
    }
    (depth == 0 && !quoted).then_some(groups)
}

/// Limits of a [`Server`].
#[derive(Debug, Clone)]
pub struct ServerOptions {
    /// Connections served at once; one more is turned away with "busy".
    pub max_connections: usize,
    /// Time a client has to send its handshake after connecting.
    pub handshake_timeout: Duration,
    /// Time a connected client may stay silent between requests.
    pub idle_timeout: Duration,
    /// Time a client has to read a reply (a client that stops reading cannot hold a
    /// thread longer).
    pub write_timeout: Duration,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            max_connections: 16,
            handshake_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(60),
            write_timeout: Duration::from_secs(5),
        }
    }
}

/// Limits of a [`Client`].
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// Time to open the pipe, verify the daemon and exchange handshakes.
    pub connect_timeout: Duration,
    /// Time to wait for a reply, added to the request's own `timeout_ms` when it has one.
    pub reply_timeout: Duration,
    /// Connect to a daemon of another version (to `Ping` or `Stop` it) instead of failing
    /// with [`Error::Incompatible`].
    pub allow_version_skew: bool,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(2),
            reply_timeout: Duration::from_secs(30),
            allow_version_skew: false,
        }
    }
}

/// Stops a running [`Server`]: it stops accepting, aborts idle connections, waits for
/// running handlers, and `serve` returns. Cheap to clone; usable from any thread.
#[derive(Clone)]
pub struct ShutdownHandle(Arc<sys::Signal>);

impl ShutdownHandle {
    pub fn shutdown(&self) {
        self.0.set();
    }

    pub fn is_shutdown(&self) -> bool {
        self.0.is_set()
    }
}

impl fmt::Debug for ShutdownHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShutdownHandle")
            .field("shutdown", &self.is_shutdown())
            .finish()
    }
}

/// The daemon's end: owns the pipe name from [`Server::bind`] until it is dropped.
pub struct Server {
    listener: sys::Listener,
    own: Identity,
    endpoint: Endpoint,
    options: ServerOptions,
    shutdown: ShutdownHandle,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("endpoint", &self.endpoint)
            .field("options", &self.options)
            .finish()
    }
}

impl Server {
    /// Creates the pipe. Fails if the name already exists, so two daemons never share it
    /// and a squatter is reported, not joined: with [`Error::Squatted`] if its holder
    /// fails the client checks, [`Error::Refused`] if this user may not even open it, and
    /// [`Error::AddrInUse`] otherwise (a daemon of this user runs).
    pub fn bind(endpoint: &Endpoint, options: ServerOptions) -> Result<Server, Error> {
        let own = sys::own_identity()?;
        let max = options.max_connections.clamp(1, 200);
        // Served connections, those being turned away, the one just accepted (not yet
        // handed to a thread) and the listening one that replaces it.
        let instances = (max + MAX_REFUSING + 2) as u32;
        let listener = match sys::Listener::bind(endpoint.path(), &own, instances) {
            Ok(l) => l,
            // Tell a running daemon from a squatter, with the checks a client makes.
            Err(e @ Error::AddrInUse { .. }) => return Err(probe(endpoint, &own).unwrap_or(e)),
            Err(e) => return Err(e),
        };
        Ok(Server {
            listener,
            own,
            endpoint: endpoint.clone(),
            options: ServerOptions {
                max_connections: max,
                ..options
            },
            shutdown: ShutdownHandle(Arc::new(sys::Signal::new()?)),
        })
    }

    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    pub fn shutdown_handle(&self) -> ShutdownHandle {
        self.shutdown.clone()
    }

    /// Accepts and serves clients, one thread each, until [`ShutdownHandle::shutdown`] or
    /// an accepted `Stop`; then waits for the connections' threads and returns. Returns an
    /// error only if the pipe itself fails.
    pub fn serve<H: Handler>(self, handler: H) -> Result<(), Error> {
        let Server {
            mut listener,
            own,
            options,
            shutdown,
            ..
        } = self;
        let handler = Arc::new(handler);
        let options = Arc::new(options);
        let active = Arc::new(AtomicUsize::new(0));
        let refusing = Arc::new(AtomicUsize::new(0));
        let mut workers: Vec<JoinHandle<()>> = Vec::new();
        let result = loop {
            let accepted = listener.accept(&shutdown.0, &mut |e| {
                notify(
                    &*handler,
                    ServerEvent::AcceptFailed {
                        error: e.to_string(),
                    },
                );
            });
            let pipe = match accepted {
                Ok(Some(p)) => p,
                Ok(None) => break Ok(()),
                Err(e) => break Err(e),
            };
            reap(&mut workers);
            let (pid, identity) = match sys::client_identity(&pipe) {
                Ok(found) => found,
                Err((pid, e)) => {
                    notify(
                        &*handler,
                        ServerEvent::Refused {
                            pid,
                            reason: format!("cannot read the client's identity: {e}"),
                        },
                    );
                    continue;
                }
            };
            if let Err(reason) = check_peer(&own, &identity, Role::Client) {
                notify(&*handler, ServerEvent::Refused { pid, reason });
                continue;
            }
            if active.load(Ordering::SeqCst) >= options.max_connections {
                notify(&*handler, ServerEvent::Busy { pid });
                // Told so on a thread of its own (the refusal waits briefly for the client
                // to read it); past MAX_REFUSING at once, just closed.
                if refusing.load(Ordering::SeqCst) < MAX_REFUSING {
                    // Given back when the thread ends, or at once if it cannot start.
                    let slot = Slot::take(&refusing);
                    let options = options.clone();
                    let refusal = std::thread::Builder::new()
                        .name(format!("jumelle-ipc-busy-{pid}"))
                        .spawn(move || {
                            {
                                let mut pipe = pipe;
                                conn::refuse_busy(&mut pipe, &options);
                            }
                            drop(slot);
                        });
                    if let Ok(t) = refusal {
                        workers.push(t);
                    }
                }
                continue;
            }
            // Given back when the worker ends, even by a panic, or at once if it cannot
            // start.
            let slot = Slot::take(&active);
            let worker = {
                let (handler, options, shutdown) =
                    (handler.clone(), options.clone(), shutdown.clone());
                std::thread::Builder::new()
                    .name(format!("jumelle-ipc-{pid}"))
                    .spawn(move || {
                        // The pipe is closed at the end of this block, before the slot is
                        // given back.
                        let ended = {
                            let mut pipe = pipe;
                            conn::serve(&mut pipe, &*handler, pid, &identity.user_sid, &options)
                        };
                        drop(slot);
                        match ended {
                            Ok(conn::Ended::Stop) => shutdown.shutdown(),
                            Ok(conn::Ended::Closed) => {}
                            Err(e) => notify(
                                &*handler,
                                ServerEvent::Failed {
                                    pid,
                                    error: e.to_string(),
                                },
                            ),
                        }
                    })
            };
            match worker {
                Ok(w) => workers.push(w),
                Err(e) => notify(
                    &*handler,
                    ServerEvent::Failed {
                        pid,
                        error: format!("cannot start a thread: {e}"),
                    },
                ),
            }
        };
        shutdown.shutdown();
        for w in workers {
            let _ = w.join();
        }
        result
    }
}

/// Busy clients told so at once; more are disconnected without a word.
const MAX_REFUSING: usize = 4;

/// One unit of a connection counter, given back when dropped (a thread that ends, by a
/// panic too, or a closure that never ran).
struct Slot(Arc<AtomicUsize>);

impl Slot {
    fn take(counter: &Arc<AtomicUsize>) -> Slot {
        counter.fetch_add(1, Ordering::SeqCst);
        Slot(counter.clone())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Passes an event to the handler. A panicking `event` is ignored: logging must not stop
/// the accept loop.
fn notify<H: Handler + ?Sized>(handler: &H, event: ServerEvent) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handler.event(event)));
}

/// Checks the process serving a pipe and the pipe object as a client must before sending
/// anything ([`check_peer`]). A failed check is [`Error::Squatted`]; a pipe whose owner
/// and label cannot be read is refused.
fn verify_server(
    own: &Identity,
    pipe: &sys::Pipe,
    pid: u32,
    server: &Identity,
    endpoint: &Endpoint,
) -> Result<(), Error> {
    let squatted = |integrity: u32, reason: String| Error::Squatted {
        endpoint: endpoint.to_string(),
        pid,
        integrity,
        reason,
    };
    check_peer(own, server, Role::Server).map_err(|r| squatted(server.integrity, r))?;
    // The process id could have been reused since the pipe was created; the pipe's owner
    // and label cannot be forged by another user or a lower level.
    let object = sys::pipe_identity(pipe)
        .ok()
        .and_then(|sddl| sddl_identity(&sddl))
        .ok_or_else(|| {
            Error::Refused(format!(
                "cannot read the owner and integrity label of {endpoint}"
            ))
        })?;
    check_peer(own, &object, Role::Pipe).map_err(|r| squatted(object.integrity, r))
}

/// For [`Server::bind`] when the name exists: [`Error::Squatted`] if the process holding
/// it fails the client checks, [`Error::Refused`] if this user may not open it (another
/// user's process holds the name with a descriptor that keeps this user out, or a daemon
/// of this user runs elevated), `None` if it passes the checks or cannot be examined
/// (busy, gone). Opens the pipe and closes it without sending a byte.
fn probe(endpoint: &Endpoint, own: &Identity) -> Option<Error> {
    let deadline = Instant::now().checked_add(PROBE_TIMEOUT);
    let (pipe, pid, server) = match sys::connect(endpoint.path(), deadline) {
        Ok(connected) => connected,
        Err(e @ Error::Refused(_)) => return Some(e),
        Err(_) => return None,
    };
    match verify_server(own, &pipe, pid, &server, endpoint) {
        Err(e @ (Error::Squatted { .. } | Error::Refused(_))) => Some(e),
        _ => None,
    }
}

/// How long [`probe`] waits for a free instance of an existing pipe.
const PROBE_TIMEOUT: Duration = Duration::from_millis(500);

/// Joins the workers that finished.
fn reap(workers: &mut Vec<JoinHandle<()>>) {
    let mut i = 0;
    while i < workers.len() {
        if workers[i].is_finished() {
            let _ = workers.swap_remove(i).join();
        } else {
            i += 1;
        }
    }
}

/// A CLI process's connection to the daemon. Requests are sent one at a time.
pub struct Client {
    pipe: sys::Pipe,
    server: ServerInfo,
    options: ClientOptions,
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("server", &self.server)
            .finish()
    }
}

/// Stops this process's standard handles from being inherited by the processes it starts
/// from now on. Call it in the process that starts the daemon, before starting it: the
/// daemon would otherwise hold the caller's output pipe open for as long as it runs, and
/// a caller reading `jumelle daemon start`'s output to its end would wait for the daemon
/// to exit. A no-op off Windows.
pub fn keep_std_handles() {
    sys::keep_std_handles();
}

/// Connects to the current user's daemon ([`Endpoint::current_user`]).
pub fn connect(options: ClientOptions) -> Result<Client, Error> {
    Client::connect(&Endpoint::current_user()?, options)
}

impl Client {
    /// Opens the pipe, verifies the process serving it and the pipe object
    /// ([`check_peer`]) before sending anything, and exchanges handshakes, all within `connect_timeout`.
    ///
    /// [`Error::NoDaemon`] means nothing listens (operate locally); [`Error::Squatted`]
    /// that an untrusted process holds the name (warn, operate locally); [`Error::Busy`],
    /// [`Error::Refused`], [`Error::Incompatible`] and [`Error::Protocol`] mean something
    /// does but cannot be used.
    pub fn connect(endpoint: &Endpoint, options: ClientOptions) -> Result<Client, Error> {
        let deadline = Instant::now().checked_add(options.connect_timeout);
        let own = sys::own_identity()?;
        loop {
            let (mut pipe, pid, identity) = sys::connect(endpoint.path(), deadline)?;
            verify_server(&own, &pipe, pid, &identity, endpoint)?;
            let hello = match conn::client_handshake(&mut pipe, deadline) {
                Ok(hello) => hello,
                // Closed before its hello: an overloaded daemon past its busy replies
                // (it refuses this user's processes only when they vanish or are below
                // its level, which its pipe's label already keeps out). Try again.
                Err(Error::Closed) if deadline.is_none_or(|d| Instant::now() < d) => {
                    std::thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(Error::Closed) => {
                    return Err(Error::Refused(
                        "the daemon kept closing the connection before the handshake: it is \
                         overloaded, or does not accept this process as its user's"
                            .into(),
                    ));
                }
                Err(e) => return Err(e),
            };
            let server = ServerInfo {
                pid,
                version: hello.version,
                protocol: hello.protocol,
            };
            check_compatible(&server, options.allow_version_skew)?;
            return Ok(Client {
                pipe,
                server,
                options,
            });
        }
    }

    pub fn server(&self) -> &ServerInfo {
        &self.server
    }

    /// Sends a request and waits for its reply, at most `reply_timeout` plus the
    /// request's own timeout. With a daemon of another version, requests other than
    /// `Ping` and `Stop` fail with [`Error::Incompatible`] without being sent.
    pub fn request(&mut self, request: &Request) -> Result<Reply, Error> {
        request
            .validate()
            .map_err(|e| Error::Io(io::Error::new(io::ErrorKind::InvalidInput, e)))?;
        if !request.crosses_versions() {
            check_compatible(&self.server, false)?;
        }
        let wait = self
            .options
            .reply_timeout
            .saturating_add(Duration::from_millis(request.timeout_ms().unwrap_or(0)));
        conn::client_request(&mut self.pipe, request, Instant::now().checked_add(wait))
    }
}

fn check_compatible(server: &ServerInfo, allow_skew: bool) -> Result<(), Error> {
    if server.compatible() || allow_skew {
        Ok(())
    } else {
        Err(Error::Incompatible {
            server_version: server.version.clone(),
            server_protocol: server.protocol,
        })
    }
}
