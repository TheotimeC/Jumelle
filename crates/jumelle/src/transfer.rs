//! Streaming file contents in both directions, and the parallel receive pipeline.

use crate::trace::trace;
use crate::{
    Durability, SkipReason,
    limits::{Pacer, Worker},
    publish::{Incoming, Published, Publisher, open_file_budget},
    scan::MAX_PATH,
    tree::{Tree, Version, lock},
    wire::{CHUNK, FileEnd, Frame, FrameReader, SharedWriter, invalid},
};
use cap_std::fs::File;
use jumelle_path::TreePath;
use std::{
    collections::HashMap,
    io::{self, Read},
    panic::{self, AssertUnwindSafe},
    sync::{
        Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
};

/// Files up to this size are buffered in memory and written by the worker pool; larger
/// ones are streamed to disk by the receiving thread.
const SMALL_FILE: u64 = 1 << 20;

/// Per-file outcome of a transfer: `None` when published.
pub(crate) type Outcome = Option<(SkipReason, String)>;

pub(crate) fn parse(path: &str) -> io::Result<TreePath> {
    TreePath::parse(path.as_bytes(), MAX_PATH).map_err(|e| invalid(format!("{path:?}: {e}")))
}

/// How a transfer is paced (ADR 0023). Items before `calm_from` are urgent: they replace
/// a file moved aside this round, so they never sleep (they were paid before the round's
/// intent) and keep the normal priority; the others are calm. `release` drops the
/// round's cached folder handles before a long sleep (see [`crate::limits`]).
#[derive(Clone, Copy, Default)]
pub(crate) struct Pacing<'p> {
    pub pacer: Option<&'p Pacer>,
    pub calm_from: usize,
    pub release: Option<&'p (dyn Fn() + Sync)>,
}

impl<'p> Pacing<'p> {
    fn worker(&self) -> Worker<'p> {
        Worker::new(self.pacer, false).releasing(self.release)
    }
}

/// Most reader threads [`send_files`] starts, whatever the worker count.
const MAX_READERS: usize = 32;
/// Files read ahead per reader thread.
const READ_AHEAD: usize = 4;

/// A file prepared by a reader thread of [`send_files`].
enum Ready {
    /// A file smaller than [`CHUNK`], read whole (plus one byte, to detect growth).
    Whole(Vec<u8>),
    /// A larger file, opened; the sending thread streams it.
    Open(File),
    Failed(String),
}

/// Opens the file and, if it is small, reads it. Opening is the expensive part on
/// Windows (on-access scanning), which is why it happens off the sending thread.
fn prepare(tree: &Tree, path: &TreePath, version: &Version) -> Ready {
    let file = match tree.open_read(path) {
        Ok(f) => f,
        Err(e) => return Ready::Failed(e.to_string()),
    };
    if version.len >= CHUNK as u64 {
        return Ready::Open(file);
    }
    // Read one byte more than expected so that growth is detected by the receiver.
    let mut data = Vec::with_capacity(version.len as usize + 1);
    match file.take(version.len + 1).read_to_end(&mut data) {
        Ok(_) => Ready::Whole(data),
        Err(e) => Ready::Failed(e.to_string()),
    }
}

