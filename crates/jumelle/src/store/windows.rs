//! Windows side of the stores.
//!
//! Files are opened with `NtCreateFile` relative to a directory handle (the Win32
//! `CreateFileW` only takes full paths, which would have to be rebuilt), always with
//! `FILE_OPEN_REPARSE_POINT` so that a link or junction is opened itself, never followed.
//! A displaced file is renamed through the very handle that was checked, with
//! `NtSetInformationFile(FileRenameInformation)` relative to the store's directory handle and
//! without replacement.

use super::{DisplaceError, MAX_NAME_TRIES, Outcome, same_version};
use crate::{
    scan::{Stamp, time_from_ns},
    wire::invalid,
};
use cap_std::fs::Dir;
use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::windows::{
        ffi::OsStrExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
    },
    sync::Arc,
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
            FILE_RENAME_INFORMATION, FILE_SYNCHRONOUS_IO_NONALERT, FileRenameInformation,
            NtCreateFile, NtSetInformationFile,
        },
    },
    Win32::{
        Foundation::{
            ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, HANDLE, NTSTATUS,
            RtlNtStatusToDosError, STATUS_DELETE_PENDING, STATUS_FILE_IS_A_DIRECTORY,
            STATUS_NOT_A_DIRECTORY, STATUS_OBJECT_NAME_NOT_FOUND, STATUS_OBJECT_PATH_NOT_FOUND,
            STATUS_SHARING_VIOLATION, UNICODE_STRING,
        },
        Storage::FileSystem::{
            DELETE, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_OFFLINE,
            FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS, FILE_ATTRIBUTE_RECALL_ON_OPEN,
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_BASIC_INFO, FILE_DISPOSITION_FLAG_DELETE,
            FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
            FILE_DISPOSITION_INFO, FILE_DISPOSITION_INFO_EX, FILE_ID_128, FILE_ID_INFO,
            FILE_READ_ATTRIBUTES, FILE_REMOTE_PROTOCOL_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_WRITE_ATTRIBUTES, FileBasicInfo,
            FileDispositionInfo, FileDispositionInfoEx, FileIdInfo, FileRemoteProtocolInfo,
            FileStandardInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
            SYNCHRONIZE, SetFileInformationByHandle,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

/// Ticks (100 ns) between 1601-01-01 and the Unix epoch.
const UNIX_EPOCH_TICKS: i128 = 116_444_736_000_000_000;

fn status_error(status: NTSTATUS) -> io::Error {
    // SAFETY: plain conversion of a status code, no pointers involved.
    let code = unsafe { RtlNtStatusToDosError(status) };
    io::Error::from_raw_os_error(code as i32)
}

/// Opens the existing entry `name` of `dir` with `NtCreateFile`, relative to the directory
/// handle, never following a reparse point. `name` is one component: the callers pass names
/// validated by `jumelle-path`, names they made themselves, or names listed in `dir`.
fn nt_open(
    dir: &Dir,
    name: &OsStr,
    access: u32,
    share: u32,
    options: u32,
) -> Result<File, NTSTATUS> {
    let wide: Vec<u16> = name.encode_wide().collect();
    let Ok(bytes) = u16::try_from(wide.len() * 2) else {
        return Err(windows_sys::Win32::Foundation::STATUS_OBJECT_NAME_INVALID);
    };
    if wide.is_empty() || wide.iter().any(|&c| c == u16::from(b'\\') || c == 0) {
        return Err(windows_sys::Win32::Foundation::STATUS_OBJECT_NAME_INVALID);
    }
    let unicode = UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: wide.as_ptr().cast_mut(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: dir.as_raw_handle() as HANDLE,
        ObjectName: &unicode,
        // Not OBJ_CASE_INSENSITIVE: the name is the exact spelling a listing gave.
        Attributes: 0,
        SecurityDescriptor: std::ptr::null(),
        SecurityQualityOfService: std::ptr::null(),
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    // SAFETY: `attributes` points to `unicode`, whose buffer `wide` outlives the call, and
    // holds the directory handle owned by `dir`, valid for the call. `handle` and `iosb` are
    // writable locals. No EA buffer is passed (null, length 0).
    let status = unsafe {
        let mut iosb: IO_STATUS_BLOCK = std::mem::zeroed();
        NtCreateFile(
            &mut handle,
            access | SYNCHRONIZE,
            &attributes,
            &mut iosb,
            std::ptr::null(),
            0,
            share,
            FILE_OPEN,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            std::ptr::null(),
            0,
        )
    };
    if status < 0 {
        return Err(status);
    }
    // SAFETY: NtCreateFile succeeded, so `handle` is a new open handle that nothing else
    // owns; the File takes ownership and closes it once.
    Ok(File::from(unsafe {
        OwnedHandle::from_raw_handle(handle as RawHandle)
    }))
}

fn basic_info(file: &File) -> io::Result<FILE_BASIC_INFO> {
    let mut info = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        FileAttributes: 0,
    };
    // SAFETY: the handle is valid for the call and `info` is a writable FILE_BASIC_INFO
    // whose size is passed alongside it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileBasicInfo,
            (&raw mut info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

fn standard_info(file: &File) -> io::Result<FILE_STANDARD_INFO> {
    let mut info = FILE_STANDARD_INFO {
        AllocationSize: 0,
        EndOfFile: 0,
        NumberOfLinks: 0,
        DeletePending: 0,
        Directory: 0,
    };
    // SAFETY: as in `basic_info`, with a FILE_STANDARD_INFO.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// The 128-bit file id of an open handle, 0 if the file system gives none (the same value
/// the scanner's batched listing records).
fn file_id(file: &File) -> u128 {
    let mut info = FILE_ID_INFO {
        VolumeSerialNumber: 0,
        FileId: FILE_ID_128 {
            Identifier: [0; 16],
        },
    };
    // SAFETY: as in `basic_info`, with a FILE_ID_INFO.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as HANDLE,
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        0
    } else {
        u128::from_le_bytes(info.FileId.Identifier)
    }
}

/// The stamp of an open file, built like the scanner's batched listing builds it.
fn stamp_of(basic: &FILE_BASIC_INFO, standard: &FILE_STANDARD_INFO, file_id: u128) -> Stamp {
    let since_epoch = |ticks: i64| i128::from(ticks) - UNIX_EPOCH_TICKS;
    Stamp {
        len: u64::try_from(standard.EndOfFile).unwrap_or(0),
        modified: (basic.LastWriteTime > 0)
            .then(|| time_from_ns(since_epoch(basic.LastWriteTime) * 100))
            .flatten(),
        changed: if basic.ChangeTime > 0 {
            since_epoch(basic.ChangeTime) * 100
        } else {
            0
        },
        created: i128::from(basic.CreationTime),
        file_id,
    }
}

/// Renames the open file to `name` inside `dir`, failing if `name` exists (the same call
/// as `publish`'s, which a relative target name requires).
fn rename_no_replace(file: &File, dir: RawHandle, name: &str) -> io::Result<()> {
    let wide: Vec<u16> = name.encode_utf16().collect();
    let name_bytes = wide.len() * 2;
    let size = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;
    // u64 storage keeps the structure (which contains a handle) aligned.
    let mut buffer = vec![0u64; size.div_ceil(8)];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    // SAFETY: `buffer` is zeroed, 8-byte aligned and at least
    // size_of::<FILE_RENAME_INFORMATION>() + name_bytes long, so the header fields and the
    // trailing variable-length name fit. ReplaceIfExists stays 0 (FALSE). Both handles are
    // valid for the duration of the call; `iosb` is a writable IO_STATUS_BLOCK.
    let status = unsafe {
        (*info).RootDirectory = dir as HANDLE;
        (*info).FileNameLength = name_bytes as u32;
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            (&raw mut (*info).FileName).cast::<u16>(),
            wide.len(),
        );
        let mut iosb: IO_STATUS_BLOCK = std::mem::zeroed();
        NtSetInformationFile(
            file.as_raw_handle() as HANDLE,
            &mut iosb,
            info.cast_const().cast(),
            size as u32,
            FileRenameInformation,
        )
    };
    if status < 0 {
        return Err(status_error(status));
    }
    Ok(())
}

/// Opens the file `name` of `dir` for renaming and checks that it is a plain file at the
/// version `expected` describes. DELETE is what a rename needs. Sharing reading only: a
/// handle open for writing or deletion makes this open fail (sharing violation), and while
/// this handle is open nobody can open the file for writing, nor rename or delete it (or
/// rename another file over it), so the checked version is the one that moves.
fn open_checked(dir: &Dir, name: &str, expected: &Stamp) -> Result<File, DisplaceError> {
    let file = match nt_open(
        dir,
        OsStr::new(name),
        DELETE | FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ,
        FILE_NON_DIRECTORY_FILE,
    ) {
        Ok(file) => file,
        Err(
            STATUS_OBJECT_NAME_NOT_FOUND | STATUS_OBJECT_PATH_NOT_FOUND | STATUS_DELETE_PENDING,
        ) => return Err(DisplaceError::Gone),
        Err(STATUS_SHARING_VIOLATION) => return Err(DisplaceError::InUse),
        Err(STATUS_FILE_IS_A_DIRECTORY) => return Err(DisplaceError::Changed),
        Err(status) => return Err(DisplaceError::Io(status_error(status))),
    };
    let basic = basic_info(&file)?;
    let not_plain = FILE_ATTRIBUTE_REPARSE_POINT
        | FILE_ATTRIBUTE_DIRECTORY
        | FILE_ATTRIBUTE_OFFLINE
        | FILE_ATTRIBUTE_RECALL_ON_OPEN
        | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS;
    if basic.FileAttributes & not_plain != 0 {
        return Err(DisplaceError::Changed);
    }
    let standard = standard_info(&file)?;
    if !same_version(expected, &stamp_of(&basic, &standard, file_id(&file))) {
        return Err(DisplaceError::Changed);
    }
    Ok(file)
}

/// See [`super::Meta::displace`]. Returns the outcome and the name used in the store.
pub(super) fn displace(
    dir: &Dir,
    name: &str,
    expected: &Stamp,
    dest: &dyn Fn() -> io::Result<Arc<Dir>>,
    candidate: &dyn Fn(usize) -> String,
) -> Result<(Outcome, String), DisplaceError> {
    let file = open_checked(dir, name, expected)?;
    let dest = dest()?;
    for n in 0..MAX_NAME_TRIES {
        let to = candidate(n);
        match rename_no_replace(&file, dest.as_raw_handle(), &to) {
            // Renamed through the checked handle: it is the expected version.
            Ok(()) => return Ok((Outcome::Moved, to)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(DisplaceError::Io(e)),
        }
    }
    Err(DisplaceError::Io(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("{name:?}: too many versions of this name in the batch"),
    )))
}

/// See [`super::move_file`]: the same checks as [`displace`], then the checked handle is
/// renamed to `to` in the folder `dest` gives, without replacing anything. A case-only
/// rename in the same folder is allowed by NTFS (the existing name is the file itself).
pub(super) fn move_to(
    dir: &Dir,
    name: &str,
    expected: &Stamp,
    dest: &dyn Fn() -> io::Result<Arc<Dir>>,
    to: &str,
) -> Result<Outcome, DisplaceError> {
    let file = open_checked(dir, name, expected)?;
    let dest = dest()?;
    match rename_no_replace(&file, dest.as_raw_handle(), to) {
        // Renamed through the checked handle: it is the expected version.
        Ok(()) => Ok(Outcome::Moved),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(DisplaceError::Exists),
        Err(e) => Err(DisplaceError::Io(e)),
    }
}

/// Deletes the entry behind `file` (a file, an empty folder, or a link itself), even if it
/// is read-only. POSIX semantics free the name at once.
fn delete_by_handle(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: the handle is valid for the call and `info` is an initialised
    // FILE_DISPOSITION_INFO_EX whose size is passed alongside it.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle() as HANDLE,
            FileDispositionInfoEx,
            (&raw const info).cast(),
            size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    match e.raw_os_error().map(|c| c as u32) {
        // File systems or versions without the extended call (FAT, before Windows 10 1709).
        Some(ERROR_INVALID_PARAMETER | ERROR_NOT_SUPPORTED | ERROR_INVALID_FUNCTION) => {
            let info = FILE_DISPOSITION_INFO { DeleteFile: 1 };
            // SAFETY: as above, with a FILE_DISPOSITION_INFO.
            let ok = unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle() as HANDLE,
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
        _ => Err(e),
    }
}

const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// Removes the empty folder `name` of `dir`. A junction or other reparse point is refused
/// and left alone; a folder that is not empty gives `DirectoryNotEmpty`.
pub(super) fn remove_empty_dir(dir: &Dir, name: &OsStr) -> io::Result<()> {
    let folder = match nt_open(
        dir,
        name,
        DELETE | FILE_READ_ATTRIBUTES,
        SHARE_ALL,
        FILE_DIRECTORY_FILE,
    ) {
        Ok(f) => f,
        Err(STATUS_NOT_A_DIRECTORY) => {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("{} is not a folder", name.display()),
            ));
        }
        Err(status) => return Err(status_error(status)),
    };
    if basic_info(&folder)?.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid(format!("{} is a junction or link", name.display())));
    }
    delete_by_handle(&folder)
}

