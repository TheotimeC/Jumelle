//! One IPC connection, either end, over any byte stream with deadlines: the handshake,
//! the frames and the request loop. No platform code: the named pipe (`windows.rs`) and
//! the in-memory streams of the tests and fuzz targets implement [`Stream`].

use super::protocol::{
    ClientHello, DecodeError, IPC_PROTOCOL, MAGIC, MAX_FRAME, Pong, Reply, ReplyKind, Request,
    ServerHello, decode_reply, decode_request, valid_version,
};
use super::{ClientInfo, Error, Handler, ServerEvent, ServerOptions};
use crate::printable;
use std::{
    io::{self, Read, Write},
    panic::{AssertUnwindSafe, catch_unwind},
    time::{Duration, Instant},
};

/// A byte stream whose reads and writes fail with [`io::ErrorKind::TimedOut`] once the
/// deadline passes (and reads with [`io::ErrorKind::ConnectionAborted`] when the server
/// shuts down). `Ok(0)` from `read` means the other end closed.
pub(crate) trait Stream: Read + Write {
    fn set_deadline(&mut self, deadline: Option<Instant>);
}

fn after(d: Duration) -> Option<Instant> {
    Instant::now().checked_add(d)
}

/// Why no frame was read.
#[derive(Debug)]
pub(crate) enum FrameError {
    /// The other end closed between frames.
    Closed,
    /// The length prefix exceeds [`MAX_FRAME`]; nothing was allocated.
    TooLarge(u32),
    Io(io::Error),
}

pub(crate) fn read_frame<S: Read + ?Sized>(s: &mut S) -> Result<Vec<u8>, FrameError> {
    let mut header = [0u8; 4];
    let mut got = 0;
    while got < header.len() {
        match s.read(&mut header[got..]) {
            Ok(0) if got == 0 => return Err(FrameError::Closed),
            Ok(0) => return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into())),
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(FrameError::Io(e)),
        }
    }
    let len = u32::from_le_bytes(header);
    if len as usize > MAX_FRAME {
        return Err(FrameError::TooLarge(len));
    }
    let mut body = vec![0; len as usize];
    s.read_exact(&mut body).map_err(FrameError::Io)?;
    Ok(body)
}

/// Writes one frame with a single `write_all`, so a frame is never interleaved.
pub(crate) fn write_frame<S: Write + ?Sized>(s: &mut S, body: &[u8]) -> io::Result<()> {
    if body.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("a frame of {} bytes exceeds {MAX_FRAME}", body.len()),
        ));
    }
    let mut out = Vec::with_capacity(4 + body.len());
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(body);
    s.write_all(&out)?;
    s.flush()
}

fn write_json<S: Write + ?Sized, T: serde::Serialize>(s: &mut S, value: &T) -> io::Result<()> {
    let body = serde_json::to_vec(value).map_err(io::Error::other)?;
    write_frame(s, &body)
}

/// Converts a stream error to an IPC error, naming what was being done.
fn io_error(e: io::Error, what: &'static str) -> Error {
    match e.kind() {
        io::ErrorKind::TimedOut => Error::TimedOut(what),
        io::ErrorKind::UnexpectedEof
        | io::ErrorKind::BrokenPipe
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionReset => Error::Closed,
        _ => Error::Io(e),
    }
}

fn frame_error(e: FrameError, what: &'static str) -> Error {
    match e {
        FrameError::Closed => Error::Closed,
        FrameError::TooLarge(n) => Error::Protocol(format!(
            "a frame of {n} bytes exceeds the {MAX_FRAME} bytes allowed"
        )),
        FrameError::Io(e) => io_error(e, what),
    }
}

/// How a served connection ended without error.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Ended {
    /// The client closed it.
    Closed,
    /// The client sent `Stop` and the handler accepted it.
    Stop,
}

/// Waits until the client closed its end, at most `timeout`, discarding what it sends:
/// closing a pipe handle discards what the other end has not read yet, so the server
/// lingers after a last message (busy, the reply to `Stop`, a refused frame).
pub(crate) fn linger<S: Stream + ?Sized>(s: &mut S, timeout: Duration) {
    s.set_deadline(after(timeout));
    let mut sink = [0u8; 4096];
    let mut total = 0;
    while let Ok(n) = s.read(&mut sink) {
        total += n;
        if n == 0 || total > MAX_FRAME {
            break;
        }
    }
}

/// Longest a server lingers for a busy client to read its refusal.
const BUSY_LINGER: Duration = Duration::from_secs(1);

/// Tells a verified client that the daemon serves too many connections already, and
/// waits (briefly) for it to read that.
pub(crate) fn refuse_busy<S: Stream + ?Sized>(s: &mut S, options: &ServerOptions) {
    s.set_deadline(after(options.write_timeout));
    let hello = ServerHello {
        protocol: IPC_PROTOCOL,
        version: crate::VERSION.to_owned(),
        busy: true,
    };
    if s.write_all(MAGIC)
        .and_then(|()| write_json(s, &hello))
        .is_ok()
    {
        linger(s, BUSY_LINGER.min(options.write_timeout));
    }
}