/// Streams an open file, at most one byte past its scanned length.
fn stream(
    mut file: File,
    version: &Version,
    buffer: &mut [u8],
    out: &SharedWriter,
    worker: &mut Worker<'_>,
) -> io::Result<FileEnd> {
    let limit = version.len.saturating_add(1);
    let mut sent = 0u64;
    loop {
        let want = (limit - sent).min(CHUNK as u64) as usize;
        if want == 0 {
            return Ok(FileEnd::Complete);
        }
        match file.read(&mut buffer[..want]) {
            Ok(0) => return Ok(FileEnd::Complete),
            Ok(n) => {
                // Paced before the writer's lock is taken: no lock is held while asleep.
                worker.transfer(n as u64);
                out.lock().data(&buffer[..n])?;
                worker.tick();
                sent += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Ok(FileEnd::Failed(e.to_string())),
        }
    }
}

/// Lets reader threads run at most a window of files ahead of the sending thread.
struct Gate {
    state: Mutex<(usize, bool)>,
    moved: Condvar,
    window: usize,
}

impl Gate {
    /// Waits until file `index` is inside the window; false once the send is over.
    fn admit(&self, index: usize) -> bool {
        let mut state = lock(&self.state);
        while !state.1 && index >= state.0 + self.window {
            state = self.moved.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        !state.1
    }

    fn advance(&self, sent: usize) {
        lock(&self.state).0 = sent;
        self.moved.notify_all();
    }

    fn close(&self) {
        lock(&self.state).1 = true;
        self.moved.notify_all();
    }
}

/// Closes the gate when the sending thread leaves, however it leaves, so that no reader
/// thread is left waiting.
struct CloseOnDrop<'a>(&'a Gate);

impl Drop for CloseOnDrop<'_> {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// Sends the contents of `items`, in order. A file that cannot be read is closed with
/// [`FileEnd::Failed`]; only stream errors are returned.
///
/// Up to `readers` threads open and read files ahead of the stream, a bounded window
/// ahead (at most `readers * READ_AHEAD` files, each buffered only if smaller than
/// [`CHUNK`]): opening files one at a time capped a cold Windows tree at a few hundred
/// files per second.
pub(crate) fn send_files(
    tree: &Tree,
    items: &[(TreePath, Version)],
    out: &SharedWriter,
    readers: usize,
    pacing: Pacing<'_>,
) -> io::Result<()> {
    let readers = readers.clamp(1, MAX_READERS).min(items.len().max(1));
    let gate = Gate {
        state: Mutex::new((0, false)),
        moved: Condvar::new(),
        window: readers * READ_AHEAD,
    };
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| -> io::Result<()> {
        let _close = CloseOnDrop(&gate);
        let (ready, arrivals) = mpsc::channel::<(usize, Ready)>();
        for _ in 0..readers {
            let (ready, gate, next) = (ready.clone(), &gate, &next);
            scope.spawn(move || {
                let mut worker = pacing.worker();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= items.len() || !gate.admit(index) {
                        break;
                    }
                    worker.set_calm(index >= pacing.calm_from);
                    let (path, version) = &items[index];
                    let file =
                        panic::catch_unwind(AssertUnwindSafe(|| prepare(tree, path, version)))
                            .unwrap_or_else(|_| Ready::Failed("file reader panicked".into()));
                    worker.tick();
                    if ready.send((index, file)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(ready);

        let mut early: HashMap<usize, Ready> = HashMap::new();
        let mut buffer = vec![0u8; CHUNK];
        let mut worker = pacing.worker();
        for (n, (_, version)) in items.iter().enumerate() {
            worker.set_calm(n >= pacing.calm_from);
            if n % 256 == 0 {
                trace!("send", "file {n}/{}", items.len());
            }
            let file = loop {
                if let Some(file) = early.remove(&n) {
                    break file;
                }
                let (index, file) = arrivals
                    .recv()
                    .map_err(|_| io::Error::other("file readers stopped"))?;
                early.insert(index, file);
            };
            let end = match file {
                Ready::Whole(data) => {
                    if !data.is_empty() {
                        worker.transfer(data.len() as u64);
                        out.lock().data(&data)?;
                        worker.tick();
                    }
                    FileEnd::Complete
                }
                Ready::Open(file) => stream(file, version, &mut buffer, out, &mut worker)?,
                Ready::Failed(reason) => FileEnd::Failed(reason),
            };
            out.lock().end(&end)?;
            gate.advance(n + 1);
        }
        out.lock().flush()
    })
}

enum Job {
    Small { index: usize, data: Vec<u8> },
}

fn classify(e: &io::Error) -> SkipReason {
    match e.kind() {
        io::ErrorKind::AlreadyExists => SkipReason::Exists,
        io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory => SkipReason::TypeConflict,
        _ => SkipReason::Io,
    }
}

/// Receives the contents of `items` in order and publishes each file atomically.
/// `on_published(index)` runs once per published file, from any thread.
pub(crate) fn receive_files(
    tree: &Tree,
    items: &[(TreePath, Version)],
    input: &mut FrameReader,
    durability: Durability,
    workers: usize,
    pacing: Pacing<'_>,
    on_published: &(dyn Fn(usize) + Sync),
) -> io::Result<Vec<Outcome>> {
    let outcomes: Mutex<Vec<Outcome>> = Mutex::new(vec![None; items.len()]);
    let record = |done: Published| {
        for (index, result) in done {
            match result {
                Ok(()) => on_published(index),
                Err(e) => lock(&outcomes)[index] = Some((classify(&e), e.to_string())),
            }
        }
    };
    let skip = |index: usize, reason, detail: String| {
        lock(&outcomes)[index] = Some((reason, detail));
    };
    let publish_small = |publisher: &mut Publisher, index: usize, data: &[u8]| {
        let (parent, name) = items[index].0.split_parent();
        let file = tree.dir(parent, true).and_then(|dir| {
            let mut f = Incoming::begin(&dir, name)?;
            f.write_all(data)?;
            Ok(f)
        });
        match file {
            Ok(f) => record(publisher.commit(index, f)),
            Err(e) => skip(index, classify(&e), e.to_string()),
        }
    };

    let (jobs, queue) = mpsc::sync_channel::<Job>(workers.max(1) * 4);
    let queue = Mutex::new(queue);
    // Every pending file of a durable batch holds a descriptor: keep all the writers'
    // batches within a quarter of what the process may open.
    let max_pending = open_file_budget() / 4 / (workers.max(1) + 1);
    std::thread::scope(|scope| -> io::Result<()> {
        for _ in 0..workers.max(1) {
            scope.spawn(|| {
                let mut publisher = Publisher::with_max_pending(durability, max_pending);
                let mut worker = pacing.worker();
                loop {
                    let job = lock(&queue).recv();
                    match job {
                        Ok(Job::Small { index, data }) => {
                            worker.set_calm(index >= pacing.calm_from);
                            publish_small(&mut publisher, index, &data);
                            worker.tick();
                        }
                        Err(_) => break,
                    }
                }
                record(publisher.flush());
            });
        }

        let mut large = Publisher::with_max_pending(durability, max_pending);
        let mut worker = pacing.worker();
        let result = (|| -> io::Result<()> {
            for (index, (path, version)) in items.iter().enumerate() {
                worker.set_calm(index >= pacing.calm_from);
                if index % 256 == 0 {
                    trace!("recv", "file {index}/{}", items.len());
                }
                let mut hasher = blake3::Hasher::new();
                let mut received = 0u64;
                let small = version.len <= SMALL_FILE;
                let mut data = Vec::new();
                let mut file: Option<io::Result<Incoming>> = None;
                if small {
                    data.reserve_exact(version.len as usize);
                } else {
                    let (parent, name) = path.split_parent();
                    file = Some(
                        tree.dir(parent, true)
                            .and_then(|d| Incoming::begin(&d, name)),
                    );
                }
                let end = loop {
                    match input.next()? {
                        Some(Frame::Data) => {
                            let chunk = &input.payload;
                            received += chunk.len() as u64;
                            if received > version.len {
                                // Grew since the scan: drain and discard.
                                file = None;
                                data = Vec::new();
                                continue;
                            }
                            hasher.update(chunk);
                            if small {
                                data.extend_from_slice(chunk);
                            } else if let Some(Ok(f)) = &mut file
                                && let Err(e) = f.write_all(chunk)
                            {
                                file = Some(Err(e));
                            }
                            // Before the next frame is read: the sender waits for us. A
                            // large file's staging file stays open meanwhile (its own,
                            // unnamed until published; see ADR 0023).
                            worker.transfer(chunk.len() as u64);
                            worker.tick();
                        }
                        Some(Frame::End(end)) => break end,
                        Some(Frame::Message) => {
                            return Err(invalid("unexpected message in file data"));
                        }
                        None => {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "connection closed during a transfer",
                            ));
                        }
                    }
                };
                let intact =
                    received == version.len && *hasher.finalize().as_bytes() == version.hash;
                match end {
                    FileEnd::Failed(reason) => skip(index, SkipReason::Changed, reason),
                    FileEnd::Complete if !intact => skip(
                        index,
                        SkipReason::Changed,
                        "content differs from the scan".into(),
                    ),
                    FileEnd::Complete if small => {
                        jobs.send(Job::Small { index, data })
                            .map_err(|_| io::Error::other("writer pool stopped"))?;
                    }
                    FileEnd::Complete => match file {
                        Some(Ok(f)) => record(large.commit(index, f)),
                        Some(Err(e)) => skip(index, classify(&e), e.to_string()),
                        None => skip(
                            index,
                            SkipReason::Changed,
                            "content differs from the scan".into(),
                        ),
                    },
                }
            }
            Ok(())
        })();
        drop(jobs);
        drop(worker);
        record(large.flush());
        result
    })?;
    Ok(outcomes.into_inner().unwrap_or_else(|e| e.into_inner()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, sync::Arc};

    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            lock(&self.0).extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn version(data: &[u8]) -> Version {
        Version {
            len: data.len() as u64,
            hash: *blake3::hash(data).as_bytes(),
        }
    }

    /// Parallel readers must keep the wire order, stream large files, and still report
    /// files that vanished or grew since the scan.
    #[test]
    fn parallel_readers_keep_order_and_detect_changes() -> io::Result<()> {
        let (src, dst) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let mut items = Vec::new();
        let mut contents = Vec::new();
        for i in 0..140usize {
            let len = match i % 7 {
                0 => 0,
                1 => CHUNK - 1,
                2 => CHUNK,
                3 => 3 * CHUNK + 17,
                _ => i * 13,
            };
            let data: Vec<u8> = (0..len).map(|b| (b ^ i) as u8).collect();
            let name = format!("d{}/f{i:04}", i % 5);
            std::fs::create_dir_all(src.path().join(format!("d{}", i % 5)))?;
            std::fs::write(src.path().join(&name), &data)?;
            items.push((parse(&name)?, version(&data)));
            contents.push(data);
        }
        // Gone since the scan, and grown since the scan (small and large).
        std::fs::remove_file(src.path().join("d4/f0004"))?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(src.path().join("d0/f0005"))?
            .write_all(b"more")?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(src.path().join("d3/f0003"))?
            .write_all(b"more")?;

        let buffer = Arc::new(Mutex::new(Vec::new()));
        let out = SharedWriter::new(Box::new(Sink(buffer.clone())));
        send_files(&Tree::open(src.path())?, &items, &out, 8, Pacing::default())?;
        let bytes = std::mem::take(&mut *lock(&buffer));
        let mut input = FrameReader::new(Box::new(io::Cursor::new(bytes)));
        let outcomes = receive_files(
            &Tree::open(dst.path())?,
            &items,
            &mut input,
            Durability::Fast,
            4,
            Pacing::default(),
            &|_| {},
        )?;

        for (i, ((path, _), outcome)) in items.iter().zip(&outcomes).enumerate() {
            let target = dst.path().join(path.as_str());
            if [3, 4, 5].contains(&i) {
                assert!(
                    matches!(outcome, Some((SkipReason::Changed, _))),
                    "{i}: {outcome:?}"
                );
                assert!(!target.exists());
            } else {
                assert!(outcome.is_none(), "{i}: {outcome:?}");
                assert_eq!(std::fs::read(&target)?, contents[i], "{i}");
            }
        }
        Ok(())
    }
}
