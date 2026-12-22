//! Entry points for the fuzz targets of `fuzz/`, compiled only with the `fuzzing`
//! feature. Not a stable API.
//!
//! Each function feeds arbitrary bytes to one decoder the controller runs on data it does
//! not trust (what the peer sends, the files it keeps in `%LOCALAPPDATA%`), followed by
//! the checks the controller applies to the result. None of them may panic, hang or
//! allocate without bound, whatever the input.

use crate::{
    PendingDecisions, SyncOptions,
    decisions::{self, Decisions},
    journal::{self, Intent, OpenLot, Record, Summary},
    protocol::{DisplaceOutcome, Failure, MoveOutcome, Reply, RestoreReply, WireKept},
    reconcile::{Agreed, Entry},
    reconcile::{Displace, Store},
    scan::HashCache,
    scope::Scope,
    session::{peer_kept, receive_manifest},
    settle::View,
    settle::{peer_displaced, peer_failures, peer_moved},
    state::{MemDisk, Saved, StateStore, decode_snapshot, encode_snapshot, snapshot_id},
    tree::Version,
    wire::{FrameReader, check_magic, check_magic_or_message},
};
use std::io;

fn reader(data: &[u8]) -> FrameReader {
    FrameReader::new(Box::new(io::Cursor::new(data.to_vec())))
}

/// What a peer sends during one round, after its magic: reply, identity, manifest
/// (files, folders, skips), then the outcomes of a plan made from that manifest
/// (displacements, moves, folder removals and creations, received files). The first byte
/// chooses a full or a targeted round.
pub fn peer_round(data: &[u8]) {
    let Some((&mode, data)) = data.split_first() else {
        return;
    };
    let mut r = reader(data);
    let options = SyncOptions::default()
        .max_entries(4096)
        .max_file_size(1 << 20);
    let mut scope = Scope::default();
    scope.shallow.insert(String::new());
    scope.deep.insert("a".into());
    let scope = (mode & 1 == 1).then_some(&scope);
    let Ok(remote) = receive_manifest(&mut r, &options, scope) else {
        return;
    };
    let planned: Vec<Displace> = remote
        .files
        .iter()
        .take(16)
        .enumerate()
        .map(|(i, (path, v))| Displace {
            path: path.clone(),
            expected: *v,
            store: if i % 2 == 0 {
                Store::Trash
            } else {
                Store::Conflicts
            },
        })
        .collect();
    let Ok(displaced) = r.list::<DisplaceOutcome>(planned.len()) else {
        return;
    };
    let _ = peer_displaced(displaced, &planned);
    let Ok(moved) = r.list::<MoveOutcome>(8) else {
        return;
    };
    let _ = peer_moved(moved, 8);
    for _ in 0..3 {
        let Ok(failed) = r.list::<Failure>(8) else {
            return;
        };
        let _ = peer_failures(failed, 8);
    }
}

/// What a peer answers to `jumelle restore`: a reply and its list of kept versions, then
/// the reply to a restore request.
pub fn peer_restore(data: &[u8]) {
    let mut r = reader(data);
    if let Ok(Reply::Ready) = r.message::<Reply>()
        && let Ok(listed) = r.list::<WireKept>(4096)
    {
        let _ = peer_kept(listed.clone(), None);
        let _ = peer_kept(listed, Some("a/b"));
    }
    let _ = r.message::<RestoreReply>();
}

/// The peer's magic, then hint and pong frames as an idle controller reads them.
pub fn peer_idle(data: &[u8]) {
    if let Some((hello, rest)) = data.split_first_chunk::<8>() {
        let _ = check_magic(hello);
        // As the controller reads it: a wsl.exe message in place of the magic.
        let _ = check_magic_or_message(hello, &mut &rest[..]);
        let mut r = reader(rest);
        for _ in 0..64 {
            if r.idle().is_err() {
                break;
            }
        }
        let _ = r.take_hints();
    }
}

