//! Launching the peer inside WSL and connecting to it.

use crate::peer::Duplex;
use crate::{
    Session, SyncOptions, SyncReport,
    tree::lock,
    wire::{OutOfPatience, Waiting, authenticate, invalid, random},
};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddrV4, TcpStream},
    path::PathBuf,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// How the controller reaches the peer. Both launch the same `jumelle-peer` binary in the
/// selected WSL distribution through `wsl.exe`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Transport {
    /// Data flows through the stdin/stdout pipes of `wsl.exe`. Recommended: fastest setup
    /// and works everywhere WSL works.
    #[default]
    WslStdio,
    /// The pipes only bootstrap a random key and port; data then flows over an
    /// authenticated loopback TCP connection. Needs WSL localhost forwarding.
    LocalTcp,
}

/// A Windows folder and a Linux folder kept in sync through a WSL distribution.
///
/// ```no_run
/// use jumelle::{FolderPair, SyncOptions, Transport};
///
/// let pair = FolderPair {
///     windows_root: r"C:\work\notes".into(),
///     distribution: "Ubuntu".into(),
///     linux_root: "~/notes".into(),
///     peer: "~/.local/bin/jumelle-peer".into(),
/// };
/// let report = pair.sync_with(Transport::WslStdio, &SyncOptions::default().ignore(["target/"]))?;
/// println!("{report}");
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Clone, Debug)]
pub struct FolderPair {
    /// The Windows folder, as an absolute path. Created by the first sync if missing.
    pub windows_root: PathBuf,
    /// The WSL distribution name, as listed by `wsl --list`. Empty: the default
    /// distribution.
    pub distribution: String,
    /// The Linux folder: an absolute path, or `~/...` for the distribution user's home.
    /// Created by the first sync if missing.
    pub linux_root: String,
    /// Linux path of the trusted `jumelle-peer` binary, outside both folders: absolute, or
    /// `~/...` (for example `~/.local/bin/jumelle-peer`, where `jumelle install-peer`
    /// puts it).
    pub peer: String,
}

impl FolderPair {
    /// Syncs once with default options.
    pub fn sync(&self, transport: Transport) -> io::Result<SyncReport> {
        self.sync_with(transport, &SyncOptions::default())
    }

    /// Syncs once with the given options.
    pub fn sync_with(&self, transport: Transport, options: &SyncOptions) -> io::Result<SyncReport> {
        self.connect(transport, options.clone())?.sync()
    }

    /// Starts the peer and returns a [`Session`] for repeated syncs. Each later sync skips
    /// the process start (about 100-200 ms) and re-reads only changed files.
    pub fn connect(&self, transport: Transport, options: SyncOptions) -> io::Result<Session> {
        self.validate()?;
        let limits = crate::limits::peer_env(&options);
        let limits = limits.as_deref();
        let store = (options.wsl_store.as_deref())
            .map(|dir| self.wsl_store_folder(dir))
            .transpose()?;
        let store = store.as_deref();
        let (input, output, link): (Box<dyn Read + Send>, Box<dyn Write + Send>, Link) =
            match transport {
                Transport::WslStdio => {
                    let (link, stdin, stdout) = self.spawn("stdio", limits, store)?;
                    let activity = Activity::new();
                    link.watch(activity.clone(), options.idle_timeout);
                    (
                        Box::new(Watched::new(stdout, activity.clone())),
                        Box::new(Watched::new(stdin, activity)),
                        link,
                    )
                }
                Transport::LocalTcp => {
                    let (link, stream, (input, output)) =
                        self.spawn_tcp(options.idle_timeout, limits, store)?;
                    // The WSL relay does not always forward a dead peer's reset: close the
                    // socket ourselves when the process ends.
                    link.close_on_exit(stream);
                    // Socket timeouts alone are not enough: the WSL localhost relay can
                    // stall both directions of a connection indefinitely (observed under
                    // load). The watchdog stops the peer, which closes the socket.
                    let activity = Activity::new();
                    link.watch(activity.clone(), options.idle_timeout);
                    (
                        Box::new(Watched::new(input, activity.clone())),
                        Box::new(Watched::new(output, activity)),
                        link,
                    )
                }
            };
        let mut session = Session::open(
            &self.windows_root,
            input,
            output,
            options,
            Some(link),
            Some((&self.linux_root, &self.distribution)),
        )?;
        if transport == Transport::LocalTcp {
            session.duplex = Duplex::Half;
        }
        Ok(session)
    }

