//! The journal of the agreed state and its intent log (SPEC §11, ADR 0016). Pure: no I/O,
//! no time; [`crate::state`] reads and writes the files.
//!
//! The agreed state of a folder pair lives in two files: a snapshot (see
//! [`crate::state`]) and this append-only journal of changes to it. Every record is a
//! list of *agreed entries*: a path and the state both sides were known to hold there
//! (a file version, a folder, or nothing). An entry is only ever written once it is true
//! (both sides held that state at that moment), so any prefix of the journal, replayed on
//! its snapshot, gives an agreed state that is safe to reconcile with: each path holds
//! either its last recorded entry or an older one, and an older entry only makes the next
//! round less informed (ADR 0011, crash safety).
//!
//! A round that changes a side writes, in order:
//!
//! 1. an [`Record::Intent`], flushed to disk before the first action on either side: the
//!    entries the round will record if every action succeeds (its *targets*), and a
//!    summary of its actions. Its sequence number is the round's **lot id**;
//! 2. [`Record::Progress`] records, not flushed: entries that became true during the
//!    round (the Windows side reports its outcomes as they happen);
//! 3. a [`Record::Commit`], not flushed: the entries the round settled, which closes the
//!    lot and every older open lot it names.
//!
//! A lot without a commit was interrupted. When the state is loaded again it is *open*
//! ([`OpenLot`]); the next full round re-checks both sides ([`recover`]): a target that
//! both sides hold is recorded (the action completed), any other path keeps its entry
//! and is decided again from what the scans find (rolled back). Nothing in the journal
//! is trusted over the trees.
//!
//! Format (little endian):
//!
//! ```text
//! header  "JUMLJN\0" | version u8 (2) | snapshot checksum (32)
//! record  u32 body length | BLAKE3 of (length, body) (32) | body
//! body    u64 sequence | u8 kind | payload
//! kind 1  Intent:   u8 flags (1: first sync, 2: mass deletion approved)
//!                   | 10 × u32 action counts | entries
//! kind 2  Progress: u64 lot | entries
//! kind 3  Commit:   u64 lot (0: no intent) | u64 closes | entries
//! entries u64 count | per entry: u32 path length, path, u8 state
//!                                (0 absent, 1 folder, 2 file + u64 length + hash (32))
//! ```
//!
//! A journal belongs to one snapshot: its header names the snapshot's checksum (the last
//! 32 bytes of the snapshot file), and a journal naming another snapshot is not replayed
//! (see [`crate::state`]): an older Jumelle that rewrote the snapshot and left the journal
//! (0.3 knows no journal) must not have stale records replayed on its state. Version 1
//! (unreleased builds after 0.3) had the 8-byte header alone; it is still read.
//!
//! Sequence numbers are consecutive and never reused: they continue across snapshots (a
//! snapshot records the last sequence it includes, older records are skipped). Reading
//! stops at the first record that is incomplete, fails its checksum, breaks the sequence
//! or does not parse: what follows is ignored (a torn tail after a crash), and the next
//! write truncates it. A journal or snapshot of a newer format version is refused.
//!
//! The numbers of ignored records are not reused either (ADR 0017: a lot id must never
//! name two lots): [`Decoded::last_seq`] also counts the checksum-valid records found
//! past the point where reading stopped (a damaged record in the middle, a gap), walking
//! on while the framing holds, plus one for a checksum-valid record that does not parse.
//! A damaged tail with nothing valid after it is a write cut by a crash: an intent is
//! flushed before the controller uses its number, and flushing writes everything before
//! it, so a cut tail never holds an intent and its numbers were never handed out. An
//! unreadable header counts as many numbers as the file could hold records. Sequence
//! numbers above [`MAX_SEQ`] are refused as damage, so that no arithmetic on them can
//! overflow.

use crate::{
    apply::Applied,
    protocol::{DisplaceReply, MoveReply},
    reconcile::{Actions, Agreed, Entry},
    scan::MAX_PATH,
    settle::View,
    tree::Version,
};
use jumelle_path::TreePath;
use std::collections::{HashMap, HashSet};

/// What lives at a path: a file version, a folder, or nothing.
pub(crate) type State = Option<Entry>;

/// One agreed entry: a path and the state both sides hold there.
pub(crate) type Change = (String, State);

const HEADER_PREFIX: &[u8; 7] = b"JUMLJN\x00";
/// The journal format this build writes, and the newest it reads.
pub(crate) const VERSION: u8 = 2;
/// The format of the first journals (no snapshot named in the header), still read.
pub(crate) const VERSION_1: u8 = 1;
/// Length of the header this build writes: name, version, snapshot checksum.
pub(crate) const HEADER_LEN: usize = 8 + 32;

/// The header of a journal that belongs to the snapshot whose checksum is `snapshot`.
pub(crate) const fn header(snapshot: &[u8; 32]) -> [u8; HEADER_LEN] {
    let mut out = [0u8; HEADER_LEN];
    let mut i = 0;
    while i < HEADER_PREFIX.len() {
        out[i] = HEADER_PREFIX[i];
        i += 1;
    }
    out[7] = VERSION;
    let mut j = 0;
    while j < 32 {
        out[8 + j] = snapshot[j];
        j += 1;
    }
    out
}

/// A header naming no snapshot (all zeros), for tests that do not open a store.
#[cfg(test)]
pub(crate) const HEADER: [u8; HEADER_LEN] = header(&[0; 32]);
/// Length prefix and checksum of a record.
const RECORD_OVERHEAD: usize = 4 + 32;
/// Most entries a record may claim, so that damaged bytes cannot make us allocate without
/// limit (the same bound as the snapshot).
pub(crate) const MAX_ENTRIES: usize = 10_000_000;
/// Highest sequence number (and lot id) accepted from a file; larger ones are damage.
/// Far beyond any real journal (one per round), and far from overflowing.
pub(crate) const MAX_SEQ: u64 = 1 << 62;
/// Smallest encoded record (a progress record without entries): bounds how many records
/// a stretch of unreadable bytes may have held.
const MIN_RECORD: usize = RECORD_OVERHEAD + 8 + 1 + 8 + 8;

const KIND_INTENT: u8 = 1;
const KIND_PROGRESS: u8 = 2;
const KIND_COMMIT: u8 = 3;

