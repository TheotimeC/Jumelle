//! The agreed state saved between sessions (ADR 0011, ADR 0016): what both folders held
//! after the last completed round, and the tree identity of each folder.
//!
//! Two files per folder pair, in a folder of the controller's own (never inside a synced
//! tree: the WSL side is untrusted and could otherwise forge the state to make Windows
//! delete files), named after a hash of the pair's identity ([`pair_key`]):
//!
//! * `<key>.state`, the **snapshot** (format 2):
//!
//!   ```text
//!   "JUMLST\0" | version u8 (2) | u64 last journal sequence it includes
//!   | windows id (16) | wsl id (16)
//!   | u64 files | per file: u32 path length, path, u64 length, hash (32)
//!   | u64 dirs  | per folder: u32 path length, path
//!   | BLAKE3 of everything above (32)
//!   ```
//!
//!   Format 1 (Jumelle 0.3) is the same without the sequence number; it is read as a
//!   snapshot that includes no journal record, and replaced by format 2 at the next
//!   compaction (no `--reset-state` needed). A snapshot is written to a temporary file,
//!   flushed to disk, then renamed over the old one.
//! * `<key>.journal`, the append-only **journal** and intent log of [`crate::journal`].
//! * `<key>.decisions`, what waits for the user (held deletions, frozen conflicts) as
//!   described in [`crate::decisions`]; replaced atomically when it changes (ADR 0017).
//!
//! A missing or damaged snapshot reads as "no agreed state" (its journal is then
//! ignored): the next round behaves like a first sync (union of both trees, nothing
//! deleted), which is always safe. A snapshot or journal written by a newer Jumelle is
//! refused with an error instead of being misread or replaced.

use crate::{
    decisions::Decisions,
    journal::{self, Change, Cursor, HEADER, Intent, Newer, OpenLot, Record, Stop, put_path},
    reconcile::Agreed,
    tree::Version,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

/// A tree identity: 16 random bytes stored in `.jumelle/id` of each root.
pub(crate) type TreeId = [u8; 16];

/// Start of a snapshot: name, then the format version.
const SNAPSHOT_PREFIX: &[u8; 7] = b"JUMLST\x00";
/// The snapshot format this build writes, and the newest it reads.
pub(crate) const SNAPSHOT_VERSION: u8 = 2;
/// The format of Jumelle 0.3, still read.
const SNAPSHOT_V1: u8 = 1;

/// What is saved for a folder pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Saved {
    pub agreed: Agreed,
    pub windows_id: TreeId,
    pub wsl_id: TreeId,
}

/// Identifies a folder pair: the fields, each length-prefixed so that no two different
/// pairs give the same bytes.
pub(crate) fn pair_key(fields: &[&[u8]]) -> Vec<u8> {
    let mut key = b"jumelle-pair".to_vec();
    for field in fields {
        key.extend_from_slice(&(field.len() as u64).to_le_bytes());
        key.extend_from_slice(field);
    }
    key
}

/// The snapshot file of the pair `key` inside `dir`.
pub(crate) fn state_file(dir: &Path, key: &[u8]) -> PathBuf {
    let digest = blake3::hash(key);
    dir.join(format!("{}.state", &digest.to_hex()[..32]))
}

/// The journal of the snapshot `state`: same name, `.journal` extension.
pub(crate) fn journal_file(state: &Path) -> PathBuf {
    state.with_extension("journal")
}

/// The decisions file of the state file `state`: same name, `.decisions` extension (see
/// [`crate::decisions`]).
pub(crate) fn decisions_file(state: &Path) -> PathBuf {
    state.with_extension("decisions")
}

/// The lock file of the state file `state`: same name, `.lock` extension (see
/// [`crate::lock`]).
pub(crate) fn lock_file(state: &Path) -> PathBuf {
    state.with_extension("lock")
}

impl Saved {
    /// Reads a snapshot of any supported format; `None` if it is damaged, foreign or
    /// newer (see [`decode_snapshot`] for the distinction).
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        decode_snapshot(bytes)
            .ok()
            .flatten()
            .map(|(saved, _)| saved)
    }
}

/// Encodes a snapshot (format 2) that includes the journal up to `last_seq`.
pub(crate) fn encode_snapshot(saved: &Saved, last_seq: u64) -> Vec<u8> {
    let files = &saved.agreed.files;
    let dirs = &saved.agreed.dirs;
    let mut out = Vec::with_capacity(56 + files.len() * 100 + dirs.len() * 40);
    out.extend_from_slice(SNAPSHOT_PREFIX);
    out.push(SNAPSHOT_VERSION);
    out.extend_from_slice(&last_seq.to_le_bytes());
    out.extend_from_slice(&saved.windows_id);
    out.extend_from_slice(&saved.wsl_id);
    out.extend_from_slice(&(files.len() as u64).to_le_bytes());
    for (path, v) in files {
        put_path(&mut out, path);
        out.extend_from_slice(&v.len.to_le_bytes());
        out.extend_from_slice(&v.hash);
    }
    out.extend_from_slice(&(dirs.len() as u64).to_le_bytes());
    for path in dirs {
        put_path(&mut out, path);
    }
    let checksum = *blake3::hash(&out).as_bytes();
    out.extend_from_slice(&checksum);
    out
}

/// Reads a snapshot: the state and the last journal sequence it includes (0 for format
/// 1). `Ok(None)` if the bytes are damaged or not a snapshot; an error only for a newer
/// format version (checked before the checksum, which a newer format may place
/// elsewhere).
pub(crate) fn decode_snapshot(bytes: &[u8]) -> Result<Option<(Saved, u64)>, Newer> {
    if let Some(head) = bytes.get(..8)
        && head[..7] == SNAPSHOT_PREFIX[..]
        && head[7] > SNAPSHOT_VERSION
    {
        return Err(Newer {
            version: head[7],
            supported: SNAPSHOT_VERSION,
        });
    }
    Ok(decode_known(bytes))
}

