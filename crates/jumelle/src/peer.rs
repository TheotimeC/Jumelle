//! The Linux side: scans its root, sends what the controller asks for, publishes what it
//! receives. It makes no decisions and keeps no state besides an in-memory hash cache.

use crate::trace::trace;
use crate::{
    Side, Transport,
    protocol::{Entry, Failure, Reply, Request, RoundConfig},
    scan::{HashCache, ScanConfig, matcher, scan},
    transfer::{parse, receive_files, send_files},
    tree::Tree,
    wire::{FrameReader, SharedWriter, authenticate, invalid},
};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

/// Interval between keepalive frames while the peer is busy.
const KEEPALIVE: Duration = Duration::from_secs(2);

/// Serves one controller over an arbitrary byte stream until it closes the stream.
///
/// Use this to run the peer side over a custom transport (`docker exec -i`, `ssh`, a
/// socket you set up yourself...). [`Session::from_streams`](crate::Session::from_streams)
/// is the matching controller side.
pub fn serve(
    root: &Path,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    serve_with(root, input, output, Duplex::Full)
}

/// How the data phase of a round uses the stream.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Duplex {
    /// Both sides send and receive file data at the same time.
    Full,
    /// Files from the peer to the controller first, then the other way. Needed over the
    /// WSL localhost relay, which deadlocks when both directions carry bulk data at once
    /// (both relay ends blocked writing; measured with 1 000 files each way).
    Half,
}

fn serve_with(
    root: &Path,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    duplex: Duplex,
) -> io::Result<()> {
    let out = SharedWriter::new(Box::new(output));
    out.magic()?;
    let mut input = FrameReader::new(Box::new(input));
    let mut tree: Option<Tree> = None;
    let mut cache = HashCache::default();
    while let Some(Request::Sync(cfg)) = input.message_or_eof()? {
        let ready = match &tree {
            Some(t) => Ok(t),
            None => Tree::open(root).map(|t| &*tree.insert(t)),
        };
        let tree = match ready {
            Ok(t) => t,
            Err(e) => {
                out.message(&Reply::Refused(format!("Linux folder: {e}")))?;
                return Err(e);
            }
        };
        let ignore = match matcher(&cfg.ignore) {
            Ok(m) => m,
            Err(e) => {
                out.message(&Reply::Refused(e.to_string()))?;
                return Err(e);
            }
        };
        out.message(&Reply::Ready)?;
        round(tree, &cfg, ignore, &mut cache, &mut input, &out, duplex)?;
    }
    Ok(())
}

fn round(
    tree: &Tree,
    cfg: &RoundConfig,
    ignore: Option<ignore::gitignore::Gitignore>,
    cache: &mut HashCache,
    input: &mut FrameReader,
    out: &SharedWriter,
    duplex: Duplex,
) -> io::Result<()> {
    tree.reset();
    let max_entries = usize::try_from(cfg.max_entries).unwrap_or(usize::MAX);
    let scan_cfg = ScanConfig {
        ignore,
        max_file_size: cfg.max_file_size,
        max_entries,
        workers: usize::from(cfg.workers).max(1),
    };
    let (stop, stopped) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        // Prove liveness while scanning, hashing or flushing take time.
        let beat = out.clone();
        scope.spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(KEEPALIVE) {
                if beat.keepalive().is_err() {
                    break;
                }
            }
        });
        let result = (|| {
            let scanned = scan(tree, &scan_cfg, cache, Side::Wsl)?;
            let entries: Vec<Entry> = scanned.files.iter().map(|(k, v)| (k.clone(), *v)).collect();
            out.list(&entries)?;
            out.list(&scanned.skipped)?;
            trace!("peer", "sent manifest: {} entries", entries.len());

            let pull: Vec<Entry> = input.list(max_entries)?;
            let push: Vec<Entry> = input.list(max_entries)?;
            trace!(
                "peer",
                "got lists: pull {}, push {}",
                pull.len(),
                push.len()
            );
            let mut outgoing = Vec::with_capacity(pull.len());
            for (name, version) in pull {
                if scanned.files.get(&name) != Some(&version) {
                    return Err(invalid(format!("{name:?} was not offered by this peer")));
                }
                outgoing.push((parse(&name)?, version));
            }
            let mut incoming = Vec::with_capacity(push.len());
            for (name, version) in push {
                if version.len > cfg.max_file_size {
                    return Err(invalid(format!("{name:?} exceeds the size limit")));
                }
                incoming.push((parse(&name)?, version));
            }

            let workers = usize::from(cfg.workers).max(1);
            if duplex == Duplex::Half {
                send_files(tree, &outgoing, out, workers)?;
                trace!("peer", "send done");
            }
            let outcomes = std::thread::scope(|data| {
                let sender = data.spawn(|| match duplex {
                    Duplex::Full => send_files(tree, &outgoing, out, workers),
                    Duplex::Half => Ok(()),
                });
                let received =
                    receive_files(tree, &incoming, input, cfg.durability, workers, &|_| {});
                trace!("peer", "receive done: {:?}", received.as_ref().map(|_| ()));
                let sent = sender
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("sender thread panicked")));
                trace!("peer", "send done: {sent:?}");
                sent.and(received)
            })?;
            let failures: Vec<Failure> = outcomes
                .into_iter()
                .enumerate()
                .filter_map(|(i, o)| o.map(|(reason, detail)| (i as u32, reason, detail)))
                .collect();
            out.list(&failures)
        })();
        drop(stop);
        result
    })
}

