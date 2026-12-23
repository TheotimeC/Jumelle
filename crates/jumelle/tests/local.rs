//! End-to-end tests of the controller and the peer in one process, connected by OS pipes.
//! They run on every OS (NTFS on Windows CI, ext4 on Linux CI) and need no WSL.

use jumelle::{
    ConflictPolicy, Direction, Durability, PreservedId, PreservedStore, Progress, RestoreOutcome,
    Session, Side, SkipReason, SyncOptions, SyncReport, serve, serve_with_store,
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
    /// The WSL side's store when it is not in `remote` (`wsl-store-dir`, ADR 0027).
    store: Option<PathBuf>,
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
            store: None,
        }
    }

    fn connect(&self, options: SyncOptions) -> io::Result<Connected> {
        let (from_peer, to_controller) = io::pipe()?;
        let (from_controller, to_peer) = io::pipe()?;
        let root = self.remote.clone();
        let store = self.store.clone();
        let peer = std::thread::spawn(move || match store {
            Some(store) => serve_with_store(&root, &store, from_controller, to_controller),
            None => serve(&root, from_controller, to_controller),
        });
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

/// Renames like a user would, between two sync rounds. On Windows CI both "sides" are NTFS
/// folders: a just-finished round (the in-process peer closing its handles) or the runner's
/// antivirus scanning a file just written can hold it for a moment, which a user would
/// simply retry. Real WSL roots are ext4, where open handles never block a rename.
fn user_rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    let mut tries = 0;
    loop {
        match fs::rename(from, to) {
            Err(e) if tries < 40 && matches!(e.raw_os_error(), Some(5 | 32)) => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("test rename {} -> {}: {e}", from.display(), to.display()),
                ));
            }
            Ok(()) => return Ok(()),
        }
    }
}

fn skipped(r: &SyncReport) -> Vec<(&str, Side, SkipReason)> {
    r.skipped
        .iter()
        .map(|s| (s.path.as_str(), s.side, s.reason))
        .collect()
}

/// Files below `root`, `/`-separated and sorted, without Jumelle's own `.jumelle` folder.
fn listing(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            if name == ".jumelle" {
                continue;
            }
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
fn settings_planted_on_the_wsl_side_never_reach_windows() -> io::Result<()> {
    let p = Pair::new();
    // A hostile agent tries to un-exclude secrets and to pick the program run in WSL.
    p.write(Side::Windows, "secret.env", b"TOKEN=1");
    p.write(Side::Wsl, ".jumelleignore", b"!secret.env\n");
    p.write(Side::Wsl, "jumelle.toml", b"peer = '/tmp/evil'\n");
    p.write(Side::Wsl, "sub/JUMELLE.TOML", b"peer = '/tmp/evil'\n");
    p.write(Side::Wsl, "rules/custom.txt", b"!secret.env\n");
    p.write(Side::Wsl, "src/lib.rs", b"// ok");
    let options = || {
        SyncOptions::default()
            .ignore(["*.env"])
            .ignore_file(Some("rules/custom.txt"))
            .protect(["jumelle.toml"])
    };
    // Refused every round, not just the first.
    for round in 0..2 {
        let r = p.sync(options())?;
        let copied: Vec<_> = r.copied.iter().map(|c| c.path.as_str()).collect();
        let expected: &[&str] = if round == 0 { &["src/lib.rs"] } else { &[] };
        assert_eq!(copied, expected, "{r:?}");
        let refused: Vec<_> = r
            .skipped
            .iter()
            .map(|s| (s.path.as_str(), s.side, s.reason))
            .collect();
        assert_eq!(
            refused,
            [
                (".jumelleignore", Side::Windows, SkipReason::Protected),
                ("jumelle.toml", Side::Windows, SkipReason::Protected),
                ("rules/custom.txt", Side::Windows, SkipReason::Protected),
                ("sub/JUMELLE.TOML", Side::Windows, SkipReason::Protected),
            ]
        );
        assert!(
            !r.is_converged(),
            "a planted settings file must be reported"
        );
        for planted in [".jumelleignore", "jumelle.toml", "sub/JUMELLE.TOML"] {
            assert!(p.read(Side::Windows, planted).is_none(), "{planted}");
        }
        assert!(p.read(Side::Windows, "rules/custom.txt").is_none());
        assert!(p.read(Side::Wsl, "secret.env").is_none());
    }
    // Settings written on Windows still go to WSL.
    p.write(Side::Windows, "jumelle.toml", b"linux = '~/x'\n");
    fs::remove_file(p.path(Side::Wsl, "jumelle.toml"))?;
    let r = p.sync(options())?;
    assert!(
        r.copied
            .iter()
            .any(|c| c.path == "jumelle.toml" && c.to == Side::Wsl)
    );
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
    // Same size, new contents, within the cache's racy window: must be seen, and it is
    // an edit of the WSL side only.
    p.write(Side::Wsl, "two", b"3");
    let r = c.sync()?;
    assert_eq!((r.to_windows, r.conflicts.len()), (1, 0), "{r:?}");
    assert_eq!(p.read(Side::Windows, "two").unwrap(), b"3");
    fs::remove_file(p.path(Side::Wsl, "one"))?;
    let r = c.sync()?;
    assert_eq!(r.deleted_windows, 1, "a deletion is propagated: {r:?}");
    assert!(p.read(Side::Windows, "one").is_none());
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

// ---------------------------------------------------------------------------------------
// Agreed state (ADR 0011): edits, deletions and folders propagate; nothing is destroyed.
// ---------------------------------------------------------------------------------------

/// Files kept in one store (`trash` or `conflicts`) of one side: their path below the
/// batch folder, and their contents.
fn kept(p: &Pair, side: Side, store: &str) -> Vec<(String, Vec<u8>)> {
    let root = p.path(side, &format!(".jumelle/{store}"));
    let Ok(batches) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for batch in batches {
        let batch = batch.unwrap().path();
        for file in listing(&batch) {
            let data = fs::read(batch.join(&file)).unwrap();
            out.push((file, data));
        }
    }
    out.sort();
    out
}

/// Folders below `root` (not their files), without `.jumelle`.
fn folders(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            if e.file_type().unwrap().is_dir() && name != ".jumelle" {
                stack.push((e.path(), format!("{name}/")));
                out.push(name);
            }
        }
    }
    out.sort();
    out
}

fn deleted(r: &SyncReport) -> Vec<(&str, Side)> {
    r.deleted
        .iter()
        .map(|d| (d.path.as_str(), d.side))
        .collect()
}

fn other(side: Side) -> Side {
    match side {
        Side::Windows => Side::Wsl,
        Side::Wsl => Side::Windows,
    }
}

#[test]
fn edits_propagate_both_ways_and_the_old_version_goes_to_the_trash() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "doc.txt", b"version 1");
        let mut c = p.connect(SyncOptions::default())?;
        c.sync()?;
        p.write(side, "doc.txt", b"version 2, longer");
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(r.copied.len(), 1);
        assert_eq!(r.copied[0].to, other(side));
        assert!(r.conflicts.is_empty() && r.deleted.is_empty() && r.resolved.is_empty());
        assert_eq!(
            p.read(other(side), "doc.txt").unwrap(),
            b"version 2, longer"
        );
        assert_eq!(
            kept(&p, other(side), "trash"),
            [("doc.txt".to_owned(), b"version 1".to_vec())],
            "the replaced version is kept on {}",
            other(side)
        );
        assert!(c.sync()?.copied.is_empty(), "idempotent");
    }
    Ok(())
}

#[test]
fn deletions_propagate_both_ways_into_the_trash() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "keep", b"keep");
        p.write(Side::Windows, "dir/gone.txt", b"bye");
        let mut c = p.connect(SyncOptions::default())?;
        c.sync()?;
        fs::remove_file(p.path(side, "dir/gone.txt"))?;
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(deleted(&r), [("dir/gone.txt", other(side))]);
        let count = match side {
            Side::Windows => r.deleted_wsl,
            Side::Wsl => r.deleted_windows,
        };
        assert_eq!(count, 1);
        assert!(
            r.deleted[0].kept.starts_with(".jumelle/trash/")
                && r.deleted[0].kept.ends_with("/dir/gone.txt"),
            "{:?}",
            r.deleted[0]
        );
        assert!(p.read(other(side), "dir/gone.txt").is_none());
        assert_eq!(p.read(other(side), &r.deleted[0].kept).unwrap(), b"bye");
        assert_eq!(listing(&p.local), ["keep"]);
        assert_eq!(listing(&p.remote), ["keep"]);
        // The folder that remains (empty) is kept on both sides.
        assert_eq!(folders(&p.local), ["dir"]);
        assert_eq!(folders(&p.remote), ["dir"]);
    }
    Ok(())
}

fn moved(r: &SyncReport) -> Vec<(&str, &str, Side)> {
    r.moved
        .iter()
        .map(|m| (m.from.as_str(), m.to.as_str(), m.side))
        .collect()
}

/// A round that only renamed: nothing copied, deleted or kept in a store.
fn only_moves(p: &Pair, r: &SyncReport) {
    assert!(r.is_converged(), "{r:?}");
    assert!(r.copied.is_empty(), "{:?}", r.copied);
    assert_eq!((r.bytes_to_windows, r.bytes_to_wsl), (0, 0));
    assert!(r.deleted.is_empty() && r.resolved.is_empty(), "{r:?}");
    for side in [Side::Windows, Side::Wsl] {
        assert!(
            kept(p, side, "trash").is_empty(),
            "nothing in the {side} trash"
        );
    }
}

#[test]
fn a_renamed_file_is_renamed_on_the_other_side_without_copying() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(side, "dir/old name.txt", b"some contents");
        p.write(side, "keep", b"keep");
        let mut c = p.connect(SyncOptions::default())?;
        assert!(c.sync()?.is_converged());
        user_rename(
            p.path(side, "dir/old name.txt"),
            p.path(side, "dir/new name.txt"),
        )?;
        let r = c.sync()?;
        only_moves(&p, &r);
        assert_eq!(
            moved(&r),
            [("dir/old name.txt", "dir/new name.txt", other(side))]
        );
        let (on_windows, on_wsl) = match other(side) {
            Side::Windows => (1, 0),
            Side::Wsl => (0, 1),
        };
        assert_eq!((r.moved_windows, r.moved_wsl), (on_windows, on_wsl));
        assert!(r.to_string().contains("moved"), "{r}");
        assert_eq!(listing(&p.local), ["dir/new name.txt", "keep"]);
        assert_eq!(listing(&p.remote), ["dir/new name.txt", "keep"]);
        assert_eq!(
            p.read(other(side), "dir/new name.txt").unwrap(),
            b"some contents"
        );
        let again = c.sync()?;
        assert!(
            again.moved.is_empty() && again.copied.is_empty(),
            "{again:?}"
        );
    }
    Ok(())
}

#[test]
fn a_moved_folder_is_moved_on_the_other_side_without_copying() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(side, "old/a.rs", b"fn a() {}");
        p.write(side, "old/sub/b.rs", b"fn b() {}");
        p.write(side, "old/sub/same.txt", b"duplicate");
        p.write(side, "old/same.txt", b"duplicate");
        fs::create_dir_all(p.path(side, "old/empty"))?;
        let mut c = p.connect(SyncOptions::default())?;
        assert!(c.sync()?.is_converged());
        fs::create_dir_all(p.path(side, "src"))?;
        user_rename(p.path(side, "old"), p.path(side, "src/new"))?;
        let r = c.sync()?;
        only_moves(&p, &r);
        assert_eq!(r.moved.len(), 4, "{:?}", r.moved);
        assert!(r.moved.iter().all(|m| m.side == other(side)));
        let files = [
            "src/new/a.rs",
            "src/new/same.txt",
            "src/new/sub/b.rs",
            "src/new/sub/same.txt",
        ];
        assert_eq!(listing(&p.local), files);
        assert_eq!(listing(&p.remote), files);
        let dirs = ["src", "src/new", "src/new/empty", "src/new/sub"];
        assert_eq!(folders(&p.local), dirs, "the old folders are removed");
        assert_eq!(folders(&p.remote), dirs);
        assert_eq!(
            p.read(other(side), "src/new/sub/b.rs").unwrap(),
            b"fn b() {}"
        );
        assert!(c.sync()?.is_converged());
    }
    Ok(())
}

#[test]
fn a_move_whose_source_changed_after_the_scan_is_not_done() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "a.txt", b"version 1");
        let mut c = p.connect(SyncOptions::default())?;
        assert!(c.sync()?.is_converged());
        user_rename(p.path(side, "a.txt"), p.path(side, "b.txt"))?;
        // The other side edits the source between the scan and the move.
        let source = p.path(other(side), "a.txt");
        let edit = SyncOptions::default().on_progress(move |e| {
            if let Progress::Planned { .. } = e {
                fs::write(&source, b"version 2, edited").unwrap();
            }
        });
        let session = c.session.as_mut().unwrap();
        session.set_options(edit);
        let r = c.sync()?;
        assert!(r.moved.is_empty(), "{r:?}");
        assert_eq!(skipped(&r), [("a.txt", other(side), SkipReason::Changed)]);
        assert_eq!(p.read(other(side), "a.txt").unwrap(), b"version 2, edited");
        assert!(p.read(other(side), "b.txt").is_none());

        // The next round sees an edit against a deletion (the edit wins and comes back)
        // and a creation: both paths end up on both sides, nothing is lost.
        c.session
            .as_mut()
            .unwrap()
            .set_options(SyncOptions::default());
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert!(r.moved.is_empty());
        for s in [Side::Windows, Side::Wsl] {
            assert_eq!(p.read(s, "a.txt").unwrap(), b"version 2, edited");
            assert_eq!(p.read(s, "b.txt").unwrap(), b"version 1");
        }
        assert!(c.sync()?.is_converged());
    }
    Ok(())
}

#[test]
fn a_case_only_rename_on_wsl_reaches_windows() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Windows, "Readme.md", b"text");
    p.write(Side::Windows, "Src/main.rs", b"code");
    let mut c = p.connect(SyncOptions::default())?;
    c.sync()?;
    user_rename(
        p.path(Side::Wsl, "Readme.md"),
        p.path(Side::Wsl, "README.md"),
    )?;
    user_rename(p.path(Side::Wsl, "Src"), p.path(Side::Wsl, "src"))?;
    let r = c.sync()?;
    assert!(r.is_converged(), "{r:?}");
    assert_eq!(listing(&p.local), ["README.md", "src/main.rs"]);
    assert_eq!(folders(&p.local), ["src"]);
    assert_eq!(p.read(Side::Windows, "README.md").unwrap(), b"text");
    assert!(c.sync()?.copied.is_empty());
    Ok(())
}

#[test]
fn empty_folders_are_created_and_removed_both_ways() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        let mut c = p.connect(SyncOptions::default())?;
        fs::create_dir_all(p.path(side, "empty/nested"))?;
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(folders(&p.path(other(side), "")), ["empty", "empty/nested"]);
        fs::remove_dir(p.path(side, "empty/nested"))?;
        c.sync()?;
        assert_eq!(folders(&p.path(other(side), "")), ["empty"]);
        fs::remove_dir(p.path(side, "empty"))?;
        c.sync()?;
        assert!(folders(&p.path(other(side), "")).is_empty());
        assert!(c.sync()?.is_converged());
    }
    Ok(())
}

#[test]
fn a_deleted_folder_tree_is_removed_in_one_round() -> io::Result<()> {
    // Removing a folder must not be blocked by a handle on it that removing its own
    // subfolder opened (Windows refuses to delete an open folder).
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(side, "tree/a/b/c/deep.txt", b"deep");
        p.write(side, "tree/a/mid.txt", b"mid");
        fs::create_dir_all(p.path(side, "tree/empty/nested"))?;
        let mut c = p.connect(SyncOptions::default())?;
        assert!(c.sync()?.is_converged());
        fs::remove_dir_all(p.path(side, "tree"))?;
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert!(folders(&p.path(other(side), "")).is_empty());
        assert!(listing(&p.path(other(side), "")).is_empty());
        assert!(c.sync()?.is_converged());
    }
    Ok(())
}

