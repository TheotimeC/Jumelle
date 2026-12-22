//! The agreed state saved between sessions (ADR 0011, ADR 0016): what both folders held
//! after the last completed round, and the tree identity of each folder.
//!
//! Two files per folder pair, in a folder of the controller's own (never inside a synced
//! tree: the WSL side is untrusted and could otherwise forge the state to make Windows
//! delete files), named after a hash of the pair's identity ([`pair_key`]):
//!
//! * `<key>.state`, the **snapshot** (format 3):
//!
//!   ```text
//!   "JUMLST\0" | version u8 (3) | u64 last journal sequence it includes
//!   | windows id (16) | wsl id (16)
//!   | u64 files | per file: u32 path length, path, u64 length, hash (32)
//!   | u64 dirs  | per folder: u32 path length, path
//!   | u64 open lots | per lot: u64 lot id, 10 × u32 action counts, entries (as in the
//!     journal's intent)
//!   | BLAKE3 of everything above (32)
//!   ```
//!
//!   The open lots are the interrupted rounds not recovered yet: a compaction keeps them
//!   until a full round recovers them (ADR 0016, review fixes). Format 2 (unreleased
//!   builds after 0.3) is the same without open lots; format 1 (Jumelle 0.3) also without
//!   the sequence number, read as a snapshot that includes no journal record. Both are
//!   replaced by format 3 at the first write (no `--reset-state` needed), so that a
//!   journal only ever belongs to a snapshot no older Jumelle can write. A snapshot is
//!   written to a temporary file, flushed to disk, then renamed over the old one.
//! * `<key>.journal`, the append-only **journal** and intent log of [`crate::journal`].
//!   Its header names the checksum of the snapshot it belongs to; a journal that names
//!   another snapshot (a compaction interrupted between the two files, or an older
//!   Jumelle that rewrote the snapshot and left the journal) is ignored: the snapshot
//!   alone is an older agreed state, which is safe, and the next write starts again from
//!   a snapshot. A journal of format 1 names no snapshot: it is replayed only on a
//!   snapshot of format 2 (which 0.3 cannot write), or if it holds nothing to replay.
//! * `<key>.decisions`, what waits for the user (held changes, frozen conflicts) as
//!   described in [`crate::decisions`]; replaced atomically when it changes (ADR 0017).
//!
//! A missing or damaged snapshot reads as "no agreed state" (its journal is then
//! ignored): the next round behaves like a first sync (union of both trees, nothing
//! deleted), which is always safe. A snapshot or journal written by a newer Jumelle is
//! refused with an error instead of being misread or replaced.

use crate::{
    decisions::Decisions,
    journal::{
        self, Change, Cursor, Intent, Newer, OpenLot, Record, Stop, Summary, put_entries, put_path,
    },
    reconcile::Agreed,
    tree::Version,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{self, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// A tree identity: 16 random bytes stored in `.jumelle/id` of each root.
pub(crate) type TreeId = [u8; 16];

/// Start of a snapshot: name, then the format version.
const SNAPSHOT_PREFIX: &[u8; 7] = b"JUMLST\x00";
/// The snapshot format this build writes, and the newest it reads.
pub(crate) const SNAPSHOT_VERSION: u8 = 3;
/// The format of the first journaled builds (no open lots), still read.
const SNAPSHOT_V2: u8 = 2;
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
        decode_snapshot(bytes).ok().flatten().map(|s| s.saved)
    }
}

/// What a snapshot holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    pub saved: Saved,
    /// The last journal sequence it includes (0 for format 1).
    pub seq: u64,
    /// The lots open when it was written, oldest first (none before format 3).
    pub open: Vec<OpenLot>,
    /// Its format.
    pub version: u8,
}

/// What names a snapshot in the header of its journal: its last 32 bytes, which are the
/// BLAKE3 of the rest in a readable snapshot (zeros for a missing or tiny file).
pub(crate) fn snapshot_id(bytes: Option<&[u8]>) -> [u8; 32] {
    bytes
        .and_then(|b| b.len().checked_sub(32).map(|at| &b[at..]))
        .and_then(|tail| <[u8; 32]>::try_from(tail).ok())
        .unwrap_or([0; 32])
}

/// Encodes a snapshot (format 3) that includes the journal up to `last_seq` and holds the
/// lots `open` (ids at most `last_seq`, increasing).
pub(crate) fn encode_snapshot(saved: &Saved, last_seq: u64, open: &[OpenLot]) -> Vec<u8> {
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
    out.extend_from_slice(&(open.len() as u64).to_le_bytes());
    for lot in open {
        out.extend_from_slice(&lot.lot.to_le_bytes());
        for n in lot.summary.fields() {
            out.extend_from_slice(&n.to_le_bytes());
        }
        put_entries(&mut out, &lot.targets);
    }
    let checksum = *blake3::hash(&out).as_bytes();
    out.extend_from_slice(&checksum);
    out
}

