//! The controller side of a connection: scans the Windows folder, plans, transfers.

use crate::peer::Duplex;
use crate::trace::trace;
use crate::{
    Copied, Progress, Side, SkipReason, Skipped, SyncOptions, SyncReport,
    plan::plan,
    protocol::{Entry, Failure, Reply, Request, RoundConfig},
    scan::{HashCache, Manifest, ScanConfig, matcher, scan},
    transfer::{parse, receive_files, send_files},
    transport::Link,
    tree::Tree,
    wire::{FrameReader, SharedWriter, invalid},
};
use std::{
    io::{self, Read, Write},
    path::Path,
    time::Instant,
};

/// A live connection to a peer. Each [`sync`](Session::sync) is one round; the peer
/// process and the hash caches stay warm between rounds, so repeated syncs only read the
/// files that changed.
///
/// Created by [`FolderPair::connect`](crate::FolderPair::connect), or by
/// [`Session::from_streams`] for a custom transport.
pub struct Session {
    tree: Tree,
    options: SyncOptions,
    cache: HashCache,
    reader: FrameReader,
    writer: SharedWriter,
    link: Option<Link>,
    broken: bool,
    /// See [`Duplex`]; must match what the peer does.
    pub(crate) duplex: Duplex,
}

impl Session {
    /// Connects to a peer already running at the other end of `input`/`output` (see
    /// [`serve`](crate::serve)). `local_root` plays the Windows role in reports.
    pub fn from_streams(
        local_root: impl AsRef<Path>,
        input: impl Read + Send + 'static,
        output: impl Write + Send + 'static,
        options: SyncOptions,
    ) -> io::Result<Self> {
        Self::open(
            local_root.as_ref(),
            Box::new(input),
            Box::new(output),
            options,
            None,
        )
    }

    pub(crate) fn open(
        local_root: &Path,
        input: Box<dyn Read + Send>,
        output: Box<dyn Write + Send>,
        options: SyncOptions,
        link: Option<Link>,
    ) -> io::Result<Self> {
        let root = std::path::absolute(local_root)?;
        let tree = Tree::open(&root)?;
        let mut session = Self {
            tree,
            options,
            cache: HashCache::default(),
            reader: FrameReader::new(input),
            writer: SharedWriter::new(output),
            link,
            broken: false,
            duplex: Duplex::Full,
        };
        if let Err(e) = session.reader.read_magic() {
            return Err(session.explain(e));
        }
        Ok(session)
    }

    /// The options used by the next [`sync`](Session::sync).
    pub fn options(&self) -> &SyncOptions {
        &self.options
    }

    /// Replaces the options for the next rounds.
    pub fn set_options(&mut self, options: SyncOptions) {
        self.options = options;
    }

