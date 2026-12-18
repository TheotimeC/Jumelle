//! Batched directory listing on Windows.
//!
//! One `GetFileInformationByHandleEx(FileIdExtdDirectoryInfo)` call on an already guarded
//! directory handle returns many entries, each with its attributes, size, times, change time
//! and 128-bit file id. The scanner needs no per-entry query, no path is rebuilt from a
//! handle (the portable listing resolves the directory's final path again, which is a window
//! for a swap), and the file id and change time become cache invalidators.
//!
//! Nothing here is trusted beyond its bounds: every offset and length is checked against the
//! buffer before it is used, and a listing the kernel cannot give (some network or
//! virtual file systems) is reported as [`ListError::Unsupported`] so the caller falls back
//! to the portable listing.

use crate::tree::Kind;
use cap_std::fs::Dir;
use std::{ffi::OsString, io, os::windows::ffi::OsStringExt, os::windows::io::AsRawHandle};
use windows_sys::Win32::{
    Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_LEVEL, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES,
        ERROR_NOT_SUPPORTED,
    },
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ID_EXTD_DIR_INFO,
        FILE_ID_INFO, FileIdExtdDirectoryInfo, FileIdExtdDirectoryRestartInfo, FileIdInfo,
        GetFileInformationByHandleEx,
    },
};

/// Bytes asked from the kernel per query. An entry is 88 bytes plus a name of at most 255
/// UTF-16 units, so one query returns about 200 to 700 entries.
const BUFFER: usize = 64 * 1024;

/// Offsets read by hand from the buffer, tied to the real structure at compile time.
const NEXT: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, NextEntryOffset);
const CREATED: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, CreationTime);
const WRITTEN: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, LastWriteTime);
const CHANGED: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, ChangeTime);
const END_OF_FILE: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, EndOfFile);
const ATTRIBUTES: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileAttributes);
const NAME_LENGTH: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileNameLength);
const FILE_ID: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileId);
const NAME: usize = std::mem::offset_of!(FILE_ID_EXTD_DIR_INFO, FileName);
const _: () = assert!(NEXT == 0 && NAME == 88 && size_of::<FILE_ID_INFO>() == 24);

/// One directory entry, as the file system reports it. Times are FILETIME ticks (100 ns
/// since 1601).
pub(super) struct Raw {
    pub name: OsString,
    pub attributes: u32,
    pub len: u64,
    pub created: i64,
    pub modified: i64,
    pub changed: i64,
    pub file_id: u128,
}

pub(super) enum ListError {
    /// This directory cannot be listed this way; use the portable listing.
    Unsupported,
    Io(io::Error),
}

/// What the scanner does with an entry, from its attributes alone (the same rules as
/// [`crate::tree::kind`], which reads them from a `Metadata`).
pub(super) fn kind_of(attributes: u32) -> Kind {
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Kind::Symlink
    } else if attributes
        & (FILE_ATTRIBUTE_OFFLINE
            | FILE_ATTRIBUTE_RECALL_ON_OPEN
            | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
        != 0
    {
        Kind::Placeholder
    } else if attributes & FILE_ATTRIBUTE_DIRECTORY != 0 {
        Kind::Dir
    } else {
        Kind::File
    }
}

/// 8-byte alignment, which the structure with its 64-bit fields requires.
#[repr(C, align(8))]
struct Aligned([u8; BUFFER]);

/// Reusable buffer and counters for the listings of one scan.
pub(super) struct Lister {
    buffer: Box<Aligned>,
    /// Kernel queries made, one per buffer fetched.
    pub queries: usize,
}

impl Lister {
    pub fn new() -> Self {
        Self {
            buffer: Box::new(Aligned([0; BUFFER])),
            queries: 0,
        }
    }

