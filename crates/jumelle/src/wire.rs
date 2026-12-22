//! Wire format shared by the controller and the peer.
//!
//! The stream starts with an 8-byte magic that carries the protocol version, so a
//! controller can tell an outdated peer apart from garbage. Everything after it is a
//! sequence of frames:
//!
//! ```text
//! u8 kind | u32 length (little endian) | payload
//! ```
//!
//! * `MESSAGE`: a postcard-encoded control message.
//! * `DATA`: up to [`CHUNK`] bytes of the file currently being transferred.
//! * `END`: closes the current file; the payload is a postcard [`FileEnd`].
//! * `KEEPALIVE`: empty; skipped by readers. Lets a busy peer prove it is alive.
//! * `HINT`: a [`Pending`] set of directories that changed on the peer's side, sent by a
//!   watching peer whenever it likes (also between rounds). Readers collect hints on the
//!   side; they never interrupt what is being read.
//! * `PONG`: the answer to [`Request::Ping`](crate::protocol::Request::Ping), sent only
//!   while the peer is idle. It lets the controller end a blocking idle read.
//!
//! Lists that can be long (manifests, plans) are sent as several messages of at most
//! [`LIST_CHUNK`] items, terminated by an empty one, so no message has to hold a whole
//! tree.

use crate::scope::Pending;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// Protocol magic. The last byte is the protocol version.
pub(crate) const MAGIC: &[u8; 8] = b"JUMELLE4";
/// Protocol version carried by [`MAGIC`]. 3 added change hints, targeted rounds and
/// `Request::Watch`/`Ping`. 4 added the peer's folders and tree identity to its manifest,
/// and displacements, folder removals and creations to a round (ADR 0011). Versions are
/// not compatible with each other: the peer must be updated with the controller.
pub(crate) const PROTOCOL: u8 = 4;
const MAGIC_PREFIX: &[u8; 7] = b"JUMELLE";
/// Size of the data frames files are streamed in.
pub(crate) const CHUNK: usize = 256 << 10;
const MAX_MESSAGE: usize = 16 << 20;
/// Items per list message. Paths are bounded to 4 KiB, so a list message stays under
/// [`MAX_MESSAGE`].
pub(crate) const LIST_CHUNK: usize = 2048;
/// Most encoded bytes one list may take, whatever its item limit: a hostile peer could
/// otherwise make the controller hold `limit / LIST_CHUNK` messages of 16 MiB each (8 GiB
/// for a million entries). A real manifest of a million files is about 250 MiB.
const MAX_LIST_BYTES: usize = 1 << 30;

/// How many idle timeouts a controller waits for an answer while the peer sends only
/// keepalives and hints (30 minutes with the default 120 s): long enough for a peer to
/// scan and hash a very large folder before its manifest, short enough that a peer that
/// only pretends to work cannot hold a session forever.
pub(crate) const PATIENCE_FACTOR: u32 = 15;

const MESSAGE: u8 = 1;
const DATA: u8 = 2;
const END: u8 = 3;
const KEEPALIVE: u8 = 4;
const HINT: u8 = 5;
const PONG: u8 = 6;

pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// How the sender closes a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) enum FileEnd {
    /// Every byte was sent. The receiver still checks length and hash.
    Complete,
    /// The sender could not read the file (or it changed); no usable data was sent.
    Failed(String),
}

/// Checks the magic sent first by a peer, with a precise message on mismatch.
pub(crate) fn check_magic(hello: &[u8; 8]) -> io::Result<()> {
    if hello == MAGIC {
        return Ok(());
    }
    if hello.starts_with(MAGIC_PREFIX) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "the Linux peer speaks protocol {} but this controller speaks protocol {}: \
                 run `jumelle install-peer` to install the jumelle-peer built from the \
                 same release",
                hello[7] as char, MAGIC[7] as char
            ),
        ));
    }
    Err(invalid(format!(
        "unexpected bytes {hello:02x?} from the peer: is the peer path pointing to jumelle-peer?"
    )))
}

/// Most bytes read after a wrong magic to show the message `wsl.exe` printed instead.
const MAX_WSL_MESSAGE: u64 = 4096;
/// Most characters of that message shown.
const MAX_WSL_MESSAGE_CHARS: usize = 400;