fn restart_hint() -> &'static str {
    "restart the daemon (`jumelle daemon stop`, then `jumelle daemon start`) so it runs the \
     installed version"
}

/// Serves one verified client until it closes, stops the daemon, or misbehaves. Every
/// read has a deadline (handshake, then idle time between requests); every write too.
/// `pid` and `user_sid` come from the operating system, not from the client.
pub(crate) fn serve<S: Stream + ?Sized, H: Handler + ?Sized>(
    s: &mut S,
    handler: &H,
    pid: u32,
    user_sid: &str,
    options: &ServerOptions,
) -> Result<Ended, Error> {
    s.set_deadline(after(options.write_timeout));
    let hello = ServerHello {
        protocol: IPC_PROTOCOL,
        version: crate::VERSION.to_owned(),
        busy: false,
    };
    s.write_all(MAGIC)
        .and_then(|()| write_json(s, &hello))
        .map_err(|e| io_error(e, "sending the handshake"))?;

    s.set_deadline(after(options.handshake_timeout));
    let mut magic = [0u8; 8];
    s.read_exact(&mut magic)
        .map_err(|e| io_error(e, "waiting for the client's handshake"))?;
    if &magic != MAGIC {
        return Err(Error::Protocol(format!(
            "the client sent {magic:02x?}, not the jumelle IPC magic"
        )));
    }
    let frame = read_frame(s).map_err(|e| frame_error(e, "waiting for the client's handshake"))?;
    let theirs: ClientHello = serde_json::from_slice(&frame)
        .map_err(|e| Error::Protocol(format!("malformed client handshake: {e}")))?;
    if !valid_version(&theirs.version) {
        return Err(Error::Protocol(
            "the client's version string is not printable ASCII of at most 64 bytes".into(),
        ));
    }
    let compatible = theirs.protocol == IPC_PROTOCOL && theirs.version == crate::VERSION;
    let client = ClientInfo {
        pid,
        user_sid: user_sid.to_owned(),
        version: theirs.version,
        protocol: theirs.protocol,
    };

    loop {
        s.set_deadline(after(options.idle_timeout));
        let frame = match read_frame(s) {
            Ok(f) => f,
            Err(FrameError::Closed) => return Ok(Ended::Closed),
            Err(FrameError::TooLarge(n)) => {
                let message =
                    format!("a request of {n} bytes exceeds the {MAX_FRAME} bytes allowed");
                let refusal = Reply::error(ReplyKind::InvalidRequest, &message);
                if send(s, &refusal, options).is_ok() {
                    linger(s, options.write_timeout);
                }
                return Err(Error::Protocol(message));
            }
            Err(FrameError::Io(e)) => return Err(io_error(e, "waiting for a request")),
        };
        let request = match decode_request(&frame) {
            Ok(r) => r,
            Err(DecodeError::Unknown(name)) => {
                let message = format!(
                    "this jumelle daemon (version {}) does not know the request `{}`: {}",
                    crate::VERSION,
                    printable(&name),
                    restart_hint()
                );
                send(s, &Reply::error(ReplyKind::Unsupported, message), options)?;
                continue;
            }
            Err(DecodeError::Invalid(e)) => {
                let message = format!("malformed request: {}", printable(&e));
                send(
                    s,
                    &Reply::error(ReplyKind::InvalidRequest, message),
                    options,
                )?;
                continue;
            }
        };
        if let Err(e) = request.validate() {
            send(s, &Reply::error(ReplyKind::InvalidRequest, e), options)?;
            continue;
        }
        if !compatible && !request.crosses_versions() {
            let message = format!(
                "the jumelle daemon runs version {} (IPC protocol {}) and this command version \
                 {} (IPC protocol {}): {}",
                crate::VERSION,
                IPC_PROTOCOL,
                client.version,
                client.protocol,
                restart_hint()
            );
            send(
                s,
                &Reply::error(ReplyKind::VersionMismatch, message),
                options,
            )?;
            continue;
        }
        let stop = request == Request::Stop;
        let reply = match request {
            Request::Ping => Reply::ok("the jumelle daemon is running").with_body(&Pong {
                pid: std::process::id(),
                version: crate::VERSION.to_owned(),
                protocol: IPC_PROTOCOL,
            }),
            request => {
                let name = request.name();
                catch_unwind(AssertUnwindSafe(|| handler.handle(request, client.clone())))
                    .unwrap_or_else(|_| {
                        handler.event(ServerEvent::HandlerPanicked { pid, request: name });
                        Reply::error(
                            ReplyKind::Internal,
                            format!("the daemon failed while handling `{name}` (a bug)"),
                        )
                    })
            }
        };
        send(s, &reply, options)?;
        if stop && reply.is_success() {
            linger(s, options.write_timeout);
            return Ok(Ended::Stop);
        }
    }
}

