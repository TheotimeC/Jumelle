//! End-to-end tests of the controller and the peer in one process, connected by OS pipes.
//! They run on every OS (NTFS on Windows CI, ext4 on Linux CI) and need no WSL.

use jumelle::{
    Direction, Durability, Progress, Session, Side, SkipReason, SyncOptions, SyncReport, serve,
};
use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    thread::JoinHandle,
};

struct Pair {
    _tmp: tempfile::TempDir,
    local: PathBuf,
    remote: PathBuf,
}

impl Pair {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let local = tmp.path().join("windows");
        let remote = tmp.path().join("wsl");
        fs::create_dir(&local).unwrap();
        fs::create_dir(&remote).unwrap();
        Self {
            _tmp: tmp,
            local,
            remote,
        }
    }

    fn connect(&self, options: SyncOptions) -> io::Result<Connected> {
        let (from_peer, to_controller) = io::pipe()?;
        let (from_controller, to_peer) = io::pipe()?;
        let root = self.remote.clone();
        let peer = std::thread::spawn(move || serve(&root, from_controller, to_controller));
        let session = Session::from_streams(&self.local, from_peer, to_peer, options)?;
        Ok(Connected {
            session: Some(session),
            peer: Some(peer),
        })
    }

    fn sync(&self, options: SyncOptions) -> io::Result<SyncReport> {
        self.connect(options)?.sync()
    }

    fn write(&self, side: Side, path: &str, data: &[u8]) {
        let p = self.path(side, path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    fn read(&self, side: Side, path: &str) -> Option<Vec<u8>> {
        fs::read(self.path(side, path)).ok()
    }

    fn path(&self, side: Side, path: &str) -> PathBuf {
        match side {
            Side::Windows => self.local.join(path),
            Side::Wsl => self.remote.join(path),
        }
    }
}

struct Connected {
    session: Option<Session>,
    peer: Option<JoinHandle<io::Result<()>>>,
}

impl Connected {
    fn sync(&mut self) -> io::Result<SyncReport> {
        self.session.as_mut().unwrap().sync()
    }
}

impl Drop for Connected {
    fn drop(&mut self) {
        drop(self.session.take());
        if let Some(peer) = self.peer.take() {
            let r = peer.join().expect("peer panicked");
            if !std::thread::panicking() {
                r.expect("peer failed");
            }
        }
    }
}

fn skipped(r: &SyncReport) -> Vec<(&str, Side, SkipReason)> {
    r.skipped
        .iter()
        .map(|s| (s.path.as_str(), s.side, s.reason))
        .collect()
}

fn listing(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            if e.file_type().unwrap().is_dir() {
                stack.push((e.path(), format!("{name}/")));
            } else {
                out.push(name);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn copies_both_ways_reports_conflicts_and_converges() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Windows, "a.txt", b"from windows");
    p.write(Side::Windows, "nested/deeper/é 文件.md", b"unicode");
    p.write(Side::Windows, "empty", b"");
    p.write(Side::Wsl, "b.txt", b"from wsl");
    p.write(Side::Wsl, "dir/c.bin", &[7; 70_000]);
    p.write(Side::Windows, "same", b"same");
    p.write(Side::Wsl, "same", b"same");
    p.write(Side::Windows, "conflict", b"ABCD");
    p.write(Side::Wsl, "conflict", b"WXYZ");

    let r = p.sync(SyncOptions::default())?;
    assert_eq!((r.to_windows, r.to_wsl), (2, 3), "{r:?}");
    assert_eq!(r.bytes_to_windows, 8 + 70_000);
    assert_eq!(r.conflicts, ["conflict"]);
    assert!(r.skipped.is_empty(), "{:?}", r.skipped);
    assert_eq!(p.read(Side::Windows, "dir/c.bin").unwrap(), vec![7; 70_000]);
    assert_eq!(
        p.read(Side::Wsl, "nested/deeper/é 文件.md").unwrap(),
        b"unicode"
    );
    assert_eq!(p.read(Side::Wsl, "empty").unwrap(), b"");
    assert_eq!(p.read(Side::Windows, "conflict").unwrap(), b"ABCD");
    assert_eq!(p.read(Side::Wsl, "conflict").unwrap(), b"WXYZ");
    assert_eq!(listing(&p.local), listing(&p.remote));

    let again = p.sync(SyncOptions::default())?;
    assert_eq!((again.to_windows, again.to_wsl), (0, 0));
    assert!(!again.is_converged(), "the conflict remains");
    p.write(Side::Windows, "conflict", b"WXYZ");
    assert!(p.sync(SyncOptions::default())?.is_converged());
    Ok(())
}

#[test]
fn large_files_and_size_boundaries() -> io::Result<()> {
    let p = Pair::new();
    let big: Vec<u8> = (0..(5 << 20) + 3).map(|i| (i * 31 % 251) as u8).collect();
    p.write(Side::Wsl, "big.bin", &big);
    p.write(Side::Windows, "one-mib", &vec![1; 1 << 20]);
    p.write(Side::Windows, "one-mib-plus", &vec![2; (1 << 20) + 1]);
    p.write(Side::Windows, "too-big", &vec![3; 6 << 20]);
    let r = p.sync(SyncOptions::default().max_file_size(5 << 20 | 3))?;
    assert_eq!((r.to_windows, r.to_wsl), (1, 2));
    assert_eq!(
        skipped(&r),
        [("too-big", Side::Windows, SkipReason::TooLarge)]
    );
    assert_eq!(p.read(Side::Windows, "big.bin").unwrap(), big);
    assert_eq!(
        p.read(Side::Wsl, "one-mib-plus").unwrap().len(),
        (1 << 20) + 1
    );
    Ok(())
}

#[test]
fn many_files_cross_list_chunks_in_both_modes() -> io::Result<()> {
    for durability in [Durability::Durable, Durability::Fast] {
        let p = Pair::new();
        for i in 0..2500i32 {
            p.write(
                Side::Windows,
                &format!("w/{}/{i}", i % 37),
                &i.to_le_bytes(),
            );
            p.write(
                Side::Wsl,
                &format!("l/{}/{i}", i % 41),
                &(i * 3).to_le_bytes(),
            );
        }
        let r = p.sync(SyncOptions::default().durability(durability).workers(3))?;
        assert_eq!((r.to_windows, r.to_wsl), (2500, 2500));
        assert_eq!(listing(&p.local), listing(&p.remote));
        assert_eq!(
            p.read(Side::Windows, "l/7/2467").unwrap(),
            (2467 * 3_i32).to_le_bytes()
        );
    }
    Ok(())
}

#[test]
fn exclusions_from_options_and_ignore_file() -> io::Result<()> {
    let p = Pair::new();
    p.write(
        Side::Windows,
        ".jumelleignore",
        b"# comment\n*.log\n!keep.log\n",
    );
    p.write(Side::Windows, "node_modules/pkg/index.js", b"x");
    p.write(Side::Windows, "app.log", b"x");
    p.write(Side::Windows, "keep.log", b"x");
    p.write(Side::Wsl, "target/debug/app", b"x");
    p.write(Side::Wsl, "Target2/file", b"x");
    p.write(Side::Wsl, ".git/config", b"never");
    p.write(Side::Windows, ".git/HEAD", b"never");
    p.write(Side::Wsl, "src/main.rs", b"fn main() {}");
    let r = p.sync(SyncOptions::default().ignore(["node_modules/", "/target/"]))?;
    let copied: Vec<_> = r.copied.iter().map(|c| c.path.as_str()).collect();
    assert_eq!(
        copied,
        [".jumelleignore", "Target2/file", "keep.log", "src/main.rs"]
    );
    assert!(p.read(Side::Wsl, ".git/HEAD").is_none());
    assert!(p.read(Side::Windows, ".git/config").is_none());
    // The ignore file can be disabled.
    let r = p.sync(
        SyncOptions::default()
            .ignore_file(None)
            .ignore(["node_modules/", "target/"]),
    )?;
    assert_eq!(
        r.copied.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(),
        ["app.log"]
    );
    // A bad pattern is a clear error, not a silent mis-sync.
    let err = p
        .sync(SyncOptions::default().ignore(["src/{unclosed"]))
        .unwrap_err();
    assert!(err.to_string().contains("ignore pattern"), "{err}");
    Ok(())
}

#[test]
fn direction_and_dry_run() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Windows, "w", b"w");
    p.write(Side::Wsl, "l", b"l");
    let dry = p.sync(SyncOptions::default().dry_run(true))?;
    assert!(dry.dry_run && !dry.is_converged());
    assert_eq!((dry.to_windows, dry.to_wsl), (1, 1));
    assert!(p.read(Side::Windows, "l").is_none() && p.read(Side::Wsl, "w").is_none());

    let r = p.sync(SyncOptions::default().direction(Direction::ToWsl))?;
    assert_eq!((r.to_windows, r.to_wsl), (0, 1));
    assert!(p.read(Side::Windows, "l").is_none());
    let r = p.sync(SyncOptions::default().direction(Direction::ToWindows))?;
    assert_eq!((r.to_windows, r.to_wsl), (1, 0));
    assert!(p.sync(SyncOptions::default().dry_run(true))?.is_converged());
    Ok(())
}

