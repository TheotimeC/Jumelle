use jumelle::{FolderPair, Side, SkipReason, SyncOptions, Transport};
use std::{
    fs,
    io::{self, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn linux(distro: &str, script: &str, args: &[&str]) -> io::Result<String> {
    let mut child = Command::new("wsl.exe")
        .args(["-d", distro, "--exec", "python3", "-I", "-"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(script.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }
    Ok(String::from_utf8(out.stdout)
        .map_err(io::Error::other)?
        .trim()
        .to_owned())
}

struct Fixture {
    pair: FolderPair,
    temp: tempfile::TempDir,
    sandbox: String,
}
impl Fixture {
    fn new() -> io::Result<Self> {
        let distro = std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into());
        let peer = std::env::var("JUMELLE_TEST_PEER").map_err(io::Error::other)?;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("Windows réplica");
        fs::create_dir(&root)?;
        let sandbox = linux(
            &distro,
            r#"import pathlib, subprocess, tempfile
home = pathlib.Path.home()
assert subprocess.check_output(['findmnt','-T',str(home),'-no','FSTYPE']).strip() == b'ext4'
p = pathlib.Path(tempfile.mkdtemp(prefix='.jumelle-e2e-',dir=home))
(p / 'Linux réplica').mkdir()
print(p)"#,
            &[],
        )?;
        let pair = FolderPair {
            distribution: distro,
            windows_root: root,
            linux_root: format!("{sandbox}/Linux réplica"),
            peer,
        };
        Ok(Self {
            pair,
            temp,
            sandbox,
        })
    }
    fn local(&self, name: &str) -> PathBuf {
        self.pair.windows_root.join(name)
    }
    fn peer(&self, script: &str, args: &[&str]) -> io::Result<String> {
        let mut all = vec![self.pair.linux_root.as_str()];
        all.extend_from_slice(args);
        linux(
            &self.pair.distribution,
            &format!("from pathlib import Path\nimport sys, os\np = Path(sys.argv[1])\n{script}"),
            &all,
        )
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        if let Err(e) = linux(
            &self.pair.distribution,
            r#"import pathlib, sys, shutil
p = pathlib.Path(sys.argv[1])
assert p.parent == pathlib.Path.home() and p.name.startswith('.jumelle-e2e-') and not p.is_symlink()
shutil.rmtree(p)"#,
            &[&self.sandbox],
        ) {
            eprintln!("fixture cleanup: {e}");
        }
    }
}

fn behavior(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    let r = f.pair.sync(t)?;
    assert_eq!((r.to_windows, r.to_wsl), (0, 0));
    fs::create_dir_all(f.local("nested/é"))?;
    fs::create_dir(f.local("empty-directory"))?;
    fs::create_dir(f.local(".git"))?;
    fs::write(f.local(".git/private"), b"local")?;
    fs::write(f.local("nested/é/empty"), [])?;
    fs::write(f.local("identical"), b"same")?;
    fs::write(f.local("conflict"), b"ABCD")?;
    f.peer(
        r#"(p/'identical').write_bytes(b'same')
(p/'conflict').write_bytes(b'WXYZ')
(p/'.jumelle').mkdir(exist_ok=True)
(p/'.jumelle/private').write_bytes(b'peer')
(p/'empty-linux-directory').mkdir()
for i in range(96):
    folder = p / 'many' / str(i//12)
    folder.mkdir(parents=True,exist_ok=True)
    (folder / str(i)).write_bytes(bytes([i])*(65535+i))"#,
        &[],
    )?;
    let r = f.pair.sync(t)?;
    assert_eq!(r.conflicts, ["conflict"]);
    assert_eq!((r.to_windows, r.to_wsl), (96, 1));
    for i in 0..96 {
        assert_eq!(
            fs::read(f.local(&format!("many/{}/{i}", i / 12)))?,
            vec![i as u8; 65535 + i]
        );
    }
    // The peer's own .jumelle (planted content included) never reaches Windows, which
    // has its own.
    assert!(!f.local(".jumelle/private").exists());
    assert!(f.local(".jumelle/id").is_file());
    // Every `f.pair.sync` is a new session without a saved state, so a first sync: it
    // copies what each side lacks, empty folders included, and deletes nothing.
    assert!(f.local("empty-linux-directory").is_dir());
    assert_eq!(fs::read(f.local("conflict"))?, b"ABCD");
    f.peer("assert (p/'nested/é/empty').read_bytes()==b'' and (p/'conflict').read_bytes()==b'WXYZ'\nassert not (p/'.git').exists() and (p/'empty-directory').is_dir()",&[])?;
    fs::remove_file(f.local("many/0/0"))?;
    f.peer("(p/'nested/é/empty').unlink()", &[])?;
    let r = f.pair.sync(t)?;
    assert_eq!((r.to_windows, r.to_wsl), (1, 1));
    assert_eq!(fs::read(f.local("many/0/0"))?, vec![0; 65535]);
    f.peer("assert (p/'nested/é/empty').read_bytes()==b''", &[])?;
    fs::write(f.local("conflict"), b"WXYZ")?;
    let r = f.pair.sync(t)?;
    assert!(r.conflicts.is_empty());
    assert_eq!((r.to_windows, r.to_wsl), (0, 0));
    Ok(())
}

fn errors(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    fs::write(f.local("sentinel"), b"keep")?;
    // Every hostile entry is reported with a reason; nothing aborts the sync.
    f.peer(
        r#"(p/'COM1.txt').touch()
(p/'ends.').touch()
os.close(os.open(os.fsencode(p)+b'/bad\xff',os.O_CREAT|os.O_WRONLY,0o600))
os.mkfifo(p/'fifo')
(p/'a').touch(); os.link(p/'a',p/'b')
(p/'link').symlink_to('absent')
(p/'oversize').touch(); os.truncate(p/'oversize',(2<<30)+1)
(p/'ok').write_bytes(b'fine')"#,
        &[],
    )?;
    let r = f.pair.sync(t)?;
    let reasons: Vec<_> = r
        .skipped
        .iter()
        .map(|s| (s.path.as_str(), s.side, s.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            ("COM1.txt", Side::Wsl, SkipReason::InvalidName),
            ("a", Side::Wsl, SkipReason::HardLink),
            ("b", Side::Wsl, SkipReason::HardLink),
            ("bad\u{FFFD}", Side::Wsl, SkipReason::NonUtf8Name),
            ("ends.", Side::Wsl, SkipReason::InvalidName),
            ("fifo", Side::Wsl, SkipReason::Special),
            ("link", Side::Wsl, SkipReason::Symlink),
            ("oversize", Side::Wsl, SkipReason::TooLarge),
        ]
    );
    assert_eq!((r.to_windows, r.to_wsl), (1, 1));
    let mut names: Vec<_> = fs::read_dir(&f.pair.windows_root)?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<_>>()?;
    names.retain(|n| n != ".jumelle");
    names.sort();
    assert_eq!(names, ["ok", "sentinel"]);
    f.peer("assert (p/'sentinel').read_bytes()==b'keep'", &[])?;

    // A file locked by another Windows program is skipped, then copied once released.
    fs::write(f.local("locked"), b"busy")?;
    let lock = fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(f.local("locked"))?;
    let r = f.pair.sync(t)?;
    assert!(
        r.skipped
            .iter()
            .any(|s| s.path == "locked" && s.side == Side::Windows && s.reason == SkipReason::Io),
        "{:?}",
        r.skipped
    );
    drop(lock);
    assert_eq!(f.pair.sync(t)?.to_wsl, 1);
    f.peer("assert (p/'locked').read_bytes()==b'busy'", &[])?;

    // A file on one side and a folder on the other: reported, both kept.
    fs::write(f.local("shape"), b"file")?;
    f.peer(
        "(p/'shape').mkdir(); (p/'shape/child').write_bytes(b'child')",
        &[],
    )?;
    let r = f.pair.sync(t)?;
    assert!(
        r.skipped
            .iter()
            .any(|s| s.path == "shape" && s.reason == SkipReason::TypeConflict)
    );
    assert_eq!(fs::read(f.local("shape"))?, b"file");
    f.peer("assert (p/'shape/child').read_bytes()==b'child'", &[])?;
    Ok(())
}

fn interrupted(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    fs::write(f.local("a"), b"committed")?;
    let payload = vec![0x51; 3 << 20];
    fs::write(f.local("b"), &payload)?;
    let limited=f.peer(r#"import shlex
wrapper = p.parent/'limited-peer'
wrapper.write_text('#!/bin/sh\nulimit -c 0\nulimit -f 128\nexec '+shlex.quote(sys.argv[2])+' "$@"\n')
wrapper.chmod(0o700)
print(wrapper)"#,&[&f.pair.peer])?;
    let interrupted = FolderPair {
        peer: limited,
        ..f.pair.clone()
    };
    let err = interrupted.sync(t).unwrap_err();
    eprintln!("interrupted as expected: {err}");
    // Nothing partial is ever visible: `a` is complete or absent, `b` is absent.
    f.peer(
        "assert sorted(c.name for c in p.iterdir() if c.name != '.jumelle') in ([], ['a'])\nassert not (p/'a').exists() or (p/'a').read_bytes()==b'committed'",
        &[],
    )?;
    let retry = f.pair.sync(t)?;
    assert_eq!(retry.to_windows, 0);
    assert!((1..=2).contains(&retry.to_wsl), "{retry:?}");
    f.peer("assert (p/'b').read_bytes()==b'Q'*(3<<20)", &[])?;
    let r = f.pair.sync(t)?;
    assert_eq!((r.to_windows, r.to_wsl), (0, 0));
    Ok(())
}

fn configuration(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    // Missing roots are created by the first sync.
    let created = FolderPair {
        linux_root: format!("{}/new/linux", f.sandbox),
        windows_root: f.temp.path().join("new").join("windows"),
        ..f.pair.clone()
    };
    let r = created.sync(t)?;
    assert_eq!((r.to_windows, r.to_wsl), (0, 0));
    assert!(created.windows_root.is_dir());
    f.peer("assert (p.parent/'new'/'linux').is_dir()", &[])?;
    for pair in [
        FolderPair {
            peer: format!("{}/missing-peer", f.sandbox),
            ..f.pair.clone()
        },
        FolderPair {
            linux_root: "relative".into(),
            ..f.pair.clone()
        },
        FolderPair {
            windows_root: Path::new("relative").into(),
            ..f.pair.clone()
        },
    ] {
        assert!(pair.sync(t).is_err());
    }
    assert_eq!(f.pair.sync(t)?.to_windows, 0);
    Ok(())
}

fn names_and_renames(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    f.peer("(p/'former').write_bytes(b'original')", &[])?;
    f.pair.sync(t)?;
    fs::rename(f.local("former"), f.local("renamed"))?;
    let r = f.pair.sync(t)?;
    assert_eq!((r.to_windows, r.to_wsl), (1, 1));
    for name in ["former", "renamed"] {
        assert_eq!(fs::read(f.local(name))?, b"original");
        f.peer("assert (p/sys.argv[2]).read_bytes()==b'original'", &[name])?;
    }
    let nested = ["x".repeat(90), "y".repeat(90), "z".repeat(90)].join("/");
    f.peer(
        "d=p/sys.argv[2]; d.mkdir(parents=True); (d/'long-name').write_bytes(b'deep')",
        &[&nested],
    )?;
    assert_eq!(f.pair.sync(t)?.to_windows, 1);
    assert_eq!(fs::read(f.local(&format!("{nested}/long-name")))?, b"deep");
    f.peer(
        "(p/'Case').write_bytes(b'first'); (p/'case').write_bytes(b'second')",
        &[],
    )?;
    let r = f.pair.sync(t)?;
    assert_eq!(r.to_windows, 1);
    assert_eq!(r.skipped.len(), 1, "{:?}", r.skipped);
    assert_eq!(
        (r.skipped[0].path.as_str(), r.skipped[0].reason),
        ("case", SkipReason::CaseCollision)
    );
    f.peer(
        "assert (p/'Case').read_bytes()==b'first' and (p/'case').read_bytes()==b'second'",
        &[],
    )?;
    assert_eq!(fs::read(f.local("Case"))?, b"first");
    Ok(())
}

fn size_boundary(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    f.peer("with (p/'boundary').open('wb') as out:\n    out.write(b'first'); out.seek((2<<30)-4); out.write(b'last')",&[])?;
    let mut expected = blake3::Hasher::new();
    expected.update(b"first");
    let zeros = vec![0u8; 1 << 20];
    let mut remaining = (2u64 << 30) - 9;
    while remaining > 0 {
        let n = remaining.min(zeros.len() as u64) as usize;
        expected.update(&zeros[..n]);
        remaining -= n as u64;
    }
    expected.update(b"last");
    assert_eq!(f.pair.sync(t)?.to_windows, 1);
    let mut actual = blake3::Hasher::new();
    assert_eq!(
        io::copy(&mut fs::File::open(f.local("boundary"))?, &mut actual)?,
        2u64 << 30
    );
    assert_eq!(actual.finalize(), expected.finalize());
    f.peer("(p/'boundary').unlink()", &[])?;
    assert_eq!(f.pair.sync(t)?.to_wsl, 1);
    let r = f.pair.sync(t)?;
    assert_eq!((r.to_windows, r.to_wsl), (0, 0));
    assert!(r.conflicts.is_empty());
    Ok(())
}

fn entry_limit(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    f.peer("for i in range(100001):\n    (p/str(i)).touch()", &[])?;
    let limited = SyncOptions::default().max_entries(100_000);
    let err = f.pair.sync_with(t, &limited).unwrap_err();
    assert!(
        err.to_string().contains("more than 100000 entries"),
        "{err}"
    );
    assert_eq!(fs::read_dir(&f.pair.windows_root)?.count(), 0);
    Ok(())
}

/// Contents of `name` in every trash batch of the Windows folder.
fn windows_trash(f: &Fixture, name: &str) -> io::Result<Vec<Vec<u8>>> {
    let mut out = Vec::new();
    for batch in fs::read_dir(f.local(".jumelle/trash"))? {
        if let Ok(data) = fs::read(batch?.path().join(name)) {
            out.push(data);
        }
    }
    Ok(out)
}

fn edits_deletions_and_folders(t: Transport) -> io::Result<()> {
    let f = Fixture::new()?;
    let mut s = f.pair.connect(t, SyncOptions::default())?;
    fs::create_dir_all(f.local("win/dir"))?;
    fs::write(f.local("win/dir/edit-me"), b"v1")?;
    fs::write(f.local("win/delete-me"), b"bye")?;
    f.peer(
        "(p/'lin/dir').mkdir(parents=True); (p/'lin/dir/edit-me').write_bytes(b'l1')
(p/'lin/delete-me').write_bytes(b'lbye'); (p/'lin/empty').mkdir()",
        &[],
    )?;
    let r = s.sync()?;
    assert!(r.is_converged(), "{r:?}");
    assert!(f.local("lin/empty").is_dir(), "empty folders are copied");

    // Each side edits one file and deletes another.
    fs::write(f.local("win/dir/edit-me"), b"v2 windows")?;
    fs::remove_file(f.local("win/delete-me"))?;
    f.peer(
        "(p/'lin/dir/edit-me').write_bytes(b'l2 wsl'); (p/'lin/delete-me').unlink()",
        &[],
    )?;
    let r = s.sync()?;
    assert!(r.is_converged(), "{r:?}");
    assert_eq!((r.to_windows, r.to_wsl), (1, 1));
    assert_eq!((r.deleted_windows, r.deleted_wsl), (1, 1));
    assert_eq!(fs::read(f.local("lin/dir/edit-me"))?, b"l2 wsl");
    assert!(!f.local("lin/delete-me").exists());
    f.peer(
        "assert (p/'win/dir/edit-me').read_bytes()==b'v2 windows'
assert not (p/'win/delete-me').exists()
import glob
def kept(name): return [open(x,'rb').read() for x in glob.glob(str(p/'.jumelle/trash/*'/name))]
assert kept('win/delete-me')==[b'bye'], kept('win/delete-me')
assert kept('win/dir/edit-me')==[b'v1'], kept('win/dir/edit-me')",
        &[],
    )?;
    assert_eq!(windows_trash(&f, "lin/delete-me")?, [b"lbye".to_vec()]);
    assert_eq!(windows_trash(&f, "lin/dir/edit-me")?, [b"l1".to_vec()]);

    // Folders: WSL deletes one with content, Windows deletes an empty one and adds one.
    f.peer("import shutil; shutil.rmtree(p/'win/dir')", &[])?;
    fs::remove_dir(f.local("lin/empty"))?;
    fs::create_dir(f.local("win/new-empty"))?;
    let r = s.sync()?;
    assert!(r.is_converged(), "{r:?}");
    assert!(!f.local("win/dir").exists());
    assert_eq!(
        windows_trash(&f, "win/dir/edit-me")?,
        [b"v2 windows".to_vec()]
    );
    f.peer(
        "assert not (p/'lin/empty').exists() and (p/'win/new-empty').is_dir()",
        &[],
    )?;
    let r = s.sync()?;
    assert!(
        r.is_converged() && r.copied.is_empty() && r.deleted.is_empty(),
        "{r:?}"
    );

    // Moves (ADR 0012): a rename and a folder move on each side become renames on the
    // other side, with no data copied and nothing in the trash.
    let only_moves = |r: &jumelle::SyncReport, side: Side, count: usize| {
        assert!(r.is_converged(), "{r:?}");
        assert!(r.copied.is_empty() && r.deleted.is_empty(), "{r:?}");
        assert_eq!((r.bytes_to_windows, r.bytes_to_wsl), (0, 0));
        assert_eq!(r.moved.len(), count, "{:?}", r.moved);
        assert!(r.moved.iter().all(|m| m.side == side), "{:?}", r.moved);
    };
    fs::create_dir_all(f.local("win/tree/sub"))?;
    fs::write(f.local("win/tree/a.txt"), b"tree a")?;
    fs::write(f.local("win/tree/sub/b.txt"), b"tree b")?;
    fs::write(f.local("win/name.txt"), b"named")?;
    assert!(s.sync()?.is_converged());
    let trash_before = f.peer(
        "import glob; print(len(glob.glob(str(p/'.jumelle/trash/**'), recursive=True)))",
        &[],
    )?;
    fs::rename(f.local("win/name.txt"), f.local("win/Renamed.txt"))?;
    fs::rename(f.local("win/tree"), f.local("moved-tree"))?;
    let r = s.sync()?;
    only_moves(&r, Side::Wsl, 3);
    f.peer(
        "assert (p/'win/Renamed.txt').read_bytes()==b'named'
assert (p/'moved-tree/a.txt').read_bytes()==b'tree a'
assert (p/'moved-tree/sub/b.txt').read_bytes()==b'tree b'
assert not (p/'win/tree').exists() and not (p/'win/name.txt').exists()
import glob
assert len(glob.glob(str(p/'.jumelle/trash/**'), recursive=True))==int(sys.argv[2])",
        &[&trash_before],
    )?;
    // And back from WSL, including a case-only rename that Windows does in place.
    f.peer(
        "(p/'win/Renamed.txt').rename(p/'win/RENAMED.txt')
(p/'lin').mkdir(exist_ok=True); (p/'moved-tree').rename(p/'lin/tree')",
        &[],
    )?;
    let r = s.sync()?;
    only_moves(&r, Side::Windows, 3);
    let names: Vec<String> = fs::read_dir(f.local("win"))?
        .map(|e| e.map(|e| e.file_name().to_string_lossy().into_owned()))
        .collect::<io::Result<_>>()?;
    assert!(names.contains(&"RENAMED.txt".to_owned()), "{names:?}");
    assert_eq!(fs::read(f.local("lin/tree/sub/b.txt"))?, b"tree b");
    assert!(!f.local("moved-tree").exists());
    let r = s.sync()?;
    assert!(
        r.is_converged() && r.moved.is_empty() && r.copied.is_empty(),
        "{r:?}"
    );
    Ok(())
}

/// Per-path rules, `resolve` and `approve` through real WSL (ADR 0017).
fn decisions(t: Transport) -> io::Result<()> {
    use jumelle::ConflictPolicy;
    let f = Fixture::new()?;
    let options = SyncOptions::default()
        .state_dir(Some(f.temp.path().join("state")))
        .conflict_rule("*.lock", ConflictPolicy::Freeze)
        .mass_delete(2, 0.0);
    let mut s = f.pair.connect(t, options.clone())?;
    fs::write(f.local("app.lock"), b"agreed")?;
    for i in 0..4 {
        fs::write(f.local(&format!("d{i}")), b"x")?;
    }
    assert!(s.sync()?.is_converged());
    fs::write(f.local("app.lock"), b"windows")?;
    f.peer("(p/'app.lock').write_bytes(b'wsl edit')", &[])?;
    let r = s.sync()?;
    assert_eq!(r.conflicts, ["app.lock"], "{r:?}");
    // Listed from the saved state, without a peer.
    let pending = f.pair.pending_decisions(&options)?;
    assert_eq!(pending.frozen.len(), 1);
    assert_eq!(
        (pending.frozen[0].windows_size, pending.frozen[0].wsl_size),
        (7, 8)
    );
    let r = s.resolve("app.lock", Side::Wsl)?;
    assert_eq!(r.resolved.len(), 1, "{r:?}");
    assert_eq!(fs::read(f.local("app.lock"))?, b"wsl edit");
    let mut kept = Vec::new();
    for batch in fs::read_dir(f.local(".jumelle/conflicts"))? {
        kept.push(fs::read(batch?.path().join("app.lock"))?);
    }
    assert_eq!(kept, [b"windows".to_vec()]);
    assert!(f.pair.pending_decisions(&options)?.frozen.is_empty());

    // Deletions past the limit are held, then approved by their lot id.
    f.peer("for i in range(3): (p/f'd{i}').unlink()", &[])?;
    let r = s.sync()?;
    let lot = r.held_lot.expect("held");
    let held = f.pair.pending_decisions(&options)?.held;
    assert_eq!((held[0].id, held[0].count), (lot, 3));
    assert!(s.approve(lot + 1).is_err());
    let r = s.approve(lot)?;
    assert_eq!(r.deleted_windows, 3, "{r:?}");
    assert!(r.is_converged());
    assert!(!f.local("d0").exists() && f.local("d3").exists());
    Ok(())
}

macro_rules! matrix {
    ($module:ident,$transport:expr) => {
        mod $module {
            use super::*;
            #[test]
            #[ignore = "requires Windows and an ext4 WSL replica"]
            fn path_cases() -> io::Result<()> {
                names_and_renames($transport)
            }
            #[test]
            #[ignore = "transfers 2 GiB in each direction"]
            fn file_size_boundary() -> io::Result<()> {
                size_boundary($transport)
            }
            #[test]
            #[ignore = "creates 100001 files on ext4"]
            fn excessive_entry_count() -> io::Result<()> {
                entry_limit($transport)
            }
            #[test]
            #[ignore = "requires Windows and an ext4 WSL replica"]
            fn files() -> io::Result<()> {
                behavior($transport)
            }
            #[test]
            #[ignore = "requires Windows and an ext4 WSL replica"]
            fn rejected_entries() -> io::Result<()> {
                errors($transport)
            }
            #[test]
            #[ignore = "requires Windows and an ext4 WSL replica"]
            fn interrupted_batch() -> io::Result<()> {
                interrupted($transport)
            }
            #[test]
            #[ignore = "requires Windows and an ext4 WSL replica"]
            fn invalid_configuration() -> io::Result<()> {
                configuration($transport)
            }
            #[test]
            #[ignore = "requires Windows and an ext4 WSL replica"]
            fn agreed_state() -> io::Result<()> {
                edits_deletions_and_folders($transport)
            }
            #[test]
            #[ignore = "requires Windows and an ext4 WSL replica"]
            fn conflict_decisions() -> io::Result<()> {
                decisions($transport)
            }
        }
    };
}
matrix!(stdio, Transport::WslStdio);
matrix!(tcp, Transport::LocalTcp);

#[test]
#[ignore = "requires Windows and an ext4 WSL replica"]
fn concurrent_transports_preserve_all_files_and_allow_retry() -> io::Result<()> {
    let f = Fixture::new()?;
    for i in 0..32 {
        fs::write(f.local(&format!("alpha-{i}")), vec![i; 100000])?;
    }
    f.peer(
        "for i in range(32):\n    (p/f'beta-{i}').write_bytes(bytes([255-i])*99999)",
        &[],
    )?;
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let run = |t| {
            start.wait();
            f.pair.sync(t)
        };
        let first = scope.spawn(move || run(Transport::WslStdio));
        let second = run(Transport::LocalTcp);
        // A competing create can legitimately be rejected by either publisher.
        // Every successful operation must have preserved the source versions.
        for report in [first.join().unwrap(), second].into_iter().flatten() {
            assert!(report.conflicts.is_empty());
        }
    });
    assert!(f.pair.sync(Transport::LocalTcp)?.conflicts.is_empty());
    for i in 0..32 {
        assert_eq!(fs::read(f.local(&format!("alpha-{i}")))?, vec![i; 100000]);
        assert_eq!(
            fs::read(f.local(&format!("beta-{i}")))?,
            vec![255 - i; 99999]
        );
    }
    f.peer("for i in range(32):\n    assert (p/f'alpha-{i}').read_bytes()==bytes([i])*100000\n    assert (p/f'beta-{i}').read_bytes()==bytes([255-i])*99999", &[])?;
    let last = f.pair.sync(Transport::WslStdio)?;
    assert_eq!((last.to_windows, last.to_wsl), (0, 0));
    Ok(())
}