/// [`check_magic`], and when the bytes are text in UTF-16LE (how `wsl.exe` prints its own
/// messages on the peer's stdout, "the distribution does not exist" for one), reads at
/// most [`MAX_WSL_MESSAGE`] more bytes of `rest` and reports that message, bounded and
/// sanitized, instead of the bytes.
pub(crate) fn check_magic_or_message(hello: &[u8; 8], rest: &mut dyn Read) -> io::Result<()> {
    let refused = match check_magic(hello) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    let utf16_text = hello.as_chunks::<2>().0.iter().all(|[c, high]| {
        *high == 0 && (c.is_ascii_graphic() || matches!(c, b' ' | b'\t' | b'\r' | b'\n'))
    });
    if !utf16_text {
        return Err(refused);
    }
    let mut said = hello.to_vec();
    // A read error keeps what was read before it, which is all there is to show.
    let _ = rest.take(MAX_WSL_MESSAGE).read_to_end(&mut said);
    Err(invalid(wsl_message(&said)))
}

/// The error text for a message `wsl.exe` printed instead of starting the peer.
fn wsl_message(said: &[u8]) -> String {
    let text = process_text(said);
    let text: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_WSL_MESSAGE_CHARS)
        .collect();
    format!(
        "wsl.exe: {} (check --distro, or `distro` in jumelle.toml; `wsl -l` lists \
         distributions)",
        crate::report::printable(&text)
    )
}

/// What a process printed, as text: `wsl.exe` prints its own messages in UTF-16LE,
/// programs inside WSL in UTF-8. Trimmed, not sanitized: pass it through
/// [`printable`](crate::printable) before showing it.
pub fn process_text(bytes: &[u8]) -> String {
    let zeros = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
    if bytes.len() >= 4 && zeros * 2 >= bytes.len() / 2 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units).trim().to_owned()
    } else {
        String::from_utf8_lossy(bytes).trim().to_owned()
    }
}

pub(crate) struct FrameWriter {
    out: BufWriter<Box<dyn Write + Send>>,
    scratch: Vec<u8>,
}

/// A frame writer that several threads (data sender, keepalive) can share.
#[derive(Clone)]
pub(crate) struct SharedWriter(Arc<Mutex<FrameWriter>>);

impl SharedWriter {
    pub fn new(out: Box<dyn Write + Send>) -> Self {
        Self(Arc::new(Mutex::new(FrameWriter {
            out: BufWriter::with_capacity(CHUNK + 64, out),
            scratch: Vec::new(),
        })))
    }

    pub fn lock(&self) -> MutexGuard<'_, FrameWriter> {
        // A poisoned lock means another thread panicked mid-frame: the stream is unusable
        // either way, and the caller reports the I/O error that follows.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn message<T: Serialize>(&self, value: &T) -> io::Result<()> {
        let mut w = self.lock();
        w.message(value)?;
        w.flush()
    }

    pub fn list<T: Serialize>(&self, items: &[T]) -> io::Result<()> {
        let mut w = self.lock();
        for chunk in items.chunks(LIST_CHUNK) {
            w.message(&chunk)?;
        }
        w.message::<&[T]>(&&[][..])?;
        w.flush()
    }

    pub fn keepalive(&self) -> io::Result<()> {
        let mut w = self.lock();
        w.frame(KEEPALIVE, &[])?;
        w.flush()
    }

    /// Tells the other side which directories changed.
    pub fn hint(&self, pending: &Pending) -> io::Result<()> {
        let bytes = postcard::to_stdvec(pending).map_err(|e| invalid(e.to_string()))?;
        if bytes.len() > MAX_MESSAGE {
            return Err(invalid("hint too large"));
        }
        let mut w = self.lock();
        w.frame(HINT, &bytes)?;
        w.flush()
    }

    /// Answers a ping.
    pub fn pong(&self) -> io::Result<()> {
        let mut w = self.lock();
        w.frame(PONG, &[])?;
        w.flush()
    }

    /// Sends the protocol magic. Must be the first bytes of the peer's stream.
    pub fn magic(&self) -> io::Result<()> {
        let mut w = self.lock();
        w.out.write_all(MAGIC)?;
        w.flush()
    }

    /// Flushes and closes the underlying stream, so the other side sees end of stream.
    pub fn close(&self) {
        let mut w = self.lock();
        let _ = w.flush();
        let old = std::mem::replace(
            &mut w.out,
            BufWriter::new(Box::new(io::sink()) as Box<dyn Write + Send>),
        );
        if let Ok(mut inner) = old.into_inner() {
            let _ = inner.flush();
        }
    }
}

