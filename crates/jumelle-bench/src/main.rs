//! Benchmark harness for Jumelle.
//!
//! Runs reproducible Windows <-> WSL scenarios over both transports, records the median of
//! several runs and a canary (fixed CPU and I/O tasks) so runs on a loaded machine can be
//! recognised and discarded. Windows only: it drives a real WSL distribution.
//!
//! ```text
//! cargo run --release -p jumelle-bench -- --peer /home/me/.cargo/bin/jumelle-peer
//! cargo run --release -p jumelle-bench -- --peer ... --scenario small_to_wsl,noop --runs 5
//! cargo run --release -p jumelle-bench -- --peer ... --state --scenario rename_on_windows
//! ```
//!
//! By default each sync is a fresh library session with no saved state (every sync is a
//! first sync, as in 0.2). `--state` saves the agreed state and the Windows hash cache
//! between syncs, as the `jumelle` command does. The rename and delete scenarios always
//! do: they need an agreed state to propagate. `--status` (implies `--state`) also
//! reports each sync to `status.json` and `events.jsonl` like the `jumelle` command
//! (ADR 0018), to measure what reporting costs.

#[cfg(not(windows))]
fn main() {
    eprintln!("jumelle-bench drives wsl.exe and only runs on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    if let Err(e) = windows::main() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

#[cfg(windows)]
mod windows {
    use jumelle::{FolderPair, SyncOptions, Transport};
    use std::{
        fmt::Write as _,
        fs,
        io::{self, Write},
        path::{Path, PathBuf},
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    struct Args {
        /// Save the agreed state and the hash cache between syncs, like the CLI.
        state: bool,
        /// Report each sync to status.json and events.jsonl, like the CLI with --events.
        status: bool,
        distro: String,
        peer: String,
        runs: usize,
        scenarios: Vec<String>,
        transports: Vec<Transport>,
        out: Option<PathBuf>,
        label: String,
        small_files: usize,
        large_mib: usize,
    }

    const SCENARIOS: &[&str] = &[
        "small_to_wsl",
        "small_to_windows",
        "large_to_wsl",
        "large_to_windows",
        "noop",
        "mixed",
        "rename_on_windows",
        "rename_on_wsl",
        "delete_on_windows",
        "delete_on_wsl",
    ];

    /// Scenarios that need an agreed state: they always run with `--state`.
    const STATEFUL: &[&str] = &[
        "rename_on_windows",
        "rename_on_wsl",
        "delete_on_windows",
        "delete_on_wsl",
    ];

    fn usage() -> String {
        format!(
            "usage: jumelle-bench --peer LINUX_PATH [--distro Ubuntu] [--runs 3] \
             [--scenario {}] [--transport stdio|tcp|both] [--small-files 5000] \
             [--large-mib 512] [--state] [--status] [--label NAME] [--out results.md]",
            SCENARIOS.join(",")
        )
    }

    fn parse() -> io::Result<Args> {
        let mut a = Args {
            state: false,
            status: false,
            distro: std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into()),
            peer: std::env::var("JUMELLE_TEST_PEER").unwrap_or_default(),
            runs: 3,
            scenarios: SCENARIOS.iter().map(|s| s.to_string()).collect(),
            transports: vec![Transport::WslStdio, Transport::LocalTcp],
            out: None,
            label: "current".into(),
            small_files: 5000,
            large_mib: 512,
        };
        let mut it = std::env::args().skip(1);
        while let Some(flag) = it.next() {
            let mut value = || it.next().ok_or_else(|| io::Error::other(usage()));
            match flag.as_str() {
                "--distro" => a.distro = value()?,
                "--peer" => a.peer = value()?,
                "--runs" => a.runs = value()?.parse().map_err(io::Error::other)?,
                "--small-files" => a.small_files = value()?.parse().map_err(io::Error::other)?,
                "--large-mib" => a.large_mib = value()?.parse().map_err(io::Error::other)?,
                "--label" => a.label = value()?,
                "--state" => a.state = true,
                "--status" => {
                    a.state = true;
                    a.status = true;
                }
                "--out" => a.out = Some(value()?.into()),
                "--scenario" => {
                    a.scenarios = value()?.split(',').map(str::to_owned).collect();
                    if let Some(bad) = a
                        .scenarios
                        .iter()
                        .find(|s| !SCENARIOS.contains(&s.as_str()))
                    {
                        return Err(io::Error::other(format!("unknown scenario {bad}")));
                    }
                }
                "--transport" => {
                    a.transports = match value()?.as_str() {
                        "stdio" => vec![Transport::WslStdio],
                        "tcp" => vec![Transport::LocalTcp],
                        "both" => vec![Transport::WslStdio, Transport::LocalTcp],
                        other => {
                            return Err(io::Error::other(format!("unknown transport {other}")));
                        }
                    }
                }
                "-h" | "--help" => {
                    println!("{}", usage());
                    std::process::exit(0);
                }
                other => {
                    return Err(io::Error::other(format!(
                        "unknown flag {other}\n{}",
                        usage()
                    )));
                }
            }
        }
        if a.peer.is_empty() {
            return Err(io::Error::other(format!(
                "--peer (or JUMELLE_TEST_PEER) is required\n{}",
                usage()
            )));
        }
        Ok(a)
    }

    /// Runs a Python script inside the distribution. Arguments follow the script on argv.
    fn linux(distro: &str, script: &str, args: &[&str]) -> io::Result<String> {
        let mut child = Command::new("wsl.exe")
            .args(["-d", distro, "--exec", "python3", "-I", "-"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("stdin"))?
            .write_all(script.as_bytes())?;
        let out = child.wait_with_output()?;
        if !out.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }

    /// One fresh pair of empty roots, removed on drop.
    struct Fixture {
        distro: String,
        pair: FolderPair,
        /// Options of every sync of the scenario.
        options: SyncOptions,
        /// Report each sync to status.json and events.jsonl.
        status: bool,
        local: PathBuf,
        sandbox: String,
    }

    impl Fixture {
        fn new(args: &Args, base: &Path) -> io::Result<Self> {
            let local = base.join(format!("run-{}", std::process::id()));
            let _ = fs::remove_dir_all(&local);
            fs::create_dir_all(local.join("root"))?;
            let sandbox = linux(
                &args.distro,
                "import pathlib, tempfile\n\
                 base = pathlib.Path.home() / '.cache' / 'jumelle-dev'\n\
                 base.mkdir(parents=True, exist_ok=True)\n\
                 p = pathlib.Path(tempfile.mkdtemp(prefix='bench-', dir=base))\n\
                 (p / 'root').mkdir()\n\
                 print(p)",
                &[],
            )?;
            Ok(Self {
                distro: args.distro.clone(),
                options: SyncOptions::default(),
                status: args.status,
                pair: FolderPair {
                    windows_root: local.join("root"),
                    distribution: args.distro.clone(),
                    linux_root: format!("{sandbox}/root"),
                    peer: args.peer.clone(),
                },
                local,
                sandbox,
            })
        }

        fn linux_files(&self, sub: &str, files: usize, size: usize, dirs: usize) -> io::Result<()> {
            let root = format!("{}/{sub}", self.pair.linux_root);
            linux(
                &self.distro,
                "import sys, pathlib\n\
                 root = pathlib.Path(sys.argv[1]); root.mkdir(exist_ok=True); n = int(sys.argv[2]); size = int(sys.argv[3]); d = int(sys.argv[4])\n\
                 chunk = bytes(range(256)) * (size // 256 + 1)\n\
                 for i in range(n):\n\
                 \x20   folder = root / f'dir{i % d:03}'\n\
                 \x20   folder.mkdir(exist_ok=True)\n\
                 \x20   (folder / f'file{i:06}.bin').write_bytes(i.to_bytes(8, 'little') + chunk[:max(size - 8, 0)])",
                &[
                    &root,
                    &files.to_string(),
                    &size.to_string(),
                    &dirs.to_string(),
                ],
            )
            .map(drop)
        }

        fn linux_large(&self, mib: usize) -> io::Result<()> {
            linux(
                &self.distro,
                "import sys, pathlib, hashlib\n\
                 out = (pathlib.Path(sys.argv[1]) / 'large.bin').open('wb')\n\
                 block = hashlib.sha512(b'jumelle').digest() * 16384\n\
                 for i in range(int(sys.argv[2])):\n\
                 \x20   out.write(i.to_bytes(8, 'little') + block[8:])\n\
                 out.close()",
                &[&self.pair.linux_root, &mib.to_string()],
            )
            .map(drop)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.local);
            let _ = linux(
                &self.distro,
                "import pathlib, sys, shutil\n\
                 p = pathlib.Path(sys.argv[1])\n\
                 assert p.parent == pathlib.Path.home() / '.cache' / 'jumelle-dev' and p.name.startswith('bench-')\n\
                 shutil.rmtree(p)",
                &[&self.sandbox],
            );
        }
    }

    fn windows_files(root: &Path, files: usize, size: usize, dirs: usize) -> io::Result<()> {
        let chunk: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
        for i in 0..files {
            let folder = root.join(format!("dir{:03}", i % dirs));
            if i < dirs {
                fs::create_dir_all(&folder)?;
            }
            let mut data = (i as u64).to_le_bytes().to_vec();
            data.extend_from_slice(&chunk[..size.saturating_sub(8)]);
            fs::write(folder.join(format!("file{i:06}.bin")), data)?;
        }
        Ok(())
    }

    fn windows_large(root: &Path, mib: usize) -> io::Result<()> {
        let mut block = Vec::with_capacity(1 << 20);
        while block.len() < 1 << 20 {
            block.extend_from_slice(blake3::hash(&block).as_bytes());
        }
        let mut out = io::BufWriter::new(fs::File::create(root.join("large.bin"))?);
        for i in 0..mib {
            block[..8].copy_from_slice(&(i as u64).to_le_bytes());
            out.write_all(&block)?;
        }
        out.flush()
    }

    struct Sample {
        seconds: f64,
        files: usize,
        bytes: u64,
    }

    impl Fixture {
        /// One sync, timed; returns the time and the number of paths it changed (copies,
        /// moves, deletions) or reported as conflicts.
        fn sync(&self, t: Transport) -> io::Result<(f64, usize)> {
            let start = Instant::now();
            let r = if self.status {
                self.reported_sync(t)?
            } else {
                self.pair.sync_with(t, &self.options)?
            };
            Ok((
                start.elapsed().as_secs_f64(),
                r.to_windows + r.to_wsl + r.conflicts.len() + r.moved.len() + r.deleted.len(),
            ))
        }
    }

    impl Fixture {
        /// One sync reported the way `jumelle sync --events` does it.
        fn reported_sync(&self, t: Transport) -> io::Result<jumelle::SyncReport> {
            use jumelle::status::{EventLogOptions, Reporter, ReporterOptions, SessionInfo};
            let p = &self.pair;
            let reporter = Reporter::new(
                SessionInfo::new(
                    "bench",
                    &p.windows_root.display().to_string(),
                    &p.linux_root,
                    &p.distribution,
                ),
                ReporterOptions::default().events(Some(EventLogOptions::default())),
            );
            let options = self.options.clone().on_progress(reporter.progress_hook());
            let mut session = p.connect(t, options)?;
            if let Some(file) = session.status_file() {
                reporter.attach(file);
            }
            reporter.connected();
            let result = session.sync();
            reporter.sync_result(&result);
            reporter.finish();
            drop(session);
            result
        }
    }

    fn scenario(args: &Args, base: &Path, name: &str, t: Transport) -> io::Result<Sample> {
        let mut f = Fixture::new(args, base)?;
        if args.state || STATEFUL.contains(&name) {
            f.options = SyncOptions::default()
                .state_dir(Some(f.local.join("state")))
                .hash_cache_dir(Some(f.local.join("hash-cache")))
                // Deleting 2 000 files is above the mass-deletion guard on purpose.
                .allow_mass_delete(true);
        }
        let small = args.small_files;
        let size = 4096;
        let dirs = (small / 100).max(1);
        let large = args.large_mib as u64;
        let (setup_files, bytes): (usize, u64) = match name {
            "small_to_wsl" => {
                windows_files(&f.pair.windows_root, small, size, dirs)?;
                (small, (small * size) as u64)
            }
            "small_to_windows" => {
                f.linux_files(".", small, size, dirs)?;
                (small, (small * size) as u64)
            }
            "large_to_wsl" => {
                windows_large(&f.pair.windows_root, args.large_mib)?;
                (1, large << 20)
            }
            "large_to_windows" => {
                f.linux_large(args.large_mib)?;
                (1, large << 20)
            }
            "mixed" => {
                // Half the files start on each side, in disjoint subtrees.
                windows_files(&f.pair.windows_root, small / 2, size, dirs)?;
                f.linux_files("from-linux", small / 2, size, dirs)?;
                (small / 2 * 2, (small / 2 * 2 * size) as u64)
            }
            "noop" => {
                windows_files(&f.pair.windows_root, small * 2, size, dirs * 2)?;
                f.sync(t)?;
                (0, 0)
            }
            "rename_on_windows" | "delete_on_windows" => {
                let old = f.pair.windows_root.join("old");
                windows_files(&old, small, size, dirs)?;
                f.sync(t)?;
                if name == "rename_on_windows" {
                    fs::rename(&old, f.pair.windows_root.join("new"))?;
                } else {
                    fs::remove_dir_all(&old)?;
                }
                (small, 0)
            }
            "rename_on_wsl" | "delete_on_wsl" => {
                f.linux_files("old", small, size, dirs)?;
                f.sync(t)?;
                let script = if name == "rename_on_wsl" {
                    "import os, sys\nos.rename(sys.argv[1] + '/old', sys.argv[1] + '/new')"
                } else {
                    "import shutil, sys\nshutil.rmtree(sys.argv[1] + '/old')"
                };
                linux(&f.distro, script, &[&f.pair.linux_root])?;
                (small, 0)
            }
            _ => unreachable!(),
        };
        let (seconds, moved) = f.sync(t)?;
        if moved != setup_files {
            return Err(io::Error::other(format!(
                "{name}: expected {setup_files} transfers, got {moved}"
            )));
        }
        // A converged pair must stay converged.
        let (_, again) = f.sync(t)?;
        if again != 0 {
            return Err(io::Error::other(format!(
                "{name}: second sync moved {again}"
            )));
        }
        Ok(Sample {
            seconds,
            files: setup_files,
            bytes,
        })
    }

    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    /// Fixed CPU task (hash 256 MiB in memory) and fixed I/O task (create, read and delete
    /// 500 small files). Compare runs only when canaries are within 1.5x of each other.
    fn canary(base: &Path) -> io::Result<(f64, f64)> {
        let data = vec![7u8; 256 << 20];
        let start = Instant::now();
        std::hint::black_box(blake3::hash(&data));
        let cpu = start.elapsed().as_secs_f64();
        let dir = base.join("canary");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir)?;
        let start = Instant::now();
        for i in 0..500 {
            fs::write(dir.join(i.to_string()), [i as u8; 4096])?;
        }
        for i in 0..500 {
            std::hint::black_box(fs::read(dir.join(i.to_string()))?);
        }
        fs::remove_dir_all(&dir)?;
        Ok((cpu, start.elapsed().as_secs_f64()))
    }

    fn spawn_cost(distro: &str) -> io::Result<f64> {
        let mut samples = Vec::new();
        for _ in 0..5 {
            let start = Instant::now();
            let ok = Command::new("wsl.exe")
                .args(["-d", distro, "--exec", "/bin/true"])
                .status()?
                .success();
            if !ok {
                return Err(io::Error::other("wsl.exe /bin/true failed"));
            }
            samples.push(start.elapsed().as_secs_f64());
        }
        Ok(median(samples))
    }

    pub fn main() -> io::Result<()> {
        let args = parse()?;
        let base = std::env::current_dir()?.join("target").join("bench-tmp");
        fs::create_dir_all(&base)?;
        let (cpu, io_canary) = canary(&base)?;
        let spawn = spawn_cost(&args.distro)?;
        let mut md = String::new();
        writeln!(md, "## {}", args.label).ok();
        writeln!(md).ok();
        writeln!(
            md,
            "canary: cpu {:.0} ms, io {:.0} ms; wsl.exe spawn p50 {:.0} ms; {} runs, median; \
             small = {} x 4 KiB, large = {} MiB; {}",
            cpu * 1e3,
            io_canary * 1e3,
            spawn * 1e3,
            args.runs,
            args.small_files,
            args.large_mib,
            if args.status {
                "agreed state and hash cache saved between syncs, reported to status.json and events.jsonl"
            } else if args.state {
                "agreed state and hash cache saved between syncs"
            } else {
                "no saved state (rename/delete scenarios save it)"
            }
        )
        .ok();
        writeln!(md).ok();
        writeln!(
            md,
            "| scenario | transport | median | min | files/s | MB/s |"
        )
        .ok();
        writeln!(md, "|---|---|---:|---:|---:|---:|").ok();
        println!("{}", md.trim_end());
        for name in &args.scenarios {
            for &t in &args.transports {
                let mut times = Vec::new();
                let mut last = None;
                for _ in 0..args.runs {
                    // The WSL localhost relay occasionally refuses a fresh port for 30 s
                    // (both versions are affected): retry such a run, but say so.
                    let mut attempt = 0;
                    let s = loop {
                        match scenario(&args, &base, name, t) {
                            Ok(s) => break s,
                            Err(e) if attempt < 2 => {
                                attempt += 1;
                                eprintln!("warning: {name} {t:?} failed ({e}), retrying");
                            }
                            Err(e) => return Err(e),
                        }
                    };
                    times.push(s.seconds);
                    last = Some(s);
                }
                let s = last.ok_or_else(|| io::Error::other("--runs must be >= 1"))?;
                let min = times.iter().copied().fold(f64::INFINITY, f64::min);
                let med = median(times);
                let files = if name == "noop" {
                    (args.small_files * 2) as f64 / med
                } else {
                    s.files as f64 / med
                };
                let mbps = s.bytes as f64 / med / 1e6;
                let line = format!(
                    "| {name} | {t:?} | {} | {} | {files:.0} | {mbps:.1} |",
                    fmt(med),
                    fmt(min)
                );
                println!("{line}");
                writeln!(md, "{line}").ok();
                std::thread::sleep(Duration::from_millis(200));
            }
        }
        if let Some(out) = &args.out {
            let mut f = fs::OpenOptions::new().create(true).append(true).open(out)?;
            writeln!(f, "{md}")?;
        }
        Ok(())
    }

    fn fmt(s: f64) -> String {
        if s < 1.0 {
            format!("{:.0} ms", s * 1e3)
        } else {
            format!("{s:.2} s")
        }
    }
}