/// Reads a snapshot. `Ok(None)` if the bytes are damaged or not a snapshot; an error only
/// for a newer format version (checked before the checksum, which a newer format may
/// place elsewhere).
pub(crate) fn decode_snapshot(bytes: &[u8]) -> Result<Option<Snapshot>, Newer> {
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

fn decode_known(bytes: &[u8]) -> Option<Snapshot> {
    let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    if blake3::hash(body).as_bytes() != checksum {
        return None;
    }
    let mut r = Cursor(body);
    if r.take(7)? != SNAPSHOT_PREFIX {
        return None;
    }
    let version = r.u8()?;
    let last_seq = match version {
        SNAPSHOT_V1 => 0,
        SNAPSHOT_V2 | SNAPSHOT_VERSION => r.u64()?,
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
    let mut open = Vec::new();
    if version == SNAPSHOT_VERSION {
        let mut last = 0;
        for _ in 0..r.count()? {
            let lot = r.u64()?;
            // Lots are intents the snapshot includes, oldest first.
            if lot <= last || lot > last_seq {
                return None;
            }
            last = lot;
            let mut fields = [0u32; 10];
            for f in &mut fields {
                *f = u32::from_le_bytes(r.array()?);
            }
            open.push(OpenLot {
                lot,
                summary: Summary::from_fields(fields),
                targets: r.entries()?,
            });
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
    Some(Snapshot {
        saved,
        seq: last_seq,
        open,
        version,
    })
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
pub(crate) fn replace_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let temp = temp_file(path);
    let written = (|| {
        let mut file = File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        // Longer than for a status file: giving up here fails a whole round.
        rename_waiting(&temp, path, STATE_PATIENCE)
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written.map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

/// The temporary file [`replace_file`] writes before renaming it over `path`: the full
/// name plus `.tmp-<pid>`, so the snapshot (`<key>.state`) and the decisions file
/// (`<key>.decisions`) of a pair never share one.
fn temp_file(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".tmp-{}", std::process::id()));
    PathBuf::from(name)
}

/// How far above the numbers the journal and snapshot show the next lot id starts when
/// the decisions file is damaged (ADR 0021). The decisions file is what keeps held-lot
/// ids from being issued again when the journal loses records; if both lose them (the
/// journal's tail cut and the decisions file damaged, with no round recorded between),
/// only this gap does: a journal compacted past max(1 MiB, snapshot size) never holds
/// anywhere near 2^32 records since its snapshot.
pub(crate) const DAMAGED_DECISIONS_GAP: u64 = 1 << 32;

/// Reads the decisions file of a pair. A missing or damaged file reads as nothing
/// waiting, the second also as `true` (damaged); a newer format is an error.
pub(crate) fn read_decisions(disk: &mut impl Disk) -> io::Result<(Decisions, bool)> {
    match disk.read_decisions()? {
        None => Ok((Decisions::default(), false)),
        Some(bytes) => match Decisions::decode(&bytes) {
            Ok(Some(found)) => Ok((found, false)),
            Ok(None) => Ok((Decisions::default(), true)),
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
    /// What names that snapshot in a journal header (see [`snapshot_id`]): written in the
    /// header of every journal this store starts.
    snapshot_id: [u8; 32],
    /// The files do not describe the state in memory (a write failed, or the files are
    /// someone else's), or the next number does not follow the last record read (numbers
    /// were skipped so as never to reuse one, which a record appended there would read as
    /// a gap): the next write starts again from a snapshot.
    rebase: bool,
    /// The journal on disk does not name the snapshot on disk (a compaction cut short, or
    /// an older Jumelle rewrote the snapshot; see [`open_fresh`](Self::open_fresh)): a
    /// record appended to it would not be read.
    foreign: bool,
    /// Lots without a commit, as the files hold them: a compaction writes them in the
    /// snapshot, until a full round recovers and closes them.
    open: Vec<OpenLot>,
    /// The lots a full round's recovery keeps open (see [`keep_open`](Self::keep_open)),
    /// until the round's commit.
    keep: Option<Vec<u64>>,
    /// The journal is compacted into a new snapshot when a commit would make it larger
    /// than this, or than the snapshot.
    pub compact_at: u64,
    /// Set once this store has written its journal or snapshot: from then on the files
    /// describe what it started (for [`open_fresh`](Self::open_fresh), the reset is
    /// durable: an interrupted first round is recovered from them, not reset again).
    written: Arc<AtomicBool>,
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
        let base_seq = base.as_ref().map_or(0, |s| s.seq);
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
        let mut store = Self {
            disk,
            next_seq: base_seq.max(decoded.last_seq) + 1,
            end: decoded.end,
            raw_end: decoded.raw_end,
            snapshot_len,
            snapshot_id: snapshot_id(snapshot.as_deref()),
            rebase: false,
            foreign: false,
            open: Vec::new(),
            keep: None,
            compact_at: 1 << 20,
            written: Arc::default(),
        };
        let Some(base) = base else {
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
        // The journal must belong to this snapshot (see the module documentation).
        let belongs = match decoded.version {
            journal::VERSION => decoded.snapshot == store.snapshot_id,
            journal::VERSION_1 => base.version == SNAPSHOT_V2 || decoded.records.is_empty(),
            // No header: nothing was read.
            _ => true,
        };
        let records = if belongs {
            decoded.records
        } else {
            note = Some(
                "journal: written for another snapshot (a compaction cut short, or an older \
                 Jumelle rewrote the state); ignored"
                    .to_owned(),
            );
            Vec::new()
        };
        let last_read = records.last().map_or(base_seq, |(seq, _)| *seq);
        // The next write starts again from a snapshot: if numbers were skipped after the
        // records read (see `journal::Decoded::last_seq`), which the next record cannot
        // follow; if the journal belongs to another snapshot; if the snapshot is of an
        // older format, which an older Jumelle could write again byte for byte; or if the
        // journal is of format 1, whose header binds no snapshot (records appended to it
        // would not be read back next to a format-3 snapshot).
        store.rebase = store.next_seq != last_read.saturating_add(1)
            || !belongs
            || base.version != SNAPSHOT_VERSION
            || decoded.version == journal::VERSION_1;
        let saved = base.saved;
        let (windows_id, wsl_id) = (saved.windows_id, saved.wsl_id);
        let replayed = journal::replay(Some(saved.agreed), base.open, records);
        store.open = replayed.open.clone();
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
    /// keep describing the old state until it is written; or a snapshot. If the journal
    /// does not name the snapshot (its records are not read), the intent starts it again
    /// instead, under a header naming the snapshot: appended to the old journal, it would
    /// be ignored with it, and an interrupted reset would load the old state again.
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
        let base = snapshot
            .as_deref()
            .and_then(|b| decode_snapshot(b).ok().flatten());
        let base_seq = base.as_ref().map_or(0, |s| s.seq);
        let decoded = journal
            .as_deref()
            .and_then(|b| journal::decode(b, base_seq).ok())
            .unwrap_or_default();
        let id = snapshot_id(snapshot.as_deref());
        // Without a snapshot the journal is never read: its records only count numbers.
        let foreign = base.is_some()
            && decoded.raw_end > 0
            && !(decoded.version == journal::VERSION && decoded.snapshot == id);
        Ok(Self {
            disk,
            next_seq: base_seq.max(decoded.last_seq) + 1,
            end: decoded.end,
            raw_end: decoded.raw_end,
            snapshot_id: id,
            snapshot_len: snapshot.map_or(0, |b| b.len() as u64),
            rebase: true,
            foreign,
            open: Vec::new(),
            keep: None,
            compact_at: 1 << 20,
            written: Arc::default(),
        })
    }

    /// Turns true once this store has written its journal or snapshot (readable after the
    /// store is gone).
    pub(crate) fn written(&self) -> Arc<AtomicBool> {
        self.written.clone()
    }

    /// Sequence number of the next record: every lot id seen so far is below it.
    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn next_seq(&self) -> u64 {
        self.next_seq
    }

    /// The next write starts again from a snapshot.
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
    /// numbering is kept. A damaged file (it names no lot id any more) makes the next
    /// number start [`DAMAGED_DECISIONS_GAP`] above what the journal shows, kept in the
    /// rewritten file. Also returns whether the file must be rewritten.
    pub(crate) fn load_decisions(&mut self, has_state: bool) -> io::Result<(Decisions, bool)> {
        let (mut found, damaged) = match read_decisions(&mut self.disk) {
            Ok(found) => found,
            // Starting over (like `open_fresh`): a newer file is replaced, not misread.
            Err(_) if !has_state => return Ok((Decisions::default(), true)),
            Err(e) => return Err(e),
        };
        if damaged {
            self.raise_next_seq(self.next_seq.saturating_add(DAMAGED_DECISIONS_GAP));
            found.last_lot = self.next_seq - 1;
        }
        self.raise_next_seq(found.last_lot.saturating_add(1));
        if has_state {
            return Ok((found, damaged));
        }
        let kept = Decisions {
            last_lot: found.last_lot,
            ..Decisions::default()
        };
        let dirty = damaged || kept != found;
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

    #[cfg(any(test, feature = "fuzzing"))]
    pub(crate) fn into_disk(self) -> D {
        self.disk
    }

    /// Appends `records` (encoded) at the end of the journal, starting it if needed.
    fn append(&mut self, records: &[Record], sync: bool) -> io::Result<u64> {
        // The journal is urgent work (ADR 0023): never written from a thread in background
        // mode, where it would hold the store's lock behind every other I/O.
        #[cfg(all(test, windows))]
        assert!(
            !crate::limits::thread_lowered(),
            "the journal is written from a thread at low priority"
        );
        let first_seq = self.next_seq;
        // A record numbered past `MAX_SEQ` would read back as damage, and its number could
        // be handed out again. Out of reach in practice (one number per round).
        if first_seq.saturating_add(records.len() as u64) > journal::MAX_SEQ + 1 {
            return Err(io::Error::other(
                "the journal of the agreed state has used every sequence number (damaged state \
                 files?); remove them to start over",
            ));
        }
        let (offset, mut bytes) = if self.end == 0 {
            (0, journal::header(&self.snapshot_id).to_vec())
        } else {
            (self.end, Vec::new())
        };
        for (i, record) in records.iter().enumerate() {
            bytes.extend_from_slice(&journal::encode(first_seq + i as u64, record));
        }
        match self.disk.write_journal(offset, &bytes, sync) {
            Ok(()) => {
                self.written.store(true, Ordering::SeqCst);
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
        intent: Intent,
        now: &[Change],
    ) -> io::Result<u64> {
        if self.rebase {
            match base {
                Some(saved) => self.compact(saved)?,
                // A journal that names another snapshot is not read: started again under
                // a header naming the snapshot (the intent keeps the next number, read
                // even after the gap, see `journal::decode`).
                None if self.foreign => self.end = 0,
                // Appended after every counted record: replayed, it forgets the state.
                None => self.end = self.raw_end,
            }
        }
        // A first-sync intent needs no snapshot: replayed, it forgets the state.
        self.rebase = false;
        let lot = self.next_seq;
        let first = intent.first;
        let mut records = vec![Record::Intent(intent)];
        if !now.is_empty() && base.is_some() {
            records.push(Record::Progress {
                lot,
                entries: now.to_vec(),
            });
        }
        let lot = self.append(&records, true)?;
        // Written after the header of a journal this store started, or of one it reads.
        self.foreign = false;
        if first {
            self.open.clear();
        } else if let Some(Record::Intent(intent)) = records.into_iter().next() {
            self.open.push(OpenLot {
                lot,
                summary: intent.summary,
                targets: intent.targets,
            });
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

    /// After a full round's recovery: of the open lots after the ones its commit closes
    /// (see [`journal::Recovery`]), only `open` stay open. The next commit closes the
    /// others too, with a snapshot (a commit record closes the lots up to an id only).
    pub(crate) fn keep_open(&mut self, open: &[OpenLot]) {
        self.keep = Some(open.iter().map(|l| l.lot).collect());
    }

    /// Ends a round: `entries` are what it settled, `next` the resulting state. Closes lot
    /// `lot` (if the round wrote an intent), the open lots up to `closes`, and those its
    /// recovery did not keep open (see [`keep_open`](Self::keep_open)). Compacts into a
    /// new snapshot (which keeps the lots still open) after a first sync, after a failed
    /// write, when lots after `closes` are closed, or when the journal grows past
    /// [`compact_at`](Self::compact_at) and the snapshot's size.
    pub(crate) fn commit(
        &mut self,
        first: bool,
        lot: Option<u64>,
        closes: u64,
        entries: &[Change],
        next: &Saved,
    ) -> io::Result<()> {
        // What the round's state no longer holds open, whether or not the files get to
        // say so (a failed write makes the next one a snapshot of this).
        self.open.retain(|l| Some(l.lot) != lot && l.lot > closes);
        let mut trimmed = false;
        if let Some(keep) = self.keep.take() {
            let kept = self.open.len();
            self.open.retain(|l| keep.contains(&l.lot));
            trimmed = self.open.len() != kept;
        }
        if !first && !self.rebase && !trimmed && entries.is_empty() && lot.is_none() && closes == 0
        {
            return Ok(());
        }
        let size = self.end + journal::COMMIT_OVERHEAD + journal::entries_len(entries);
        if first || self.rebase || trimmed || size > self.compact_at.max(self.snapshot_len) {
            return self.compact(next);
        }
        let record = Record::Commit {
            lot: lot.unwrap_or(0),
            closes,
            entries: entries.to_vec(),
        };
        self.append(&[record], false).map(drop)
    }

    /// Writes `saved` as the new snapshot (including every record so far, and the lots
    /// still open), then starts the journal again, naming the new snapshot. A crash in
    /// between leaves the old journal, which names the old snapshot: ignored, and the new
    /// snapshot includes its records (if the old records outlive the header after a
    /// power cut, their numbers are at most the snapshot's: skipped).
    fn compact(&mut self, saved: &Saved) -> io::Result<()> {
        let seq = self.next_seq - 1;
        let bytes = encode_snapshot(saved, seq, &self.open);
        if let Err(e) = self.disk.replace_snapshot(&bytes) {
            self.rebase = true;
            return Err(e);
        }
        self.written.store(true, Ordering::SeqCst);
        self.snapshot_len = bytes.len() as u64;
        self.snapshot_id = snapshot_id(Some(&bytes));
        self.rebase = false;
        self.foreign = false;
        // Not flushed: see above.
        let header = journal::header(&self.snapshot_id);
        match self.disk.write_journal(0, &header, false) {
            Ok(()) => self.end = header.len() as u64,
            // Started again by the next write.
            Err(_) => self.end = 0,
        }
        self.raw_end = self.end;
        Ok(())
    }
}

/// Renames `from` over `to`. On Windows a rename of or over a file that another process
/// has open without sharing deletion (an antivirus scanning the state just written, most
/// readers) fails until it is closed: retry for half a second.
pub(crate) fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    rename_waiting(from, to, Duration::from_millis(500))
}

/// How long the agreed state waits for a program holding one of its files: an antivirus
/// on a loaded machine can take more than half a second.
const STATE_PATIENCE: Duration = Duration::from_secs(3);

/// [`rename_retrying`] for up to `patience`.
fn rename_waiting(from: &Path, to: &Path, patience: Duration) -> io::Result<()> {
    let mut waited = Duration::ZERO;
    loop {
        match std::fs::rename(from, to) {
            Err(e) if held_open(&e) && waited < patience => {
                const STEP: Duration = Duration::from_millis(25);
                std::thread::sleep(STEP);
                waited += STEP;
            }
            r => return r,
        }
    }
}

/// Access denied, or a sharing violation (`ERROR_SHARING_VIOLATION`, which the standard
/// library does not categorize).
fn held_open(e: &io::Error) -> bool {
    const ERROR_SHARING_VIOLATION: i32 = 32;
    e.kind() == io::ErrorKind::PermissionDenied
        || (cfg!(windows) && e.raw_os_error() == Some(ERROR_SHARING_VIOLATION))
}

/// An in-memory [`Disk`] for tests and the simulation, with crash injection: after
/// `crash_in` more operations, the next one fails as a crash would leave it (a journal
/// write cut after a seeded number of bytes, a snapshot left as it was). With
/// `power_cut`, the crash is a power cut: the journal is left as it was at its last
/// flush (`flushed`), every write not flushed since lost. The snapshot and the decisions
/// file are always flushed before they replace the old ones.
#[cfg(any(test, feature = "fuzzing"))]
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
    /// The next crash is a power cut.
    pub power_cut: bool,
    /// The journal as of its last flush (what a power cut leaves). A test that writes
    /// `journal` itself sets it too.
    pub flushed: Option<Vec<u8>>,
    /// Snapshots written.
    pub snapshots: usize,
}

#[cfg(any(test, feature = "fuzzing"))]
impl MemDisk {
    /// True if this operation is the crash (after a power cut, the journal is back to its
    /// last flush).
    pub(crate) fn tick(&mut self) -> bool {
        match &mut self.crash_in {
            Some(0) => {
                self.crash_in = None;
                if self.power_cut {
                    self.journal = self.flushed.clone();
                }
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

#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn crashed() -> io::Error {
    io::Error::other("simulated crash")
}

#[cfg(any(test, feature = "fuzzing"))]
impl Disk for MemDisk {
    fn read(&mut self) -> io::Result<(Contents, Contents)> {
        Ok((self.snapshot.clone(), self.journal.clone()))
    }

    fn write_journal(&mut self, offset: u64, bytes: &[u8], sync: bool) -> io::Result<()> {
        let crash = self.tick();
        if crash && self.power_cut {
            // Not flushed: none of it reached the disk.
            return Err(crashed());
        }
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
        if sync {
            self.syncs += 1;
            self.flushed = self.journal.clone();
        }
        Ok(())
    }

    fn replace_snapshot(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.tick() {
            return Err(crashed());
        }
        self.snapshot = Some(bytes.to_vec());
        self.writes += 1;
        self.syncs += 1;
        self.snapshots += 1;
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

    /// Both ends: a program may hold the file being replaced (`status.json`) or the new
    /// one (an antivirus).
    #[cfg(windows)]
    #[test]
    fn a_rename_waits_for_a_reader_that_does_not_share_deletion() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("new"), dir.path().join("file"));
        for held in [&from, &to] {
            std::fs::write(&from, "new").unwrap();
            std::fs::write(&to, "old").unwrap();
            let reader = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(FILE_SHARE_READ_WRITE)
                .open(held)
                .unwrap();
            let e = std::fs::rename(&from, &to).unwrap_err();
            assert!(held_open(&e), "{held:?}: {e:?}");
            std::thread::scope(|s| {
                s.spawn(move || {
                    std::thread::sleep(Duration::from_millis(60));
                    drop(reader);
                });
                rename_waiting(&from, &to, STATE_PATIENCE).unwrap();
            });
            assert_eq!(std::fs::read(&to).unwrap(), b"new");
        }
    }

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
    fn the_snapshot_and_the_decisions_file_have_their_own_temporary_files() {
        let state = state_file(Path::new("dir"), b"pair");
        let decisions = decisions_file(&state);
        let (a, b) = (temp_file(&state), temp_file(&decisions));
        assert_ne!(a, b);
        let name = |p: &Path| p.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name(&a).starts_with(&name(&state)), "{a:?}");
        assert!(name(&b).starts_with(&name(&decisions)), "{b:?}");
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
        let lot = store.begin(Some(&saved), intent, &targets[1..2])?;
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

    fn snapshot(saved: Saved, seq: u64, open: Vec<OpenLot>, version: u8) -> Snapshot {
        Snapshot {
            saved,
            seq,
            open,
            version,
        }
    }

    /// The format of the first journaled builds (format 2: no open lots).
    fn encode_v2(saved: &Saved, seq: u64) -> Vec<u8> {
        let mut bytes = encode_snapshot(saved, seq, &[]);
        bytes.truncate(bytes.len() - 32 - 8);
        bytes[7] = 2;
        let checksum = *blake3::hash(&bytes).as_bytes();
        bytes.extend_from_slice(&checksum);
        bytes
    }

    /// A journal of format 1 (no snapshot named) holding `records`, numbered from `first`.
    fn journal_v1(first: u64, records: &[Record]) -> Vec<u8> {
        let mut out = b"JUMLJN\x00\x01".to_vec();
        for (i, r) in records.iter().enumerate() {
            out.extend_from_slice(&journal::encode(first + i as u64, r));
        }
        out
    }

    fn dir_entry(path: &str) -> Change {
        (path.to_owned(), Some(Entry::Dir))
    }

    #[test]
    fn a_0_3_state_loads_and_is_rewritten_at_the_first_write() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = state_file(tmp.path(), b"pair");
        std::fs::write(&path, encode_v1(&sample()))?;
        assert_eq!(
            decode_snapshot(&encode_v1(&sample())),
            Ok(Some(snapshot(sample(), 0, Vec::new(), 1)))
        );
        let (mut store, loaded) = file_store(&path)?;
        assert_eq!(loaded.saved, Some(sample()));
        // The first write is a snapshot of format 3, with a journal naming it: a journal
        // never belongs to a snapshot that 0.3 could write again.
        let entry = [dir_entry("z")];
        let mut next = sample();
        journal::apply(&mut next.agreed, &entry);
        store.commit(false, None, 0, &entry, &next)?;
        let bytes = std::fs::read(&path)?;
        assert_eq!(bytes[7], SNAPSHOT_VERSION);
        assert_eq!(
            std::fs::read(journal_file(&path))?,
            journal::header(&snapshot_id(Some(&bytes)))
        );
        assert_eq!(file_store(&path)?.1.saved, Some(next.clone()));
        // Then records are appended to it.
        let more = [dir_entry("y")];
        journal::apply(&mut next.agreed, &more);
        store.commit(false, None, 0, &more, &next)?;
        assert_eq!(std::fs::read(&path)?, bytes, "no compaction");
        assert_eq!(file_store(&path)?.1.saved, Some(next));
        Ok(())
    }

    #[test]
    fn a_state_of_the_first_journaled_builds_is_replayed_then_rewritten() -> io::Result<()> {
        // Format 2 snapshot, format 1 journal with an open lot and a commit after it.
        let t = [dir_entry("t")];
        let records = [
            Record::Intent(intent(&t)),
            Record::Commit {
                lot: 0,
                closes: 0,
                entries: vec![dir_entry("u")],
            },
        ];
        let disk = MemDisk {
            snapshot: Some(encode_v2(&sample(), 4)),
            journal: Some(journal_v1(5, &records)),
            ..MemDisk::default()
        };
        let (mut store, loaded) = reopen(&disk);
        let mut expected = sample();
        journal::apply(&mut expected.agreed, &[dir_entry("u")]);
        assert_eq!(loaded.saved, Some(expected.clone()));
        assert_eq!(loaded.open.len(), 1);
        assert_eq!(
            (loaded.open[0].lot, &loaded.open[0].targets[..]),
            (5, &t[..])
        );
        assert!(store.rebase_pending(), "rewritten in the current formats");
        // A targeted round (closes nothing): the snapshot written keeps the open lot.
        store.commit(false, None, 0, &[], &expected).unwrap();
        let disk = store.into_disk();
        assert_eq!(disk.snapshot.as_ref().unwrap()[7], SNAPSHOT_VERSION);
        let (_, again) = reopen(&disk);
        assert_eq!(again.saved, Some(expected));
        assert_eq!(again.open, loaded.open);
        Ok(())
    }

    #[test]
    fn a_journal_left_by_a_downgrade_is_not_replayed_on_the_older_snapshot() {
        // This build: a snapshot and a journal with a committed change.
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let t = [dir_entry("t")];
        let mut next = sample();
        journal::apply(&mut next.agreed, &t);
        let lot = store.begin(Some(&sample()), intent(&t), &[]).unwrap();
        store.commit(false, Some(lot), 0, &t, &next).unwrap();
        let disk = store.into_disk();
        assert_eq!(reopen(&disk).1.saved, Some(next));
        // Jumelle 0.3 runs (it reads neither file), syncs from scratch and writes its own
        // snapshot, leaving the journal. Even the same state written again by 0.3 does not
        // take the journal: it names this build's snapshot.
        let mut older = sample();
        older.agreed.files.clear();
        for state in [older, sample()] {
            let downgraded = MemDisk {
                snapshot: Some(encode_v1(&state)),
                ..disk.clone()
            };
            let (store, loaded) = reopen(&downgraded);
            assert_eq!(
                loaded.saved,
                Some(state.clone()),
                "the journal was replayed"
            );
            assert!(loaded.open.is_empty());
            assert!(loaded.note.is_some_and(|n| n.contains("another snapshot")));
            assert!(store.rebase_pending());
            assert!(store.next_seq() > lot, "its numbers still count");
        }
        // The same with a journal of format 1 (an unreleased build, then 0.3).
        let records = [Record::Commit {
            lot: 0,
            closes: 0,
            entries: t.to_vec(),
        }];
        let downgraded = MemDisk {
            snapshot: Some(encode_v1(&sample())),
            journal: Some(journal_v1(1, &records)),
            ..MemDisk::default()
        };
        let (store, loaded) = reopen(&downgraded);
        assert_eq!(loaded.saved, Some(sample()));
        assert!(store.next_seq() > 1);
        // A journal of format 1 with nothing to replay is fine next to a 0.3 snapshot.
        let empty = MemDisk {
            journal: Some(journal_v1(1, &[])),
            ..downgraded
        };
        assert_eq!(reopen(&empty).1.note, None);
    }

    #[test]
    fn an_empty_journal_of_format_1_is_rewritten_before_records_follow_it() {
        // Found by fuzzing: a current snapshot next to a format-1 journal holding no
        // record (an unreleased build's, cut at a compaction). Records appended after its
        // header would be ignored at the next read, as a format-1 journal is replayed
        // only on a format-2 snapshot.
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let disk = MemDisk {
            journal: Some(journal_v1(1, &[])),
            ..store.into_disk()
        };
        let (mut store, loaded) = reopen(&disk);
        assert_eq!(loaded.saved, Some(sample()));
        assert!(store.rebase_pending());
        let t = [dir_entry("t")];
        let mut next = sample();
        journal::apply(&mut next.agreed, &t);
        let lot = store.begin(Some(&sample()), intent(&t), &[]).unwrap();
        store.commit(false, Some(lot), 0, &t, &next).unwrap();
        let disk = store.into_disk();
        assert_eq!(disk.journal.as_ref().unwrap()[7], journal::VERSION);
        assert_eq!(reopen(&disk).1.saved, Some(next));
    }

    /// The intent is flushed before `begin` returns (SPEC §11): a power cut at any later
    /// point keeps it, so the interrupted round is recovered and its lot id never issued
    /// again. Review finding: nothing failed if it was written without a flush.
    #[test]
    fn the_intent_survives_a_power_cut_right_after_it() {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let t = [dir_entry("t")];
        for base in [Some(sample()), None] {
            let mut s = store.clone();
            let syncs = s.disk_mut().syncs;
            let first = base.is_none();
            let i = Intent {
                first,
                ..intent(&t)
            };
            let lot = s.begin(base.as_ref(), i, &[]).unwrap();
            assert!(s.disk_mut().syncs > syncs, "the intent was not flushed");
            // Progress (not flushed), then the power goes during the next write.
            s.progress(lot, &t).unwrap();
            s.disk_mut().power_cut = true;
            s.disk_mut().crash_in = Some(0);
            assert!(s.progress(lot, &t).is_err());
            let (again, loaded) = reopen(s.disk_mut());
            assert!(again.next_seq() > lot, "lot {lot} could be issued again");
            if first {
                assert_eq!(loaded.saved, None, "the reset was lost");
            } else {
                assert_eq!(loaded.saved, Some(sample()), "unflushed progress kept");
                let open: Vec<u64> = loaded.open.iter().map(|l| l.lot).collect();
                assert_eq!(open, [lot], "the interrupted round is not recovered");
            }
        }
    }

    #[test]
    fn a_recovery_closes_the_lots_after_one_it_keeps_open() {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        // Lots interrupted one after the other: the first targets a path a scan cannot
        // read, the others do not.
        let mut lots = Vec::new();
        for path in ["held/x", "a", "b", "c"] {
            let (mut again, _) = reopen(store.disk_mut());
            lots.push(
                again
                    .begin(Some(&sample()), intent(&[dir_entry(path)]), &[])
                    .unwrap(),
            );
            store = again;
        }
        let (mut store, loaded) = reopen(store.disk_mut());
        assert_eq!(loaded.open.len(), 4);
        // A full round's recovery keeps only the first open; its commit (here with nothing
        // else to record) closes the others, though they come after it.
        let recovery = journal::recover_lots(
            loaded.open,
            &mut sample().agreed,
            &crate::settle::View::default(),
            &crate::settle::View::default(),
            &["held"],
        );
        assert_eq!(recovery.open.len(), 1);
        store.keep_open(&recovery.open);
        store
            .commit(false, None, recovery.closes, &[], &sample())
            .unwrap();
        let (mut store, loaded) = reopen(store.disk_mut());
        let open: Vec<u64> = loaded.open.iter().map(|l| l.lot).collect();
        assert_eq!(open, [lots[0]]);
        // The next commit keeps it open, without rewriting anything.
        let writes = store.disk_mut().writes;
        store.commit(false, None, 0, &[], &sample()).unwrap();
        assert_eq!(store.disk_mut().writes, writes);
        assert_eq!(reopen(store.disk_mut()).1.open.len(), 1);
    }

    #[test]
    fn open_lots_are_kept_through_compactions_until_a_full_round_closes_them() {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let t = [dir_entry("t"), ("a.txt".to_owned(), None)];
        let lot = store.begin(Some(&sample()), intent(&t), &[]).unwrap();
        // Interrupted. Every later write compacts (a targeted round, then a failed write
        // forcing a snapshot): the lot stays open in each snapshot.
        let (mut store, loaded) = reopen(store.disk_mut());
        assert_eq!(loaded.open.len(), 1);
        store.compact_at = 0;
        let u = [dir_entry("u")];
        let mut next = sample();
        journal::apply(&mut next.agreed, &u);
        store.commit(false, None, 0, &u, &next).unwrap();
        let (_, again) = reopen(store.disk_mut());
        assert_eq!(again.saved, Some(next.clone()));
        assert_eq!(again.open, loaded.open);
        let mut failing = store.clone();
        failing.disk_mut().crash_in = Some(0);
        assert!(failing.progress(lot, &u).is_err());
        failing.commit(false, None, 0, &[], &next).unwrap();
        let (_, again) = reopen(failing.disk_mut());
        assert_eq!(
            again.open, loaded.open,
            "lost by the snapshot after a failed write"
        );
        // A full round recovers it, and closes it in its commit.
        store.commit(false, None, lot, &[], &next).unwrap();
        let (_, again) = reopen(store.disk_mut());
        assert!(again.open.is_empty());
        // A first sync forgets open lots.
        let (mut store, _) = reopen(failing.disk_mut());
        let first = Intent {
            first: true,
            ..Intent::default()
        };
        store.begin(None, first, &[]).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        assert!(reopen(store.disk_mut()).1.open.is_empty());
    }

    #[test]
    fn hostile_open_lots_in_a_snapshot_are_refused() {
        let lot = |lot: u64| OpenLot {
            lot,
            summary: Summary::default(),
            targets: vec![dir_entry("t")],
        };
        let good = encode_snapshot(&sample(), 5, &[lot(2), lot(5)]);
        assert_eq!(
            decode_snapshot(&good),
            Ok(Some(snapshot(sample(), 5, vec![lot(2), lot(5)], 3)))
        );
        for bad in [
            vec![lot(6)],
            vec![lot(3), lot(3)],
            vec![lot(4), lot(2)],
            vec![lot(0)],
        ] {
            assert_eq!(
                Saved::decode(&encode_snapshot(&sample(), 5, &bad)),
                None,
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_newer_format_is_refused_with_a_clear_error() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = state_file(tmp.path(), b"pair");
        let mut bytes = encode_snapshot(&sample(), 0, &[]);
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
        std::fs::write(&path, encode_snapshot(&sample(), 0, &[]))?;
        let mut header = journal::HEADER.to_vec();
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
        std::fs::write(journal_file(&path), journal::HEADER)?;
        let mut snapshot = encode_snapshot(&sample(), 0, &[]);
        snapshot[7] = SNAPSHOT_VERSION + 1;
        std::fs::write(&path, &snapshot)?;
        assert!(StateStore::open_moved(FileDisk::new(&path)).is_err());
        std::fs::write(&path, encode_snapshot(&sample(), 0, &[]))?;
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
        for bytes in [encode_snapshot(&sample(), 7, &[]), encode_v1(&sample())] {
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
        let mut other = encode_snapshot(&sample(), 0, &[]);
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
        let lot = store.begin(Some(&sample()), intent(&t), &[]).unwrap();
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
        fresh.begin(None, first.clone(), &[]).unwrap();
        let (_, loaded) = reopen(fresh.disk_mut());
        assert_eq!(loaded.saved, None);
        // A rebased store with a state writes a snapshot before its intent.
        let mut moved = StateStore::open_fresh(MemDisk::default()).unwrap();
        moved.begin(Some(&sample()), intent(&[]), &[]).unwrap();
        let (_, loaded) = reopen(moved.disk_mut());
        assert_eq!(loaded.saved, Some(sample()));
        assert_eq!(loaded.open.len(), 1);
    }

    /// Review finding: the first-sync intent of `--reset-state` was appended to a journal
    /// that names another snapshot (a compaction cut short, or a journal left by a
    /// downgrade to 0.3), so it was ignored with that journal and an interrupted reset
    /// loaded the old state again.
    #[test]
    fn an_interrupted_reset_forgets_the_state_whatever_journal_it_finds() {
        let first = Intent {
            first: true,
            ..Intent::default()
        };
        let t = [dir_entry("t")];
        let mut next = sample();
        journal::apply(&mut next.agreed, &t);
        // A compaction cut by a power cut between the snapshot and the journal (whose new
        // header was not flushed): the journal names the old snapshot.
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let lot = store.begin(Some(&sample()), intent(&t), &[]).unwrap();
        // (A skipped number makes the commit a compaction.)
        store.raise_next_seq(store.next_seq() + 1);
        store.disk_mut().crash_in = Some(1);
        store.disk_mut().power_cut = true;
        store.commit(false, Some(lot), 0, &t, &next).unwrap();
        let cut = store.into_disk();
        let (_, loaded) = reopen(&cut);
        assert_eq!(loaded.saved, Some(next.clone()));
        assert!(loaded.note.is_some_and(|n| n.contains("another snapshot")));
        // This build's state, then Jumelle 0.3 rewrote the snapshot (its own format, which
        // numbers nothing) and left the journal, whose numbers are past the snapshot's.
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        for _ in 0..3 {
            let lot = store.begin(Some(&sample()), intent(&t), &[]).unwrap();
            store.commit(false, Some(lot), 0, &[], &sample()).unwrap();
        }
        let downgraded = MemDisk {
            snapshot: Some(encode_v1(&next)),
            ..store.into_disk()
        };
        assert_eq!(reopen(&downgraded).1.saved, Some(next.clone()));
        for disk in [cut, downgraded] {
            let mut fresh = StateStore::open_fresh(disk).unwrap();
            let lot = fresh.begin(None, first.clone(), &[]).unwrap();
            // Interrupted there: the state is forgotten, and the lot's number counts.
            let (again, loaded) = reopen(fresh.disk_mut());
            assert_eq!(loaded.saved, None, "the old state came back");
            assert!(again.next_seq() > lot);
            // Its commit writes the new state.
            fresh.commit(true, Some(lot), 0, &[], &sample()).unwrap();
            assert_eq!(reopen(fresh.disk_mut()).1.saved, Some(sample()));
            // A crash cutting the intent leaves the old state, unchanged (nothing was
            // done: the round stops when its intent cannot be written).
        }
    }

    /// A store with a snapshot and lots 2..=5 in its journal (each committed).
    fn journaled() -> (StateStore<MemDisk>, Vec<u64>) {
        let (mut store, _) = StateStore::open(MemDisk::default()).unwrap();
        store.commit(true, None, 0, &[], &sample()).unwrap();
        let t = [("t".to_owned(), Some(Entry::Dir))];
        let mut lots = Vec::new();
        for _ in 0..2 {
            let lot = store.begin(Some(&sample()), intent(&t), &[]).unwrap();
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
        damaged.journal.as_mut().unwrap()[journal::HEADER_LEN + 40] ^= 1;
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
        let lot = again.begin(Some(&sample()), intent(&[]), &[]).unwrap();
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
        assert_eq!(store.begin(None, first.clone(), &[]).unwrap(), 1);
        // The next session's intent is cut by a crash at every length: lot 1 is never
        // handed out again.
        for tear in 0..60 {
            let (mut next, loaded) = reopen(store.disk_mut());
            assert_eq!(loaded.saved, None);
            next.disk_mut().crash_in = Some(0);
            next.disk_mut().tear = tear;
            assert!(next.begin(None, first.clone(), &[]).is_err());
            let (mut third, _) = reopen(next.disk_mut());
            assert!(
                third.begin(None, first.clone(), &[]).unwrap() > 1,
                "tear {tear}"
            );
        }
    }

    #[test]
    fn a_snapshot_numbered_out_of_range_is_damage() {
        for seq in [journal::MAX_SEQ + 1, u64::MAX] {
            let disk = MemDisk {
                snapshot: Some(encode_snapshot(&sample(), seq, &[])),
                ..MemDisk::default()
            };
            let (mut store, loaded) = reopen(&disk);
            assert_eq!(loaded.saved, None);
            assert!(loaded.note.is_some());
            store.begin(None, Intent::default(), &[]).unwrap();
        }
        // The largest number accepted still leaves room for the next one.
        let disk = MemDisk {
            snapshot: Some(encode_snapshot(&sample(), journal::MAX_SEQ, &[])),
            ..MemDisk::default()
        };
        let (mut store, loaded) = reopen(&disk);
        assert_eq!(loaded.saved, Some(sample()));
        assert_eq!(store.next_seq(), journal::MAX_SEQ + 1);
        // No record may take a number the decoder would read as damage: the round is
        // refused, and the state on disk is untouched.
        let err = store.begin(Some(&sample()), intent(&[]), &[]).unwrap_err();
        assert!(err.to_string().contains("every sequence number"), "{err}");
        let (again, loaded) = reopen(&store.into_disk());
        assert_eq!(loaded.saved, Some(sample()));
        assert_eq!(again.next_seq(), journal::MAX_SEQ + 1);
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
        disk.journal = Some(journal::header(&snapshot_id(disk.snapshot.as_deref())).to_vec());
        let (mut again, loaded) = reopen(&disk);
        assert_eq!(loaded.saved, Some(sample()));
        assert!(again.next_seq() <= *lots.last().unwrap());
        let (found, dirty) = again.load_decisions(true).unwrap();
        assert_eq!((found, dirty), (decisions.clone(), false));
        assert_eq!(again.next_seq(), 41);
        let lot = again.begin(Some(&sample()), intent(&[]), &[]).unwrap();
        assert_eq!(lot, 41);
        again.commit(false, Some(lot), 0, &[], &sample()).unwrap();
        let (mut third, loaded) = reopen(&again.into_disk());
        assert_eq!(loaded.saved, Some(sample()));
        assert!(third.next_seq() > 41);
        // Without agreed state, only the numbering is kept.
        let (kept, _) = third.load_decisions(false).unwrap();
        assert_eq!(kept.last_lot, 40);
    }

    /// Regression (reconcile sim seed 1026484): the journal loses the record of held lot
    /// 40 (an outside truncation), and before any round writes again the decisions file
    /// is damaged too. Neither file names 40 any more: the next numbers start far above
    /// what the journal shows, and the rewritten decisions file keeps that floor.
    #[test]
    fn lot_ids_start_far_above_the_journal_when_the_decisions_file_is_damaged() {
        let (mut store, lots) = journaled();
        let decisions = Decisions {
            last_lot: 40,
            ..Decisions::default()
        };
        store.save_decisions(&decisions).unwrap();
        let mut disk = store.into_disk();
        disk.journal = Some(journal::header(&snapshot_id(disk.snapshot.as_deref())).to_vec());
        let bytes = disk.decisions.as_mut().unwrap();
        bytes[20] ^= 1;
        for has_state in [true, false] {
            let (mut again, loaded) = reopen(&disk);
            assert_eq!(loaded.saved, Some(sample()));
            let shown = again.next_seq();
            assert!(shown <= *lots.last().unwrap() + 1);
            let (found, dirty) = again.load_decisions(has_state).unwrap();
            assert!(dirty, "the floor must be written down");
            assert!(found.held.is_none() && found.frozen.is_empty());
            assert_eq!(again.next_seq(), shown + DAMAGED_DECISIONS_GAP);
            assert_eq!(found.last_lot, again.next_seq() - 1);
            // Written back, the floor holds even if the journal is then lost again.
            again.save_decisions(&found).unwrap();
            let mut lost = again.into_disk();
            lost.journal = Some(journal::header(&snapshot_id(lost.snapshot.as_deref())).to_vec());
            let (mut third, _) = reopen(&lost);
            let (kept, dirty) = third.load_decisions(true).unwrap();
            assert!(!dirty);
            assert_eq!(third.next_seq(), kept.last_lot + 1);
            assert!(third.next_seq() > 40 + DAMAGED_DECISIONS_GAP / 2);
        }
        // A missing file is not damage: no gap.
        disk.decisions = None;
        let (mut again, _) = reopen(&disk);
        let shown = again.next_seq();
        assert_eq!(
            again.load_decisions(true).unwrap(),
            (Decisions::default(), false)
        );
        assert_eq!(again.next_seq(), shown);
    }
}
