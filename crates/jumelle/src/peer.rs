//! The Linux side: scans its root, sends what the controller asks for, publishes what it
//! receives, and moves into its own stores the files the controller says to displace,
//! after checking each against its own scan. It makes no decisions and keeps no state
//! besides an in-memory hash cache and the metadata folder of its root (tree identity,
//! trash, conflicts).

use crate::trace::trace;
use crate::{
    Side, Transport,
    apply::{LocalPlan, apply},
    events::EventSource,
    limits::{PEER_ACK, Pacer, peer_limits_from_env},
    protocol::{
        DisplaceOutcome, Entry, Failure, Identity, MoveOutcome, PreservedQuery, Reply, Request,
        RestoreReply, RestoreRequest, RoundConfig, WatchConfig, WatchStatus, WireDisplace,
        WireKept, WireMove,
    },
    reconcile::{Displace, Move, Store},
    scan::{HashCache, ScanConfig, matcher, scan},
    scope::{Dirty, Wake},
    store::{
        self, Bin, Meta, RestoreError, Restored,
        placed::{Ask, Placed, hollow},
    },
    tempo::Timing,
    transfer::{Outcome, Pacing, parse, receive_files, send_files},
    tree::Tree,
    wire::{FrameReader, SharedWriter, authenticate, invalid},
};
use std::{
    io::{self, Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
    thread::JoinHandle,
    time::{Duration, Instant, SystemTime},
};

/// Interval between keepalive frames while the peer is busy.
const KEEPALIVE: Duration = Duration::from_secs(2);

/// When hints are sent (ADR 0025). The kernel tells when a file is closed after writing:
/// then the hint leaves at once (a moment groups the files of one save), and the
/// controller does not wait again. A file still being written is held back here.
const HINTS: Timing = Timing {
    quick: Duration::from_millis(2),
    settle: Duration::from_millis(100),
    max_delay: Duration::from_secs(1),
};

/// Lets in-process tests reach the peer's hint accumulator, to simulate a watcher that
/// loses events.
pub(crate) type DirtyTap = Arc<Mutex<Option<Arc<Dirty>>>>;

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
    serve_with(root, None, input, output, Duplex::Full, None, None)
}

