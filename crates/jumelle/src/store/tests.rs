use super::*;
use crate::{
    options::Side,
    scan::{HashCache, Listing, ScanConfig, scan_with},
};
use std::{fs, path::PathBuf};

/// A root and its metadata folder.
struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    tree: Tree,
    meta: Meta,
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir_in(test_base()).unwrap();
    let root = tmp.path().join("root");
    let tree = Tree::open(&root).unwrap();
    let meta = Meta::open(&tree).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        tree,
        meta,
    }
}

/// Where temporary roots go: `JUMELLE_STORE_TEST_DIR` if set (on Linux `/tmp` is often
/// tmpfs; point it at an ext4 folder), else the system temporary folder.
fn test_base() -> PathBuf {
    std::env::var_os("JUMELLE_STORE_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// The stamps a real scan records, from the given listing.
fn scan_stamps(tree: &Tree, listing: Listing) -> HashCache {
    let cfg = ScanConfig {
        ignore: None,
        max_file_size: 1 << 30,
        max_entries: 100_000,
        workers: 4,
        scope: None,
        pace: None,
    };
    tree.reset();
    let mut cache = HashCache::default();
    scan_with(tree, &cfg, &mut cache, Side::Windows, listing).unwrap();
    cache
}

fn stamp(tree: &Tree, path: &str) -> Stamp {
    scan_stamps(tree, Listing::Auto)
        .stamp(path)
        .unwrap_or_else(|| panic!("{path} was not scanned"))
}

fn moved_to(d: Result<Displaced, DisplaceError>) -> String {
    match d {
        Ok(Displaced::Moved { to }) => to,
        other => panic!("expected a move, got {other:?}"),
    }
}

/// Makes the next write visibly change the modification time on coarse file systems.
fn tick() {
    std::thread::sleep(Duration::from_millis(20));
}

#[test]
fn displace_moves_the_expected_version_and_keeps_its_bytes() {
    for listing in [Listing::Auto, Listing::Portable] {
        let f = fixture();
        fs::create_dir_all(f.root.join("a/b")).unwrap();
        fs::write(f.root.join("a/b/note.txt"), b"hello").unwrap();
        fs::write(f.root.join("top.txt"), b"top").unwrap();
        let stamps = scan_stamps(&f.tree, listing);
        let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
        let to = moved_to(f.meta.displace(
            &batch,
            &f.tree,
            "a/b/note.txt",
            &stamps.stamp("a/b/note.txt").unwrap(),
            Bin::Trash,
        ));
        assert_eq!(to, format!(".jumelle/trash/{}/a/b/note.txt", batch.name()));
        assert!(!f.root.join("a/b/note.txt").exists());
        assert_eq!(fs::read(f.root.join(&to)).unwrap(), b"hello");

        let to = moved_to(f.meta.displace(
            &batch,
            &f.tree,
            "top.txt",
            &stamps.stamp("top.txt").unwrap(),
            Bin::Conflicts,
        ));
        assert_eq!(to, format!(".jumelle/conflicts/{}/top.txt", batch.name()));
        assert_eq!(fs::read(f.root.join(&to)).unwrap(), b"top");
    }
}

#[test]
fn the_same_path_twice_in_one_batch_gets_another_name() {
    let f = fixture();
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    for (i, content) in [&b"one"[..], b"two"].iter().enumerate() {
        fs::write(f.root.join("x"), content).unwrap();
        let to = moved_to(
            f.meta
                .displace(&batch, &f.tree, "x", &stamp(&f.tree, "x"), Bin::Trash),
        );
        let expected = if i == 0 { "x" } else { "x~1" };
        assert!(to.ends_with(&format!("/{expected}")), "{to}");
        assert_eq!(fs::read(f.root.join(&to)).unwrap(), *content);
    }
}

#[test]
fn a_changed_file_is_left_in_place() {
    let f = fixture();
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    let path = f.root.join("f");
    let changes: [(&str, &dyn Fn()); 3] = [
        ("size", &|| fs::write(&path, b"longer content").unwrap()),
        ("same size, new content", &|| {
            fs::write(&path, b"HELLO").unwrap()
        }),
        ("modification time", &|| {
            let file = fs::File::options().write(true).open(&path).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000))
                .unwrap();
        }),
    ];
    for (what, change) in changes {
        fs::write(&path, b"hello").unwrap();
        let expected = stamp(&f.tree, "f");
        tick();
        change();
        let before = fs::read(&path).unwrap();
        let r = f.meta.displace(&batch, &f.tree, "f", &expected, Bin::Trash);
        assert!(matches!(r, Err(DisplaceError::Changed)), "{what}: {r:?}");
        assert_eq!(fs::read(&path).unwrap(), before, "{what}");
    }
    // A file replaced by another one with the same size and times (an editor's
    // rename-over save) has another file id.
    fs::write(&path, b"hello").unwrap();
    let expected = stamp(&f.tree, "f");
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(f.root.join("g"), b"hello").unwrap();
    let g = fs::File::options()
        .write(true)
        .open(f.root.join("g"))
        .unwrap();
    g.set_modified(modified).unwrap();
    drop(g);
    fs::rename(f.root.join("g"), &path).unwrap();
    let r = f.meta.displace(&batch, &f.tree, "f", &expected, Bin::Trash);
    assert!(matches!(r, Err(DisplaceError::Changed)), "replaced: {r:?}");
    assert!(path.exists());
    // Nothing went into the trash.
    assert!(!f.root.join(".jumelle/trash").join(batch.name()).exists());
}