impl FrameWriter {
    fn frame(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let len = u32::try_from(payload.len()).map_err(|_| invalid("frame too large"))?;
        let mut header = [0; 5];
        header[0] = kind;
        header[1..].copy_from_slice(&len.to_le_bytes());
        self.out.write_all(&header)?;
        self.out.write_all(payload)
    }

    pub fn message<T: Serialize + ?Sized>(&mut self, value: &T) -> io::Result<()> {
        let mut scratch = std::mem::take(&mut self.scratch);
        scratch.clear();
        let bytes = postcard::to_io(value, scratch).map_err(|e| invalid(e.to_string()))?;
        if bytes.len() > MAX_MESSAGE {
            return Err(invalid("message too large"));
        }
        let result = self.frame(MESSAGE, &bytes);
        self.scratch = bytes;
        result
    }

    pub fn data(&mut self, bytes: &[u8]) -> io::Result<()> {
        debug_assert!(!bytes.is_empty() && bytes.len() <= CHUNK);
        self.frame(DATA, bytes)
    }

    pub fn end(&mut self, end: &FileEnd) -> io::Result<()> {
        let bytes = postcard::to_stdvec(end).map_err(|e| invalid(e.to_string()))?;
        self.frame(END, &bytes)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

/// A frame read from the stream. Keepalives never surface.
pub(crate) enum Frame {
    Message,
    Data,
    End(FileEnd),
}

pub(crate) struct FrameReader {
    input: BufReader<Box<dyn Read + Send>>,
    /// Payload of the last `Message` or `Data` frame.
    pub payload: Vec<u8>,
    /// Hints received since the last [`take_hints`](FrameReader::take_hints), merged.
    hints: Pending,
    /// Since when an answer is awaited (see [`Waiting`]).
    waiting: Arc<Waiting>,
    /// How long keepalives and hints alone may put an awaited answer off; `None` forever.
    patience: Option<Duration>,
}

/// The error of a wait that keepalives and hints put off past the patience: its own type,
/// so that the transport does not take it for a stalled pipe.
#[derive(Debug)]
pub(crate) struct OutOfPatience(String);

impl std::fmt::Display for OutOfPatience {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for OutOfPatience {}

/// Since when a reader has been waiting for an answer: a frame other than a keepalive or
/// a hint, which prove the other side alive but not that it makes progress. Shared with
/// whoever may have to stop a session whose peer never answers.
#[derive(Default)]
pub(crate) struct Waiting(Mutex<WaitClock>);

#[derive(Default)]
struct WaitClock {
    /// Since when the current wait lasts.
    since: Option<Instant>,
    /// Time spent in the waits that ended.
    done: Duration,
}

impl Waiting {
    fn clock(&self) -> MutexGuard<'_, WaitClock> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An answer is awaited from now on.
    pub fn begin(&self) {
        let mut clock = self.clock();
        if let Some(since) = clock.since.replace(Instant::now()) {
            clock.done += since.elapsed();
        }
    }

    /// The answer came (or the wait ended otherwise).
    pub fn end(&self) {
        let mut clock = self.clock();
        if let Some(since) = clock.since.take() {
            clock.done += since.elapsed();
        }
    }

    /// How long the current wait has lasted; `None` when nothing is awaited.
    pub fn elapsed(&self) -> Option<Duration> {
        self.clock().since.map(|since| since.elapsed())
    }

    /// Time spent waiting so far, in all waits together (the current one included):
    /// never decreases.
    pub fn total(&self) -> Duration {
        let clock = self.clock();
        clock.done + clock.since.map_or(Duration::ZERO, |since| since.elapsed())
    }
}

/// What an idle controller waits for.
pub(crate) enum Idle {
    Hint,
    Pong,
}

impl FrameReader {
    pub fn new(input: Box<dyn Read + Send>) -> Self {
        Self {
            input: BufReader::with_capacity(CHUNK + 64, input),
            payload: Vec::with_capacity(CHUNK),
            hints: Pending::default(),
            waiting: Arc::default(),
            patience: None,
        }
    }

    /// Fails a wait for an answer that keepalives and hints alone have put off for longer
    /// than `patience` (a peer can otherwise hold a round forever while looking alive).
    pub fn with_patience(mut self, patience: Option<Duration>) -> Self {
        self.patience = patience;
        self
    }

    /// The reader's wait clock, for a watcher on another thread.
    pub fn waiting(&self) -> Arc<Waiting> {
        self.waiting.clone()
    }

    /// Fails if the current wait has lasted longer than the patience allows.
    fn check_patience(&self) -> io::Result<()> {
        if let (Some(limit), Some(waited)) = (self.patience, self.waiting.elapsed())
            && waited > limit
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                OutOfPatience(format!(
                    "the peer kept the connection alive for {}s without answering (the limit \
                     is {PATIENCE_FACTOR} times `idle-timeout`). A first scan of a very large \
                     WSL folder can take that long, and starts over with every new peer: \
                     raise `idle-timeout` in jumelle.toml, or set it to \"none\"",
                    waited.as_secs()
                )),
            ));
        }
        Ok(())
    }

