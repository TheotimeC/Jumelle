//! The WSL side's metadata folder outside its root (`wsl-store-dir`, ADR 0027).
//!
//! ```text
//! <wsl-store-dir>/<pair>/id          tree identity, as in <root>/.jumelle/id
//! <wsl-store-dir>/<pair>/root        the root this store belongs to (inode, birth time)
//! <wsl-store-dir>/<pair>/trash/...
//! <wsl-store-dir>/<pair>/conflicts/...
//! ```
//!
//! With it nothing of Jumelle is in the folder programs work in. The controller names the
//! store when it starts the peer; nothing in the tree or in the protocol can choose it.
//!
//! An identity inside the root goes away with the root. One outside does not, so the store
//! is bound to the root's inode and birth time: a root that was deleted and re-created is
//! refused (SPEC I7). A root that was only emptied keeps both, which [`hollow`] tells.

use super::{
    BINDING_FILE, META_DIR, Meta,
    external::{Binding, read_binding, write_binding},
    open_dir_checked, open_or_create_dir, read_identity,
};
use crate::{
    scan::MAX_PATH,
    scope::is_ignored,
    state::TreeId,
    tree::{Kind, Tree, kind},
    wire::invalid,
};
use cap_std::{ambient_authority, fs::Dir};
use ignore::gitignore::Gitignore;
use jumelle_path::TreePath;
use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

/// The store folder of one pair, `<wsl-store-dir>/<pair>` (absolute).
#[derive(Debug, Clone)]
pub(crate) struct Placed {
    folder: PathBuf,
}

/// What a round asks of [`Placed::open`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ask {
    /// No agreed state yet: create what is missing, and bind the store to this root.
    pub create: bool,
    /// Change nothing.
    pub dry_run: bool,
}

/// What tells the root apart from another folder put at its path, and the mount it is on.
struct Place {
    binding: Binding,
    device: (u32, u32),
    mount: Option<u64>,
}

#[cfg(target_os = "linux")]
fn place_of(dir: &Dir, shown: &Path) -> io::Result<Place> {
    use rustix::fs::{AtFlags, StatxFlags, statx};
    use std::os::fd::AsFd;
    let wanted = StatxFlags::INO | StatxFlags::BTIME | StatxFlags::MNT_ID;
    let st = statx(dir.as_fd(), "", AtFlags::EMPTY_PATH, wanted)?;
    let has = |flag: StatxFlags| st.stx_mask & flag.bits() != 0;
    let born = i128::from(st.stx_btime.tv_sec) * 1_000_000_000 + i128::from(st.stx_btime.tv_nsec);
    let born = u64::try_from(born).ok().filter(|b| *b != 0);
    let (true, Some(born)) = (has(StatxFlags::INO) && has(StatxFlags::BTIME), born) else {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "wsl-store-dir needs a file system that records when a folder was created, and \
                 the one of {} does not: remove wsl-store-dir (the store is then in the folder)",
                shown.display()
            ),
        ));
    };
    Ok(Place {
        binding: Binding {
            volume: born,
            file: u128::from(st.stx_ino),
        },
        device: (st.stx_dev_major, st.stx_dev_minor),
        mount: has(StatxFlags::MNT_ID).then_some(st.stx_mnt_id),
    })
}

#[cfg(not(target_os = "linux"))]
fn place_of(_: &Dir, shown: &Path) -> io::Result<Place> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!("wsl-store-dir ({}) needs a Linux peer", shown.display()),
    ))
}

impl Placed {
    /// `folder` comes from the controller's command line, never from the tree.
    pub fn new(folder: PathBuf) -> io::Result<Self> {
        let named = folder.file_name().is_some() && folder.parent().is_some();
        if !folder.is_absolute() || !named {
            return Err(invalid(format!(
                "the store {} must be an absolute folder",
                folder.display()
            )));
        }
        Ok(Self { folder })
    }

    fn split(&self) -> io::Result<(&Path, &str)> {
        self.folder
            .parent()
            .zip(self.folder.file_name().and_then(|n| n.to_str()))
            .ok_or_else(|| invalid("the store has no usable name"))
    }

