//! Sending and receiving one file in the three variants.
//!
//! Stream layout of one file (all frames of [`crate::frame`]):
//!
//! ```text
//! CTRL(FILE_BEGIN: mode, logical length, extent count)
//! EXTENTS*            only in Sparse mode: (offset, length) pairs, ascending, disjoint
//! DATA*               Dense/ZeroSkip: the whole logical content in order;
//!                     Sparse: the bytes of the extents, in order
//! END(status, BLAKE3 of the logical content, sender statistics)
//! ```

use crate::{
    frame::{
        CHUNK, Dec, EXTENTS_PER_FRAME, Enc, FrameReader, FrameWriter, KIND_DATA, KIND_END,
        KIND_EXTENTS, invalid,
    },
    fsx::{self, Extent},
    hasher::LogicalHasher,
    root::unique_name,
};
use cap_std::fs::{Dir, OpenOptions};
use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    time::Instant,
};

pub const OP_FILE_BEGIN: u8 = 20;

/// How a file travels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Dense,
    ZeroSkip,
    Sparse,
}

pub const MODES: [Mode; 3] = [Mode::Dense, Mode::ZeroSkip, Mode::Sparse];

impl Mode {
    pub fn name(self) -> &'static str {
        match self {
            Mode::Dense => "dense",
            Mode::ZeroSkip => "zeroskip",
            Mode::Sparse => "sparse",
        }
    }
    pub fn from_name(name: &str) -> Option<Self> {
        MODES.into_iter().find(|m| m.name() == name)
    }
    pub fn from_u8(v: u8) -> Option<Self> {
        MODES.get(v as usize).copied()
    }
    pub fn to_u8(self) -> u8 {
        MODES.iter().position(|m| *m == self).unwrap_or(0) as u8
    }
}

/// Bounds enforced by the receiver, whatever the sender claims.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Largest logical file length accepted. A hole costs almost nothing on disk but a
    /// hash pass over zeros costs CPU: this bounds what one peer message can make us do.
    pub max_logical: u64,
    /// Most extents accepted per file.
    pub max_extents: usize,
    /// Whether the sparse variant was negotiated.
    pub allow_sparse: bool,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_logical: 16 << 30,
            max_extents: 1 << 16,
            allow_sparse: true,
        }
    }
}

/// Counters of one send or receive. Times are nanoseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Time inside BLAKE3 (data and synthesized zeros).
    pub hash_ns: u64,
    /// Time in read, write and seek system calls.
    pub io_ns: u64,
    /// Time listing extents, or scanning chunks for zeros.
    pub scan_ns: u64,
    /// Time flushing the file (durable mode).
    pub flush_ns: u64,
    /// Bytes carried by DATA frames.
    pub data_bytes: u64,
    /// Bytes read from (sender) or written to (receiver) the file.
    pub file_bytes: u64,
    /// Bytes the filesystem allocates for the file at the end.
    pub allocated: u64,
}

impl Stats {
    pub const WIRE_LEN: usize = 7 * 8;

    pub fn encode(&self, e: Enc) -> Enc {
        e.u64(self.hash_ns)
            .u64(self.io_ns)
            .u64(self.scan_ns)
            .u64(self.flush_ns)
            .u64(self.data_bytes)
            .u64(self.file_bytes)
            .u64(self.allocated)
    }

    pub fn decode(d: &mut Dec) -> io::Result<Self> {
        Ok(Self {
            hash_ns: d.u64()?,
            io_ns: d.u64()?,
            scan_ns: d.u64()?,
            flush_ns: d.u64()?,
            data_bytes: d.u64()?,
            file_bytes: d.u64()?,
            allocated: d.u64()?,
        })
    }
}

/// First message of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Begin {
    pub mode: Mode,
    pub len: u64,
    pub extents: u32,
}

impl Begin {
    pub fn encode(&self) -> Vec<u8> {
        Enc::op(OP_FILE_BEGIN)
            .u8(self.mode.to_u8())
            .u64(self.len)
            .u32(self.extents)
            .0
    }

    pub fn decode(payload: &[u8]) -> io::Result<Self> {
        let mut d = Dec(payload);
        if d.u8()? != OP_FILE_BEGIN {
            return Err(invalid("expected FILE_BEGIN"));
        }
        Ok(Self {
            mode: Mode::from_u8(d.u8()?).ok_or_else(|| invalid("unknown transfer mode"))?,
            len: d.u64()?,
            extents: d.u32()?,
        })
    }
}