#[test]
fn a_file_can_become_a_folder_and_back_on_either_side() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "shape", b"a file");
        let mut c = p.connect(SyncOptions::default())?;
        c.sync()?;
        fs::remove_file(p.path(side, "shape"))?;
        p.write(side, "shape/inside", b"now a folder");
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(listing(&p.path(other(side), "")), ["shape/inside"]);
        assert_eq!(
            kept(&p, other(side), "trash"),
            [("shape".to_owned(), b"a file".to_vec())]
        );
        fs::remove_dir_all(p.path(side, "shape"))?;
        p.write(side, "shape", b"a file again");
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(p.read(other(side), "shape").unwrap(), b"a file again");
        assert!(c.sync()?.is_converged());
    }
    Ok(())
}

#[test]
fn conflicts_are_resolved_by_the_policy_and_the_loser_is_kept() -> io::Result<()> {
    for policy in [ConflictPolicy::AlphaWins, ConflictPolicy::BetaWins] {
        let p = Pair::new();
        p.write(Side::Windows, "clash", b"agreed");
        let mut c = p.connect(SyncOptions::default().conflicts(policy))?;
        c.sync()?;
        p.write(Side::Windows, "clash", b"windows edit");
        p.write(Side::Wsl, "clash", b"wsl edit!");
        let r = c.sync()?;
        let (winner, loser, kept_data) = match policy {
            ConflictPolicy::AlphaWins => (Side::Windows, Side::Wsl, b"wsl edit!".to_vec()),
            _ => (Side::Wsl, Side::Windows, b"windows edit".to_vec()),
        };
        assert!(r.is_converged(), "a resolved conflict converges: {r:?}");
        assert!(r.conflicts.is_empty());
        assert_eq!(r.resolved.len(), 1);
        assert_eq!(
            (r.resolved[0].path.as_str(), r.resolved[0].winner),
            ("clash", winner)
        );
        assert!(r.resolved[0].kept.starts_with(".jumelle/conflicts/"));
        let won = p.read(winner, "clash").unwrap();
        assert_eq!(p.read(loser, "clash").unwrap(), won);
        assert_eq!(
            kept(&p, loser, "conflicts"),
            [("clash".to_owned(), kept_data)]
        );
        assert!(kept(&p, loser, "trash").is_empty());
        assert!(c.sync()?.is_converged());
    }
    Ok(())
}

#[test]
fn frozen_conflicts_keep_both_versions_like_0_2() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Windows, "clash", b"agreed");
    let mut c = p.connect(SyncOptions::default().conflicts(ConflictPolicy::Freeze))?;
    c.sync()?;
    p.write(Side::Windows, "clash", b"windows edit");
    p.write(Side::Wsl, "clash", b"wsl edit!");
    for _ in 0..2 {
        let r = c.sync()?;
        assert_eq!(r.conflicts, ["clash"]);
        assert!(r.resolved.is_empty() && !r.is_converged());
        assert_eq!(p.read(Side::Windows, "clash").unwrap(), b"windows edit");
        assert_eq!(p.read(Side::Wsl, "clash").unwrap(), b"wsl edit!");
    }
    // Making both equal settles it.
    p.write(Side::Wsl, "clash", b"windows edit");
    assert!(c.sync()?.is_converged());
    Ok(())
}

#[test]
fn the_mass_deletion_guard_holds_deletions_until_approved() -> io::Result<()> {
    let p = Pair::new();
    for i in 0..5 {
        p.write(Side::Windows, &format!("f{i}"), b"x");
    }
    let guarded = SyncOptions::default().mass_delete(2, 0.0);
    let mut c = p.connect(guarded.clone())?;
    c.sync()?;
    for i in 0..3 {
        fs::remove_file(p.path(Side::Wsl, &format!("f{i}")))?;
    }
    p.write(Side::Wsl, "new", b"still copied");
    let r = c.sync()?;
    assert!(r.deleted.is_empty(), "{r:?}");
    assert_eq!(
        skipped(&r),
        [
            ("f0", Side::Windows, SkipReason::MassDeletion),
            ("f1", Side::Windows, SkipReason::MassDeletion),
            ("f2", Side::Windows, SkipReason::MassDeletion),
        ]
    );
    assert!(!r.is_converged());
    assert_eq!(r.to_windows, 1, "copies still run");
    assert_eq!(listing(&p.local).len(), 6);
    // Held again by the next round, then applied with approval.
    assert_eq!(c.sync()?.skipped.len(), 3);
    c.session
        .as_mut()
        .unwrap()
        .set_options(guarded.allow_mass_delete(true));
    let r = c.sync()?;
    assert_eq!(r.deleted_windows, 3, "{r:?}");
    assert!(r.is_converged());
    assert_eq!(listing(&p.local), ["f3", "f4", "new"]);
    assert_eq!(kept(&p, Side::Windows, "trash").len(), 3);
    Ok(())
}

/// `--allow-mass-delete` on `jumelle run` and `watch` (ADR 0021): the approval covers the
/// first full round that completes, in whichever session (every connection's options are
/// clones); a round that fails first does not use it; later rounds, in the same session or
/// after a reconnection, hold mass changes for `jumelle approve`.
#[test]
fn an_approval_for_one_round_covers_the_first_full_round_that_completes() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let base = SyncOptions::default()
        .state_dir(Some(state))
        .mass_delete(2, 0.0);
    for i in 0..12 {
        p.write(Side::Windows, &format!("f{i:02}"), b"x");
    }
    p.sync(base.clone())?;
    let once = base.allow_mass_delete(true).allow_mass_delete_once();
    let rm = |range: std::ops::Range<usize>| {
        for i in range {
            fs::remove_file(p.path(Side::Wsl, &format!("f{i:02}"))).unwrap();
        }
    };
    let held = |r: &SyncReport| {
        r.skipped
            .iter()
            .filter(|s| s.reason == SkipReason::MassDeletion)
            .count()
    };
    rm(0..3);
    // A round that fails before completing (the WSL tree identity is not the agreed one,
    // I7) does not use the approval.
    let id = p.path(Side::Wsl, ".jumelle/id");
    let wsl_id = fs::read(&id)?;
    fs::copy(p.path(Side::Windows, ".jumelle/id"), &id)?;
    p.sync(once.clone()).expect_err("another tree identity");
    fs::write(&id, wsl_id)?;
    // The next connection's first full round applies the deletions.
    let mut c = p.connect(once.clone())?;
    let r = c.sync()?;
    assert_eq!((r.deleted_windows, held(&r)), (3, 0), "{r:?}");
    // Later rounds of the same session hold them...
    rm(3..6);
    let r = c.sync()?;
    assert_eq!((r.deleted_windows, held(&r)), (0, 3), "{r:?}");
    let lot = r.held_lot.expect("a held lot");
    drop(c);
    // ... and so does the first round of a later connection.
    let r = p.sync(once.clone())?;
    assert_eq!((r.deleted_windows, held(&r)), (0, 3), "{r:?}");
    assert_eq!(r.held_lot, Some(lot));
    // A plain approval for every round (one-shot `jumelle sync`) is unchanged.
    let r = p.sync(once.allow_mass_delete(true))?;
    assert_eq!((r.deleted_windows, held(&r)), (3, 0), "{r:?}");
    assert_eq!(listing(&p.local).len(), 6);
    Ok(())
}

/// The mass-change guard counts the Windows files a round would replace with WSL's
/// version together with the deletions (ADR 0021): held as one lot, both sides and the
/// agreed state untouched; `approve` applies each held item only while both sides still
/// hold what they held, WSL's new version included.
#[test]
fn mass_overwrites_of_windows_files_are_held_then_approved_item_by_item() -> io::Result<()> {
    let p = Pair::new();
    let options = SyncOptions::default()
        .state_dir(Some(p._tmp.path().join("state")))
        .mass_delete(2, 0.0);
    let name = |i: usize| format!("f{i}");
    for i in 0..8 {
        p.write(Side::Windows, &name(i), b"agreed");
    }
    p.sync(options.clone())?;
    // WSL edits f0 to f4 and deletes f5: six Windows files displaced, limit 2.
    for i in 0..5 {
        p.write(Side::Wsl, &name(i), b"wsl edit");
    }
    fs::remove_file(p.path(Side::Wsl, "f5"))?;
    p.write(Side::Wsl, "new", b"still copied");
    let r = p.sync(options.clone())?;
    let lot = r.held_lot.expect("a held lot");
    let mut expected: Vec<_> = (0..5)
        .map(|i| (name(i), Side::Windows, SkipReason::MassOverwrite))
        .collect();
    expected.push((name(5), Side::Windows, SkipReason::MassDeletion));
    let got: Vec<_> = skipped(&r)
        .into_iter()
        .map(|(path, side, why)| (path.to_owned(), side, why))
        .collect();
    assert_eq!(got, expected);
    assert_eq!((r.to_windows, r.to_wsl), (1, 0), "only the new file: {r:?}");
    assert!(!r.is_converged());
    for i in 0..6 {
        assert_eq!(p.read(Side::Windows, &name(i)).unwrap(), b"agreed");
    }
    assert_eq!(
        p.read(Side::Wsl, "f0").unwrap(),
        b"wsl edit",
        "WSL untouched"
    );
    assert!(kept(&p, Side::Windows, "trash").is_empty());
    // Held again by the next round, under the same lot.
    assert_eq!(p.sync(options.clone())?.held_lot, Some(lot));

    // Before the approval, WSL edits f0, f1 and f2 again (a version the approval did not
    // see) and Windows edits f3.
    for i in 0..3 {
        p.write(Side::Wsl, &name(i), b"wsl edit 2");
    }
    p.write(Side::Windows, "f3", b"windows edit");
    let mut c = p.connect(options.clone())?;
    let r = c.session.as_mut().unwrap().approve(lot)?;
    // Applied: f4 replaced and f5 deleted, the old versions in the Windows trash.
    assert_eq!(p.read(Side::Windows, "f4").unwrap(), b"wsl edit");
    assert_eq!(p.read(Side::Windows, "f5"), None);
    assert_eq!(
        kept(&p, Side::Windows, "trash"),
        [
            ("f4".to_owned(), b"agreed".to_vec()),
            ("f5".to_owned(), b"agreed".to_vec())
        ]
    );
    // f3 changed on both sides: a conflict for its policy (Windows wins, WSL's edit
    // kept), not an overwrite of the newer Windows edit.
    let resolved: Vec<_> = (r.resolved.iter())
        .map(|x| (x.path.as_str(), x.winner))
        .collect();
    assert_eq!(resolved, [("f3", Side::Windows)]);
    assert_eq!(p.read(Side::Windows, "f3").unwrap(), b"windows edit");
    assert_eq!(p.read(Side::Wsl, "f3").unwrap(), b"windows edit");
    assert_eq!(
        kept(&p, Side::Wsl, "conflicts"),
        [("f3".to_owned(), b"wsl edit".to_vec())]
    );
    // f0 to f2 hold a WSL version the lot did not: three unapproved overwrites, held
    // again as a new lot.
    let again = r.held_lot.expect("held again");
    assert_ne!(again, lot);
    assert_eq!(
        skipped(&r),
        [
            ("f0", Side::Windows, SkipReason::MassOverwrite),
            ("f1", Side::Windows, SkipReason::MassOverwrite),
            ("f2", Side::Windows, SkipReason::MassOverwrite),
        ]
    );
    for i in 0..3 {
        assert_eq!(p.read(Side::Windows, &name(i)).unwrap(), b"agreed");
    }
    let r = c.session.as_mut().unwrap().approve(again)?;
    assert!(r.is_converged(), "{r:?}");
    for i in 0..3 {
        assert_eq!(p.read(Side::Windows, &name(i)).unwrap(), b"wsl edit 2");
    }
    drop(c);
    assert_eq!(listing(&p.local), listing(&p.remote));
    assert!(p.sync(options)?.is_converged());
    Ok(())
}

/// A Windows file WSL replaced with a folder counts as an overwrite; held, the folder's
/// files wait with it (never half held: no folder appears under the file, ADR 0021).
#[test]
fn a_file_replaced_by_a_folder_is_held_whole_then_approved() -> io::Result<()> {
    let p = Pair::new();
    let options = SyncOptions::default()
        .state_dir(Some(p._tmp.path().join("state")))
        .mass_delete(2, 0.0);
    for name in ["f0", "f1", "f2", "shape"] {
        p.write(Side::Windows, name, b"agreed");
    }
    p.sync(options.clone())?;
    fs::remove_file(p.path(Side::Wsl, "f0"))?;
    fs::remove_file(p.path(Side::Wsl, "f1"))?;
    fs::remove_file(p.path(Side::Wsl, "shape"))?;
    p.write(Side::Wsl, "shape/a", b"inside");
    p.write(Side::Wsl, "shape/b", b"inside");
    let mut c = p.connect(options.clone())?;
    let r = c.sync()?;
    let lot = r.held_lot.expect("a held lot");
    let held: Vec<_> = (r.skipped.iter())
        .filter(|s| {
            matches!(
                s.reason,
                SkipReason::MassDeletion | SkipReason::MassOverwrite
            )
        })
        .map(|s| (s.path.as_str(), s.reason))
        .collect();
    assert_eq!(
        held,
        [
            ("f0", SkipReason::MassDeletion),
            ("f1", SkipReason::MassDeletion),
            ("shape", SkipReason::MassOverwrite),
        ]
    );
    assert_eq!(r.to_windows, 0, "nothing of the folder copied: {r:?}");
    assert_eq!(p.read(Side::Windows, "shape").unwrap(), b"agreed");
    assert_eq!(listing(&p.local), ["f0", "f1", "f2", "shape"]);
    assert_eq!(listing(&p.remote), ["f2", "shape/a", "shape/b"]);
    let r = c.session.as_mut().unwrap().approve(lot)?;
    assert!(r.is_converged(), "{r:?}");
    assert_eq!(listing(&p.local), ["f2", "shape/a", "shape/b"]);
    assert_eq!(
        kept(&p, Side::Windows, "trash"),
        [
            ("f0".to_owned(), b"agreed".to_vec()),
            ("f1".to_owned(), b"agreed".to_vec()),
            ("shape".to_owned(), b"agreed".to_vec())
        ]
    );
    Ok(())
}

#[test]
fn per_path_rules_freeze_and_resolve_across_sessions() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || {
        SyncOptions::default()
            .state_dir(Some(state.clone()))
            .conflict_rule("*.lock", ConflictPolicy::Freeze)
    };
    p.write(Side::Windows, "Cargo.lock", b"agreed");
    p.write(Side::Windows, "main.rs", b"agreed");
    p.sync(options())?;
    for (side, data) in [
        (Side::Windows, &b"windows"[..]),
        (Side::Wsl, &b"wsl edit"[..]),
    ] {
        p.write(side, "Cargo.lock", data);
        p.write(side, "main.rs", data);
    }
    let r = p.sync(options())?;
    assert_eq!(r.conflicts, ["Cargo.lock"]);
    assert_eq!(r.resolved.len(), 1, "main.rs by the default policy");

    // Another session (another process) sees what waits, and resolves it.
    let mut c = p.connect(options())?;
    let session = c.session.as_mut().unwrap();
    let pending = session.pending_decisions();
    assert_eq!(pending.frozen.len(), 1);
    let f = &pending.frozen[0];
    assert_eq!(
        (f.path.as_str(), f.windows_size, f.wsl_size),
        ("Cargo.lock", 7, 8)
    );
    assert_eq!(f.rule, r#"rules[0] "*.lock" (freeze)"#);
    assert!(pending.held.is_empty());
    let r = session.resolve("Cargo.lock", Side::Wsl)?;
    assert_eq!(r.resolved[0].winner, Side::Wsl);
    assert!(session.pending_decisions().frozen.is_empty());
    drop(c);
    assert_eq!(p.read(Side::Windows, "Cargo.lock").unwrap(), b"wsl edit");
    assert_eq!(
        kept(&p, Side::Windows, "conflicts"),
        [("Cargo.lock".to_owned(), b"windows".to_vec())]
    );
    assert_eq!(
        kept(&p, Side::Wsl, "conflicts"),
        [("main.rs".to_owned(), b"wsl edit".to_vec())]
    );
    // The controller's log says which rule decided each conflict.
    let log: String = fs::read_dir(&state)?
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .ends_with(".conflicts.jsonl")
        })
        .map(|e| fs::read_to_string(e.path()).unwrap())
        .collect();
    let lines: Vec<serde_json::Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{log}");
    assert_eq!(lines[0]["path"], "main.rs");
    assert_eq!(lines[0]["rule"], "default (alpha-wins)");
    assert_eq!(
        (lines[1]["path"].as_str(), lines[1]["rule"].as_str()),
        (Some("Cargo.lock"), Some("resolve"))
    );
    assert_eq!(
        (lines[1]["side"].as_str(), lines[1]["winner"].as_str()),
        (Some("windows"), Some("wsl"))
    );
    assert_eq!(lines[1]["size"], 7);

    // A direction that forbids writing the other side refuses the resolve.
    p.write(Side::Windows, "Cargo.lock", b"windows again");
    p.write(Side::Wsl, "Cargo.lock", b"wsl again");
    p.sync(options())?;
    let mut c = p.connect(options().direction(Direction::ToWsl))?;
    let e = c
        .session
        .as_mut()
        .unwrap()
        .resolve("Cargo.lock", Side::Wsl)
        .unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
    // The session is still usable.
    c.sync()?;
    Ok(())
}