    /// The hints that arrived (in any read) since the last call.
    pub fn take_hints(&mut self) -> Pending {
        std::mem::take(&mut self.hints)
    }

    fn absorb_hint(&mut self) -> io::Result<()> {
        let mut hint: Pending = decode(&self.payload)?;
        hint.sanitize();
        self.hints.merge(&hint);
        Ok(())
    }

    /// Reads one frame header and payload, and returns the frame kind. `None` is a clean
    /// end of stream between frames.
    fn frame(&mut self) -> io::Result<Option<u8>> {
        let mut header = [0u8; 5];
        match self.input.read(&mut header[..1])? {
            0 => return Ok(None),
            _ => self.input.read_exact(&mut header[1..])?,
        }
        let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
        let limit = match header[0] {
            MESSAGE | HINT => MAX_MESSAGE,
            DATA => CHUNK,
            END => 64 << 10,
            KEEPALIVE | PONG => 0,
            kind => return Err(invalid(format!("unknown frame kind {kind}"))),
        };
        if len > limit {
            return Err(invalid(format!("frame of {len} bytes exceeds {limit}")));
        }
        self.payload.resize(len, 0);
        self.input.read_exact(&mut self.payload)?;
        Ok(Some(header[0]))
    }

    /// Waits, while no round is running, for the peer to say something: a hint or the
    /// answer to a ping. Anything else is a protocol violation. Once the ping is sent
    /// (the caller starts the [`waiting`](Self::waiting) clock), keepalives and hints may
    /// put the pong off for the patience at most.
    pub fn idle(&mut self) -> io::Result<Idle> {
        loop {
            match self.frame()? {
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "the other side closed the connection",
                    ));
                }
                Some(KEEPALIVE) => self.check_patience()?,
                Some(HINT) => {
                    self.absorb_hint()?;
                    self.check_patience()?;
                    return Ok(Idle::Hint);
                }
                Some(PONG) => {
                    self.waiting.end();
                    return Ok(Idle::Pong);
                }
                Some(_) => return Err(invalid("unexpected data from an idle peer")),
            }
        }
    }

    pub fn read_magic(&mut self) -> io::Result<()> {
        let mut hello = [0; 8];
        self.input.read_exact(&mut hello)?;
        check_magic_or_message(&hello, &mut self.input)
    }

    /// Reads the next frame, or `None` on a clean end of stream between frames. Keepalives
    /// and pongs never surface, and hints are set aside; they may not put the frame off
    /// for longer than the patience.
    pub fn next(&mut self) -> io::Result<Option<Frame>> {
        self.waiting.begin();
        let next = self.next_frame();
        self.waiting.end();
        next
    }

    fn next_frame(&mut self) -> io::Result<Option<Frame>> {
        loop {
            return Ok(Some(match self.frame()? {
                None => return Ok(None),
                Some(MESSAGE) => Frame::Message,
                Some(DATA) => Frame::Data,
                Some(END) => Frame::End(decode(&self.payload)?),
                Some(HINT) => {
                    self.absorb_hint()?;
                    self.check_patience()?;
                    continue;
                }
                Some(_) => {
                    self.check_patience()?;
                    continue;
                }
            }));
        }
    }

    /// Reads one control message, failing on end of stream.
    pub fn message<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        match self.next()? {
            Some(Frame::Message) => decode(&self.payload),
            Some(_) => Err(invalid("expected a control message")),
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the other side closed the connection",
            )),
        }
    }

    /// Reads one control message, or `None` on a clean end of stream.
    pub fn message_or_eof<T: DeserializeOwned>(&mut self) -> io::Result<Option<T>> {
        match self.next()? {
            Some(Frame::Message) => decode(&self.payload).map(Some),
            Some(_) => Err(invalid("expected a control message")),
            None => Ok(None),
        }
    }

    /// Reads a list sent by [`SharedWriter::list`], refusing more than `limit` items.
    pub fn list<T: DeserializeOwned>(&mut self, limit: usize) -> io::Result<Vec<T>> {
        let mut all = Vec::new();
        let mut bytes = 0usize;
        loop {
            let chunk: Vec<T> = self.message()?;
            if chunk.is_empty() {
                return Ok(all);
            }
            bytes = bytes.saturating_add(self.payload.len());
            if bytes > MAX_LIST_BYTES {
                return Err(invalid(format!(
                    "list exceeds {} MiB",
                    MAX_LIST_BYTES >> 20
                )));
            }
            if chunk.len() > LIST_CHUNK || all.len() + chunk.len() > limit {
                return Err(invalid(format!("list exceeds {limit} items")));
            }
            all.extend(chunk);
        }
    }
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> io::Result<T> {
    let (value, rest) = postcard::take_from_bytes(bytes).map_err(|e| invalid(e.to_string()))?;
    if !rest.is_empty() {
        return Err(invalid("trailing message bytes"));
    }
    Ok(value)
}

