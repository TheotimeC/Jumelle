//! The controller: spawns the peer, runs the measurement matrix, renders the results.
//!
//! One transfer is timed from the moment the command is issued until the receiver has
//! hashed, flushed (in durable mode) and published the file. Verification re-reads happen
//! afterwards and are not timed.

use crate::{
    engine::{self, Begin, Limits, MODES, Mode, Stats},
    fixture::{self, Kind},
    frame::{Dec, Enc, FrameReader, FrameWriter, MAGIC, invalid},
    fsx,
    peer::{
        FEATURE_SPARSE, OP_ACK, OP_BYE, OP_GEN, OP_GEN_OK, OP_HELLO, OP_HELLO_ACK, OP_RECV,
        OP_REMOVE, OP_RESULT, OP_SEND, OP_VERIFY, OP_VERIFY_OK, probe_sparse,
    },
    root::LabRoot,
};
use std::{
    fmt::Write as _,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How the peer is started.
#[derive(Clone, Debug)]
pub enum Spawn {
    /// `wsl.exe --distribution D --exec PEER peer --temp-parent DIR` (Windows only).
    Wsl {
        distro: String,
        peer: String,
        temp_parent: String,
        no_sparse: bool,
    },
    /// The same binary as a child process on this machine.
    Local {
        exe: PathBuf,
        temp_parent: PathBuf,
        no_sparse: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    /// Controller (Windows) sends, the peer (WSL, ext4) receives.
    ToPeer,
    /// The peer sends, the controller receives.
    FromPeer,
}

impl Direction {
    pub fn name(self) -> &'static str {
        match self {
            Direction::ToPeer => "windows->wsl",
            Direction::FromPeer => "wsl->windows",
        }
    }
}

pub struct Session {
    child: Child,
    rd: FrameReader<ChildStdout>,
    wr: FrameWriter<ChildStdin>,
    stderr: Option<JoinHandle<String>>,
    pub root: LabRoot,
    /// Features usable on this link (peer, local volume and request intersected).
    pub features: u32,
    pub peer_fs: String,
    pub peer_root: String,
    pub local_fs: String,
    pub limits: Limits,
}

fn spawn_command(spawn: &Spawn) -> Command {
    match spawn {
        Spawn::Wsl {
            distro,
            peer,
            temp_parent,
            no_sparse,
        } => {
            let mut c = Command::new("wsl.exe");
            c.args([
                "--distribution",
                distro,
                "--exec",
                peer,
                "peer",
                "--temp-parent",
            ])
            .arg(temp_parent);
            if *no_sparse {
                c.arg("--no-sparse");
            }
            c
        }
        Spawn::Local {
            exe,
            temp_parent,
            no_sparse,
        } => {
            let mut c = Command::new(exe);
            c.args(["peer", "--temp-parent"]).arg(temp_parent);
            if *no_sparse {
                c.arg("--no-sparse");
            }
            c
        }
    }
}

impl Session {
    /// Starts the peer and negotiates features. `want_sparse` is what this run asks for.
    pub fn open(spawn: &Spawn, local_parent: &Path, want_sparse: bool) -> io::Result<Self> {
        let mut child = spawn_command(spawn)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let (Some(stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("missing pipes to the peer"));
        };
        // Drain stderr on its own thread so a chatty peer can never block on a full pipe.
        let stderr = std::thread::spawn(move || {
            let mut text = Vec::new();
            let _ = (&mut stderr).take(64 << 10).read_to_end(&mut text);
            let _ = io::copy(&mut stderr, &mut io::sink());
            String::from_utf8_lossy(&text).into_owned()
        });
        let mut rd = FrameReader::new(stdout);
        let mut wr = FrameWriter::new(stdin);
        let mut magic = [0u8; 8];
        rd.raw(&mut magic)?;
        if &magic != MAGIC {
            return Err(invalid(format!("unexpected peer greeting {magic:02x?}")));
        }
        let mut payload = Vec::new();
        rd.next_ctrl(&mut payload)?;
        let mut d = Dec(&payload);
        if d.u8()? != OP_HELLO || d.u8()? != crate::peer::PROTO {
            return Err(invalid("bad HELLO"));
        }
        let peer_features = d.u32()?;
        let peer_fs = String::from_utf8_lossy(d.bytes()?).into_owned();
        let peer_root = String::from_utf8_lossy(d.bytes()?).into_owned();

        let root = LabRoot::create(local_parent)?;
        let src = root.src()?;
        let (local_fs, local_flag) = {
            let name = crate::root::unique_name(".jumelle-tmp-fs-");
            let mut opts = cap_std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            let f = src.open_with(&name, &opts)?.into_std();
            let info = fsx::fs_info(&f);
            drop(f);
            let _ = src.remove_file(&name);
            info?
        };
        let local_sparse = local_flag && probe_sparse(&src);
        let features = peer_features
            & if want_sparse && local_sparse {
                FEATURE_SPARSE
            } else {
                0
            };
        wr.ctrl(&Enc::op(OP_HELLO_ACK).u32(features).0)?;
        Ok(Self {
            child,
            rd,
            wr,
            stderr: Some(stderr),
            root,
            features,
            peer_fs,
            peer_root,
            local_fs,
            limits: Limits {
                allow_sparse: features & FEATURE_SPARSE != 0,
                ..Limits::default()
            },
        })
    }

    /// The variant that will really run: sparse falls back to dense when not negotiated.
    pub fn effective(&self, mode: Mode) -> Mode {
        if mode == Mode::Sparse && self.features & FEATURE_SPARSE == 0 {
            Mode::Dense
        } else {
            mode
        }
    }

    fn expect_ack(&mut self, expected: u8) -> io::Result<Vec<u8>> {
        let mut payload = Vec::new();
        self.rd.next_ctrl(&mut payload)?;
        if payload.first() != Some(&expected) {
            return Err(invalid(format!(
                "unexpected reply {:?} (peer stderr: {})",
                payload.first(),
                self.peer_stderr()
            )));
        }
        Ok(payload)
    }

    fn peer_stderr(&mut self) -> String {
        let _ = self.child.kill();
        self.stderr
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default()
    }

    pub fn gen_local(&self, kind: Kind, len: u64, seed: u64) -> io::Result<()> {
        fixture::generate(&self.root.src()?, &kind.file_name(), kind, len, seed, false)
    }

    pub fn gen_remote(&mut self, kind: Kind, len: u64, seed: u64) -> io::Result<()> {
        self.wr.ctrl(
            &Enc::op(OP_GEN)
                .bytes(kind.file_name().as_bytes())
                .u8(kind.to_u8())
                .u64(len)
                .u64(seed)
                .0,
        )?;
        self.expect_ack(OP_GEN_OK).map(|_| ())
    }

    pub fn remove(&mut self, side_local: bool, dst: bool, name: &str) -> io::Result<()> {
        if side_local {
            let dir = if dst {
                self.root.dst()?
            } else {
                self.root.src()?
            };
            match dir.remove_file(name) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            }
        } else {
            self.wr
                .ctrl(&Enc::op(OP_REMOVE).u8(dst as u8).bytes(name.as_bytes()).0)?;
            self.expect_ack(OP_ACK).map(|_| ())
        }
    }

    pub fn verify_remote(&mut self, dst: bool, name: &str) -> io::Result<engine::Verified> {
        self.wr
            .ctrl(&Enc::op(OP_VERIFY).u8(dst as u8).bytes(name.as_bytes()).0)?;
        let payload = self.expect_ack(OP_VERIFY_OK)?;
        let mut d = Dec(&payload[1..]);
        Ok(engine::Verified {
            hash: d.array32()?,
            len: d.u64()?,
            allocated: d.u64()?,
            extents: d.u32()?,
        })
    }

    pub fn verify_local(&self, dst: bool, name: &str) -> io::Result<engine::Verified> {
        let dir = if dst {
            self.root.dst()?
        } else {
            self.root.src()?
        };
        engine::verify_file(&dir, name)
    }

    /// One timed transfer of the fixture file `name`.
    pub fn transfer(
        &mut self,
        dir: Direction,
        name: &str,
        mode: Mode,
        durable: bool,
    ) -> io::Result<Timed> {
        let mode = self.effective(mode);
        let (tx0, rx0) = (self.wr.bytes, self.rd.bytes);
        let lim = self.limits;
        let t = Instant::now();
        let (send, recv) = match dir {
            Direction::ToPeer => {
                self.wr.ctrl(
                    &Enc::op(OP_RECV)
                        .bytes(name.as_bytes())
                        .u8(mode.to_u8())
                        .u8(durable as u8)
                        .0,
                )?;
                let src = self.root.src()?;
                let send = engine::send_file(&mut self.wr, &src, name, mode, &lim)?;
                let payload = self.expect_ack(OP_RESULT)?;
                let mut d = Dec(&payload[1..]);
                let ok = d.u8()?;
                let msg = String::from_utf8_lossy(d.bytes()?).into_owned();
                let recv = Stats::decode(&mut d)?;
                if ok != 0 {
                    return Err(io::Error::other(format!("peer refused the file: {msg}")));
                }
                (send, recv)
            }
            Direction::FromPeer => {
                self.wr
                    .ctrl(&Enc::op(OP_SEND).bytes(name.as_bytes()).u8(mode.to_u8()).0)?;
                let mut payload = Vec::new();
                self.rd.next_ctrl(&mut payload)?;
                let begin = Begin::decode(&payload)?;
                let dst = self.root.dst()?;
                let (recv, send) =
                    engine::recv_file(&mut self.rd, &dst, name, &begin, durable, &lim)?;
                (send, recv)
            }
        };
        Ok(Timed {
            mode,
            wall_ns: t.elapsed().as_nanos() as u64,
            tx: self.wr.bytes - tx0,
            rx: self.rd.bytes - rx0,
            send,
            recv,
        })
    }

    pub fn close(mut self) {
        let _ = self.wr.ctrl(&Enc::op(OP_BYE).0);
        let mut payload = Vec::new();
        let _ = self.rd.next_ctrl(&mut payload);
        drop(self.wr);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Raw measurements of one transfer.
#[derive(Clone, Copy, Debug)]
pub struct Timed {
    /// The variant that actually ran (after any fallback).
    pub mode: Mode,
    pub wall_ns: u64,
    /// Bytes written to / read from the pipe by the controller, headers included.
    pub tx: u64,
    pub rx: u64,
    pub send: Stats,
    pub recv: Stats,
}

/// One measured cell.
#[derive(Clone, Debug)]
pub struct Row {
    pub fixture: Kind,
    pub logical: u64,
    pub dir: Direction,
    pub variant: Mode,
    pub effective: Mode,
    pub durable: bool,
    pub run: usize,
    pub t: Timed,
    pub src_alloc: u64,
    pub dst_alloc: u64,
    pub dst_extents: u32,
    /// Source and destination hashed equal with an independent re-read, and the receiver's
    /// own hash check passed.
    pub verified: bool,
}

pub struct RunConfig {
    pub spawn: Spawn,
    pub local_parent: PathBuf,
    pub runs: usize,
    pub fixtures: Vec<(Kind, u64)>,
    pub variants: Vec<Mode>,
    pub directions: Vec<Direction>,
    pub durabilities: Vec<bool>,
    pub seed: u64,
    pub want_sparse: bool,
}

pub struct RunOutput {
    pub rows: Vec<Row>,
    pub local_fs: String,
    pub peer_fs: String,
    pub features: u32,
}

/// Runs the whole matrix. Variants are rotated between runs so that none always benefits
/// from (or pays for) a warm cache left by its neighbour.
pub fn run_matrix(cfg: &RunConfig, log: &mut dyn FnMut(&str)) -> io::Result<RunOutput> {
    let mut s = Session::open(&cfg.spawn, &cfg.local_parent, cfg.want_sparse)?;
    log(&format!(
        "local root {} on {}; peer root {} on {}; features {:#x}",
        s.root.path.display(),
        s.local_fs,
        s.peer_root,
        s.peer_fs,
        s.features
    ));
    let mut rows = Vec::new();
    for run in 0..cfg.runs {
        let seed = cfg.seed.wrapping_add(run as u64);
        for &(kind, len) in &cfg.fixtures {
            let name = kind.file_name();
            for side in [true, false] {
                s.remove(side, false, &name)?;
            }
            s.gen_local(kind, len, seed)?;
            s.gen_remote(kind, len, seed)?;
            let (local_src, remote_src) = (
                s.verify_local(false, &name)?,
                s.verify_remote(false, &name)?,
            );
            if local_src.hash != remote_src.hash || local_src.len != len || remote_src.len != len {
                return Err(io::Error::other(format!(
                    "fixture {name} differs between the two sides"
                )));
            }
            for &dir in &cfg.directions {
                for &durable in &cfg.durabilities {
                    for i in 0..cfg.variants.len() {
                        let variant = cfg.variants[(i + run) % cfg.variants.len()];
                        for side in [true, false] {
                            s.remove(side, true, &name)?;
                        }
                        let t = s.transfer(dir, &name, variant, durable)?;
                        let (src_v, dst_v) = match dir {
                            Direction::ToPeer => (local_src, s.verify_remote(true, &name)?),
                            Direction::FromPeer => (remote_src, s.verify_local(true, &name)?),
                        };
                        let row = Row {
                            fixture: kind,
                            logical: len,
                            dir,
                            variant,
                            effective: t.mode,
                            durable,
                            run,
                            t,
                            src_alloc: src_v.allocated,
                            dst_alloc: dst_v.allocated,
                            dst_extents: dst_v.extents,
                            verified: src_v.hash == dst_v.hash && src_v.len == dst_v.len,
                        };
                        log(&format!(
                            "run {run} {} {} {} {}: {:.3} s, stream {} B, alloc {} B, verified {}",
                            kind.name(),
                            dir.name(),
                            variant.name(),
                            if durable { "durable" } else { "fast" },
                            row.t.wall_ns as f64 / 1e9,
                            row.t.tx + row.t.rx,
                            row.dst_alloc,
                            row.verified
                        ));
                        rows.push(row);
                    }
                }
            }
        }
    }
    let out = RunOutput {
        rows,
        local_fs: s.local_fs.clone(),
        peer_fs: s.peer_fs.clone(),
        features: s.features,
    };
    s.close();
    Ok(out)
}

/// CPU canary (BLAKE3 of 256 MiB in memory) and I/O canary (500 small files created, read
/// and deleted under `parent`), in milliseconds.
pub fn canary(parent: &Path) -> io::Result<(u128, u128)> {
    let buf = vec![0x5au8; 1 << 20];
    let t = Instant::now();
    let mut h = blake3::Hasher::new();
    for _ in 0..256 {
        h.update(&buf);
    }
    std::hint::black_box(h.finalize());
    let cpu = t.elapsed().as_millis();
    let root = LabRoot::create(parent)?;
    let dir = root.dst()?;
    let t = Instant::now();
    for i in 0..500u32 {
        let name = format!("c{i}.bin");
        let mut data = vec![0u8; 4096];
        data[..4].copy_from_slice(&i.to_le_bytes());
        dir.write(&name, &data)?;
        let _ = dir.read(&name)?;
        dir.remove_file(&name)?;
    }
    Ok((cpu, t.elapsed().as_millis()))
}

fn median(mut v: Vec<u64>) -> u64 {
    v.sort_unstable();
    v[v.len() / 2]
}

fn mib(bytes: u64) -> String {
    if bytes >= 1 << 20 {
        format!("{:.1}", bytes as f64 / (1 << 20) as f64)
    } else {
        format!("{:.3}", bytes as f64 / (1 << 20) as f64)
    }
}

/// Renders the medians as Markdown tables, one per (fixture, direction, durability).
pub fn render_markdown(rows: &[Row]) -> String {
    let mut out = String::new();
    let mut groups: Vec<(Kind, Direction, bool)> = Vec::new();
    for r in rows {
        let g = (r.fixture, r.dir, r.durable);
        if !groups.contains(&g) {
            groups.push(g);
        }
    }
    for (kind, dir, durable) in groups {
        let cell: Vec<&Row> = rows
            .iter()
            .filter(|r| r.fixture == kind && r.dir == dir && r.durable == durable)
            .collect();
        let _ = writeln!(
            out,
            "\n#### {} / {} / {} ({} MiB logical)\n",
            kind.name(),
            dir.name(),
            if durable { "durable" } else { "fast" },
            mib(cell[0].logical)
        );
        out.push_str(
            "| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |\n|---|---:|---:|---:|---:|---:|---:|---:|:--:|\n",
        );
        for mode in MODES {
            let m: Vec<&&Row> = cell.iter().filter(|r| r.variant == mode).collect();
            if m.is_empty() {
                continue;
            }
            let wall = median(m.iter().map(|r| r.t.wall_ns).collect());
            let min = m.iter().map(|r| r.t.wall_ns).min().unwrap_or(0);
            let stream = median(m.iter().map(|r| r.t.tx + r.t.rx).collect());
            let alloc = median(m.iter().map(|r| r.dst_alloc).collect());
            let ext = median(m.iter().map(|r| r.dst_extents as u64).collect());
            let hash = median(
                m.iter()
                    .map(|r| r.t.send.hash_ns + r.t.recv.hash_ns)
                    .collect(),
            );
            let flush = median(m.iter().map(|r| r.t.recv.flush_ns).collect());
            let written = median(m.iter().map(|r| r.t.recv.file_bytes).collect());
            let ok = m.iter().all(|r| r.verified);
            let fallback = if m[0].effective != mode {
                " (fallback: dense)"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "| {}{} | {:.3} ({:.3}) | {} | {} | {} | {:.0} | {:.0} | {} | {} |",
                mode.name(),
                fallback,
                wall as f64 / 1e9,
                min as f64 / 1e9,
                mib(stream),
                mib(alloc),
                ext,
                hash as f64 / 1e6,
                flush as f64 / 1e6,
                mib(written),
                if ok { "yes" } else { "NO" }
            );
        }
    }
    out
}

/// One line per measured transfer, for the raw record.
pub fn render_csv(rows: &[Row]) -> String {
    let mut out = String::from(
        "fixture,logical_bytes,direction,variant,effective,durable,run,wall_ns,tx_bytes,rx_bytes,send_hash_ns,recv_hash_ns,send_io_ns,recv_io_ns,send_scan_ns,recv_scan_ns,recv_flush_ns,data_bytes,recv_file_bytes,src_alloc,dst_alloc,dst_extents,verified\n",
    );
    for r in rows {
        let _ = writeln!(
            out,
            "{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
            r.fixture.name(),
            r.logical,
            r.dir.name(),
            r.variant.name(),
            r.effective.name(),
            r.durable,
            r.run,
            r.t.wall_ns,
            r.t.tx,
            r.t.rx,
            r.t.send.hash_ns,
            r.t.recv.hash_ns,
            r.t.send.io_ns,
            r.t.recv.io_ns,
            r.t.send.scan_ns,
            r.t.recv.scan_ns,
            r.t.recv.flush_ns,
            r.t.recv.data_bytes,
            r.t.recv.file_bytes,
            r.src_alloc,
            r.dst_alloc,
            r.dst_extents,
            r.verified
        );
    }
    out
}
