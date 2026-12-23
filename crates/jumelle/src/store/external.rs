//! The Windows side's metadata folder outside its root (`store-dir`, ADR 0022).
//!
//! ```text
//! <store-dir>\<pair>\id                    tree identity (32 hex digits), as in <root>\.jumelle
//! <store-dir>\<pair>\root                  binding: volume serial and file id of the root
//! <store-dir>\<pair>\trash\<batch>\...     as in <root>\.jumelle
//! <store-dir>\<pair>\conflicts\<batch>\...
//! ```
//!
//! `<pair>` is the pair's key, the 32 hex digits that also name its state files. With no
//! marker left in the root, the tree identity (I7) is the random id *and* the binding: the
//! NTFS identity of the root folder, read from the root's open handle (`FILE_ID_INFO`:
//! 64-bit volume serial number and 128-bit file id, sequence number included). A binding
//! that does not match is a missing identity. A root that holds nothing synced while the
//! agreed state lists entries is refused too (see `Session`): emptying a folder keeps its
//! id, unlike deleting it.
//!
//! A displacement must stay one rename by handle, so the store must be on the root's
//! volume: checked on opened handles (a mounted folder or a junction can lead to another
//! volume whatever the path says), and the rename itself fails rather than copies.
//! Every folder is opened one component at a time from the volume root without following
//! a link, junction or mount point, and created the same way.

use super::{
    BINDING_FILE, Bin, META_DIR, Meta, open_dir_checked, open_or_create_dir, read_identity,
};
use crate::{
    Durability,
    publish::{Incoming, Publisher},
    state::TreeId,
    tree::{Kind, Tree, Unreadable, kind, open_regular},
    wire::invalid,
};
use cap_std::{ambient_authority, fs::Dir};
use std::{
    io::{self, Read},
    path::{Component, Path, PathBuf, Prefix},
    sync::Arc,
};

/// Where the Windows side keeps its metadata folder when `store-dir` is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct External {
    /// The configured folder (absolute).
    pub base: PathBuf,
    /// This pair's folder inside it: 32 hex digits, the name of its state files.
    pub name: String,
}

impl External {
    /// The store of the pair whose state key is `key` (see `session_key`) in `base`.
    pub fn new(base: PathBuf, key: &[u8]) -> Self {
        let digest = blake3::hash(key);
        Self {
            base,
            name: digest.to_hex()[..32].to_owned(),
        }
    }

    /// `<base>\<name>`.
    pub fn folder(&self) -> PathBuf {
        self.base.join(&self.name)
    }

    fn shown(&self) -> String {
        self.folder().display().to_string()
    }
}

/// The NTFS identity of a root folder, which an external store is bound to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Binding {
    pub volume: u64,
    pub file: u128,
}

impl Binding {
    fn encode(self) -> String {
        format!("{:016x} {:032x}\n", self.volume, self.file)
    }

