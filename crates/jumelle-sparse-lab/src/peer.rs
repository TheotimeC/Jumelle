//! The lab peer: runs on the far side of a stdio pipe (inside WSL, or as a local child).
//!
//! It owns one private root, answers a handful of commands and removes the root on exit.
//! Everything the controller sends is treated as hostile: names go through `jumelle-path`
//! and must be a single component, sizes and counts are bounded, nothing is executed.

use crate::{
    engine::{self, Begin, Limits, Mode, Stats},
    fixture::{self, Kind},
    frame::{Dec, Enc, FrameReader, FrameWriter, MAGIC, invalid},
    fsx,
    root::LabRoot,
};
use cap_std::fs::{Dir, OpenOptions};
use jumelle_path::TreePath;
use std::{
    io::{self, Read, Write},
    path::PathBuf,
};

pub const PROTO: u8 = 1;
pub const FEATURE_SPARSE: u32 = 1;

pub const OP_HELLO: u8 = 1;
pub const OP_HELLO_ACK: u8 = 2;
pub const OP_GEN: u8 = 3;
pub const OP_GEN_OK: u8 = 4;
pub const OP_SEND: u8 = 5;
pub const OP_RECV: u8 = 9;
pub const OP_RESULT: u8 = 10;
pub const OP_VERIFY: u8 = 11;
pub const OP_VERIFY_OK: u8 = 12;
pub const OP_REMOVE: u8 = 13;
pub const OP_ACK: u8 = 14;
pub const OP_BYE: u8 = 15;
pub const OP_FAIL: u8 = 99;

/// Peer settings.
pub struct PeerConfig {
    /// Directory in which the private root is created (must be on the filesystem under test).
    pub temp_parent: PathBuf,
    /// Pretend not to support the sparse variant (to test the fallback).
    pub no_sparse: bool,
}

/// A name from the controller: one plain component, accepted by the shared path parser.
pub fn checked_name(raw: &[u8]) -> io::Result<String> {
    let path = TreePath::parse(raw, 64).map_err(|e| invalid(e.to_string()))?;
    if path.as_str().contains('/') {
        return Err(invalid("name must be a single component"));
    }
    Ok(path.as_str().to_owned())
}

/// Whether the filesystem under `dir` really makes holes: a 4 MiB file with 4 KiB written
/// in the middle must allocate far less than its length.
pub fn probe_sparse(dir: &Dir) -> bool {
    let name = crate::root::unique_name(".jumelle-tmp-probe-");
    let result = (|| -> io::Result<bool> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let mut file = dir.open_with(&name, &opts)?.into_std();
        fsx::mark_sparse(&file)?;
        file.set_len(4 << 20)?;
        {
            use std::io::{Seek, SeekFrom};
            file.seek(SeekFrom::Start(1 << 20))?;
            file.write_all(&[7u8; 4096])?;
        }
        Ok(fsx::allocated_bytes(&file)? < (2 << 20))
    })();
    let _ = dir.remove_file(&name);
    result.unwrap_or(false)
}

pub fn run_peer<R: Read, W: Write>(cfg: &PeerConfig, input: R, output: W) -> io::Result<()> {
    let mut wr = FrameWriter::new(output);
    let mut rd = FrameReader::new(input);
    let root = LabRoot::create(&cfg.temp_parent)?;
    let (src, dst) = (root.src()?, root.dst()?);
    let probe_file = {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        let name = crate::root::unique_name(".jumelle-tmp-fs-");
        let f = src.open_with(&name, &opts)?.into_std();
        let info = fsx::fs_info(&f);
        drop(f);
        let _ = src.remove_file(&name);
        info
    };
    let (fs_name, fs_sparse) = probe_file?;
    let sparse = !cfg.no_sparse && fs_sparse && probe_sparse(&src);
    wr.raw(MAGIC)?;
    wr.ctrl(
        &Enc::op(OP_HELLO)
            .u8(PROTO)
            .u32(if sparse { FEATURE_SPARSE } else { 0 })
            .bytes(fs_name.as_bytes())
            .bytes(root.path.to_string_lossy().as_bytes())
            .0,
    )?;
    let mut payload = Vec::new();
    rd.next_ctrl(&mut payload)?;
    let mut d = Dec(&payload);
    if d.u8()? != OP_HELLO_ACK {
        return Err(invalid("expected HELLO_ACK"));
    }
    let agreed = d.u32()? & if sparse { FEATURE_SPARSE } else { 0 };
    let lim = Limits {
        allow_sparse: agreed & FEATURE_SPARSE != 0,
        ..Limits::default()
    };

    loop {
        if rd.next_ctrl(&mut payload).is_err() {
            return Ok(()); // controller went away: clean up and leave
        }
        let mut d = Dec(&payload);
        let reply = match d.u8()? {
            OP_GEN => {
                let name = checked_name(d.bytes()?)?;
                let kind = Kind::from_u8(d.u8()?).ok_or_else(|| invalid("unknown fixture"))?;
                let (len, seed) = (d.u64()?, d.u64()?);
                if len > lim.max_logical {
                    return Err(invalid("fixture too large"));
                }
                fixture::generate(&src, &name, kind, len, seed, false)?;
                Enc::op(OP_GEN_OK)
            }
            OP_SEND => {
                let name = checked_name(d.bytes()?)?;
                let mode = Mode::from_u8(d.u8()?).ok_or_else(|| invalid("unknown mode"))?;
                engine::send_file(&mut wr, &src, &name, mode, &lim)?;
                continue; // the file frames are the reply
            }
            OP_RECV => {
                let name = checked_name(d.bytes()?)?;
                let _mode = d.u8()?;
                let durable = d.u8()? != 0;
                rd.next_ctrl(&mut payload)?;
                let begin = Begin::decode(&payload)?;
                match engine::recv_file(&mut rd, &dst, &name, &begin, durable, &lim) {
                    Ok((stats, _)) => stats.encode(Enc::op(OP_RESULT).u8(0).bytes(b"")),
                    Err(e) => {
                        wr.ctrl(
                            &Stats::default()
                                .encode(Enc::op(OP_RESULT).u8(1).bytes(e.to_string().as_bytes()))
                                .0,
                        )?;
                        return Err(e); // the stream may be out of step: stop here
                    }
                }
            }
            OP_VERIFY => {
                let which = d.u8()?;
                let name = checked_name(d.bytes()?)?;
                let dir = if which == 0 { &src } else { &dst };
                let v = engine::verify_file(dir, &name)?;
                Enc::op(OP_VERIFY_OK)
                    .raw(&v.hash)
                    .u64(v.len)
                    .u64(v.allocated)
                    .u32(v.extents)
            }
            OP_REMOVE => {
                let which = d.u8()?;
                let name = checked_name(d.bytes()?)?;
                let dir = if which == 0 { &src } else { &dst };
                match dir.remove_file(&name) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                Enc::op(OP_ACK)
            }
            OP_BYE => {
                wr.ctrl(&Enc::op(OP_ACK).0)?;
                return Ok(());
            }
            other => return Err(invalid(format!("unknown command {other}"))),
        };
        wr.ctrl(&reply.0)?;
    }
}