/// [`serve`] with the root's metadata folder at `store` instead of `<root>/.jumelle`
/// (`wsl-store-dir`, ADR 0027). Linux only.
pub fn serve_with_store(
    root: &Path,
    store: &Path,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
) -> io::Result<()> {
    let store = Placed::new(store.to_path_buf())?;
    serve_with(root, Some(store), input, output, Duplex::Full, None, None)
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

/// The peer's folder watcher and the thread that turns its events into hint frames.
struct PeerWatch {
    dirty: Arc<Dirty>,
    source: Option<EventSource>,
    thread: Option<JoinHandle<()>>,
}

impl PeerWatch {
    fn start(
        root: &Path,
        tree: &Tree,
        cfg: &WatchConfig,
        out: &SharedWriter,
        tap: Option<&DirtyTap>,
    ) -> io::Result<Self> {
        let ignore = matcher(&cfg.ignore)?;
        let dirty = Arc::new(Dirty::new());
        let source = EventSource::start(root, tree.root(), ignore, dirty.clone())?;
        // Watches that could not all be installed would make the hints misleading.
        if dirty.take().unreliable {
            return Err(io::Error::other(
                "the kernel's limit on watched folders was reached (fs.inotify.max_user_watches)",
            ));
        }
        if let Some(tap) = tap {
            *tap.lock().unwrap_or_else(|e| e.into_inner()) = Some(dirty.clone());
        }
        let keepalive =
            (cfg.keepalive_ms > 0).then(|| Duration::from_millis(cfg.keepalive_ms.into()));
        let (hints, out) = (dirty.clone(), out.clone());
        let thread = std::thread::Builder::new()
            .name("jumelle-hints".into())
            .spawn(move || {
                loop {
                    match hints.wait(keepalive, &HINTS) {
                        Wake::Pending(pending) => {
                            trace!("peer", "hint: {} folders", pending.scope.len());
                            if out.hint(&pending).is_err() {
                                return;
                            }
                        }
                        Wake::Idle => {
                            if out.keepalive().is_err() {
                                return;
                            }
                        }
                        Wake::Closed => return,
                    }
                }
            })?;
        Ok(Self {
            dirty,
            source: Some(source),
            thread: Some(thread),
        })
    }
}

impl Drop for PeerWatch {
    fn drop(&mut self) {
        self.source.take();
        self.dirty.close();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn open_tree<'a>(tree: &'a mut Option<Tree>, root: &Path) -> io::Result<&'a Tree> {
    match tree {
        Some(t) => Ok(t),
        None => Ok(tree.insert(Tree::open(root)?)),
    }
}

pub(crate) fn serve_with(
    root: &Path,
    store: Option<Placed>,
    input: impl Read + Send + 'static,
    output: impl Write + Send + 'static,
    duplex: Duplex,
    tap: Option<DirtyTap>,
    pacer: Option<Arc<Pacer>>,
) -> io::Result<()> {
    let out = SharedWriter::new(Box::new(output));
    out.magic()?;
    let mut input = FrameReader::new(Box::new(input));
    let mut tree: Option<Tree> = None;
    let mut cache = HashCache::default();
    let mut watch: Option<PeerWatch> = None;
    while let Some(request) = input.message_or_eof()? {
        let cfg = match request {
            Request::Ping => {
                out.pong()?;
                continue;
            }
            Request::Unwatch => {
                watch = None;
                continue;
            }
            Request::Watch(cfg) => {
                // The old watcher goes first: two would double every hint.
                watch = None;
                let started = open_tree(&mut tree, root)
                    .and_then(|t| PeerWatch::start(root, t, &cfg, &out, tap.as_ref()));
                let status = match started {
                    Ok(w) => {
                        watch = Some(w);
                        WatchStatus::Active
                    }
                    Err(e) => WatchStatus::Unavailable(e.to_string()),
                };
                out.message(&Reply::Watching(status))?;
                continue;
            }
            Request::Preserved(query) => {
                preserved(root, store.as_ref(), &mut tree, &query, &out)?;
                continue;
            }
            Request::Restore(request) => {
                let reply = restore(root, store.as_ref(), &mut tree, &request);
                if let Some(t) = &tree {
                    t.reset();
                }
                out.message(&reply)?;
                continue;
            }
            Request::Sync(cfg) => cfg,
        };
        let tree = match open_tree(&mut tree, root) {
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
        // Hints from our own writes would pile up unread while the controller is busy
        // sending: hold them until the round is over.
        if let Some(w) = &watch {
            w.dirty.hold(true);
        }
        let result = round(
            tree,
            (root, store.as_ref()),
            &cfg,
            ignore,
            &mut cache,
            &mut input,
            &out,
            duplex,
            pacer.as_ref(),
        );
        // Cached folder handles would keep others from renaming those folders (Windows).
        tree.reset();
        if let Some(w) = &watch {
            w.dirty.hold(false);
        }
        result?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn round(
    tree: &Tree,
    place: (&Path, Option<&Placed>),
    cfg: &RoundConfig,
    ignore: Option<ignore::gitignore::Gitignore>,
    cache: &mut HashCache,
    input: &mut FrameReader,
    out: &SharedWriter,
    duplex: Duplex,
    pacer: Option<&Arc<Pacer>>,
) -> io::Result<()> {
    tree.reset();
    if let Some(p) = pacer {
        p.begin_round();
    }
    let max_entries = usize::try_from(cfg.max_entries).unwrap_or(usize::MAX);
    let mut scan_cfg = ScanConfig {
        ignore,
        max_file_size: cfg.max_file_size,
        max_entries,
        workers: usize::from(cfg.workers).max(1),
        scope: cfg.scope.clone(),
        // Only the scan is paced here: the copies are paced by the controller, which
        // knows which of them replace a file moved aside (ADR 0023).
        pace: pacer.cloned(),
    };
    if let Some(scope) = &mut scan_cfg.scope
        && !scope.sanitize()
    {
        return Err(invalid("the requested scope is too large"));
    }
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
            let (identity, meta) = open_meta(tree, place, cfg, scan_cfg.ignore.as_ref());
            out.message(&identity)?;
            let scanned = match pacer {
                // On a thread of its own, which ends with it: Linux does not let a thread
                // take back the priority it gave up.
                Some(_) => std::thread::scope(|s| {
                    s.spawn(|| scan(tree, &scan_cfg, cache, Side::Wsl))
                        .join()
                        .unwrap_or_else(|_| Err(io::Error::other("scan thread panicked")))
                })?,
                None => scan(tree, &scan_cfg, cache, Side::Wsl)?,
            };
            // No folder stays open while the controller plans (see its scan).
            tree.reset();
            let entries: Vec<Entry> = scanned.files.iter().map(|(k, v)| (k.clone(), *v)).collect();
            out.list(&entries)?;
            out.list(&scanned.dirs.iter().collect::<Vec<_>>())?;
            out.list(&scanned.skipped)?;
            trace!(
                "peer",
                "sent manifest: {} files, {} folders",
                entries.len(),
                scanned.dirs.len()
            );

            let displace: Vec<WireDisplace> = input.list(max_entries)?;
            let moves: Vec<WireMove> = input.list(max_entries)?;
            let rmdir: Vec<String> = input.list(max_entries)?;
            let mkdir: Vec<String> = input.list(max_entries)?;
            let pull: Vec<Entry> = input.list(max_entries)?;
            let push: Vec<Entry> = input.list(max_entries)?;
            trace!(
                "peer",
                "got lists: displace {}, move {}, rmdir {}, mkdir {}, pull {}, push {}",
                displace.len(),
                moves.len(),
                rmdir.len(),
                mkdir.len(),
                pull.len(),
                push.len()
            );
            let mut displacements = Vec::with_capacity(displace.len());
            for (path, expected, store) in displace {
                // Only a file this very scan listed, at the version it listed: the stamp
                // checked before the move is the one this scan recorded for it.
                if scanned.files.get(&path) != Some(&expected) {
                    return Err(invalid(format!("{path:?} was not listed by this peer")));
                }
                parse(&path)?;
                displacements.push(Displace {
                    path,
                    expected,
                    store,
                });
            }
            let mut renames = Vec::with_capacity(moves.len());
            for (from, to, expected) in moves {
                // The same rule as for a displacement: only a file this scan listed, at
                // that version. The destination must be free in this scan; the rename
                // never replaces anything anyway.
                if scanned.files.get(&from) != Some(&expected) {
                    return Err(invalid(format!("{from:?} was not listed by this peer")));
                }
                parse(&from)?;
                parse(&to)?;
                if scanned.files.contains_key(&to) || scanned.dirs.contains(&to) {
                    return Err(invalid(format!("{to:?} is not free on this peer")));
                }
                renames.push(Move { from, to, expected });
            }
            for path in rmdir.iter().chain(&mkdir) {
                parse(path)?;
            }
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
            let plan = LocalPlan {
                displace: &displacements,
                moves: &renames,
                rmdir: &rmdir,
                mkdir: &mkdir,
            };
            let applied = match &meta {
                Some(meta) => {
                    let cache: &HashCache = cache;
                    apply(
                        tree,
                        meta,
                        &plan,
                        &|path| cache.stamp(path),
                        workers,
                        SystemTime::now(),
                    )?
                }
                None if displacements.is_empty()
                    && renames.is_empty()
                    && rmdir.is_empty()
                    && mkdir.is_empty() =>
                {
                    Default::default()
                }
                None => {
                    return Err(invalid("asked to change a folder without a usable store"));
                }
            };
            // Copies resolve folders again: the steps above may have changed them.
            tree.reset();

            if duplex == Duplex::Half {
                send_files(tree, &outgoing, out, workers, Pacing::default())?;
                trace!("peer", "send done");
            }
            let outcomes = std::thread::scope(|data| {
                let sender = data.spawn(|| match duplex {
                    Duplex::Full => send_files(tree, &outgoing, out, workers, Pacing::default()),
                    Duplex::Half => Ok(()),
                });
                let received = receive_files(
                    tree,
                    &incoming,
                    input,
                    cfg.durability,
                    workers,
                    Pacing::default(),
                    &|_| {},
                );
                trace!("peer", "receive done: {:?}", received.as_ref().map(|_| ()));
                let sent = sender
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("sender thread panicked")));
                trace!("peer", "send done: {sent:?}");
                sent.and(received)
            })?;
            // Done with the tree: release folder handles before the last replies, so the
            // controller never returns while we still hold a folder open (Windows refuses
            // to rename or delete an open folder).
            tree.reset();
            let displaced: Vec<DisplaceOutcome> = applied
                .displaced
                .into_iter()
                .enumerate()
                .map(|(i, reply)| (i as u32, reply))
                .collect();
            out.list(&displaced)?;
            let moved: Vec<MoveOutcome> = applied
                .moved
                .into_iter()
                .enumerate()
                .map(|(i, reply)| (i as u32, reply))
                .collect();
            out.list(&moved)?;
            out.list(&failures(applied.rmdir))?;
            out.list(&failures(applied.mkdir))?;
            out.list(&failures(outcomes))?;
            if let (Some(limits), Some(meta)) = (cfg.prune, &meta) {
                let age = Duration::from_secs(limits.max_age_secs);
                match meta.prune_trash(SystemTime::now(), age, limits.max_bytes) {
                    Ok(stats) => trace!("peer", "trash pruned: {stats:?}"),
                    Err(e) => trace!("peer", "trash not pruned: {e}"),
                }
            }
            Ok(())
        })();
        drop(stop);
        result
    })
}