fn encode_end(status: u8, hash: &[u8; 32], stats: &Stats, message: &str) -> Vec<u8> {
    let mut v = stats.encode(Enc::default().u8(status).raw(hash)).0;
    let msg = message.as_bytes();
    v.extend_from_slice(&msg[..msg.len().min(512)]);
    v
}

struct End {
    ok: bool,
    hash: [u8; 32],
    stats: Stats,
    message: String,
}

fn decode_end(payload: &[u8]) -> io::Result<End> {
    let mut d = Dec(payload);
    let status = d.u8()?;
    let hash = d.array32()?;
    let stats = Stats::decode(&mut d)?;
    Ok(End {
        ok: status == 0,
        hash,
        stats,
        message: String::from_utf8_lossy(d.rest()).into_owned(),
    })
}

fn open_read(dir: &Dir, name: &str) -> io::Result<File> {
    Ok(dir.open(name)?.into_std())
}

/// Sends `name` from `dir`. The source is opened once; its length and extents are checked
/// again after the pass, so a file that changed under the reader is reported as failed
/// instead of being sent as if it were consistent.
pub fn send_file<W: Write>(
    wr: &mut FrameWriter<W>,
    dir: &Dir,
    name: &str,
    mode: Mode,
    lim: &Limits,
) -> io::Result<Stats> {
    let mut file = open_read(dir, name)?;
    let len = file.metadata()?.len();
    if len > lim.max_logical {
        return Err(invalid("file larger than the lab limit"));
    }
    let mut st = Stats::default();
    let mut hasher = LogicalHasher::new();
    let extents = if mode == Mode::Sparse {
        let t = Instant::now();
        let e = fsx::data_extents(&file, len, lim.max_extents)?;
        st.scan_ns += t.elapsed().as_nanos() as u64;
        e
    } else {
        Vec::new()
    };
    wr.ctrl(
        &Begin {
            mode,
            len,
            extents: extents.len() as u32,
        }
        .encode(),
    )?;
    let mut raw = Vec::with_capacity(EXTENTS_PER_FRAME * 16);
    for group in extents.chunks(EXTENTS_PER_FRAME) {
        raw.clear();
        for e in group {
            raw.extend_from_slice(&e.off.to_le_bytes());
            raw.extend_from_slice(&e.len.to_le_bytes());
        }
        wr.frame(KIND_EXTENTS, &raw)?;
    }

    let mut buf = vec![0u8; CHUNK];
    let read_result = (|| -> io::Result<()> {
        if mode == Mode::Sparse {
            let mut pos = 0u64;
            for e in &extents {
                hasher.zeros(e.off - pos);
                file.seek(SeekFrom::Start(e.off))?;
                let mut left = e.len;
                while left > 0 {
                    let n = left.min(CHUNK as u64) as usize;
                    read_chunk(&mut file, &mut buf[..n], &mut st)?;
                    hasher.data(&buf[..n]);
                    wr.frame(KIND_DATA, &buf[..n])?;
                    st.data_bytes += n as u64;
                    left -= n as u64;
                }
                pos = e.off + e.len;
            }
            hasher.zeros(len - pos);
        } else {
            let mut left = len;
            while left > 0 {
                let n = left.min(CHUNK as u64) as usize;
                read_chunk(&mut file, &mut buf[..n], &mut st)?;
                hasher.data(&buf[..n]);
                wr.frame(KIND_DATA, &buf[..n])?;
                st.data_bytes += n as u64;
                left -= n as u64;
            }
        }
        // A file that changed while it was read must not be reported as consistent.
        if file.metadata()?.len() != len {
            return Err(io::Error::other("source changed size while it was sent"));
        }
        if mode == Mode::Sparse {
            let t = Instant::now();
            let again = fsx::data_extents(&file, len, lim.max_extents)?;
            st.scan_ns += t.elapsed().as_nanos() as u64;
            if again != extents {
                return Err(io::Error::other("source extents changed while it was sent"));
            }
        }
        Ok(())
    })();
    st.file_bytes = st.data_bytes;
    st.hash_ns = hasher.ns;
    st.allocated = fsx::allocated_bytes(&file).unwrap_or(0);
    match read_result {
        Ok(()) => {
            wr.frame(KIND_END, &encode_end(0, &hasher.finish(), &st, ""))?;
            wr.flush()?;
            Ok(st)
        }
        Err(e) => {
            // Keep the stream in step so the receiver learns why, then report locally too.
            let _ = wr.frame(KIND_END, &encode_end(1, &[0; 32], &st, &e.to_string()));
            let _ = wr.flush();
            Err(e)
        }
    }
}