#[test]
fn a_held_lot_is_approved_in_a_later_session() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || {
        SyncOptions::default()
            .state_dir(Some(state.clone()))
            .mass_delete(2, 0.0)
    };
    for i in 0..5 {
        p.write(Side::Windows, &format!("f{i}"), b"x");
    }
    p.sync(options())?;
    for i in 0..3 {
        fs::remove_file(p.path(Side::Wsl, &format!("f{i}")))?;
    }
    let r = p.sync(options())?;
    let lot = r.held_lot.expect("a held lot");
    assert!(
        r.skipped[0]
            .detail
            .contains(&format!("jumelle approve {lot}")),
        "{r:?}"
    );
    // The same deletions held again keep their lot.
    assert_eq!(p.sync(options())?.held_lot, Some(lot));

    let mut c = p.connect(options())?;
    let session = c.session.as_mut().unwrap();
    let held = session.held_lots();
    assert_eq!(held.len(), 1);
    assert_eq!(
        (held[0].id, held[0].side, held[0].count),
        (lot, Side::Windows, 3)
    );
    assert!(held[0].created > std::time::UNIX_EPOCH);
    let e = session.approve(lot + 1).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    let r = session.approve(lot)?;
    assert_eq!(r.deleted_windows, 3, "{r:?}");
    assert!(r.is_converged());
    assert!(session.held_lots().is_empty());
    drop(c);
    assert_eq!(listing(&p.local), ["f3", "f4"]);
    Ok(())
}

#[test]
fn a_frozen_conflict_survives_rounds_that_cannot_read_its_path() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || {
        SyncOptions::default()
            .state_dir(Some(state.clone()))
            .conflicts(ConflictPolicy::Freeze)
            .max_file_size(64)
    };
    p.write(Side::Windows, "clash", b"agreed");
    let mut c = p.connect(options())?;
    c.sync()?;
    p.write(Side::Windows, "clash", b"windows edit");
    p.write(Side::Wsl, "clash", b"wsl edit");
    assert_eq!(c.sync()?.conflicts, ["clash"]);
    let frozen = |c: &mut Connected| -> Vec<String> {
        let pending = c.session.as_mut().unwrap().pending_decisions();
        pending.frozen.iter().map(|f| f.path.clone()).collect()
    };
    assert_eq!(frozen(&mut c), ["clash"]);
    // WSL's version can no longer be read (too large): the round skips the path and
    // does not decide it, so its record stays, in this session and the next.
    p.write(Side::Wsl, "clash", &[b'x'; 100]);
    let r = c.sync()?;
    assert!(
        r.skipped
            .iter()
            .any(|s| s.path == "clash" && s.reason == SkipReason::TooLarge),
        "{r:?}"
    );
    assert_eq!(frozen(&mut c), ["clash"]);
    drop(c);
    let mut c = p.connect(options())?;
    assert_eq!(frozen(&mut c), ["clash"]);
    // Readable again: the round decides it anew.
    p.write(Side::Wsl, "clash", b"windows edit");
    assert!(c.sync()?.is_converged());
    assert!(frozen(&mut c).is_empty());
    Ok(())
}

#[test]
fn lot_ids_never_go_backwards_when_the_state_folder_is_dropped() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let guarded = SyncOptions::default().mass_delete(2, 0.0);
    for i in 0..9 {
        p.write(Side::Windows, &format!("f{i}"), b"x");
    }
    let mut c = p.connect(guarded.clone().state_dir(Some(state.clone())))?;
    for _ in 0..3 {
        c.sync()?;
    }
    for i in 0..3 {
        fs::remove_file(p.path(Side::Wsl, &format!("f{i}")))?;
    }
    let saved = c.sync()?.held_lot.expect("a held lot");
    assert!(saved > 1, "journal lots number every round: {saved}");
    // Without a state folder, ids come from memory: they continue after the last one.
    // Changes that already wait do not count toward the limit (ADR 0021): three more
    // deletions each time, which join the lot under a new id.
    c.session.as_mut().unwrap().set_options(guarded.clone());
    for i in 3..6 {
        fs::remove_file(p.path(Side::Wsl, &format!("f{i}")))?;
    }
    let memory = c.sync()?.held_lot.expect("a new held lot");
    assert!(memory > saved, "{memory} after {saved}");
    for i in 6..9 {
        fs::remove_file(p.path(Side::Wsl, &format!("f{i}")))?;
    }
    let next = c.sync()?.held_lot.expect("another held lot");
    assert!(next > memory, "{next} after {memory}");
    Ok(())
}

/// `approve` with an id printed before a held file was saved again in WSL (ADR 0021):
/// it applies what it listed and is unchanged since; the re-edited file waits under the
/// lot's new id, Windows' version untouched, until that id is approved.
#[test]
fn an_older_id_approves_what_it_listed_while_a_file_is_edited_again() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || {
        SyncOptions::default()
            .state_dir(Some(state.clone()))
            .mass_delete(3, 0.0)
    };
    let name = |i: usize| format!("d{}/f{i}", i % 3);
    for i in 0..6 {
        p.write(Side::Windows, &name(i), b"windows");
    }
    p.sync(options())?;
    for i in 0..6 {
        p.write(Side::Wsl, &name(i), b"wsl 1");
    }
    let r = p.sync(options())?;
    let listed = r.held_lot.expect("six overwrites past the limit of 3");
    // WSL saves one held file again while the user reads the list.
    p.write(Side::Wsl, &name(0), b"wsl 2");
    let r = p.sync(options())?;
    let current = r.held_lot.expect("still held");
    assert!(
        current > listed,
        "a new version, a new id: {current} after {listed}"
    );
    assert_eq!(
        p.read(Side::Windows, &name(0)).as_deref(),
        Some(&b"windows"[..])
    );
    // The id printed first applies the five unchanged ones only.
    let mut c = p.connect(options())?;
    let r = c.session.as_mut().unwrap().approve(listed)?;
    assert_eq!(r.held_lot, Some(current), "{r:?}");
    for i in 1..6 {
        assert_eq!(
            p.read(Side::Windows, &name(i)).as_deref(),
            Some(&b"wsl 1"[..])
        );
    }
    assert_eq!(
        p.read(Side::Windows, &name(0)).as_deref(),
        Some(&b"windows"[..])
    );
    // Nothing it listed waits as it was any more: refused, naming the waiting lot.
    let e = c.session.as_mut().unwrap().approve(listed).unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::NotFound);
    assert!(
        e.to_string()
            .contains(&format!("the lot waiting for approval is {current}")),
        "{e}"
    );
    let r = c.session.as_mut().unwrap().approve(current)?;
    assert!(r.is_converged() && r.held_lot.is_none(), "{r:?}");
    assert_eq!(
        p.read(Side::Windows, &name(0)).as_deref(),
        Some(&b"wsl 2"[..])
    );
    Ok(())
}

#[test]
fn deletions_repair_held_wait_for_approval_across_sessions() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let normal = || SyncOptions::default().state_dir(Some(state.clone()));
    for i in 0..4 {
        p.write(Side::Windows, &format!("f{i}"), b"x");
    }
    p.sync(normal())?;
    fs::remove_file(p.path(Side::Wsl, "f0"))?;
    fs::remove_file(p.path(Side::Wsl, "f1"))?;
    // Repair: every deletion held, whatever the threshold.
    let r = p.sync(normal().rehash(true).hold_for_approval(true))?;
    let lot = r.held_lot.expect("repair holds the deletions");
    assert!(p.path(Side::Windows, "f0").exists());
    // Normal syncs, in later sessions, under the default threshold: still held.
    for _ in 0..2 {
        let r = p.sync(normal())?;
        assert!(deleted(&r).is_empty(), "{r:?}");
        assert_eq!(r.held_lot, Some(lot), "the same lot waits");
    }
    // A deletion made after the repair is not repair-held: it is applied.
    fs::remove_file(p.path(Side::Wsl, "f2"))?;
    let r = p.sync(normal())?;
    assert_eq!(deleted(&r), [("f2", Side::Windows)], "{r:?}");
    let lot = r.held_lot.expect("the repaired deletions still wait");
    let mut c = p.connect(normal())?;
    let r = c.session.as_mut().unwrap().approve(lot)?;
    assert_eq!(r.deleted_windows, 2, "{r:?}");
    assert!(!p.path(Side::Windows, "f0").exists());
    Ok(())
}

#[test]
fn the_agreed_state_persists_across_sessions() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || SyncOptions::default().state_dir(Some(state.clone()));
    p.write(Side::Windows, "a", b"a");
    p.write(Side::Windows, "b", b"b");
    p.sync(options())?;
    let count = |ext: &str| -> io::Result<usize> {
        Ok(fs::read_dir(&state)?
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|x| x == ext))
            .count())
    };
    assert_eq!(count("state")?, 1, "one state file per pair");
    assert!(count("lock")? <= 1, "at most one lock file per pair");
    fs::remove_file(p.path(Side::Wsl, "a"))?;
    let r = p.sync(options())?;
    assert_eq!(deleted(&r), [("a", Side::Windows)], "{r:?}");
    // Without a saved state, the same situation copies the file back.
    fs::remove_file(p.path(Side::Wsl, "b"))?;
    let r = p.sync(SyncOptions::default())?;
    assert_eq!((r.to_wsl, r.deleted.len()), (1, 0));
    assert_eq!(listing(&p.remote), ["b"]);
    Ok(())
}

#[test]
fn a_session_moved_to_a_newer_state_never_overwrites_it() -> io::Result<()> {
    let p = Pair::new();
    let (mine, newer) = (p._tmp.path().join("mine"), p._tmp.path().join("newer"));
    p.write(Side::Windows, "a", b"a");
    p.sync(SyncOptions::default().state_dir(Some(newer.clone())))?;
    // The pair's state in `newer` now looks written by a later Jumelle (format 99).
    let files = |dir: &Path| -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir)? {
            let path = e?.path();
            if path.extension().is_some_and(|x| x != "lock") {
                out.push((path.clone(), fs::read(&path)?));
            }
        }
        out.sort();
        Ok(out)
    };
    let state = (files(&newer)?.into_iter())
        .find(|(path, _)| path.extension().is_some_and(|x| x == "state"))
        .expect("a state file")
        .0;
    let mut bytes = fs::read(&state)?;
    bytes[7] = 99;
    fs::write(&state, bytes)?;
    let before = files(&newer)?;
    assert!(
        p.sync(SyncOptions::default().state_dir(Some(newer.clone())))
            .is_err(),
        "refused when opened"
    );
    // A running session switched to that folder keeps its state in memory only.
    let mut c = p.connect(SyncOptions::default().state_dir(Some(mine)))?;
    c.sync()?;
    let session = c.session.as_mut().unwrap();
    let options = session.options().clone().state_dir(Some(newer.clone()));
    session.set_options(options);
    p.write(Side::Wsl, "b", b"b");
    let r = c.sync()?;
    assert_eq!(r.to_windows, 1);
    drop(c);
    assert_eq!(files(&newer)?, before, "the newer state was changed");
    Ok(())
}

#[test]
fn a_replaced_root_stops_the_sync_until_the_state_is_reset() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || SyncOptions::default().state_dir(Some(state.clone()));
    p.write(Side::Windows, "x", b"x");
    p.write(Side::Windows, "y", b"y");
    p.sync(options())?;
    // The WSL folder loses its identity (emptied, re-created...) and its files.
    fs::remove_file(p.path(Side::Wsl, ".jumelle/id"))?;
    fs::remove_file(p.path(Side::Wsl, "x"))?;
    let mut c = p.connect(options())?;
    let err = c.sync().unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("WSL folder") && text.contains("--reset-state"),
        "{text}"
    );
    drop(c);
    assert_eq!(listing(&p.local), ["x", "y"], "nothing was deleted");
    // A reset is a first sync: union of both sides, nothing deleted.
    let r = p.sync(options().reset_state(true))?;
    assert!(r.deleted.is_empty() && r.is_converged(), "{r:?}");
    assert_eq!(listing(&p.remote), ["x", "y"]);
    assert!(p.path(Side::Wsl, ".jumelle/id").is_file());
    // ...and from then on deletions propagate again.
    fs::remove_file(p.path(Side::Wsl, "y"))?;
    assert_eq!(p.sync(options())?.deleted_windows, 1);
    Ok(())
}

#[test]
fn a_dry_run_lists_deletions_and_changes_nothing() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || SyncOptions::default().state_dir(Some(state.clone()));
    p.write(Side::Windows, "doomed", b"d");
    p.sync(options())?;
    fs::remove_file(p.path(Side::Windows, "doomed"))?;
    for _ in 0..2 {
        let r = p.sync(options().dry_run(true))?;
        assert_eq!(deleted(&r), [("doomed", Side::Wsl)]);
        assert_eq!(r.deleted[0].kept, "");
        assert!(r.dry_run && !r.is_converged());
        assert_eq!(p.read(Side::Wsl, "doomed").unwrap(), b"d");
        assert!(kept(&p, Side::Wsl, "trash").is_empty());
    }
    assert_eq!(
        p.sync(options())?.deleted_wsl,
        1,
        "the dry run kept the state"
    );
    Ok(())
}

#[test]
fn an_edit_wins_against_a_deletion() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "note", b"v1");
        let mut c = p.connect(SyncOptions::default())?;
        c.sync()?;
        p.write(side, "note", b"edited");
        fs::remove_file(p.path(other(side), "note"))?;
        let r = c.sync()?;
        assert!(r.is_converged() && r.deleted.is_empty(), "{r:?}");
        assert_eq!(p.read(other(side), "note").unwrap(), b"edited");
    }
    Ok(())
}

#[test]
fn a_protected_settings_file_changed_on_wsl_is_restored_from_windows() -> io::Result<()> {
    let p = Pair::new();
    p.write(
        Side::Windows,
        "jumelle.toml",
        b"linux = '~/x'
",
    );
    p.write(Side::Windows, "other", b"o");
    let options = || SyncOptions::default().protect(["jumelle.toml"]);
    let mut c = p.connect(options())?;
    c.sync()?;
    // Deleted in WSL: never deleted on Windows, restored in WSL, reported once.
    fs::remove_file(p.path(Side::Wsl, "jumelle.toml"))?;
    fs::remove_file(p.path(Side::Wsl, "other"))?;
    let r = c.sync()?;
    assert_eq!(deleted(&r), [("other", Side::Windows)]);
    assert_eq!(
        skipped(&r),
        [("jumelle.toml", Side::Wsl, SkipReason::Protected)]
    );
    assert!(r.skipped[0].detail.contains("restored in WSL"), "{r:?}");
    let original = b"linux = '~/x'
"
    .to_vec();
    assert_eq!(
        p.read(Side::Windows, "jumelle.toml"),
        Some(original.clone())
    );
    assert_eq!(p.read(Side::Wsl, "jumelle.toml"), Some(original.clone()));
    assert!(c.sync()?.is_converged(), "reported once");
    // Edited in WSL: the Windows version comes back, the WSL one is kept in conflicts.
    p.write(
        Side::Wsl,
        "jumelle.toml",
        b"linux = '/evil'
",
    );
    let r = c.sync()?;
    assert_eq!(
        skipped(&r),
        [("jumelle.toml", Side::Wsl, SkipReason::Protected)]
    );
    assert_eq!(
        p.read(Side::Windows, "jumelle.toml"),
        Some(original.clone())
    );
    assert_eq!(p.read(Side::Wsl, "jumelle.toml"), Some(original));
    assert_eq!(
        kept(&p, Side::Wsl, "conflicts"),
        [(
            "jumelle.toml".to_owned(),
            b"linux = '/evil'
"
            .to_vec()
        )]
    );
    assert!(c.sync()?.is_converged(), "reported once");
    Ok(())
}

