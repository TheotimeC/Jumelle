//! `events.jsonl`: an append-only file of JSON lines, rotated by size.
//!
//! Lines are written in batches through a buffer and flushed, never fsynced: a crash may
//! lose the last lines, or leave the last one cut short. A cut line has no final newline,
//! and it can never parse as a JSON object (only a complete object does), so readers that
//! skip a last line without a newline, and lines that do not parse, never mistake it for an
//! event. When the file is opened again, a cut tail is removed before anything is
//! appended, so it cannot glue itself to the next line.
//!
//! A rotation that fails (a reader holds the file open without sharing deletion, as most
//! Windows programs do) loses nothing: the lines go on to the current file, older files
//! stay as they are, and the next batch tries again.

use crate::{state::rename_retrying, trace::trace};
use std::{
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// Size and number of the rotated files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct EventLogOptions {
    /// Above this size the file is rotated before the next line (default 8 MiB).
    pub max_bytes: u64,
    /// Rotated files kept (`.1` is the most recent); older ones are deleted (default 3).
    /// With 0, the file is emptied when it is full.
    pub keep: usize,
}

impl Default for EventLogOptions {
    fn default() -> Self {
        Self {
            max_bytes: 8 << 20,
            keep: 3,
        }
    }
}

impl EventLogOptions {
    /// Rotation above `max_bytes` (at least 4 KiB), keeping `keep` old files (at most 100).
    pub fn new(max_bytes: u64, keep: usize) -> Self {
        Self {
            max_bytes: max_bytes.max(4096),
            keep: keep.min(100),
        }
    }
}

/// Longest tail inspected for a cut line. Every line the writer produces is far shorter
/// (paths and messages are capped), so a cut line always ends inside it.
const TAIL: u64 = 256 << 10;

pub(crate) struct EventLog {
    path: PathBuf,
    options: EventLogOptions,
    file: Option<io::BufWriter<File>>,
    size: u64,
}

impl EventLog {
    pub(crate) fn new(path: PathBuf, options: EventLogOptions) -> Self {
        Self {
            path,
            options,
            file: None,
            size: 0,
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Appends complete lines (each ends with `\n`) and flushes them to the system.
    pub(crate) fn append(&mut self, lines: &[Vec<u8>]) -> io::Result<()> {
        // One failed rotation per batch: the next batch tries again.
        let mut may_rotate = true;
        for line in lines {
            if self.file.is_none() {
                self.open()?;
            }
            if may_rotate && self.size > 0 && self.size + line.len() as u64 > self.options.max_bytes
            {
                if let Err(e) = self.rotate() {
                    trace!("status", "{} not rotated: {e}", self.path.display());
                    may_rotate = false;
                }
                self.open()?;
            }
            if let Some(file) = &mut self.file {
                file.write_all(line)?;
                self.size += line.len() as u64;
            }
        }
        if let Some(file) = &mut self.file {
            file.flush()?;
        }
        Ok(())
    }

    fn open(&mut self) -> io::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // A rotation that stopped halfway (a reader held a rotated file) left the lines of
        // the previous current file in `.0`: put them in their place now.
        if self.options.keep > 0
            && rotated(&self.path, 0).exists()
            && let Err(e) = self.shift()
        {
            trace!("status", "{} not rotated: {e}", self.path.display());
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&self.path)?;
        let size = cut_torn_tail(&mut file)?;
        file.seek(SeekFrom::Start(size))?;
        self.size = size;
        self.file = Some(io::BufWriter::with_capacity(64 << 10, file));
        Ok(())
    }

    /// `events.jsonl` becomes `events.1.jsonl`, `.1` becomes `.2`..., the oldest goes.
    /// The current file moves aside first (to `.0`): if it cannot, nothing else moved,
    /// and the caller keeps appending to it.
    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            file.flush()?;
        }
        let keep = self.options.keep;
        if keep == 0 {
            File::create(&self.path)?;
            return Ok(());
        }
        let aside = rotated(&self.path, 0);
        // A `.0` left by a rotation that failed halfway holds lines: finish that one
        // first, and rotate the current file next time.
        if !aside.exists() {
            rename_retrying(&self.path, &aside)?;
        }
        self.shift()
    }

    /// Moves `.0` to `.1`, shifting older files up to the first missing one (a rotation
    /// that stopped halfway leaves a gap: nothing need be deleted to fill it); the oldest,
    /// `.keep`, is deleted only when there is no gap.
    fn shift(&self) -> io::Result<()> {
        let keep = self.options.keep;
        let top = match (1..=keep).find(|&n| !rotated(&self.path, n).exists()) {
            Some(gap) => gap,
            None => {
                remove_if_present(&rotated(&self.path, keep))?;
                keep
            }
        };
        for n in (1..top).rev() {
            rename_retrying(&rotated(&self.path, n), &rotated(&self.path, n + 1))?;
        }
        rename_retrying(&rotated(&self.path, 0), &rotated(&self.path, 1))
    }
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// The `n`th rotated file of `path`: `x.events.jsonl` → `x.events.<n>.jsonl`.
pub(crate) fn rotated(path: &Path, n: usize) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let renamed = match name.strip_suffix(".jsonl") {
        Some(stem) => format!("{stem}.{n}.jsonl"),
        None => format!("{name}.{n}"),
    };
    path.with_file_name(renamed)
}