fn read_chunk(file: &mut File, buf: &mut [u8], st: &mut Stats) -> io::Result<()> {
    let t = Instant::now();
    file.read_exact(buf)?;
    st.io_ns += t.elapsed().as_nanos() as u64;
    Ok(())
}

/// Removes the staging file unless disarmed. Declared before the file so it runs after
/// the handle is closed (Windows cannot delete an open file).
struct Staging<'a> {
    dir: &'a Dir,
    name: String,
    armed: bool,
}

impl Drop for Staging<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = self.dir.remove_file(&self.name);
        }
    }
}

/// Receives one file whose `begin` message was already read, writes it under a staging
/// name, verifies length and BLAKE3, flushes if `durable`, then publishes it as `name`
/// (never replacing an existing entry). Returns the receiver's and the sender's stats.
///
/// Every field of the sender's messages is checked: extents must be ascending, disjoint
/// and inside the file, the count and the logical length are bounded, the data must match
/// the announced size exactly.
pub fn recv_file<R: Read>(
    rd: &mut FrameReader<R>,
    dir: &Dir,
    name: &str,
    begin: &Begin,
    durable: bool,
    lim: &Limits,
) -> io::Result<(Stats, Stats)> {
    if begin.len > lim.max_logical {
        return Err(invalid("announced length exceeds the limit"));
    }
    if begin.mode == Mode::Sparse && !lim.allow_sparse {
        return Err(invalid("sparse transfer was not negotiated"));
    }
    if begin.extents as usize > lim.max_extents
        || (begin.mode != Mode::Sparse && begin.extents != 0)
    {
        return Err(invalid("bad extent count"));
    }
    let len = begin.len;
    let mut st = Stats::default();
    let mut payload = Vec::new();

    // Extents first: they are validated before any byte is written.
    let mut extents: Vec<Extent> = Vec::with_capacity(begin.extents as usize);
    let mut prev_end = 0u64;
    while extents.len() < begin.extents as usize {
        if rd.next(&mut payload)? != KIND_EXTENTS {
            return Err(invalid("expected an EXTENTS frame"));
        }
        if payload.is_empty()
            || payload.len() % 16 != 0
            || payload.len() / 16 > EXTENTS_PER_FRAME
            || extents.len() + payload.len() / 16 > begin.extents as usize
        {
            return Err(invalid("bad EXTENTS frame"));
        }
        for pair in payload.as_chunks::<16>().0 {
            let mut d = Dec(pair);
            let (off, elen) = (d.u64()?, d.u64()?);
            let end = off
                .checked_add(elen)
                .ok_or_else(|| invalid("extent overflows"))?;
            if elen == 0 || off < prev_end || end > len {
                return Err(invalid(
                    "extent is empty, overlaps the previous one or ends past the file",
                ));
            }
            extents.push(Extent { off, len: elen });
            prev_end = end;
        }
    }

    let staging_name = unique_name(".jumelle-tmp-lab-");
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let mut guard = Staging {
        dir,
        name: staging_name.clone(),
        armed: false,
    };
    let mut file = dir.open_with(&staging_name, &opts)?.into_std();
    guard.armed = true;
    if begin.mode != Mode::Dense {
        fsx::mark_sparse(&file)?;
        file.set_len(len)?;
    }

    let mut hasher = LogicalHasher::new();
    let mut pos = 0u64; // logical position of the next DATA byte (dense and zeroskip)
    let mut file_pos = 0u64; // where the file offset currently is
    let (mut ei, mut eoff) = (0usize, 0u64); // sparse: current extent and offset in it
    let mut sparse_prev_end = 0u64;
    let end = loop {
        match rd.next(&mut payload)? {
            KIND_DATA => {
                if payload.is_empty() {
                    return Err(invalid("empty DATA frame"));
                }
                let n = payload.len() as u64;
                st.data_bytes += n;
                match begin.mode {
                    Mode::Dense | Mode::ZeroSkip => {
                        if pos + n > len {
                            return Err(invalid("more data than the announced length"));
                        }
                        hasher.data(&payload);
                        let skip = if begin.mode == Mode::ZeroSkip {
                            let t = Instant::now();
                            let zero = payload.iter().all(|&b| b == 0);
                            st.scan_ns += t.elapsed().as_nanos() as u64;
                            zero
                        } else {
                            false
                        };
                        if !skip {
                            write_at(&mut file, &mut file_pos, pos, &payload, &mut st)?;
                        }
                        pos += n;
                    }
                    Mode::Sparse => {
                        let mut rest = &payload[..];
                        while !rest.is_empty() {
                            let Some(e) = extents.get(ei) else {
                                return Err(invalid("data beyond the last extent"));
                            };
                            if eoff == 0 {
                                hasher.zeros(e.off - sparse_prev_end);
                            }
                            let take = (e.len - eoff).min(rest.len() as u64) as usize;
                            hasher.data(&rest[..take]);
                            write_at(
                                &mut file,
                                &mut file_pos,
                                e.off + eoff,
                                &rest[..take],
                                &mut st,
                            )?;
                            eoff += take as u64;
                            rest = &rest[take..];
                            if eoff == e.len {
                                sparse_prev_end = e.off + e.len;
                                ei += 1;
                                eoff = 0;
                            }
                        }
                    }
                }
            }
            KIND_END => break decode_end(&payload)?,
            other => return Err(invalid(format!("unexpected frame kind {other}"))),
        }
    };
    if !end.ok {
        return Err(io::Error::other(format!("sender failed: {}", end.message)));
    }
    match begin.mode {
        Mode::Dense | Mode::ZeroSkip => {
            if pos != len {
                return Err(invalid("fewer bytes than the announced length"));
            }
        }
        Mode::Sparse => {
            if ei != extents.len() || eoff != 0 {
                return Err(invalid("fewer bytes than the announced extents"));
            }
            hasher.zeros(len - sparse_prev_end);
        }
    }
    if hasher.finish() != end.hash {
        return Err(invalid(
            "BLAKE3 of the received content differs from the sender's",
        ));
    }
    if file.metadata()?.len() != len {
        return Err(io::Error::other("staged file has the wrong length"));
    }
    if durable {
        let t = Instant::now();
        file.sync_all()?;
        st.flush_ns += t.elapsed().as_nanos() as u64;
    }
    st.hash_ns = hasher.ns;
    st.allocated = fsx::allocated_bytes(&file)?;
    drop(file);
    if dir.symlink_metadata(name).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination already exists; not replaced",
        ));
    }
    dir.rename(&staging_name, dir, name)?;
    guard.armed = false;
    Ok((st, end.stats))
}