    /// Runs one sync round. After an error the session is closed; connect again.
    pub fn sync(&mut self) -> io::Result<SyncReport> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "this session failed earlier; open a new one",
            ));
        }
        let result = self.round();
        if result.is_err() {
            self.broken = true;
        }
        result.map_err(|e| self.explain(e))
    }

    fn explain(&self, e: io::Error) -> io::Error {
        match &self.link {
            Some(link) => link.explain(e),
            None => e,
        }
    }

    fn patterns(&self) -> io::Result<Vec<String>> {
        let mut patterns = self.options.ignore.clone();
        if let Some(name) = &self.options.ignore_file {
            match self.tree.root().read_to_string(name) {
                Ok(text) => patterns.extend(text.lines().map(str::to_owned)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(io::Error::new(e.kind(), format!("{name}: {e}"))),
            }
        }
        Ok(patterns)
    }

    fn round(&mut self) -> io::Result<SyncReport> {
        let started = Instant::now();
        let options = self.options.clone();
        self.tree.reset();
        let patterns = self.patterns()?;
        let ignore = matcher(&patterns)?;
        let config = RoundConfig {
            ignore: patterns,
            max_file_size: options.max_file_size,
            max_entries: options.max_entries as u64,
            durability: options.durability,
            workers: options.workers.min(u16::MAX as usize) as u16,
        };
        self.writer.message(&Request::Sync(config))?;

        let scan_cfg = ScanConfig {
            ignore,
            max_file_size: options.max_file_size,
            max_entries: options.max_entries,
            workers: options.workers,
        };
        // Scan locally while the peer scans its side.
        let (tree, cache, reader) = (&self.tree, &mut self.cache, &mut self.reader);
        let (local, remote) = std::thread::scope(|s| {
            let local = s.spawn(|| scan(tree, &scan_cfg, cache, Side::Windows));
            let remote = receive_manifest(reader, &options);
            let local = local
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("scan thread panicked")));
            (local, remote)
        });
        let (wsl, wsl_skipped) = remote?;
        let local = local?;
        trace!(
            "controller",
            "scanned: {} local, {} remote",
            local.files.len(),
            wsl.len()
        );
        options.notify(Progress::Scanned {
            windows_files: local.files.len(),
            wsl_files: wsl.len(),
        });

        let mut planned = plan(&local.files, &wsl, options.direction);
        let bytes = planned
            .pull
            .iter()
            .chain(&planned.push)
            .map(|(_, v)| v.len)
            .sum();
        options.notify(Progress::Planned {
            to_windows: planned.pull.len(),
            to_wsl: planned.push.len(),
            bytes,
        });
        let mut report = SyncReport {
            windows_files: local.files.len(),
            wsl_files: wsl.len(),
            dry_run: options.dry_run,
            conflicts: std::mem::take(&mut planned.conflicts),
            ..SyncReport::default()
        };
        report.skipped.extend(local.skipped);
        report.skipped.extend(wsl_skipped);
        report.skipped.append(&mut planned.skipped);

        let (pull, push) = if options.dry_run {
            (Vec::new(), Vec::new())
        } else {
            (planned.pull.clone(), planned.push.clone())
        };
        self.writer.list(&pull)?;
        self.writer.list(&push)?;
        trace!(
            "controller",
            "sent lists: pull {}, push {}",
            pull.len(),
            push.len()
        );
        let incoming = pull
            .iter()
            .map(|(p, v)| Ok((parse(p)?, *v)))
            .collect::<io::Result<Vec<_>>>()?;
        let outgoing = push
            .iter()
            .map(|(p, v)| Ok((parse(p)?, *v)))
            .collect::<io::Result<Vec<_>>>()?;

        let (tree, reader, writer) = (&self.tree, &mut self.reader, &self.writer);
        let duplex = self.duplex;
        let pulled = std::thread::scope(|s| {
            let sender = s.spawn(|| match duplex {
                Duplex::Full => send_files(tree, &outgoing, writer, options.workers),
                Duplex::Half => Ok(()),
            });
            let received = receive_files(
                tree,
                &incoming,
                reader,
                options.durability,
                options.workers,
                &|i| {
                    let (path, version) = &pull[i];
                    options.notify(Progress::Copied {
                        path,
                        to: Side::Windows,
                        bytes: version.len,
                    });
                },
            );
            trace!(
                "controller",
                "receive done: {:?}",
                received.as_ref().map(|_| ())
            );
            let sent = sender
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("sender thread panicked")));
            trace!("controller", "send done: {sent:?}");
            received.and_then(|r| sent.map(|()| r))
        })?;
        if duplex == Duplex::Half {
            send_files(tree, &outgoing, writer, options.workers)?;
            trace!("controller", "half-duplex send done");
        }
        let failures: Vec<Failure> = self.reader.list(push.len())?;
        trace!(
            "controller",
            "round done: {} failures reported by the peer",
            failures.len()
        );

        // Assemble the report.
        let mut push_failed = vec![None; push.len()];
        for (index, reason, detail) in failures {
            let slot = push_failed
                .get_mut(index as usize)
                .ok_or_else(|| invalid("peer reported an unknown file"))?;
            *slot = Some((reason, detail));
        }
        if options.dry_run {
            for (path, v) in &planned.pull {
                report.copied.push(copied(path, Side::Windows, v.len));
            }
            for (path, v) in &planned.push {
                report.copied.push(copied(path, Side::Wsl, v.len));
            }
        }
        for ((path, v), outcome) in pull.iter().zip(pulled) {
            match outcome {
                None => report.copied.push(copied(path, Side::Windows, v.len)),
                Some((reason, detail)) => {
                    report
                        .skipped
                        .push(skip(path, Side::Windows, reason, detail))
                }
            }
        }
        for ((path, v), outcome) in push.iter().zip(push_failed) {
            match outcome {
                None => {
                    report.copied.push(copied(path, Side::Wsl, v.len));
                    options.notify(Progress::Copied {
                        path,
                        to: Side::Wsl,
                        bytes: v.len,
                    });
                }
                Some((reason, detail)) => {
                    report.skipped.push(skip(path, Side::Wsl, reason, detail))
                }
            }
        }
        for c in &report.copied {
            match c.to {
                Side::Windows => {
                    report.to_windows += 1;
                    report.bytes_to_windows += c.bytes;
                }
                Side::Wsl => {
                    report.to_wsl += 1;
                    report.bytes_to_wsl += c.bytes;
                }
            }
        }
        report.copied.sort_by(|a, b| a.path.cmp(&b.path));
        report.skipped.sort_by(|a, b| a.path.cmp(&b.path));
        report.elapsed = started.elapsed();
        Ok(report)
    }
}

fn copied(path: &str, to: Side, bytes: u64) -> Copied {
    Copied {
        path: path.to_owned(),
        to,
        bytes,
    }
}

fn skip(path: &str, side: Side, reason: SkipReason, detail: String) -> Skipped {
    Skipped::new(path, side, reason, detail)
}

fn receive_manifest(
    reader: &mut FrameReader,
    options: &SyncOptions,
) -> io::Result<(Manifest, Vec<Skipped>)> {
    match reader.message::<Reply>()? {
        Reply::Ready => {}
        Reply::Refused(why) => return Err(io::Error::other(format!("the peer refused: {why}"))),
    }
    let entries: Vec<Entry> = reader.list(options.max_entries)?;
    let mut manifest = Manifest::new();
    for (path, version) in entries {
        parse(&path)?;
        if version.len > options.max_file_size {
            return Err(invalid(format!(
                "peer offered {path:?} above the size limit"
            )));
        }
        if manifest.insert(path, version).is_some() {
            return Err(invalid("peer listed a path twice"));
        }
    }
    // The peer reports its own skips; a lying peer could only hide paths from itself.
    let skipped: Vec<Skipped> = reader.list(options.max_entries)?;
    Ok((manifest, skipped))
}

impl Drop for Session {
    fn drop(&mut self) {
        // Closing our end lets the peer finish its loop and exit on its own.
        self.writer.close();
        if let Some(link) = self.link.take() {
            link.shutdown();
        }
    }
}