    /// Read-only checks of a Windows store outside the folder (`store-dir`, ADR 0022), for
    /// `jumelle doctor`: the Windows folder is on a local NTFS or ReFS drive, and
    /// `store_dir` is reached without links, junctions or mount points, outside the folder
    /// and on its volume. Returns what the store holds, in words. Nothing is created.
    pub fn check_windows_store(&self, store_dir: &std::path::Path) -> io::Result<String> {
        let root = std::path::absolute(&self.windows_root)?;
        let key = crate::session::session_key(&root, Some((&self.linux_root, &self.distribution)));
        let ext = crate::store::external::External::new(store_dir.to_path_buf(), &key);
        if !root.is_dir() {
            return Ok(format!(
                "{} (checked when the Windows folder exists)",
                ext.folder().display()
            ));
        }
        let tree = crate::tree::Tree::open(&root)?;
        crate::store::external::check(&tree, &root, &ext)
    }

    /// The folder in `store_dir` that holds this pair's Windows store (ADR 0022).
    pub fn windows_store_folder(&self, store_dir: &std::path::Path) -> io::Result<PathBuf> {
        let root = std::path::absolute(&self.windows_root)?;
        let key = crate::session::session_key(&root, Some((&self.linux_root, &self.distribution)));
        Ok(crate::store::external::External::new(store_dir.to_path_buf(), &key).folder())
    }

    /// The folder in `store_dir` (a Linux path, absolute or `~/...`) that holds this
    /// pair's WSL store (ADR 0027).
    pub fn wsl_store_folder(&self, store_dir: &str) -> io::Result<String> {
        let dir = store_dir.trim_end_matches('/');
        let below = dir.strip_prefix('~').unwrap_or(dir);
        let plain = |c: &str| !matches!(c, "" | "." | "..") && !c.contains(['\0', '\n']);
        if !below.starts_with('/') || !below.split('/').skip(1).all(plain) {
            return Err(invalid(format!(
                "wsl-store-dir must be a Linux folder, ~/name or /path/name, not {store_dir:?}"
            )));
        }
        let root = std::path::absolute(&self.windows_root)?;
        let key = crate::session::session_key(&root, Some((&self.linux_root, &self.distribution)));
        let name = crate::store::external::External::new(PathBuf::new(), &key).name;
        Ok(format!("{dir}/{name}"))
    }

    /// What waits for the user on this pair (frozen conflicts, changes held back by the
    /// mass-change guard), as the last sync or watch round recorded it in
    /// [`SyncOptions::state_dir`]. Does not start the peer, takes no lock and writes
    /// nothing, so it works while a `watch` runs. Empty without a state folder.
    pub fn pending_decisions(&self, options: &SyncOptions) -> io::Result<crate::PendingDecisions> {
        crate::session::saved_decisions(
            &self.windows_root,
            Some((&self.linux_root, &self.distribution)),
            options,
        )
    }

