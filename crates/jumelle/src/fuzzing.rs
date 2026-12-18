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
    journal::{self, HEADER, Intent, OpenLot, Record, Summary},
    protocol::{DisplaceOutcome, Failure, MoveOutcome, Reply, RestoreReply, WireKept},
    reconcile::{Agreed, Entry},
    reconcile::{Displace, Store},
    scan::HashCache,
    scope::Scope,
    session::{peer_kept, receive_manifest},
    settle::View,
    settle::{peer_displaced, peer_failures, peer_moved},
    state::{Saved, decode_snapshot},
    tree::Version,
    wire::{FrameReader, check_magic},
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
/// decodes must encode back to the same bytes, and is used as the controller uses it.
pub fn decisions_files(data: &[u8]) {
    let mut sealed = data.to_vec();
    sealed.extend_from_slice(blake3::hash(data).as_bytes());
    for bytes in [data, &sealed[..]] {
        let Ok(Some(found)) = Decisions::decode(bytes) else {
            continue;
        };
        assert_eq!(found.encode(), bytes, "decisions decode is not canonical");
        let _ = PendingDecisions::from(&found);
        if let Some(lot) = &found.held {
            let _ = lot.approved();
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
    let mut headed = HEADER.to_vec();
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
        let replayed = journal::replay(Some(base), decoded.records);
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
            (sample_decisions(), decisions_files as fn(&[u8])),
            (sample_ipc_client(), ipc_decode as fn(&[u8])),
            (sample_ipc_server(), ipc_decode as fn(&[u8])),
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

        let [state, cache] = sample_saved_files();
        let seal = |b: &[u8]| [b, blake3::hash(b).as_bytes()].concat();
        let saved = Saved::decode(&seal(&state)).expect("state sample decodes");
        assert_eq!(saved.agreed.files.len(), 2);
        assert!(HashCache::decode(&seal(&cache)).is_some());
        assert_eq!(
            Decisions::decode(&seal(&sample_decisions())),
            Ok(Some(decisions::sample()))
        );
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
            ("ipc_decode", "client", sample_ipc_client()),
            ("ipc_decode", "server", sample_ipc_server()),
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
            decisions_files(&data);
            ipc_decode(&data);
        }
    }
}