pub(crate) fn random<const N: usize>() -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes)
}

/// Mutual proof of knowledge of the bootstrap key over fresh nonces (TCP transport).
pub(crate) fn authenticate(
    stream: &mut std::net::TcpStream,
    key: &[u8; 32],
    server: bool,
) -> io::Result<()> {
    let own: [u8; 32] = random()?;
    stream.write_all(&own)?;
    let mut other = [0; 32];
    stream.read_exact(&mut other)?;
    let (client, peer) = if server { (other, own) } else { (own, other) };
    let proof = |role: u8| {
        let mut h = blake3::Hasher::new_keyed(key);
        h.update(&[role]);
        h.update(&client);
        h.update(&peer);
        h.finalize()
    };
    stream.write_all(proof(server as u8).as_bytes())?;
    let mut received = [0; 32];
    stream.read_exact(&mut received)?;
    // `blake3::Hash` equality is constant time.
    if blake3::Hash::from_bytes(received) != proof((!server) as u8) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "peer authentication failed",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpListener, TcpStream};

    #[test]
    fn different_bootstrap_keys_are_rejected_by_both_ends() -> io::Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        std::thread::scope(|scope| {
            let peer = scope.spawn(|| {
                let (mut stream, _) = listener.accept()?;
                authenticate(&mut stream, &[1; 32], true)
            });
            let result = authenticate(&mut TcpStream::connect(addr)?, &[2; 32], false);
            assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
            assert_eq!(
                peer.join().unwrap().unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            Ok(())
        })
    }

    #[test]
    fn frames_round_trip_and_keepalives_are_invisible() -> io::Result<()> {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let w = SharedWriter::new(Box::new(Sink(buffer.clone())));
        w.keepalive()?;
        let items: Vec<u32> = (0..5000).collect();
        w.list(&items)?;
        {
            let mut g = w.lock();
            g.data(b"hello")?;
            g.end(&FileEnd::Complete)?;
            g.flush()?;
        }
        w.keepalive()?;
        let bytes = buffer.lock().unwrap().clone();
        let mut r = FrameReader::new(Box::new(io::Cursor::new(bytes)));
        assert_eq!(r.list::<u32>(10_000)?, items);
        assert!(matches!(r.next()?, Some(Frame::Data)));
        assert_eq!(r.payload, b"hello");
        assert!(matches!(r.next()?, Some(Frame::End(FileEnd::Complete))));
        assert!(r.next()?.is_none());
        Ok(())
    }

    #[test]
    fn hostile_frames_are_rejected() {
        let mut r = FrameReader::new(Box::new(io::Cursor::new(vec![2, 0xff, 0xff, 0xff, 0x7f])));
        assert!(r.next().is_err());
        let mut r = FrameReader::new(Box::new(io::Cursor::new(vec![9, 0, 0, 0, 0])));
        assert!(r.next().is_err());
        let mut r = FrameReader::new(Box::new(io::Cursor::new(vec![1, 4, 0, 0])));
        assert!(r.next().is_err(), "truncated header");
        for old in [&b"JUMELLE2", &b"JUMELLE3"] {
            let e = check_magic(old).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::Unsupported);
            let text = e.to_string();
            assert!(
                text.contains(&format!("protocol {}", old[7] as char)),
                "{text}"
            );
            assert!(text.contains("protocol 4") && text.contains("jumelle install-peer"));
        }
        assert!(check_magic(MAGIC).is_ok());
    }

    /// What `wsl.exe --distribution NoSuchDistro` printed on stdout (a French Windows),
    /// as the controller reads it in place of the magic.
    const WSL_NO_DISTRO: &[u8] = b"I\0l\0 \0n\0\x19\x20e\0x\0i\0s\0t\0e\0 \0a\0u\0c\0u\0n\0e\0 \0\
        d\0i\0s\0t\0r\0i\0b\0u\0t\0i\0o\0n\0 \0a\0v\0e\0c\0 \0l\0e\0 \0n\0o\0m\0 \0\
        f\0o\0u\0r\0n\0i\0.\0\r\0\n\0C\0o\0d\0e\0 \0d\0'\0e\0r\0r\0e\0u\0r\0\xa0\0:\0 \0\
        W\0s\0l\0/\0S\0e\0r\0v\0i\0c\0e\0/\0W\0S\0L\0_\0E\0_\0D\0I\0S\0T\0R\0O\0_\0\
        N\0O\0T\0_\0F\0O\0U\0N\0D\0\r\0\n\0";

    #[test]
    fn a_wsl_exe_message_in_place_of_the_magic_is_shown_as_text() {
        let mut r = FrameReader::new(Box::new(io::Cursor::new(WSL_NO_DISTRO.to_vec())));
        let e = r.read_magic().unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            e.to_string(),
            "wsl.exe: Il n\u{2019}existe aucune distribution avec le nom fourni. Code \
             d'erreur : Wsl/Service/WSL_E_DISTRO_NOT_FOUND (check --distro, or `distro` \
             in jumelle.toml; `wsl -l` lists distributions)"
        );

        // Bounded: an endless UTF-16 stream is read up to the limit, shown up to its own.
        let flood: Vec<u8> = b"a\0".repeat(1 << 16);
        let mut rest = io::Cursor::new(flood[8..].to_vec());
        let hello: [u8; 8] = flood[..8].try_into().unwrap();
        let text = check_magic_or_message(&hello, &mut rest)
            .unwrap_err()
            .to_string();
        assert_eq!(rest.position(), MAX_WSL_MESSAGE);
        assert_eq!(text.matches('a').count(), MAX_WSL_MESSAGE_CHARS, "{text}");

        // Escapes and controls from the stream are neutralised.
        let mut hostile = Vec::new();
        for c in "Hello \u{1b}[31mred\u{202e}".encode_utf16() {
            hostile.extend_from_slice(&c.to_le_bytes());
        }
        let mut r = FrameReader::new(Box::new(io::Cursor::new(hostile)));
        let text = r.read_magic().unwrap_err().to_string();
        assert!(
            !text.contains('\u{1b}') && !text.contains('\u{202e}'),
            "{text}"
        );
        assert!(text.contains("\\u{1b}[31mred\\u{202e}"), "{text}");

        // Bytes that are not UTF-16 text keep the old message; so does UTF-8 text.
        for other in [&b"\x7fELF\x02\x01\x01\0"[..], b"bash: no"] {
            let mut r = FrameReader::new(Box::new(io::Cursor::new(other.to_vec())));
            let text = r.read_magic().unwrap_err().to_string();
            assert!(text.starts_with("unexpected bytes"), "{text}");
        }
    }

    #[test]
    fn process_text_decodes_utf16_and_utf8() {
        assert_eq!(
            process_text(WSL_NO_DISTRO),
            "Il n\u{2019}existe aucune distribution avec le nom fourni.\r\nCode \
             d'erreur\u{a0}: Wsl/Service/WSL_E_DISTRO_NOT_FOUND"
        );
        assert_eq!(process_text(b"  Ubuntu\n6.6.87\n"), "Ubuntu\n6.6.87");
        assert_eq!(process_text(b""), "");
    }

    #[test]
    fn hints_are_collected_aside_cleaned_and_idle_waits_for_them() -> io::Result<()> {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let w = SharedWriter::new(Box::new(Sink(buffer.clone())));
        let mut first = Pending::default();
        first.file("a/x");
        first.scope.deep.insert("../escape".into());
        w.hint(&first)?;
        w.message(&7u32)?;
        let mut second = Pending::default();
        second.new_dir("b");
        w.hint(&second)?;
        w.pong()?;
        let bytes = buffer.lock().unwrap().clone();
        let mut r = FrameReader::new(Box::new(io::Cursor::new(bytes.clone())));
        // During a round, hints never surface as frames: the message is read through them.
        assert_eq!(r.message::<u32>()?, 7);
        assert!(r.next()?.is_none());
        let hints = r.take_hints();
        assert!(hints.scope.shallow.contains("a") && hints.scope.deep.contains("b"));
        assert!(
            !hints.scope.deep.contains("../escape"),
            "hostile paths are dropped"
        );
        assert!(r.take_hints().is_empty());
        // Idle: each hint ends the wait, then the pong.
        let mut r = FrameReader::new(Box::new(io::Cursor::new(bytes)));
        assert!(matches!(r.idle()?, Idle::Hint));
        assert!(r.take_hints().scope.shallow.contains("a"));
        assert!(matches!(r.message::<u32>(), Ok(7)));
        assert!(matches!(r.idle()?, Idle::Hint));
        assert!(matches!(r.idle()?, Idle::Pong));
        assert!(r.idle().is_err(), "end of stream while idle is an error");
        // Data from an idle peer is a protocol violation.
        let mut r = FrameReader::new(Box::new(io::Cursor::new(vec![1, 1, 0, 0, 0, 7])));
        assert!(r.idle().is_err());
        Ok(())
    }

    #[test]
    fn list_limit_is_enforced() -> io::Result<()> {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl Write for Sink {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let w = SharedWriter::new(Box::new(Sink(buffer.clone())));
        w.list(&[1u8, 2, 3])?;
        let bytes = buffer.lock().unwrap().clone();
        let mut r = FrameReader::new(Box::new(io::Cursor::new(bytes)));
        assert!(r.list::<u8>(2).is_err());
        Ok(())
    }

    /// Endless keepalives, then hints, each after a short pause, as a peer that pretends
    /// to work would send them.
    struct Pretender {
        frames: u32,
    }

    impl Read for Pretender {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            std::thread::sleep(Duration::from_millis(5));
            self.frames += 1;
            let frame = if self.frames.is_multiple_of(2) {
                vec![KEEPALIVE, 0, 0, 0, 0]
            } else {
                let hint =
                    postcard::to_stdvec(&Pending::default()).map_err(|e| invalid(e.to_string()))?;
                let mut frame = vec![HINT];
                frame.extend_from_slice(&(hint.len() as u32).to_le_bytes());
                frame.extend_from_slice(&hint);
                frame
            };
            buf[..frame.len()].copy_from_slice(&frame);
            Ok(frame.len())
        }
    }

    #[test]
    fn keepalives_and_hints_put_an_answer_off_for_the_patience_at_most() {
        let patience = Some(Duration::from_millis(200));
        let reader = || FrameReader::new(Box::new(Pretender { frames: 0 })).with_patience(patience);

        let mut r = reader();
        let started = Instant::now();
        let e = r.next().err().expect("no frame ever comes");
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");
        let text = e.to_string();
        assert!(
            text.contains("idle-timeout") && text.contains("\"none\""),
            "{text}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(r.waiting().elapsed().is_none(), "the wait is over");

        // Idle: hints are what it waits for, for as long as no ping was sent...
        let mut r = reader();
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(400) {
            assert!(matches!(r.idle(), Ok(Idle::Hint)));
        }
        // ... after the ping they may not put the pong off forever.
        r.waiting().begin();
        let started = Instant::now();
        let e = loop {
            match r.idle() {
                Ok(_) => assert!(started.elapsed() < Duration::from_secs(5)),
                Err(e) => break e,
            }
        };
        assert_eq!(e.kind(), io::ErrorKind::TimedOut, "{e}");

        // Without patience a reader waits as before.
        let mut r = FrameReader::new(Box::new(io::Cursor::new(vec![KEEPALIVE, 0, 0, 0, 0])));
        assert!(r.next().unwrap().is_none());
    }
}
