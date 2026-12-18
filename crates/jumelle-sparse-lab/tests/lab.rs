//! Tests of the lab itself: hostile streams against the receiver, and small end-to-end
//! runs with a local peer process. The end-to-end tests run on NTFS (Windows) and on the
//! filesystem of the temp directory (Linux).

use cap_std::{ambient_authority, fs::Dir};
use sparse_lab::{
    controller::{Direction, Session, Spawn},
    engine::{self, Begin, Limits, Mode},
    fixture::{self, Kind, MIB},
    frame::{Enc, FrameReader, FrameWriter, KIND_DATA, KIND_END, KIND_EXTENTS},
};
use std::io::Cursor;

fn dir_of(t: &tempfile::TempDir) -> Dir {
    Dir::open_ambient_dir(t.path(), ambient_authority()).unwrap()
}

/// END frame of a sender that claims success with the given hash and no statistics.
fn end_frame(hash: &[u8; 32]) -> Vec<u8> {
    engine::Stats::default()
        .encode(Enc::default().u8(0).raw(hash))
        .0
}

fn stream(frames: &[(u8, Vec<u8>)]) -> FrameReader<Cursor<Vec<u8>>> {
    let mut w = FrameWriter::new(Vec::new());
    for (kind, payload) in frames {
        w.frame(*kind, payload).unwrap();
    }
    w.flush().unwrap();
    let bytes = w.into_inner_for_test();
    FrameReader::new(Cursor::new(bytes))
}

fn extents(list: &[(u64, u64)]) -> (u8, Vec<u8>) {
    let mut v = Vec::new();
    for (o, l) in list {
        v.extend_from_slice(&o.to_le_bytes());
        v.extend_from_slice(&l.to_le_bytes());
    }
    (KIND_EXTENTS, v)
}

fn recv(dir: &Dir, begin: Begin, frames: &[(u8, Vec<u8>)], lim: &Limits) -> std::io::Result<()> {
    let mut rd = stream(frames);
    engine::recv_file(&mut rd, dir, "out.bin", &begin, false, lim).map(|_| ())
}

fn zeros_hash(n: u64) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(&vec![0u8; n as usize]);
    *h.finalize().as_bytes()
}

#[test]
fn receiver_accepts_a_well_formed_sparse_stream() {
    let t = tempfile::tempdir().unwrap();
    let dir = dir_of(&t);
    let data = vec![9u8; 4096];
    let mut h = blake3::Hasher::new();
    h.update(&vec![0u8; 8192]);
    h.update(&data);
    h.update(&vec![0u8; 4096]);
    let begin = Begin {
        mode: Mode::Sparse,
        len: 16384,
        extents: 1,
    };
    recv(
        &dir,
        begin,
        &[
            extents(&[(8192, 4096)]),
            (KIND_DATA, data),
            (KIND_END, end_frame(h.finalize().as_bytes())),
        ],
        &Limits::default(),
    )
    .unwrap();
    assert_eq!(dir.metadata("out.bin").unwrap().len(), 16384);
}