/// Truncates `file` after its last newline if it ends with a cut line; returns its size.
fn cut_torn_tail(file: &mut File) -> io::Result<u64> {
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(0);
    }
    let start = size.saturating_sub(TAIL);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::with_capacity((size - start) as usize);
    file.take(size - start).read_to_end(&mut tail)?;
    if tail.last() == Some(&b'\n') {
        return Ok(size);
    }
    let keep = match tail.iter().rposition(|&b| b == b'\n') {
        Some(i) => start + i as u64 + 1,
        None if start == 0 => 0,
        // Not written by us: leave it, and start on a fresh line.
        None => {
            file.seek(SeekFrom::End(0))?;
            file.write_all(b"\n")?;
            return Ok(size + 1);
        }
    };
    file.set_len(keep)?;
    Ok(keep)
}

/// Lines longer than this are skipped by [`read_events`] (Jumelle's own lines are a few
/// KiB at most).
pub const MAX_EVENT_LINE: u64 = 1 << 20;

/// [`read_events`] reads at most this much of a file (the writer rotates far below it).
pub const MAX_EVENTS_READ: u64 = 256 << 20;

/// Reads an events file the way every reader should: complete lines only (a last line
/// without a newline may be cut and is skipped), and lines that are not a JSON object are
/// skipped too. Returns the events in file order. Bounded: a line over
/// [`MAX_EVENT_LINE`] bytes is skipped without being kept in memory, and reading stops
/// after [`MAX_EVENTS_READ`] bytes.
pub fn read_events(path: &Path) -> io::Result<Vec<serde_json::Value>> {
    let mut reader = BufReader::new(File::open(path)?.take(MAX_EVENTS_READ));
    let mut events = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = (&mut reader)
            .take(MAX_EVENT_LINE + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            if line.len() as u64 > MAX_EVENT_LINE {
                // Too long to be one of ours: skip the rest of it.
                if reader.skip_until(b'\n')? == 0 {
                    break;
                }
                continue;
            }
            break;
        }
        if let Ok(value @ serde_json::Value::Object(_)) = serde_json::from_slice(&line) {
            events.push(value);
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(n: usize, pad: usize) -> Vec<u8> {
        format!("{{\"n\":{n},\"pad\":\"{}\"}}\n", "x".repeat(pad)).into_bytes()
    }

    fn numbers(path: &Path) -> Vec<u64> {
        read_events(path)
            .unwrap()
            .iter()
            .map(|v| v["n"].as_u64().unwrap())
            .collect()
    }

    #[test]
    fn rotation_keeps_a_bounded_number_of_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.events.jsonl");
        let mut log = EventLog::new(path.clone(), EventLogOptions::new(4096, 2));
        for n in 0..100 {
            log.append(&[line(n, 200)]).unwrap();
        }
        drop(log);
        let mut names: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            ["p.events.1.jsonl", "p.events.2.jsonl", "p.events.jsonl"]
        );
        for name in &names {
            let size = std::fs::metadata(dir.path().join(name)).unwrap().len();
            assert!(size <= 4096, "{name}: {size}");
        }
        // Newest last, no line lost between the kept files, none duplicated.
        let mut all = numbers(&rotated(&path, 2));
        all.extend(numbers(&rotated(&path, 1)));
        all.extend(numbers(&path));
        assert_eq!(all.last(), Some(&99));
        assert!(all.windows(2).all(|w| w[1] == w[0] + 1), "{all:?}");
    }

    /// Every line written, in order, across the rotated files and the current one (used
    /// by the Windows-only test below).
    #[cfg(windows)]
    fn history(path: &Path, keep: usize) -> Vec<u64> {
        let mut all = Vec::new();
        for n in (1..=keep).rev() {
            if rotated(path, n).exists() {
                all.extend(numbers(&rotated(path, n)));
            }
        }
        all.extend(numbers(path));
        all
    }

    #[cfg(windows)]
    #[test]
    fn a_rotation_blocked_by_a_reader_loses_no_line_and_no_history() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.events.jsonl");
        let mut log = EventLog::new(path.clone(), EventLogOptions::new(4096, 2));
        let mut n = 0;
        for _ in 0..60 {
            log.append(&[line(n, 200)]).unwrap();
            n += 1;
        }
        let before = (numbers(&rotated(&path, 2)), numbers(&rotated(&path, 1)));
        assert!(!before.0.is_empty() && !before.1.is_empty());

        // A reader that does not share deletion: the current file cannot be renamed.
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ_WRITE)
            .open(&path)
            .unwrap();
        for _ in 0..3 {
            let batch: Vec<Vec<u8>> = (0..30).map(|i| line(n + i, 200)).collect();
            log.append(&batch).unwrap();
            n += 30;
        }
        let during = (numbers(&rotated(&path, 2)), numbers(&rotated(&path, 1)));
        assert_eq!(during, before, "older files are kept as they were");
        let all = history(&path, 2);
        assert_eq!(all.last(), Some(&(n as u64 - 1)));
        assert!(all.windows(2).all(|w| w[1] == w[0] + 1), "{all:?}");

        // Once the reader is gone, the next batch rotates.
        drop(reader);
        log.append(&[line(n, 200)]).unwrap();
        drop(log);
        assert!(std::fs::metadata(&path).unwrap().len() <= 4096);
        let all = history(&path, 2);
        assert_eq!(all.last(), Some(&(n as u64)));
        assert!(all.windows(2).all(|w| w[1] == w[0] + 1), "{all:?}");
        assert!(!rotated(&path, 0).exists());
    }

    fn lines(path: &Path, numbers: std::ops::Range<usize>) {
        let bytes: Vec<u8> = numbers.flat_map(|n| line(n, 10)).collect();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_rotation_that_stopped_halfway_is_finished_on_open_without_losing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.events.jsonl");
        // Stopped after `.2` moved to `.3`, before `.1` moved to `.2`: a gap at `.2`.
        lines(&rotated(&path, 3), 0..10);
        lines(&rotated(&path, 1), 20..30);
        lines(&rotated(&path, 0), 30..40);
        lines(&path, 40..50);
        let mut log = EventLog::new(path.clone(), EventLogOptions::new(1 << 20, 3));
        log.append(&[line(50, 10)]).unwrap();
        drop(log);
        assert!(!rotated(&path, 0).exists());
        assert_eq!(numbers(&rotated(&path, 3)), (0..10).collect::<Vec<u64>>());
        assert_eq!(numbers(&rotated(&path, 2)), (20..30).collect::<Vec<u64>>());
        assert_eq!(numbers(&rotated(&path, 1)), (30..40).collect::<Vec<u64>>());
        assert_eq!(numbers(&path), (40..51).collect::<Vec<u64>>());

        // Without a gap the oldest goes, as in any rotation.
        lines(&rotated(&path, 2), 20..30);
        lines(&rotated(&path, 0), 51..52);
        let mut log = EventLog::new(path.clone(), EventLogOptions::new(1 << 20, 3));
        log.append(&[line(52, 10)]).unwrap();
        drop(log);
        assert!(!rotated(&path, 0).exists());
        assert_eq!(numbers(&rotated(&path, 3)), (20..30).collect::<Vec<u64>>());
        assert_eq!(numbers(&rotated(&path, 2)), (30..40).collect::<Vec<u64>>());
        assert_eq!(numbers(&rotated(&path, 1)), [51]);
    }

    #[test]
    fn keep_zero_empties_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.jsonl");
        let mut log = EventLog::new(path.clone(), EventLogOptions::new(0, 0));
        for n in 0..50 {
            log.append(&[line(n, 300)]).unwrap();
        }
        assert!(std::fs::metadata(&path).unwrap().len() <= 4096);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_torn_tail_is_ignored_by_readers_and_cut_before_appending() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.jsonl");
        let whole = [line(1, 3), line(2, 3)].concat();
        let full = line(3, 3);
        // Every cut of the third line: what a crash in the middle of a write leaves.
        for cut in 0..full.len() {
            let mut bytes = whole.clone();
            bytes.extend_from_slice(&full[..cut]);
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(numbers(&path), [1, 2], "cut at {cut}");
            let mut log = EventLog::new(path.clone(), EventLogOptions::default());
            log.append(&[line(4, 3)]).unwrap();
            drop(log);
            assert_eq!(numbers(&path), [1, 2, 4], "cut at {cut}");
            let text = std::fs::read(&path).unwrap();
            assert_eq!(text, [whole.clone(), line(4, 3)].concat(), "cut at {cut}");
        }
        // A file holding only a cut line starts over.
        std::fs::write(&path, b"{\"n\":7,\"pa").unwrap();
        let mut log = EventLog::new(path.clone(), EventLogOptions::default());
        log.append(&[line(8, 1)]).unwrap();
        drop(log);
        assert_eq!(numbers(&path), [8]);
    }

    #[test]
    fn readers_skip_lines_that_are_not_objects() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.jsonl");
        std::fs::write(&path, b"{\"n\":1}\nnot json\n[2]\n\n{\"n\":3}\n{\"n\":4}").unwrap();
        assert_eq!(numbers(&path), [1, 3]);
    }

    #[test]
    fn overlong_lines_are_skipped_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("e.jsonl");
        let mut bytes = line(1, 10);
        bytes.extend(line(2, MAX_EVENT_LINE as usize + 10));
        bytes.extend(line(3, 10));
        // Exactly at the limit, newline included: still read.
        let fits = MAX_EVENT_LINE as usize - line(4, 0).len();
        bytes.extend(line(4, fits));
        // A long last line without a newline ends the reading.
        bytes.extend(&line(5, MAX_EVENT_LINE as usize)[..MAX_EVENT_LINE as usize + 5]);
        std::fs::write(&path, bytes).unwrap();
        assert_eq!(numbers(&path), [1, 3, 4]);
    }
}