#[test]
fn a_folder_where_the_file_was_is_changed() {
    let f = fixture();
    fs::write(f.root.join("f"), b"x").unwrap();
    let expected = stamp(&f.tree, "f");
    fs::remove_file(f.root.join("f")).unwrap();
    fs::create_dir(f.root.join("f")).unwrap();
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    let r = f.meta.displace(&batch, &f.tree, "f", &expected, Bin::Trash);
    assert!(matches!(r, Err(DisplaceError::Changed)), "{r:?}");
    assert!(f.root.join("f").is_dir());
}

#[test]
fn a_missing_file_or_folder_is_gone() {
    let f = fixture();
    fs::write(f.root.join("f"), b"x").unwrap();
    let expected = stamp(&f.tree, "f");
    fs::remove_file(f.root.join("f")).unwrap();
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    for path in ["f", "no/such/folder/f"] {
        let r = f
            .meta
            .displace(&batch, &f.tree, path, &expected, Bin::Trash);
        assert!(matches!(r, Err(DisplaceError::Gone)), "{path}: {r:?}");
    }
    // A protected or invalid path is refused before anything is opened.
    for path in [".jumelle/id", "../x", ""] {
        let r = f
            .meta
            .displace(&batch, &f.tree, path, &expected, Bin::Trash);
        assert!(matches!(r, Err(DisplaceError::Io(_))), "{path}: {r:?}");
    }
    assert!(!f.root.join(".jumelle/trash").join(batch.name()).exists());
}

/// Creates a symbolic link to a file, or returns false where the platform refuses (Windows
/// without developer mode or the privilege).
fn file_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).is_ok();
    #[cfg(windows)]
    return std::os::windows::fs::symlink_file(target, link).is_ok();
}

/// Creates a link to a folder: a symbolic link on Unix, a junction on Windows (which needs
/// no privilege). Returns false if that fails.
fn dir_link(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, link).is_ok();
    // `mklink` does not accept forward slashes.
    #[cfg(windows)]
    let backslashes = |p: &Path| PathBuf::from(p.to_string_lossy().replace('/', "\\"));
    #[cfg(windows)]
    return std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(backslashes(link))
        .arg(backslashes(target))
        .output()
        .is_ok_and(|o| o.status.success());
}

#[test]
fn a_link_swapped_in_for_the_file_is_never_followed() {
    let f = fixture();
    let outside = f._tmp.path().join("outside.txt");
    fs::write(f.root.join("f"), b"secret").unwrap();
    let expected = stamp(&f.tree, "f");
    // The real file goes elsewhere, and a link to it takes its place: the stamp of the
    // link's target matches, so only refusing to follow the link protects it.
    fs::rename(f.root.join("f"), &outside).unwrap();
    if !file_symlink(&outside, &f.root.join("f")) {
        eprintln!("skipped: cannot create file symlinks here");
        return;
    }
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    let r = f.meta.displace(&batch, &f.tree, "f", &expected, Bin::Trash);
    assert!(matches!(r, Err(DisplaceError::Changed)), "{r:?}");
    assert!(fs::symlink_metadata(f.root.join("f")).unwrap().is_symlink());
    assert_eq!(fs::read(&outside).unwrap(), b"secret");
}

#[test]
fn a_linked_parent_folder_is_never_followed() {
    let f = fixture();
    let outside = f._tmp.path().join("outside");
    fs::create_dir_all(f.root.join("d")).unwrap();
    fs::write(f.root.join("d/f"), b"secret").unwrap();
    let expected = stamp(&f.tree, "d/f");
    fs::rename(f.root.join("d"), &outside).unwrap();
    if !dir_link(&outside, &f.root.join("d")) {
        eprintln!("skipped: cannot create folder links here");
        return;
    }
    f.tree.reset();
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    let r = f
        .meta
        .displace(&batch, &f.tree, "d/f", &expected, Bin::Trash);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(fs::read(outside.join("f")).unwrap(), b"secret");
    // Nor is an empty folder removed through a link, nor the link itself.
    fs::remove_file(outside.join("f")).unwrap();
    assert!(remove_empty_dir(&f.tree, "d").is_err());
    assert!(outside.is_dir());
    assert!(fs::symlink_metadata(f.root.join("d")).is_ok());
}

