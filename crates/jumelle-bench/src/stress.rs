//! Stress tests and a head-to-head comparison for Jumelle (Windows + WSL).
//!
//! Drives the real `jumelle.exe` (the product, not the library) against a WSL distribution
//! and records wall time, peak memory of the controller and of the peer, and whether the
//! result is correct. Windows only.
//!
//! ```text
//! cargo build --release -p jumelle-cli -p jumelle-bench
//! target\release\jumelle-stress --peer /home/me/.local/bin/jumelle-peer all
//! target\release\jumelle-stress --peer ... --scale 10000,100000 scale wide
//! target\release\jumelle-stress --peer ... compare
//! ```
//!
//! Suites: `scale`, `wide`, `deep`, `huge`, `churn`, `hostile`, `compare`, `all`.

#[cfg(not(windows))]
fn main() {
    eprintln!("jumelle-stress drives wsl.exe and only runs on Windows");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    if let Err(e) = imp::main() {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
}

#[cfg(windows)]
mod imp {
    use serde_json::Value;
    use std::{
        collections::{BTreeMap, BTreeSet},
        fmt::Write as _,
        fs,
        io::{self, Read, Write},
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        time::{Duration, Instant},
    };

    const SUITES: &[&str] = &[
        "scale", "wide", "deep", "huge", "churn", "hostile", "compare",
    ];

    struct Ctx {
        jumelle: PathBuf,
        peer: String,
        distro: String,
        /// Windows scratch folder.
        base: PathBuf,
        /// Linux scratch folder (absolute).
        lbase: String,
        /// Peer wrapper that records the peer's peak memory.
        peer_rss: String,
        scale: Vec<usize>,
        churn_secs: u64,
        runs: usize,
        out: Option<PathBuf>,
        report: String,
    }

    fn other(e: impl ToString) -> io::Error {
        io::Error::other(e.to_string())
    }

    // ---------------------------------------------------------------- processes

    struct Run {
        secs: f64,
        code: Option<i32>,
        /// Peak working set of the process, MiB.
        peak_mib: f64,
        stdout: String,
        stderr: String,
    }

    fn peak_working_set(child: &Child) -> f64 {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::ProcessStatus::{
            K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
        };
        let mut c = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            PageFaultCount: 0,
            PeakWorkingSetSize: 0,
            WorkingSetSize: 0,
            QuotaPeakPagedPoolUsage: 0,
            QuotaPagedPoolUsage: 0,
            QuotaPeakNonPagedPoolUsage: 0,
            QuotaNonPagedPoolUsage: 0,
            PagefileUsage: 0,
            PeakPagefileUsage: 0,
        };
        // SAFETY: the handle is owned by `child`, which is borrowed (so not yet dropped or
        // closed); `c` is a writable PROCESS_MEMORY_COUNTERS whose size is passed as `cb`.
        let ok = unsafe { K32GetProcessMemoryInfo(child.as_raw_handle() as _, &mut c, c.cb) };
        if ok != 0 {
            c.PeakWorkingSetSize as f64 / 1048576.0
        } else {
            f64::NAN
        }
    }

    fn drain(mut r: impl Read + Send + 'static) -> std::thread::JoinHandle<String> {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            let _ = r.read_to_end(&mut v);
            String::from_utf8_lossy(&v).into_owned()
        })
    }

    fn run(cmd: &mut Command) -> io::Result<Run> {
        let start = Instant::now();
        let mut child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let out = drain(child.stdout.take().ok_or_else(|| other("stdout"))?);
        let err = drain(child.stderr.take().ok_or_else(|| other("stderr"))?);
        let status = child.wait()?;
        let secs = start.elapsed().as_secs_f64();
        let peak_mib = peak_working_set(&child);
        Ok(Run {
            secs,
            code: status.code(),
            peak_mib,
            stdout: out.join().unwrap_or_default(),
            stderr: err.join().unwrap_or_default(),
        })
    }

    /// `a | b`, timed until both exit.
    fn pipe(a: &mut Command, b: &mut Command) -> io::Result<Run> {
        let start = Instant::now();
        let mut first = a
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stream = first.stdout.take().ok_or_else(|| other("stdout"))?;
        let mut second = b
            .stdin(Stdio::from(stream))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let e1 = drain(first.stderr.take().ok_or_else(|| other("stderr"))?);
        let o2 = drain(second.stdout.take().ok_or_else(|| other("stdout"))?);
        let e2 = drain(second.stderr.take().ok_or_else(|| other("stderr"))?);
        let s1 = first.wait()?;
        let s2 = second.wait()?;
        let ok = s1.success() && s2.success();
        Ok(Run {
            secs: start.elapsed().as_secs_f64(),
            code: Some(if ok { 0 } else { 1 }),
            peak_mib: f64::NAN,
            stdout: o2.join().unwrap_or_default(),
            stderr: format!(
                "{}{}",
                e1.join().unwrap_or_default(),
                e2.join().unwrap_or_default()
            ),
        })
    }

    impl Ctx {
        fn wsl(&self) -> Command {
            let mut c = Command::new("wsl.exe");
            c.args(["-d", &self.distro, "--exec"]);
            c
        }

        /// Runs a POSIX shell script in WSL; arguments are `$1`...
        fn sh(&self, script: &str, args: &[&str]) -> io::Result<String> {
            let r = run(self.wsl().args(["/bin/sh", "-c", script, "sh"]).args(args))?;
            if r.code != Some(0) {
                return Err(other(format!("sh failed: {}", r.stderr.trim())));
            }
            Ok(r.stdout.trim().to_owned())
        }

        /// Runs a Python script in WSL; arguments are `sys.argv[1:]`.
        fn py(&self, script: &str, args: &[&str]) -> io::Result<String> {
            let mut child = self
                .wsl()
                .args(["python3", "-I", "-"])
                .args(args)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .ok_or_else(|| other("stdin"))?
                .write_all(script.as_bytes())?;
            let out = child.wait_with_output()?;
            if !out.status.success() {
                return Err(other(format!(
                    "python failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        }

        fn unc(&self, linux: &str) -> PathBuf {
            PathBuf::from(format!(
                r"\\wsl.localhost\{}{}",
                self.distro,
                linux.replace('/', "\\")
            ))
        }

        fn say(&mut self, text: &str) {
            println!("{text}");
            let _ = io::stdout().flush();
            self.report.push_str(text);
            self.report.push('\n');
        }

        fn row(&mut self, cells: &[String]) {
            self.say(&format!("| {} |", cells.join(" | ")));
        }

        /// Fresh Windows and Linux folders for one case.
        fn fresh(&self, name: &str) -> io::Result<(PathBuf, String)> {
            let win = self.base.join(name);
            if win.exists() {
                fs::remove_dir_all(&win)?;
            }
            fs::create_dir_all(&win)?;
            let lin = format!("{}/{name}", self.lbase);
            self.sh(r#"rm -rf "$1" && mkdir -p "$1""#, &[&lin])?;
            Ok((win, lin))
        }

        fn clean(&self, win: &Path, lin: &str) {
            let _ = fs::remove_dir_all(win);
            let _ = self.sh(r#"rm -rf "$1""#, &[lin]);
        }

        /// Runs `jumelle sync --json`. Returns the run, the report, and the peer's peak RSS.
        fn jumelle(
            &self,
            win: &Path,
            lin: &str,
            extra: &[&str],
            measure_peer: bool,
        ) -> io::Result<(Run, Value, f64)> {
            let peer = if measure_peer {
                &self.peer_rss
            } else {
                &self.peer
            };
            let r = run(Command::new(&self.jumelle)
                .arg("sync")
                .arg(win)
                .arg(lin)
                .args(["--distro", &self.distro, "--peer", peer, "--json"])
                .args(extra))?;
            if r.code == Some(2) || r.code.is_none() {
                return Err(other(format!("jumelle failed: {}", r.stderr.trim())));
            }
            let json = r.stdout.lines().last().unwrap_or("{}");
            let v: Value = serde_json::from_str(json).map_err(other)?;
            let rss = if measure_peer {
                self.sh(
                    r#"tail -n 1 "$1" 2>/dev/null || echo nan"#,
                    &[&format!("{}/peer-rss.log", self.lbase)],
                )?
                .parse::<f64>()
                .map(|kb| kb / 1024.0)
                .unwrap_or(f64::NAN)
            } else {
                f64::NAN
            };
            Ok((r, v, rss))
        }

        // ------------------------------------------------------------ data

        fn lin_files(&self, root: &str, n: usize, size: usize, dirs: usize) -> io::Result<()> {
            self.py(
                "import sys, os\n\
                 root = sys.argv[1]; n = int(sys.argv[2]); size = int(sys.argv[3]); d = int(sys.argv[4])\n\
                 chunk = bytes(range(256)) * (size // 256 + 1)\n\
                 for k in range(d): os.makedirs(f'{root}/dir{k:04}', exist_ok=True)\n\
                 for i in range(n):\n\
                 \x20   with open(f'{root}/dir{i % d:04}/file{i:07}.bin', 'wb') as f: f.write(i.to_bytes(8, 'little') + chunk[:max(size - 8, 0)])",
                &[root, &n.to_string(), &size.to_string(), &dirs.to_string()],
            )
            .map(drop)
        }

        fn lin_big(&self, path: &str, mib: usize) -> io::Result<()> {
            self.py(
                "import sys, hashlib\n\
                 block = hashlib.sha512(b'jumelle').digest() * 16384\n\
                 with open(sys.argv[1], 'wb') as out:\n\
                 \x20   for i in range(int(sys.argv[2])): out.write(i.to_bytes(8, 'little') + block[8:])",
                &[path, &mib.to_string()],
            )
            .map(drop)
        }

        /// (files, bytes, leftover temporary files) under a Linux folder.
        fn lin_stats(&self, root: &str) -> io::Result<(usize, u64, usize)> {
            let out = self.py(
                "import os, sys\n\
                 n = b = t = 0\n\
                 for d, _, fs in os.walk(sys.argv[1]):\n\
                 \x20   for f in fs:\n\
                 \x20       if f.startswith('.jumelle-tmp'): t += 1\n\
                 \x20       st = os.lstat(os.path.join(d, f)); n += 1; b += st.st_size\n\
                 print(n, b, t)",
                &[root],
            )?;
            let v: Vec<u64> = out
                .split_whitespace()
                .filter_map(|x| x.parse().ok())
                .collect();
            match v[..] {
                [n, b, t] => Ok((n as usize, b, t as usize)),
                _ => Err(other(format!("bad stats: {out}"))),
            }
        }
    }

    fn win_files(root: &Path, n: usize, size: usize, dirs: usize) -> io::Result<()> {
        let chunk: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
        for k in 0..dirs {
            fs::create_dir_all(root.join(format!("dir{k:04}")))?;
        }
        let next = AtomicUsize::new(0);
        std::thread::scope(|s| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    s.spawn(|| -> io::Result<()> {
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i >= n {
                                return Ok(());
                            }
                            let mut data = (i as u64).to_le_bytes().to_vec();
                            data.extend_from_slice(&chunk[..size.saturating_sub(8)]);
                            fs::write(
                                root.join(format!("dir{:04}", i % dirs))
                                    .join(format!("file{i:07}.bin")),
                                data,
                            )?;
                        }
                    })
                })
                .collect();
            workers.into_iter().try_for_each(|w| {
                w.join()
                    .unwrap_or_else(|_| Err(other("generator panicked")))
            })
        })
    }

    fn win_big(path: &Path, mib: usize) -> io::Result<()> {
        let mut block = Vec::with_capacity(1 << 20);
        while block.len() < 1 << 20 {
            block.extend_from_slice(blake3::hash(&block).as_bytes());
        }
        let mut out = io::BufWriter::with_capacity(4 << 20, fs::File::create(path)?);
        for i in 0..mib {
            block[..8].copy_from_slice(&(i as u64).to_le_bytes());
            out.write_all(&block)?;
        }
        out.flush()
    }

    /// (files, bytes, leftover temporary files) under a Windows folder.
    fn win_stats(root: &Path) -> io::Result<(usize, u64, usize)> {
        let (mut n, mut b, mut t) = (0, 0, 0);
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(&dir)? {
                let e = e?;
                let m = e.metadata()?;
                if m.is_dir() {
                    stack.push(e.path());
                } else {
                    n += 1;
                    b += m.len();
                    if e.file_name().to_string_lossy().starts_with(".jumelle-tmp") {
                        t += 1;
                    }
                }
            }
        }
        Ok((n, b, t))
    }

    /// Relative path → BLAKE3 of every file under `root` (Windows or `\\wsl.localhost`).
    fn hashes(root: &Path) -> io::Result<BTreeMap<String, [u8; 32]>> {
        let mut map = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for e in fs::read_dir(&dir)? {
                let e = e?;
                let ft = e.file_type()?;
                if ft.is_dir() {
                    stack.push(e.path());
                } else if ft.is_file() {
                    let rel = e
                        .path()
                        .strip_prefix(root)
                        .map_err(other)?
                        .to_string_lossy()
                        .replace('\\', "/");
                    match fs::read(e.path()) {
                        Ok(data) => {
                            map.insert(rel, *blake3::hash(&data).as_bytes());
                        }
                        Err(e) => return Err(other(format!("{rel}: {e}"))),
                    }
                }
            }
        }
        Ok(map)
    }

    fn mnt(p: &Path) -> String {
        let s = p.to_string_lossy().replace('\\', "/");
        match s.split_once(":/") {
            Some((drive, rest)) => format!("/mnt/{}/{rest}", drive.to_ascii_lowercase()),
            None => s,
        }
    }

    fn rate(n: usize, secs: f64) -> String {
        format!("{:.0}", n as f64 / secs)
    }

    fn mib(x: f64) -> String {
        if x.is_nan() {
            "-".into()
        } else {
            format!("{x:.0}")
        }
    }

    fn num(v: &Value, key: &str) -> u64 {
        v.get(key).and_then(Value::as_u64).unwrap_or(0)
    }

    fn len(v: &Value, key: &str) -> usize {
        v.get(key).and_then(Value::as_array).map_or(0, Vec::len)
    }

    fn median(mut v: Vec<f64>) -> f64 {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    // ---------------------------------------------------------------- suites

    fn scale(c: &mut Ctx) -> io::Result<()> {
        c.say("\n## Scale: many 4 KiB files\n");
        c.say("| case | files | time | files/s | controller peak MiB | peer peak MiB | check |");
        c.say("|---|---:|---:|---:|---:|---:|---|");
        for &n in &c.scale.clone() {
            let (win, lin) = c.fresh(&format!("scale-{n}"))?;
            win_files(&win, n, 4096, (n / 100).max(1))?;
            let (r, v, rss) = c.jumelle(&win, &lin, &[], true)?;
            let (files, _, temps) = c.lin_stats(&lin)?;
            let ok = files == n && temps == 0 && num(&v, "to_wsl") == n as u64;
            c.row(&[
                "Windows → WSL".into(),
                n.to_string(),
                format!("{:.2} s", r.secs),
                rate(n, r.secs),
                mib(r.peak_mib),
                mib(rss),
                if ok {
                    "ok".into()
                } else {
                    format!("FAIL: {files} files, {temps} temps, {v}")
                },
            ]);
            let (r, v, rss) = c.jumelle(&win, &lin, &[], true)?;
            let ok = num(&v, "to_wsl") + num(&v, "to_windows") == 0 && v["converged"] == true;
            c.row(&[
                "no-op".into(),
                n.to_string(),
                format!("{:.2} s", r.secs),
                rate(n * 2, r.secs),
                mib(r.peak_mib),
                mib(rss),
                if ok {
                    "ok".into()
                } else {
                    format!("FAIL: {v}")
                },
            ]);
            c.clean(&win, &lin);
        }
        let n = c
            .scale
            .iter()
            .copied()
            .filter(|&n| n <= 50_000)
            .max()
            .unwrap_or(10_000);
        let (win, lin) = c.fresh("scale-to-windows")?;
        c.lin_files(&lin, n, 4096, (n / 100).max(1))?;
        let (r, v, rss) = c.jumelle(&win, &lin, &[], true)?;
        let (files, _, temps) = win_stats(&win)?;
        let ok = files == n && temps == 0;
        c.row(&[
            "WSL → Windows".into(),
            n.to_string(),
            format!("{:.2} s", r.secs),
            rate(n, r.secs),
            mib(r.peak_mib),
            mib(rss),
            if ok {
                "ok".into()
            } else {
                format!("FAIL: {files} files, {temps} temps, {v}")
            },
        ]);
        let (r, v, rss) = c.jumelle(&win, &lin, &["--fast"], true)?;
        let _ = (r, v, rss);
        c.clean(&win, &lin);
        let (win, lin) = c.fresh("scale-to-windows-fast")?;
        c.lin_files(&lin, n, 4096, (n / 100).max(1))?;
        let (r, _v, rss) = c.jumelle(&win, &lin, &["--fast"], true)?;
        let (files, _, _) = win_stats(&win)?;
        c.row(&[
            "WSL → Windows, --fast".into(),
            n.to_string(),
            format!("{:.2} s", r.secs),
            rate(n, r.secs),
            mib(r.peak_mib),
            mib(rss),
            if files == n {
                "ok".into()
            } else {
                format!("FAIL: {files} files")
            },
        ]);
        c.clean(&win, &lin);
        Ok(())
    }

    fn wide(c: &mut Ctx) -> io::Result<()> {
        c.say("\n## One huge folder\n");
        c.say("| case | files | time | files/s | controller peak MiB | peer peak MiB | check |");
        c.say("|---|---:|---:|---:|---:|---:|---|");
        for (label, n, to_wsl) in [
            ("50 000 files in one folder → WSL", 50_000, true),
            ("20 000 files in one folder → Windows", 20_000, false),
        ] {
            let (win, lin) = c.fresh("wide")?;
            if to_wsl {
                win_files(&win, n, 1024, 1)?;
            } else {
                c.lin_files(&lin, n, 1024, 1)?;
            }
            let (r, _v, rss) = c.jumelle(&win, &lin, &[], true)?;
            let files = if to_wsl {
                c.lin_stats(&lin)?.0
            } else {
                win_stats(&win)?.0
            };
            c.row(&[
                label.into(),
                n.to_string(),
                format!("{:.2} s", r.secs),
                rate(n, r.secs),
                mib(r.peak_mib),
                mib(rss),
                if files == n {
                    "ok".into()
                } else {
                    format!("FAIL: {files} files")
                },
            ]);
            let (r, v, _) = c.jumelle(&win, &lin, &[], false)?;
            let ok = v["converged"] == true;
            c.row(&[
                "  then no-op".into(),
                n.to_string(),
                format!("{:.2} s", r.secs),
                rate(n * 2, r.secs),
                mib(r.peak_mib),
                "-".into(),
                if ok {
                    "ok".into()
                } else {
                    format!("FAIL: {v}")
                },
            ]);
            c.clean(&win, &lin);
        }
        Ok(())
    }

    fn deep(c: &mut Ctx) -> io::Result<()> {
        c.say("\n## Deep and long paths (WSL → Windows)\n");
        let (win, lin) = c.fresh("deep")?;
        // Paths of increasing length; component names are 50 bytes. Jumelle's limit is
        // 4 096 bytes per relative path; Windows' own limit is 32 767 UTF-16 units.
        let out = c.py(
            "import os, sys\n\
             root = sys.argv[1]; made = []\n\
             for target in (200, 1000, 3000, 4000, 4096, 4200, 8000):\n\
             \x20   parts = []; length = 0\n\
             \x20   while length + 51 + 12 < target: parts.append(f'{len(parts):02}' + 'd' * 48); length += 51\n\
             \x20   prefix = f'{target}-'; leaf = prefix + 'f' * max(1, target - length - len(prefix) - 4) + '.txt'\n\
             \x20   rel = '/'.join(parts + [leaf])\n\
             \x20   d = os.path.join(root, f'len{target}', os.path.dirname(rel))\n\
             \x20   try:\n\
             \x20       os.makedirs(d, exist_ok=True)\n\
             \x20       open(os.path.join(root, f'len{target}', rel), 'w').write('x')\n\
             \x20       made.append(f'{target}:{len(\"len%d/\" % target + rel)}')\n\
             \x20   except OSError as e: made.append(f'{target}:error {e.errno}')\n\
             # 1 000 nested one-letter folders\n\
             fd = os.open(root, os.O_RDONLY)\n\
             for name in ['depth'] + ['a'] * 1000:\n\
             \x20   os.mkdir(name, dir_fd=fd); nfd = os.open(name, os.O_RDONLY, dir_fd=fd); os.close(fd); fd = nfd\n\
             os.close(os.open('bottom.txt', os.O_WRONLY | os.O_CREAT, dir_fd=fd)); os.close(fd)\n\
             print(' '.join(made))",
            &[&lin],
        )?;
        let (r, v, _) = c.jumelle(&win, &lin, &[], false)?;
        let (files, _, _) = win_stats(&win)?;
        let skipped: Vec<String> = v["skipped"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|s| {
                        format!(
                            "{} ({})",
                            s["reason"],
                            s["path"].as_str().map_or(0, str::len)
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        c.say(&format!(
            "Created (target:actual relative length in bytes): `{out}`, plus a file under 1 000 nested folders.\n\n\
             Result in {:.2} s: {files} file(s) arrived on Windows; skipped: {}.",
            r.secs,
            if skipped.is_empty() { "none".into() } else { skipped.join(", ") }
        ));
        c.clean(&win, &lin);

        // Windows allows much longer paths than Linux: 3 000 and 6 000 bytes, Windows → WSL.
        let (win, lin) = c.fresh("deep")?;
        for target in [3000usize, 6000] {
            let mut p = win.join(format!("len{target}"));
            let mut length = 0;
            while length + 51 + 20 < target {
                p.push(format!("{:03}{}", length / 51, "d".repeat(47)));
                length += 51;
            }
            fs::create_dir_all(&p)?;
            fs::write(
                p.join(format!("{target}-{}.txt", "f".repeat(target - length - 12))),
                b"x",
            )?;
        }
        let (r, v, _) = c.jumelle(&win, &lin, &[], false)?;
        let skipped: Vec<String> = v["skipped"]
            .as_array()
            .map(|a| {
                a.iter()
                    .map(|s| {
                        format!(
                            "{} ({} bytes)",
                            s["reason"],
                            s["path"].as_str().map_or(0, str::len)
                        )
                    })
                    .collect()
            })
            .unwrap_or_default();
        c.say(&format!(
            "\nWindows → WSL with relative paths of about 3 000 and 6 000 bytes: {} copied in {:.2} s; skipped: {}.",
            num(&v, "to_wsl"),
            r.secs,
            if skipped.is_empty() { "none".into() } else { skipped.join(", ") }
        ));
        c.clean(&win, &lin);
        Ok(())
    }

    fn huge(c: &mut Ctx) -> io::Result<()> {
        c.say("\n## Huge files\n");
        c.say("| case | size | time | MB/s | controller peak MiB | peer peak MiB | check |");
        c.say("|---|---:|---:|---:|---:|---:|---|");
        let gib = 4;
        let mibs = gib * 1024;
        // To WSL.
        let (win, lin) = c.fresh("huge")?;
        win_big(&win.join("big.bin"), mibs)?;
        let (r, v, rss) = c.jumelle(&win, &lin, &["--max-file-size", "8GiB"], true)?;
        let same = hashes(&win)? == hashes(&c.unc(&lin))?;
        c.row(&[
            "Windows → WSL".into(),
            format!("{gib} GiB"),
            format!("{:.2} s", r.secs),
            format!("{:.0}", (mibs as f64 * 1.048576) / r.secs),
            mib(r.peak_mib),
            mib(rss),
            if same && num(&v, "to_wsl") == 1 {
                "ok, identical".into()
            } else {
                format!("FAIL: {v}")
            },
        ]);
        c.clean(&win, &lin);
        // To Windows.
        let (win, lin) = c.fresh("huge")?;
        c.lin_big(&format!("{lin}/big.bin"), mibs)?;
        let (r, v, rss) = c.jumelle(&win, &lin, &["--max-file-size", "8GiB"], true)?;
        let same = hashes(&win)? == hashes(&c.unc(&lin))?;
        c.row(&[
            "WSL → Windows".into(),
            format!("{gib} GiB"),
            format!("{:.2} s", r.secs),
            format!("{:.0}", (mibs as f64 * 1.048576) / r.secs),
            mib(r.peak_mib),
            mib(rss),
            if same && num(&v, "to_windows") == 1 {
                "ok, identical".into()
            } else {
                format!("FAIL: {v}")
            },
        ]);
        // Over the default 2 GiB limit: reported, not copied.
        let (_, v, _) = c
            .jumelle(&c.base.join("huge-empty"), &lin, &[], false)
            .or_else(|_| {
                fs::create_dir_all(c.base.join("huge-empty"))?;
                c.jumelle(&c.base.join("huge-empty"), &lin, &[], false)
            })?;
        let reason = v["skipped"][0]["reason"]
            .as_str()
            .unwrap_or("none")
            .to_owned();
        c.row(&[
            "over the default limit".into(),
            format!("{gib} GiB"),
            "-".into(),
            "-".into(),
            "-".into(),
            "-".into(),
            if reason == "TooLarge" {
                "ok, skipped as TooLarge".into()
            } else {
                format!("FAIL: {reason}")
            },
        ]);
        let _ = fs::remove_dir_all(c.base.join("huge-empty"));
        c.clean(&win, &lin);
        Ok(())
    }

    /// Both sides keep changing while syncs run; afterwards the pair must converge.
    fn churn(c: &mut Ctx) -> io::Result<()> {
        c.say(&format!(
            "\n## Churn: both sides change during syncs ({} s)\n",
            c.churn_secs
        ));
        let (win, lin) = c.fresh("churn")?;
        let n = 5_000;
        win_files(&win.join("w"), n, 2048, 50)?;
        c.lin_files(&format!("{lin}/l"), n, 2048, 50)?;
        let secs = c.churn_secs;
        // Linux churner: overwrite, append, create, delete, rename, at full speed.
        let linux = c
            .wsl()
            .args(["python3", "-I", "-c"])
            .arg(
                "import os, random, sys, time\n\
                 root = sys.argv[1]; end = time.time() + float(sys.argv[2]); rnd = random.Random(1); ops = 0\n\
                 while time.time() < end:\n\
                 \x20   files = []\n\
                 \x20   for d, _, fs in os.walk(root):\n\
                 \x20       files += [os.path.join(d, f) for f in fs if not f.startswith('.jumelle-tmp')]\n\
                 \x20   for _ in range(200):\n\
                 \x20       if not files: break\n\
                 \x20       f = rnd.choice(files); op = rnd.random()\n\
                 \x20       try:\n\
                 \x20           if op < 0.3: open(f, 'wb').write(os.urandom(rnd.randint(0, 65536)))\n\
                 \x20           elif op < 0.5: open(f, 'ab').write(b'more')\n\
                 \x20           elif op < 0.7: open(os.path.join(os.path.dirname(f), f'new{rnd.randint(0, 10**9)}.bin'), 'wb').write(os.urandom(1000))\n\
                 \x20           elif op < 0.85: os.remove(f)\n\
                 \x20           else: os.rename(f, f + '.r')\n\
                 \x20           ops += 1\n\
                 \x20       except OSError: pass\n\
                 print(ops)",
            )
            .arg(&lin)
            .arg(secs.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        // Windows churner, same mix.
        let stop = Arc::new(AtomicBool::new(false));
        let windows = {
            let (stop, root) = (stop.clone(), win.clone());
            std::thread::spawn(move || {
                let mut ops = 0u64;
                let mut x: u64 = 0x9E3779B97F4A7C15;
                let mut next = move || {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x
                };
                while !stop.load(Ordering::Relaxed) {
                    let mut files = Vec::new();
                    let mut stack = vec![root.clone()];
                    while let Some(d) = stack.pop() {
                        if let Ok(rd) = fs::read_dir(&d) {
                            for e in rd.flatten() {
                                let p = e.path();
                                if p.is_dir() {
                                    stack.push(p);
                                } else if !e
                                    .file_name()
                                    .to_string_lossy()
                                    .starts_with(".jumelle-tmp")
                                {
                                    files.push(p);
                                }
                            }
                        }
                    }
                    for _ in 0..200 {
                        if files.is_empty() || stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let f = &files[(next() as usize) % files.len()];
                        let op = next() % 100;
                        let r = if op < 30 {
                            fs::write(f, vec![(next() % 251) as u8; (next() % 65536) as usize])
                        } else if op < 50 {
                            fs::OpenOptions::new()
                                .append(true)
                                .open(f)
                                .and_then(|mut h| h.write_all(b"more"))
                        } else if op < 70 {
                            fs::write(
                                f.with_file_name(format!("new{}.bin", next() % 1_000_000_000)),
                                [1u8; 1000],
                            )
                        } else if op < 85 {
                            fs::remove_file(f)
                        } else {
                            fs::rename(f, f.with_extension("bin.r"))
                        };
                        if r.is_ok() {
                            ops += 1;
                        }
                    }
                }
                ops
            })
        };
        let start = Instant::now();
        let (mut passes, mut errors, mut copied) = (0, Vec::new(), 0u64);
        while start.elapsed() < Duration::from_secs(secs) {
            match c.jumelle(&win, &lin, &[], false) {
                Ok((_, v, _)) => {
                    passes += 1;
                    copied += num(&v, "to_wsl") + num(&v, "to_windows");
                }
                Err(e) => errors.push(e.to_string()),
            }
        }
        stop.store(true, Ordering::Relaxed);
        let win_ops = windows.join().unwrap_or(0);
        let lin_out = linux.wait_with_output()?;
        let lin_ops = String::from_utf8_lossy(&lin_out.stdout).trim().to_owned();
        // Settle: passes until nothing moves.
        let mut last = Value::Null;
        let mut settle = 0;
        for _ in 0..5 {
            let (_, v, _) = c.jumelle(&win, &lin, &[], false)?;
            settle += 1;
            let moved = num(&v, "to_wsl") + num(&v, "to_windows");
            last = v;
            if moved == 0 {
                break;
            }
        }
        // Check: no temporary files; every path is identical on both sides, or reported.
        let (_, _, wt) = win_stats(&win)?;
        let (_, _, lt) = c.lin_stats(&lin)?;
        let a = hashes(&win)?;
        let b = hashes(&c.unc(&lin))?;
        let conflicts: BTreeSet<String> = last["conflicts"]
            .as_array()
            .map(|x| {
                x.iter()
                    .filter_map(|p| p.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let skipped: BTreeSet<String> = last["skipped"]
            .as_array()
            .map(|x| {
                x.iter()
                    .filter_map(|s| s["path"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let only_one: Vec<&String> = a
            .keys()
            .filter(|k| !b.contains_key(*k))
            .chain(b.keys().filter(|k| !a.contains_key(*k)))
            .filter(|k| !skipped.contains(*k))
            .collect();
        let differ: BTreeSet<String> = a
            .iter()
            .filter(|(k, h)| b.get(*k).is_some_and(|o| o != *h))
            .map(|(k, _)| k.clone())
            .collect();
        let unreported: Vec<&String> = differ.difference(&conflicts).collect();
        let ok =
            errors.is_empty() && wt == 0 && lt == 0 && only_one.is_empty() && unreported.is_empty();
        c.say(&format!(
            "- {passes} syncs while Windows made {win_ops} changes and Linux {lin_ops}; {copied} files copied during the churn\n\
             - errors during the churn: {}\n\
             - settled after {settle} more pass(es); final: {} files on Windows, {} on WSL, {} conflict(s) reported (edits are not propagated in 0.2), {} skipped\n\
             - leftover temporary files: Windows {wt}, WSL {lt}; paths on one side only (not reported): {}; differing but not reported: {}\n\
             - **{}**",
            if errors.is_empty() { "none".to_string() } else { format!("{} ({})", errors.len(), errors[0]) },
            a.len(),
            b.len(),
            conflicts.len(),
            skipped.len(),
            only_one.len(),
            unreported.len(),
            if ok { "converged correctly" } else { "FAILED" }
        ));
        if !ok {
            c.say(&format!(
                "  examples: one side {:?}; unreported {:?}",
                only_one.iter().take(5).collect::<Vec<_>>(),
                unreported.iter().take(5).collect::<Vec<_>>()
            ));
        }
        c.clean(&win, &lin);
        Ok(())
    }

    /// Thousands of names and entries Windows cannot hold, created on the Linux side.
    fn hostile(c: &mut Ctx) -> io::Result<()> {
        c.say("\n## Hostile Linux tree (synced to Windows)\n");
        let parent = c.base.join("hostile-parent");
        let _ = fs::remove_dir_all(&parent);
        fs::create_dir_all(parent.join("root"))?;
        let win = parent.join("root");
        let lin = format!("{}/hostile", c.lbase);
        c.sh(r#"rm -rf "$1" && mkdir -p "$1""#, &[&lin])?;
        let made = c.py(
            "import os, random, sys\n\
             root = sys.argv[1].encode(); rnd = random.Random(7); kinds = {}\n\
             def put(kind, name, data=b'x'):\n\
             \x20   try:\n\
             \x20       with open(os.path.join(root, name), 'wb') as f: f.write(data)\n\
             \x20       kinds[kind] = kinds.get(kind, 0) + 1\n\
             \x20   except OSError: pass\n\
             alphabet = 'abcXYZ019 ._-éàüßøñ漢字かなКириллица😀🦀\\u200b\\u202e'\n\
             for i in range(3000): put('random unicode (valid)', (''.join(rnd.choice(alphabet) for _ in range(rnd.randint(1, 40))).strip(' .') or 'x').encode() + b'%d' % i)\n\
             for n in ['CON', 'nul.txt', 'COM1', 'lpt9.log', 'AUX', 'conin$', 'CLOCK$']: put('reserved device name', n.encode())\n\
             for ch in '<>:\"\\\\|?*': put('forbidden character', b'a' + ch.encode() + b'b')\n\
             for i in range(1, 32): put('control character', b'c' + bytes([i]) + b'd')\n\
             for n in [b'trailing.', b'trailing ', b'x' * 256]: put('bad trailing char / too long', n)\n\
             for i in range(200): put('invalid utf-8', b'bad\\xff\\xfe%d' % i)\n\
             for i in range(200): put('case collision', b'Readme%d.md' % i); put('case collision', b'README%d.MD' % i)\n\
             for i in range(200): put('stream name', b'file%d.txt:stream' % i)\n\
             for i in range(200):\n\
             \x20   os.symlink(b'/etc/passwd' if i % 2 else b'../../../../outside', os.path.join(root, b'link%d' % i)); kinds['symlink'] = kinds.get('symlink', 0) + 1\n\
             for i in range(50): os.mkfifo(os.path.join(root, b'fifo%d' % i)); kinds['fifo'] = kinds.get('fifo', 0) + 1\n\
             for i in range(50): put('hard link', b'h%d' % i); os.link(os.path.join(root, b'h%d' % i), os.path.join(root, b'h%d-2' % i))\n\
             print(sorted(kinds.items()))",
            &[&lin],
        )?;
        let before: Vec<_> = fs::read_dir(&parent)?
            .flatten()
            .map(|e| e.file_name())
            .collect();
        let (r, v, _) = c.jumelle(&win, &lin, &[], false)?;
        let after: Vec<_> = fs::read_dir(&parent)?
            .flatten()
            .map(|e| e.file_name())
            .collect();
        let mut reasons: BTreeMap<String, usize> = BTreeMap::new();
        for s in v["skipped"].as_array().into_iter().flatten() {
            *reasons
                .entry(s["reason"].as_str().unwrap_or("?").to_owned())
                .or_default() += 1;
        }
        let (files, _, temps) = win_stats(&win)?;
        let ok = before == after && temps == 0 && r.code == Some(1);
        c.say(&format!(
            "Created on Linux: {made}\n\n\
             One pass in {:.2} s (exit code {:?}): {} file(s) copied to Windows ({files} present), {} conflict(s); skipped by reason: {reasons:?}.\n\
             Nothing appeared next to the Windows root: {}; leftover temporary files: {temps}. **{}**",
            r.secs,
            r.code,
            num(&v, "to_windows"),
            len(&v, "conflicts"),
            before == after,
            if ok { "ok" } else { "FAILED" }
        ));
        let _ = fs::remove_dir_all(&parent);
        let _ = c.sh(r#"rm -rf "$1""#, &[&lin]);
        Ok(())
    }

    // ---------------------------------------------------------------- comparison

    #[derive(Clone, Copy, PartialEq)]
    enum Dir {
        ToWsl,
        ToWindows,
    }

    fn tool_run(c: &Ctx, tool: &str, dir: Dir, win: &Path, lin: &str) -> io::Result<Option<Run>> {
        let unc = c.unc(lin);
        let r = match (tool, dir) {
            ("jumelle", _) | ("jumelle --fast", _) => {
                let mut extra = vec![
                    "--direction",
                    if dir == Dir::ToWsl {
                        "to-wsl"
                    } else {
                        "to-windows"
                    },
                ];
                if tool.ends_with("--fast") {
                    extra.push("--fast");
                }
                c.jumelle(win, lin, &extra, false)?.0
            }
            ("tar, piped through wsl.exe", Dir::ToWsl) => pipe(
                Command::new("tar.exe")
                    .arg("-cf")
                    .arg("-")
                    .arg("-C")
                    .arg(win)
                    .arg("."),
                c.wsl().args(["tar", "-xf", "-", "-C", lin]),
            )?,
            ("tar, piped through wsl.exe", Dir::ToWindows) => pipe(
                c.wsl().args(["tar", "-cf", "-", "-C", lin, "."]),
                Command::new("tar.exe")
                    .arg("-xf")
                    .arg("-")
                    .arg("-C")
                    .arg(win),
            )?,
            ("robocopy /MT:8 via \\\\wsl.localhost", _) => {
                let (src, dst) = if dir == Dir::ToWsl {
                    (win.to_path_buf(), unc)
                } else {
                    (unc, win.to_path_buf())
                };
                let mut r = run(Command::new("robocopy").arg(&src).arg(&dst).args([
                    "/E", "/MT:8", "/NFL", "/NDL", "/NJH", "/NJS", "/NP", "/R:0", "/W:0",
                ]))?;
                // robocopy: 0-7 are success codes.
                r.code = r.code.map(|x| if x < 8 { 0 } else { x });
                r
            }
            ("rsync -a via /mnt/c (in WSL)", _) => {
                let (src, dst) = if dir == Dir::ToWsl {
                    (mnt(win), lin.to_owned())
                } else {
                    (lin.to_owned(), mnt(win))
                };
                run(c
                    .wsl()
                    .args(["rsync", "-a", &format!("{src}/"), &format!("{dst}/")]))?
            }
            ("cp -a via /mnt/c (in WSL)", _) => {
                let (src, dst) = if dir == Dir::ToWsl {
                    (mnt(win), lin.to_owned())
                } else {
                    (lin.to_owned(), mnt(win))
                };
                run(c
                    .wsl()
                    .args(["cp", "-a", &format!("{src}/."), &format!("{dst}/")]))?
            }
            _ => return Ok(None),
        };
        if r.code != Some(0) && !tool.starts_with("jumelle") {
            return Err(other(format!(
                "{tool} failed ({:?}): {}",
                r.code,
                r.stderr.trim()
            )));
        }
        Ok(Some(r))
    }

    fn compare(c: &mut Ctx) -> io::Result<()> {
        let tools = [
            "jumelle",
            "jumelle --fast",
            "tar, piped through wsl.exe",
            "robocopy /MT:8 via \\\\wsl.localhost",
            "rsync -a via /mnt/c (in WSL)",
            "cp -a via /mnt/c (in WSL)",
        ];
        let incremental = [
            "jumelle",
            "robocopy /MT:8 via \\\\wsl.localhost",
            "rsync -a via /mnt/c (in WSL)",
        ];
        c.say(&format!(
            "\n## Comparison with other ways to copy a tree between Windows and WSL\n\n\
             Median of {} runs, fresh destination each run. `no-op` re-runs the tool on an \
             already identical destination (tools with an incremental mode only). Only Jumelle \
             verifies content (BLAKE3) and, without `--fast`, flushes to disk.\n",
            c.runs
        ));
        c.say("| dataset | direction | tool | median | min | files/s or MB/s | check |");
        c.say("|---|---|---|---:|---:|---:|---|");
        struct Data {
            name: &'static str,
            files: usize,
            bytes: u64,
        }
        let datasets = [
            Data {
                name: "10 000 × 4 KiB",
                files: 10_000,
                bytes: 10_000 * 4096,
            },
            Data {
                name: "1 × 1 GiB",
                files: 1,
                bytes: 1 << 30,
            },
        ];
        for d in &datasets {
            for dir in [Dir::ToWsl, Dir::ToWindows] {
                let (src_win, src_lin) = c.fresh("cmp-src")?;
                match (dir, d.files) {
                    (Dir::ToWsl, 1) => win_big(&src_win.join("big.bin"), 1024)?,
                    (Dir::ToWsl, n) => win_files(&src_win, n, 4096, 100)?,
                    (Dir::ToWindows, 1) => c.lin_big(&format!("{src_lin}/big.bin"), 1024)?,
                    (Dir::ToWindows, n) => c.lin_files(&src_lin, n, 4096, 100)?,
                }
                let arrow = if dir == Dir::ToWsl {
                    "Windows → WSL"
                } else {
                    "WSL → Windows"
                };
                for tool in tools {
                    let mut times = Vec::new();
                    let mut check = String::from("ok");
                    for _ in 0..c.runs {
                        let (dst_win, dst_lin) = c.fresh("cmp-dst")?;
                        let (win, lin) = if dir == Dir::ToWsl {
                            (src_win.clone(), dst_lin.clone())
                        } else {
                            (dst_win.clone(), src_lin.clone())
                        };
                        let Some(r) = tool_run(c, tool, dir, &win, &lin)? else {
                            continue;
                        };
                        times.push(r.secs);
                        let (files, bytes, _) = if dir == Dir::ToWsl {
                            c.lin_stats(&dst_lin)?
                        } else {
                            win_stats(&dst_win)?
                        };
                        if files != d.files || bytes != d.bytes {
                            check = format!("FAIL: {files} files, {bytes} bytes");
                        }
                        // Incremental re-run on the identical destination.
                        if incremental.contains(&tool) && times.len() == c.runs {
                            let r2 = tool_run(c, tool, dir, &win, &lin)?;
                            if let Some(r2) = r2 {
                                c.row(&[
                                    d.name.into(),
                                    arrow.into(),
                                    format!("{tool}, no-op"),
                                    format!("{:.2} s", r2.secs),
                                    "-".into(),
                                    "-".into(),
                                    "ok".into(),
                                ]);
                            }
                        }
                        c.clean(&dst_win, &dst_lin);
                    }
                    if times.is_empty() {
                        continue;
                    }
                    let min = times.iter().copied().fold(f64::INFINITY, f64::min);
                    let med = median(times);
                    let speed = if d.files > 1 {
                        format!("{} files/s", rate(d.files, med))
                    } else {
                        format!("{:.0} MB/s", d.bytes as f64 / 1e6 / med)
                    };
                    c.row(&[
                        d.name.into(),
                        arrow.into(),
                        tool.into(),
                        format!("{med:.2} s"),
                        format!("{min:.2} s"),
                        speed,
                        check,
                    ]);
                }
                c.clean(&src_win, &src_lin);
            }
        }
        Ok(())
    }

    // ---------------------------------------------------------------- main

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

    fn usage() -> String {
        format!(
            "usage: jumelle-stress --peer LINUX_PATH [--jumelle PATH] [--distro Ubuntu] \
             [--scale 10000,50000,100000,200000] [--churn-secs 60] [--runs 3] [--out FILE] \
             SUITE... ({}, all)",
            SUITES.join(", ")
        )
    }

    pub fn main() -> io::Result<()> {
        let exe_dir = std::env::current_exe()?
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        let mut jumelle = exe_dir.join("jumelle.exe");
        let mut peer = std::env::var("JUMELLE_TEST_PEER").unwrap_or_default();
        let mut distro = std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into());
        let mut sizes = vec![10_000, 50_000, 100_000, 200_000];
        let mut churn_secs = 60;
        let mut runs = 3;
        let mut out = None;
        let mut suites = Vec::new();
        let mut it = std::env::args().skip(1);
        while let Some(a) = it.next() {
            let mut value = || it.next().ok_or_else(|| other(usage()));
            match a.as_str() {
                "--peer" => peer = value()?,
                "--jumelle" => jumelle = value()?.into(),
                "--distro" => distro = value()?,
                "--scale" => {
                    sizes = value()?
                        .split(',')
                        .map(|s| s.parse().map_err(other))
                        .collect::<io::Result<_>>()?
                }
                "--churn-secs" => churn_secs = value()?.parse().map_err(other)?,
                "--runs" => runs = value()?.parse().map_err(other)?,
                "--out" => out = Some(PathBuf::from(value()?)),
                "-h" | "--help" => {
                    println!("{}", usage());
                    return Ok(());
                }
                "all" => suites.extend(SUITES.iter().map(|s| s.to_string())),
                s if SUITES.contains(&s) => suites.push(s.to_owned()),
                s => return Err(other(format!("unknown argument {s}\n{}", usage()))),
            }
        }
        if peer.is_empty() || suites.is_empty() {
            return Err(other(usage()));
        }
        let base = std::env::current_dir()?.join("target").join("stress-tmp");
        fs::create_dir_all(&base)?;
        let mut c = Ctx {
            jumelle,
            peer: peer.clone(),
            distro,
            base,
            lbase: String::new(),
            peer_rss: String::new(),
            scale: sizes,
            churn_secs,
            runs: runs.max(1),
            out,
            report: String::new(),
        };
        c.lbase = c.sh(
            r#"d="$HOME/.cache/jumelle-dev/stress"; rm -rf "$d"; mkdir -p "$d"; echo "$d""#,
            &[],
        )?;
        // Peer wrapper that records the peer's peak RSS after each session.
        c.peer_rss = format!("{}/peer-rss", c.lbase);
        c.sh(
            r#"cat > "$1" <<EOF
#!/usr/bin/env python3
import os, resource, subprocess, sys
peer = os.path.expanduser("$2")
r = subprocess.run([peer] + sys.argv[1:])
with open("$3", "a") as f: f.write("%d\n" % resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)
sys.exit(r.returncode)
EOF
chmod 755 "$1""#,
            &[&c.peer_rss, &peer, &format!("{}/peer-rss.log", c.lbase)],
        )?;
        let (cpu, io_c) = canary(&c.base)?;
        let version = run(Command::new(&c.jumelle).arg("--version"))?
            .stdout
            .trim()
            .to_owned();
        let mut head = String::new();
        let _ = write!(
            head,
            "# jumelle-stress\n\n{version}; canary: cpu {:.0} ms, io {:.0} ms; distro {}",
            cpu * 1e3,
            io_c * 1e3,
            c.distro
        );
        c.say(&head);
        for s in suites {
            let started = Instant::now();
            let result = match s.as_str() {
                "scale" => scale(&mut c),
                "wide" => wide(&mut c),
                "deep" => deep(&mut c),
                "huge" => huge(&mut c),
                "churn" => churn(&mut c),
                "hostile" => hostile(&mut c),
                "compare" => compare(&mut c),
                _ => Ok(()),
            };
            if let Err(e) = result {
                c.say(&format!("\n**{s} aborted: {e}**"));
            }
            eprintln!("[{s} took {:.0} s]", started.elapsed().as_secs_f64());
        }
        let _ = c.sh(r#"rm -rf "$1""#, &[&c.lbase.clone()]);
        if let Some(path) = &c.out {
            fs::write(path, &c.report)?;
        }
        Ok(())
    }
}