    /// Starts `jumelle-peer <mode> <linux_root>` inside WSL, with its limits (ADR 0023)
    /// in its environment: a variable of this process's child only, passed into WSL by
    /// `WSLENV`. No shell sees its value, and a peer that does not know it ignores it.
    fn spawn(
        &self,
        mode: &str,
        limits: Option<&str>,
        store: Option<&str>,
    ) -> io::Result<(Link, ChildStdin, ChildStdout)> {
        let mut command = self.command(mode, limits, store);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| match e.kind() {
                io::ErrorKind::NotFound => io::Error::new(
                    io::ErrorKind::NotFound,
                    "wsl.exe not found: install WSL (wsl --install) and try again",
                ),
                _ => e,
            })?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(io::Error::other("missing pipes to wsl.exe"));
        };
        Ok((Link::new(child, stderr), stdin, stdout))
    }

    /// The `wsl.exe` command line of [`spawn`](Self::spawn), without its pipes.
    fn command(&self, mode: &str, limits: Option<&str>, store: Option<&str>) -> Command {
        let mut command = Command::new("wsl.exe");
        if let Some(value) = limits {
            let name = crate::limits::PEER_ENV;
            let wslenv = with_wslenv(std::env::var_os("WSLENV"), name);
            command.env(name, value).env("WSLENV", wslenv);
        } else {
            // Only the config file sets limits: not a variable this process inherited.
            command.env_remove(crate::limits::PEER_ENV);
        }
        if !self.distribution.is_empty() {
            command.args(["--distribution", &self.distribution]);
        }
        command.arg("--exec");
        match self.peer.strip_prefix("~/") {
            // `--exec` does not expand `~`: let a shell prefix $HOME, passing every value
            // as a positional argument (nothing is interpolated into the script).
            Some(relative) => command.args(["/bin/sh", "-c", r#"exec "$HOME/$0" "$@""#, relative]),
            None => command.arg(&self.peer),
        };
        // A console of its own, hidden: Ctrl+C in the user's console must reach only the
        // controller, which then runs its final flush over this peer (SPEC §5.4), and a
        // daemon (no console) must not flash a window for each peer it starts.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        command.arg(mode).arg(&self.linux_root);
        if let Some(store) = store {
            command.args(["--store", store]);
        }
        command
    }

    /// Starts a TCP peer and connects to it. The WSL localhost relay usually exposes the
    /// peer's port within about a second, but now and then never does (measured: about one
    /// start in twenty, under load); such a peer is replaced by a fresh one.
    fn spawn_tcp(
        &self,
        idle: Option<Duration>,
        limits: Option<&str>,
        store: Option<&str>,
    ) -> io::Result<(Link, TcpStream, Streams)> {
        // Measured: the port shows up after 0.6 or 1.1 s (the relay polls); the last
        // start gets a long budget in case the machine is just very slow.
        let budgets = [4, 4, 20].map(Duration::from_secs);
        let mut last = None;
        for budget in budgets {
            let (link, stdin, stdout) = self.spawn("tcp", limits, store)?;
            match tcp(stdin, stdout, budget, idle) {
                Ok((stream, streams)) => return Ok((link, stream, streams)),
                Err(e) if e.kind() == io::ErrorKind::AddrNotAvailable => {
                    link.kill();
                    last = Some(e);
                }
                Err(e) => return Err(link.explain(e)),
            }
        }
        Err(last.unwrap_or_else(|| io::Error::other("no TCP peer started")))
    }

    /// Where `status.json` of this pair is (or would be) written when its agreed state is
    /// saved in `state_dir` ([`SyncOptions::state_dir`]): the same path as
    /// [`Session::status_file`] of a session connected to this pair. Reading it needs no
    /// peer and no lock (see [`status`](crate::status)).
    pub fn status_file(&self, state_dir: &std::path::Path) -> io::Result<PathBuf> {
        let root = std::path::absolute(&self.windows_root)?;
        let key = crate::session::session_key(&root, Some((&self.linux_root, &self.distribution)));
        Ok(crate::status::status_file_of(&crate::state::state_file(
            state_dir, &key,
        )))
    }

    fn validate(&self) -> io::Result<()> {
        if self.distribution.starts_with('-') {
            return Err(invalid(
                "distribution must be a WSL distribution name (see wsl --list)",
            ));
        }
        if !self.windows_root.is_absolute() {
            return Err(invalid(format!(
                "windows_root {} must be an absolute path",
                self.windows_root.display()
            )));
        }
        let root = &self.linux_root;
        if !(root.starts_with('/') || root == "~" || root.starts_with("~/")) {
            return Err(invalid(format!(
                "linux_root {root:?} must be absolute (/home/me/project) or start with ~/"
            )));
        }
        if !(self.peer.starts_with('/') || self.peer.starts_with("~/")) {
            return Err(invalid(format!(
                "peer {:?} must be the absolute (or ~/...) Linux path of jumelle-peer",
                self.peer
            )));
        }
        Ok(())
    }
}

type Streams = (Box<dyn Read + Send>, Box<dyn Write + Send>);

fn tcp(
    mut stdin: std::process::ChildStdin,
    mut stdout: std::process::ChildStdout,
    connect: Duration,
    idle: Option<Duration>,
) -> io::Result<(TcpStream, Streams)> {
    let key: [u8; 32] = random()?;
    stdin.write_all(&key)?;
    stdin.flush()?;
    drop(stdin);
    let mut port = [0; 2];
    stdout.read_exact(&mut port)?;
    let timeout = Duration::from_secs(30);
    let mut stream = connect_loopback(u16::from_be_bytes(port), connect)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    stream.set_nodelay(true)?;
    authenticate(&mut stream, &key, false)?;
    stream.set_read_timeout(idle)?;
    stream.set_write_timeout(idle)?;
    Ok((
        stream.try_clone()?,
        (Box::new(stream.try_clone()?), Box::new(TcpWriter(stream))),
    ))
}

/// Shuts the write half down on drop, so the peer sees end of stream even though the
/// read half (a clone of the same socket) is still open.
struct TcpWriter(TcpStream);

impl Write for TcpWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Drop for TcpWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(Shutdown::Write);
    }
}