/// Removes the entry `name` of `dir` itself: a file, an empty folder, or a link or junction
/// (not its target).
pub(super) fn remove_entry(dir: &Dir, name: &OsStr, _is_dir: bool) -> io::Result<()> {
    let entry =
        nt_open(dir, name, DELETE | FILE_READ_ATTRIBUTES, SHARE_ALL, 0).map_err(status_error)?;
    delete_by_handle(&entry)
}

/// Sets the hidden attribute on the folder `name` of `dir`, unless it is a reparse point.
pub(super) fn hide(dir: &Dir, name: &OsStr) -> io::Result<()> {
    let folder = nt_open(
        dir,
        name,
        FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES,
        SHARE_ALL,
        FILE_DIRECTORY_FILE,
    )
    .map_err(status_error)?;
    let basic = basic_info(&folder)?;
    if basic.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid(format!("{} is a junction or link", name.display())));
    }
    if basic.FileAttributes & FILE_ATTRIBUTE_HIDDEN != 0 {
        return Ok(());
    }
    // Zero times mean "leave unchanged".
    let info = FILE_BASIC_INFO {
        CreationTime: 0,
        LastAccessTime: 0,
        LastWriteTime: 0,
        ChangeTime: 0,
        FileAttributes: basic.FileAttributes | FILE_ATTRIBUTE_HIDDEN,
    };
    // SAFETY: the handle is valid for the call and `info` is an initialised
    // FILE_BASIC_INFO whose size is passed alongside it.
    let ok = unsafe {
        SetFileInformationByHandle(
            folder.as_raw_handle() as HANDLE,
            FileBasicInfo,
            (&raw const info).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The volume serial number and 128-bit file id of an open folder (`FILE_ID_INFO`), read
/// from the handle itself: what an external store is bound to and compared with (ADR 0022).
/// The file id includes NTFS's sequence number, so a folder deleted and re-created gets
/// another one even if the MFT record is reused.
pub(super) fn folder_identity(dir: &Dir) -> io::Result<(u64, u128)> {
    let mut info = FILE_ID_INFO {
        VolumeSerialNumber: 0,
        FileId: FILE_ID_128 {
            Identifier: [0; 16],
        },
    };
    // SAFETY: the handle is owned by `dir` and valid for the call; `info` is a writable
    // FILE_ID_INFO whose size is passed alongside it.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            dir.as_raw_handle() as HANDLE,
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.VolumeSerialNumber,
        u128::from_le_bytes(info.FileId.Identifier),
    ))
}

