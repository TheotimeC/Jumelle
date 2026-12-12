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
//!
//! Lists that can be long (manifests, plans) are sent as several messages of at most
//! [`LIST_CHUNK`] items, terminated by an empty one, so no message has to hold a whole
//! tree.

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    io::{self, BufReader, BufWriter, Read, Write},
    sync::{Arc, Mutex, MutexGuard},
};

/// Protocol magic. The last byte is the protocol version.
pub(crate) const MAGIC: &[u8; 8] = b"JUMELLE2";
/// Protocol version carried by [`MAGIC`].
pub(crate) const PROTOCOL: u8 = 2;
const MAGIC_PREFIX: &[u8; 7] = b"JUMELLE";
/// Size of the data frames files are streamed in.
pub(crate) const CHUNK: usize = 256 << 10;
const MAX_MESSAGE: usize = 16 << 20;
/// Items per list message. Paths are bounded to 4 KiB, so a list message stays under
/// [`MAX_MESSAGE`].
pub(crate) const LIST_CHUNK: usize = 2048;

const MESSAGE: u8 = 1;
const DATA: u8 = 2;
const END: u8 = 3;
const KEEPALIVE: u8 = 4;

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
                 install the jumelle-peer built from the same release",
                hello[7] as char, MAGIC[7] as char
            ),
        ));
    }
    Err(invalid(format!(
        "unexpected bytes {hello:02x?} from the peer: is the peer path pointing to jumelle-peer?"
    )))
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
}

impl FrameReader {
    pub fn new(input: Box<dyn Read + Send>) -> Self {
        Self {
            input: BufReader::with_capacity(CHUNK + 64, input),
            payload: Vec::with_capacity(CHUNK),
        }
    }

    pub fn read_magic(&mut self) -> io::Result<()> {
        let mut hello = [0; 8];
        self.input.read_exact(&mut hello)?;
        check_magic(&hello)
    }

    /// Reads the next frame, or `None` on a clean end of stream between frames.
    pub fn next(&mut self) -> io::Result<Option<Frame>> {
        loop {
            let mut header = [0u8; 5];
            match self.input.read(&mut header[..1])? {
                0 => return Ok(None),
                _ => self.input.read_exact(&mut header[1..])?,
            }
            let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
            let limit = match header[0] {
                MESSAGE => MAX_MESSAGE,
                DATA => CHUNK,
                END => 64 << 10,
                KEEPALIVE => 0,
                kind => return Err(invalid(format!("unknown frame kind {kind}"))),
            };
            if len > limit {
                return Err(invalid(format!("frame of {len} bytes exceeds {limit}")));
            }
            self.payload.resize(len, 0);
            self.input.read_exact(&mut self.payload)?;
            return Ok(Some(match header[0] {
                MESSAGE => Frame::Message,
                DATA => Frame::Data,
                END => Frame::End(decode(&self.payload)?),
                _ => continue,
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
        loop {
            let chunk: Vec<T> = self.message()?;
            if chunk.is_empty() {
                return Ok(all);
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
        assert!(
            check_magic(b"JUMELLE1")
                .unwrap_err()
                .to_string()
                .contains("protocol 1")
        );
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
}