#[test]
fn receiver_rejects_hostile_sparse_streams() {
    let lim = Limits::default();
    type Frames = Vec<(u8, Vec<u8>)>;
    let cases: Vec<(&str, Begin, Frames)> = vec![
        (
            "overlapping extents",
            Begin {
                mode: Mode::Sparse,
                len: 1 << 20,
                extents: 2,
            },
            vec![extents(&[(0, 8192), (4096, 4096)])],
        ),
        (
            "unordered extents",
            Begin {
                mode: Mode::Sparse,
                len: 1 << 20,
                extents: 2,
            },
            vec![extents(&[(8192, 4096), (0, 4096)])],
        ),
        (
            "extent past the end of the file",
            Begin {
                mode: Mode::Sparse,
                len: 4096,
                extents: 1,
            },
            vec![extents(&[(4096, 1)])],
        ),
        (
            "offset plus length overflows",
            Begin {
                mode: Mode::Sparse,
                len: u64::MAX,
                extents: 1,
            },
            vec![extents(&[(u64::MAX - 1, 16)])],
        ),
        (
            "empty extent",
            Begin {
                mode: Mode::Sparse,
                len: 4096,
                extents: 1,
            },
            vec![extents(&[(0, 0)])],
        ),
        (
            "announced length beyond the limit",
            Begin {
                mode: Mode::Sparse,
                len: lim.max_logical + 1,
                extents: 0,
            },
            vec![],
        ),
        (
            "more extents than the limit",
            Begin {
                mode: Mode::Sparse,
                len: 1 << 20,
                extents: lim.max_extents as u32 + 1,
            },
            vec![],
        ),
        (
            "extents announced in dense mode",
            Begin {
                mode: Mode::Dense,
                len: 10,
                extents: 1,
            },
            vec![],
        ),
        (
            "data beyond the last extent",
            Begin {
                mode: Mode::Sparse,
                len: 8192,
                extents: 1,
            },
            vec![extents(&[(0, 4096)]), (KIND_DATA, vec![1; 4097])],
        ),
        (
            "fewer bytes than the extents",
            Begin {
                mode: Mode::Sparse,
                len: 8192,
                extents: 1,
            },
            vec![
                extents(&[(0, 4096)]),
                (KIND_DATA, vec![1; 100]),
                (KIND_END, end_frame(&[0; 32])),
            ],
        ),
        (
            "wrong hash",
            Begin {
                mode: Mode::Sparse,
                len: 8192,
                extents: 0,
            },
            vec![(KIND_END, end_frame(&[7; 32]))],
        ),
        (
            "dense data beyond the announced length",
            Begin {
                mode: Mode::Dense,
                len: 10,
                extents: 0,
            },
            vec![(KIND_DATA, vec![1; 11])],
        ),
        (
            "dense stream ending early",
            Begin {
                mode: Mode::Dense,
                len: 10,
                extents: 0,
            },
            vec![
                (KIND_DATA, vec![0; 5]),
                (KIND_END, end_frame(&zeros_hash(5))),
            ],
        ),
    ];
    for (what, begin, frames) in cases {
        let t = tempfile::tempdir().unwrap();
        let dir = dir_of(&t);
        let err = recv(&dir, begin, &frames, &lim).expect_err(what);
        let _ = err;
        // Nothing is published and no staging file is left behind.
        assert_eq!(
            std::fs::read_dir(t.path()).unwrap().count(),
            0,
            "{what}: left files behind"
        );
    }
}

#[test]
fn sparse_is_refused_unless_negotiated() {
    let t = tempfile::tempdir().unwrap();
    let dir = dir_of(&t);
    let lim = Limits {
        allow_sparse: false,
        ..Limits::default()
    };
    let begin = Begin {
        mode: Mode::Sparse,
        len: 0,
        extents: 0,
    };
    assert!(recv(&dir, begin, &[(KIND_END, end_frame(&zeros_hash(0)))], &lim).is_err());
}

#[test]
fn receiver_never_replaces_an_existing_file() {
    let t = tempfile::tempdir().unwrap();
    let dir = dir_of(&t);
    std::fs::write(t.path().join("out.bin"), b"mine").unwrap();
    let begin = Begin {
        mode: Mode::Dense,
        len: 0,
        extents: 0,
    };
    let err = recv(
        &dir,
        begin,
        &[(KIND_END, end_frame(&zeros_hash(0)))],
        &Limits::default(),
    );
    assert!(err.is_err());
    assert_eq!(std::fs::read(t.path().join("out.bin")).unwrap(), b"mine");
    assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 1);
}

#[test]
fn fixture_layouts_match_their_description() {
    let len = 64 * MIB;
    let sparse: u64 = Kind::Sparse.layout(len).iter().map(|e| e.len).sum();
    assert_eq!(sparse, 8 * MIB);
    let islands = Kind::Islands.layout(len);
    assert_eq!(islands.len(), 1024);
    assert_eq!(islands.iter().map(|e| e.len).sum::<u64>(), 4 << 20);
    assert!(Kind::AllHole.layout(len).is_empty());
}