    /// Lists `dir` without `.` and `..`. The handle must have been opened for reading (a
    /// directory opened by cap-std is).
    pub fn list(&mut self, dir: &Dir) -> Result<Vec<Raw>, ListError> {
        let handle = dir.as_raw_handle();
        let mut out = Vec::new();
        let mut class = FileIdExtdDirectoryRestartInfo;
        loop {
            self.buffer.0.fill(0);
            self.queries += 1;
            // SAFETY: `handle` is the valid directory handle owned by `dir` for the whole
            // call; the buffer is writable, 8-byte aligned and exactly BUFFER bytes long,
            // which is the size passed.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    handle as _,
                    class,
                    self.buffer.0.as_mut_ptr().cast(),
                    BUFFER as u32,
                )
            };
            if ok == 0 {
                let e = io::Error::last_os_error();
                return match e.raw_os_error().map(|c| c as u32) {
                    Some(ERROR_NO_MORE_FILES) => Ok(out),
                    Some(
                        ERROR_INVALID_PARAMETER
                        | ERROR_NOT_SUPPORTED
                        | ERROR_INVALID_LEVEL
                        | ERROR_INVALID_FUNCTION,
                    ) if out.is_empty() => Err(ListError::Unsupported),
                    _ => Err(ListError::Io(e)),
                };
            }
            parse(&self.buffer.0, &mut out).map_err(ListError::Io)?;
            class = FileIdExtdDirectoryInfo;
        }
    }
}

fn corrupt() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "malformed directory listing from the file system",
    )
}

/// Appends the entries of one filled buffer. The chain ends at an entry whose
/// `NextEntryOffset` is 0.
fn parse(buf: &[u8], out: &mut Vec<Raw>) -> io::Result<()> {
    fn u32_at(buf: &[u8], at: usize) -> io::Result<u32> {
        let bytes = buf.get(at..at + 4).ok_or_else(corrupt)?;
        Ok(u32::from_le_bytes(bytes.try_into().map_err(|_| corrupt())?))
    }
    fn i64_at(buf: &[u8], at: usize) -> io::Result<i64> {
        let bytes = buf.get(at..at + 8).ok_or_else(corrupt)?;
        Ok(i64::from_le_bytes(bytes.try_into().map_err(|_| corrupt())?))
    }
    let mut at = 0usize;
    loop {
        let next = u32_at(buf, at + NEXT)? as usize;
        let name_len = u32_at(buf, at + NAME_LENGTH)? as usize;
        let name_end = at
            .checked_add(NAME)
            .and_then(|n| n.checked_add(name_len))
            .ok_or_else(corrupt)?;
        let name_bytes = buf.get(at + NAME..name_end).ok_or_else(corrupt)?;
        if name_len & 1 != 0 || (next != 0 && (next & 7 != 0 || next < NAME + name_len)) {
            return Err(corrupt());
        }
        let wide: Vec<u16> = name_bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        if wide != [u16::from(b'.')] && wide != [u16::from(b'.'), u16::from(b'.')] {
            let id = buf
                .get(at + FILE_ID..at + FILE_ID + 16)
                .ok_or_else(corrupt)?;
            out.push(Raw {
                name: OsString::from_wide(&wide),
                attributes: u32_at(buf, at + ATTRIBUTES)?,
                len: u64::try_from(i64_at(buf, at + END_OF_FILE)?).unwrap_or(0),
                created: i64_at(buf, at + CREATED)?,
                modified: i64_at(buf, at + WRITTEN)?,
                changed: i64_at(buf, at + CHANGED)?,
                file_id: u128::from_le_bytes(id.try_into().map_err(|_| corrupt())?),
            });
        }
        if next == 0 {
            return Ok(());
        }
        at = at.checked_add(next).ok_or_else(corrupt)?;
    }
}

