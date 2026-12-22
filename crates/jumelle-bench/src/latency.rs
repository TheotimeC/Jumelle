//! Edit-to-visible latency of a running `jumelle watch`, in both directions.
//!
//! ```text
//! cargo run --release -p jumelle-bench --bin jumelle-latency -- \
//!     --jumelle target/release/jumelle.exe --peer /home/me/.local/bin/jumelle-peer
//! ```
//!
//! Every sample is timed on one clock, the Windows one. A helper process in WSL waits for
//! a file (or writes one) on request and answers over its pipes; `pipe` in the output is
//! that round trip alone, included in every sample. Scenarios:
//!
//! * `edit`, `create`, `delete`: one file, on an idle session;
//! * `burst`: 20 files at once, until the last one arrived;
//! * `chain`: the next edit is made as soon as the previous one arrived;
//! * `noisy`: an edit while another file of the same side is rewritten every 50 ms (a log).

#[cfg(not(windows))]
fn main() {
    eprintln!("jumelle-latency drives wsl.exe and only runs on Windows");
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
    use std::{
        fs,
        io::{self, BufRead, BufReader, Write},
        path::{Path, PathBuf},
        process::{Child, ChildStdin, ChildStdout, Command, Stdio},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        time::{Duration, Instant},
    };

    const HELPER: &str = r#"
import os, sys, threading, time
root = os.path.expanduser(sys.argv[1])
os.makedirs(root, exist_ok=True)
noise = None
def holds(p, token):
    try:
        with open(p) as f: return f.read(len(token)) == token
    except OSError: return False
def until(check):
    end = time.monotonic() + 30
    while not check():
        if time.monotonic() > end: return "timeout"
        time.sleep(0.0002)
    return "ok"
def put(p, token):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "w") as f: f.write(token + "\n" + "x" * 2000)
def make_noise(stop, p):
    n = 0
    while not stop.wait(0.05):
        n += 1
        put(p, "noise%d" % n)
for line in sys.stdin:
    cmd, *a = line.split()
    p = os.path.join(root, a[0]) if a else root
    r = "ok"
    if cmd == "wait": r = until(lambda: holds(p, a[1]))
    elif cmd == "gone": r = until(lambda: not os.path.lexists(p))
    elif cmd == "waitn": r = until(lambda: all(holds(p + str(i), a[1]) for i in range(int(a[2]))))
    elif cmd == "write": put(p, a[1])
    elif cmd == "writen":
        for i in range(int(a[2])): put(p + str(i), a[1])
    elif cmd == "rm": os.unlink(p)
    elif cmd == "noise":
        noise = threading.Event()
        threading.Thread(target=make_noise, args=(noise, p), daemon=True).start()
    elif cmd == "quiet": noise.set()
    print(r, flush=True)