/// The agreed state and hash cache files. The input is used as is, and also as a body
/// whose checksum is appended, so the fuzzer reaches the parsers behind the checksum.
pub fn saved_files(data: &[u8]) {
    let mut sealed = data.to_vec();
    sealed.extend_from_slice(blake3::hash(data).as_bytes());
    for bytes in [data, &sealed[..]] {
        let _ = Saved::decode(bytes);
        let _ = HashCache::decode(bytes);
    }
}

/// What waits for the user (`<pair>.decisions`, ADR 0017). The input is used as is, and
/// also with its checksum appended, so the fuzzer reaches the parser behind it; what
/// decodes must encode back to the same bytes (a file of an older format, version 1 or 2,
/// to a current one that decodes the same), and is used as the controller uses it: every
/// id it was issued names a lot to approve, with the mode rule.
pub fn decisions_files(data: &[u8]) {
    let mut sealed = data.to_vec();
    sealed.extend_from_slice(blake3::hash(data).as_bytes());
    for bytes in [data, &sealed[..]] {
        let Ok(Some(found)) = Decisions::decode(bytes) else {
            continue;
        };
        if bytes.get(7) == Some(&decisions::VERSION) {
            assert_eq!(found.encode(), bytes, "decisions decode is not canonical");
        } else {
            let again = found.encode();
            assert_eq!(again.get(7), Some(&decisions::VERSION));
            assert_eq!(
                Decisions::decode(&again),
                Ok(Some(found.clone())),
                "an older decisions file is not rewritten as read"
            );
        }
        let _ = PendingDecisions::from(&found);
        if let Some(lot) = &found.held {
            let _ = lot.approved();
            for &n in &lot.issued {
                if let Ok(at) = found.waiting_lot(n) {
                    assert!(at.paths.iter().all(|p| p.since <= n));
                    let _ = decisions::mode_refuses(&at, crate::Direction::ToWindows);
                }
            }
        }
        for f in found.frozen.values() {
            let _ = f.id();
        }
    }
}

/// A well-formed decisions file without its checksum (see [`decisions_files`]).
pub fn sample_decisions() -> Vec<u8> {
    let bytes = decisions::sample().encode();
    bytes[..bytes.len() - 32].to_vec()
}

/// A well-formed decisions file of the previous format (version 1, deletions only),
/// without its checksum.
pub fn sample_decisions_v1() -> Vec<u8> {
    decisions::sample_v1().1
}

/// A well-formed decisions file of version 2 (overwrites, no `since`), without its
/// checksum.
pub fn sample_decisions_v2() -> Vec<u8> {
    decisions::sample_v2().1
}

/// The journal of the agreed state (and a snapshot). The first byte is the sequence
/// number the snapshot is said to include; the rest is read as a journal, as is and after
/// a journal header, then replayed on a small state and recovered against it, as the
/// controller does when it opens a pair's state.
pub fn journal_files(data: &[u8]) {
    let _ = decode_snapshot(data);
    let (seq, rest) = match data.split_first() {
        Some((first, rest)) => (u64::from(*first), rest),
        None => (0, data),
    };
    let mut headed = journal::header(&[0; 32]).to_vec();
    headed.extend_from_slice(rest);
    for bytes in [rest, &headed[..]] {
        let Ok(decoded) = journal::decode(bytes, seq) else {
            continue;
        };
        let base = Agreed {
            files: [(
                "a".to_owned(),
                Version {
                    len: 1,
                    hash: [1; 32],
                },
            )]
            .into_iter()
            .collect(),
            dirs: ["d".to_owned()].into_iter().collect(),
        };
        let replayed = journal::replay(Some(base), Vec::new(), decoded.records);
        if let Some(mut agreed) = replayed.agreed {
            let view = View {
                files: agreed.files.clone(),
                dirs: agreed.dirs.clone(),
            };
            let open: Vec<OpenLot> = replayed.open;
            let _ = journal::recover(&open, &mut agreed, &view, &view);
        }
    }
}