/// Expands a leading `~` with `$HOME`.
pub(crate) fn expand_home(root: &Path) -> io::Result<PathBuf> {
    let Some(text) = root.to_str() else {
        return Ok(root.to_path_buf());
    };
    let rest = match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ => return Ok(root.to_path_buf()),
    };
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .ok_or_else(|| invalid("cannot expand ~: HOME is not set"))?;
    let mut path = PathBuf::from(home);
    path.push(rest.trim_start_matches('/'));
    Ok(path)
}

/// Runs the peer for `root` over the given transport, using this process's stdio.
/// This is what the `jumelle-peer` binary does.
pub fn serve_peer(root: &Path, transport: Transport) -> io::Result<()> {
    let root = expand_home(root)?;
    let stdin = raw_stdin()?;
    let stdout = raw_stdout()?;
    match transport {
        Transport::WslStdio => serve(&root, stdin, stdout),
        Transport::LocalTcp => {
            let (mut stdin, mut stdout) = (stdin, stdout);
            let mut key = [0; 32];
            stdin.read_exact(&mut key)?;
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            stdout.write_all(&listener.local_addr()?.port().to_be_bytes())?;
            stdout.flush()?;
            let stream = accept(&listener, Duration::from_secs(60))?;
            stream.set_nodelay(true)?;
            let mut auth = stream.try_clone()?;
            authenticate(&mut auth, &key, true)?;
            serve_with(&root, stream.try_clone()?, stream, Duplex::Half)
        }
    }
}

fn accept(listener: &TcpListener, timeout: Duration) -> io::Result<std::net::TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                return Ok(stream);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                if Instant::now() > deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "the controller never connected",
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Unbuffered handles on stdin/stdout. `std::io::Stdout` is line-buffered, which would
/// split binary data at every newline byte.
fn raw_stdin() -> io::Result<std::fs::File> {
    #[cfg(unix)]
    let owned = {
        use std::os::fd::AsFd;
        io::stdin().as_fd().try_clone_to_owned()?
    };
    #[cfg(windows)]
    let owned = {
        use std::os::windows::io::AsHandle;
        io::stdin().as_handle().try_clone_to_owned()?
    };
    Ok(std::fs::File::from(owned))
}

fn raw_stdout() -> io::Result<std::fs::File> {
    #[cfg(unix)]
    let owned = {
        use std::os::fd::AsFd;
        io::stdout().as_fd().try_clone_to_owned()?
    };
    #[cfg(windows)]
    let owned = {
        use std::os::windows::io::AsHandle;
        io::stdout().as_handle().try_clone_to_owned()?
    };
    Ok(std::fs::File::from(owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_expansion() {
        // SAFETY-free: tests in this module do not read HOME concurrently.
        let home = std::env::var_os("HOME");
        if home.is_some() {
            let expanded = expand_home(Path::new("~/x")).unwrap();
            assert!(expanded.ends_with("x"));
            assert_ne!(expanded, Path::new("~/x"));
        }
        assert_eq!(expand_home(Path::new("/abs")).unwrap(), Path::new("/abs"));
        assert_eq!(
            expand_home(Path::new("~user/x")).unwrap(),
            Path::new("~user/x")
        );
    }
}