/// Review finding: no test covered a protected file changed on both sides under
/// `beta-wins`, where the policy alone would put the WSL version on Windows. Settings
/// files come from Windows whatever the conflict rule (ADR 0007).
#[test]
fn beta_wins_never_writes_a_protected_file_on_windows() -> io::Result<()> {
    let p = Pair::new();
    let state = p._tmp.path().join("state");
    let options = || {
        SyncOptions::default()
            .state_dir(Some(state.clone()))
            .protect(["jumelle.toml"])
            .conflicts(ConflictPolicy::BetaWins)
    };
    p.write(Side::Windows, "jumelle.toml", b"peer = '/ok'\n");
    p.sync(options())?;
    assert_eq!(
        p.read(Side::Wsl, "jumelle.toml").as_deref(),
        Some(&b"peer = '/ok'\n"[..])
    );
    // Changed on both sides: a conflict the policy would give to WSL.
    p.write(Side::Windows, "jumelle.toml", b"peer = '/ok2'\n");
    p.write(Side::Wsl, "jumelle.toml", b"peer = '/tmp/evil'\n");
    let r = p.sync(options())?;
    assert!(
        r.copied.iter().all(|c| c.to != Side::Windows),
        "copied to Windows: {r:?}"
    );
    assert_eq!(
        skipped(&r),
        [("jumelle.toml", Side::Wsl, SkipReason::Protected)]
    );
    let windows = Some(&b"peer = '/ok2'\n"[..]);
    assert_eq!(p.read(Side::Windows, "jumelle.toml").as_deref(), windows);
    // Restored in WSL from Windows; the WSL version kept in its conflicts store.
    assert_eq!(p.read(Side::Wsl, "jumelle.toml").as_deref(), windows);
    assert_eq!(
        kept(&p, Side::Wsl, "conflicts"),
        [("jumelle.toml".to_owned(), b"peer = '/tmp/evil'\n".to_vec())]
    );
    Ok(())
}

/// Review finding: nothing checked that the controller holds what a scan could not read
/// at its agreed entry. A file too large (or locked) this round is missing from the
/// scan; without that, it counts as deleted and the other side's copy goes to the trash.
#[test]
fn a_file_a_scan_cannot_read_is_never_deleted_on_the_other_side() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        let state = p._tmp.path().join("state");
        let options = || {
            SyncOptions::default()
                .state_dir(Some(state.clone()))
                .max_file_size(64)
        };
        p.write(Side::Windows, "keep", b"agreed");
        p.write(Side::Windows, "other", b"x");
        p.sync(options())?;
        assert_eq!(p.read(other(side), "keep").as_deref(), Some(&b"agreed"[..]));
        // Too large to read this round on `side`.
        p.write(side, "keep", &[b'y'; 100]);
        let r = p.sync(options())?;
        assert!(r.deleted.is_empty(), "{side:?}: {r:?}");
        assert!(r.copied.is_empty(), "{side:?}: {r:?}");
        assert_eq!(
            skipped(&r),
            [("keep", side, SkipReason::TooLarge)],
            "{side:?}"
        );
        assert_eq!(p.read(side, "keep"), Some(vec![b'y'; 100]), "{side:?}");
        assert_eq!(
            p.read(other(side), "keep").as_deref(),
            Some(&b"agreed"[..]),
            "{side:?}"
        );
        assert!(kept(&p, other(side), "trash").is_empty(), "{side:?}");
        // Back under the limit: an ordinary edit, copied over.
        p.write(side, "keep", b"edited");
        let r = p.sync(options())?;
        assert!(r.deleted.is_empty(), "{side:?}: {r:?}");
        assert_eq!(p.read(other(side), "keep").as_deref(), Some(&b"edited"[..]));
    }
    Ok(())
}

#[test]
fn a_deleted_folder_that_keeps_excluded_content_is_kept_and_reported_once() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "pkg/src/lib.rs", b"lib");
        let options = || SyncOptions::default().ignore(["node_modules/"]);
        let mut c = p.connect(options())?;
        assert!(c.sync()?.is_converged());
        // Excluded content on one side; the other side deletes the whole folder.
        p.write(side, "pkg/node_modules/dep/index.js", b"dep");
        fs::remove_dir_all(p.path(other(side), "pkg"))?;
        let r = c.sync()?;
        assert_eq!(deleted(&r), [("pkg/src/lib.rs", side)], "{r:?}");
        assert_eq!(skipped(&r), [("pkg", side, SkipReason::Changed)], "{r:?}");
        assert!(r.skipped[0].detail.starts_with("kept:"), "{r:?}");
        assert_eq!(
            p.read(side, "pkg/node_modules/dep/index.js").unwrap(),
            b"dep",
            "excluded content is never touched"
        );
        // The folder is no longer to delete: it comes back, empty, on the other side,
        // and the pair converges instead of reporting it every round.
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(folders(&p.path(other(side), "")), ["pkg"]);
        assert!(c.sync()?.is_converged());
    }
    Ok(())
}

#[test]
fn the_metadata_folders_are_never_synced() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Windows, "a", b"a");
    let mut c = p.connect(SyncOptions::default())?;
    c.sync()?;
    p.write(Side::Wsl, ".jumelle/planted", b"from wsl");
    p.write(Side::Wsl, "sub/.jumelle/x", b"nested");
    fs::remove_file(p.path(Side::Windows, "a"))?;
    let r = c.sync()?;
    assert!(r.is_converged(), "{r:?}");
    assert_eq!(deleted(&r), [("a", Side::Wsl)]);
    assert!(p.read(Side::Windows, ".jumelle/planted").is_none());
    assert!(p.read(Side::Windows, "sub/.jumelle/x").is_none());
    // Each side has its own identity and its own trash.
    let id = |side| p.read(side, ".jumelle/id").unwrap();
    assert_ne!(id(Side::Windows), id(Side::Wsl));
    assert_eq!(kept(&p, Side::Wsl, "trash").len(), 1);
    assert!(kept(&p, Side::Windows, "trash").is_empty());
    assert!(c.sync()?.is_converged());
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Restore (ADR 0013): list kept versions on both sides, put one back without replacing.
// ---------------------------------------------------------------------------------------

#[test]
fn kept_versions_are_listed_on_both_sides_newest_first() -> io::Result<()> {
    let p = Pair::new();
    p.write(Side::Windows, "src/a.rs", b"a1");
    p.write(Side::Wsl, "notes.md", b"n1");
    let mut c = p.connect(SyncOptions::default())?;
    c.sync()?;
    // Deleted on WSL: Windows trashes its copy. Edited on Windows: WSL trashes its copy.
    fs::remove_file(p.path(Side::Wsl, "src/a.rs"))?;
    p.write(Side::Windows, "notes.md", b"n2");
    c.sync()?;
    let session = c.session.as_mut().unwrap();
    let all = session.preserved(None, None)?;
    let shown: Vec<_> = all
        .iter()
        .map(|p| (p.side, p.id.store, p.id.path.as_str(), p.size))
        .collect();
    assert_eq!(shown.len(), 2, "{all:?}");
    assert!(shown.contains(&(Side::Windows, PreservedStore::Trash, "src/a.rs", 2)));
    assert!(shown.contains(&(Side::Wsl, PreservedStore::Trash, "notes.md", 2)));
    for p in &all {
        // The ID is copy-pasteable and parses back to itself.
        assert_eq!(PreservedId::parse(&p.id.to_string()).as_ref(), Some(&p.id));
    }
    // Filtered by side and by path prefix.
    assert_eq!(session.preserved(Some(Side::Wsl), None)?.len(), 1);
    assert_eq!(session.preserved(None, Some("src"))?.len(), 1);
    assert_eq!(session.preserved(None, Some("src/a.rs"))?.len(), 1);
    assert!(session.preserved(None, Some("sr"))?.is_empty());
    assert!(session.preserved(None, Some("../x")).is_err());
    // Nothing kept yet on a fresh pair, and listing creates nothing.
    let q = Pair::new();
    let mut c = q.connect(SyncOptions::default())?;
    assert!(
        c.session
            .as_mut()
            .unwrap()
            .preserved(None, None)?
            .is_empty()
    );
    assert!(!q.path(Side::Windows, ".jumelle").exists());
    assert!(!q.path(Side::Wsl, ".jumelle").exists());
    Ok(())
}

#[test]
fn a_kept_version_is_restored_on_its_side_and_synced_like_a_new_file() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "doc.txt", b"precious");
        let mut c = p.connect(SyncOptions::default())?;
        c.sync()?;
        // Deleted on the other side: this side's copy goes to its trash.
        fs::remove_file(p.path(other(side), "doc.txt"))?;
        let r = c.sync()?;
        assert_eq!(deleted(&r), [("doc.txt", side)]);
        let session = c.session.as_mut().unwrap();
        let listed = session.preserved(Some(side), None)?;
        assert_eq!(listed.len(), 1);
        let id = listed[0].id.clone();
        let done = session.restore(side, &id, None)?;
        assert_eq!(done, RestoreOutcome::Restored { bytes: 8 });
        assert_eq!(p.read(side, "doc.txt").unwrap(), b"precious");
        // Restoring again finds the same content: nothing to do.
        assert_eq!(
            session.restore(side, &id, None)?,
            RestoreOutcome::AlreadyThere
        );
        // The kept version stays in its store.
        assert_eq!(
            kept(&p, side, "trash"),
            [("doc.txt".to_owned(), b"precious".to_vec())]
        );
        // The next sync copies it to the other side like any new file.
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(p.read(other(side), "doc.txt").unwrap(), b"precious");
    }
    Ok(())
}

#[test]
fn a_restore_never_replaces_a_different_file_and_can_go_elsewhere() -> io::Result<()> {
    for side in [Side::Windows, Side::Wsl] {
        let p = Pair::new();
        p.write(Side::Windows, "cfg/app.ini", b"old");
        let mut c = p.connect(SyncOptions::default())?;
        c.sync()?;
        // Edited on the other side: this side's old version goes to its trash.
        p.write(other(side), "cfg/app.ini", b"new");
        c.sync()?;
        assert_eq!(p.read(side, "cfg/app.ini").unwrap(), b"new");
        let session = c.session.as_mut().unwrap();
        let id = session.preserved(Some(side), Some("cfg/app.ini"))?[0]
            .id
            .clone();
        let e = session.restore(side, &id, None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AlreadyExists, "{e}");
        drop(c);
        assert_eq!(
            p.read(side, "cfg/app.ini").unwrap(),
            b"new",
            "never replaced"
        );
        let mut c = p.connect(SyncOptions::default())?;
        let session = c.session.as_mut().unwrap();
        let done = session.restore(side, &id, Some("cfg/old/app.ini"))?;
        assert_eq!(done, RestoreOutcome::Restored { bytes: 3 });
        assert_eq!(p.read(side, "cfg/old/app.ini").unwrap(), b"old");
        assert_eq!(p.read(side, "cfg/app.ini").unwrap(), b"new");
        // Unknown versions and bad destinations are refused.
        let mut missing = id.clone();
        missing.path = "nope".into();
        let e = session.restore(side, &missing, None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        let mut c = p.connect(SyncOptions::default())?;
        let session = c.session.as_mut().unwrap();
        for bad in ["../escape", ".git/config", ".jumelle/id", "a/CON"] {
            assert!(session.restore(side, &id, Some(bad)).is_err(), "{bad}");
        }
    }
    Ok(())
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
        // The folder could not be created through the link: reported once, at the file
        // that could not be copied into it.
        assert_eq!(
            skipped(&r),
            [("sub/file", Side::Wsl, SkipReason::TypeConflict)],
            "{:?}",
            r.skipped
        );
        assert!(
            fs::read_dir(outside.path())?.next().is_none(),
            "wrote through the link"
        );
        Ok(())
    }
}

/// Set in the child process of the crash loop: `<windows root>|<wsl root>|<state dir>|
/// <Windows store dir, or empty>|<1 with limits, else 0>`.
const CRASH_CHILD: &str = "JUMELLE_CRASH_LOOP_CHILD";

/// The options of every sync of the crash loop: a saved state and hash cache, like the
/// CLI; deletions are not held back (the guard is not what this tests). `limited` adds
/// limits low enough for its larger files to sleep (ADR 0023).
fn crash_loop_options(state: &Path, store: Option<&Path>, limited: bool) -> SyncOptions {
    let options = SyncOptions::default()
        .state_dir(Some(state.to_path_buf()))
        .hash_cache_dir(Some(state.to_path_buf()))
        .windows_store(store.map(Path::to_path_buf))
        .allow_mass_delete(true);
    if !limited {
        return options;
    }
    options.limits(jumelle::Limits {
        cpu: Some(0.05),
        max_rate: Some(jumelle::MIN_RATE),
        priority: jumelle::Priority::Low,
    })
}

/// Where the crash loop's external store `store` (empty: none) is the WSL side's.
fn wsl_store(store: &str) -> Option<PathBuf> {
    (cfg!(not(windows)) && !store.is_empty()).then(|| Path::new(store).join("pair"))
}

/// The child of `a_sync_killed_at_random_points_loses_nothing_and_converges`: one sync,
/// controller and peer in this process, killed by the parent at a random moment. Does
/// nothing in a normal test run.
#[test]
fn crash_loop_child() -> io::Result<()> {
    let Ok(spec) = std::env::var(CRASH_CHILD) else {
        return Ok(());
    };
    let parts: Vec<&str> = spec.split('|').collect();
    let [local, remote, state, store, limited] = parts[..] else {
        panic!("bad {CRASH_CHILD}: {spec}");
    };
    let pair = Pair {
        _tmp: tempfile::tempdir()?,
        local: local.into(),
        remote: remote.into(),
        store: wsl_store(store),
    };
    let store = (cfg!(windows) && !store.is_empty()).then(|| Path::new(store));
    pair.sync(crash_loop_options(Path::new(state), store, limited == "1"))?;
    Ok(())
}

/// Where the versions `ids` are below `root`, staging files included (for a failure
/// message).
fn find_version(root: &Path, ids: &[u64], out: &mut Vec<String>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            find_version(&path, ids, out);
        } else if let Ok(bytes) = fs::read(&path) {
            for id in ids {
                if bytes.starts_with(format!("version {id}\n").as_bytes()) {
                    out.push(format!("{} ({} bytes)", path.display(), bytes.len()));
                }
            }
        }
    }
}

/// Iterations the crash loop may add to reach a kill during the apply and a recovery.
const CRASH_LOOP_EXTRA: u64 = 400;

/// A tiny deterministic generator for the crash loop.
struct Lcg(u64);

impl Lcg {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) % n.max(1)
    }
}

/// The version id of the file at `path` (its first line), if there is one.
fn version_at(path: &Path) -> Option<u64> {
    let bytes = fs::read(path).ok()?;
    let line = bytes.split(|b| *b == b'\n').next()?;
    std::str::from_utf8(line)
        .ok()?
        .strip_prefix("version ")?
        .parse()
        .ok()
}

/// Every version id found in the files below `root` (first line of each file), with the
/// kept versions of `.jumelle/trash` and `.jumelle/conflicts`. Staging files
/// (`.jumelle-tmp-*`, a copy a kill interrupted) are not counted: a partial copy starts
/// with the same line and would hide a version that is lost.
fn versions_below(root: &Path, out: &mut std::collections::BTreeSet<u64>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            versions_below(&path, out);
        } else if e.file_name().to_string_lossy().starts_with(".jumelle-tmp-") {
            continue;
        } else if let Ok(bytes) = fs::read(&path)
            && let Some(id) = bytes
                .split(|b| *b == b'\n')
                .next()
                .and_then(|line| std::str::from_utf8(line).ok())
                .and_then(|line| line.strip_prefix("version "))
                .and_then(|n| n.parse().ok())
        {
            out.insert(id);
        }
    }
}