/// A pair's snapshot and journal opened as the controller opens them ([`StateStore`] on
/// an in-memory disk), then one round written and the state read back again: it must
/// read back exactly as written. The first byte chooses the files:
///
/// * bit 0 clear: raw files. Two bytes give the snapshot's length; the snapshot (sealed
///   with its checksum if bit 1 is set, so that the parser behind it is reached) and the
///   journal follow as they are.
/// * bit 0 set: a valid snapshot that includes sequence number `byte 1 × 2^(byte 2 % 64)`
///   (at most a little past `MAX_SEQ`), holding an open lot (bit 1), in format 2 (bit 2),
///   with the decisions file of [`sample_decisions`] (bit 3). Its journal names it (or has
///   a format-1 header, bit 4); its records are the rest of the input read as `u16 length
///   | body` chunks, each sealed with its checksum so that the record parser is reached,
///   and a raw tail (bit 5) for a torn or damaged end.
pub fn state_files(data: &[u8]) {
    let Some((&mode, rest)) = data.split_first() else {
        return;
    };
    let disk = if mode & 1 == 0 {
        let Some((len, rest)) = rest.split_first_chunk::<2>() else {
            return;
        };
        let (snapshot, journal) =
            rest.split_at(usize::from(u16::from_le_bytes(*len)).min(rest.len()));
        let mut snapshot = snapshot.to_vec();
        if mode & 2 != 0 {
            let checksum = *blake3::hash(&snapshot).as_bytes();
            snapshot.extend_from_slice(&checksum);
        }
        MemDisk {
            snapshot: Some(snapshot),
            journal: (!journal.is_empty()).then(|| journal.to_vec()),
            ..MemDisk::default()
        }
    } else {
        let Some((&[count, shift], mut rest)) = rest.split_first_chunk::<2>() else {
            return;
        };
        let seq = u64::from(count)
            .checked_shl(u32::from(shift % 64))
            .unwrap_or(u64::MAX);
        let seq = seq.min(journal::MAX_SEQ + 2);
        let open: Vec<OpenLot> = (mode & 2 != 0 && seq > 0)
            .then(|| OpenLot {
                lot: seq,
                summary: Summary::default(),
                targets: vec![("a".into(), None), ("n/x".into(), Some(Entry::Dir))],
            })
            .into_iter()
            .collect();
        let mut snapshot = encode_snapshot(&sample_saved(), seq, &open);
        if mode & 4 != 0 {
            // Format 2: no open lots.
            snapshot = encode_snapshot(&sample_saved(), seq, &[]);
            snapshot.truncate(snapshot.len() - 32 - 8);
            snapshot[7] = 2;
            let checksum = *blake3::hash(&snapshot).as_bytes();
            snapshot.extend_from_slice(&checksum);
        }
        let mut journal = if mode & 16 != 0 {
            b"JUMLJN\x00\x01".to_vec()
        } else {
            journal::header(&snapshot_id(Some(&snapshot))).to_vec()
        };
        while let Some((len, tail)) = rest.split_first_chunk::<2>() {
            let (body, tail) = tail.split_at(usize::from(u16::from_le_bytes(*len)).min(tail.len()));
            let len = (body.len() as u32).to_le_bytes();
            journal.extend_from_slice(&len);
            let mut h = blake3::Hasher::new();
            h.update(&len);
            h.update(body);
            journal.extend_from_slice(h.finalize().as_bytes());
            journal.extend_from_slice(body);
            rest = tail;
            if mode & 32 != 0 && rest.len() < 8 {
                journal.extend_from_slice(rest);
                break;
            }
        }
        let decisions = (mode & 8 != 0).then(|| {
            let mut d = sample_decisions();
            let checksum = *blake3::hash(&d).as_bytes();
            d.extend_from_slice(&checksum);
            d
        });
        MemDisk {
            snapshot: Some(snapshot),
            journal: Some(journal),
            decisions,
            ..MemDisk::default()
        }
    };
    round_trip(disk);
}

/// The state of the `state_files` snapshots.
fn sample_saved() -> Saved {
    Saved {
        agreed: Agreed {
            files: [(
                "a".to_owned(),
                Version {
                    len: 1,
                    hash: [1; 32],
                },
            )]
            .into_iter()
            .collect(),
            dirs: ["d".to_owned(), "n".to_owned()].into_iter().collect(),
        },
        windows_id: [1; 16],
        wsl_id: [2; 16],
    }
}