fn decode_known(bytes: &[u8]) -> Option<(Saved, u64)> {
    let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    if blake3::hash(body).as_bytes() != checksum {
        return None;
    }
    let mut r = Cursor(body);
    if r.take(7)? != SNAPSHOT_PREFIX {
        return None;
    }
    let last_seq = match r.array::<1>()?[0] {
        SNAPSHOT_V1 => 0,
        SNAPSHOT_VERSION => r.u64()?,
        _ => return None,
    };
    // Past any real journal: damage (and arithmetic on it could overflow).
    if last_seq > journal::MAX_SEQ {
        return None;
    }
    let windows_id = r.array()?;
    let wsl_id = r.array()?;
    let mut files = BTreeMap::new();
    for _ in 0..r.count()? {
        let path = r.path()?;
        let version: Version = r.version()?;
        if files.insert(path, version).is_some() {
            return None;
        }
    }
    let mut dirs = BTreeSet::new();
    for _ in 0..r.count()? {
        if !dirs.insert(r.path()?) {
            return None;
        }
    }
    if !r.0.is_empty() || files.keys().any(|f| dirs.contains(f)) {
        return None;
    }
    let saved = Saved {
        agreed: Agreed { files, dirs },
        windows_id,
        wsl_id,
    };
    Some((saved, last_seq))
}

/// A file's bytes, `None` if it does not exist.
pub(crate) type Contents = Option<Vec<u8>>;

/// Where the snapshot and the journal of one pair are kept. [`FileDisk`] in the
/// controller; an in-memory model with crash injection in the simulation.
pub(crate) trait Disk {
    /// Both files' contents, `None` for a missing file: snapshot, journal.
    fn read(&mut self) -> io::Result<(Contents, Contents)>;
    /// Writes `bytes` at `offset` of the journal, after cutting it to `offset` (creating
    /// it if needed); flushes it to disk if `sync`.
    fn write_journal(&mut self, offset: u64, bytes: &[u8], sync: bool) -> io::Result<()>;
    /// Replaces the snapshot atomically: written to a temporary file, flushed to disk,
    /// renamed over the old one.
    fn replace_snapshot(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// The snapshot's name, for messages.
    fn name(&self) -> String;
    /// The decisions file's contents, `None` if it does not exist.
    fn read_decisions(&mut self) -> io::Result<Contents>;
    /// Replaces the decisions file atomically, like the snapshot.
    fn replace_decisions(&mut self, bytes: &[u8]) -> io::Result<()>;
}

/// The two files of a pair on the local disk. The journal stays open between writes.
#[derive(Debug)]
pub(crate) struct FileDisk {
    snapshot: PathBuf,
    journal: PathBuf,
    file: Option<File>,
    /// Length of the open journal, as we wrote it.
    len: u64,
}

impl FileDisk {
    /// The files of the snapshot path `snapshot` (see [`state_file`]).
    pub(crate) fn new(snapshot: &Path) -> Self {
        Self {
            journal: journal_file(snapshot),
            snapshot: snapshot.to_owned(),
            file: None,
            len: u64::MAX,
        }
    }

    fn journal(&mut self) -> io::Result<&mut File> {
        if self.file.is_none() {
            if let Some(dir) = self.journal.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&self.journal)?;
            self.len = file.metadata()?.len();
            self.file = Some(file);
        }
        match &mut self.file {
            Some(f) => Ok(f),
            None => Err(io::Error::other("journal not open")),
        }
    }
}

fn read_optional(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(e.kind(), format!("{}: {e}", path.display()))),
    }
}

impl Disk for FileDisk {
    fn read(&mut self) -> io::Result<(Contents, Contents)> {
        Ok((
            read_optional(&self.snapshot)?,
            read_optional(&self.journal)?,
        ))
    }

    fn write_journal(&mut self, offset: u64, bytes: &[u8], sync: bool) -> io::Result<()> {
        let result = (|| {
            self.journal()?;
            let len = self.len;
            let Some(file) = &mut self.file else {
                return Err(io::Error::other("journal not open"));
            };
            if len != offset {
                file.set_len(offset)?;
            }
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(bytes)?;
            if sync {
                file.sync_data()?;
            }
            Ok(())
        })();
        self.len = match result {
            Ok(()) => offset + bytes.len() as u64,
            // Unknown: cut it again next time.
            Err(_) => u64::MAX,
        };
        result.map_err(|e: io::Error| {
            io::Error::new(e.kind(), format!("{}: {e}", self.journal.display()))
        })
    }

    fn replace_snapshot(&mut self, bytes: &[u8]) -> io::Result<()> {
        replace_file(&self.snapshot, bytes)
    }

    fn name(&self) -> String {
        self.snapshot.display().to_string()
    }

    fn read_decisions(&mut self) -> io::Result<Contents> {
        read_optional(&decisions_file(&self.snapshot))
    }

    fn replace_decisions(&mut self, bytes: &[u8]) -> io::Result<()> {
        replace_file(&decisions_file(&self.snapshot), bytes)
    }
}

