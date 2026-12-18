//! The lab's own framing: `u8 kind | u32 length (LE) | payload`, with bounded lengths.
//!
//! This is deliberately **not** the production wire format. Production keeps its own magic
//! and version; a real adoption would extend that format (see the results document).

use std::io::{self, BufReader, BufWriter, Read, Write};

/// Stream magic; the last byte is the lab protocol version.
pub const MAGIC: &[u8; 8] = b"JSLAB\0\0\x01";
/// Size of the data frames, as in production.
pub const CHUNK: usize = 256 << 10;
/// Largest payload a frame may carry (bounds what a hostile peer can make us allocate).
pub const MAX_FRAME: usize = 1 << 20;
/// Extents per `EXTENTS` frame (16 bytes each).
pub const EXTENTS_PER_FRAME: usize = 4096;

pub const KIND_CTRL: u8 = 1;
pub const KIND_DATA: u8 = 2;
pub const KIND_EXTENTS: u8 = 3;
pub const KIND_END: u8 = 4;

pub fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Writes frames and counts every byte it hands to the stream (headers included).
pub struct FrameWriter<W: Write> {
    out: BufWriter<W>,
    /// Bytes written to the stream so far.
    pub bytes: u64,
}

impl<W: Write> FrameWriter<W> {
    pub fn new(out: W) -> Self {
        Self {
            out: BufWriter::with_capacity(CHUNK + 64, out),
            bytes: 0,
        }
    }

    pub fn raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.bytes += bytes.len() as u64;
        Ok(())
    }

    pub fn frame(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        if payload.len() > MAX_FRAME {
            return Err(invalid("frame payload too large"));
        }
        let mut header = [0u8; 5];
        header[0] = kind;
        header[1..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
        self.raw(&header)?;
        self.raw(payload)
    }

    /// Sends a control message and flushes, so the other side can act on it.
    pub fn ctrl(&mut self, payload: &[u8]) -> io::Result<()> {
        self.frame(KIND_CTRL, payload)?;
        self.flush()
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

impl FrameWriter<Vec<u8>> {
    /// The bytes written so far (in-memory writers, for tests).
    pub fn into_inner_for_test(self) -> Vec<u8> {
        self.out.into_inner().unwrap_or_default()
    }
}

/// Reads frames and counts every byte it takes from the stream.
pub struct FrameReader<R: Read> {
    inp: BufReader<R>,
    /// Bytes read from the stream so far.
    pub bytes: u64,
}

impl<R: Read> FrameReader<R> {
    pub fn new(inp: R) -> Self {
        Self {
            inp: BufReader::with_capacity(CHUNK + 64, inp),
            bytes: 0,
        }
    }

    pub fn raw(&mut self, buf: &mut [u8]) -> io::Result<()> {
        self.inp.read_exact(buf)?;
        self.bytes += buf.len() as u64;
        Ok(())
    }

    /// Reads one frame into `payload` (replacing its content) and returns its kind.
    pub fn next(&mut self, payload: &mut Vec<u8>) -> io::Result<u8> {
        let mut header = [0u8; 5];
        self.raw(&mut header)?;
        let len = u32::from_le_bytes([header[1], header[2], header[3], header[4]]) as usize;
        if len > MAX_FRAME {
            return Err(invalid(format!("frame of {len} bytes exceeds the limit")));
        }
        payload.clear();
        let got = (&mut self.inp).take(len as u64).read_to_end(payload)?;
        if got != len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.bytes += len as u64;
        Ok(header[0])
    }

    /// Reads a frame that must be a control message.
    pub fn next_ctrl(&mut self, payload: &mut Vec<u8>) -> io::Result<()> {
        match self.next(payload)? {
            KIND_CTRL => Ok(()),
            other => Err(invalid(format!(
                "expected a control frame, got kind {other}"
            ))),
        }
    }
}

/// Little-endian message encoder.
#[derive(Default)]
pub struct Enc(pub Vec<u8>);

impl Enc {
    pub fn op(op: u8) -> Self {
        Self(vec![op])
    }
    pub fn u8(mut self, v: u8) -> Self {
        self.0.push(v);
        self
    }
    pub fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    pub fn u64(mut self, v: u64) -> Self {
        self.0.extend_from_slice(&v.to_le_bytes());
        self
    }
    /// Length-prefixed (u16) bytes; at most 1 KiB.
    pub fn bytes(mut self, v: &[u8]) -> Self {
        debug_assert!(v.len() <= 1024);
        let v = &v[..v.len().min(1024)];
        self.0.extend_from_slice(&(v.len() as u16).to_le_bytes());
        self.0.extend_from_slice(v);
        self
    }
    pub fn raw(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }
}

/// Bounds-checked decoder: every read can fail, nothing panics.
pub struct Dec<'a>(pub &'a [u8]);

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return Err(invalid("message too short"));
        }
        let (head, tail) = self.0.split_at(n);
        self.0 = tail;
        Ok(head)
    }
    pub fn u8(&mut self) -> io::Result<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> io::Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    pub fn u64(&mut self) -> io::Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
    pub fn bytes(&mut self) -> io::Result<&'a [u8]> {
        let b = self.take(2)?;
        let n = u16::from_le_bytes([b[0], b[1]]) as usize;
        if n > 1024 {
            return Err(invalid("string too long"));
        }
        self.take(n)
    }
    pub fn array32(&mut self) -> io::Result<[u8; 32]> {
        let b = self.take(32)?;
        let mut a = [0u8; 32];
        a.copy_from_slice(b);
        Ok(a)
    }
    pub fn rest(&mut self) -> &'a [u8] {
        std::mem::take(&mut self.0)
    }
}