/// Opens `disk`, writes a round (a first sync without state), and reads it back.
fn round_trip(disk: MemDisk) {
    let Ok((mut store, loaded)) = StateStore::open(disk) else {
        return;
    };
    let Ok(_) = store.load_decisions(loaded.saved.is_some()) else {
        return;
    };
    let floor = store.next_seq();
    for lot in &loaded.open {
        assert!(lot.lot < floor, "open lot {} not below {floor}", lot.lot);
    }
    let (first, base, next, entries) = match loaded.saved {
        Some(saved) => {
            let entries = vec![("fz".to_owned(), Some(Entry::Dir)), ("a".to_owned(), None)];
            let mut next = saved.clone();
            journal::apply(&mut next.agreed, &entries);
            (false, Some(saved), next, entries)
        }
        None => (true, None, sample_saved(), Vec::new()),
    };
    let intent = Intent {
        first,
        targets: entries.clone(),
        ..Intent::default()
    };
    // Refused only when the numbers are exhausted.
    let Ok(lot) = store.begin(base.as_ref(), intent, &[]) else {
        assert!(floor > journal::MAX_SEQ, "intent refused at {floor}");
        return;
    };
    assert!(lot >= floor, "lot {lot} reuses a number below {floor}");
    let closes = loaded.open.last().map_or(0, |l| l.lot);
    store
        .commit(first, Some(lot), closes, &entries, &next)
        .expect("an in-memory commit");
    let (again, back) = StateStore::open(store.into_disk()).expect("readable again");
    assert_eq!(back.saved, Some(next), "read back differs");
    assert!(back.open.is_empty(), "lots left open: {:?}", back.open);
    assert!(again.next_seq() > lot);
}

/// A seed for `state_files`: a paired snapshot (sequence 3, an open lot) and a journal of
/// a progress and a commit record.
pub fn sample_state_files() -> Vec<u8> {
    let mut out = vec![1 | 2, 3, 0];
    let records = [
        Record::Progress {
            lot: 3,
            entries: vec![("a".into(), None)],
        },
        Record::Commit {
            lot: 0,
            closes: 3,
            entries: vec![("n/x".into(), Some(Entry::Dir))],
        },
    ];
    for (i, r) in records.iter().enumerate() {
        let encoded = journal::encode(4 + i as u64, r);
        // Without the length and checksum, which `state_files` adds back.
        let body = &encoded[36..];
        out.extend_from_slice(&(body.len() as u16).to_le_bytes());
        out.extend_from_slice(body);
    }
    out
}

/// A well-formed journal, without its header: a starting point for the fuzzer's corpus
/// and for the mutation test below (its first byte is the snapshot sequence, 0).
pub fn sample_journal() -> Vec<u8> {
    let file = |n: u8| {
        Some(Entry::File(Version {
            len: 3,
            hash: [n; 32],
        }))
    };
    let records = [
        Record::Intent(Intent {
            first: false,
            mass_approved: false,
            summary: Summary::default(),
            targets: vec![
                ("a".into(), file(2)),
                ("d".into(), None),
                ("n/x".into(), file(3)),
            ],
        }),
        Record::Progress {
            lot: 1,
            entries: vec![("a".into(), file(2))],
        },
        Record::Commit {
            lot: 1,
            closes: 0,
            entries: vec![("d".into(), None), ("n".into(), Some(Entry::Dir))],
        },
    ];
    let mut out = vec![0];
    for (i, r) in records.iter().enumerate() {
        out.extend_from_slice(&journal::encode(i as u64 + 1, r));
    }
    out
}