#[test]
fn type_conflicts_are_reported_and_the_rest_continues() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Windows, "shape", b"file");
    p.write(Side::Wsl, "shape/child", b"child");
    p.write(Side::Wsl, "fine", b"fine");
    let r = p.sync(SyncOptions::default())?;
    assert_eq!(r.to_windows, 1);
    assert_eq!(
        skipped(&r),
        [
            ("shape", Side::Wsl, SkipReason::TypeConflict),
            ("shape/child", Side::Windows, SkipReason::TypeConflict),
        ]
    );
    assert_eq!(p.read(Side::Windows, "shape").unwrap(), b"file");
    Ok(())
}

#[test]
fn a_session_picks_up_changes_between_rounds() -> io::Result<()> {
    let p = Pair::new();
    let mut c = p.connect(SyncOptions::default())?;
    p.write(Side::Windows, "one", b"1");
    assert_eq!(c.sync()?.to_wsl, 1);
    p.write(Side::Wsl, "two", b"2");
    assert_eq!(c.sync()?.to_windows, 1);
    // Same size, new contents, within the cache's racy window: must be seen.
    p.write(Side::Wsl, "two", b"3");
    let r = c.sync()?;
    assert_eq!(r.conflicts, ["two"]);
    fs::remove_file(p.path(Side::Wsl, "one"))?;
    assert_eq!(c.sync()?.to_wsl, 1, "a deleted copy is restored");
    Ok(())
}