fn connect_loopback(port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port).into();
    let deadline = Instant::now() + timeout;
    let mut pause = Duration::from_millis(50);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "the peer's loopback port is unreachable from Windows: \
                 is WSL localhost forwarding enabled? (Transport::WslStdio does not need it)",
            ));
        }
        // Under load the WSL localhost relay can leave a single SYN unanswered
        // while a fresh attempt succeeds, so no attempt may consume the budget.
        let attempt = remaining.min(Duration::from_secs(2));
        match TcpStream::connect_timeout(&address, attempt) {
            Err(error) if error.kind() == io::ErrorKind::TimedOut => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                // The Linux listener can exist before WSL exposes its port to Windows.
                // Measured: retrying every 20 ms makes the WSL relay miss the port about
                // one time in six for the whole 30 s budget, and still one in fifteen at
                // a fixed 50 ms. Back off instead.
                std::thread::sleep(pause.min(remaining));
                pause = (pause * 2).min(Duration::from_millis(800));
            }
            result => return result,
        }
    }
}

/// Tracks whether a read or write has been blocked, and since when; and the time all
/// writes spent blocked.
struct Activity {
    blocked: Mutex<[Option<Instant>; 2]>,
    /// Time spent in the writes that returned.
    write_waited: Mutex<Duration>,
}

impl Activity {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            blocked: Mutex::new([None, None]),
            write_waited: Mutex::new(Duration::ZERO),
        })
    }

    /// Time spent in writes so far, the one in progress included: never decreases.
    fn write_waited(&self) -> Duration {
        let current = lock(&self.blocked)[1].map_or(Duration::ZERO, |since| since.elapsed());
        *lock(&self.write_waited) + current
    }

    fn stalled_for(&self) -> Option<Duration> {
        let now = Instant::now();
        lock(&self.blocked)
            .iter()
            .flatten()
            .map(|since| now.duration_since(*since))
            .min()
    }
}

/// A pipe end whose blocking calls are visible to the watchdog. Reads use slot 0,
/// writes slot 1.
struct Watched<T> {
    inner: T,
    activity: Arc<Activity>,
}

impl<T> Watched<T> {
    fn new(inner: T, activity: Arc<Activity>) -> Self {
        Self { inner, activity }
    }

    fn around<R>(&mut self, slot: usize, f: impl FnOnce(&mut T) -> R) -> R {
        lock(&self.activity.blocked)[slot] = Some(Instant::now());
        let r = f(&mut self.inner);
        let since = lock(&self.activity.blocked)[slot].take();
        if let (1, Some(since)) = (slot, since) {
            *lock(&self.activity.write_waited) += since.elapsed();
        }
        r
    }
}

impl<T: Read> Read for Watched<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.around(0, |r| r.read(buf))
    }
}

impl<T: Write> Write for Watched<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.around(1, |w| w.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.around(1, |w| w.flush())
    }
}