/// The actions of a lot, counted, for reports and a later `status` or `approve`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Summary {
    /// Indexed by side (`[Windows, WSL]`).
    pub displace: [u32; 2],
    pub moves: [u32; 2],
    pub rmdir: [u32; 2],
    pub mkdir: [u32; 2],
    /// Copies to Windows, copies to WSL.
    pub copies: [u32; 2],
}

impl Summary {
    pub(crate) fn of(a: &Actions) -> Self {
        let n = |len: usize| u32::try_from(len).unwrap_or(u32::MAX);
        Self {
            displace: [n(a.displace_windows.len()), n(a.displace_wsl.len())],
            moves: [n(a.move_windows.len()), n(a.move_wsl.len())],
            rmdir: [n(a.rmdir_windows.len()), n(a.rmdir_wsl.len())],
            mkdir: [n(a.mkdir_windows.len()), n(a.mkdir_wsl.len())],
            copies: [n(a.pull.len()), n(a.push.len())],
        }
    }

    pub(crate) fn fields(&self) -> [u32; 10] {
        let [a, b] = self.displace;
        let [c, d] = self.moves;
        let [e, f] = self.rmdir;
        let [g, h] = self.mkdir;
        let [i, j] = self.copies;
        [a, b, c, d, e, f, g, h, i, j]
    }

    pub(crate) fn from_fields(f: [u32; 10]) -> Self {
        Self {
            displace: [f[0], f[1]],
            moves: [f[2], f[3]],
            rmdir: [f[4], f[5]],
            mkdir: [f[6], f[7]],
            copies: [f[8], f[9]],
        }
    }
}

/// Written and flushed before the first action of a round.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Intent {
    /// The round had no agreed state (first sync or reset): replaying this record forgets
    /// the state, and an interrupted first sync starts over (union, nothing deleted).
    pub first: bool,
    /// The round deletes or overwrites past the mass-change threshold, as approved.
    pub mass_approved: bool,
    pub summary: Summary,
    /// The entries the round records if every action succeeds (empty for a first sync).
    pub targets: Vec<Change>,
}

/// A journal record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record {
    Intent(Intent),
    /// Entries that became true during lot `lot`.
    Progress {
        lot: u64,
        entries: Vec<Change>,
    },
    /// The end of a round: its entries; closes lot `lot` (0: the round had no intent)
    /// and every open lot up to `closes`.
    Commit {
        lot: u64,
        closes: u64,
        entries: Vec<Change>,
    },
}

/// A state file written by a newer Jumelle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Newer {
    pub version: u8,
    pub supported: u8,
}

/// Why reading stopped before the end of the journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Stop {
    /// The journal does not start with a journal header.
    Header,
    /// The last record is incomplete (a write cut by a crash).
    Torn,
    /// A record fails its checksum.
    Checksum,
    /// A record's sequence number is not the next one.
    Gap { expected: u64, found: u64 },
    /// A record has a valid checksum but cannot be parsed.
    Malformed,
}

/// What [`decode`] read.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Decoded {
    /// The format of the header: [`VERSION`], [`VERSION_1`], or 0 without a readable
    /// header (an empty or missing journal, or [`Stop::Header`]).
    pub version: u8,
    /// The checksum of the snapshot the journal belongs to (format 2; zeros otherwise).
    pub snapshot: [u8; 32],
    /// The records after the snapshot, in order.
    pub records: Vec<(u64, Record)>,
    /// Where the next record goes: the end of the last valid record after the snapshot,
    /// or 0 if the journal must be started again (no valid header, or nothing after the
    /// snapshot).
    pub end: u64,
    /// The highest sequence number that may have been handed out: seen in a
    /// checksum-valid record (whether kept, already in the snapshot, or after the point
    /// where reading stopped), one more for a valid record that does not parse, or what
    /// an unreadable header could hide. At most [`MAX_SEQ`].
    pub last_seq: u64,
    /// Offset just past the last checksum-valid record, read or not (0 without a valid
    /// header): where a write that must not cut a counted number may start.
    pub raw_end: u64,
    pub stop: Option<Stop>,
}

/// Encodes one record with sequence number `seq`.
pub(crate) fn encode(seq: u64, record: &Record) -> Vec<u8> {
    let mut body = Vec::with_capacity(64);
    body.extend_from_slice(&seq.to_le_bytes());
    match record {
        Record::Intent(i) => {
            body.push(KIND_INTENT);
            body.push(u8::from(i.first) | (u8::from(i.mass_approved) << 1));
            for n in i.summary.fields() {
                body.extend_from_slice(&n.to_le_bytes());
            }
            put_entries(&mut body, &i.targets);
        }
        Record::Progress { lot, entries } => {
            body.push(KIND_PROGRESS);
            body.extend_from_slice(&lot.to_le_bytes());
            put_entries(&mut body, entries);
        }
        Record::Commit {
            lot,
            closes,
            entries,
        } => {
            body.push(KIND_COMMIT);
            body.extend_from_slice(&lot.to_le_bytes());
            body.extend_from_slice(&closes.to_le_bytes());
            put_entries(&mut body, entries);
        }
    }
    let len = u32::try_from(body.len()).unwrap_or(u32::MAX).to_le_bytes();
    let mut out = Vec::with_capacity(RECORD_OVERHEAD + body.len());
    out.extend_from_slice(&len);
    out.extend_from_slice(checksum(&len, &body).as_bytes());
    out.extend_from_slice(&body);
    out
}

fn checksum(len: &[u8; 4], body: &[u8]) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    h.update(len);
    h.update(body);
    h.finalize()
}

pub(crate) fn put_entries(out: &mut Vec<u8>, entries: &[Change]) {
    out.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    for (path, state) in entries {
        put_path(out, path);
        put_state(out, *state);
    }
}

/// A state: `0` absent, `1` folder, `2` file followed by its length and hash.
pub(crate) fn put_state(out: &mut Vec<u8>, state: State) {
    match state {
        None => out.push(0),
        Some(Entry::Dir) => out.push(1),
        Some(Entry::File(v)) => {
            out.push(2);
            out.extend_from_slice(&v.len.to_le_bytes());
            out.extend_from_slice(&v.hash);
        }
    }
}

/// Encoded size of a commit record without its entries.
pub(crate) const COMMIT_OVERHEAD: u64 = (RECORD_OVERHEAD + 8 + 1 + 8 + 8) as u64;