/// Replaces `path` atomically: a temporary file, written and flushed, renamed over it.
fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = path.with_extension(format!("tmp-{}", std::process::id()));
    let written = (|| {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        rename_retrying(&temp, path)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// Reads the decisions file of a pair. A missing or damaged file reads as nothing
/// waiting; a newer format is an error.
pub(crate) fn read_decisions(disk: &mut impl Disk) -> io::Result<Decisions> {
    match disk.read_decisions()? {
        None => Ok(Decisions::default()),
        Some(bytes) => match Decisions::decode(&bytes) {
            Ok(found) => Ok(found.unwrap_or_default()),
            Err(n) => Err(newer(disk, "decisions file", n)),
        },
    }
}

/// What [`StateStore::open`] found.
#[derive(Debug, Default)]
pub(crate) struct Loaded {
    /// `None`: no agreed state (first sync).
    pub saved: Option<Saved>,
    /// Interrupted lots, to recover in the next full round ([`journal::recover`]).
    pub open: Vec<OpenLot>,
    /// What was ignored, for the trace.
    pub note: Option<String>,
}

/// The snapshot and journal of one pair (ADR 0016): the agreed state is the snapshot plus
/// the journal's records. Only the pair's owner (see [`crate::lock`]) uses it.
#[derive(Debug, Clone)]
pub(crate) struct StateStore<D> {
    disk: D,
    /// Sequence number of the next record (the next lot id, for an intent).
    next_seq: u64,
    /// Where the next record goes; 0: the journal must be started (header first).
    end: u64,
    /// Just past the last record whose number counts (see `journal::Decoded::raw_end`):
    /// a journal started again without a snapshot goes on from there, so that a write
    /// cut by a crash never takes away a number already handed out.
    raw_end: u64,
    /// Size of the snapshot on disk.
    snapshot_len: u64,
    /// The files do not describe the state in memory (a write failed, or the files are
    /// someone else's), or the next number does not follow the last record read (numbers
    /// were skipped so as never to reuse one, which a record appended there would read as
    /// a gap): the next write starts again from a snapshot.
    rebase: bool,
    /// Lots without a commit in the journal. A snapshot cannot hold them, so the journal
    /// is not compacted while there are any (a full round recovers and closes them).
    open: Vec<u64>,
    /// The journal is compacted into a new snapshot when a commit would make it larger
    /// than this, or than the snapshot.
    pub compact_at: u64,
}

/// Records the controller buffers before writing them in one append.
pub(crate) const PROGRESS_BATCH: usize = 512;

fn newer(disk: &impl Disk, what: &str, n: Newer) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the agreed state {} has a {what} written by a newer Jumelle (format {}, this one \
             reads up to {}); update jumelle, or run with --reset-state to start over (that \
             sync copies what each side lacks and deletes nothing)",
            disk.name(),
            n.version,
            n.supported
        ),
    )
}

impl<D: Disk> StateStore<D> {
    /// Reads the pair's state. A newer format is an error; anything damaged is ignored
    /// as described in [`crate::state`] and [`crate::journal`].
    pub(crate) fn open(mut disk: D) -> io::Result<(Self, Loaded)> {
        let (snapshot, journal) = disk.read()?;
        let base = match &snapshot {
            Some(bytes) => decode_snapshot(bytes).map_err(|n| newer(&disk, "snapshot", n))?,
            None => None,
        };
        let base_seq = base.as_ref().map_or(0, |(_, seq)| *seq);
        let decoded = match &journal {
            Some(bytes) => {
                journal::decode(bytes, base_seq).map_err(|n| newer(&disk, "journal", n))?
            }
            None => journal::Decoded::default(),
        };
        let mut note = decoded.stop.as_ref().map(|stop| match stop {
            Stop::Header => "journal: not a journal; ignored".to_owned(),
            Stop::Torn => "journal: incomplete last record ignored".to_owned(),
            Stop::Checksum => "journal: damaged record; it and what follows ignored".to_owned(),
            Stop::Gap { expected, found } => {
                format!("journal: record {found} where {expected} was expected; ignored from there")
            }
            Stop::Malformed => "journal: unreadable record; it and what follows ignored".to_owned(),
        });
        let snapshot_len = snapshot.as_ref().map_or(0, |b| b.len() as u64);
        let last_read = decoded.records.last().map_or(base_seq, |(seq, _)| *seq);
        let mut store = Self {
            disk,
            next_seq: base_seq.max(decoded.last_seq) + 1,
            end: decoded.end,
            raw_end: decoded.raw_end,
            snapshot_len,
            rebase: false,
            open: Vec::new(),
            compact_at: 1 << 20,
        };
        let Some((saved, _)) = base else {
            if snapshot.is_some() {
                note = Some("snapshot damaged or foreign: no agreed state".to_owned());
            }
            // Records apply to a snapshot: without one, what the journal holds is
            // ignored, and new records go after it (they keep its numbers counted).
            store.end = store.raw_end;
            return Ok((
                store,
                Loaded {
                    note,
                    ..Loaded::default()
                },
            ));
        };
        // Numbers skipped after the records read (see `journal::Decoded::last_seq`): the
        // next record cannot follow them.
        store.rebase = store.next_seq != last_read.saturating_add(1);
        let (windows_id, wsl_id) = (saved.windows_id, saved.wsl_id);
        let replayed = journal::replay(Some(saved.agreed), decoded.records);
        store.open = replayed.open.iter().map(|l| l.lot).collect();
        let loaded = Loaded {
            saved: replayed.agreed.map(|agreed| Saved {
                agreed,
                windows_id,
                wsl_id,
            }),
            open: replayed.open,
            note,
        };
        Ok((store, loaded))
    }

    /// Opens the pair's files without using their state (`--reset-state`, or a state
    /// folder that changed mid-session; a newer format is not an error here). The next
    /// write starts again from the state in memory: a first-sync intent (which forgets the
    /// state when replayed) appended after the records already there, so that the files
    /// keep describing the old state until it is written; or a snapshot.
    pub(crate) fn open_fresh(disk: D) -> io::Result<Self> {
        Self::fresh(disk, false)
    }

    /// Opens the pair's files in a state folder that a running session switches to (see
    /// `Session::set_options`): like [`open_fresh`](Self::open_fresh), the next write
    /// starts again from the state in memory, but a snapshot, journal or decisions file
    /// written by a newer Jumelle is refused instead of being replaced. Only
    /// `--reset-state`, asked for explicitly, may overwrite a newer state.
    pub(crate) fn open_moved(disk: D) -> io::Result<Self> {
        Self::fresh(disk, true)
    }