/// Crash loop (SPEC §14 item 7, roadmap M3 "crash loop 200 iterations clean", ADR 0016):
/// both trees change between syncs; each sync runs in a child process (controller and
/// peer) that is killed at a random moment, in any phase (scan, intent, displacements,
/// copies, commit, compaction), and the next one recovers. After every kill no version
/// is lost: each one written is still in a tree, in a trash or conflicts store, or was
/// removed by the test itself (kept aside). After every sync that completes, a path that
/// only one side changed since the previous completed sync holds that side's change on
/// both sides (newest wins; a kill never makes an older version win, as an entry
/// journaled before it is true would). Once the kills stop, two syncs converge and a
/// third has nothing to do.
///
/// A child that fails on its own (a panic, an error such as "the intent could not be
/// saved", a lock or format refusal: exit code 101 from the test harness) fails the test;
/// only a kill by the parent counts as one. The loop goes on past the requested
/// iterations (up to [`CRASH_LOOP_EXTRA`] more) until at least one kill landed during
/// the apply and one later sync recovered an interrupted round, so it never passes
/// without exercising recovery.
///
/// `JUMELLE_CRASH_LOOP_ITERATIONS` (default 40) and `JUMELLE_CRASH_LOOP_SEED` (default 1).
#[test]
fn a_sync_killed_at_random_points_loses_nothing_and_converges() -> io::Result<()> {
    crash_loop(false, false)
}

/// The crash loop with the Windows side's store outside its folder (`store-dir`,
/// ADR 0022): its kept versions are found there.
#[cfg(windows)]
#[test]
fn a_sync_killed_at_random_points_loses_nothing_with_an_external_windows_store() -> io::Result<()> {
    crash_loop(true, false)
}

/// The crash loop with the WSL side's store outside its folder (`wsl-store-dir`,
/// ADR 0027).
#[cfg(target_os = "linux")]
#[test]
fn a_sync_killed_at_random_points_loses_nothing_with_an_external_wsl_store() -> io::Result<()> {
    crash_loop(true, false)
}

/// The crash loop with an external Windows store and `[limits]` that make its rounds
/// sleep (ADR 0023): kills land in paced copies, the pause before the intent and urgent
/// replacements, and still no version is lost. Shorter by default (12 iterations).
#[cfg(windows)]
#[test]
fn a_paced_sync_killed_at_random_points_loses_nothing_with_an_external_windows_store()
-> io::Result<()> {
    crash_loop(true, true)
}