/// Encoded size of `entries` in a record.
pub(crate) fn entries_len(entries: &[Change]) -> u64 {
    let each = |(path, state): &Change| {
        4 + path.len()
            + 1
            + if matches!(state, Some(Entry::File(_))) {
                40
            } else {
                0
            }
    };
    (8 + entries.iter().map(each).sum::<usize>()) as u64
}

pub(crate) fn put_path(out: &mut Vec<u8>, path: &str) {
    out.extend_from_slice(&(path.len() as u32).to_le_bytes());
    out.extend_from_slice(path.as_bytes());
}

/// Reads a journal. Records up to `snapshot_seq` are already in the snapshot and skipped;
/// the first record after them must be `snapshot_seq + 1`. Never fails on damaged bytes
/// (it stops there, see [`Stop`]); only a newer format version is an error.
pub(crate) fn decode(bytes: &[u8], snapshot_seq: u64) -> Result<Decoded, Newer> {
    let mut out = Decoded::default();
    let snapshot_seq = snapshot_seq.min(MAX_SEQ);
    // An unreadable header hides every record behind it: count them all as used.
    let unreadable = |mut out: Decoded| {
        out.stop = Some(Stop::Header);
        out.last_seq = lost(snapshot_seq, bytes.len());
        out
    };
    if bytes.is_empty() {
        return Ok(out);
    }
    let Some(prefix) = bytes.get(..8) else {
        return Ok(unreadable(out));
    };
    if prefix[..7] != HEADER_PREFIX[..] {
        return Ok(unreadable(out));
    }
    if prefix[7] > VERSION {
        return Err(Newer {
            version: prefix[7],
            supported: VERSION,
        });
    }
    let header_len = match prefix[7] {
        VERSION => HEADER_LEN,
        VERSION_1 => 8,
        _ => return Ok(unreadable(out)),
    };
    let Some((header, mut rest)) = bytes.split_at_checked(header_len) else {
        return Ok(unreadable(out));
    };
    out.version = prefix[7];
    if let Some(named) = header.get(8..).and_then(|b| <[u8; 32]>::try_from(b).ok()) {
        out.snapshot = named;
    }
    let mut offset = header_len;
    out.raw_end = offset as u64;
    let mut expected = snapshot_seq + 1;
    let mut fresh_end = None;
    // The highest number used so far: past the point where reading stops, records are
    // still walked (while their framing holds) only to learn their numbers.
    let mut high = 0u64;
    let stop = |out: &mut Decoded, why: Stop| {
        out.stop.get_or_insert(why);
    };
    while !rest.is_empty() {
        let Some((len, body, tail)) = split_record(rest) else {
            // A cut write, or a damaged length: nothing can be framed after it.
            stop(&mut out, Stop::Torn);
            break;
        };
        if checksum(&len, body).as_bytes() != &rest[4..RECORD_OVERHEAD] {
            // Walk on: valid records after it still count their numbers.
            stop(&mut out, Stop::Checksum);
            offset += RECORD_OVERHEAD + body.len();
            rest = tail;
            continue;
        }
        out.raw_end = (offset + RECORD_OVERHEAD + body.len()) as u64;
        match parse_body(body) {
            None => {
                // The framing holds: it used (at most) the next number.
                stop(&mut out, Stop::Malformed);
                high = lost(high.max(snapshot_seq), 1);
            }
            Some((seq, record)) => {
                high = high.max(seq);
                if out.stop.is_some() {
                    // Ignored; only its number counts.
                } else if seq <= snapshot_seq && out.records.is_empty() {
                    // Already in the snapshot (compaction stopped before truncating).
                } else if seq != expected
                    // A first-sync intent (`--reset-state`) forgets the state: it needs
                    // none of the records before it, and keeps its number after a gap.
                    && !(seq > expected && matches!(&record, Record::Intent(i) if i.first))
                {
                    stop(
                        &mut out,
                        Stop::Gap {
                            expected,
                            found: seq,
                        },
                    );
                } else {
                    out.records.push((seq, record));
                    expected = seq.saturating_add(1);
                    fresh_end = Some(offset + RECORD_OVERHEAD + body.len());
                }
            }
        }
        offset += RECORD_OVERHEAD + body.len();
        rest = tail;
    }
    out.last_seq = high;
    // Without a record after the snapshot, the journal is started again: what it holds is
    // either in the snapshot or unusable.
    out.end = fresh_end.map_or(0, |end| end as u64);
    if out.end == 0 && out.records.is_empty() && out.stop.is_none() && offset == header_len {
        // An empty journal (header only) can be appended to as it is.
        out.end = header_len as u64;
    }
    Ok(out)
}

/// The highest number records after `high` may have used in `bytes` unreadable bytes
/// (records are numbered consecutively, each at least [`MIN_RECORD`] bytes long).
fn lost(high: u64, bytes: usize) -> u64 {
    let records = bytes.div_ceil(MIN_RECORD) as u64;
    high.saturating_add(records).min(MAX_SEQ)
}

/// Splits `bytes` into a record's length prefix, body and what follows, if the record is
/// complete.
fn split_record(bytes: &[u8]) -> Option<([u8; 4], &[u8], &[u8])> {
    let len: [u8; 4] = bytes.get(..4)?.try_into().ok()?;
    let body_len = u32::from_le_bytes(len) as usize;
    let end = RECORD_OVERHEAD.checked_add(body_len)?;
    let body = bytes.get(RECORD_OVERHEAD..end)?;
    Some((len, body, &bytes[end..]))
}

fn parse_body(body: &[u8]) -> Option<(u64, Record)> {
    let mut r = Cursor(body);
    let seq = r.u64()?;
    let record = match r.u8()? {
        KIND_INTENT => {
            let flags = r.u8()?;
            if flags & !3 != 0 {
                return None;
            }
            let mut fields = [0u32; 10];
            for f in &mut fields {
                *f = u32::from_le_bytes(r.array()?);
            }
            Record::Intent(Intent {
                first: flags & 1 != 0,
                mass_approved: flags & 2 != 0,
                summary: Summary::from_fields(fields),
                targets: r.entries()?,
            })
        }
        KIND_PROGRESS => Record::Progress {
            lot: r.u64()?,
            entries: r.entries()?,
        },
        KIND_COMMIT => Record::Commit {
            lot: r.u64()?,
            closes: r.u64()?,
            entries: r.entries()?,
        },
        _ => return None,
    };
    if !r.0.is_empty() || seq == 0 || seq > MAX_SEQ {
        return None;
    }
    let lot = match &record {
        Record::Intent(_) => 0,
        Record::Progress { lot, .. } => *lot,
        Record::Commit { lot, closes, .. } => (*lot).max(*closes),
    };
    if lot > MAX_SEQ {
        return None;
    }
    Some((seq, record))
}