#[test]
fn a_linked_metadata_folder_is_refused() {
    for store in ["", "trash", "conflicts"] {
        let tmp = tempfile::tempdir_in(test_base()).unwrap();
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let link = if store.is_empty() {
            root.join(".jumelle")
        } else {
            fs::create_dir(root.join(".jumelle")).unwrap();
            root.join(".jumelle").join(store)
        };
        if !dir_link(&outside, &link) {
            eprintln!("skipped: cannot create folder links here");
            return;
        }
        let tree = Tree::open(&root).unwrap();
        assert!(Meta::open(&tree).is_err(), "link at .jumelle/{store}");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0, "{store}");
    }
}

#[test]
fn a_metadata_folder_that_is_a_file_is_refused() {
    let tmp = tempfile::tempdir_in(test_base()).unwrap();
    fs::write(tmp.path().join(".jumelle"), b"x").unwrap();
    let tree = Tree::open(tmp.path()).unwrap();
    assert!(Meta::open(&tree).is_err());
    assert_eq!(fs::read(tmp.path().join(".jumelle")).unwrap(), b"x");
}

#[cfg(windows)]
#[test]
fn the_metadata_folder_is_hidden_on_windows() {
    use std::os::windows::fs::MetadataExt;
    let f = fixture();
    let attributes = fs::metadata(f.root.join(".jumelle"))
        .unwrap()
        .file_attributes();
    assert_ne!(attributes & FILE_ATTRIBUTE_HIDDEN_FOR_TESTS, 0);
}

#[cfg(windows)]
const FILE_ATTRIBUTE_HIDDEN_FOR_TESTS: u32 = 2;

#[cfg(windows)]
#[test]
fn a_file_open_for_writing_is_in_use_and_left_in_place() {
    let f = fixture();
    let path = f.root.join("open.log");
    fs::write(&path, b"line\n").unwrap();
    let expected = stamp(&f.tree, "open.log");
    // std opens with FILE_SHARE_READ | WRITE | DELETE, like most programs that share.
    let writer = fs::File::options().write(true).open(&path).unwrap();
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    let r = f
        .meta
        .displace(&batch, &f.tree, "open.log", &expected, Bin::Trash);
    assert!(matches!(r, Err(DisplaceError::InUse)), "{r:?}");
    assert_eq!(fs::read(&path).unwrap(), b"line\n");
    drop(writer);
    moved_to(
        f.meta
            .displace(&batch, &f.tree, "open.log", &expected, Bin::Trash),
    );
}

#[cfg(windows)]
#[test]
fn a_readonly_file_is_displaced_and_its_trash_pruned() {
    let f = fixture();
    let path = f.root.join("ro");
    fs::write(&path, b"x").unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&path, perms).unwrap();
    let old = SystemTime::now() - Duration::from_secs(30 * 86_400);
    let batch = f.meta.begin_batch(old).unwrap();
    moved_to(
        f.meta
            .displace(&batch, &f.tree, "ro", &stamp(&f.tree, "ro"), Bin::Trash),
    );
    // A live batch holds handles to its folders, which Windows will not delete.
    drop(batch);
    let stats = f
        .meta
        .prune_trash(SystemTime::now(), Duration::from_secs(7 * 86_400), u64::MAX)
        .unwrap();
    assert_eq!((stats.batches, stats.failed), (1, 0));
}

#[test]
fn remove_empty_dir_removes_only_empty_folders() {
    let f = fixture();
    fs::create_dir_all(f.root.join("full/sub")).unwrap();
    fs::create_dir_all(f.root.join("empty")).unwrap();
    fs::write(f.root.join("file"), b"x").unwrap();
    let e = remove_empty_dir(&f.tree, "full").unwrap_err();
    assert_eq!(e.kind(), io::ErrorKind::DirectoryNotEmpty, "{e}");
    assert!(f.root.join("full/sub").is_dir());
    assert!(remove_empty_dir(&f.tree, "file").is_err());
    assert!(f.root.join("file").is_file());
    remove_empty_dir(&f.tree, "empty").unwrap();
    assert!(!f.root.join("empty").exists());
    remove_empty_dir(&f.tree, "full/sub").unwrap();
    assert!(!f.root.join("full/sub").exists());
    // Missing folders and parents are fine.
    remove_empty_dir(&f.tree, "empty").unwrap();
    remove_empty_dir(&f.tree, "no/such").unwrap();
    assert!(remove_empty_dir(&f.tree, ".jumelle").is_err());
    assert!(f.root.join(".jumelle").is_dir());
}