    /// `<16 hex digits> <32 hex digits>`, optionally followed by a line end.
    fn parse(text: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(text).ok()?;
        let text = text.strip_suffix('\n').unwrap_or(text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        let (volume, file) = text.split_once(' ')?;
        fn hex(s: &str, len: usize) -> Option<&str> {
            (s.len() == len && s.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')))
                .then_some(s)
        }
        Some(Self {
            volume: u64::from_str_radix(hex(volume, 16)?, 16).ok()?,
            file: u128::from_str_radix(hex(file, 32)?, 16).ok()?,
        })
    }
}

fn unsupported(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, message)
}

/// The volume serial number of the open folder `dir`, refusing a network share.
fn volume_of(dir: &Dir, shown: &Path) -> io::Result<u64> {
    #[cfg(windows)]
    {
        let (_, remote) = super::imp::volume_kind(dir)?;
        if remote {
            return Err(unsupported(format!(
                "{} is on a network share: store-dir must be on the Windows folder's local drive",
                shown.display()
            )));
        }
        Ok(super::imp::folder_identity(dir)?.0)
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        Err(unsupported(format!(
            "store-dir ({}) is only supported on Windows",
            shown.display()
        )))
    }
}

/// Reads the binding of the root folder from its open handle. Refuses a root on a
/// network share or on a file system whose file ids are not stable (FAT32, exFAT...: their
/// ids follow the entry's position, so a folder could not be recognised).
pub(crate) fn root_binding(root: &Dir, shown: &Path) -> io::Result<Binding> {
    #[cfg(windows)]
    {
        let (fs, remote) = super::imp::volume_kind(root)?;
        if remote {
            return Err(unsupported(format!(
                "the Windows folder {} is on a network share: store-dir needs a local NTFS \
                 or ReFS drive (remove store-dir to keep .jumelle in the folder)",
                shown.display()
            )));
        }
        if !(fs.eq_ignore_ascii_case("NTFS") || fs.eq_ignore_ascii_case("ReFS")) {
            return Err(unsupported(format!(
                "the Windows folder {} is on a {fs} drive, whose file ids are not stable: \
                 store-dir needs NTFS or ReFS to recognise the folder (remove store-dir to \
                 keep .jumelle in the folder)",
                shown.display()
            )));
        }
        let (volume, file) = super::imp::folder_identity(root)?;
        if file == 0 {
            return Err(unsupported(format!(
                "the drive of the Windows folder {} gives no file id: store-dir cannot be used",
                shown.display()
            )));
        }
        Ok(Binding { volume, file })
    }
    #[cfg(not(windows))]
    {
        let _ = root;
        Err(unsupported(format!(
            "store-dir is only supported on Windows (folder {})",
            shown.display()
        )))
    }
}

/// The deepest existing folder of the absolute local path `path`, opened one component at
/// a time from its volume root without following a link, junction or mount point, and the
/// names below it that do not exist yet. With `root`, refuses a path that goes through
/// that folder (compared by volume and file id on each opened handle): a store inside
/// the synced folder.
fn open_existing(path: &Path, root: Option<Binding>) -> io::Result<(Dir, Vec<String>)> {
    let refuse = |why: &str| {
        invalid(format!(
            "store-dir {}: {why}",
            crate::printable(&path.display().to_string())
        ))
    };
    if !path.is_absolute() {
        return Err(refuse("not an absolute path"));
    }
    let mut start = PathBuf::new();
    let mut names = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => {
                if !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
                    return Err(refuse(
                        "a network or device path; use a folder on the Windows folder's drive",
                    ));
                }
                start.push(p.as_os_str());
            }
            Component::RootDir if names.is_empty() => start.push(component.as_os_str()),
            Component::Normal(name) => names.push(
                name.to_str()
                    .ok_or_else(|| refuse("not valid Unicode"))?
                    .to_owned(),
            ),
            _ => return Err(refuse("`.` and `..` are not allowed")),
        }
    }
    let dir = Dir::open_ambient_dir(&start, ambient_authority())
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", start.display())))?;
    walk(dir, start, &names, root, path)
}

/// Opens `names` one below the other from `dir` (the folder at `at`), without following a
/// link, junction or mount point; returns the deepest existing folder and the names below
/// it that do not exist. With `root`, refuses a walk through that folder, `dir` itself
/// included: a drive letter can be mapped to the synced folder (`subst`), so the first
/// folder opened may already be it. `path` is the store-dir, for messages.
fn walk(
    mut dir: Dir,
    mut at: PathBuf,
    names: &[String],
    root: Option<Binding>,
    path: &Path,
) -> io::Result<(Dir, Vec<String>)> {
    #[cfg(not(windows))]
    let _ = (root, path);
    #[cfg(windows)]
    let refuse = |why: &str| {
        invalid(format!(
            "store-dir {}: {why}",
            crate::printable(&path.display().to_string())
        ))
    };
    #[cfg(windows)]
    let is_root = |dir: &Dir| -> io::Result<bool> {
        match root {
            Some(root) => Ok(super::imp::folder_identity(dir)? == (root.volume, root.file)),
            None => Ok(false),
        }
    };
    #[cfg(windows)]
    if is_root(&dir)? {
        return Err(refuse(
            "inside the synced Windows folder; it must be outside it",
        ));
    }
    for (i, name) in names.iter().enumerate() {
        at.push(name);
        match open_dir_checked(&dir, name) {
            Ok(next) => {
                #[cfg(windows)]
                if is_root(&next)? {
                    return Err(refuse(
                        "inside the synced Windows folder; it must be outside it",
                    ));
                }
                dir = next;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok((dir, names[i..].to_vec()));
            }
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!(
                        "store-dir: {}: {e} (links, junctions and mount points are refused)",
                        at.display()
                    ),
                ));
            }
        }
    }
    Ok((dir, Vec::new()))
}