/// A well-formed round as a peer sends it, after its magic: a starting point for the
/// fuzzer's corpus and for the mutation test below. The first byte selects a full round.
pub fn sample_peer_round() -> Vec<u8> {
    use crate::{
        Side, SkipReason, Skipped,
        protocol::{DisplaceReply, Identity, MoveReply},
        tree::Version,
        wire::SharedWriter,
    };
    let out = Capture::default();
    let w = SharedWriter::new(Box::new(out.clone()));
    let v = |n: u8| Version {
        len: u64::from(n),
        hash: [n; 32],
    };
    let steps = || -> io::Result<()> {
        w.message(&Reply::Ready)?;
        w.message(&Identity::Present([7; 16]))?;
        w.list(&[("a/x".to_owned(), v(1)), ("b".to_owned(), v(2))])?;
        w.list(&["a".to_owned(), "e".to_owned()])?;
        w.list(&[Skipped::new("l", Side::Wsl, SkipReason::Symlink, "link")])?;
        w.list::<DisplaceOutcome>(&[
            (
                0,
                DisplaceReply::Moved(".jumelle/trash/20261214T153012Z-3fa9/a/x".into()),
            ),
            (
                1,
                DisplaceReply::Failed(SkipReason::Changed, "changed".into()),
            ),
        ])?;
        w.list::<MoveOutcome>(&[(0, MoveReply::Moved), (3, MoveReply::Unexpected)])?;
        for _ in 0..3 {
            w.list::<Failure>(&[(2, SkipReason::Io, "denied".into())])?;
        }
        Ok(())
    };
    let _ = steps();
    let mut bytes = vec![0];
    bytes.extend(out.take());
    bytes
}

/// A well-formed answer to a list request and to a restore request.
pub fn sample_peer_restore() -> Vec<u8> {
    use crate::wire::SharedWriter;
    let out = Capture::default();
    let w = SharedWriter::new(Box::new(out.clone()));
    let steps = || -> io::Result<()> {
        w.message(&Reply::Ready)?;
        w.list::<WireKept>(&[
            (
                Store::Trash,
                "20261214T153012Z-3fa9".into(),
                "a/b/c".into(),
                3,
            ),
            (
                Store::Conflicts,
                "20261213T010203Z-0000".into(),
                "a/b".into(),
                0,
            ),
        ])?;
        w.message(&RestoreReply::Restored(3))
    };
    let _ = steps();
    out.take()
}

/// A peer's magic, then a keepalive, two hints and a pong, as an idle controller reads
/// them.
pub fn sample_peer_idle() -> Vec<u8> {
    use crate::{scope::Pending, wire::SharedWriter};
    let out = Capture::default();
    let w = SharedWriter::new(Box::new(out.clone()));
    let mut pending = Pending::default();
    pending.scope.shallow.insert("a".into());
    pending.scope.deep.insert("b/c".into());
    let steps = || -> io::Result<()> {
        w.magic()?;
        w.keepalive()?;
        w.hint(&pending)?;
        w.hint(&Pending {
            everything: true,
            unreliable: true,
            ..Pending::default()
        })?;
        w.pong()
    };
    let _ = steps();
    out.take()
}

/// Bodies of a well-formed agreed state and hash cache, without their checksum (the
/// `saved_files` target appends it). Hand-encoded: the encoders are private to their
/// modules.
pub fn sample_saved_files() -> [Vec<u8>; 2] {
    fn path(out: &mut Vec<u8>, p: &str) {
        out.extend_from_slice(&(p.len() as u32).to_le_bytes());
        out.extend_from_slice(p.as_bytes());
    }
    let mut state = b"JUMLST\x00\x01".to_vec();
    state.extend_from_slice(&[1; 16]);
    state.extend_from_slice(&[2; 16]);
    state.extend_from_slice(&2u64.to_le_bytes());
    for (p, n) in [("a/x", 1u8), ("b", 2)] {
        path(&mut state, p);
        state.extend_from_slice(&u64::from(n).to_le_bytes());
        state.extend_from_slice(&[n; 32]);
    }
    state.extend_from_slice(&1u64.to_le_bytes());
    path(&mut state, "a");

    let mut cache = b"JUMLHC\x00\x02".to_vec();
    cache.extend_from_slice(&1u64.to_le_bytes());
    path(&mut cache, "a/x");
    cache.extend_from_slice(&3u64.to_le_bytes()); // stamp.len
    cache.extend_from_slice(&1_700_000_000u64.to_le_bytes()); // modified, seconds
    cache.extend_from_slice(&5u32.to_le_bytes()); // modified, nanoseconds
    cache.extend_from_slice(&7i128.to_le_bytes()); // changed
    cache.extend_from_slice(&0i128.to_le_bytes()); // created
    cache.extend_from_slice(&9u128.to_le_bytes()); // file id
    cache.extend_from_slice(&3u64.to_le_bytes()); // version.len
    cache.extend_from_slice(&[3; 32]); // version.hash
    cache.extend_from_slice(&1_700_000_010u64.to_le_bytes()); // recorded, seconds
    cache.extend_from_slice(&0u32.to_le_bytes()); // recorded, nanoseconds
    [state, cache]
}