#[test]
fn identity_is_created_once_and_read_back() {
    let f = fixture();
    assert_eq!(f.meta.identity().unwrap(), None);
    let id = f.meta.create_identity().unwrap();
    assert_eq!(f.meta.identity().unwrap(), Some(id));
    assert_eq!(f.meta.create_identity().unwrap(), id);
    let text = fs::read_to_string(f.root.join(".jumelle/id")).unwrap();
    assert_eq!(text, format!("{}\n", hex(&id)));
    // Another root gets another id.
    assert_ne!(fixture().meta.create_identity().unwrap(), id);
    // Re-opening reads the same one.
    let again = Meta::open(&f.tree).unwrap();
    assert_eq!(again.identity().unwrap(), Some(id));
    // No temporary file is left behind.
    let names: Vec<_> = fs::read_dir(f.root.join(".jumelle"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    let mut names = names;
    names.sort();
    assert_eq!(names, ["conflicts", "id", "trash"]);
}

#[test]
fn a_malformed_identity_is_an_error() {
    let f = fixture();
    let id_path = f.root.join(".jumelle/id");
    for bad in [
        &b""[..],
        b"xyz",
        b"0123456789abcdef0123456789abcde",
        b"0123456789abcdef0123456789abcdef0",
        b"0123456789ABCDEF0123456789ABCDEF",
        b"0123456789abcdef 123456789abcdef",
        &[0xff; 1000],
    ] {
        fs::write(&id_path, bad).unwrap();
        assert!(f.meta.identity().is_err(), "{bad:?}");
        assert!(f.meta.create_identity().is_err(), "{bad:?}");
        assert_eq!(fs::read(&id_path).unwrap(), bad, "never replaced");
    }
    for good in [
        &b"0123456789abcdef0123456789abcdef"[..],
        b"0123456789abcdef0123456789abcdef\r\n",
    ] {
        fs::write(&id_path, good).unwrap();
        assert_eq!(
            f.meta.identity().unwrap().map(|id| hex(&id)),
            Some("0123456789abcdef0123456789abcdef".to_owned())
        );
    }
    fs::remove_file(&id_path).unwrap();
    fs::create_dir(&id_path).unwrap();
    assert!(f.meta.identity().is_err());
}

#[test]
fn an_identity_link_is_refused() {
    let f = fixture();
    let outside = f._tmp.path().join("other-id");
    fs::write(&outside, b"0123456789abcdef0123456789abcdef\n").unwrap();
    if !file_symlink(&outside, &f.root.join(".jumelle/id")) {
        eprintln!("skipped: cannot create file symlinks here");
        return;
    }
    assert!(f.meta.identity().is_err());
}

#[test]
fn batch_names_round_trip_and_reject_garbage() {
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(1_765_726_212); // 2025-12-14T15:30:12Z
    assert_eq!(utc_stamp(t), "20251214T153012Z");
    assert_eq!(utc_stamp(SystemTime::UNIX_EPOCH), "19700101T000000Z");
    let leap = SystemTime::UNIX_EPOCH + Duration::from_secs(951_782_400); // 2000-02-29
    assert_eq!(utc_stamp(leap), "20000229T000000Z");
    assert_eq!(parse_batch_name("20000229T000000Z-0000"), Some(leap));
    assert_eq!(parse_batch_name("20251214T153012Z-ab12"), Some(t));
    for bad in [
        "20251214T153012Z",
        "20251214T153012Z-AB12",
        "20251214T153012Z-ab1g",
        "20251314T153012Z-ab12",
        "20250230T153012Z-ab12",
        "20251214T243012Z-ab12",
        "20251214T156012Z-ab12",
        "2025121xT153012Z-ab12",
        "19691231T235959Z-ab12",
        "20251214X153012Z-ab12",
        "+0251214T153012Z-ab12",
        "notes",
    ] {
        assert_eq!(parse_batch_name(bad), None, "{bad}");
    }
    for _ in 0..3 {
        let f = fixture();
        let now = SystemTime::now();
        let name = f.meta.begin_batch(now).unwrap().name;
        let parsed = parse_batch_name(&name).unwrap();
        assert!(now.duration_since(parsed).unwrap() < Duration::from_secs(1));
    }
}

/// Puts a batch with one file of `bytes` bytes into `bin`, named for `age` ago.
fn put_batch(f: &Fixture, bin: Bin, age: Duration, bytes: usize) -> String {
    let batch = f.meta.begin_batch(SystemTime::now() - age).unwrap();
    let dir = f
        .root
        .join(".jumelle")
        .join(bin.dir_name())
        .join(batch.name())
        .join("sub");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("file"), vec![b'x'; bytes]).unwrap();
    batch.name
}

fn exists(f: &Fixture, bin: Bin, batch: &str) -> bool {
    f.root
        .join(".jumelle")
        .join(bin.dir_name())
        .join(batch)
        .exists()
}

const DAY: Duration = Duration::from_secs(86_400);

#[test]
fn prune_deletes_old_trash_batches_and_keeps_conflicts() {
    let f = fixture();
    let old = put_batch(&f, Bin::Trash, 10 * DAY, 10);
    let recent = put_batch(&f, Bin::Trash, DAY, 10);
    let old_conflict = put_batch(&f, Bin::Conflicts, 100 * DAY, 10);
    // Not batch names, or not folders: left alone.
    let trash = f.root.join(".jumelle/trash");
    fs::create_dir(trash.join("19990101-notes")).unwrap();
    fs::write(trash.join("20000101T000000Z-0000"), b"a file, not a batch").unwrap();
    let stats = f
        .meta
        .prune_trash(SystemTime::now(), 7 * DAY, u64::MAX)
        .unwrap();
    assert_eq!(
        stats,
        PruneStats {
            batches: 1,
            bytes: 10,
            kept_bytes: 10,
            failed: 0
        }
    );
    assert!(!exists(&f, Bin::Trash, &old));
    assert!(exists(&f, Bin::Trash, &recent));
    assert!(exists(&f, Bin::Conflicts, &old_conflict));
    assert!(trash.join("19990101-notes").is_dir());
    assert!(trash.join("20000101T000000Z-0000").is_file());
}

#[test]
fn prune_deletes_oldest_batches_until_under_the_size_limit_but_never_the_newest() {
    let f = fixture();
    let a = put_batch(&f, Bin::Trash, 4 * DAY, 100);
    let b = put_batch(&f, Bin::Trash, 3 * DAY, 100);
    let c = put_batch(&f, Bin::Trash, 2 * DAY, 100);
    let stats = f.meta.prune_trash(SystemTime::now(), 7 * DAY, 150).unwrap();
    assert_eq!(
        (stats.batches, stats.bytes, stats.kept_bytes),
        (2, 200, 100)
    );
    assert!(!exists(&f, Bin::Trash, &a));
    assert!(!exists(&f, Bin::Trash, &b));
    assert!(exists(&f, Bin::Trash, &c));
    // The newest batch alone over the limit stays.
    let stats = f.meta.prune_trash(SystemTime::now(), 7 * DAY, 10).unwrap();
    assert_eq!((stats.batches, stats.kept_bytes), (0, 100));
    assert!(exists(&f, Bin::Trash, &c));
}

#[test]
fn prune_never_deletes_a_batch_of_the_last_24_hours_for_size() {
    const HOUR: Duration = Duration::from_secs(3600);
    let f = fixture();
    let old = put_batch(&f, Bin::Trash, DAY + 3 * HOUR, 100);
    let recent = [
        put_batch(&f, Bin::Trash, 23 * HOUR, 100),
        put_batch(&f, Bin::Trash, HOUR, 100),
    ];
    // The clock was moved back: a batch dated in the future counts as recent.
    let future = put_batch(&f, Bin::Trash, Duration::ZERO, 100);
    let now = SystemTime::now() - 2 * HOUR;
    let stats = f.meta.prune_trash(now, 7 * DAY, 0).unwrap();
    assert_eq!(
        (stats.batches, stats.bytes),
        (1, 100),
        "only the older batch"
    );
    assert_eq!(
        stats.kept_bytes, 300,
        "over the limit until the batches age"
    );
    assert!(!exists(&f, Bin::Trash, &old));
    for batch in recent.iter().chain([&future]) {
        assert!(exists(&f, Bin::Trash, batch), "{batch}");
    }
    // The age limit still applies as configured, recent or not.
    let stats = (f.meta)
        .prune_trash(SystemTime::now(), 2 * HOUR, u64::MAX)
        .unwrap();
    assert_eq!(stats.batches, 1);
    assert!(!exists(&f, Bin::Trash, &recent[0]));
    assert!(exists(&f, Bin::Trash, &recent[1]));
}

#[test]
fn prune_removes_links_in_the_trash_without_following_them() {
    let f = fixture();
    let old = put_batch(&f, Bin::Trash, 30 * DAY, 1);
    let outside = f._tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious"), vec![b'p'; 1000]).unwrap();
    let batch_dir = f.root.join(".jumelle/trash").join(&old);
    let linked = dir_link(&outside, &batch_dir.join("sub/link-to-dir"));
    let file_linked = file_symlink(&outside.join("precious"), &batch_dir.join("file-link"));
    if !linked && !file_linked {
        eprintln!("skipped: cannot create links here");
        return;
    }
    // Links count for nothing in the size.
    let recent = put_batch(&f, Bin::Trash, 2 * DAY, 1);
    let stats = f.meta.prune_trash(SystemTime::now(), 7 * DAY, 1).unwrap();
    assert_eq!((stats.batches, stats.failed, stats.bytes), (1, 0, 1));
    assert!(!batch_dir.exists());
    assert!(exists(&f, Bin::Trash, &recent));
    assert_eq!(fs::read(outside.join("precious")).unwrap().len(), 1000);
}

#[test]
fn prune_refuses_a_linked_trash_batch() {
    let f = fixture();
    let outside = f._tmp.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious"), b"p").unwrap();
    let name = "20000101T000000Z-0000";
    if !dir_link(&outside, &f.root.join(".jumelle/trash").join(name)) {
        eprintln!("skipped: cannot create folder links here");
        return;
    }
    let stats = f.meta.prune_trash(SystemTime::now(), DAY, 0).unwrap();
    assert_eq!(stats.batches, 0);
    assert_eq!(fs::read(outside.join("precious")).unwrap(), b"p");
}

#[test]
fn displacements_from_many_threads_share_one_batch() {
    let f = fixture();
    const THREADS: usize = 8;
    const FILES: usize = 40;
    for t in 0..THREADS {
        // Shared and private parent folders, created concurrently in the batch.
        fs::create_dir_all(f.root.join(format!("shared/deep/t{t}"))).unwrap();
        for i in 0..FILES {
            fs::write(
                f.root.join(format!("shared/deep/t{t}/f{i}")),
                format!("{t}/{i}"),
            )
            .unwrap();
            fs::write(f.root.join(format!("shared/f{t}-{i}")), format!("{t}-{i}")).unwrap();
        }
    }
    let stamps = scan_stamps(&f.tree, Listing::Auto);
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    std::thread::scope(|scope| {
        for t in 0..THREADS {
            let (f, stamps, batch) = (&f, &stamps, &batch);
            scope.spawn(move || {
                for i in 0..FILES {
                    for path in [format!("shared/deep/t{t}/f{i}"), format!("shared/f{t}-{i}")] {
                        let stamp = stamps.stamp(&path).unwrap();
                        let bin = if i % 2 == 0 {
                            Bin::Trash
                        } else {
                            Bin::Conflicts
                        };
                        moved_to(f.meta.displace(batch, &f.tree, &path, &stamp, bin));
                    }
                }
            });
        }
    });
    for t in 0..THREADS {
        for i in 0..FILES {
            let bin = if i % 2 == 0 { "trash" } else { "conflicts" };
            let base = f.root.join(".jumelle").join(bin).join(batch.name());
            assert_eq!(
                fs::read_to_string(base.join(format!("shared/deep/t{t}/f{i}"))).unwrap(),
                format!("{t}/{i}")
            );
            assert_eq!(
                fs::read_to_string(base.join(format!("shared/f{t}-{i}"))).unwrap(),
                format!("{t}-{i}")
            );
        }
    }
    assert_eq!(
        fs::read_dir(f.root.join("shared")).unwrap().count(),
        1,
        "only deep/ is left"
    );
}

#[test]
fn version_comparison_ignores_only_unknown_fields() {
    let base = Stamp {
        len: 5,
        modified: Some(SystemTime::UNIX_EPOCH + Duration::from_secs(100)),
        changed: 7,
        created: 8,
        file_id: 9,
    };
    assert!(same_version(&base, &base));
    let unknown = Stamp {
        changed: 0,
        created: 0,
        file_id: 0,
        ..base
    };
    assert!(same_version(&unknown, &base));
    assert!(!same_version(&base, &unknown));
    for other in [
        Stamp { len: 6, ..base },
        Stamp {
            modified: None,
            ..base
        },
        Stamp {
            modified: Some(SystemTime::UNIX_EPOCH),
            ..base
        },
        Stamp { changed: 1, ..base },
        Stamp { created: 1, ..base },
        Stamp { file_id: 1, ..base },
    ] {
        assert!(!same_version(&base, &other), "{other:?}");
    }
}

#[test]
fn a_file_swapped_in_after_the_check_is_never_lost() {
    let f = fixture();
    fs::write(f.root.join("f"), b"old").unwrap();
    let expected = stamp(&f.tree, "f");
    fs::write(f.root.join("g"), b"new").unwrap();
    let batch = f.meta.begin_batch(SystemTime::now()).unwrap();
    let dir = f.tree.dir("", false).unwrap();
    let swapped = std::cell::Cell::new(None);
    // Runs between the check and the rename: another program renames a file over the name.
    let dest = || {
        swapped.set(Some(fs::rename(f.root.join("g"), f.root.join("f")).is_ok()));
        batch.dir(Bin::Trash, "")
    };
    let candidate = |n: usize| {
        if n == 0 {
            "f".to_owned()
        } else {
            format!("f~{n}")
        }
    };
    let r = imp::displace(&dir, "f", &expected, &dest, &candidate);
    let trashed = f.root.join(".jumelle/trash").join(batch.name()).join("f");
    #[cfg(unix)]
    {
        // The swapped-in file was moved instead of the checked one: kept, and flagged.
        assert_eq!(swapped.get(), Some(true));
        assert!(
            matches!(r, Ok((Outcome::Unexpected, ref leaf)) if leaf == "f"),
            "{r:?}"
        );
        assert_eq!(fs::read(&trashed).unwrap(), b"new");
    }
    #[cfg(windows)]
    {
        // The checked handle shares neither writing nor deletion, so the swap fails and
        // the checked version moves.
        assert_eq!(swapped.get(), Some(false));
        assert!(
            matches!(r, Ok((Outcome::Moved, ref leaf)) if leaf == "f"),
            "{r:?}"
        );
        assert_eq!(fs::read(&trashed).unwrap(), b"old");
        assert_eq!(fs::read(f.root.join("g")).unwrap(), b"new");
    }
}

// Moves (ADR 0012).

/// The names listed in the folder `dir` of the root, sorted.
fn names(f: &Fixture, dir: &str) -> Vec<String> {
    let mut out: Vec<String> = fs::read_dir(f.root.join(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != META_DIR)
        .collect();
    out.sort();
    out
}

#[test]
fn a_move_renames_the_expected_version_and_creates_the_folders() {
    for listing in [Listing::Auto, Listing::Portable] {
        let f = fixture();
        fs::create_dir_all(f.root.join("old/sub")).unwrap();
        fs::write(f.root.join("old/sub/note.txt"), b"hello").unwrap();
        let stamps = scan_stamps(&f.tree, listing);
        let expected = stamps.stamp("old/sub/note.txt").unwrap();
        let r = move_file(&f.tree, "old/sub/note.txt", "new/deep/note.md", &expected);
        assert!(matches!(r, Ok(Outcome::Moved)), "{r:?}");
        assert!(!f.root.join("old/sub/note.txt").exists());
        assert_eq!(fs::read(f.root.join("new/deep/note.md")).unwrap(), b"hello");
        // Nothing went to a store.
        assert!(
            fs::read_dir(f.root.join(".jumelle/trash"))
                .unwrap()
                .next()
                .is_none()
        );
    }
}

#[test]
fn a_move_never_replaces_an_existing_destination() {
    let f = fixture();
    fs::write(f.root.join("a"), b"source").unwrap();
    fs::write(f.root.join("b"), b"taken").unwrap();
    fs::create_dir(f.root.join("dir")).unwrap();
    let expected = stamp(&f.tree, "a");
    for to in ["b", "dir"] {
        let r = move_file(&f.tree, "a", to, &expected);
        assert!(matches!(r, Err(DisplaceError::Exists)), "{to}: {r:?}");
    }
    assert_eq!(fs::read(f.root.join("a")).unwrap(), b"source");
    assert_eq!(fs::read(f.root.join("b")).unwrap(), b"taken");
    assert!(f.root.join("dir").is_dir());
    // A file where a destination folder should be.
    let r = move_file(&f.tree, "a", "b/inside", &expected);
    assert!(r.is_err(), "{r:?}");
    assert_eq!(fs::read(f.root.join("a")).unwrap(), b"source");
    #[cfg(windows)]
    {
        // Another spelling of an existing file is the same name on NTFS.
        let r = move_file(&f.tree, "a", "B", &expected);
        assert!(matches!(r, Err(DisplaceError::Exists)), "{r:?}");
        assert_eq!(fs::read(f.root.join("b")).unwrap(), b"taken");
    }
}

#[test]
fn a_changed_or_missing_source_is_not_moved() {
    let f = fixture();
    fs::write(f.root.join("f"), b"hello").unwrap();
    let expected = stamp(&f.tree, "f");
    tick();
    fs::write(f.root.join("f"), b"HELLO").unwrap();
    let r = move_file(&f.tree, "f", "g", &expected);
    assert!(matches!(r, Err(DisplaceError::Changed)), "{r:?}");
    assert!(!f.root.join("g").exists());
    assert_eq!(fs::read(f.root.join("f")).unwrap(), b"HELLO");
    for from in ["missing", "no/such/f"] {
        let r = move_file(&f.tree, from, "g", &expected);
        assert!(matches!(r, Err(DisplaceError::Gone)), "{from}: {r:?}");
    }
    // Protected or invalid paths are refused before anything is opened.
    for (from, to) in [
        ("f", ".jumelle/id"),
        ("f", ".git/x"),
        (".jumelle/id", "x"),
        ("f", "../x"),
    ] {
        let r = move_file(&f.tree, from, to, &expected);
        assert!(
            matches!(r, Err(DisplaceError::Io(_))),
            "{from} -> {to}: {r:?}"
        );
    }
    assert_eq!(fs::read(f.root.join("f")).unwrap(), b"HELLO");
}

#[test]
fn a_move_never_follows_a_link_at_the_source_or_above_the_destination() {
    let f = fixture();
    let outside = f._tmp.path().join("outside.txt");
    fs::write(f.root.join("f"), b"secret").unwrap();
    let expected = stamp(&f.tree, "f");
    fs::rename(f.root.join("f"), &outside).unwrap();
    if file_symlink(&outside, &f.root.join("f")) {
        let r = move_file(&f.tree, "f", "g", &expected);
        assert!(matches!(r, Err(DisplaceError::Changed)), "{r:?}");
        assert!(fs::symlink_metadata(f.root.join("f")).unwrap().is_symlink());
        assert!(!f.root.join("g").exists());
        assert_eq!(fs::read(&outside).unwrap(), b"secret");
        fs::remove_file(f.root.join("f")).unwrap();
    } else {
        eprintln!("skipped the file link case: cannot create file symlinks here");
    }

    // A link (junction on Windows) where a destination folder is.
    let elsewhere = f._tmp.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::write(f.root.join("h"), b"data").unwrap();
    let expected = stamp(&f.tree, "h");
    if !dir_link(&elsewhere, &f.root.join("d")) {
        eprintln!("skipped: cannot create folder links here");
        return;
    }
    f.tree.reset();
    for to in ["d/h", "d/sub/h"] {
        let r = move_file(&f.tree, "h", to, &expected);
        assert!(r.is_err(), "{to}: {r:?}");
    }
    assert_eq!(fs::read(f.root.join("h")).unwrap(), b"data");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

    // A link where the source's folder is.
    fs::create_dir(f.root.join("real")).unwrap();
    fs::write(f.root.join("real/x"), b"x").unwrap();
    let expected = stamp(&f.tree, "real/x");
    fs::write(elsewhere.join("x"), b"x").unwrap();
    fs::rename(f.root.join("real"), f._tmp.path().join("real-moved")).unwrap();
    if dir_link(&elsewhere, &f.root.join("real")) {
        f.tree.reset();
        let r = move_file(&f.tree, "real/x", "y", &expected);
        assert!(r.is_err(), "{r:?}");
        assert!(elsewhere.join("x").exists());
        assert!(!f.root.join("y").exists());
    }
}

#[cfg(windows)]
#[test]
fn a_case_only_rename_works_on_windows() {
    let f = fixture();
    fs::create_dir(f.root.join("Docs")).unwrap();
    fs::write(f.root.join("Docs/Readme.md"), b"text").unwrap();
    let expected = stamp(&f.tree, "Docs/Readme.md");
    let r = move_file(&f.tree, "Docs/Readme.md", "Docs/README.md", &expected);
    assert!(matches!(r, Ok(Outcome::Moved)), "{r:?}");
    assert_eq!(names(&f, "Docs"), ["README.md"]);
    assert_eq!(fs::read(f.root.join("Docs/README.md")).unwrap(), b"text");
}

#[cfg(windows)]
#[test]
fn a_file_open_for_writing_is_not_moved() {
    let f = fixture();
    fs::write(f.root.join("open.log"), b"line\n").unwrap();
    let expected = stamp(&f.tree, "open.log");
    let writer = fs::File::options()
        .write(true)
        .open(f.root.join("open.log"))
        .unwrap();
    let r = move_file(&f.tree, "open.log", "moved.log", &expected);
    assert!(matches!(r, Err(DisplaceError::InUse)), "{r:?}");
    drop(writer);
    let r = move_file(&f.tree, "open.log", "moved.log", &expected);
    assert!(matches!(r, Ok(Outcome::Moved)), "{r:?}");
    assert_eq!(names(&f, ""), ["moved.log"]);
}

#[cfg(unix)]
#[test]
fn a_case_only_rename_is_a_plain_rename_on_linux() {
    let f = fixture();
    fs::write(f.root.join("Readme"), b"text").unwrap();
    let expected = stamp(&f.tree, "Readme");
    let r = move_file(&f.tree, "Readme", "README", &expected);
    assert!(matches!(r, Ok(Outcome::Moved)), "{r:?}");
    assert_eq!(names(&f, ""), ["README"]);
}

#[test]
fn kept_paths_are_relative_in_the_folder_and_absolute_in_an_external_store() {
    assert_eq!(
        kept_path(None, Bin::Trash, "20261214T153012Z-3fa9", "a/b", "c.txt"),
        ".jumelle/trash/20261214T153012Z-3fa9/a/b/c.txt"
    );
    assert_eq!(
        kept_path(
            Some(r"C:\Users\me\.jumelle-stores\0123"),
            Bin::Conflicts,
            "20261214T153012Z-3fa9",
            "",
            "c.txt~1"
        ),
        r"C:\Users\me\.jumelle-stores\0123\conflicts\20261214T153012Z-3fa9\c.txt~1"
    );
}
