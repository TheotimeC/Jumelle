//! Deterministic fixtures. Both sides can build the same logical content from
//! `(kind, length, seed)`, so a transfer is checked against the other side's own copy.

use crate::{
    frame::CHUNK,
    fsx::{self, Extent},
};
use cap_std::fs::{Dir, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};

pub const MIB: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Fully written, incompressible.
    Dense,
    /// Disk-image-like: 1 MiB of data at the start of every 8 MiB block (12.5 % data).
    Sparse,
    /// `truncate -s`: a length and no data at all.
    AllHole,
    /// 4 KiB of data at the start of every 64 KiB (6.25 % data, many extents).
    Islands,
}

pub const KINDS: [Kind; 4] = [Kind::Dense, Kind::Sparse, Kind::AllHole, Kind::Islands];

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Dense => "dense",
            Kind::Sparse => "sparse",
            Kind::AllHole => "allhole",
            Kind::Islands => "islands",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        KINDS.into_iter().find(|k| k.name() == name)
    }

    pub fn from_u8(v: u8) -> Option<Self> {
        KINDS.get(v as usize).copied()
    }

    pub fn to_u8(self) -> u8 {
        KINDS.iter().position(|k| *k == self).unwrap_or(0) as u8
    }

    /// File name of the fixture (a single, plain component).
    pub fn file_name(self) -> String {
        format!("{}.bin", self.name())
    }

    /// The ranges that hold data, for a file of `len` bytes.
    pub fn layout(self, len: u64) -> Vec<Extent> {
        let mut out = Vec::new();
        match self {
            Kind::Dense => {
                if len > 0 {
                    out.push(Extent { off: 0, len });
                }
            }
            Kind::AllHole => {}
            Kind::Sparse => {
                let mut off = 0;
                while off < len {
                    out.push(Extent {
                        off,
                        len: MIB.min(len - off),
                    });
                    off += 8 * MIB;
                }
            }
            Kind::Islands => {
                let mut off = 0;
                while off < len {
                    out.push(Extent {
                        off,
                        len: 4096.min(len - off),
                    });
                    off += 64 << 10;
                }
            }
        }
        out
    }
}

/// Creates the fixture `name` in `dir`. Holes are real holes (sparse flag set first on
/// NTFS). `durable` flushes the file before returning.
pub fn generate(
    dir: &Dir,
    name: &str,
    kind: Kind,
    len: u64,
    seed: u64,
    durable: bool,
) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    let mut file = dir.open_with(name, &opts)?.into_std();
    if kind != Kind::Dense {
        fsx::mark_sparse(&file)?;
        file.set_len(len)?;
    }
    let key = *blake3::hash(&seed.to_le_bytes()).as_bytes();
    let mut buf = vec![0u8; CHUNK];
    for e in kind.layout(len) {
        let mut xof = blake3::Hasher::new_keyed(&key).finalize_xof();
        xof.set_position(e.off);
        file.seek(SeekFrom::Start(e.off))?;
        let mut left = e.len;
        while left > 0 {
            let n = left.min(CHUNK as u64) as usize;
            xof.fill(&mut buf[..n]);
            file.write_all(&buf[..n])?;
            left -= n as u64;
        }
    }
    if durable {
        file.sync_all()?;
    }
    Ok(())
}