/// Opens the metadata folder of the root and reads its tree identity, creating it when
/// the controller asks. A dry run creates nothing and only reads the identity.
fn open_meta(
    tree: &Tree,
    (root, store): (&Path, Option<&Placed>),
    cfg: &RoundConfig,
    ignore: Option<&ignore::gitignore::Gitignore>,
) -> (Identity, Option<Meta>) {
    if let Some(store) = store {
        let ask = Ask {
            create: cfg.create_identity,
            dry_run: cfg.dry_run,
        };
        return match store.open(tree, root, ask) {
            Ok((meta, Some(id))) if hollow(tree, ignore) => (Identity::Hollow(id), meta),
            Ok((meta, Some(id))) => (Identity::Present(id), meta),
            Ok((meta, None)) => (Identity::Missing, meta),
            Err(e) => (Identity::Broken(e.to_string()), None),
        };
    }
    let identity = |id: io::Result<Option<[u8; 16]>>| match id {
        Ok(Some(id)) => Identity::Present(id),
        Ok(None) => Identity::Missing,
        Err(e) => Identity::Broken(e.to_string()),
    };
    if cfg.dry_run {
        return (identity(Meta::peek_identity(tree)), None);
    }
    match Meta::open(tree) {
        Ok(meta) => {
            let id = if cfg.create_identity {
                meta.create_identity().map(Some)
            } else {
                meta.identity()
            };
            match identity(id) {
                broken @ Identity::Broken(_) => (broken, None),
                id => (id, Some(meta)),
            }
        }
        Err(e) => (Identity::Broken(e.to_string()), None),
    }
}