#[test]
fn an_editor_save_during_the_sync_is_never_overwritten() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Wsl, "draft", b"incoming");
    p.write(Side::Wsl, "other", b"other");
    let target = p.path(Side::Windows, "draft");
    let options = SyncOptions::default().on_progress(move |e| {
        if let Progress::Planned { .. } = e {
            fs::write(&target, b"saved by the editor").unwrap();
        }
    });
    let r = p.sync(options)?;
    assert_eq!(skipped(&r), [("draft", Side::Windows, SkipReason::Exists)]);
    assert_eq!(
        p.read(Side::Windows, "draft").unwrap(),
        b"saved by the editor"
    );
    assert_eq!(p.read(Side::Windows, "other").unwrap(), b"other");
    Ok(())
}

#[test]
fn a_file_changed_after_the_scan_is_not_published() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Wsl, "log", b"version 1");
    p.write(Side::Wsl, "grows", b"short");
    let (log, grows) = (p.path(Side::Wsl, "log"), p.path(Side::Wsl, "grows"));
    let options = SyncOptions::default().on_progress(move |e| {
        if let Progress::Planned { .. } = e {
            fs::write(&log, b"version 2").unwrap();
            fs::OpenOptions::new()
                .append(true)
                .open(&grows)
                .unwrap()
                .write_all(b" and longer")
                .unwrap();
        }
    });
    let r = p.sync(options)?;
    assert_eq!(
        skipped(&r),
        [
            ("grows", Side::Windows, SkipReason::Changed),
            ("log", Side::Windows, SkipReason::Changed),
        ]
    );
    assert!(p.read(Side::Windows, "log").is_none());
    assert!(p.read(Side::Windows, "grows").is_none());
    // The next sync picks the stable version up.
    assert_eq!(p.sync(SyncOptions::default())?.to_windows, 2);
    Ok(())
}