/// Creates `names` one below the other in `dir`, never through a link.
fn create_below(mut dir: Dir, names: &[String]) -> io::Result<Dir> {
    for name in names {
        dir = open_or_create_dir(&dir, name)?;
    }
    Ok(dir)
}

/// Refuses a store folder on another volume than the root, or on a share: a displacement
/// is a rename by handle, never a copy.
fn check_volume(binding: Binding, dir: &Dir, ext: &External, root_shown: &Path) -> io::Result<()> {
    let volume = volume_of(dir, &ext.base)?;
    if volume != binding.volume {
        return Err(unsupported(format!(
            "store-dir {} is on another drive (volume) than the Windows folder {}: it must be \
             on the same one, because a deleted or replaced file is moved there by a rename, \
             never copied. Nothing was changed",
            ext.base.display(),
            root_shown.display()
        )));
    }
    Ok(())
}

/// Reads the binding file of the store folder `dir`: `None` if it is missing or not a
/// binding (either way, not this root's).
pub(super) fn read_binding(dir: &Dir) -> io::Result<Option<Binding>> {
    let file = match open_regular(dir, BINDING_FILE) {
        Ok(file) => file,
        Err(Unreadable::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(Unreadable::Io(e)) => return Err(e),
        Err(Unreadable::HardLink | Unreadable::Kind(_)) => return Ok(None),
    };
    let mut text = Vec::with_capacity(64);
    file.take(128).read_to_end(&mut text)?;
    Ok(Binding::parse(&text))
}

/// Writes `binding` into the store folder `dir`, replacing a different one. Written
/// completely and flushed before it is published under its name; a crash in between
/// leaves no binding, which only a first sync accepts (it writes one again).
pub(super) fn write_binding(dir: &Arc<Dir>, binding: Binding) -> io::Result<()> {
    match read_binding(dir)? {
        Some(b) if b == binding => return Ok(()),
        _ => {}
    }
    match super::imp::remove_entry(dir, BINDING_FILE.as_ref(), false) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = Incoming::begin(dir, BINDING_FILE)?;
    file.write_all(binding.encode().as_bytes())?;
    Publisher::with_max_pending(Durability::Durable, 1)
        .commit(0, file)
        .pop()
        .map_or_else(
            || Err(io::Error::other("binding not published")),
            |(_, r)| r,
        )
}

/// True if the metadata folder `dir` holds nothing worth keeping: no tree identity and no
/// entry other than empty `trash` and `conflicts` folders. Such a shell (left by a run
/// that refused to start) is ignored next to an external store.
fn is_empty_shell(dir: &Dir) -> io::Result<bool> {
    for entry in dir.entries()? {
        let entry = entry?;
        let name = entry.file_name();
        let store = [Bin::Trash, Bin::Conflicts]
            .iter()
            .any(|b| name == b.dir_name());
        if !store || kind(&entry.metadata()?) != Kind::Dir {
            return Ok(false);
        }
        let inner = open_dir_checked(dir, &name)?;
        if inner.entries()?.next().is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// True if the store folder at `path` exists and holds something worth keeping (see
/// [`is_empty_shell`]): what a run with another `store-dir` must not lose sight of. A
/// folder that exists but cannot be read counts as holding something.
pub(crate) fn holds_anything(path: &Path) -> bool {
    match Dir::open_ambient_dir(path, ambient_authority()) {
        Ok(dir) => !is_empty_shell(&dir).unwrap_or(false),
        Err(e) => e.kind() != io::ErrorKind::NotFound,
    }
}

/// The legacy `<root>\.jumelle`, if there is one worth keeping.
fn legacy(tree: &Tree) -> io::Result<Option<Dir>> {
    match open_dir_checked(tree.root(), META_DIR) {
        Ok(dir) if is_empty_shell(&dir)? => Ok(None),
        Ok(dir) => Ok(Some(dir)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// The store folder of `ext`, if it exists.
fn existing(ext: &External) -> io::Result<Option<Dir>> {
    let (dir, missing) = open_existing(&ext.base, None)?;
    if !missing.is_empty() {
        return Ok(None);
    }
    match open_dir_checked(&dir, &ext.name) {
        Ok(store) => Ok(Some(store)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("{}: {e}", ext.folder().display()),
        )),
    }
}

fn both_exist(ext: &External, root_shown: &Path) -> io::Result<Dir> {
    Err(invalid(format!(
        "both {} and {} exist: Jumelle will not guess which one holds this folder's identity \
         and kept versions. Move what you want to keep from {} into {}, then delete {}. \
         Nothing was changed",
        root_shown.join(META_DIR).display(),
        ext.shown(),
        root_shown.join(META_DIR).display(),
        ext.shown(),
        root_shown.join(META_DIR).display()
    )))
}

/// The error for a store whose binding is not this root's.
fn not_bound(ext: &External, root_shown: &Path) -> io::Error {
    invalid(format!(
        "the Windows folder {} is not the folder its Jumelle store {} was made for (its NTFS \
         identity differs: the folder was deleted and re-created, restored from a backup or \
         copied from another drive), so its missing files are not treated as deletions and \
         nothing was changed. If this folder holds what you want to sync, run again with \
         --reset-state (that sync copies what each side lacks and deletes nothing; the kept \
         versions stay in the store)",
        root_shown.display(),
        ext.shown()
    ))
}

/// The error for an agreed state whose external store is gone.
fn missing(ext: &External, root_shown: &Path) -> io::Error {
    invalid(format!(
        "the Windows folder's tree identity is missing: its Jumelle store {} does not exist \
         (deleted, or store-dir changed), so the missing files of {} are not treated as \
         deletions and nothing was changed. If store-dir changed, move the old store folder \
         there; otherwise run again with --reset-state (that sync copies what each side lacks \
         and deletes nothing)",
        ext.shown(),
        root_shown.display()
    ))
}

/// What the round asks of [`open`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ask {
    /// No agreed state: a first sync (creates the identity, may bind the store again).
    pub first: bool,
    /// Change nothing.
    pub dry_run: bool,
    /// The pair lock is held: moving `<root>\.jumelle` into the store is allowed.
    pub may_migrate: bool,
    /// `--reset-state`: a first sync that starts over on purpose, so another store in
    /// `store-dir` bound to this root is not looked for.
    pub reset: bool,
}

/// What [`open`] found or did.
pub(crate) struct Opened {
    /// The metadata folder (not in a dry run).
    pub meta: Option<Meta>,
    /// The tree identity, if the store has one bound to this root.
    pub id: Option<TreeId>,
    /// What was changed, for the trace.
    pub note: Option<String>,
}

/// Opens (and, outside a dry run, creates or completes) the external store of the root of
/// `tree`, after the checks above. `before_change` runs once before the first change of
/// any kind (the session records there that the pair's store is external, so that a
/// later run without `store-dir` knows where it went).
///
/// * `<root>\.jumelle` and no store: moved into the store by one rename by handle (after
///   writing the binding into it), which keeps its identity, trash and conflicts. Crash
///   safe at every step: before the rename nothing moved, after it the store is whole.
///   Needs [`Ask::may_migrate`]; a dry run reads the identity from `<root>\.jumelle`.
/// * Both: refused (never merged by guess), unless `<root>\.jumelle` is an empty shell.
/// * A store bound to another folder: refused, except on a first sync, which binds it to
///   this root (nothing is deleted by a first sync).
/// * No store: created on a first sync (after checking that no other store in `store-dir`
///   is bound to this root); refused otherwise.
pub(crate) fn open(
    tree: &Tree,
    root_shown: &Path,
    ext: &External,
    ask: Ask,
    before_change: &mut dyn FnMut() -> io::Result<()>,
    same_folder: &dyn Fn(&str) -> bool,
) -> io::Result<Opened> {
    let binding = root_binding(tree.root(), root_shown)?;
    let (deepest, below) = open_existing(&ext.base, Some(binding))?;
    check_volume(binding, &deepest, ext, root_shown)?;
    let store = if below.is_empty() {
        match open_dir_checked(&deepest, &ext.name) {
            Ok(store) => Some(store),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("{}: {e}", ext.folder().display()),
                ));
            }
        }
    } else {
        None
    };
    let mut note = None;
    let store = match (legacy(tree)?, store) {
        (Some(_), Some(_)) => both_exist(ext, root_shown)?,
        (Some(old), None) => {
            if ask.dry_run {
                return Ok(Opened {
                    meta: None,
                    id: read_identity(&old)?,
                    note: None,
                });
            }
            if !ask.may_migrate {
                return Err(io::Error::other(format!(
                    "moving {} to {} needs the pair lock (a state folder): nothing was changed",
                    root_shown.join(META_DIR).display(),
                    ext.shown()
                )));
            }
            before_change()?;
            let base = create_below(deepest, &below)?;
            let old = Arc::new(old);
            write_binding(&old, binding)?;
            // No handle of ours may stay open below the folder being renamed.
            drop(old);
            let moved = {
                #[cfg(windows)]
                {
                    super::imp::rename_folder(tree.root(), META_DIR, &base, &ext.name)
                }
                #[cfg(not(windows))]
                {
                    Err::<(), _>(unsupported("store-dir is only supported on Windows".into()))
                }
            };
            moved.map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "could not move {} to {}: {e}. Nothing was moved; close what uses it \
                         and sync again",
                        root_shown.join(META_DIR).display(),
                        ext.shown()
                    ),
                )
            })?;
            note = Some(format!(
                "moved {} to {}",
                root_shown.join(META_DIR).display(),
                ext.shown()
            ));
            open_dir_checked(&base, &ext.name)?
        }
        (None, Some(store)) => store,
        (None, None) => {
            if !ask.first {
                return Err(missing(ext, root_shown));
            }
            if ask.dry_run {
                return Ok(Opened {
                    meta: None,
                    id: None,
                    note: None,
                });
            }
            if below.is_empty() && !ask.reset {
                check_orphans(&deepest, ext, binding, root_shown, same_folder)?;
            }
            before_change()?;
            let base = create_below(deepest, &below)?;
            note = Some(format!("created {}", ext.shown()));
            open_or_create_dir(&base, &ext.name)?
        }
    };
    let bound = read_binding(&store)?;
    if !ask.first && bound != Some(binding) {
        return Err(not_bound(ext, root_shown));
    }
    if ask.dry_run {
        return Ok(Opened {
            meta: None,
            id: read_identity(&store)?,
            note,
        });
    }
    let meta = Meta::from_dir(store, Some(ext.shown()))?;
    let id = if ask.first {
        let id = meta.create_identity()?;
        if bound != Some(binding) {
            write_binding(&meta.dir, binding)?;
            if bound.is_some() {
                note = Some(format!("bound {} to this folder again", ext.shown()));
            }
        }
        Some(id)
    } else {
        meta.identity()?
    };
    Ok(Opened {
        meta: Some(meta),
        id,
        note,
    })
}