fn write_at(
    file: &mut File,
    file_pos: &mut u64,
    at: u64,
    bytes: &[u8],
    st: &mut Stats,
) -> io::Result<()> {
    let t = Instant::now();
    if *file_pos != at {
        file.seek(SeekFrom::Start(at))?;
    }
    file.write_all(bytes)?;
    *file_pos = at + bytes.len() as u64;
    st.file_bytes += bytes.len() as u64;
    st.io_ns += t.elapsed().as_nanos() as u64;
    Ok(())
}

/// Result of an independent re-read of a file, outside any transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verified {
    pub hash: [u8; 32],
    pub len: u64,
    pub allocated: u64,
    pub extents: u32,
}

/// Hashes the logical content with plain sequential reads (holes read back as zeros),
/// independently of the extent logic used by the transfer.
pub fn verify_file(dir: &Dir, name: &str) -> io::Result<Verified> {
    let mut file = open_read(dir, name)?;
    let len = file.metadata()?.len();
    let mut hasher = LogicalHasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.data(&buf[..n]);
    }
    let extents = fsx::data_extents(&file, len, usize::MAX)
        .map(|e| e.len() as u32)
        .unwrap_or(0);
    Ok(Verified {
        hash: hasher.finish(),
        len,
        allocated: fsx::allocated_bytes(&file)?,
        extents,
    })
}