/// Lists the versions kept in this root's stores (ADR 0013).
fn preserved(
    root: &Path,
    store: Option<&Placed>,
    tree: &mut Option<Tree>,
    query: &PreservedQuery,
    out: &SharedWriter,
) -> io::Result<()> {
    let limit = usize::try_from(query.limit).unwrap_or(usize::MAX);
    let prefix = query.prefix.as_deref();
    let listed = open_tree(tree, root).and_then(|t| match store {
        Some(store) => store::list_kept_in(store.current(t)?, prefix, limit),
        None => store::list_kept(t, prefix, limit),
    });
    match listed {
        Ok(kept) => {
            out.message(&Reply::Ready)?;
            let wire: Vec<WireKept> = kept
                .into_iter()
                .map(|k| (store_of(k.bin), k.batch, k.path, k.size))
                .collect();
            out.list(&wire)
        }
        Err(e) => out.message(&Reply::Refused(format!("Linux folder: {e}"))),
    }
}

/// Copies one kept version back into this root (ADR 0013).
fn restore(
    root: &Path,
    store: Option<&Placed>,
    tree: &mut Option<Tree>,
    r: &RestoreRequest,
) -> RestoreReply {
    let tree = match open_tree(tree, root) {
        Ok(t) => t,
        Err(e) => return RestoreReply::Failed(format!("Linux folder: {e}")),
    };
    let bin = match r.store {
        Store::Trash => Bin::Trash,
        Store::Conflicts => Bin::Conflicts,
    };
    let (batch, path, to) = (&r.batch, &r.path, &r.to);
    let done = match store {
        Some(store) => match store.current(tree) {
            Ok(meta) => store::restore_kept_from(meta, tree, bin, batch, path, to, r.durability),
            Err(e) => Err(RestoreError::Io(e)),
        },
        None => store::restore_kept(tree, bin, batch, path, to, r.durability),
    };
    match done {
        Ok(Restored::Copied(bytes)) => RestoreReply::Restored(bytes),
        Ok(Restored::AlreadyThere) => RestoreReply::AlreadyThere,
        Err(RestoreError::NotFound) => RestoreReply::NotFound,
        Err(RestoreError::Exists) => RestoreReply::Exists,
        Err(RestoreError::Io(e)) => RestoreReply::Failed(e.to_string()),
    }
}