/// Refuses to create a new store when another store in `base` is bound to this root: the
/// root was renamed or moved on its volume (its pair key changed), or its Linux folder or
/// distribution changed, and that store holds its identity and kept versions. When
/// `same_folder` says that store's own pair still records this same Windows folder, it
/// may also be a second pair of this folder (another WSL folder): the message says how
/// to go on in both cases (`--reset-state` skips this check).
fn check_orphans(
    base: &Dir,
    ext: &External,
    binding: Binding,
    root_shown: &Path,
    same_folder: &dyn Fn(&str) -> bool,
) -> io::Result<()> {
    for entry in base.entries()? {
        let entry = entry?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let pair_name = name.len() == 32 && name.bytes().all(|c| c.is_ascii_hexdigit());
        if !pair_name || name == ext.name || kind(&entry.metadata()?) != Kind::Dir {
            continue;
        }
        let Ok(other) = open_dir_checked(base, &name) else {
            continue;
        };
        if read_binding(&other).ok().flatten() == Some(binding) && same_folder(&name) {
            return Err(invalid(format!(
                "{} is the store of another pair that syncs this same Windows folder {} (to \
                 another Linux folder or distribution). If that pair is still in use, run \
                 this pair's first sync with --reset-state: it gets a store of its own and \
                 that pair keeps {}. If this pair replaces it (you changed its Linux folder or \
                 distribution), rename that folder to {} to keep its tree identity and kept \
                 versions. Nothing was changed",
                ext.base.join(&name).display(),
                root_shown.display(),
                ext.base.join(&name).display(),
                ext.shown()
            )));
        }
        if read_binding(&other).ok().flatten() == Some(binding) {
            return Err(invalid(format!(
                "{} holds the tree identity and kept versions of the Windows folder {} under \
                 another pair (the folder was renamed or moved, or its Linux folder or \
                 distribution changed). To keep them, rename that folder to {}; otherwise move \
                 it out of {}. Nothing was changed",
                ext.base.join(&name).display(),
                root_shown.display(),
                ext.shown(),
                ext.base.display()
            )));
        }
    }
    Ok(())
}