/// The daemon IPC (ADR 0019), both ends: the input is served as what a client sends (magic,
/// hello, requests) to a handler that echoes each request in its reply, and read as what a
/// daemon sends (magic, hello, replies) by a client making three requests. The frames
/// decoders also get the raw input.
pub fn ipc_decode(data: &[u8]) {
    use crate::ipc::{
        Request, ServerOptions,
        fuzz::{
            Echo, MemStream, client_handshake, client_request, decode_reply, decode_request, serve,
        },
    };

    let _ = decode_request(data).map(|r| r.validate());
    let _ = decode_reply(data);
    let mut server_side = MemStream::new(data.to_vec());
    let _ = serve(
        &mut server_side,
        &Echo,
        1,
        "S-1-5-21-1",
        &ServerOptions::default(),
    );
    let mut client_side = MemStream::new(data.to_vec());
    if client_handshake(&mut client_side, None).is_ok() {
        for request in [Request::Ping, Request::SessionList, Request::Stop] {
            if client_request(&mut client_side, &request, None).is_err() {
                break;
            }
        }
    }
}

/// What a client sends: magic, hello and one request of each kind.
pub fn sample_ipc_client() -> Vec<u8> {
    crate::ipc::fuzz::sample_client()
}

/// What a daemon sends: magic, hello and a few replies, one with a body.
pub fn sample_ipc_server() -> Vec<u8> {
    crate::ipc::fuzz::sample_server()
}

/// The owner and integrity label a daemon client (and the daemon's bind probe) reads from
/// the security descriptor of whatever process holds the pipe name, a squatter's
/// included, as SDDL text (`sddl_identity`), then the checks made on the result. The
/// input is read as UTF-8 and as UTF-16LE (how Windows writes SDDL).
pub fn sddl_decode(data: &[u8]) {
    use crate::ipc::{Identity, Role, check_peer, sddl_identity};
    let utf16: Vec<u16> = (data.as_chunks::<2>().0.iter())
        .map(|c| u16::from_le_bytes(*c))
        .collect();
    let own = Identity {
        user_sid: "S-1-5-21-1-2-3-1001".into(),
        integrity: crate::ipc::INTEGRITY_MEDIUM,
    };
    for text in [
        String::from_utf8_lossy(data).into_owned(),
        String::from_utf16_lossy(&utf16),
    ] {
        if let Some(peer) = sddl_identity(&text) {
            // The owner is a SID string taken from the text.
            assert!(peer.user_sid.starts_with("S-1-") && text.contains(&peer.user_sid));
            for role in [Role::Server, Role::Pipe, Role::Client] {
                let _ = check_peer(&own, &peer, role);
            }
        }
    }
}

