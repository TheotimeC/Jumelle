//! Linux (and other Unix) side of the stores: `O_PATH` descriptors, `fstat`,
//! `renameat2(RENAME_NOREPLACE)` and `unlinkat`, all relative to directory handles.

use super::{DisplaceError, MAX_NAME_TRIES, Outcome, same_version};
use crate::scan::{Stamp, time_from_ns};
use cap_std::fs::Dir;
use rustix::{
    fd::{AsFd, OwnedFd},
    fs::{AtFlags, FileType, Mode, OFlags, RenameFlags, Stat},
    io::Errno,
};
use std::{ffi::OsStr, io, sync::Arc};

/// The stamp the scan would record for this `stat`, as `scan::stamp` builds it on Unix.
fn stamp_of(st: &Stat) -> Stamp {
    let ns = |secs: i128, nanos: i128| secs * 1_000_000_000 + nanos;
    Stamp {
        len: u64::try_from(st.st_size).unwrap_or(0),
        modified: time_from_ns(ns(st.st_mtime as i128, st.st_mtime_nsec as i128)),
        changed: ns(st.st_ctime as i128, st.st_ctime_nsec as i128),
        created: 0,
        file_id: u128::from(st.st_ino),
    }
}

/// Opens the entry `name` of `dir` without following a link and checks that it is a
/// regular file at the version `expected` describes. The descriptor is `O_PATH`: no read
/// permission needed, no FIFO open, no atime update; with `O_NOFOLLOW` it opens a symbolic
/// link itself, which the type check refuses.
fn open_checked(dir: &Dir, name: &str, expected: &Stamp) -> Result<(OwnedFd, Stat), DisplaceError> {
    let fd = match rustix::fs::openat(
        dir.as_fd(),
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT | Errno::NOTDIR) => return Err(DisplaceError::Gone),
        Err(Errno::LOOP) => return Err(DisplaceError::Changed),
        Err(e) => return Err(DisplaceError::Io(e.into())),
    };
    let before = rustix::fs::fstat(&fd).map_err(io::Error::from)?;
    if FileType::from_raw_mode(before.st_mode) != FileType::RegularFile
        || !same_version(expected, &stamp_of(&before))
    {
        return Err(DisplaceError::Changed);
    }
    Ok((fd, before))
}

/// After a rename: true if the entry now at `leaf` in `dest` is the inode that was
/// checked (`before`, still open as `fd`) and it was not written meanwhile. The name may
/// have been swapped for another file between the check and the rename, and the file may
/// have been written meanwhile (no share mode excludes writers here).
fn still_expected(dest: &Dir, leaf: &str, fd: &OwnedFd, before: &Stat) -> bool {
    let moved = rustix::fs::statat(dest.as_fd(), leaf, AtFlags::SYMLINK_NOFOLLOW);
    let after = rustix::fs::fstat(fd);
    match (&moved, &after) {
        (Ok(m), Ok(a)) => {
            m.st_dev == before.st_dev
                && m.st_ino == before.st_ino
                && a.st_size == before.st_size
                && a.st_mtime == before.st_mtime
                && a.st_mtime_nsec == before.st_mtime_nsec
        }
        _ => false,
    }
}

/// See [`super::Meta::displace`]. Returns the outcome and the name used in the store.
pub(super) fn displace(
    dir: &Dir,
    name: &str,
    expected: &Stamp,
    dest: &dyn Fn() -> io::Result<Arc<Dir>>,
    candidate: &dyn Fn(usize) -> String,
) -> Result<(Outcome, String), DisplaceError> {
    let (fd, before) = open_checked(dir, name, expected)?;
    let dest = dest()?;
    let mut leaf = None;
    for n in 0..MAX_NAME_TRIES {
        let to = candidate(n);
        match rustix::fs::renameat_with(
            dir.as_fd(),
            name,
            dest.as_fd(),
            to.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => {
                leaf = Some(to);
                break;
            }
            Err(Errno::EXIST) => continue,
            // Moved or deleted by someone else since the check: nothing left to preserve.
            Err(Errno::NOENT) => return Err(DisplaceError::Gone),
            Err(e) => return Err(DisplaceError::Io(e.into())),
        }
    }
    let Some(leaf) = leaf else {
        return Err(DisplaceError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{name:?}: too many versions of this name in the batch"),
        )));
    };
    let outcome = if still_expected(&dest, &leaf, &fd, &before) {
        Outcome::Moved
    } else {
        Outcome::Unexpected
    };
    Ok((outcome, leaf))
}

/// See [`super::move_file`]: the same checks as [`displace`], then one
/// `renameat2(RENAME_NOREPLACE)` to `to` in the folder `dest` gives.
pub(super) fn move_to(
    dir: &Dir,
    name: &str,
    expected: &Stamp,
    dest: &dyn Fn() -> io::Result<Arc<Dir>>,
    to: &str,
) -> Result<Outcome, DisplaceError> {
    let (fd, before) = open_checked(dir, name, expected)?;
    let dest = dest()?;
    match rustix::fs::renameat_with(dir.as_fd(), name, dest.as_fd(), to, RenameFlags::NOREPLACE) {
        Ok(()) => {}
        Err(Errno::EXIST) => return Err(DisplaceError::Exists),
        Err(Errno::NOENT) => return Err(DisplaceError::Gone),
        Err(e) => return Err(DisplaceError::Io(e.into())),
    }
    Ok(if still_expected(&dest, to, &fd, &before) {
        Outcome::Moved
    } else {
        Outcome::Unexpected
    })
}

/// Removes the empty folder `name` of `dir`. `unlinkat(AT_REMOVEDIR)` never follows a
/// link (a link gives `ENOTDIR`) and fails on a folder that is not empty.
pub(super) fn remove_empty_dir(dir: &Dir, name: &OsStr) -> io::Result<()> {
    rustix::fs::unlinkat(dir.as_fd(), name, AtFlags::REMOVEDIR).map_err(Into::into)
}

/// Removes the entry `name` of `dir` itself (a link, not its target).
pub(super) fn remove_entry(dir: &Dir, name: &OsStr, is_dir: bool) -> io::Result<()> {
    let flags = if is_dir {
        AtFlags::REMOVEDIR
    } else {
        AtFlags::empty()
    };
    rustix::fs::unlinkat(dir.as_fd(), name, flags).map_err(Into::into)
}