/// The metadata folder that holds the Windows side's kept versions now, without creating
/// or changing anything (for `restore`): the external store, or `<root>\.jumelle` while it
/// has not been moved yet; `None` if there is neither. Its kept paths are shown under the
/// returned prefix (`None`: `.jumelle/...`, relative to the root).
pub(crate) fn current(
    tree: &Tree,
    root_shown: &Path,
    ext: &External,
) -> io::Result<Option<(Dir, Option<String>)>> {
    match (legacy(tree)?, existing(ext)?) {
        (Some(_), Some(_)) => both_exist(ext, root_shown).map(|_| None),
        (Some(old), None) => Ok(Some((old, None))),
        (None, Some(store)) => Ok(Some((store, Some(ext.shown())))),
        (None, None) => Ok(None),
    }
}

/// Read-only checks of `store-dir` for `jumelle doctor`: the root's file system and
/// binding, and the volume of the store's deepest existing folder. Returns what the store
/// holds now, in words.
pub(crate) fn check(tree: &Tree, root_shown: &Path, ext: &External) -> io::Result<String> {
    let binding = root_binding(tree.root(), root_shown)?;
    let (deepest, below) = open_existing(&ext.base, Some(binding))?;
    check_volume(binding, &deepest, ext, root_shown)?;
    let legacy = legacy(tree)?;
    let store = if below.is_empty() {
        existing(ext)?
    } else {
        None
    };
    Ok(match (legacy, store) {
        (Some(_), Some(_)) => return both_exist(ext, root_shown).map(|_| String::new()),
        (Some(_), None) => format!(
            "{} is moved to {} at the next sync",
            root_shown.join(META_DIR).display(),
            ext.shown()
        ),
        (None, Some(store)) => match read_binding(&store)? {
            Some(b) if b == binding => {
                format!("{} (same drive, bound to this folder)", ext.shown())
            }
            _ => format!(
                "{} is not bound to this folder: the next sync refuses unless --reset-state",
                ext.shown()
            ),
        },
        (None, None) => format!("{} (same drive; created by the first sync)", ext.shown()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_round_trip_and_anything_else_is_no_binding() {
        let b = Binding {
            volume: 0x0123_4567_89ab_cdef,
            file: 0x1122_3344_5566_7788_99aa_bbcc_ddee_ff00,
        };
        assert_eq!(Binding::parse(b.encode().as_bytes()), Some(b));
        assert_eq!(
            Binding::parse(b.encode().trim_end().as_bytes()),
            Some(b),
            "no line end"
        );
        for bad in [
            "",
            "0123456789abcdef",
            "0123456789ABCDEF 112233445566778899aabbccddeeff00",
            "0123456789abcdef 112233445566778899aabbccddeeff0",
            "0123456789abcdef  112233445566778899aabbccddeeff00",
            "+123456789abcdef 112233445566778899aabbccddeeff00",
            "0123456789abcdef 112233445566778899aabbccddeeff00\nmore",
        ] {
            assert_eq!(Binding::parse(bad.as_bytes()), None, "{bad:?}");
        }
    }

    /// The first folder opened is compared with the root too: a drive letter mapped to
    /// the synced folder (`subst X: C:\Docs`, then `store-dir = 'X:\stores'`) opens the
    /// root itself as the drive's root. Simulated by walking from the root's own handle.
    #[cfg(windows)]
    #[test]
    fn a_path_that_starts_at_the_root_itself_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let root = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
        let (volume, file) = super::super::imp::folder_identity(&root).unwrap();
        let binding = Binding { volume, file };
        let shown = Path::new(r"X:\stores");
        for names in [vec![], vec!["stores".to_owned()]] {
            let start = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
            let Err(e) = walk(start, PathBuf::from(r"X:\"), &names, Some(binding), shown) else {
                panic!("refused");
            };
            assert!(
                e.to_string().contains("inside the synced Windows folder"),
                "{e}"
            );
        }
        // Starting elsewhere, the same walk is fine.
        let other = tempfile::tempdir().unwrap();
        let start = Dir::open_ambient_dir(other.path(), ambient_authority()).unwrap();
        let names = ["stores".to_owned()];
        assert!(walk(start, other.path().to_owned(), &names, Some(binding), shown).is_ok());
    }

    #[test]
    fn the_pair_folder_is_named_like_the_state_files() {
        let key = crate::state::pair_key(&[b"streams", b"C:\\x"]);
        let ext = External::new(PathBuf::from(r"C:\stores"), &key);
        let state = crate::state::state_file(Path::new(r"C:\state"), &key);
        assert_eq!(
            Some(std::ffi::OsStr::new(&ext.name)),
            state.file_stem(),
            "{state:?}"
        );
        assert_eq!(ext.folder(), Path::new(r"C:\stores").join(&ext.name));
    }

    #[test]
    fn only_plain_absolute_local_paths_are_opened() {
        let tmp = tempfile::tempdir().unwrap();
        let mut bad = vec![
            PathBuf::from("relative"),
            tmp.path().join("a").join("..").join("b"),
        ];
        if cfg!(windows) {
            bad.extend([
                PathBuf::from(r"\\server\share\stores"),
                PathBuf::from(r"\\?\UNC\server\share\stores"),
                PathBuf::from(r"\\.\C:\stores"),
                PathBuf::from(r"\\?\GLOBALROOT\Device\HarddiskVolume1\x"),
            ]);
        }
        for path in bad {
            assert!(open_existing(&path, None).is_err(), "{path:?}");
        }
        let (_, missing) = open_existing(&tmp.path().join("x").join("y"), None).unwrap();
        assert_eq!(missing, ["x", "y"]);
        assert!(!tmp.path().join("x").exists(), "nothing created");
    }

    #[cfg(windows)]
    #[test]
    fn a_store_on_another_volume_is_refused_before_anything_changes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority()).unwrap();
        let (volume, file) = super::super::imp::folder_identity(&dir).unwrap();
        assert_ne!(file, 0);
        let ext = External::new(tmp.path().join("stores"), b"k");
        let same = Binding { volume, file: 1 };
        check_volume(same, &dir, &ext, tmp.path()).unwrap();
        // The root as if it were on another volume (no second volume on CI runners).
        let other = Binding {
            volume: volume ^ 1,
            file: 1,
        };
        let e = check_volume(other, &dir, &ext, tmp.path()).unwrap_err();
        assert!(e.to_string().contains("another drive"), "{e}");
        assert!(!tmp.path().join("stores").exists());
    }

    #[cfg(windows)]
    #[test]
    fn the_root_binding_is_read_from_the_handle_and_survives_a_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir(&root).unwrap();
        let read = |path: &Path| {
            let dir = Dir::open_ambient_dir(path, ambient_authority()).unwrap();
            root_binding(&dir, path).unwrap()
        };
        let before = read(&root);
        let renamed = tmp.path().join("renamed");
        std::fs::rename(&root, &renamed).unwrap();
        assert_eq!(read(&renamed), before, "a rename keeps the NTFS identity");
        // Deleted and re-created with the same name: another file id.
        std::fs::remove_dir(&renamed).unwrap();
        std::fs::create_dir(&renamed).unwrap();
        let again = read(&renamed);
        assert_eq!(again.volume, before.volume);
        assert_ne!(
            again.file, before.file,
            "a re-created folder is another folder"
        );
    }
}