/// Security descriptors as SDDL: the daemon's own pipe, a squatter's with a low label and
/// labels hidden in conditional and resource-attribute ACEs, and an inherit-only label.
pub fn sample_sddl() -> [Vec<u8>; 3] {
    let sid = "S-1-5-21-1-2-3-1001";
    [
        format!("O:{sid}G:{sid}D:P(A;;FA;;;{sid})S:AI(ML;;NWNR;;;ME)").into_bytes(),
        format!(
            "O:{sid}D:(XA;;FA;;;WD;(@User.x == \"S:(ML;;NW;;;HI)\"))S:(ML;;NW;;;LW)\
             (RA;;;;;WD;(\"n\",TS,0,\"(ML;;;;;SI)\"))"
        )
        .into_bytes(),
        format!("O:{sid}D:(A;;GA;;;WD)S:(ML;OICIIO;NW;;;HI)(ML;;NW;;;S-1-16-4096)")
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect(),
    ]
}

/// A writer whose bytes can be taken back.
#[derive(Clone, Default)]
struct Capture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl Capture {
    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl io::Write for Capture {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every truncation and many byte changes of well-formed streams.
    #[test]
    fn mutated_well_formed_streams_are_refused_cleanly() {
        for (sample, run) in [
            (sample_peer_round(), peer_round as fn(&[u8])),
            (sample_peer_restore(), peer_restore as fn(&[u8])),
            (sample_journal(), journal_files as fn(&[u8])),
            (sample_state_files(), state_files as fn(&[u8])),
            (sample_decisions(), decisions_files as fn(&[u8])),
            (sample_decisions_v1(), decisions_files as fn(&[u8])),
            (sample_decisions_v2(), decisions_files as fn(&[u8])),
            (sample_ipc_client(), ipc_decode as fn(&[u8])),
            (sample_ipc_server(), ipc_decode as fn(&[u8])),
            (sample_sddl()[0].clone(), sddl_decode as fn(&[u8])),
            (sample_sddl()[1].clone(), sddl_decode as fn(&[u8])),
            (sample_sddl()[2].clone(), sddl_decode as fn(&[u8])),
        ] {
            assert!(sample.len() > 64);
            for len in 0..=sample.len() {
                run(&sample[..len]);
            }
            for i in 0..sample.len() {
                for x in [0x01, 0x80, 0xff] {
                    let mut m = sample.clone();
                    m[i] ^= x;
                    run(&m);
                }
            }
        }
    }

    /// The samples decode: they are useful seeds only if they reach past the parsers.
    #[test]
    fn samples_are_well_formed() {
        let idle = sample_peer_idle();
        let (hello, rest) = idle.split_first_chunk::<8>().expect("magic");
        assert!(check_magic(hello).is_ok());
        let mut r = reader(rest);
        assert!(matches!(r.idle(), Ok(crate::wire::Idle::Hint)));
        assert!(matches!(r.idle(), Ok(crate::wire::Idle::Hint)));
        assert!(matches!(r.idle(), Ok(crate::wire::Idle::Pong)));

        {
            use crate::ipc::{Request, ServerOptions, fuzz::*};
            let mut s = MemStream::new(sample_ipc_client());
            serve(&mut s, &Echo, 1, "S-1-5-21-1", &ServerOptions::default())
                .expect("the client sample is served to the end");
            let mut c = MemStream::new(sample_ipc_server());
            client_handshake(&mut c, None).expect("server sample handshake");
            for r in [
                Request::Ping,
                Request::Status { session: None },
                Request::Stop,
            ] {
                client_request(&mut c, &r, None).expect("server sample reply");
            }
        }

        {
            use crate::ipc::{INTEGRITY_LOW, INTEGRITY_MEDIUM, sddl_identity};
            let [own, squatter, utf16] = sample_sddl();
            let read = |b: &[u8]| sddl_identity(std::str::from_utf8(b).expect("UTF-8"));
            assert_eq!(read(&own).map(|i| i.integrity), Some(INTEGRITY_MEDIUM));
            assert_eq!(read(&squatter).map(|i| i.integrity), Some(INTEGRITY_LOW));
            let units: Vec<u16> = (utf16.as_chunks::<2>().0.iter())
                .map(|c| u16::from_le_bytes(*c))
                .collect();
            let text = String::from_utf16(&units).expect("UTF-16");
            assert_eq!(
                sddl_identity(&text).map(|i| i.integrity),
                Some(INTEGRITY_LOW)
            );
        }

        let [state, cache] = sample_saved_files();
        let seal = |b: &[u8]| [b, blake3::hash(b).as_bytes()].concat();
        let saved = Saved::decode(&seal(&state)).expect("state sample decodes");
        assert_eq!(saved.agreed.files.len(), 2);
        assert!(HashCache::decode(&seal(&cache)).is_some());
        assert_eq!(
            Decisions::decode(&seal(&sample_decisions())),
            Ok(Some(decisions::sample()))
        );
        assert_eq!(
            Decisions::decode(&seal(&sample_decisions_v1())),
            Ok(Some(decisions::sample_v1().0))
        );
        assert_eq!(
            Decisions::decode(&seal(&sample_decisions_v2())),
            Ok(Some(decisions::sample_v2().0))
        );
        // The paired state sample is read with its records (none ignored).
        let sample = sample_state_files();
        let mut journal = journal::header(&[0; 32]).to_vec();
        let mut rest = &sample[3..];
        let mut records = 0;
        while let Some((len, tail)) = rest.split_first_chunk::<2>() {
            let (body, tail) = tail.split_at(usize::from(u16::from_le_bytes(*len)));
            let len = (body.len() as u32).to_le_bytes();
            journal.extend_from_slice(&len);
            let mut h = blake3::Hasher::new();
            h.update(&len);
            h.update(body);
            journal.extend_from_slice(h.finalize().as_bytes());
            journal.extend_from_slice(body);
            rest = tail;
            records += 1;
        }
        let decoded = journal::decode(&journal, 3).expect("current format");
        assert_eq!((decoded.records.len(), decoded.stop), (records, None));
    }

    /// Writes the samples as seed files, one folder per target:
    /// `JUMELLE_FUZZ_SEEDS=fuzz/seeds cargo test -p jumelle --features fuzzing --lib
    /// write_seeds -- --ignored`.
    #[test]
    #[ignore = "writes files; run by hand to refresh fuzz/seeds"]
    fn write_seeds() -> io::Result<()> {
        let Some(root) = std::env::var_os("JUMELLE_FUZZ_SEEDS") else {
            return Ok(());
        };
        let root = std::path::PathBuf::from(root);
        let [state, cache] = sample_saved_files();
        let [own, squatter, utf16] = sample_sddl();
        let mut targeted = sample_peer_round();
        targeted[0] = 1; // the same stream read as a targeted round
        for (target, name, bytes) in [
            ("peer_round", "full", sample_peer_round()),
            ("peer_round", "targeted", targeted),
            ("peer_restore", "list", sample_peer_restore()),
            ("peer_idle", "hints", sample_peer_idle()),
            ("saved_files", "state", state),
            ("saved_files", "cache", cache),
            ("decisions_decode", "held-and-frozen", sample_decisions()),
            (
                "decisions_decode",
                "held-and-frozen-v1",
                sample_decisions_v1(),
            ),
            (
                "decisions_decode",
                "held-and-frozen-v2",
                sample_decisions_v2(),
            ),
            ("ipc_decode", "client", sample_ipc_client()),
            ("ipc_decode", "server", sample_ipc_server()),
            ("sddl_decode", "daemon-pipe", own),
            ("sddl_decode", "squatter-hidden-labels", squatter),
            ("sddl_decode", "inherit-only-utf16", utf16),
            ("journal_decode", "journal", sample_journal()),
            ("journal_decode", "paired-state", sample_state_files()),
        ] {
            let dir = root.join(target);
            std::fs::create_dir_all(&dir)?;
            std::fs::write(dir.join(name), bytes)?;
        }
        Ok(())
    }

    #[test]
    fn entry_points_survive_garbage_and_truncations() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for len in 0..512 {
            let data: Vec<u8> = (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    seed as u8
                })
                .collect();
            peer_round(&data);
            peer_restore(&data);
            peer_idle(&data);
            saved_files(&data);
            journal_files(&data);
            state_files(&data);
            decisions_files(&data);
            ipc_decode(&data);
            sddl_decode(&data);
        }
    }
}