/// A byte reader for the state files: every read is bounds-checked, nothing panics.
pub(crate) struct Cursor<'a>(pub &'a [u8]);

impl<'a> Cursor<'a> {
    pub(crate) fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(n)?;
        self.0 = tail;
        Some(head)
    }

    pub(crate) fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }

    pub(crate) fn u8(&mut self) -> Option<u8> {
        Some(self.array::<1>()?[0])
    }

    pub(crate) fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.array()?))
    }

    /// A count of entries, bounded.
    pub(crate) fn count(&mut self) -> Option<usize> {
        let n = usize::try_from(self.u64()?).ok()?;
        (n <= MAX_ENTRIES).then_some(n)
    }

    /// A tree path, checked like any path coming from a tree.
    pub(crate) fn path(&mut self) -> Option<String> {
        let len = u32::from_le_bytes(self.array()?) as usize;
        if len > MAX_PATH {
            return None;
        }
        let bytes = self.take(len)?;
        TreePath::parse(bytes, MAX_PATH)
            .ok()
            .map(|p| p.as_str().to_owned())
    }

    pub(crate) fn version(&mut self) -> Option<Version> {
        Some(Version {
            len: self.u64()?,
            hash: self.array()?,
        })
    }

    /// A state written by [`put_state`].
    pub(crate) fn state(&mut self) -> Option<State> {
        Some(match self.u8()? {
            0 => None,
            1 => Some(Entry::Dir),
            2 => Some(Entry::File(self.version()?)),
            _ => return None,
        })
    }

    pub(crate) fn entries(&mut self) -> Option<Vec<Change>> {
        let n = self.count()?;
        let mut out = Vec::new();
        for _ in 0..n {
            let path = self.path()?;
            out.push((path, self.state()?));
        }
        Some(out)
    }
}

/// A lot whose round was interrupted: its intent, without a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OpenLot {
    pub lot: u64,
    pub summary: Summary,
    pub targets: Vec<Change>,
}

/// The agreed state after replaying a journal on its snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Replayed {
    /// `None`: no agreed state (no snapshot, or an interrupted first sync).
    pub agreed: Option<Agreed>,
    /// Interrupted lots, oldest first.
    pub open: Vec<OpenLot>,
}

/// Replays `records` on the snapshot's agreed state (`None`: no snapshot) and the lots
/// it holds open.
pub(crate) fn replay(
    base: Option<Agreed>,
    open: Vec<OpenLot>,
    records: Vec<(u64, Record)>,
) -> Replayed {
    let mut open = if base.is_some() { open } else { Vec::new() };
    let mut agreed = base;
    for (seq, record) in records {
        match record {
            Record::Intent(intent) if intent.first => {
                // The round started from no agreed state; if it was interrupted the next
                // one does too (its commit is always a new snapshot).
                agreed = None;
                open.clear();
            }
            Record::Intent(intent) => {
                if agreed.is_some() {
                    open.push(OpenLot {
                        lot: seq,
                        summary: intent.summary,
                        targets: intent.targets,
                    });
                }
            }
            Record::Progress { entries, .. } => {
                if let Some(a) = &mut agreed {
                    apply(a, &entries);
                }
            }
            Record::Commit {
                lot,
                closes,
                entries,
            } => {
                if let Some(a) = &mut agreed {
                    apply(a, &entries);
                    open.retain(|l| l.lot != lot && l.lot > closes);
                }
            }
        }
    }
    Replayed { agreed, open }
}

/// Records `entries` in `agreed`, in order.
pub(crate) fn apply(agreed: &mut Agreed, entries: &[Change]) {
    for (path, state) in entries {
        set(agreed, path, *state);
    }
}

fn set(agreed: &mut Agreed, path: &str, state: State) {
    match state {
        Some(Entry::File(v)) => {
            agreed.dirs.remove(path);
            agreed.files.insert(path.to_owned(), v);
        }
        Some(Entry::Dir) => {
            agreed.files.remove(path);
            agreed.dirs.insert(path.to_owned());
        }
        None => {
            agreed.files.remove(path);
            agreed.dirs.remove(path);
        }
    }
}

pub(crate) fn agreed_state(agreed: &Agreed, path: &str) -> State {
    match agreed.files.get(path) {
        Some(v) => Some(Entry::File(*v)),
        None if agreed.dirs.contains(path) => Some(Entry::Dir),
        None => None,
    }
}

pub(crate) fn view_state(view: &View, path: &str) -> State {
    match view.files.get(path) {
        Some(v) => Some(Entry::File(*v)),
        None if view.dirs.contains(path) => Some(Entry::Dir),
        None => None,
    }
}

/// Recovery of interrupted lots, after full scans of both sides (the views as the round
/// reconciles them): every target that both sides hold now is recorded in `agreed` (the
/// action completed, or the same change happened anyway); every other path keeps its
/// entry, so the round decides it again from what it finds. Returns the entries recorded.
///
/// Only the trees are trusted: a target is never recorded unless both scans show it.
pub(crate) fn recover(
    open: &[OpenLot],
    agreed: &mut Agreed,
    windows: &View,
    wsl: &View,
) -> Vec<Change> {
    let mut out = Vec::new();
    for lot in open {
        for (path, target) in &lot.targets {
            if view_state(windows, path) == *target
                && view_state(wsl, path) == *target
                && agreed_state(agreed, path) != *target
            {
                set(agreed, path, *target);
                out.push((path.clone(), *target));
            }
        }
    }
    out
}

/// What a full round's recovery did (see [`recover_lots`]).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Recovery {
    /// The entries recorded, for a progress record of lot `last`.
    pub entries: Vec<Change>,
    /// The newest lot that was open (0: none).
    pub last: u64,
    /// The round's commit closes every open lot up to this id (0: none).
    pub closes: u64,
    /// The lots still open after the commit, oldest first: only those with a target the
    /// scans could not read (the commit also closes the others after `closes`, see
    /// [`StateStore::keep_open`](crate::state::StateStore::keep_open)).
    pub open: Vec<OpenLot>,
}