/// The 128-bit id of the file or directory behind an open handle: the same value a listing
/// reports for its entry, so a handle opened by name can be checked against the listing.
/// `None` when the file system gives no id (the caller then has nothing to compare).
pub(super) fn handle_file_id(handle: &impl AsRawHandle) -> Option<u128> {
    let mut info = FILE_ID_INFO {
        VolumeSerialNumber: 0,
        FileId: windows_sys::Win32::Storage::FileSystem::FILE_ID_128 {
            Identifier: [0; 16],
        },
    };
    // SAFETY: the handle is valid for the call, and `info` is a writable FILE_ID_INFO whose
    // size is passed alongside it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            handle.as_raw_handle() as _,
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    (ok != 0).then(|| u128::from_le_bytes(info.FileId.Identifier))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;
    use std::fs;

    #[test]
    fn lists_names_attributes_sizes_and_ids_in_batches() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        fs::create_dir(tmp.path().join("sub"))?;
        fs::write(tmp.path().join("a.txt"), b"hello")?;
        fs::write(tmp.path().join("é ü.txt"), b"")?;
        // More names than one buffer holds.
        for i in 0..1500 {
            fs::write(tmp.path().join(format!("{i:0200}")), [0u8; 3])?;
        }
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority())?;
        let mut lister = Lister::new();
        let Ok(raw) = lister.list(&dir) else {
            panic!("listing failed or unsupported on a temporary directory");
        };
        assert_eq!(raw.len(), 1503);
        assert!(lister.queries > 2, "several buffers: {}", lister.queries);
        let by_name = |n: &str| raw.iter().find(|r| r.name == n).unwrap();
        let a = by_name("a.txt");
        assert_eq!((a.len, kind_of(a.attributes)), (5, Kind::File));
        assert_eq!(kind_of(by_name("sub").attributes), Kind::Dir);
        assert_eq!(by_name("é ü.txt").len, 0);
        assert!(a.changed != 0 && a.modified != 0 && a.created != 0);
        assert!(a.file_id != 0);
        // The same id as the one read from an open handle to that file.
        let file = fs::File::open(tmp.path().join("a.txt"))?;
        assert_eq!(handle_file_id(&file), Some(a.file_id));
        let ids: std::collections::HashSet<_> = raw.iter().map(|r| r.file_id).collect();
        assert_eq!(ids.len(), raw.len(), "ids are unique");
        Ok(())
    }

    #[test]
    fn an_empty_directory_has_no_entries() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = Dir::open_ambient_dir(tmp.path(), ambient_authority())?;
        let mut lister = Lister::new();
        assert!(matches!(lister.list(&dir), Ok(v) if v.is_empty()));
        Ok(())
    }

    #[test]
    fn names_that_are_not_unicode_survive_as_os_strings() {
        // An unpaired surrogate is a legal NTFS name.
        let mut entry = vec![0u8; NAME + 4];
        entry[NAME_LENGTH..NAME_LENGTH + 4].copy_from_slice(&4u32.to_le_bytes());
        entry[NAME..NAME + 4].copy_from_slice(&[0x00, 0xD8, b'x', 0]);
        let mut out = Vec::new();
        parse(&entry, &mut out).unwrap();
        assert_eq!(out.len(), 1);
        assert!(out[0].name.clone().into_string().is_err());
    }

    #[test]
    fn a_malformed_buffer_is_an_error_never_a_panic() {
        let mut entry = vec![0u8; NAME + 4];
        entry[NAME..NAME + 4].copy_from_slice(&[b'a', 0, b'b', 0]);
        let mut valid = entry.clone();
        valid[NAME_LENGTH..NAME_LENGTH + 4].copy_from_slice(&4u32.to_le_bytes());
        assert!(parse(&valid, &mut Vec::new()).is_ok());

        let corrupt_cases: Vec<Vec<u8>> = {
            let with = |f: &dyn Fn(&mut Vec<u8>)| {
                let mut v = valid.clone();
                f(&mut v);
                v
            };
            vec![
                // Name longer than the buffer.
                with(&|v| v[NAME_LENGTH..NAME_LENGTH + 4].copy_from_slice(&u32::MAX.to_le_bytes())),
                // Odd name length.
                with(&|v| v[NAME_LENGTH..NAME_LENGTH + 4].copy_from_slice(&3u32.to_le_bytes())),
                // Next entry before the end of this one.
                with(&|v| v[NEXT..NEXT + 4].copy_from_slice(&8u32.to_le_bytes())),
                // Next entry beyond the buffer.
                with(&|v| v[NEXT..NEXT + 4].copy_from_slice(&4096u32.to_le_bytes())),
                // Truncated header.
                valid[..40].to_vec(),
                Vec::new(),
            ]
        };
        for (i, bad) in corrupt_cases.iter().enumerate() {
            assert!(parse(bad, &mut Vec::new()).is_err(), "case {i}");
        }
    }

    #[test]
    fn dot_entries_are_dropped() {
        let mut buf = vec![0u8; 2 * (NAME + 8)];
        for (i, name) in [".", ".."].iter().enumerate() {
            let at = i * (NAME + 8);
            let len = name.len() as u32 * 2;
            buf[at + NAME_LENGTH..at + NAME_LENGTH + 4].copy_from_slice(&len.to_le_bytes());
            for (j, c) in name.bytes().enumerate() {
                buf[at + NAME + 2 * j] = c;
            }
            if i == 0 {
                buf[at + NEXT..at + NEXT + 4].copy_from_slice(&((NAME + 8) as u32).to_le_bytes());
            }
        }
        let mut out = Vec::new();
        parse(&buf, &mut out).unwrap();
        assert!(out.is_empty());
    }
}