    fn fresh(mut disk: D, refuse_newer: bool) -> io::Result<Self> {
        let (snapshot, journal) = disk.read()?;
        if refuse_newer {
            if let Some(bytes) = &snapshot {
                decode_snapshot(bytes).map_err(|n| newer(&disk, "snapshot", n))?;
            }
            if let Some(bytes) = &journal {
                journal::decode(bytes, 0).map_err(|n| newer(&disk, "journal", n))?;
            }
            read_decisions(&mut disk)?;
        }
        let base_seq = snapshot
            .as_deref()
            .and_then(|b| decode_snapshot(b).ok().flatten())
            .map_or(0, |(_, seq)| seq);
        let decoded = journal
            .as_deref()
            .and_then(|b| journal::decode(b, base_seq).ok())
            .unwrap_or_default();
        Ok(Self {
            disk,
            next_seq: base_seq.max(decoded.last_seq) + 1,
            end: decoded.end,
            raw_end: decoded.raw_end,
            snapshot_len: snapshot.map_or(0, |b| b.len() as u64),
            rebase: true,
            open: Vec::new(),
            compact_at: 1 << 20,
        })
    }

    /// Sequence number of the next record: every lot id seen so far is below it.
    #[cfg(test)]
    pub(crate) fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// The next write starts again from a snapshot (which drops open lots).
    #[cfg(test)]
    pub(crate) fn rebase_pending(&self) -> bool {
        self.rebase
    }

    /// Makes the next sequence number at least `seq` (never lower: a lot id is never
    /// reused).
    pub(crate) fn raise_next_seq(&mut self, seq: u64) {
        let seq = seq.min(journal::MAX_SEQ + 1);
        if seq > self.next_seq {
            self.next_seq = seq;
            // Records appended after the last one would read as a gap.
            self.rebase = true;
        }
    }

    /// Reads what waits for the user (see [`read_decisions`]), and keeps every lot id it
    /// names below the next sequence number, even if the journal lost the records that
    /// numbered them. With `has_state` false (no agreed state: a first sync, a reset or
    /// a damaged snapshot), nothing it held or froze applies any more: only its lot
    /// numbering is kept. Also returns whether the file must be rewritten.
    pub(crate) fn load_decisions(&mut self, has_state: bool) -> io::Result<(Decisions, bool)> {
        let found = match read_decisions(&mut self.disk) {
            Ok(found) => found,
            // Starting over (like `open_fresh`): a newer file is replaced, not misread.
            Err(_) if !has_state => return Ok((Decisions::default(), true)),
            Err(e) => return Err(e),
        };
        self.raise_next_seq(found.last_lot.saturating_add(1));
        if has_state {
            return Ok((found, false));
        }
        let kept = Decisions {
            last_lot: found.last_lot,
            ..Decisions::default()
        };
        let dirty = kept != found;
        Ok((kept, dirty))
    }

    /// Replaces what waits for the user.
    pub(crate) fn save_decisions(&mut self, decisions: &Decisions) -> io::Result<()> {
        self.disk.replace_decisions(&decisions.encode())
    }

    #[cfg(test)]
    pub(crate) fn disk_mut(&mut self) -> &mut D {
        &mut self.disk
    }

    #[cfg(test)]
    pub(crate) fn into_disk(self) -> D {
        self.disk
    }

    /// Appends `records` (encoded) at the end of the journal, starting it if needed.
    fn append(&mut self, records: &[Record], sync: bool) -> io::Result<u64> {
        let first_seq = self.next_seq;
        let (offset, mut bytes) = if self.end == 0 {
            (0, HEADER.to_vec())
        } else {
            (self.end, Vec::new())
        };
        for (i, record) in records.iter().enumerate() {
            bytes.extend_from_slice(&journal::encode(first_seq + i as u64, record));
        }
        match self.disk.write_journal(offset, &bytes, sync) {
            Ok(()) => {
                self.end = offset + bytes.len() as u64;
                self.raw_end = self.end;
                self.next_seq += records.len() as u64;
                Ok(first_seq)
            }
            Err(e) => {
                self.rebase = true;
                Err(e)
            }
        }
    }

    /// Writes and flushes the intent of a round, before any of its actions. `base` is the
    /// state the round started from (`None`: a first sync). `now` are targets already true
    /// (no action needed), recorded in the same write. Returns the lot id.
    pub(crate) fn begin(
        &mut self,
        base: Option<&Saved>,
        intent: &Intent,
        now: &[Change],
    ) -> io::Result<u64> {
        if self.rebase {
            match base {
                Some(saved) => self.compact(saved)?,
                // Appended after every counted record: replayed, it forgets the state.
                None => self.end = self.raw_end,
            }
        }
        // A first-sync intent needs no snapshot: replayed, it forgets the state.
        self.rebase = false;
        let lot = self.next_seq;
        let mut records = vec![Record::Intent(intent.clone())];
        if !now.is_empty() && base.is_some() {
            records.push(Record::Progress {
                lot,
                entries: now.to_vec(),
            });
        }
        let lot = self.append(&records, true)?;
        if intent.first {
            self.open.clear();
        } else {
            self.open.push(lot);
        }
        Ok(lot)
    }

    /// Records entries that became true during lot `lot` (not flushed: losing them only
    /// leaves the next round less informed).
    pub(crate) fn progress(&mut self, lot: u64, entries: &[Change]) -> io::Result<()> {
        if entries.is_empty() || self.rebase {
            return Ok(());
        }
        self.append(
            &[Record::Progress {
                lot,
                entries: entries.to_vec(),
            }],
            false,
        )
        .map(drop)
    }

    /// Ends a round: `entries` are what it settled, `next` the resulting state. Closes lot
    /// `lot` (if the round wrote an intent) and the open lots up to `closes`. Compacts
    /// into a new snapshot after a first sync, after a failed write, or when the journal
    /// grows past [`compact_at`](Self::compact_at) and the snapshot's size while no lot
    /// is open.
    pub(crate) fn commit(
        &mut self,
        first: bool,
        lot: Option<u64>,
        closes: u64,
        entries: &[Change],
        next: &Saved,
    ) -> io::Result<()> {
        if !first && !self.rebase && entries.is_empty() && lot.is_none() && closes == 0 {
            return Ok(());
        }
        let open: Vec<u64> = (self.open.iter().copied())
            .filter(|&l| Some(l) != lot && l > closes)
            .collect();
        let size = self.end + journal::COMMIT_OVERHEAD + journal::entries_len(entries);
        if first
            || self.rebase
            || (open.is_empty() && size > self.compact_at.max(self.snapshot_len))
        {
            return self.compact(next);
        }
        let record = Record::Commit {
            lot: lot.unwrap_or(0),
            closes,
            entries: entries.to_vec(),
        };
        self.append(&[record], false)?;
        self.open = open;
        Ok(())
    }