/// The file system of the volume holding the open folder `dir` (`NTFS`, `ReFS`, `FAT32`,
/// `exFAT`...), and whether the folder is on a network share (redirector), both read
/// from the handle, not from the path text.
pub(super) fn volume_kind(dir: &Dir) -> io::Result<(String, bool)> {
    let mut name = [0u16; 64];
    // SAFETY: the handle is owned by `dir` and valid for the call; `name` is a writable
    // buffer of the length passed; the other out-parameters are null, which the call
    // allows (they are not wanted).
    let ok = unsafe {
        GetVolumeInformationByHandleW(
            dir.as_raw_handle() as HANDLE,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            name.as_mut_ptr(),
            name.len() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
    let fs = String::from_utf16_lossy(&name[..len]);
    // SAFETY: FILE_REMOTE_PROTOCOL_INFO is plain data (integers and arrays of integers),
    // for which all-zero bytes are a valid value.
    let mut remote: FILE_REMOTE_PROTOCOL_INFO = unsafe { std::mem::zeroed() };
    // SAFETY: as in `folder_identity`, with a FILE_REMOTE_PROTOCOL_INFO. The call only
    // succeeds for a file reached through a network redirector.
    let is_remote = unsafe {
        GetFileInformationByHandleEx(
            dir.as_raw_handle() as HANDLE,
            FileRemoteProtocolInfo,
            (&raw mut remote).cast(),
            size_of::<FILE_REMOTE_PROTOCOL_INFO>() as u32,
        )
    } != 0;
    Ok((fs, is_remote))
}

/// Renames the folder `name` of `parent` to `to` inside `dest`, through a handle opened
/// on the folder itself without following a reparse point, never replacing anything. A
/// junction or link at `name` is refused and left alone. Fails (`ERROR_NOT_SAME_DEVICE`)
/// rather than copying if `dest` is on another volume.
pub(super) fn rename_folder(parent: &Dir, name: &str, dest: &Dir, to: &str) -> io::Result<()> {
    let folder = nt_open(
        parent,
        OsStr::new(name),
        DELETE | FILE_READ_ATTRIBUTES,
        SHARE_ALL,
        FILE_DIRECTORY_FILE,
    )
    .map_err(status_error)?;
    if basic_info(&folder)?.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(invalid(format!("{name} is a junction or link")));
    }
    rename_no_replace(&folder, dest.as_raw_handle(), to)
}