/// The running `wsl.exe` process: its stderr, the watchdog and shutdown. Dropping it
/// stops its threads and the process, whatever happened before (a failed connect, a
/// session that never opened).
pub(crate) struct Link {
    child: Arc<Mutex<Child>>,
    stderr: Arc<Mutex<Vec<u8>>>,
    timed_out: Arc<AtomicBool>,
    timeout: Mutex<Option<Duration>>,
    stop: Arc<(Mutex<bool>, Condvar)>,
    /// What the watchdog looks at, once [`watch`](Self::watch) was called.
    activity: Mutex<Option<Arc<Activity>>>,
    /// The watchdog and socket closer, joined on drop (both wake on `stop`).
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// Lets another thread cut the connection of a session whose peer stopped answering:
/// a stop that has waited long enough (see `watch`). Cutting it is like WSL dying
/// mid-round: the round fails and the next one recovers from the journal.
#[derive(Clone)]
pub(crate) struct Breaker {
    child: Arc<Mutex<Child>>,
    activity: Option<Arc<Activity>>,
    waiting: Arc<Waiting>,
}

impl Breaker {
    /// Time the session has spent waiting for the peer so far: for its answers, all waits
    /// together (keepalives and hints do not end a wait), and in writes it had not read
    /// yet. Never decreases.
    pub(crate) fn waited(&self) -> Duration {
        let writes = self
            .activity
            .as_ref()
            .map_or(Duration::ZERO, |a| a.write_waited());
        self.waiting.total() + writes
    }

    /// Stops the peer process, which closes the connection: the blocked read or write
    /// returns an error.
    pub(crate) fn cut(&self) {
        let _ = lock(&self.child).kill();
    }
}

/// Keep at most this much of the peer's stderr for error messages.
const STDERR_TAIL: usize = 16 << 10;

impl Link {
    pub(crate) fn new(child: Child, mut stderr: std::process::ChildStderr) -> Self {
        let tail = Arc::new(Mutex::new(Vec::new()));
        let sink = tail.clone();
        std::thread::spawn(move || {
            let mut buffer = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut buffer) {
                if n == 0 {
                    break;
                }
                let mut tail = lock(&sink);
                tail.extend_from_slice(&buffer[..n]);
                if tail.len() > STDERR_TAIL {
                    let excess = tail.len() - STDERR_TAIL;
                    tail.drain(..excess);
                }
            }
        });
        Self {
            child: Arc::new(Mutex::new(child)),
            stderr: tail,
            timed_out: Arc::new(AtomicBool::new(false)),
            timeout: Mutex::new(None),
            stop: Arc::new((Mutex::new(false), Condvar::new())),
            activity: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
        }
    }