fn store_of(bin: Bin) -> Store {
    match bin {
        Bin::Trash => Store::Trash,
        Bin::Conflicts => Store::Conflicts,
    }
}

/// The failed entries of a list of outcomes, with their index.
fn failures(outcomes: Vec<Outcome>) -> Vec<Failure> {
    outcomes
        .into_iter()
        .enumerate()
        .filter_map(|(i, o)| o.map(|(reason, detail)| (i as u32, reason, detail)))
        .collect()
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
/// This is what the `jumelle-peer` binary does. `store`: the root's metadata folder, when
/// it is not `<root>/.jumelle` (`wsl-store-dir`, ADR 0027).
pub fn serve_peer(root: &Path, store: Option<&Path>, transport: Transport) -> io::Result<()> {
    let root = expand_home(root)?;
    let store = store
        .map(|s| expand_home(s).and_then(Placed::new))
        .transpose()?;
    // Limits come only from the controller, in the environment of the `wsl.exe` it
    // started (ADR 0023). The line on stderr tells it they were understood.
    let pacer = match peer_limits_from_env() {
        Some(Ok((limits, budget))) if !limits.is_unlimited() => {
            eprintln!("{PEER_ACK}: {}", limits.describe());
            Some(Arc::new(Pacer::peer(limits, budget)))
        }
        Some(Ok(_)) => {
            eprintln!("{PEER_ACK}: none");
            None
        }
        Some(Err(e)) => {
            eprintln!("jumelle-peer: limits ignored: {e}");
            None
        }
        None => None,
    };
    let stdin = raw_stdin()?;
    let stdout = raw_stdout()?;
    match transport {
        Transport::WslStdio => serve_with(&root, store, stdin, stdout, Duplex::Full, None, pacer),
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
            serve_with(
                &root,
                store,
                stream.try_clone()?,
                stream,
                Duplex::Half,
                None,
                pacer,
            )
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