#[test]
fn progress_reports_every_copied_file() -> io::Result<()> {
    let p = Pair::new();
    for i in 0..20 {
        p.write(Side::Windows, &format!("w{i}"), b"x");
        p.write(Side::Wsl, &format!("l{i}"), b"yy");
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let r = p.sync(SyncOptions::default().on_progress(move |e| {
        if let Progress::Copied { path, to, bytes } = e {
            sink.lock().unwrap().push((path.to_string(), *to, *bytes));
        }
    }))?;
    let mut seen = seen.lock().unwrap().clone();
    seen.sort();
    assert_eq!(seen.len(), 40);
    assert_eq!(r.copied.len(), 40);
    assert!(seen.iter().all(|(p, to, b)| match to {
        Side::Windows => p.starts_with('l') && *b == 2,
        Side::Wsl => p.starts_with('w') && *b == 1,
    }));
    Ok(())
}

#[test]
fn peer_errors_reach_the_caller() {
    let p = Pair::new();
    // A missing root would be created: make it a file instead.
    fs::remove_dir(&p.remote).unwrap();
    fs::write(&p.remote, b"not a folder").unwrap();
    let mut c = p.connect(SyncOptions::default()).unwrap();
    let err = c.sync().unwrap_err();
    assert!(err.to_string().contains("Linux folder"), "{err}");
    // The session is closed after a failure.
    assert_eq!(c.sync().unwrap_err().kind(), io::ErrorKind::NotConnected);
    c.peer.take().unwrap().join().unwrap().unwrap_err();
}

#[test]
fn an_outdated_peer_is_named_as_such() {
    let tmp = tempfile::tempdir().unwrap();
    let err = Session::from_streams(
        tmp.path(),
        io::Cursor::new(b"JUMELLE1\x00\x00\x00\x00".to_vec()),
        io::sink(),
        SyncOptions::default(),
    )
    .err()
    .unwrap();
    assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    assert!(err.to_string().contains("protocol 1"), "{err}");
}

#[test]
fn entry_limit_aborts_cleanly() {
    let p = Pair::new();
    for i in 0..30 {
        p.write(Side::Wsl, &format!("f{i}"), b"x");
    }
    let mut c = p.connect(SyncOptions::default().max_entries(10)).unwrap();
    let err = c.sync().unwrap_err();
    assert!(
        err.to_string().contains("entries") || err.kind() == io::ErrorKind::UnexpectedEof,
        "{err}"
    );
    assert_eq!(listing(&p.local), Vec::<String>::new());
    let _ = c.peer.take().unwrap().join();
}

#[cfg(unix)]
mod unix {
    use super::*;

    #[test]
    fn hostile_linux_entries_are_skipped_with_reasons() -> io::Result<()> {
        let p = Pair::new();
        let r = &p.remote;
        p.write(Side::Wsl, "ok", b"ok");
        p.write(Side::Wsl, "a:b", b"x");
        p.write(Side::Wsl, "CON.txt", b"x");
        p.write(Side::Wsl, "trailing.", b"x");
        p.write(Side::Wsl, "dir:bad/inside", b"x");
        std::os::unix::fs::symlink("/etc/passwd", r.join("link"))?;
        std::os::unix::fs::symlink("/", r.join("rootlink"))?;
        fs::write(r.join("hard1"), b"h")?;
        fs::hard_link(r.join("hard1"), r.join("hard2"))?;
        rustix_mkfifo(&r.join("fifo"))?;
        {
            use std::os::unix::ffi::OsStrExt;
            fs::write(r.join(std::ffi::OsStr::from_bytes(b"bad\xff")), b"x")?;
        }
        p.write(Side::Wsl, "Case", b"1");
        p.write(Side::Wsl, "case", b"2");
        p.write(Side::Wsl, ".GIT/hooks/pre-commit", b"evil");
        let report = p.sync(SyncOptions::default())?;
        assert_eq!(report.to_windows, 2, "{report:?}");
        let reasons: Vec<_> = skipped(&report)
            .into_iter()
            .map(|(p, _, r)| (p.to_owned(), r))
            .collect();
        assert_eq!(
            reasons,
            [
                ("CON.txt".to_owned(), SkipReason::InvalidName),
                ("a:b".into(), SkipReason::InvalidName),
                ("bad\u{FFFD}".into(), SkipReason::NonUtf8Name),
                ("case".into(), SkipReason::CaseCollision),
                ("dir:bad".into(), SkipReason::InvalidName),
                ("fifo".into(), SkipReason::Special),
                ("hard1".into(), SkipReason::HardLink),
                ("hard2".into(), SkipReason::HardLink),
                ("link".into(), SkipReason::Symlink),
                ("rootlink".into(), SkipReason::Symlink),
                ("trailing.".into(), SkipReason::InvalidName),
            ]
        );
        assert_eq!(listing(&p.local), ["Case", "ok"]);
        Ok(())
    }

    fn rustix_mkfifo(path: &Path) -> io::Result<()> {
        let status = std::process::Command::new("mkfifo").arg(path).status()?;
        assert!(status.success());
        Ok(())
    }

    #[test]
    fn a_directory_swapped_for_a_symlink_is_never_followed() -> io::Result<()> {
        let p = Pair::new();
        let outside = tempfile::tempdir()?;
        p.write(Side::Windows, "sub/file", b"data");
        let target = p.path(Side::Wsl, "sub");
        let outside_path = outside.path().to_path_buf();
        let options = SyncOptions::default().on_progress(move |e| {
            if let Progress::Planned { .. } = e {
                std::os::unix::fs::symlink(&outside_path, &target).unwrap();
            }
        });
        let r = p.sync(options)?;
        assert_eq!(r.to_wsl, 0);
        assert_eq!(r.skipped.len(), 1, "{:?}", r.skipped);
        assert!(
            fs::read_dir(outside.path())?.next().is_none(),
            "wrote through the link"
        );
        Ok(())
    }
}