    /// Writes `saved` as the new snapshot (including every record so far), then empties
    /// the journal. A crash in between leaves records the snapshot includes: skipped.
    fn compact(&mut self, saved: &Saved) -> io::Result<()> {
        let seq = self.next_seq - 1;
        let bytes = encode_snapshot(saved, seq);
        if let Err(e) = self.disk.replace_snapshot(&bytes) {
            self.rebase = true;
            return Err(e);
        }
        self.snapshot_len = bytes.len() as u64;
        self.rebase = false;
        self.open.clear();
        // Not flushed: if the old records survive a crash, the snapshot includes them.
        match self.disk.write_journal(0, HEADER, false) {
            Ok(()) => self.end = HEADER.len() as u64,
            // The old records stay where they are, already in the snapshot.
            Err(_) => self.end = 0,
        }
        self.raw_end = self.end;
        Ok(())
    }
}

/// Renames `from` over `to`. On Windows a rename over a file that another process has
/// open (an antivirus scanning the state just written) fails for a moment: retry briefly.
fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    let mut attempt = 0;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && attempt < 20 => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            r => return r,
        }
    }
}

/// An in-memory [`Disk`] for tests and the simulation, with crash injection: after
/// `crash_in` more operations, the next one fails as a crash would leave it (a journal
/// write cut after a seeded number of bytes, a snapshot left as it was).
#[cfg(test)]
#[derive(Debug, Clone, Default)]
pub(crate) struct MemDisk {
    pub snapshot: Option<Vec<u8>>,
    pub journal: Option<Vec<u8>>,
    pub decisions: Option<Vec<u8>>,
    /// Operations left before the crash; `None`: no crash.
    pub crash_in: Option<usize>,
    /// Chooses how many bytes a cut write leaves.
    pub tear: u64,
    /// Every write, and the flushed ones.
    pub writes: usize,
    pub syncs: usize,
}

#[cfg(test)]
impl MemDisk {
    /// True if this operation is the crash.
    pub(crate) fn tick(&mut self) -> bool {
        match &mut self.crash_in {
            Some(0) => {
                self.crash_in = None;
                true
            }
            Some(n) => {
                *n -= 1;
                false
            }
            None => false,
        }
    }
}

#[cfg(test)]
pub(crate) fn crashed() -> io::Error {
    io::Error::other("simulated crash")
}

#[cfg(test)]
impl Disk for MemDisk {
    fn read(&mut self) -> io::Result<(Contents, Contents)> {
        Ok((self.snapshot.clone(), self.journal.clone()))
    }

    fn write_journal(&mut self, offset: u64, bytes: &[u8], sync: bool) -> io::Result<()> {
        let crash = self.tick();
        let journal = self.journal.get_or_insert_with(Vec::new);
        journal.resize(offset as usize, 0);
        if crash {
            self.tear = self.tear.wrapping_mul(6364136223846793005).wrapping_add(1);
            let kept = (self.tear >> 33) as usize % (bytes.len() + 1);
            journal.extend_from_slice(&bytes[..kept]);
            return Err(crashed());
        }
        journal.extend_from_slice(bytes);
        self.writes += 1;
        self.syncs += usize::from(sync);
        Ok(())
    }

    fn replace_snapshot(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.tick() {
            return Err(crashed());
        }
        self.snapshot = Some(bytes.to_vec());
        self.writes += 1;
        self.syncs += 1;
        Ok(())
    }

    fn name(&self) -> String {
        "memory".to_owned()
    }

    fn read_decisions(&mut self) -> io::Result<Contents> {
        Ok(self.decisions.clone())
    }