/// Sends a reply, replaced by an `Internal` failure if it does not fit in a frame.
fn send<S: Stream + ?Sized>(
    s: &mut S,
    reply: &Reply,
    options: &ServerOptions,
) -> Result<(), Error> {
    s.set_deadline(after(options.write_timeout));
    let mut body = serde_json::to_vec(reply).map_err(|e| Error::Protocol(e.to_string()))?;
    if body.len() > MAX_FRAME {
        let fallback = Reply::error(
            ReplyKind::Internal,
            format!(
                "the reply of {} bytes exceeds the {MAX_FRAME} bytes allowed (a bug)",
                body.len()
            ),
        );
        body = serde_json::to_vec(&fallback).map_err(|e| Error::Protocol(e.to_string()))?;
    }
    write_frame(s, &body).map_err(|e| io_error(e, "sending a reply"))
}

/// What the server said about itself in the handshake.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Hello {
    pub protocol: u32,
    pub version: String,
}

/// The client half of the handshake, all within `deadline`. [`Error::Closed`] means the
/// daemon closed the connection before its hello: it was overloaded, or did not accept
/// this process.
pub(crate) fn client_handshake<S: Stream + ?Sized>(
    s: &mut S,
    deadline: Option<Instant>,
) -> Result<Hello, Error> {
    s.set_deadline(deadline);
    if let Err(e) = s
        .write_all(MAGIC)
        .and_then(|()| write_json(s, &ClientHello::ours()))
    {
        return Err(io_error(e, "sending the handshake"));
    }
    let mut magic = [0u8; 8];
    if let Err(e) = s.read_exact(&mut magic) {
        return Err(io_error(e, "waiting for the daemon's handshake"));
    }
    if &magic != MAGIC {
        return Err(Error::Protocol(format!(
            "the pipe answered {magic:02x?}: the process serving it is not a jumelle daemon"
        )));
    }
    let frame = read_frame(s).map_err(|e| frame_error(e, "waiting for the daemon's handshake"))?;
    let hello: ServerHello = serde_json::from_slice(&frame)
        .map_err(|e| Error::Protocol(format!("malformed daemon handshake: {e}")))?;
    if !valid_version(&hello.version) {
        return Err(Error::Protocol(
            "the daemon's version string is not printable ASCII of at most 64 bytes".into(),
        ));
    }
    if hello.busy {
        return Err(Error::Busy);
    }
    Ok(Hello {
        protocol: hello.protocol,
        version: hello.version,
    })
}

/// Sends one request and reads its reply, within `deadline`.
pub(crate) fn client_request<S: Stream + ?Sized>(
    s: &mut S,
    request: &Request,
    deadline: Option<Instant>,
) -> Result<Reply, Error> {
    s.set_deadline(deadline);
    let body = serde_json::to_vec(request).map_err(|e| Error::Protocol(e.to_string()))?;
    if body.len() > MAX_FRAME {
        return Err(Error::Protocol(format!(
            "the request of {} bytes exceeds the {MAX_FRAME} bytes allowed",
            body.len()
        )));
    }
    write_frame(s, &body).map_err(|e| io_error(e, "sending the request"))?;
    let frame = read_frame(s).map_err(|e| frame_error(e, "waiting for the daemon's reply"))?;
    decode_reply(&frame).map_err(|e| Error::Protocol(format!("malformed reply: {e}")))
}

/// An in-memory stream: reads from a fixed input, records what is written. Deadlines are
/// ignored (input never blocks).
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) struct MemStream {
    input: io::Cursor<Vec<u8>>,
    pub output: Vec<u8>,
}

#[cfg(any(test, feature = "fuzzing"))]
impl MemStream {
    pub fn new(input: Vec<u8>) -> Self {
        Self {
            input: io::Cursor::new(input),
            output: Vec::new(),
        }
    }
}

#[cfg(any(test, feature = "fuzzing"))]
impl Read for MemStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.input.read(buf)
    }
}

#[cfg(any(test, feature = "fuzzing"))]
impl Write for MemStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.output.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(any(test, feature = "fuzzing"))]
impl Stream for MemStream {
    fn set_deadline(&mut self, _deadline: Option<Instant>) {}
}

/// Encodes what a client sends: magic, hello, then the given requests.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn client_bytes(hello: &ClientHello, requests: &[Request]) -> Vec<u8> {
    let mut out = MemStream::new(Vec::new());
    let _ = out.write_all(MAGIC);
    let _ = write_json(&mut out, hello);
    for r in requests {
        let _ = write_json(&mut out, r);
    }
    out.output
}

/// Encodes what a server sends: magic, hello, then the given replies.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn server_bytes(version: &str, replies: &[Reply]) -> Vec<u8> {
    let mut out = MemStream::new(Vec::new());
    let _ = out.write_all(MAGIC);
    let _ = write_json(
        &mut out,
        &ServerHello {
            protocol: IPC_PROTOCOL,
            version: version.to_owned(),
            busy: false,
        },
    );
    for r in replies {
        let _ = write_json(&mut out, r);
    }
    out.output
}