    /// Whether the peer printed `needle` on its standard error, waiting up to `wait` for
    /// it (the reader thread may not have read it yet).
    pub(crate) fn stderr_has(&self, needle: &str, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        loop {
            let found = {
                let tail = lock(&self.stderr);
                tail.windows(needle.len()).any(|w| w == needle.as_bytes())
            };
            if found || Instant::now() >= deadline {
                return found;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// A handle that can cut this link from another thread; `waiting` is the session
    /// reader's.
    pub(crate) fn breaker(&self, waiting: Arc<Waiting>) -> Breaker {
        Breaker {
            child: self.child.clone(),
            activity: lock(&self.activity).clone(),
            waiting,
        }
    }

    /// Kills the peer when a read or write stays blocked longer than `timeout`.
    fn watch(&self, activity: Arc<Activity>, timeout: Option<Duration>) {
        *lock(&self.timeout) = timeout;
        *lock(&self.activity) = Some(activity.clone());
        let Some(timeout) = timeout else { return };
        let (child, timed_out, stop) = (
            self.child.clone(),
            self.timed_out.clone(),
            self.stop.clone(),
        );
        let watchdog = std::thread::spawn(move || {
            let (flag, wake) = &*stop;
            let mut stopped = lock(flag);
            loop {
                let (guard, _) = wake
                    .wait_timeout(stopped, Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner());
                stopped = guard;
                if *stopped {
                    return;
                }
                if activity.stalled_for().is_some_and(|d| d > timeout) {
                    timed_out.store(true, Ordering::SeqCst);
                    let _ = lock(&child).kill();
                    return;
                }
            }
        });
        lock(&self.threads).push(watchdog);
    }

    /// Shuts `stream` down as soon as the peer process exits.
    fn close_on_exit(&self, stream: TcpStream) {
        let (child, stop) = (self.child.clone(), self.stop.clone());
        let closer = std::thread::spawn(move || {
            let (flag, wake) = &*stop;
            let mut stopped = lock(flag);
            while !*stopped {
                if !matches!(lock(&child).try_wait(), Ok(None)) {
                    let _ = stream.shutdown(Shutdown::Both);
                    return;
                }
                stopped = wake
                    .wait_timeout(stopped, Duration::from_millis(100))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        });
        lock(&self.threads).push(closer);
    }

    /// Adds what the peer printed (and a timeout diagnosis) to a connection error.
    pub(crate) fn explain(&self, e: io::Error) -> io::Error {
        // Not a stalled pipe: the peer answered keepalives only, and the error says what
        // to change.
        if e.get_ref().is_some_and(|inner| inner.is::<OutOfPatience>()) {
            return e;
        }
        // A socket timeout (TCP) and the watchdog fire after the same idle time.
        let socket_timeout = matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        );
        let watched = *lock(&self.timeout);
        if self.timed_out.load(Ordering::SeqCst) || (socket_timeout && watched.is_some()) {
            let after = watched.unwrap_or_default();
            let hint = if socket_timeout {
                " (over TCP this is usually the WSL localhost relay stalling; the stdio transport avoids it)"
            } else {
                ""
            };
            let said = decode_stderr(&lock(&self.stderr));
            let said = if said.is_empty() {
                String::new()
            } else {
                format!("; peer output: {said}")
            };
            return io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the peer made no progress for {after:?} and was stopped{hint}{said}"),
            );
        }
        // Give the stderr reader a moment to collect the peer's last words.
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if matches!(lock(&self.child).try_wait(), Ok(Some(_))) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(20));
        let said = decode_stderr(&lock(&self.stderr));
        if said.starts_with("usage: jumelle-peer") {
            return io::Error::new(
                io::ErrorKind::Unsupported,
                "the peer in WSL is older than this jumelle and does not know wsl-store-dir: \
                 update it with `jumelle install-peer` (or `jumelle up` in the folder)",
            );
        }
        if said.is_empty() {
            return e;
        }
        let hint = if said.contains("not found") || said.contains("No such file") {
            " (is jumelle-peer installed at the configured path? `jumelle install-peer` does it)"
        } else {
            ""
        };
        io::Error::new(e.kind(), format!("{e}; peer output: {said}{hint}"))
    }

    /// Stops the peer now.
    fn kill(self) {
        drop(self);
    }

    /// Waits briefly for the peer to exit after its input closed, then kills it.
    pub(crate) fn shutdown(self) {
        self.halt();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if !matches!(lock(&self.child).try_wait(), Ok(None)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // Dropping kills what is still running.
    }

    /// Ends the watchdog and the socket closer, and waits for them. Idempotent.
    fn halt(&self) {
        {
            let (flag, wake) = &*self.stop;
            *lock(flag) = true;
            wake.notify_all();
        }
        let threads = std::mem::take(&mut *lock(&self.threads));
        for thread in threads {
            let _ = thread.join();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.halt();
        let mut child = lock(&self.child);
        if matches!(child.try_wait(), Ok(None)) {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
}

/// `wsl.exe` prints its own messages in UTF-16; the peer prints UTF-8.
fn decode_stderr(bytes: &[u8]) -> String {
    let zeros = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
    let text = if bytes.len() >= 4 && zeros * 2 >= bytes.len() / 2 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    // The line that says the limits were applied explains no failure.
    let text: Vec<&str> = text
        .lines()
        .filter(|l| !l.starts_with(crate::limits::PEER_ACK))
        .collect();
    // The peer is untrusted: what it prints must not drive the terminal.
    let text = text
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    crate::report::printable(&text).into_owned()
}

/// A process that runs until it is stopped, with its output piped, to stand for
/// `wsl.exe` in tests.
#[cfg(test)]
pub(crate) fn long_running_child() -> io::Result<Child> {
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("ping");
        c.args(["-n", "600", "127.0.0.1"]);
        c
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut c = Command::new("sleep");
        c.arg("600");
        c
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// `inherited` (the user's `WSLENV`, kept as it is, Unicode or not) with `name` appended.
fn with_wslenv(inherited: Option<std::ffi::OsString>, name: &str) -> std::ffi::OsString {
    match inherited {
        Some(mut list) if !list.is_empty() => {
            list.push(":");
            list.push(name);
            list
        }
        _ => name.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair(peer: &str) -> FolderPair {
        FolderPair {
            windows_root: std::env::temp_dir(),
            distribution: "Ubuntu".into(),
            linux_root: "~/app".into(),
            peer: peer.into(),
        }
    }

    fn env_of(command: &Command, name: &str) -> Option<Option<String>> {
        command
            .get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(name))
            .map(|(_, v)| v.map(|v| v.to_string_lossy().into_owned()))
    }

    /// The variable is appended to the user's own `WSLENV`, kept as it is, even when it
    /// is not valid Unicode.
    #[test]
    fn the_users_wslenv_is_kept() {
        use std::ffi::OsString;
        let name = crate::limits::PEER_ENV;
        assert_eq!(with_wslenv(None, name), OsString::from(name));
        assert_eq!(with_wslenv(Some("".into()), name), OsString::from(name));
        assert_eq!(
            with_wslenv(Some("USERPROFILE/p:GOPATH/l".into()), name),
            OsString::from(format!("USERPROFILE/p:GOPATH/l:{name}"))
        );
        #[cfg(windows)]
        {
            use std::os::windows::ffi::{OsStrExt, OsStringExt};
            // "A" then a lone surrogate: not UTF-8, still the user's.
            let odd = OsString::from_wide(&[0x41, 0xD800]);
            let joined = with_wslenv(Some(odd.clone()), name);
            let mut expected: Vec<u16> = odd.encode_wide().collect();
            expected.extend(format!(":{name}").encode_utf16());
            assert_eq!(joined.encode_wide().collect::<Vec<_>>(), expected);
        }
    }

    /// The limits reach the peer in its environment (listed in WSLENV so that WSL passes
    /// it in), never on its command line, through the `~/` shell too; without limits the
    /// variable is removed, so an inherited one never reaches it (ADR 0023).
    #[test]
    fn limits_reach_the_peer_in_its_environment_only() {
        let options = SyncOptions::default().limits(crate::Limits {
            cpu: Some(0.25),
            max_rate: Some(50 << 20),
            priority: crate::Priority::Low,
        });
        let value = crate::limits::peer_env(&options).unwrap();
        assert_eq!(
            value,
            "v1;cpu=0.25;rate=52428800;priority=low;budget-ms=30000"
        );
        for peer in ["~/.local/bin/jumelle-peer", "/opt/jumelle-peer"] {
            let command = pair(peer).command("stdio", Some(&value), None);
            assert_eq!(
                env_of(&command, crate::limits::PEER_ENV),
                Some(Some(value.clone()))
            );
            let wslenv = env_of(&command, "WSLENV").flatten().unwrap();
            assert!(
                wslenv.split(':').any(|v| v == crate::limits::PEER_ENV),
                "{wslenv}"
            );
            assert!(
                command
                    .get_args()
                    .all(|a| !a.to_string_lossy().contains("rate=")),
                "never an argument"
            );
            let unlimited = pair(peer).command("stdio", None, None);
            assert_eq!(env_of(&unlimited, crate::limits::PEER_ENV), Some(None));
            assert_eq!(env_of(&unlimited, "WSLENV"), None);
        }
        // Nothing to pace (priority only): no budget, and no limits at all: no variable.
        let low = SyncOptions::default().limits(crate::Limits {
            priority: crate::Priority::Low,
            ..crate::Limits::default()
        });
        assert_eq!(
            crate::limits::peer_env(&low).as_deref(),
            Some("v1;priority=low;budget-ms=0")
        );
        assert_eq!(crate::limits::peer_env(&SyncOptions::default()), None);
        // A short idle timeout shortens the budget to a quarter of the patience.
        let short = options.idle_timeout(Some(Duration::from_secs(4)));
        assert_eq!(crate::limits::peer_budget(&short), Duration::from_secs(15));
    }

    /// A peer that applies its limits says so on stderr; an older one says nothing, and
    /// the line never shows in an error's "peer output".
    #[test]
    fn the_peer_acknowledgement_is_read_from_stderr() -> io::Result<()> {
        let spawn = |text: &str| -> io::Result<Link> {
            #[cfg(windows)]
            let mut command = {
                let mut c = Command::new("cmd.exe");
                c.args(["/d", "/c", &format!("echo {text} 1>&2")]);
                c
            };
            #[cfg(not(windows))]
            let mut command = {
                let mut c = Command::new("/bin/sh");
                c.args(["-c", &format!("echo '{text}' >&2")]);
                c
            };
            let mut child = command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()?;
            let stderr = child.stderr.take().unwrap();
            Ok(Link::new(child, stderr))
        };
        let new = spawn("jumelle-peer: limits applied: cpu 25%")?;
        assert!(new.stderr_has(crate::limits::PEER_ACK, Duration::from_secs(5)));
        let old = spawn("something else")?;
        let started = Instant::now();
        assert!(!old.stderr_has(crate::limits::PEER_ACK, Duration::from_millis(300)));
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(
            decode_stderr(b"jumelle-peer: limits applied: cpu 25%\nboom\n"),
            "boom"
        );
        Ok(())
    }

    #[test]
    fn time_in_writes_a_slow_reader_drains_adds_up() -> io::Result<()> {
        let (mut reader, writer) = io::pipe()?;
        let activity = Activity::new();
        let mut writer = Watched::new(writer, activity.clone());
        // Each piece is drained within 100 ms: no single write stays blocked long, but
        // together they keep the writer waiting for well over a second.
        let drain = std::thread::spawn(move || {
            let mut buf = [0u8; 16 << 10];
            loop {
                std::thread::sleep(Duration::from_millis(100));
                if !matches!(reader.read(&mut buf), Ok(1..)) {
                    return;
                }
            }
        });
        let piece = [7u8; 16 << 10];
        for _ in 0..16 {
            writer.write_all(&piece)?;
        }
        drop(writer);
        let _ = drain.join();
        let waited = activity.write_waited();
        assert!(waited >= Duration::from_secs(1), "{waited:?}");
        Ok(())
    }

    #[test]
    fn a_dropped_link_ends_its_threads_and_its_process() -> io::Result<()> {
        let mut child = long_running_child()?;
        let stderr = child.stderr.take().expect("piped");
        let link = Link::new(child, stderr);
        let child = link.child.clone();
        link.watch(Activity::new(), Some(Duration::from_secs(3600)));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        link.close_on_exit(TcpStream::connect(listener.local_addr()?)?);
        // A connect that failed after the process started: no shutdown, no kill.
        drop(link);
        assert_eq!(
            Arc::strong_count(&child),
            1,
            "the watchdog and the socket closer still hold the process"
        );
        assert!(
            matches!(lock(&child).try_wait(), Ok(Some(_))),
            "the process still runs"
        );
        Ok(())
    }

    #[test]
    fn connect_waits_for_a_delayed_loopback_listener() -> io::Result<()> {
        let address = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?;
        std::thread::scope(|scope| {
            let listener = scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(200));
                TcpListener::bind(address)
            });
            let socket = connect_loopback(address.port(), Duration::from_secs(5))?;
            let listener = listener.join().unwrap()?;
            assert_eq!(socket.peer_addr()?, listener.local_addr()?);
            Ok(())
        })
    }

    #[test]
    fn stderr_decoding_handles_wsl_utf16_and_peer_utf8() {
        let utf16: Vec<u8> = "Distribution introuvable.\r\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(decode_stderr(&utf16), "Distribution introuvable.");
        assert_eq!(
            decode_stderr("jumelle-peer: oops\n".as_bytes()),
            "jumelle-peer: oops"
        );
        assert_eq!(
            decode_stderr("oops\x1b]0;owned\x07\x1b[2J".as_bytes()),
            r"oops\u{1b}]0;owned\u{7}\u{1b}[2J"
        );
    }

    #[test]
    fn configuration_is_validated_before_spawning() {
        let pair = |root: &str, peer: &str, distro: &str| FolderPair {
            windows_root: std::env::temp_dir(),
            distribution: distro.into(),
            linux_root: root.into(),
            peer: peer.into(),
        };
        assert!(pair("relative", "/p", "Ubuntu").validate().is_err());
        assert!(pair("/abs", "~/bin/jumelle-peer", "").validate().is_ok());
        assert!(pair("/abs", "jumelle-peer", "").validate().is_err());
        assert!(pair("/abs", "relative", "Ubuntu").validate().is_err());
        assert!(pair("/abs", "/p", "--help").validate().is_err());
        let relative = FolderPair {
            windows_root: "relative".into(),
            ..pair("/abs", "/p", "")
        };
        assert!(relative.validate().is_err());
        assert!(pair("~/x", "/p", "Ubuntu").validate().is_ok());
        assert!(pair("/x", "/p", "Ubuntu").validate().is_ok());
    }
}