"#;

    struct Args {
        jumelle: PathBuf,
        peer: String,
        distro: String,
        label: String,
        files: usize,
        samples: usize,
        scenarios: Vec<String>,
        extra: Vec<String>,
        out: Option<PathBuf>,
        /// Where Jumelle's messages go (with `JUMELLE_TRACE=1`, each phase of a round).
        trace: Option<PathBuf>,
    }

    fn other(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
        io::Error::other(e)
    }

    fn args() -> io::Result<Args> {
        let mut a = Args {
            jumelle: "target/release/jumelle.exe".into(),
            peer: "~/.local/bin/jumelle-peer".into(),
            distro: "Ubuntu".into(),
            label: "local".into(),
            files: 1000,
            samples: 20,
            scenarios: ["edit", "create", "delete", "burst", "chain", "noisy"]
                .map(String::from)
                .to_vec(),
            extra: Vec::new(),
            out: None,
            trace: None,
        };
        let mut it = std::env::args().skip(1);
        while let Some(flag) = it.next() {
            let mut value = || it.next().ok_or_else(|| other(format!("{flag}: no value")));
            match flag.as_str() {
                "--jumelle" => a.jumelle = value()?.into(),
                "--peer" => a.peer = value()?,
                "--distro" => a.distro = value()?,
                "--label" => a.label = value()?,
                "--files" => a.files = value()?.parse().map_err(other)?,
                "--samples" => a.samples = value()?.parse().map_err(other)?,
                "--scenario" => a.scenarios = value()?.split(',').map(String::from).collect(),
                "--arg" => a.extra.push(value()?),
                "--out" => a.out = Some(value()?.into()),
                "--trace" => a.trace = Some(value()?.into()),
                _ => {
                    return Err(other(format!(
                        "unknown flag {flag}; flags: --jumelle EXE --peer PATH --distro NAME \
                         --label TEXT --files N --samples N --scenario a,b --arg JUMELLE_FLAG \
                         --out FILE (appended JSON lines) --trace FILE"
                    )));
                }
            }
        }
        Ok(a)
    }

    /// The process in WSL that sees and makes changes there.
    struct Wsl {
        child: Child,
        input: ChildStdin,
        output: BufReader<ChildStdout>,
    }

    impl Wsl {
        fn start(distro: &str, root: &str) -> io::Result<Self> {
            let script = format!("{root}.py");
            let mut tee = Command::new("wsl.exe")
                .args(["-d", distro, "--exec", "tee", &script])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?;
            (tee.stdin.take().ok_or_else(|| other("no stdin"))?).write_all(HELPER.as_bytes())?;
            tee.wait()?;
            let mut child = Command::new("wsl.exe")
                .args(["-d", distro, "--exec", "python3", "-I", &script, root])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?;
            let input = child.stdin.take().ok_or_else(|| other("no stdin"))?;
            let output = child.stdout.take().ok_or_else(|| other("no stdout"))?;
            let mut wsl = Self {
                child,
                input,
                output: BufReader::new(output),
            };
            wsl.call("ping")?;
            Ok(wsl)
        }

        fn send(&mut self, line: &str) -> io::Result<()> {
            self.input.write_all(format!("{line}\n").as_bytes())?;
            self.input.flush()
        }

        fn answer(&mut self) -> io::Result<()> {
            let mut line = String::new();
            self.output.read_line(&mut line)?;
            match line.trim() {
                "ok" => Ok(()),
                e => Err(other(format!("WSL helper: {e:?}"))),
            }
        }

        fn call(&mut self, line: &str) -> io::Result<()> {
            self.send(line)?;
            self.answer()
        }
    }

    fn put(path: &Path, token: &str) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        // The copy of the previous edit may hold the file for an instant.
        let end = Instant::now() + Duration::from_secs(2);
        loop {
            match fs::write(path, format!("{token}\n{}", "x".repeat(2000))) {
                Err(_) if Instant::now() < end => std::thread::sleep(Duration::from_millis(1)),
                other => return other,
            }
        }
    }

    fn until(check: impl Fn() -> bool) -> io::Result<()> {
        let end = Instant::now() + Duration::from_secs(30);
        while !check() {
            if Instant::now() > end {
                return Err(other("a change did not reach Windows in 30 s"));
            }
            std::thread::sleep(Duration::from_micros(300));
        }
        Ok(())
    }

    fn holds(path: &Path, token: &str) -> bool {
        fs::read(path).is_ok_and(|b| b.starts_with(token.as_bytes()))
    }

    /// Irregular pauses, so that samples do not fall in step with a timer.
    fn pause(i: usize) {
        std::thread::sleep(Duration::from_millis(200 + (i as u64 * 73) % 170));
    }

    const BURST: usize = 20;

    struct Pair {
        win: PathBuf,
        wsl: Wsl,
    }

    impl Pair {
        fn sample(&mut self, scenario: &str, to_wsl: bool, i: usize) -> io::Result<Duration> {
            let way = if to_wsl { "w" } else { "l" };
            let token = format!("{scenario}-{way}-{i}-end");
            let rel = match scenario {
                "create" => format!("made/{way}{i}.txt"),
                "delete" => format!("gone/{way}{i}.txt"),
                "burst" => format!("burst/{way}/f"),
                _ => format!("d1/edit-{way}.txt"),
            };
            let path = self.win.join(&rel);
            let n = |p: &Path, i: usize| PathBuf::from(format!("{}{i}", p.display()));
            if scenario == "delete" {
                // What to delete, on both sides first.
                self.wsl.send(&format!("wait {rel} {token}"))?;
                put(&path, &token)?;
                self.wsl.answer()?;
            }
            if to_wsl {
                match scenario {
                    "delete" => self.wsl.send(&format!("gone {rel}"))?,
                    "burst" => self.wsl.send(&format!("waitn {rel} {token} {BURST}"))?,
                    _ => self.wsl.send(&format!("wait {rel} {token}"))?,
                }
                if scenario != "chain" {
                    pause(i);
                }
                let start = Instant::now();
                match scenario {
                    "delete" => fs::remove_file(&path)?,
                    "burst" => (0..BURST).try_for_each(|k| put(&n(&path, k), &token))?,
                    _ => put(&path, &token)?,
                }
                self.wsl.answer()?;
                Ok(start.elapsed())
            } else {
                if scenario != "chain" {
                    pause(i);
                }
                let start = Instant::now();
                match scenario {
                    "delete" => {
                        self.wsl.call(&format!("rm {rel}"))?;
                        until(|| !path.exists())?;
                    }
                    "burst" => {
                        self.wsl.call(&format!("writen {rel} {token} {BURST}"))?;
                        until(|| (0..BURST).all(|k| holds(&n(&path, k), &token)))?;
                    }
                    _ => {
                        self.wsl.call(&format!("write {rel} {token}"))?;
                        until(|| holds(&path, &token))?;
                    }
                }
                Ok(start.elapsed())
            }
        }

        fn run(
            &mut self,
            scenario: &str,
            to_wsl: bool,
            samples: usize,
        ) -> io::Result<Vec<Duration>> {
            let noise = Arc::new(AtomicBool::new(scenario == "noisy" && to_wsl));
            let writer = noise.load(Ordering::Relaxed).then(|| {
                let (noise, path) = (noise.clone(), self.win.join("d2/noise.log"));
                std::thread::spawn(move || {
                    let mut n = 0;
                    while noise.load(Ordering::Relaxed) {
                        n += 1;
                        let _ = put(&path, &format!("noise{n}"));
                        std::thread::sleep(Duration::from_millis(50));
                    }
                })
            });
            if scenario == "noisy" && !to_wsl {
                self.wsl.call("noise d2/noise.log")?;
            }
            // The first sample of a scenario is a warm-up.
            let result = (0..=samples)
                .map(|i| self.sample(scenario, to_wsl, i))
                .collect::<io::Result<Vec<_>>>();
            if scenario == "noisy" && !to_wsl {
                self.wsl.call("quiet")?;
            }
            noise.store(false, Ordering::Relaxed);
            if let Some(w) = writer {
                let _ = w.join();
            }
            Ok(result?.split_off(1))
        }
    }

    fn ms(d: Duration) -> f64 {
        (d.as_secs_f64() * 10_000.0).round() / 10.0
    }

    /// CPU time of a fixed computation: a loaded machine shows.
    fn canary() -> f64 {
        let data = vec![7u8; 64 << 20];
        let start = Instant::now();
        std::hint::black_box(blake3::hash(&data));
        ms(start.elapsed())
    }

    pub fn main() -> io::Result<()> {
        let a = args()?;
        let id = std::process::id();
        let base = std::env::temp_dir().join(format!("jumelle-latency-{id}"));
        let win = base.join("tree");
        // Next to the peer: on the disk a real tree would be on, which /tmp may not be.
        let (home, _) = (a.peer.rsplit_once('/')).ok_or_else(|| other("--peer: not a path"))?;
        let linux = format!("{home}/jumelle-latency-{id}");
        for i in 0..a.files {
            let dir = win.join(format!("d{}", i / 50));
            if i % 50 == 0 {
                fs::create_dir_all(&dir)?;
            }
            fs::write(dir.join(format!("f{i}.txt")), format!("file {i}\n"))?;
        }
        fs::create_dir_all(&win)?;
        let mut wsl = Wsl::start(&a.distro, &linux)?;
        let mut child = Command::new(&a.jumelle)
            .arg("watch")
            .arg(&win)
            .arg(&linux)
            .args(["--distro", &a.distro, "--peer", &a.peer])
            .args(["--json", "--quiet", "--stop-on-eof"])
            .args(&a.extra)
            .env("LOCALAPPDATA", base.join("local"))
            .env("JUMELLE_DAEMON_ENDPOINT", format!("latency-{id}"))
            .current_dir(&base)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(match &a.trace {
                Some(file) => fs::File::create(file)?.into(),
                None => Stdio::null(),
            })
            .spawn()?;
        let mut lines = BufReader::new(child.stdout.take().ok_or_else(|| other("no stdout"))?);
        let result = (|| {
            let mut line = String::new();
            while !line.contains("\"windows_files\"") {
                line.clear();
                if lines.read_line(&mut line)? == 0 {
                    return Err(other("jumelle ended before its first round"));
                }
            }
            std::thread::spawn(move || io::copy(&mut lines, &mut io::sink()));
            let start = Instant::now();
            for _ in 0..50 {
                wsl.call("ping")?;
            }
            let pipe = ms(start.elapsed() / 50);
            println!(
                "{}: {} files, {} samples, pipe {pipe} ms, canary {} ms",
                a.label,
                a.files,
                a.samples,
                canary()
            );
            println!("| scenario | direction | median ms | p90 | max |\n|---|---|---:|---:|---:|");
            let mut pair = Pair {
                win: win.clone(),
                wsl,
            };
            for scenario in &a.scenarios {
                for to_wsl in [true, false] {
                    let mut t: Vec<f64> = pair
                        .run(scenario, to_wsl, a.samples)?
                        .into_iter()
                        .map(ms)
                        .collect();
                    t.sort_by(f64::total_cmp);
                    let at = |q: f64| t[((t.len() - 1) as f64 * q).round() as usize];
                    let way = if to_wsl { "to WSL" } else { "to Windows" };
                    println!(
                        "| {scenario} | {way} | {} | {} | {} |",
                        at(0.5),
                        at(0.9),
                        at(1.0)
                    );
                    if let Some(out) = &a.out {
                        let row = serde_json::json!({
                            "label": a.label, "files": a.files, "scenario": scenario,
                            "direction": way, "pipe_ms": pipe, "sorted_ms": t,
                        });
                        let mut f = fs::OpenOptions::new().create(true).append(true).open(out)?;
                        writeln!(f, "{row}")?;
                    }
                }
            }
            println!("canary after: {} ms", canary());
            Ok(pair.wsl)
        })();
        // End of standard input: a last flush, then it exits.
        drop(child.stdin.take());
        let _ = child.wait();
        let done = result.map(|mut wsl| {
            drop(wsl.input);
            let _ = wsl.child.wait();
        });
        let _ = Command::new("wsl.exe")
            .args(["-d", &a.distro, "--exec", "rm", "-rf", &linux])
            .arg(format!("{linux}.py"))
            .status();
        let _ = fs::remove_dir_all(&base);
        done
    }
}