    fn replace_decisions(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.tick() {
            return Err(crashed());
        }
        self.decisions = Some(bytes.to_vec());
        self.writes += 1;
        self.syncs += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{Summary, VERSION};
    use crate::reconcile::Entry;

    fn v(n: u8) -> Version {
        Version {
            len: u64::from(n) * 1000,
            hash: [n; 32],
        }
    }

    fn sample() -> Saved {
        Saved {
            agreed: Agreed {
                files: [
                    ("a.txt".to_owned(), v(1)),
                    ("dir/é 文件".to_owned(), v(2)),
                    ("dir/sub/x".to_owned(), v(3)),
                ]
                .into_iter()
                .collect(),
                dirs: ["dir", "dir/sub", "empty"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            },
            windows_id: [0xaa; 16],
            wsl_id: [0x55; 16],
        }
    }

    /// The format Jumelle 0.3 wrote (format 1), byte for byte.
    fn encode_v1(saved: &Saved) -> Vec<u8> {
        let mut out = b"JUMLST\x00\x01".to_vec();
        out.extend_from_slice(&saved.windows_id);
        out.extend_from_slice(&saved.wsl_id);
        out.extend_from_slice(&(saved.agreed.files.len() as u64).to_le_bytes());
        for (path, v) in &saved.agreed.files {
            put_path(&mut out, path);
            out.extend_from_slice(&v.len.to_le_bytes());
            out.extend_from_slice(&v.hash);
        }
        out.extend_from_slice(&(saved.agreed.dirs.len() as u64).to_le_bytes());
        for path in &saved.agreed.dirs {
            put_path(&mut out, path);
        }
        let checksum = *blake3::hash(&out).as_bytes();
        out.extend_from_slice(&checksum);
        out
    }

    fn file_store(path: &Path) -> io::Result<(StateStore<FileDisk>, Loaded)> {
        StateStore::open(FileDisk::new(path))
    }

    #[test]
    fn round_trips_through_files_and_replaces_the_old_snapshot() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = state_file(&tmp.path().join("state"), b"pair");
        let (mut store, loaded) = file_store(&path)?;
        assert_eq!(loaded.saved, None, "missing files: no state");
        let saved = sample();
        store.commit(true, None, 0, &[], &saved)?;
        drop(store);
        let (mut store, loaded) = file_store(&path)?;
        assert_eq!(loaded.saved, Some(saved.clone()));
        let empty = Saved {
            agreed: Agreed::default(),
            ..saved.clone()
        };
        store.commit(true, None, 0, &[], &empty)?;
        assert_eq!(file_store(&path)?.1.saved, Some(empty));
        let mut names: Vec<_> = std::fs::read_dir(path.parent().unwrap())?
            .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<_>>()?;
        names.sort();
        assert_eq!(names.len(), 2, "no temporary file left: {names:?}");
        assert!(names[0].ends_with(".journal") && names[1].ends_with(".state"));
        Ok(())
    }

    #[test]
    fn a_round_is_journaled_and_read_back() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = state_file(tmp.path(), b"pair");
        let (mut store, _) = file_store(&path)?;
        let saved = sample();
        store.commit(true, None, 0, &[], &saved)?;
        let snapshot = std::fs::read(&path)?;
        let targets = vec![
            ("a.txt".to_owned(), Some(Entry::File(v(9)))),
            ("new".to_owned(), Some(Entry::Dir)),
            ("dir/sub/x".to_owned(), None),
        ];
        let intent = Intent {
            targets: targets.clone(),
            summary: Summary::default(),
            ..Intent::default()
        };
        let lot = store.begin(Some(&saved), &intent, &targets[1..2])?;
        store.progress(lot, &targets[..1])?;
        // Interrupted here: the lot is open, its progress counts.
        let (_, loaded) = file_store(&path)?;
        let mut expected = saved.clone();
        journal::apply(&mut expected.agreed, &targets[..2]);
        assert_eq!(loaded.saved, Some(expected.clone()));
        assert_eq!(loaded.open.len(), 1);
        assert_eq!(
            (loaded.open[0].lot, &loaded.open[0].targets),
            (lot, &targets)
        );

        journal::apply(&mut expected.agreed, &targets[2..]);
        store.commit(false, Some(lot), 0, &targets, &expected)?;
        let (_, loaded) = file_store(&path)?;
        assert_eq!(loaded.saved, Some(expected));
        assert!(loaded.open.is_empty());
        assert_eq!(std::fs::read(&path)?, snapshot, "no compaction yet");
        Ok(())
    }