fn crash_loop(external: bool, limited: bool) -> io::Result<()> {
    use std::{
        collections::BTreeSet,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let env = |name: &str, default: u64| {
        std::env::var(name)
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(default)
    };
    let iterations = env(
        "JUMELLE_CRASH_LOOP_ITERATIONS",
        if limited { 12 } else { 40 },
    );
    let seed = env("JUMELLE_CRASH_LOOP_SEED", 1);
    let mut rng = Lcg(seed);
    let mut p = Pair::new();
    let base = p._tmp.path().to_path_buf();
    let (state, aside) = (base.join("state"), base.join("aside"));
    let store = external.then(|| base.join("stores"));
    if let Some(store) = &store {
        p.store = wsl_store(&store.display().to_string());
    }
    // The side whose store is outside its folder, and the options of that on Windows.
    let external_side = if cfg!(windows) {
        Side::Windows
    } else {
        Side::Wsl
    };
    let windows_store = store.as_deref().filter(|_| cfg!(windows));
    fs::create_dir(&aside)?;
    let written: std::cell::RefCell<BTreeSet<u64>> = Default::default();
    let write_new = |rng: &mut Lcg, path: &Path| -> io::Result<u64> {
        let next = {
            let mut w = written.borrow_mut();
            let next = w.last().map_or(1, |n| n + 1);
            w.insert(next);
            next
        };
        // Mostly small files, some large enough for a copy to take a while. With limits,
        // more and larger ones in WSL, so that rounds go past the one-second burst and
        // sleep mostly in their copies to Windows (where kills test recovery).
        let size = match rng.below(20) {
            0..=2 if limited && path.starts_with(&p.remote) => (1 << 20) + rng.below(2 << 20),
            0 => 512 * 1024 + rng.below(1024 * 1024),
            1..=4 => 16 * 1024 + rng.below(128 * 1024),
            _ => rng.below(200),
        };
        let mut data = format!("version {next}\n").into_bytes();
        data.resize(data.len() + size as usize, b'.');
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, data)?;
        Ok(next)
    };
    let random_path = |rng: &mut Lcg| {
        let dir = ["", "a/", "b/", "a/c/"][rng.below(4) as usize];
        format!("{dir}f{}", rng.below(8))
    };
    let mut aside_n = 0u64;
    let mut put_aside = |from: &Path| -> io::Result<()> {
        aside_n += 1;
        user_rename(from, aside.join(aside_n.to_string()))
    };
    for side in [Side::Windows, Side::Wsl] {
        for _ in 0..30 {
            let path = p.path(side, &random_path(&mut rng));
            if !path.exists() {
                write_new(&mut rng, &path)?;
            }
        }
    }

    let exe = std::env::current_exe()?;
    let spec = format!(
        "{}|{}|{}|{}|{}",
        p.local.display(),
        p.remote.display(),
        state.display(),
        store
            .as_deref()
            .map(|s| s.display().to_string())
            .unwrap_or_default(),
        u8::from(limited)
    );
    let mut typical = Duration::from_millis(300);
    let (mut killed, mut finished) = (0, 0);
    // Where the kills landed, from the child's trace: before the plan was sent (scans,
    // intent), during the apply, after it (commit, compaction); and recoveries.
    let (mut before, mut during, mut after, mut recovered) = (0, 0, 0, 0);
    // Completed syncs whose round slept for its limits (the trace's "paced ... in all").
    let mut paced = 0;
    let slept = |trace: &str| trace.contains("paced Some(") && !trace.contains("paced Some(0ns)");
    let mut i = 0;
    let mut last_trace = Vec::new();
    // What the test did to each path on each side (`[Windows, WSL]`) since the last sync
    // that completed: the version it left there, or `None` (removed). Checked at the next
    // completed sync, except paths the sides did not agree on at the last one
    // (`baseline`: the version both held then, and the paths where they differed), and
    // paths that a killed sync changed on the other side (`disturbed`: a copy that landed
    // there is a change of that side too, which may win, e.g. an edit against a
    // deletion).
    type Versions = std::collections::BTreeMap<String, u64>;
    let mut changed: [std::collections::BTreeMap<String, Option<u64>>; 2] = Default::default();
    let mut baseline: Option<(Versions, BTreeSet<String>)> = None;
    let mut disturbed: [BTreeSet<String>; 2] = Default::default();
    let mut winners_checked = 0;
    while i < iterations || ((during == 0 || recovered == 0) && i < iterations + CRASH_LOOP_EXTRA) {
        // Changes on both sides: new files, edits, deletions, renames.
        for side in [Side::Windows, Side::Wsl] {
            let root = p.path(side, "");
            let changed = &mut changed[usize::from(side == Side::Wsl)];
            for _ in 0..rng.below(8) {
                // Staging files left by a kill are not the user's: never edited here (a
                // version written under such a name would not count as kept).
                let files: Vec<String> = listing(&root)
                    .into_iter()
                    .filter(|f| {
                        !f.rsplit('/')
                            .next()
                            .is_some_and(|n| n.starts_with(".jumelle-tmp-"))
                    })
                    .collect();
                let to = random_path(&mut rng);
                let target = p.path(side, &to);
                let existing = (!files.is_empty())
                    .then(|| files[rng.below(files.len() as u64) as usize].clone());
                match (rng.below(4), existing) {
                    (1, Some(name)) => {
                        // An edit: the old version is kept aside, a new one written.
                        let file = p.path(side, &name);
                        put_aside(&file)?;
                        let id = write_new(&mut rng, &file)?;
                        changed.insert(name, Some(id));
                    }
                    (2, Some(name)) => {
                        put_aside(&p.path(side, &name))?;
                        changed.insert(name, None);
                    }
                    (3, Some(name)) if !target.exists() => {
                        let file = p.path(side, &name);
                        let id = version_at(&file);
                        fs::create_dir_all(target.parent().unwrap())?;
                        user_rename(&file, &target)?;
                        changed.insert(name, None);
                        changed.insert(to, id);
                    }
                    _ if !target.exists() => {
                        let id = write_new(&mut rng, &target)?;
                        changed.insert(to, Some(id));
                    }
                    _ => {}
                }
            }
        }
        // With an external store, a folder left without any file is refused on purpose
        // (ADR 0022 and 0027, tested on its own): leave one.
        let is_file = |f: &String| !f.contains(".jumelle-tmp-");
        if external && !listing(&p.path(external_side, "")).iter().any(is_file) {
            let path = random_path(&mut rng);
            let id = write_new(&mut rng, &p.path(external_side, &path))?;
            changed[usize::from(external_side == Side::Wsl)].insert(path, Some(id));
        }
        if let Some((agreed, _)) = &baseline {
            for (s, side) in [Side::Windows, Side::Wsl].into_iter().enumerate() {
                let mut paths: BTreeSet<String> = listing(&p.path(side, "")).into_iter().collect();
                paths.extend(agreed.keys().cloned());
                for path in paths {
                    if !changed[s].contains_key(&path)
                        && version_at(&p.path(side, &path)) != agreed.get(&path).copied()
                    {
                        disturbed[s].insert(path);
                    }
                }
            }
        }
        let started = Instant::now();
        let mut completed = false;
        let mut child = Command::new(&exe)
            .args([
                "--exact",
                "crash_loop_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CRASH_CHILD, &spec)
            .env("JUMELLE_TRACE", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if i % 4 == 3 {
            let out = child.wait_with_output()?;
            let trace = String::from_utf8_lossy(&out.stderr);
            assert!(
                out.status.success(),
                "iteration {i} (seed {seed}): sync failed: {}{trace}",
                String::from_utf8_lossy(&out.stdout)
            );
            if trace.contains("interrupted round") {
                recovered += 1;
            }
            paced += usize::from(slept(&trace));
            typical = started.elapsed();
            finished += 1;
            completed = true;
        } else {
            // Most kills late in the run, where the plan is applied (the start of a run is
            // the process start and the scans).
            let t = typical.as_micros() as u64;
            let delay = if rng.below(10) < 3 {
                rng.below(t * 5 / 4 + 1)
            } else {
                t * 6 / 10 + rng.below(t / 2 + 1)
            };
            std::thread::sleep(Duration::from_micros(delay));
            // Exited already: then it must have succeeded (below).
            let exited = child.try_wait()?.is_some();
            if !exited {
                let _ = child.kill();
            }
            let out = child.wait_with_output()?;
            last_trace = out.stderr.clone();
            let trace = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            // The child failing by itself is never a kill: the test harness exits with
            // 101 for a panic or an error returned by the sync (a kill exits with 1 on
            // Windows, by a signal elsewhere).
            assert!(
                !(out.status.code() == Some(101)
                    || trace.contains("panicked at")
                    || stdout.contains("FAILED")
                    || (exited && !out.status.success())),
                "iteration {i} (seed {seed}): the sync failed on its own ({:?}): {stdout}{trace}",
                out.status
            );
            if trace.contains("interrupted round") {
                recovered += 1;
            }
            // A sync that ended before the kill must have succeeded.
            if out.status.success() {
                paced += usize::from(slept(&trace));
                finished += 1;
                completed = true;
            } else {
                killed += 1;
                if !trace.contains("sent lists") {
                    before += 1;
                } else if !trace.contains("peer outcomes") {
                    during += 1;
                } else {
                    after += 1;
                }
            }
        }
        let mut found = BTreeSet::new();
        for root in [&p.local, &p.remote, &aside].into_iter().chain(&store) {
            versions_below(root, &mut found);
        }
        if completed {
            // A change made on one side only since the last completed sync wins, on both
            // sides, whatever the kills in between did.
            let at = |side: Side, path: &str| version_at(&p.path(side, path));
            if let Some((_, unsettled)) = &baseline {
                let paths: BTreeSet<&String> = changed[0].keys().chain(changed[1].keys()).collect();
                for path in paths {
                    let (expected, other) = match (changed[0].get(path), changed[1].get(path)) {
                        (Some(v), None) => (*v, 1),
                        (None, Some(v)) => (*v, 0),
                        _ => continue,
                    };
                    if unsettled.contains(path) || disturbed[other].contains(path) {
                        continue;
                    }
                    winners_checked += 1;
                    let found = (at(Side::Windows, path), at(Side::Wsl, path));
                    assert_eq!(
                        found,
                        (expected, expected),
                        "iteration {i} (seed {seed}): {path} changed on {} only (to {expected:?}), \
                         but the sides hold {found:?} after a completed sync\n\
                         trace of the last sync killed:\n{}",
                        if changed[0].contains_key(path) {
                            "Windows"
                        } else {
                            "WSL"
                        },
                        String::from_utf8_lossy(&last_trace)
                    );
                }
            }
            let (mut agreed, mut differ) = (Versions::new(), BTreeSet::new());
            for side in [Side::Windows, Side::Wsl] {
                for path in listing(&p.path(side, "")) {
                    match (at(Side::Windows, &path), at(Side::Wsl, &path)) {
                        (Some(w), Some(l)) if w == l => {
                            agreed.insert(path, w);
                        }
                        _ => {
                            differ.insert(path);
                        }
                    }
                }
            }
            baseline = Some((agreed, differ));
            changed = Default::default();
            disturbed = Default::default();
        }
        let lost: Vec<u64> = written.borrow().difference(&found).copied().collect();
        if !lost.is_empty() {
            let mut found_in = Vec::new();
            for root in [&p.local, &p.remote, &aside].into_iter().chain(&store) {
                find_version(root, &lost, &mut found_in);
            }
            let trace = String::from_utf8_lossy(&last_trace);
            panic!(
                "iteration {i} (seed {seed}): versions lost {lost:?}, only in {found_in:?}\n\
                 trace of the last sync killed:\n{trace}"
            );
        }
        i += 1;
    }
    eprintln!(
        "crash loop: {i} iterations (seed {seed}), {killed} killed ({before} before the plan, {during} during the apply, {after} after it), {finished} finished ({paced} paced), {recovered} recoveries, {winners_checked} one-sided changes checked"
    );
    assert!(
        winners_checked > 0,
        "crash loop (seed {seed}): no winner checked"
    );
    assert!(
        !limited || paced > 0,
        "crash loop (seed {seed}): no completed round slept for its limits"
    );
    assert!(
        during > 0 && recovered > 0,
        "crash loop (seed {seed}): after {i} iterations, {during} kills during the apply and {recovered} recoveries: the loop did not exercise recovery"
    );

    // No more kills: two syncs converge, a third does nothing.
    let options = crash_loop_options(&state, windows_store, limited);
    p.sync(options.clone())?;
    let second = p.sync(options.clone())?;
    assert!(second.skipped.is_empty(), "{:?}", second.skipped);
    // A staging file left by a kill is never synced (its prefix is refused as a tree name).
    let synced = |root: &Path| -> Vec<String> {
        let staging = |f: &String| {
            f.rsplit('/')
                .next()
                .is_some_and(|n| n.starts_with(".jumelle-tmp-"))
        };
        let (left, kept): (Vec<String>, Vec<String>) = listing(root).into_iter().partition(staging);
        if !left.is_empty() {
            eprintln!(
                "crash loop: staging files left by kills in {}: {left:?}",
                root.display()
            );
        }
        kept
    };
    let (windows, wsl) = (synced(&p.local), synced(&p.remote));
    assert_eq!(windows, wsl, "the trees differ after two syncs");
    for file in &windows {
        assert_eq!(
            p.read(Side::Windows, file),
            p.read(Side::Wsl, file),
            "{file} differs after two syncs"
        );
    }
    let third = p.sync(options)?;
    assert!(
        third.copied.is_empty()
            && third.deleted.is_empty()
            && third.moved.is_empty()
            && third.resolved.is_empty()
            && third.conflicts.is_empty()
            && third.skipped.is_empty(),
        "a third sync still acts: {third:?}"
    );
    let mut found = BTreeSet::new();
    for root in [&p.local, &p.remote, &aside].into_iter().chain(&store) {
        versions_below(root, &mut found);
    }
    assert!(
        written.borrow().is_subset(&found),
        "versions lost after convergence"
    );
    if external {
        assert!(
            !p.path(external_side, ".jumelle").exists(),
            "an external store leaves nothing in its folder"
        );
    }
    Ok(())
}

/// `status.json` and `events.jsonl` written by a [`status::Reporter`] around real rounds
/// (ADR 0018).
mod reported {
    use super::*;
    use jumelle::status::{
        self, EventLogOptions, Outcome, Reporter, ReporterOptions, SessionInfo, State, Status,
    };

    /// One session of `rounds` syncs reported like `jumelle sync` does; returns the
    /// written status, the events and the last result.
    fn reported(
        p: &Pair,
        options: SyncOptions,
        rounds: usize,
    ) -> io::Result<(Status, Vec<serde_json::Value>, io::Result<SyncReport>)> {
        let state = p._tmp.path().join("state");
        let reporter = Reporter::new(
            SessionInfo::new(
                "sync",
                &p.local.display().to_string(),
                &p.remote.display().to_string(),
                "",
            ),
            ReporterOptions::default().events(Some(EventLogOptions::default())),
        );
        let options = options
            .state_dir(Some(state.clone()))
            .on_progress(reporter.progress_hook());
        let mut c = p.connect(options)?;
        let file = c.session.as_ref().unwrap().status_file().unwrap();
        assert!(file.starts_with(&state), "{}", file.display());
        reporter.attach(file.clone());
        reporter.connected();
        let mut result = Err(io::Error::other("no round"));
        for _ in 0..rounds {
            result = c.sync();
            reporter.sync_result(&result);
        }
        let events = reporter.events_file().unwrap();
        reporter.finish();
        drop(c);
        let written = status::read_status(&file).map_err(io::Error::other)?;
        Ok((written, status::read_events(&events)?, result))
    }

    fn of_kind<'a>(events: &'a [serde_json::Value], kind: &str) -> Vec<&'a serde_json::Value> {
        events.iter().filter(|e| e["event"] == kind).collect()
    }

    #[test]
    fn a_converged_sync_writes_synced() -> io::Result<()> {
        let p = Pair::new();
        p.write(Side::Windows, "a.txt", b"a");
        p.write(Side::Wsl, "b.txt", b"bb");
        let (s, events, r) = reported(&p, SyncOptions::default(), 1)?;
        assert!(r?.is_converged());
        assert_eq!(s.state, State::Synced);
        assert!(!s.running && s.error.is_none());
        assert_eq!(
            (s.counts.windows_files, s.counts.wsl_files),
            (Some(1), Some(1))
        );
        let cycle = s.last_cycle.unwrap();
        assert_eq!(cycle.outcome, Outcome::Ok);
        assert_eq!(
            (cycle.changes.copied_to_windows, cycle.changes.copied_to_wsl),
            (1, 1)
        );
        assert_eq!(s.pid, std::process::id());
        assert_eq!(s.command, "sync");
        let names: Vec<&str> = events
            .iter()
            .map(|e| e["event"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "session-start",
                "peer-connected",
                "cycle-start",
                "cycle-end",
                "session-stop"
            ]
        );
        Ok(())
    }

    #[test]
    fn frozen_conflicts_and_blocked_paths_are_listed_with_events() -> io::Result<()> {
        let p = Pair::new();
        // A first sync: different contents are an unresolved conflict; a file against a
        // folder is a blocked path.
        p.write(Side::Windows, "clash.txt", b"windows");
        p.write(Side::Wsl, "clash.txt", b"wsl!");
        p.write(Side::Windows, "both", b"a file");
        p.write(Side::Wsl, "both/inner", b"a folder");
        let options = SyncOptions::default().conflicts(ConflictPolicy::Freeze);
        let (s, events, r) = reported(&p, options.clone(), 1)?;
        let r = r?;
        assert_eq!(r.conflicts, ["clash.txt"]);
        assert_eq!(s.state, State::Conflict);
        assert_eq!(s.conflicts.len(), 1);
        assert_eq!(s.conflicts[0].path, "clash.txt");
        assert_eq!(s.conflicts[0].id, status::conflict_id("clash.txt"));
        assert_eq!(s.counts.blocked, 2);
        let blocked: Vec<(&str, Side, &str)> = s
            .blocked
            .iter()
            .map(|b| (b.path.as_str(), b.side, b.reason.as_str()))
            .collect();
        assert_eq!(
            blocked,
            [
                ("both", Side::Wsl, "TypeConflict"),
                ("both/inner", Side::Windows, "TypeConflict"),
            ]
        );
        assert_eq!(of_kind(&events, "blocked").len(), 2);
        assert_eq!(of_kind(&events, "conflict").len(), 1);

        // Another session of two rounds (the first settles the file against the folder):
        // the events file goes on; a new writer announces the frozen conflict once, the
        // settlement as a resolved conflict.
        let (s, events, _) = reported(&p, options, 2)?;
        assert_eq!((s.state, s.counts.blocked), (State::Conflict, 0));
        let starts = of_kind(&events, "session-start").len();
        assert_eq!(starts, 2);
        let last = events
            .iter()
            .rposition(|e| e["event"] == "session-start")
            .unwrap();
        let events = &events[last..];
        let conflicts = of_kind(events, "conflict");
        let seen: Vec<(&str, &str)> = conflicts
            .iter()
            .map(|e| {
                (
                    e["path"].as_str().unwrap(),
                    e["resolution"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(seen, [("both", "resolved"), ("clash.txt", "unresolved")]);
        let ends = of_kind(events, "cycle-end");
        assert_eq!(ends.len(), 2);
        assert!(ends.iter().all(|e| e["state"] == "conflict"));
        Ok(())
    }

    #[test]
    fn a_policy_decision_is_an_event_not_a_standing_conflict() -> io::Result<()> {
        let p = Pair::new();
        p.write(Side::Windows, "doc", b"agreed");
        p.sync(SyncOptions::default().state_dir(Some(p._tmp.path().join("state"))))?;
        p.write(Side::Windows, "doc", b"windows edit");
        p.write(Side::Wsl, "doc", b"wsl edit");
        let (s, events, r) = reported(&p, SyncOptions::default(), 1)?;
        assert_eq!(r?.resolved.len(), 1);
        assert_eq!(s.state, State::Synced);
        assert_eq!(s.last_cycle.unwrap().changes.resolved, 1);
        let conflicts = of_kind(&events, "conflict");
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0]["resolution"], "resolved");
        assert_eq!(conflicts[0]["winner"], "windows");
        assert!(
            conflicts[0]["kept"]
                .as_str()
                .unwrap()
                .starts_with(".jumelle/conflicts/")
        );
        Ok(())
    }

    #[test]
    fn held_mass_deletions_are_pending_with_a_held_lot() -> io::Result<()> {
        let p = Pair::new();
        for i in 0..5 {
            p.write(Side::Windows, &format!("f{i}"), b"x");
        }
        let guarded = || {
            SyncOptions::default()
                .mass_delete(2, 0.0)
                .state_dir(Some(p._tmp.path().join("state")))
        };
        p.sync(guarded())?;
        for i in 0..3 {
            fs::remove_file(p.path(Side::Wsl, &format!("f{i}")))?;
        }
        p.write(Side::Wsl, "new", b"copied anyway");
        let (s, events, r) = reported(&p, guarded(), 1)?;
        let r = r?;
        assert!(r.lot.is_some(), "the copy makes a lot");
        assert_eq!(s.state, State::Pending);
        assert_eq!(s.counts.held_deletions, 3);
        assert_eq!(s.held_lots.len(), 1);
        let lot = &s.held_lots[0];
        assert_eq!((lot.side, lot.count, lot.id), (Side::Windows, 3, r.lot));
        assert_eq!(s.last_cycle.unwrap().lot, r.lot);
        assert!(s.blocked.iter().all(|b| b.reason == "MassDeletion"));
        let held = of_kind(&events, "mass-deletion-held");
        assert_eq!(held.len(), 1);
        assert_eq!(held[0]["count"], 3);
        assert!(
            of_kind(&events, "blocked").is_empty(),
            "summarised, not per path"
        );
        Ok(())
    }

    #[test]
    fn a_failed_round_writes_error() -> io::Result<()> {
        let p = Pair::new();
        p.write(Side::Windows, "x", b"x");
        p.sync(SyncOptions::default().state_dir(Some(p._tmp.path().join("state"))))?;
        fs::remove_file(p.path(Side::Wsl, ".jumelle/id"))?;
        let (s, events, r) = reported(&p, SyncOptions::default(), 1)?;
        assert!(r.is_err());
        assert_eq!(s.state, State::Error);
        let e = s.error.unwrap();
        assert!(!e.lost_connection);
        assert!(e.message.contains("--reset-state"), "{}", e.message);
        assert_eq!(s.last_cycle.unwrap().outcome, Outcome::Error);
        assert_eq!(of_kind(&events, "error").len(), 1);
        assert_eq!(of_kind(&events, "cycle-end")[0]["outcome"], "error");
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn hostile_names_are_escaped_in_both_files() -> io::Result<()> {
        let p = Pair::new();
        p.write(Side::Wsl, "evil\x1b]0;pwned\x07\u{202e}", b"x");
        p.write(Side::Wsl, "a:b", b"x");
        // Invisible, separator and tag characters, in a name Windows refuses (`:`).
        p.write(Side::Wsl, "zw\u{200b}\u{2028}\u{feff}\u{e0041}:x", b"x");
        let (s, events, _) = reported(&p, SyncOptions::default(), 1)?;
        assert_eq!(s.state, State::Pending);
        assert!(
            s.blocked
                .iter()
                .any(|b| b.path == "evil\x1b]0;pwned\x07\u{202e}")
        );
        let state = p._tmp.path().join("state");
        for entry in fs::read_dir(&state)? {
            let path = entry?.path();
            let name = path.to_string_lossy().into_owned();
            if name.ends_with(".status.json") || name.ends_with(".events.jsonl") {
                let text = fs::read_to_string(&path)?;
                assert!(
                    !text.chars().any(|c| (c.is_control() && c != '\n')
                        || matches!(
                            c,
                            '\u{202e}' | '\u{200b}' | '\u{2028}' | '\u{feff}' | '\u{e0041}'
                        )),
                    "{name}: {text:?}"
                );
                assert!(text.contains(r"evil\u001b]0;pwned\u0007\u202e"), "{name}");
                assert!(
                    text.contains(r"zw\u200b\u2028\ufeff\udb40\udc41:x"),
                    "{name}"
                );
            }
        }
        let blocked = of_kind(&events, "blocked");
        assert_eq!(blocked.len(), 3);
        assert!(blocked.iter().all(|e| e["reason"] == "InvalidName"));
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// The WSL store outside the folder (`wsl-store-dir`, ADR 0027). Linux only.
// ---------------------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod external_wsl_store {
    use super::*;

    struct Ext {
        p: Pair,
        store: PathBuf,
        state: PathBuf,
    }

    impl Ext {
        /// Two folders in sync, `a.txt` and `dir/b.txt`, with a saved state.
        fn new() -> io::Result<Self> {
            let mut p = Pair::new();
            let store = p._tmp.path().join("home/state/pair");
            let state = p._tmp.path().join("state");
            p.store = Some(store.clone());
            p.write(Side::Windows, "a.txt", b"a1");
            p.write(Side::Wsl, "dir/b.txt", b"b1");
            let x = Self { p, store, state };
            assert!(x.sync()?.is_converged());
            Ok(x)
        }

        fn options(&self) -> SyncOptions {
            SyncOptions::default().state_dir(Some(self.state.clone()))
        }

        fn sync(&self) -> io::Result<SyncReport> {
            self.p.sync(self.options())
        }

        fn error(&self) -> String {
            match self.sync() {
                Ok(r) => panic!("the sync should have been refused: {r:?}"),
                Err(e) => e.to_string(),
            }
        }
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn nothing_of_jumelle_is_in_the_wsl_folder_and_kept_versions_come_back() -> io::Result<()> {
        let x = Ext::new()?;
        let p = &x.p;
        assert_eq!(names(&p.remote), ["a.txt", "dir"]);
        assert_eq!(names(&x.store), ["conflicts", "id", "root", "trash"]);
        // Closed to the other users of the distribution.
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(&x.store)?.permissions().mode() & 0o777, 0o700);
        p.write(Side::Windows, "a.txt", b"a2");
        fs::remove_file(p.path(Side::Windows, "dir/b.txt"))?;
        let mut c = p.connect(x.options())?;
        assert!(c.sync()?.is_converged());
        assert_eq!(p.read(Side::Wsl, "a.txt").unwrap(), b"a2");
        assert!(!p.path(Side::Wsl, "dir/b.txt").exists());
        assert_eq!(names(&p.remote), ["a.txt", "dir"]);
        let session = c.session.as_mut().unwrap();
        let kept = session.preserved(Some(Side::Wsl), None)?;
        let paths: Vec<&str> = kept.iter().map(|k| k.id.path.as_str()).collect();
        assert_eq!(paths, ["a.txt", "dir/b.txt"]);
        let done = session.restore(Side::Wsl, &kept[1].id, None)?;
        assert_eq!(done, RestoreOutcome::Restored { bytes: 2 });
        assert!(c.sync()?.is_converged());
        assert_eq!(p.read(Side::Windows, "dir/b.txt").unwrap(), b"b1");
        assert_eq!(names(&p.remote), ["a.txt", "dir"]);
        Ok(())
    }

    /// A pair that was synced with its `.jumelle` in the folder goes on from its state.
    #[test]
    fn a_jumelle_folder_from_before_is_moved_with_what_it_keeps() -> io::Result<()> {
        let mut x = Ext::new()?;
        fs::rename(&x.store, x.p.path(Side::Wsl, ".jumelle"))?;
        fs::remove_file(x.p.path(Side::Wsl, ".jumelle/root"))?;
        x.p.store = None;
        x.p.write(Side::Windows, "a.txt", b"a2");
        assert!(x.sync()?.is_converged());
        let id = fs::read(x.p.path(Side::Wsl, ".jumelle/id"))?;

        x.p.store = Some(x.store.clone());
        // A dry run moves nothing; listing finds the versions where they are.
        x.p.sync(x.options().dry_run(true))?;
        assert!(x.p.path(Side::Wsl, ".jumelle/id").exists());
        let listed = |x: &Ext| -> io::Result<usize> {
            let mut c = x.p.connect(x.options())?;
            Ok(c.session
                .as_mut()
                .unwrap()
                .preserved(Some(Side::Wsl), None)?
                .len())
        };
        assert_eq!(listed(&x)?, 1);
        fs::remove_file(x.p.path(Side::Windows, "dir/b.txt"))?;
        let r = x.sync()?;
        assert_eq!(r.deleted.len(), 1, "not a first sync: {r:?}");
        assert_eq!(names(&x.p.remote), ["a.txt", "dir"]);
        assert_eq!(fs::read(x.store.join("id"))?, id);
        assert_eq!(listed(&x)?, 2);

        // One that appears later (anything in WSL can create it) changes nothing.
        x.p.write(
            Side::Wsl,
            ".jumelle/id",
            b"00000000000000000000000000000000\n",
        );
        x.p.write(Side::Wsl, "new", b"n");
        assert!(x.sync()?.is_converged());
        assert_eq!(x.p.read(Side::Windows, "new").unwrap(), b"n");
        let windows_id = x.p.read(Side::Windows, ".jumelle/id").unwrap();
        assert!(!windows_id.starts_with(b"0000000000"));
        Ok(())
    }

    #[test]
    fn a_folder_deleted_and_created_again_is_not_read_as_deletions() -> io::Result<()> {
        let x = Ext::new()?;
        fs::rename(&x.p.remote, x.p._tmp.path().join("old"))?;
        fs::create_dir(&x.p.remote)?;
        x.p.write(Side::Wsl, "other", b"o");
        let text = x.error();
        assert!(text.contains("--reset-state"), "{text}");
        assert_eq!(names(&x.p.remote), ["other"]);
        assert_eq!(x.p.read(Side::Windows, "a.txt").unwrap(), b"a1");
        x.p.sync(x.options().reset_state(true))?;
        assert_eq!(listing(&x.p.remote), ["a.txt", "dir/b.txt", "other"]);
        assert!(x.sync()?.is_converged());
        Ok(())
    }

    #[test]
    fn an_emptied_folder_is_not_read_as_deletions() -> io::Result<()> {
        let x = Ext::new()?;
        let empty = |side| -> io::Result<()> {
            fs::remove_file(x.p.path(side, "a.txt"))?;
            fs::remove_dir_all(x.p.path(side, "dir"))
        };
        empty(Side::Wsl)?;
        fs::create_dir_all(x.p.path(Side::Wsl, "left/empty"))?;
        let text = x.error();
        assert!(text.contains("holds no synced file"), "{text}");
        assert_eq!(listing(&x.p.local), ["a.txt", "dir/b.txt"]);
        // The remedies the message names.
        x.p.sync(x.options().reset_state(true))?;
        assert_eq!(listing(&x.p.remote), ["a.txt", "dir/b.txt"]);
        empty(Side::Wsl)?;
        x.error();
        empty(Side::Windows)?;
        assert!(x.sync()?.is_converged());
        // Any other file left: ordinary deletions.
        x.p.write(Side::Windows, "c", b"c");
        x.p.write(Side::Windows, "d", b"d");
        x.sync()?;
        fs::remove_file(x.p.path(Side::Wsl, "c"))?;
        assert!(x.sync()?.is_converged());
        assert_eq!(listing(&x.p.local), ["d"]);
        Ok(())
    }

    #[test]
    fn a_store_in_the_folder_or_on_another_mount_is_refused_before_anything_changes()
    -> io::Result<()> {
        let mut p = Pair::new();
        p.write(Side::Windows, "a", b"a");
        let elsewhere = tempfile::tempdir_in("/dev/shm")?;
        for (store, why) in [
            (p.remote.join("in/pair"), "outside the synced folder"),
            (elsewhere.path().join("pair"), "same mount"),
        ] {
            use std::os::unix::fs::MetadataExt;
            if why == "same mount"
                && elsewhere.path().metadata()?.dev() == p.remote.metadata()?.dev()
            {
                continue;
            }
            p.store = Some(store.clone());
            let text = p.sync(SyncOptions::default()).unwrap_err().to_string();
            assert!(text.contains(why), "{text}");
            assert!(!store.exists() && !p.path(Side::Wsl, "a").exists());
        }
        // The store itself may not be a link.
        let real = p._tmp.path().join("real");
        fs::create_dir(&real)?;
        let link = p._tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link)?;
        p.store = Some(link);
        assert!(p.sync(SyncOptions::default()).is_err());
        assert!(names(&real).is_empty());
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// The Windows store outside the folder (`store-dir`, ADR 0022). NTFS only.
// ---------------------------------------------------------------------------------------

#[cfg(windows)]
mod external_store {
    use super::*;

    /// A pair whose Windows side keeps its metadata in `<tmp>/stores`, with a saved state
    /// in `<tmp>/state` (as the CLI does).
    struct Ext {
        p: Pair,
        stores: PathBuf,
        state: PathBuf,
    }

    impl Ext {
        fn new() -> Self {
            let p = Pair::new();
            let stores = p._tmp.path().join("stores");
            let state = p._tmp.path().join("state");
            Self { p, stores, state }
        }

        fn options(&self) -> SyncOptions {
            SyncOptions::default()
                .state_dir(Some(self.state.clone()))
                .windows_store(Some(self.stores.clone()))
        }

        fn in_root(&self) -> SyncOptions {
            SyncOptions::default().state_dir(Some(self.state.clone()))
        }

        fn sync(&self) -> io::Result<SyncReport> {
            self.p.sync(self.options())
        }

        /// The pair's store folder (the only folder in `stores`).
        fn store(&self) -> PathBuf {
            let mut found: Vec<PathBuf> = fs::read_dir(&self.stores)
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.is_dir())
                .collect();
            assert_eq!(found.len(), 1, "{found:?}");
            found.pop().unwrap()
        }

        /// The files kept in `bin` of the store, as `(path, content)`.
        fn kept(&self, bin: &str) -> Vec<(String, Vec<u8>)> {
            let Ok(batches) = fs::read_dir(self.store().join(bin)) else {
                return Vec::new();
            };
            let mut out = Vec::new();
            for batch in batches {
                let batch = batch.unwrap().path();
                for file in listing(&batch) {
                    let data = fs::read(batch.join(&file)).unwrap();
                    out.push((file, data));
                }
            }
            out.sort();
            out
        }

        /// The restore ID of the one version kept in the store's trash.
        fn kept_id(&self) -> String {
            let trash = self.store().join("trash");
            let batches = names(&trash);
            assert_eq!(batches.len(), 1, "{batches:?}");
            let files = listing(&trash.join(&batches[0]));
            assert_eq!(files.len(), 1, "{files:?}");
            format!("trash/{}/{}", batches[0], files[0])
        }

        fn error(&self, options: SyncOptions) -> String {
            match self.p.connect(options).and_then(|mut c| c.sync()) {
                Ok(r) => panic!("the sync should have been refused: {r:?}"),
                Err(e) => e.to_string(),
            }
        }
    }

    /// Every entry directly in `dir`, sorted.
    fn names(dir: &Path) -> Vec<String> {
        let mut out: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        out.sort();
        out
    }

    #[test]
    fn nothing_of_jumelle_is_created_in_the_windows_folder() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a.txt", b"a1");
        p.write(Side::Windows, "dir/b.txt", b"b1");
        p.write(Side::Windows, "clash", b"windows");
        p.write(Side::Wsl, "w.txt", b"w1");
        p.write(Side::Wsl, "clash", b"wsl");
        let mut c = p.connect(x.options().conflicts(ConflictPolicy::BetaWins))?;
        c.sync()?;
        assert_eq!(names(&p.local), ["a.txt", "clash", "dir", "w.txt"]);
        let store = x.store();
        assert_eq!(names(&store), ["conflicts", "id", "root", "trash"]);
        // The WSL side keeps its own .jumelle, with another identity.
        assert!(p.path(Side::Wsl, ".jumelle/id").is_file());
        assert_ne!(
            fs::read(store.join("id"))?,
            fs::read(p.path(Side::Wsl, ".jumelle/id"))?
        );
        // A first-sync conflict is decided at the next round: WSL wins, the Windows
        // version is kept in the external conflicts store. An edit and a deletion from
        // WSL replace and delete Windows files: kept in the external trash.
        p.write(Side::Wsl, "a.txt", b"a2");
        fs::remove_file(p.path(Side::Wsl, "dir/b.txt"))?;
        let r = c.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(names(&p.local), ["a.txt", "clash", "dir", "w.txt"]);
        assert_eq!(p.read(Side::Windows, "clash").unwrap(), b"wsl");
        assert_eq!(
            x.kept("trash"),
            [
                ("a.txt".into(), b"a1".to_vec()),
                ("dir/b.txt".into(), b"b1".to_vec())
            ]
        );
        assert_eq!(x.kept("conflicts"), [("clash".into(), b"windows".to_vec())]);
        // Reported where they are: absolute Windows paths in the store.
        let store_text = store.display().to_string();
        let deleted = r.deleted.iter().find(|d| d.path == "dir/b.txt").unwrap();
        assert!(
            deleted.kept.starts_with(&store_text) && deleted.kept.ends_with(r"\dir\b.txt"),
            "{deleted:?}"
        );
        assert!(Path::new(&deleted.kept).is_file(), "{deleted:?}");
        let resolved = &r.resolved[0];
        assert!(
            resolved
                .kept
                .starts_with(&format!(r"{store_text}\conflicts\")),
            "{resolved:?}"
        );
        // Listed and restored like versions kept in the folder.
        let session = c.session.as_mut().unwrap();
        let windows = session.preserved(Some(Side::Windows), None)?;
        assert_eq!(windows.len(), 3, "{windows:?}");
        let id = windows
            .iter()
            .find(|k| k.id.path == "dir/b.txt")
            .unwrap()
            .id
            .clone();
        let done = session.restore(Side::Windows, &id, Some("restored.txt"))?;
        assert_eq!(done, RestoreOutcome::Restored { bytes: 2 });
        assert_eq!(p.read(Side::Windows, "restored.txt").unwrap(), b"b1");
        let r = c.sync()?;
        assert_eq!(p.read(Side::Wsl, "restored.txt").unwrap(), b"b1", "{r:?}");
        assert!(!p.path(Side::Windows, ".jumelle").exists());
        Ok(())
    }

    #[test]
    fn the_folder_keeps_working_with_read_only_and_locked_files() -> io::Result<()> {
        use std::os::windows::fs::OpenOptionsExt;
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "ro.txt", b"ro");
        p.write(Side::Windows, "locked.txt", b"locked");
        x.sync()?;
        let ro = p.path(Side::Windows, "ro.txt");
        let mut perms = fs::metadata(&ro)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(&ro, perms)?;
        fs::remove_file(p.path(Side::Wsl, "ro.txt"))?;
        fs::remove_file(p.path(Side::Wsl, "locked.txt"))?;
        // Held open without sharing deletion: it cannot be moved, so it stays.
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(1) // FILE_SHARE_READ
            .open(p.path(Side::Windows, "locked.txt"))?;
        let r = x.sync()?;
        assert!(!ro.exists(), "{r:?}");
        assert_eq!(x.kept("trash"), [("ro.txt".into(), b"ro".to_vec())]);
        assert!(p.path(Side::Windows, "locked.txt").is_file());
        assert!(
            r.skipped.iter().any(|s| s.path == "locked.txt"),
            "{:?}",
            r.skipped
        );
        drop(lock);
        let r = x.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert!(!p.path(Side::Windows, "locked.txt").exists());
        assert_eq!(x.kept("trash").len(), 2);
        assert!(!p.path(Side::Windows, ".jumelle").exists());
        Ok(())
    }

    #[test]
    fn a_dry_run_creates_and_moves_nothing() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        let r = p.sync(x.options().dry_run(true))?;
        assert_eq!(r.to_wsl, 1);
        assert!(!x.stores.exists());
        assert_eq!(names(&p.local), ["a"]);
        // With a .jumelle to move: a dry run leaves it where it is.
        p.sync(x.in_root())?;
        let r = p.sync(x.options().dry_run(true))?;
        assert!(r.is_converged(), "{r:?}");
        assert!(p.path(Side::Windows, ".jumelle/id").is_file());
        assert!(!x.stores.exists());
        Ok(())
    }

    #[test]
    fn switching_on_moves_the_folder_store_with_its_identity_and_kept_versions() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a1");
        p.write(Side::Windows, "b", b"b1");
        p.sync(x.in_root())?;
        fs::remove_file(p.path(Side::Wsl, "a"))?;
        p.sync(x.in_root())?;
        let id = fs::read(p.path(Side::Windows, ".jumelle/id"))?;
        assert_eq!(kept(p, Side::Windows, "trash").len(), 1);
        // On: the folder's .jumelle moves into the store, nothing starts over.
        let r = x.sync()?;
        assert!(r.is_converged() && r.deleted.is_empty(), "{r:?}");
        assert!(!p.path(Side::Windows, ".jumelle").exists());
        let store = x.store();
        assert_eq!(fs::read(store.join("id"))?, id);
        assert_eq!(x.kept("trash"), [("a".into(), b"a1".to_vec())]);
        // ...and deletions keep propagating (the agreed state was kept).
        fs::remove_file(p.path(Side::Wsl, "b"))?;
        assert_eq!(x.sync()?.deleted_windows, 1);
        assert_eq!(x.kept("trash").len(), 2);
        // Off again: refused, naming the store; nothing is created in the folder.
        let text = x.error(x.in_root());
        assert!(
            text.contains(&store.display().to_string()) && text.contains("--reset-state"),
            "{text}"
        );
        assert!(!p.path(Side::Windows, ".jumelle").exists());
        // Another store-dir: refused too, naming where to move it.
        let elsewhere = p._tmp.path().join("elsewhere");
        let text = x.error(x.options().windows_store(Some(elsewhere.clone())));
        assert!(text.contains("store-dir changed"), "{text}");
        assert!(!elsewhere.exists());
        // Moving the store as told makes it work.
        fs::create_dir(&elsewhere)?;
        user_rename(&store, elsewhere.join(store.file_name().unwrap()))?;
        let r = p.sync(x.options().windows_store(Some(elsewhere.clone())))?;
        assert!(r.is_converged() && r.deleted.is_empty(), "{r:?}");
        // Back in the folder with --reset-state: a first sync that deletes nothing.
        let r = p.sync(x.in_root().reset_state(true))?;
        assert!(r.deleted.is_empty(), "{r:?}");
        assert!(p.path(Side::Windows, ".jumelle/id").is_file());
        // From then on the folder store is the one (the record is gone).
        assert!(p.sync(x.in_root())?.is_converged());
        Ok(())
    }

    /// A pair switched on with a kept version in its store; returns the store.
    fn switched_on(x: &Ext) -> io::Result<PathBuf> {
        let p = &x.p;
        p.write(Side::Windows, "a", b"a1");
        p.write(Side::Windows, "b", b"b1");
        x.sync()?;
        fs::remove_file(p.path(Side::Wsl, "a"))?;
        x.sync()?;
        assert_eq!(x.kept("trash").len(), 1);
        Ok(x.store())
    }

    /// The step the refusal of a switched-off store-dir names, followed literally.
    #[test]
    fn switching_off_as_told_brings_the_store_back_into_the_folder() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        let store = switched_on(&x)?;
        let id = fs::read(store.join("id"))?;
        let text = x.error(x.in_root());
        let meta = p.local.join(".jumelle");
        let step = format!(
            "move the folder {} itself to {}",
            store.display(),
            meta.display()
        );
        assert!(text.contains(&step), "{text}");
        user_rename(&store, &meta)?;
        let r = p.sync(x.in_root())?;
        assert!(r.is_converged() && r.deleted.is_empty(), "{r:?}");
        assert_eq!(fs::read(meta.join("id"))?, id);
        assert_eq!(kept(p, Side::Windows, "trash").len(), 1);
        fs::remove_file(p.path(Side::Wsl, "b"))?;
        assert_eq!(p.sync(x.in_root())?.deleted_windows, 1);
        Ok(())
    }

    /// Moving the content instead and leaving the emptied store folder works too: an
    /// empty folder holds nothing to lose sight of.
    #[test]
    fn an_emptied_old_store_folder_counts_as_moved() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        let store = switched_on(&x)?;
        let meta = p.local.join(".jumelle");
        fs::create_dir(&meta)?;
        for name in names(&store) {
            user_rename(store.join(&name), meta.join(&name))?;
        }
        let r = p.sync(x.in_root())?;
        assert!(r.is_converged() && r.deleted.is_empty(), "{r:?}");
        assert_eq!(kept(p, Side::Windows, "trash").len(), 1);
        Ok(())
    }

    /// Other spellings of the same store-dir are no change.
    #[test]
    fn another_spelling_of_the_same_store_dir_is_no_change() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        switched_on(&x)?;
        let shown = x.stores.display().to_string();
        let mut spellings = vec![
            format!("{shown}\\"),
            shown.to_uppercase(),
            format!(r"\\?\{shown}"),
        ];
        if let Some(short) = short_name(&x.stores) {
            eprintln!("8.3 spelling: {short}");
            spellings.push(short);
        }
        for spelling in spellings {
            let r = p.sync(x.options().windows_store(Some(PathBuf::from(&spelling))));
            let r = r.map_err(|e| io::Error::other(format!("{spelling}: {e}")))?;
            assert!(r.is_converged(), "{spelling}: {r:?}");
        }
        assert_eq!(x.kept("trash").len(), 1);
        Ok(())
    }

    /// The 8.3 name of `path`, if the volume gives one that differs.
    fn short_name(path: &Path) -> Option<String> {
        use std::os::windows::process::CommandExt;
        let out = std::process::Command::new("cmd")
            .raw_arg(format!(
                "/d /c for %I in (\"{}\") do @echo %~sI",
                path.display()
            ))
            .output()
            .ok()?;
        let short = String::from_utf8(out.stdout).ok()?.trim().to_owned();
        if short.contains('"') || !Path::new(&short).is_dir() {
            return None;
        }
        (!short.is_empty() && !short.eq_ignore_ascii_case(&path.display().to_string()))
            .then_some(short)
    }

    /// `restore` with store-dir switched off or changed says where the kept versions are,
    /// as rounds do, instead of listing nothing.
    #[test]
    fn restore_with_the_store_switched_off_or_moved_names_the_store() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        let store = switched_on(&x)?;
        let elsewhere = p._tmp.path().join("elsewhere");
        for options in [
            x.in_root(),
            x.options().windows_store(Some(elsewhere.clone())),
        ] {
            let mut connected = p.connect(options)?;
            let c = connected.session.as_mut().unwrap();
            let e = c.preserved(None, None).unwrap_err().to_string();
            assert!(e.contains(&store.display().to_string()), "{e}");
            let e = c
                .preserved(Some(Side::Windows), None)
                .unwrap_err()
                .to_string();
            assert!(e.contains(&store.display().to_string()), "{e}");
            // WSL's own versions do not depend on it.
            c.preserved(Some(Side::Wsl), None)?;
            let id = PreservedId::parse(&x.kept_id()).expect("an id");
            let e = c.restore(Side::Windows, &id, Some("x")).unwrap_err();
            assert!(e.to_string().contains(&store.display().to_string()), "{e}");
        }
        assert!(!p.path(Side::Windows, "x").exists());
        Ok(())
    }

    /// The record of the pair's `store-dir`: `<state>/<pair>.store`.
    fn record(x: &Ext) -> PathBuf {
        let state = fs::read_dir(&x.state)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().is_some_and(|e| e == "state"))
            .expect("a state file");
        state.with_extension("store")
    }

    #[test]
    fn a_move_interrupted_at_any_step_completes_at_the_next_sync() -> io::Result<()> {
        for step in 0..4 {
            let x = Ext::new();
            let p = &x.p;
            p.write(Side::Windows, "a", b"a1");
            p.write(Side::Windows, "b", b"b1");
            p.sync(x.in_root())?;
            fs::remove_file(p.path(Side::Wsl, "a"))?;
            p.sync(x.in_root())?;
            let id = fs::read(p.path(Side::Windows, ".jumelle/id"))?;
            // The state a kill would leave after each step of the move.
            if step >= 1 {
                // 1: the record of store-dir is written.
                fs::write(
                    record(&x),
                    format!("jumelle-store 1\n{}\n", x.stores.display()),
                )?;
            }
            if step >= 2 {
                // 2: the store folder's parents exist.
                fs::create_dir_all(&x.stores)?;
            }
            if step >= 3 {
                // 3: a binding is written into .jumelle (here a stale one: replaced).
                fs::write(
                    p.path(Side::Windows, ".jumelle/root"),
                    format!("{:016x} {:032x}\n", 1, 2),
                )?;
            }
            let r = x.sync()?;
            assert!(
                r.is_converged() && r.deleted.is_empty(),
                "step {step}: {r:?}"
            );
            assert!(!p.path(Side::Windows, ".jumelle").exists(), "step {step}");
            assert_eq!(fs::read(x.store().join("id"))?, id, "step {step}");
            assert_eq!(x.kept("trash"), [("a".into(), b"a1".to_vec())]);
            fs::remove_file(p.path(Side::Wsl, "b"))?;
            assert_eq!(x.sync()?.deleted_windows, 1, "step {step}");
        }
        Ok(())
    }

    #[test]
    fn both_stores_present_is_refused() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        x.sync()?;
        // A .jumelle with content appears in the folder (copied back by hand...).
        p.write(
            Side::Windows,
            ".jumelle/id",
            b"0123456789abcdef0123456789abcdef\n",
        );
        let text = x.error(x.options());
        assert!(text.contains("both"), "{text}");
        // An empty shell (left by a run that refused) is ignored.
        fs::remove_file(p.path(Side::Windows, ".jumelle/id"))?;
        fs::create_dir(p.path(Side::Windows, ".jumelle/trash"))?;
        assert!(x.sync()?.is_converged());
        Ok(())
    }

    #[test]
    fn a_recreated_folder_is_refused_and_nothing_is_deleted_in_wsl() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        p.write(Side::Windows, "b", b"b");
        x.sync()?;
        // Deleted and re-created under the same name, with one new file.
        user_rename(&p.local, p._tmp.path().join("old-windows"))?;
        fs::create_dir(&p.local)?;
        p.write(Side::Windows, "new", b"new");
        let text = x.error(x.options());
        assert!(
            text.contains("NTFS identity") && text.contains("--reset-state"),
            "{text}"
        );
        assert_eq!(listing(&p.remote), ["a", "b"], "nothing was deleted in WSL");
        // A reset binds the store to the new folder: a first sync, nothing deleted.
        let id = fs::read(x.store().join("id"))?;
        let r = p.sync(x.options().reset_state(true))?;
        assert!(r.deleted.is_empty(), "{r:?}");
        assert_eq!(listing(&p.local), ["a", "b", "new"]);
        assert_eq!(fs::read(x.store().join("id"))?, id, "the identity is kept");
        fs::remove_file(p.path(Side::Wsl, "a"))?;
        assert_eq!(x.sync()?.deleted_windows, 1);
        Ok(())
    }

    #[test]
    fn an_emptied_folder_is_refused_even_for_a_small_tree() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        p.write(Side::Windows, "sub/b", b"b");
        let ignore = ["build/"];
        x.p.sync(x.options().ignore(ignore))?;
        // Everything synced is deleted; only an excluded folder is left.
        fs::remove_file(p.path(Side::Windows, "a"))?;
        fs::remove_dir_all(p.path(Side::Windows, "sub"))?;
        p.write(Side::Windows, "build/out.o", b"o");
        let text = x.error(x.options().ignore(ignore));
        assert!(text.contains("holds no synced file"), "{text}");
        let dry = x.error(x.options().ignore(ignore).dry_run(true));
        assert!(dry.contains("holds no synced file"), "{dry}");
        // Every file deleted, empty folders left behind (`del /s`): emptied all the same.
        fs::create_dir_all(p.path(Side::Windows, "sub/deeper"))?;
        let text = x.error(x.options().ignore(ignore));
        assert!(text.contains("holds no synced file"), "{text}");
        assert_eq!(
            listing(&p.remote),
            ["a", "sub/b"],
            "nothing was deleted in WSL"
        );
        // Deleting a part is an ordinary deletion.
        p.write(Side::Windows, "a", b"a");
        let r = x.p.sync(x.options().ignore(ignore))?;
        assert_eq!(deleted(&r), [("sub/b", Side::Wsl)], "{r:?}");
        Ok(())
    }

    /// The remedies the refusal of an emptied folder names, followed literally.
    #[test]
    fn deleting_the_files_in_wsl_as_told_lets_the_next_syncs_through() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        x.sync()?;
        // The one synced file deleted on Windows: the folder is emptied.
        fs::remove_file(p.path(Side::Windows, "a"))?;
        let text = x.error(x.options());
        assert!(text.contains("delete the files in WSL instead"), "{text}");
        // Done as told: both sides agree that nothing is left.
        fs::remove_file(p.path(Side::Wsl, "a"))?;
        let r = x.sync()?;
        assert!(r.deleted.is_empty() && r.copied.is_empty(), "{r:?}");
        let r = x.sync()?;
        assert!(r.deleted.is_empty() && r.copied.is_empty(), "{r:?}");
        // And the pair goes on as usual.
        p.write(Side::Wsl, "new", b"n");
        assert_eq!(x.sync()?.to_windows, 1);
        assert_eq!(listing(&p.local), ["new"]);
        Ok(())
    }

    #[test]
    fn deleting_only_some_files_in_wsl_is_still_refused() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        p.write(Side::Windows, "sub/b", b"b");
        x.sync()?;
        fs::remove_file(p.path(Side::Windows, "a"))?;
        fs::remove_dir_all(p.path(Side::Windows, "sub"))?;
        fs::remove_file(p.path(Side::Wsl, "a"))?;
        let text = x.error(x.options());
        assert!(text.contains("holds no synced file"), "{text}");
        assert_eq!(listing(&p.remote), ["sub/b"], "nothing was deleted in WSL");
        // The rest deleted in WSL too (its folder left): through.
        fs::remove_file(p.path(Side::Wsl, "sub/b"))?;
        x.sync()?;
        assert!(listing(&p.local).is_empty() && listing(&p.remote).is_empty());
        Ok(())
    }

    #[test]
    fn reset_state_as_told_copies_the_wsl_files_back() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        p.write(Side::Windows, "sub/b", b"b");
        x.sync()?;
        fs::remove_file(p.path(Side::Windows, "a"))?;
        fs::remove_dir_all(p.path(Side::Windows, "sub"))?;
        let text = x.error(x.options());
        assert!(text.contains("run again with --reset-state"), "{text}");
        let r = x.p.sync(x.options().reset_state(true))?;
        assert!(r.deleted.is_empty(), "{r:?}");
        assert_eq!(listing(&p.local), ["a", "sub/b"]);
        assert_eq!(x.sync()?.copied.len(), 0);
        Ok(())
    }

    #[test]
    fn a_renamed_folder_finds_its_store_after_one_rename() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a1");
        x.sync()?;
        fs::remove_file(p.path(Side::Wsl, "a"))?;
        p.write(Side::Wsl, "b", b"b");
        x.sync()?;
        let old = x.store();
        let id = fs::read(old.join("id"))?;
        // Renamed on its volume: same NTFS identity, another pair key.
        let renamed = p._tmp.path().join("renamed");
        user_rename(&p.local, &renamed)?;
        let q = Pair {
            _tmp: tempfile::tempdir()?,
            local: renamed.clone(),
            remote: p.remote.clone(),
            store: None,
        };
        let err = q
            .connect(x.options())
            .and_then(|mut c| c.sync())
            .unwrap_err()
            .to_string();
        assert!(err.contains(&old.display().to_string()), "{err}");
        assert_eq!(names(&x.stores).len(), 1, "no second store");
        // Renamed as told, the store follows the folder: identity and trash kept.
        let key = err
            .split("rename that folder to ")
            .nth(1)
            .and_then(|rest| rest.split(';').next())
            .unwrap()
            .trim()
            .to_owned();
        user_rename(&old, &key)?;
        let r = q.sync(x.options())?;
        assert!(r.deleted.is_empty(), "{r:?}");
        assert_eq!(fs::read(x.store().join("id"))?, id);
        assert_eq!(x.kept("trash"), [("a".into(), b"a1".to_vec())]);
        Ok(())
    }

    #[test]
    fn a_deleted_store_is_a_missing_identity() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        x.sync()?;
        fs::remove_dir_all(x.store())?;
        fs::remove_file(p.path(Side::Windows, "a"))?;
        let text = x.error(x.options());
        assert!(
            text.contains("does not exist") && text.contains("--reset-state"),
            "{text}"
        );
        assert_eq!(listing(&p.remote), ["a"]);
        assert!(names(&x.stores).is_empty(), "nothing created");
        Ok(())
    }

    #[test]
    fn a_store_in_the_folder_or_through_a_junction_is_refused() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        let inside = p.local.join("sub").join("stores");
        let text = x.error(x.options().windows_store(Some(inside.clone())));
        assert!(text.contains("inside the synced Windows folder"), "{text}");
        assert!(!p.path(Side::Windows, "sub").exists());
        // Through a junction elsewhere that leads into the folder.
        let link = p._tmp.path().join("link");
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&p.local)
            .output()
            .is_ok_and(|o| o.status.success());
        if made {
            let text = x.error(x.options().windows_store(Some(link.join("stores"))));
            assert!(text.contains("junction"), "{text}");
            assert!(!p.path(Side::Windows, "stores").exists());
        } else {
            eprintln!("skipped: cannot create a junction here");
        }
        assert_eq!(names(&p.local), ["a"]);
        Ok(())
    }

    #[test]
    fn a_store_on_another_volume_is_refused() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        let here = p
            .local
            .to_string_lossy()
            .chars()
            .next()
            .unwrap()
            .to_ascii_uppercase();
        // Any other fixed drive where a folder can be made (none on most CI runners).
        let other = ('C'..='Z').filter(|d| *d != here).find_map(|d| {
            let dir = PathBuf::from(format!("{d}:\\")).join(format!(
                "jumelle-test-{}-{}",
                std::process::id(),
                d
            ));
            fs::create_dir(&dir).ok().map(|()| dir)
        });
        let Some(other) = other else {
            eprintln!("skipped: no other drive to try");
            return Ok(());
        };
        let result = p.connect(x.options().windows_store(Some(other.join("stores"))));
        let text = match result.and_then(|mut c| c.sync()) {
            Ok(r) => {
                let _ = fs::remove_dir_all(&other);
                // `subst` drives and the like are the same volume: accepted.
                assert!(r.is_converged(), "{r:?}");
                eprintln!("skipped: {} is the same volume", other.display());
                return Ok(());
            }
            Err(e) => e.to_string(),
        };
        let leftover = names(&other);
        let _ = fs::remove_dir_all(&other);
        assert!(
            text.contains("same one") || text.contains("network"),
            "{text}"
        );
        assert!(leftover.is_empty(), "nothing created there: {leftover:?}");
        assert_eq!(names(&p.local), ["a"]);
        Ok(())
    }

    #[test]
    fn the_external_trash_is_pruned_but_never_the_last_day() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        x.sync()?;
        let trash = x.store().join("trash");
        let old = trash.join("20200101T000000Z-abcd");
        fs::create_dir_all(&old)?;
        fs::write(old.join("x"), vec![1; 1000])?;
        fs::remove_file(p.path(Side::Wsl, "a"))?;
        // Over the size limit: the old batch goes, the one of this round stays.
        let options = x
            .options()
            .trash_retention(std::time::Duration::from_secs(365 * 24 * 3600 * 100), 10);
        let r = p.sync(options.clone())?;
        assert_eq!(r.deleted_windows, 1, "{r:?}");
        assert!(!old.exists());
        assert_eq!(x.kept("trash"), [("a".into(), b"a".to_vec())]);
        assert!(p.sync(options)?.is_converged());
        assert_eq!(x.kept("trash").len(), 1, "less than a day old: kept");
        Ok(())
    }

    #[test]
    fn the_metadata_folders_are_still_never_synced() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        p.write(Side::Windows, "a", b"a");
        x.sync()?;
        p.write(Side::Wsl, ".jumelle/planted", b"from wsl");
        p.write(Side::Wsl, "sub/.jumelle/x", b"nested");
        let r = x.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert!(!p.path(Side::Windows, ".jumelle").exists());
        assert!(p.read(Side::Windows, "sub/.jumelle/x").is_none());
        Ok(())
    }

    /// Runs `git` with no user or system configuration; `None` if git is not installed.
    fn git(dir: &Path, args: &[&str]) -> Option<String> {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "NUL")
            .args([
                "-c",
                "user.name=jumelle-test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .output()
            .ok()?;
        assert!(out.status.success(), "git {args:?}: {out:?}");
        Some(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    #[test]
    fn a_folder_of_git_repositories_stays_clean() -> io::Result<()> {
        let x = Ext::new();
        let p = &x.p;
        for repo in ["alpha", "beta"] {
            p.write(Side::Windows, &format!("{repo}/README.md"), b"readme\n");
            p.write(
                Side::Windows,
                &format!("{repo}/src/main.rs"),
                b"fn main() {}\n",
            );
            let dir = p.path(Side::Windows, repo);
            if git(&dir, &["init", "-q"]).is_none() {
                eprintln!("skipped: git is not installed");
                return Ok(());
            }
            git(&dir, &["add", "-A"]);
            git(&dir, &["commit", "-q", "-m", "init"]);
        }
        x.sync()?;
        // An agent edits a file in WSL; the edit comes back; the old version is kept
        // outside the folder.
        p.write(
            Side::Wsl,
            "alpha/src/main.rs",
            b"fn main() { println!(); }\n",
        );
        x.sync()?;
        let r = x.sync()?;
        assert!(r.is_converged(), "{r:?}");
        assert_eq!(names(&p.local), ["alpha", "beta"]);
        // `.git` never went to WSL.
        assert!(!p.path(Side::Wsl, "alpha/.git").exists());
        let status = |repo: &str| git(&p.path(Side::Windows, repo), &["status", "--porcelain"]);
        assert_eq!(status("beta").unwrap(), "");
        assert_eq!(status("alpha").unwrap(), " M src/main.rs\n");
        git(
            &p.path(Side::Windows, "alpha"),
            &["commit", "-q", "-am", "edit"],
        );
        assert_eq!(status("alpha").unwrap(), "");
        assert_eq!(x.kept("trash").len(), 1);
        Ok(())
    }
}