/// Recovery of the open lots in a full round, after the scans, the identity check and
/// the holding of unreadable paths (see [`recover`]); also decides which lots the round's
/// commit closes. A lot with a target at or below a path a scan could not read (`""`:
/// the whole tree) stays open: that path is held at its agreed entry, so the round could
/// neither confirm nor decide the target, and a later full round that reads it recovers
/// it. Recording a target later is as safe as now: it is recorded only once both scans
/// show it. Every other lot is closed, also those after a lot kept open (a commit record
/// closes the lots up to an id: the store then writes a snapshot instead), so that a
/// path that stays unreadable keeps only its own lots open, not every later one.
pub(crate) fn recover_lots(
    open: Vec<OpenLot>,
    agreed: &mut Agreed,
    windows: &View,
    wsl: &View,
    unreadable: &[&str],
) -> Recovery {
    let entries = recover(&open, agreed, windows, wsl);
    let last = open.last().map_or(0, |l| l.lot);
    let held = |path: &str| {
        unreadable.iter().any(|u| {
            let u = u.trim_end_matches('/');
            u.is_empty()
                || path == u
                || path
                    .strip_prefix(u)
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    };
    let open: Vec<OpenLot> = (open.into_iter())
        .filter(|l| l.targets.iter().any(|(path, _)| held(path)))
        .collect();
    let closes = open.first().map_or(last, |l| l.lot - 1);
    Recovery {
        entries,
        last,
        closes,
        open,
    }
}

/// The entries a round records: every settled path (see `Actions::settled`) whose action
/// did not fail and whose state differs from its agreed entry. Applied to `agreed`, they
/// give [`next_agreed`](crate::reconcile::next_agreed).
pub(crate) fn changes(
    agreed: Option<&Agreed>,
    actions: &Actions,
    failed: &HashSet<String>,
) -> Vec<Change> {
    let empty = Agreed::default();
    let agreed = agreed.unwrap_or(&empty);
    actions
        .settled()
        .iter()
        .filter(|(path, state)| !failed.contains(path) && agreed_state(agreed, path) != *state)
        .cloned()
        .collect()
}

/// Which targets become true during a round, before the peer reports: paths that need
/// no action at all, and paths that only the Windows side changes, once the Windows
/// action that completes them succeeds. The WSL side's outcomes arrive at the end of the
/// round, with the commit.
pub(crate) struct Early {
    /// Targets of the paths only Windows changes.
    windows_only: HashMap<String, State>,
}

impl Early {
    /// Splits `targets` (see [`Intent::targets`]). Returns the tracker and the targets
    /// that are already true (no action on either side).
    pub(crate) fn new(actions: &Actions, targets: &[Change]) -> (Self, Vec<Change>) {
        let [windows, wsl] = touched(actions);
        let mut windows_only = HashMap::new();
        let mut now = Vec::new();
        for (path, state) in targets {
            match (windows.contains(path.as_str()), wsl.contains(path.as_str())) {
                (false, false) => now.push((path.clone(), *state)),
                (true, false) => {
                    windows_only.insert(path.clone(), *state);
                }
                _ => {}
            }
        }
        (Self { windows_only }, now)
    }

    fn target(&self, path: &str) -> Option<State> {
        self.windows_only.get(path).copied()
    }

    /// The targets completed by the Windows steps before copies (displacements, moves,
    /// folder removals and creations), from their outcomes. A path with a failed step is
    /// left to the commit, even if a later step (a folder creation, a copy) succeeds: the
    /// journal records no entry that the round's commit would not record.
    pub(crate) fn after_apply(&mut self, actions: &Actions, applied: &Applied) -> Vec<Change> {
        let mut blocked: HashSet<&str> = HashSet::new();
        for (d, reply) in actions.displace_windows.iter().zip(&applied.displaced) {
            if !matches!(reply, DisplaceReply::Moved(_) | DisplaceReply::Gone) {
                blocked.insert(&d.path);
            }
        }
        for (m, reply) in actions.move_windows.iter().zip(&applied.moved) {
            if *reply != MoveReply::Moved {
                blocked.extend([m.from.as_str(), m.to.as_str()]);
            }
        }
        let steps = (actions.rmdir_windows.iter().zip(&applied.rmdir))
            .chain(actions.mkdir_windows.iter().zip(&applied.mkdir));
        for (path, outcome) in steps {
            if outcome.is_some() {
                blocked.insert(path);
            }
        }
        // A step without an outcome (the apply stopped) did not happen either.
        let unreported = (actions
            .displace_windows
            .iter()
            .skip(applied.displaced.len()))
        .map(|d| d.path.as_str())
        .chain(
            (actions.move_windows.iter().skip(applied.moved.len()))
                .flat_map(|m| [m.from.as_str(), m.to.as_str()]),
        )
        .chain(
            (actions.rmdir_windows.iter().skip(applied.rmdir.len()))
                .chain(actions.mkdir_windows.iter().skip(applied.mkdir.len()))
                .map(String::as_str),
        );
        blocked.extend(unreported);
        let mut out = Vec::new();
        let mut done = |path: &str, state: State| {
            if !blocked.contains(path) && self.target(path) == Some(state) {
                out.push((path.to_owned(), state));
            }
        };
        for (d, reply) in actions.displace_windows.iter().zip(&applied.displaced) {
            if matches!(reply, DisplaceReply::Moved(_) | DisplaceReply::Gone) {
                done(&d.path, None);
            }
        }
        for (m, reply) in actions.move_windows.iter().zip(&applied.moved) {
            if *reply == MoveReply::Moved
                && self.target(&m.from) == Some(None)
                && self.target(&m.to) == Some(Some(Entry::File(m.expected)))
            {
                done(&m.from, None);
                done(&m.to, Some(Entry::File(m.expected)));
            }
        }
        for (path, outcome) in actions.rmdir_windows.iter().zip(&applied.rmdir) {
            if outcome.is_none() {
                done(path, None);
            }
        }
        for (path, outcome) in actions.mkdir_windows.iter().zip(&applied.mkdir) {
            if outcome.is_none() {
                done(path, Some(Entry::Dir));
            }
        }
        for path in blocked {
            self.windows_only.remove(path);
        }
        out
    }

    /// The target completed by a file copied to Windows at `path` (published).
    pub(crate) fn after_pull(&self, path: &str) -> Option<Change> {
        match self.target(path) {
            Some(Some(Entry::File(v))) => Some((path.to_owned(), Some(Entry::File(v)))),
            _ => None,
        }
    }
}

/// Every path an action writes or removes, per side (`[Windows, WSL]`).
fn touched(a: &Actions) -> [HashSet<&str>; 2] {
    let mut out = [HashSet::new(), HashSet::new()];
    for (s, (displace, moves, rmdir, mkdir, copies)) in [
        (
            &a.displace_windows,
            &a.move_windows,
            &a.rmdir_windows,
            &a.mkdir_windows,
            &a.pull,
        ),
        (
            &a.displace_wsl,
            &a.move_wsl,
            &a.rmdir_wsl,
            &a.mkdir_wsl,
            &a.push,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let set = &mut out[s];
        set.extend(displace.iter().map(|d| d.path.as_str()));
        set.extend(moves.iter().flat_map(|m| [m.from.as_str(), m.to.as_str()]));
        set.extend(rmdir.iter().map(String::as_str));
        set.extend(mkdir.iter().map(String::as_str));
        set.extend(copies.iter().map(|(p, _)| p.as_str()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(n: u8) -> Version {
        Version {
            len: u64::from(n),
            hash: [n; 32],
        }
    }

    fn file(n: u8) -> State {
        Some(Entry::File(v(n)))
    }

    fn intent(targets: &[(&str, State)]) -> Record {
        Record::Intent(Intent {
            first: false,
            mass_approved: true,
            summary: Summary {
                displace: [1, 2],
                moves: [3, 4],
                rmdir: [5, 6],
                mkdir: [7, 8],
                copies: [9, u32::MAX],
            },
            targets: targets.iter().map(|(p, s)| (p.to_string(), *s)).collect(),
        })
    }

    fn sample() -> Vec<Record> {
        vec![
            intent(&[("a", file(1)), ("dir", Some(Entry::Dir)), ("gone", None)]),
            Record::Progress {
                lot: 1,
                entries: vec![("a".into(), file(1))],
            },
            Record::Commit {
                lot: 1,
                closes: 0,
                entries: vec![("dir".into(), Some(Entry::Dir)), ("gone".into(), None)],
            },
            Record::Commit {
                lot: 0,
                closes: 0,
                entries: vec![("é/文件".into(), file(7))],
            },
        ]
    }

    /// A journal holding `records`, numbered from `first`.
    fn journal(first: u64, records: &[Record]) -> Vec<u8> {
        let mut out = HEADER.to_vec();
        for (i, r) in records.iter().enumerate() {
            out.extend_from_slice(&encode(first + i as u64, r));
        }
        out
    }

    fn numbered(first: u64, records: &[Record]) -> Vec<(u64, Record)> {
        records
            .iter()
            .enumerate()
            .map(|(i, r)| (first + i as u64, r.clone()))
            .collect()
    }

    #[test]
    fn records_round_trip() {
        let bytes = journal(1, &sample());
        let d = decode(&bytes, 0).unwrap();
        assert_eq!(d.records, numbered(1, &sample()));
        assert_eq!(d.end, bytes.len() as u64);
        assert_eq!(d.last_seq, 4);
        assert_eq!(d.stop, None);
    }

    #[test]
    fn a_torn_tail_is_ignored_at_every_length() {
        let records = sample();
        let bytes = journal(1, &records);
        let mut ends = vec![HEADER.len()];
        for (i, r) in records.iter().enumerate() {
            ends.push(ends[i] + encode(i as u64 + 1, r).len());
        }
        for len in HEADER.len()..bytes.len() {
            let d = decode(&bytes[..len], 0).unwrap();
            let complete = ends.iter().filter(|&&e| e <= len).count() - 1;
            assert_eq!(d.records, numbered(1, &records[..complete]), "length {len}");
            let at_boundary = ends.contains(&len);
            assert_eq!(d.stop.is_none(), at_boundary, "length {len}: {:?}", d.stop);
            if !at_boundary {
                assert_eq!(d.stop, Some(Stop::Torn), "length {len}");
            }
            let expected_end = if complete == 0 {
                if len == HEADER.len() { HEADER.len() } else { 0 }
            } else {
                ends[complete]
            };
            assert_eq!(d.end, expected_end as u64, "length {len}");
            // A cut write never held a number in use: nothing more is counted.
            assert_eq!(d.last_seq, complete as u64, "length {len}");
            assert_eq!(d.raw_end, ends[complete] as u64, "length {len}");
        }
    }

    #[test]
    fn numbers_past_a_damaged_record_are_never_reused() {
        let records = sample();
        let bytes = journal(1, &records);
        let mut ends = vec![HEADER.len()];
        for (i, r) in records.iter().enumerate() {
            ends.push(ends[i] + encode(i as u64 + 1, r).len());
        }
        // Damage in the checksum or body of record 2: reading stops there, but the
        // records after it are walked to count their numbers.
        for i in ends[1] + 4..ends[2] {
            let mut damaged = bytes.clone();
            damaged[i] ^= 0x01;
            let d = decode(&damaged, 0).unwrap();
            assert_eq!(d.records, numbered(1, &records[..1]), "byte {i}");
            assert_eq!(d.stop, Some(Stop::Checksum), "byte {i}");
            assert_eq!((d.last_seq, d.raw_end), (4, bytes.len() as u64), "byte {i}");
            // The next write truncates after record 1.
            assert_eq!(d.end, ends[1] as u64);
        }
        // Damage in the last record: a cut write, its number was never handed out.
        let mut damaged = bytes.clone();
        damaged[ends[3] + 40] ^= 0x01;
        let d = decode(&damaged, 0).unwrap();
        assert_eq!((d.last_seq, d.raw_end), (3, ends[3] as u64));
        // A gap: the records after it count too.
        let mut gap = journal(1, &records[..2]);
        gap.extend_from_slice(&encode(7, &records[2]));
        assert_eq!(decode(&gap, 0).unwrap().last_seq, 7);
        // An unreadable header: as many numbers as the file could hold records.
        let mut header = bytes.clone();
        header[0] = b'X';
        let d = decode(&header, 10).unwrap();
        assert_eq!(d.stop, Some(Stop::Header));
        assert!(d.last_seq >= 10 + records.len() as u64, "{}", d.last_seq);
        assert_eq!(d.raw_end, 0);
    }

    #[test]
    fn sequence_numbers_out_of_range_are_damage_not_overflow() {
        for seq in [MAX_SEQ + 1, u64::MAX] {
            let mut bytes = HEADER.to_vec();
            bytes.extend_from_slice(&encode(seq, &sample()[0]));
            let d = decode(&bytes, 0).unwrap();
            assert_eq!((d.records.len(), d.stop), (0, Some(Stop::Malformed)));
            assert_eq!(
                d.last_seq, 1,
                "one number counted for the unreadable record"
            );
            // A snapshot claiming more is capped.
            let d = decode(&bytes, u64::MAX).unwrap();
            assert!(d.last_seq <= MAX_SEQ);
        }
        // A record naming a lot out of range does not parse either.
        let mut bytes = HEADER.to_vec();
        bytes.extend_from_slice(&encode(
            1,
            &Record::Commit {
                lot: u64::MAX,
                closes: 0,
                entries: Vec::new(),
            },
        ));
        assert_eq!(decode(&bytes, 0).unwrap().stop, Some(Stop::Malformed));
    }

    #[test]
    fn a_bad_checksum_stops_reading_there() {
        let records = sample();
        let bytes = journal(1, &records);
        let second = HEADER.len() + encode(1, &records[0]).len();
        // Flip a byte in every position of the second record: the first survives alone.
        let len2 = encode(2, &records[1]).len();
        for i in second..second + len2 {
            let mut damaged = bytes.clone();
            damaged[i] ^= 0x40;
            let d = decode(&damaged, 0).unwrap();
            assert_eq!(d.records, numbered(1, &records[..1]), "byte {i}");
            assert!(
                matches!(d.stop, Some(Stop::Checksum | Stop::Torn)),
                "byte {i}: {:?}",
                d.stop
            );
            assert_eq!(d.end, second as u64);
        }
    }

    #[test]
    fn a_sequence_gap_stops_reading_there() {
        let records = sample();
        let mut bytes = journal(1, &records[..2]);
        bytes.extend_from_slice(&encode(4, &records[2]));
        let d = decode(&bytes, 0).unwrap();
        assert_eq!(d.records, numbered(1, &records[..2]));
        assert_eq!(
            d.stop,
            Some(Stop::Gap {
                expected: 3,
                found: 4
            })
        );
        // The first record after the snapshot must follow it.
        let d = decode(&journal(5, &records), 3).unwrap();
        assert!(d.records.is_empty());
        assert_eq!(
            d.stop,
            Some(Stop::Gap {
                expected: 4,
                found: 5
            })
        );
        assert_eq!(d.end, 0, "started again");
    }

    #[test]
    fn records_already_in_the_snapshot_are_skipped() {
        let records = sample();
        let bytes = journal(1, &records);
        let d = decode(&bytes, 2).unwrap();
        assert_eq!(d.records, numbered(3, &records[2..]));
        assert_eq!(d.last_seq, 4);
        // Everything in the snapshot: the journal starts again.
        let d = decode(&bytes, 4).unwrap();
        assert!(d.records.is_empty());
        assert_eq!((d.end, d.last_seq, d.stop), (0, 4, None));
    }

    #[test]
    fn a_newer_version_is_refused_and_other_headers_are_ignored() {
        let mut bytes = journal(1, &sample());
        bytes[7] = VERSION + 1;
        assert_eq!(
            decode(&bytes, 0),
            Err(Newer {
                version: VERSION + 1,
                supported: VERSION
            })
        );
        bytes[7] = 0;
        assert_eq!(decode(&bytes, 0).unwrap().stop, Some(Stop::Header));
        bytes[0] = b'X';
        bytes[7] = 9;
        let d = decode(&bytes, 0).unwrap();
        assert_eq!((d.records.len(), d.end, d.stop), (0, 0, Some(Stop::Header)));
        assert_eq!(decode(b"JUML", 0).unwrap().stop, Some(Stop::Header));
        assert_eq!(decode(b"", 0).unwrap(), Decoded::default());
        let empty = decode(&HEADER, 0).unwrap();
        assert_eq!((empty.end, empty.stop), (HEADER.len() as u64, None));
    }

    #[test]
    fn hostile_records_with_a_valid_checksum_stop_reading() {
        let seal = |body: Vec<u8>| {
            let len = (body.len() as u32).to_le_bytes();
            let mut out = HEADER.to_vec();
            out.extend_from_slice(&len);
            out.extend_from_slice(checksum(&len, &body).as_bytes());
            out.extend_from_slice(&body);
            out
        };
        let progress = |entries: &[u8]| {
            let mut b = 1u64.to_le_bytes().to_vec();
            b.push(KIND_PROGRESS);
            b.extend_from_slice(&1u64.to_le_bytes());
            b.extend_from_slice(entries);
            b
        };
        let mut huge = u64::MAX.to_le_bytes().to_vec();
        huge.extend_from_slice(&[0; 8]);
        let mut cases = vec![progress(&huge)];
        for bad in ["../x", ".git/config", ".jumelle/id", "a//b", ""] {
            let mut e = 1u64.to_le_bytes().to_vec();
            put_path(&mut e, bad);
            e.push(0);
            cases.push(progress(&e));
        }
        let mut bad_state = 1u64.to_le_bytes().to_vec();
        put_path(&mut bad_state, "a");
        bad_state.push(3);
        cases.push(progress(&bad_state));
        let mut trailing = progress(&0u64.to_le_bytes());
        trailing.push(0);
        cases.push(trailing);
        let mut unknown = 1u64.to_le_bytes().to_vec();
        unknown.push(9);
        cases.push(unknown);
        let mut zero_seq = progress(&0u64.to_le_bytes());
        zero_seq[..8].copy_from_slice(&0u64.to_le_bytes());
        cases.push(zero_seq);
        let mut flags = 1u64.to_le_bytes().to_vec();
        flags.extend_from_slice(&[KIND_INTENT, 4]);
        flags.extend_from_slice(&[0; 48]);
        cases.push(flags);
        for (i, body) in cases.into_iter().enumerate() {
            let d = decode(&seal(body), 0).unwrap();
            assert_eq!(
                (d.records.len(), d.stop),
                (0, Some(Stop::Malformed)),
                "case {i}"
            );
        }
        // A length that does not fit is a torn record, not an allocation.
        let mut bytes = HEADER.to_vec();
        bytes.extend_from_slice(&u32::MAX.to_le_bytes());
        bytes.extend_from_slice(&[0; 40]);
        assert_eq!(decode(&bytes, 0).unwrap().stop, Some(Stop::Torn));
    }

    fn agreed(files: &[(&str, u8)], dirs: &[&str]) -> Agreed {
        Agreed {
            files: files.iter().map(|(p, n)| (p.to_string(), v(*n))).collect(),
            dirs: dirs.iter().map(|d| d.to_string()).collect(),
        }
    }

    #[test]
    fn replay_applies_entries_and_tracks_open_lots() {
        let base = agreed(&[("a", 0), ("gone", 0)], &[]);
        let replayed = replay(Some(base.clone()), Vec::new(), numbered(1, &sample()));
        assert_eq!(
            replayed.agreed,
            Some(agreed(&[("a", 1), ("é/文件", 7)], &["dir"]))
        );
        assert!(replayed.open.is_empty());

        // Interrupted after its progress: the lot stays open, the progress counts.
        let replayed = replay(Some(base.clone()), Vec::new(), numbered(1, &sample()[..2]));
        assert_eq!(replayed.agreed, Some(agreed(&[("a", 1), ("gone", 0)], &[])));
        assert_eq!(replayed.open.len(), 1);
        assert_eq!(replayed.open[0].lot, 1);
        assert_eq!(replayed.open[0].targets.len(), 3);

        // A later round's commit closes it.
        let mut records = sample()[..2].to_vec();
        records.push(Record::Commit {
            lot: 0,
            closes: 1,
            entries: vec![],
        });
        assert!(
            replay(Some(base.clone()), Vec::new(), numbered(1, &records))
                .open
                .is_empty()
        );

        // An interrupted first sync forgets the state; no snapshot ignores entries.
        let first = Record::Intent(Intent {
            first: true,
            ..Intent::default()
        });
        let replayed = replay(
            Some(base),
            Vec::new(),
            numbered(1, &[first, sample()[1].clone()]),
        );
        assert_eq!(replayed.agreed, None);
        assert!(replayed.open.is_empty());
        assert_eq!(
            replay(None, Vec::new(), numbered(1, &sample())).agreed,
            None
        );
    }

    #[test]
    fn recovery_records_only_targets_both_sides_hold() {
        let view = |files: &[(&str, u8)], dirs: &[&str]| View {
            files: files.iter().map(|(p, n)| (p.to_string(), v(*n))).collect(),
            dirs: dirs.iter().map(|d| d.to_string()).collect(),
        };
        let open = [OpenLot {
            lot: 3,
            summary: Summary::default(),
            targets: vec![
                ("copied".into(), file(2)),
                ("half".into(), file(2)),
                ("deleted".into(), None),
                ("made".into(), Some(Entry::Dir)),
                ("edited-after".into(), file(2)),
            ],
        }];
        let mut a = agreed(
            &[
                ("copied", 1),
                ("half", 1),
                ("deleted", 1),
                ("edited-after", 1),
            ],
            &[],
        );
        let windows = view(
            &[("copied", 2), ("half", 2), ("edited-after", 2)],
            &["made"],
        );
        let wsl = view(&[("copied", 2), ("edited-after", 9)], &["made"]);
        let done = recover(&open, &mut a, &windows, &wsl);
        assert_eq!(
            done,
            vec![
                ("copied".into(), file(2)),
                ("deleted".into(), None),
                ("made".into(), Some(Entry::Dir)),
            ]
        );
        assert_eq!(
            a,
            agreed(
                &[("copied", 2), ("half", 1), ("edited-after", 1)],
                &["made"]
            )
        );
        // Idempotent.
        assert!(recover(&open, &mut a, &windows, &wsl).is_empty());
    }

    #[test]
    fn lots_with_targets_a_scan_could_not_read_stay_open() {
        let lot = |lot: u64, paths: &[&str]| OpenLot {
            lot,
            summary: Summary::default(),
            targets: paths.iter().map(|p| (p.to_string(), file(2))).collect(),
        };
        let open = vec![lot(3, &["a"]), lot(5, &["d/x", "b"]), lot(8, &["c"])];
        // Both sides hold every target: all recorded, all closed.
        let both = View {
            files: ["a", "b", "c", "d/x"]
                .iter()
                .map(|p| (p.to_string(), v(2)))
                .collect(),
            dirs: ["d".to_owned()].into_iter().collect(),
        };
        let mut a = Agreed::default();
        let r = recover_lots(open.clone(), &mut a, &both, &both, &[]);
        assert_eq!((r.entries.len(), r.last, r.closes), (4, 8, 8));
        assert!(r.open.is_empty());
        // "d" could not be read: lot 5 and every later lot stay open; lot 3 is closed.
        for unreadable in [&["d"][..], &["d/"], &["d/x"]] {
            let r = recover_lots(
                open.clone(),
                &mut Agreed::default(),
                &both,
                &both,
                unreadable,
            );
            assert_eq!((r.last, r.closes), (8, 4), "{unreadable:?}");
            assert_eq!(r.open, open[1..2].to_vec());
        }
        // Review finding: lots after one kept open used to stay open too, all their
        // targets carried in every snapshot and checked again every full round, for as
        // long as the path stayed unreadable (a WSL folder made unreadable, then rounds
        // interrupted). Only the lots with a target there stay open.
        let mut more = open.clone();
        more.extend((10..20).map(|n| lot(n, &["e"])));
        more.push(lot(21, &["d/y"]));
        let r = recover_lots(more.clone(), &mut Agreed::default(), &both, &both, &["d"]);
        assert_eq!((r.last, r.closes), (21, 4));
        assert_eq!(r.open, vec![more[1].clone(), more[13].clone()]);
        // A sibling with the same prefix is not below it.
        let r = recover_lots(
            open.clone(),
            &mut Agreed::default(),
            &both,
            &both,
            &["d/xy", "b2"],
        );
        assert!(r.open.is_empty());
        // The whole tree unreadable: nothing recovered, nothing closed.
        let agreed_only = View::default();
        let mut a = Agreed::default();
        let r = recover_lots(open.clone(), &mut a, &agreed_only, &agreed_only, &[""]);
        assert_eq!((r.entries.len(), r.closes), (0, 2));
        assert_eq!(r.open, open);
        // No open lot.
        assert_eq!(
            recover_lots(Vec::new(), &mut a, &both, &both, &[""]),
            Recovery::default()
        );
    }
}