    /// The store if it exists. The path above it may hold links (a home folder that is
    /// one); the store itself may not be one.
    fn existing(&self) -> io::Result<Option<(Dir, Dir)>> {
        let (parent, name) = self.split()?;
        let base = match Dir::open_ambient_dir(parent, ambient_authority()) {
            Ok(dir) => dir,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(self.context(e)),
        };
        match open_dir_checked(&base, name) {
            Ok(dir) => Ok(Some((base, dir))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(self.context(e)),
        }
    }

    fn context(&self, e: io::Error) -> io::Error {
        io::Error::new(e.kind(), format!("{}: {e}", self.folder.display()))
    }

    /// Creates the folders above the store, for this user only.
    fn create_base(&self) -> io::Result<Dir> {
        let (parent, _) = self.split()?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(parent).map_err(|e| self.context(e))?;
        Dir::open_ambient_dir(parent, ambient_authority()).map_err(|e| self.context(e))
    }

    /// Refuses a store the tree holds or that holds the tree, and one that a file of the
    /// root cannot be renamed into: a kept version is moved, never copied (SPEC I1, I8).
    fn check(&self, root: &Path, at: &Place, base: &Dir) -> io::Result<()> {
        let (parent, name) = self.split()?;
        let (real_root, real_base) = (root.canonicalize()?, parent.canonicalize()?);
        if real_base.starts_with(&real_root) || real_root.starts_with(real_base.join(name)) {
            return Err(invalid(format!(
                "wsl-store-dir ({}) must be outside the synced folder {}",
                parent.display(),
                root.display()
            )));
        }
        let there = place_of(base, parent)?;
        let same_mount = match (at.mount, there.mount) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        if at.device != there.device || !same_mount {
            return Err(io::Error::new(
                io::ErrorKind::CrossesDevices,
                format!(
                    "wsl-store-dir ({}) must be on the same mount as {}: replaced and deleted \
                     files are moved there. Choose another wsl-store-dir, or remove it (the \
                     store is then in the folder)",
                    parent.display(),
                    root.display()
                ),
            ));
        }
        Ok(())
    }

    /// Opens the store of the root for a round, and reads its tree identity. A `.jumelle`
    /// that the root still has from before `wsl-store-dir` becomes the store, by one
    /// rename; next to a store that exists it is ignored (the tree is untrusted, and so is
    /// a `.jumelle` that appears in it). A dry run changes nothing.
    pub fn open(
        &self,
        tree: &Tree,
        root: &Path,
        ask: Ask,
    ) -> io::Result<(Option<Meta>, Option<TreeId>)> {
        let at = place_of(tree.root(), root)?;
        let found = self.existing()?;
        if ask.dry_run {
            let Some((_, dir)) = found else {
                return Ok((None, Meta::peek_identity(tree)?));
            };
            if read_binding(&dir)? != Some(at.binding) {
                return if ask.create {
                    Ok((None, None))
                } else {
                    Err(self.not_bound(root))
                };
            }
            return Ok((None, read_identity(&dir)?));
        }
        let dir = match found {
            Some((base, dir)) => {
                self.check(root, &at, &base)?;
                dir
            }
            None => {
                let legacy = open_dir_checked(tree.root(), META_DIR).ok();
                if legacy.is_none() && !ask.create {
                    return Ok((None, None));
                }
                let base = self.create_base()?;
                self.check(root, &at, &base)?;
                let (_, name) = self.split()?;
                if let Some(legacy) = legacy {
                    // Bound before it moves: a crash in between leaves it where it was,
                    // and the next round does both again.
                    write_binding(&Arc::new(legacy), at.binding)?;
                    adopt(tree.root(), &base, name).map_err(|e| self.context(e))?;
                }
                let dir = open_or_create_dir(&base, name).map_err(|e| self.context(e))?;
                #[cfg(unix)]
                {
                    // What the folder's files let others read is for the folder, not for
                    // their kept versions.
                    use cap_std::fs::{Permissions, PermissionsExt};
                    base.set_permissions(name, Permissions::from_mode(0o700))
                        .map_err(|e| self.context(e))?;
                }
                dir
            }
        };
        let dir = Arc::new(dir);
        if read_binding(&dir)? != Some(at.binding) {
            // Without an agreed state the round is a first sync, which deletes nothing.
            if !ask.create {
                return Err(self.not_bound(root));
            }
            write_binding(&dir, at.binding)?;
        }
        let meta = Meta::from_dir(dir.try_clone()?, None)?;
        let id = if ask.create {
            Some(meta.create_identity()?)
        } else {
            meta.identity()?
        };
        Ok((Some(meta), id))
    }

    /// The metadata folder that holds the kept versions now: the store, or the root's
    /// `.jumelle` while no round has moved it yet. Creates nothing.
    pub fn current(&self, tree: &Tree) -> io::Result<Option<Dir>> {
        if let Some((_, dir)) = self.existing()? {
            return Ok(Some(dir));
        }
        match open_dir_checked(tree.root(), META_DIR) {
            Ok(dir) => Ok(Some(dir)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn not_bound(&self, root: &Path) -> io::Error {
        invalid(format!(
            "{} is not the folder of the last sync (it was deleted and created again, or \
             restored; {} says which it was), so its missing files are not treated as deletions \
             and nothing was changed. If this is intended, run again with --reset-state (that \
             sync copies what each side lacks and deletes nothing)",
            root.display(),
            self.folder.join(BINDING_FILE).display()
        ))
    }
}

/// Moves the root's `.jumelle` to `name` in `base`, never replacing anything.
fn adopt(root: &Dir, base: &Dir, name: &str) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsFd;
        rustix::fs::renameat_with(
            root.as_fd(),
            META_DIR,
            base.as_fd(),
            name,
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(Into::into)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (root, base, name);
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// True if the root holds no file that could be synced (excluded files and empty folders
/// count as nothing), looking only until one is found. What cannot be read counts as a
/// file: then nothing is refused, and the scan holds those paths at their agreed state.
pub(crate) fn hollow(tree: &Tree, ignore: Option<&Gitignore>) -> bool {
    // Folders to look into, by their parent: few handles stay open in a wide tree.
    let mut work: Vec<(Arc<Dir>, String)> = Vec::new();
    let mut next = Some((tree.root().clone(), String::new()));
    while let Some((dir, prefix)) = next {
        let Ok(entries) = dir.entries() else {
            return false;
        };
        for entry in entries {
            let Ok(entry) = entry else { return false };
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let path = format!("{prefix}{name}");
            // Protected and invalid names are never synced.
            if TreePath::parse(path.as_bytes(), MAX_PATH).is_err() {
                continue;
            }
            let Ok(m) = entry.metadata() else {
                return false;
            };
            let k = kind(&m);
            if !matches!(k, Kind::Dir | Kind::File)
                || ignore.is_some_and(|gi| is_ignored(gi, &path, k == Kind::Dir))
            {
                continue;
            }
            if k == Kind::File {
                return false;
            }
            work.push((dir.clone(), path));
        }
        next = match work.pop() {
            Some((parent, path)) => {
                let name = path.rsplit('/').next().unwrap_or(&path);
                match open_dir_checked(&parent, name) {
                    Ok(dir) => Some((Arc::new(dir), format!("{path}/"))),
                    Err(_) => return false,
                }
            }
            None => None,
        };
    }
    true
}