    #[test]
    fn a_0_3_state_loads_and_is_upgraded_at_compaction() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = state_file(tmp.path(), b"pair");
        std::fs::write(&path, encode_v1(&sample()))?;
        assert_eq!(
            decode_snapshot(&encode_v1(&sample())),
            Ok(Some((sample(), 0)))
        );
        let (mut store, loaded) = file_store(&path)?;
        assert_eq!(loaded.saved, Some(sample()));
        // Journaled on top of the 0.3 snapshot...
        let entry = [("z".to_owned(), Some(Entry::Dir))];
        let mut next = sample();
        journal::apply(&mut next.agreed, &entry);
        store.commit(false, None, 0, &entry, &next)?;
        assert_eq!(std::fs::read(&path)?[7], 1, "still the 0.3 file");
        assert_eq!(file_store(&path)?.1.saved, Some(next.clone()));
        // ...until the journal outgrows the snapshot and a compaction writes format 2.
        store.compact_at = 0;
        let mut commits = 1;
        while std::fs::read(&path)?[7] == 1 {
            store.commit(false, None, 0, &entry, &next)?;
            commits += 1;
            assert!(commits < 100, "never compacted");
        }
        let bytes = std::fs::read(&path)?;
        assert_eq!(bytes[7], SNAPSHOT_VERSION);
        assert_eq!(
            decode_snapshot(&bytes),
            Ok(Some((next.clone(), commits - 1)))
        );
        assert_eq!(std::fs::read(journal_file(&path))?, HEADER);
        assert_eq!(file_store(&path)?.1.saved, Some(next));
        Ok(())
    }

    #[test]
    fn a_newer_format_is_refused_with_a_clear_error() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = state_file(tmp.path(), b"pair");
        let mut bytes = encode_snapshot(&sample(), 0);
        bytes[7] = SNAPSHOT_VERSION + 1;
        std::fs::write(&path, &bytes)?;
        let err = file_store(&path).expect_err("refused");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let text = err.to_string();
        assert!(
            text.contains("newer Jumelle") && text.contains("--reset-state"),
            "{text}"
        );
        // Even with a broken checksum: a newer format may put it elsewhere.
        bytes.truncate(40);
        std::fs::write(&path, &bytes)?;
        assert!(file_store(&path).is_err());
        // A newer journal next to a readable snapshot.
        std::fs::write(&path, encode_snapshot(&sample(), 0))?;
        let mut header = HEADER.to_vec();
        header[7] = VERSION + 1;
        std::fs::write(journal_file(&path), header)?;
        let err = file_store(&path).expect_err("refused");
        assert!(
            err.to_string().contains("journal written by a newer"),
            "{err}"
        );
        // A session moved to this folder refuses it too, for each of the three files.
        assert!(StateStore::open_moved(FileDisk::new(&path)).is_err());
        let journal = std::fs::read(journal_file(&path))?;
        std::fs::write(journal_file(&path), HEADER)?;
        let mut snapshot = encode_snapshot(&sample(), 0);
        snapshot[7] = SNAPSHOT_VERSION + 1;
        std::fs::write(&path, &snapshot)?;
        assert!(StateStore::open_moved(FileDisk::new(&path)).is_err());
        std::fs::write(&path, encode_snapshot(&sample(), 0))?;
        assert!(StateStore::open_moved(FileDisk::new(&path)).is_ok());
        let mut decisions = Decisions::default().encode();
        decisions[7] = crate::decisions::VERSION + 1;
        std::fs::write(decisions_file(&path), &decisions)?;
        let err = StateStore::open_moved(FileDisk::new(&path)).expect_err("refused");
        assert!(err.to_string().contains("decisions file"), "{err}");
        std::fs::write(journal_file(&path), journal)?;
        // --reset-state starts over without reading them.
        let mut store = StateStore::open_fresh(FileDisk::new(&path))?;
        store.commit(true, None, 0, &[], &sample())?;
        assert_eq!(file_store(&path)?.1.saved, Some(sample()));
        Ok(())
    }

    #[test]
    fn every_truncation_and_byte_flip_of_a_snapshot_reads_as_no_state() {
        for bytes in [encode_snapshot(&sample(), 7), encode_v1(&sample())] {
            assert!(decode_snapshot(&bytes).unwrap().is_some());
            for len in 0..bytes.len() {
                assert_eq!(Saved::decode(&bytes[..len]), None, "truncated to {len}");
            }
            for i in 0..bytes.len() {
                let mut damaged = bytes.clone();
                damaged[i] ^= 0x01;
                assert_eq!(Saved::decode(&damaged), None, "byte {i} flipped");
            }
            let mut longer = bytes.clone();
            longer.push(0);
            assert_eq!(Saved::decode(&longer), None);
        }
    }

    #[test]
    fn hostile_snapshot_contents_with_a_valid_checksum_are_refused() {
        let seal = |mut body: Vec<u8>| {
            let checksum = *blake3::hash(&body).as_bytes();
            body.extend_from_slice(&checksum);
            body
        };
        let header = || {
            let mut b = SNAPSHOT_PREFIX.to_vec();
            b.push(SNAPSHOT_VERSION);
            b.extend_from_slice(&0u64.to_le_bytes());
            b.extend_from_slice(&[1; 32]);
            b
        };
        // A count far larger than the data.
        let mut huge = header();
        huge.extend_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(Saved::decode(&seal(huge)), None);
        // A path that escapes the tree, then a protected one.
        for bad in ["../outside", ".git/config", ".jumelle/id", "a//b"] {
            let mut b = header();
            b.extend_from_slice(&1u64.to_le_bytes());
            put_path(&mut b, bad);
            b.extend_from_slice(&[0; 40]);
            b.extend_from_slice(&0u64.to_le_bytes());
            assert_eq!(Saved::decode(&seal(b)), None, "{bad}");
        }
        // The same path as a file and as a folder.
        let mut both = header();
        both.extend_from_slice(&1u64.to_le_bytes());
        put_path(&mut both, "x");
        both.extend_from_slice(&[0; 40]);
        both.extend_from_slice(&1u64.to_le_bytes());
        put_path(&mut both, "x");
        assert_eq!(Saved::decode(&seal(both)), None);
        // An older, unknown format version.
        let mut other = encode_snapshot(&sample(), 0);
        other.truncate(other.len() - 32);
        other[7] = 0;
        assert_eq!(decode_snapshot(&seal(other)), Ok(None));
    }

    #[test]
    fn pairs_have_distinct_files() {
        let dir = Path::new("state");
        let a = state_file(dir, &pair_key(&[b"C:\\x", b"~/a", b"Ubuntu"]));
        let b = state_file(dir, &pair_key(&[b"C:\\x", b"~/a", b"Debian"]));
        let c = state_file(dir, &pair_key(&[b"C:\\x~/a", b"", b"Ubuntu"]));
        assert_ne!(a, b);
        assert_ne!(a, c);
        assert_eq!(
            a,
            state_file(dir, &pair_key(&[b"C:\\x", b"~/a", b"Ubuntu"]))
        );
        assert_eq!(journal_file(&a).extension().unwrap(), "journal");
    }

    fn reopen(disk: &MemDisk) -> (StateStore<MemDisk>, Loaded) {
        let mut disk = disk.clone();
        disk.crash_in = None;
        StateStore::open(disk).expect("readable")
    }

    fn intent(targets: &[Change]) -> Intent {
        Intent {
            targets: targets.to_vec(),
            ..Intent::default()
        }
    }

    #[test]
    fn a_torn_record_is_ignored_then_overwritten() {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let t = [("t".to_owned(), Some(Entry::Dir))];
        let lot = store.begin(Some(&sample()), &intent(&t), &[]).unwrap();
        // The progress write is cut by a crash at every possible length.
        for tear in 0..40 {
            let mut s = store.clone();
            s.disk_mut().crash_in = Some(0);
            s.disk_mut().tear = tear;
            assert!(s.progress(lot, &t).is_err());
            let (mut again, loaded) = reopen(&s.into_disk());
            assert_eq!(loaded.saved, Some(sample()));
            assert_eq!(loaded.open.len(), 1);
            // The next session's records replace the torn bytes.
            let mut next = sample();
            journal::apply(&mut next.agreed, &t);
            again.commit(false, None, lot, &t, &next).unwrap();
            let (_, loaded) = reopen(&again.into_disk());
            assert_eq!(loaded.saved, Some(next));
            assert!(loaded.open.is_empty());
        }
    }

    #[test]
    fn a_crash_inside_a_compaction_keeps_a_consistent_state() {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let t = [("t".to_owned(), Some(Entry::Dir))];
        let mut next = sample();
        journal::apply(&mut next.agreed, &t);
        store.commit(false, None, 0, &t, &next).unwrap();
        store.compact_at = 0;
        let u = [("u".to_owned(), None), ("a.txt".to_owned(), None)];
        let mut last = next.clone();
        journal::apply(&mut last.agreed, &u);
        for crash_in in 0..2 {
            let mut s = store.clone();
            s.disk_mut().crash_in = Some(crash_in);
            let result = s.commit(false, None, 0, &u, &last);
            let (_, loaded) = reopen(s.disk_mut());
            match crash_in {
                // Before the rename: the old snapshot and journal.
                0 => {
                    assert!(result.is_err());
                    assert_eq!(loaded.saved, Some(next.clone()));
                }
                // After the rename, before the journal is emptied: its records are
                // already in the new snapshot.
                _ => {
                    assert!(result.is_ok());
                    assert_eq!(loaded.saved, Some(last.clone()));
                }
            }
        }
    }

    #[test]
    fn an_interrupted_reset_starts_over_from_no_state() {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        for _ in 0..3 {
            store
                .commit(false, None, 0, &[("t".into(), None)], &sample())
                .unwrap();
        }
        let mut fresh = StateStore::open_fresh(store.into_disk()).unwrap();
        let first = Intent {
            first: true,
            ..Intent::default()
        };
        fresh.begin(None, &first, &[]).unwrap();
        let (_, loaded) = reopen(fresh.disk_mut());
        assert_eq!(loaded.saved, None);
        // A rebased store with a state writes a snapshot before its intent.
        let mut moved = StateStore::open_fresh(MemDisk::default()).unwrap();
        moved.begin(Some(&sample()), &intent(&[]), &[]).unwrap();
        let (_, loaded) = reopen(moved.disk_mut());
        assert_eq!(loaded.saved, Some(sample()));
        assert_eq!(loaded.open.len(), 1);
    }

    /// A store with a snapshot and lots 2..=5 in its journal (each committed).
    fn journaled() -> (StateStore<MemDisk>, Vec<u64>) {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let t = [("t".to_owned(), Some(Entry::Dir))];
        let mut lots = Vec::new();
        for _ in 0..2 {
            let lot = store.begin(Some(&sample()), &intent(&t), &[]).unwrap();
            store.commit(false, Some(lot), 0, &[], &sample()).unwrap();
            lots.push(lot);
        }
        (store, lots)
    }

    #[test]
    fn lot_ids_are_never_reused_after_a_damaged_record() {
        let (store, lots) = journaled();
        let disk = store.into_disk();
        let journal = disk.journal.clone().unwrap();
        // Damage the first record's body: the records after it are walked, not lost.
        let mut damaged = disk.clone();
        damaged.journal.as_mut().unwrap()[HEADER.len() + 40] ^= 1;
        let (mut again, loaded) = reopen(&damaged);
        assert!(loaded.note.is_some());
        let last = *lots.last().unwrap();
        assert!(
            again.next_seq() > last + 1,
            "{} after {last}",
            again.next_seq()
        );
        // The skipped numbers are written down in a snapshot before anything else, so
        // that the next records read back.
        let lot = again.begin(Some(&sample()), &intent(&[]), &[]).unwrap();
        assert!(lot > last + 1);
        let t = [("u".to_owned(), None)];
        again.commit(false, Some(lot), 0, &t, &sample()).unwrap();
        let (third, loaded) = reopen(&again.into_disk());
        assert_eq!(loaded.saved, Some(sample()));
        assert!(loaded.open.is_empty());
        assert!(third.next_seq() > lot);
        assert_ne!(journal, damaged.journal.unwrap());
    }

    #[test]
    fn a_journal_started_again_without_a_snapshot_keeps_its_numbers() {
        // A first sync's intent, then a crash: no snapshot yet.
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        let first = Intent {
            first: true,
            ..Intent::default()
        };
        assert_eq!(store.begin(None, &first, &[]).unwrap(), 1);
        // The next session's intent is cut by a crash at every length: lot 1 is never
        // handed out again.
        for tear in 0..60 {
            let (mut next, loaded) = reopen(store.disk_mut());
            assert_eq!(loaded.saved, None);
            next.disk_mut().crash_in = Some(0);
            next.disk_mut().tear = tear;
            assert!(next.begin(None, &first, &[]).is_err());
            let (mut third, _) = reopen(next.disk_mut());
            assert!(third.begin(None, &first, &[]).unwrap() > 1, "tear {tear}");
        }
    }

    #[test]
    fn a_snapshot_numbered_out_of_range_is_damage() {
        for seq in [journal::MAX_SEQ + 1, u64::MAX] {
            let disk = MemDisk {
                snapshot: Some(encode_snapshot(&sample(), seq)),
                ..MemDisk::default()
            };
            let (mut store, loaded) = reopen(&disk);
            assert_eq!(loaded.saved, None);
            assert!(loaded.note.is_some());
            store.begin(None, &Intent::default(), &[]).unwrap();
        }
        // The largest number accepted still leaves room for the next one.
        let disk = MemDisk {
            snapshot: Some(encode_snapshot(&sample(), journal::MAX_SEQ)),
            ..MemDisk::default()
        };
        let (store, loaded) = reopen(&disk);
        assert_eq!(loaded.saved, Some(sample()));
        assert_eq!(store.next_seq(), journal::MAX_SEQ + 1);
    }

    #[test]
    fn held_lot_ids_stay_below_the_next_number_when_the_journal_lost_them() {
        let (mut store, lots) = journaled();
        let decisions = Decisions {
            last_lot: 40,
            ..Decisions::default()
        };
        store.save_decisions(&decisions).unwrap();
        // The journal is lost (an outside truncation): the decisions file still knows.
        let mut disk = store.into_disk();
        disk.journal = Some(HEADER.to_vec());
        let (mut again, loaded) = reopen(&disk);
        assert_eq!(loaded.saved, Some(sample()));
        assert!(again.next_seq() <= *lots.last().unwrap());
        let (found, dirty) = again.load_decisions(true).unwrap();
        assert_eq!((found, dirty), (decisions.clone(), false));
        assert_eq!(again.next_seq(), 41);
        let lot = again.begin(Some(&sample()), &intent(&[]), &[]).unwrap();
        assert_eq!(lot, 41);
        again.commit(false, Some(lot), 0, &[], &sample()).unwrap();
        let (mut third, loaded) = reopen(&again.into_disk());
        assert_eq!(loaded.saved, Some(sample()));
        assert!(third.next_seq() > 41);
        // Without agreed state, only the numbering is kept.
        let (kept, _) = third.load_decisions(false).unwrap();
        assert_eq!(kept.last_lot, 40);
    }
}