fn session(no_sparse: bool) -> (Session, tempfile::TempDir) {
    let parent = tempfile::tempdir().unwrap();
    let spawn = Spawn::Local {
        // SPARSE_LAB_EXE lets the Linux test binary, built on Windows, find its peer.
        exe: std::env::var_os("SPARSE_LAB_EXE")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_sparse-lab").into())
            .into(),
        temp_parent: parent.path().to_path_buf(),
        no_sparse,
    };
    (Session::open(&spawn, parent.path(), true).unwrap(), parent)
}

fn roundtrip(no_sparse: bool, expect_fallback: bool) {
    let (mut s, parent) = session(no_sparse);
    let len = 2 * MIB;
    for (i, kind) in [Kind::Dense, Kind::Sparse, Kind::AllHole, Kind::Islands]
        .into_iter()
        .enumerate()
    {
        let name = kind.file_name();
        s.gen_local(kind, len, 40 + i as u64).unwrap();
        s.gen_remote(kind, len, 40 + i as u64).unwrap();
        let (a, b) = (
            s.verify_local(false, &name).unwrap(),
            s.verify_remote(false, &name).unwrap(),
        );
        assert_eq!(a.hash, b.hash, "both sides build the same fixture");
        for dir in [Direction::ToPeer, Direction::FromPeer] {
            for mode in [Mode::Dense, Mode::ZeroSkip, Mode::Sparse] {
                for side in [true, false] {
                    s.remove(side, true, &name).unwrap();
                }
                let t = s.transfer(dir, &name, mode, true).unwrap();
                if mode == Mode::Sparse && expect_fallback {
                    assert_eq!(t.mode, Mode::Dense, "sparse must fall back to dense");
                }
                let dst = match dir {
                    Direction::ToPeer => s.verify_remote(true, &name).unwrap(),
                    Direction::FromPeer => s.verify_local(true, &name).unwrap(),
                };
                assert_eq!(dst.hash, a.hash, "{} {:?} {:?}", kind.name(), dir, mode);
                assert_eq!(dst.len, len);
                if t.mode == Mode::Sparse {
                    // Only data crossed the stream. Islands of 4 KiB are the exception: NTFS
                    // allocates sparse files in 64 KiB units and reports them as data.
                    let data: u64 = kind.layout(len).iter().map(|e| e.len).sum();
                    if kind == Kind::Islands {
                        assert!(t.recv.data_bytes >= data && t.recv.data_bytes <= len);
                    } else {
                        assert_eq!(t.recv.data_bytes, data);
                        assert!(t.tx + t.rx < data + (1 << 20), "stream carries holes");
                    }
                }
            }
        }
    }
    s.close();
    drop(parent);
}

#[test]
fn local_roundtrip_all_variants_and_directions() {
    roundtrip(false, false);
}

#[test]
fn peer_without_sparse_falls_back_to_dense() {
    roundtrip(true, true);
}

#[test]
fn sparse_variants_really_make_holes_when_the_filesystem_can() {
    let (mut s, _parent) = session(false);
    if s.features == 0 {
        eprintln!("filesystem without sparse support: skipping");
        return;
    }
    let len = 2 * MIB;
    let kind = Kind::AllHole;
    let name = kind.file_name();
    s.gen_local(kind, len, 5).unwrap();
    for mode in [Mode::ZeroSkip, Mode::Sparse] {
        for side in [true, false] {
            s.remove(side, true, &name).unwrap();
        }
        s.transfer(Direction::ToPeer, &name, mode, false).unwrap();
        assert!(s.verify_remote(true, &name).unwrap().allocated < len / 4);
    }
    for side in [true, false] {
        s.remove(side, true, &name).unwrap();
    }
    // A dense receive of the same file allocates it all, by contrast.
    s.gen_remote(kind, len, 5).unwrap();
    s.transfer(Direction::FromPeer, &name, Mode::Dense, false)
        .unwrap();
    assert!(s.verify_local(true, &name).unwrap().allocated >= len / 2);
    let _ = fixture::KINDS;
}
