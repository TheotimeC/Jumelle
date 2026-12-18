//! Platform sparse-file operations: mark sparse, list data extents, allocated size.
//!
//! The only `unsafe` of the lab lives in the Windows module, one block per system call.

use std::{fs::File, io};

/// A range of bytes that holds data (not a hole).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub off: u64,
    pub len: u64,
}

/// The data extents of `file` (`len` bytes long), merged and in order. Fails when there
/// are more than `max`: the caller then falls back to a dense transfer.
pub fn data_extents(file: &File, len: u64, max: usize) -> io::Result<Vec<Extent>> {
    let mut out: Vec<Extent> = Vec::new();
    imp::for_each_extent(file, len, &mut |e| {
        let end = e.off.saturating_add(e.len).min(len);
        if end <= e.off {
            return Ok(());
        }
        if let Some(last) = out.last_mut()
            && last.off + last.len >= e.off
        {
            last.len = end.max(last.off + last.len) - last.off;
            return Ok(());
        }
        if out.len() >= max {
            return Err(io::Error::other("too many extents"));
        }
        out.push(Extent {
            off: e.off,
            len: end - e.off,
        });
        Ok(())
    })?;
    Ok(out)
}

/// Marks a new, empty file as sparse (NTFS needs it; ext4 files are always sparse-capable).
pub fn mark_sparse(file: &File) -> io::Result<()> {
    imp::mark_sparse(file)
}

/// Bytes the filesystem actually allocates for the open file.
pub fn allocated_bytes(file: &File) -> io::Result<u64> {
    imp::allocated_bytes(file)
}

/// Filesystem name of the volume holding `file`, and whether it reports sparse support.
pub fn fs_info(file: &File) -> io::Result<(String, bool)> {
    imp::fs_info(file)
}

#[cfg(unix)]
mod imp {
    use super::Extent;
    use rustix::fs::{SeekFrom, seek};
    use rustix::io::Errno;
    use std::{fs::File, io, os::unix::fs::MetadataExt};

    pub fn mark_sparse(_file: &File) -> io::Result<()> {
        Ok(())
    }

    pub fn allocated_bytes(file: &File) -> io::Result<u64> {
        Ok(file.metadata()?.blocks() * 512)
    }

    pub fn fs_info(file: &File) -> io::Result<(String, bool)> {
        let magic = rustix::fs::fstatfs(file)?.f_type as u64;
        let name = match magic {
            0xEF53 => "ext4".to_owned(),
            0x0102_1994 => "tmpfs".to_owned(),
            0x0102_1997 => "9p".to_owned(),
            0x794c_7630 => "overlayfs".to_owned(),
            0x5846_5342 => "xfs".to_owned(),
            0x9123_683E => "btrfs".to_owned(),
            other => format!("fstype-{other:#x}"),
        };
        Ok((name, true))
    }

    /// `SEEK_DATA` / `SEEK_HOLE` walk. The file offset is left unspecified.
    pub fn for_each_extent(
        file: &File,
        len: u64,
        f: &mut dyn FnMut(Extent) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut pos = 0u64;
        while pos < len {
            let data = match seek(file, SeekFrom::Data(pos)) {
                Ok(d) => d,
                Err(Errno::NXIO) => break,
                Err(e) => return Err(e.into()),
            };
            if data >= len {
                break;
            }
            let hole = seek(file, SeekFrom::Hole(data))?.min(len);
            f(Extent {
                off: data,
                len: hole - data,
            })?;
            pos = hole;
        }
        Ok(())
    }
}

#[cfg(windows)]
mod imp {
    use super::Extent;
    use std::{ffi::c_void, fs::File, io, mem::size_of, os::windows::io::AsRawHandle, ptr};
    use windows_sys::Win32::{
        Foundation::{ERROR_MORE_DATA, GetLastError, HANDLE},
        Storage::FileSystem::{
            FILE_STANDARD_INFO, FileStandardInfo, GetFileInformationByHandleEx,
            GetVolumeInformationByHandleW,
        },
        System::{
            IO::DeviceIoControl,
            Ioctl::{FILE_ALLOCATED_RANGE_BUFFER, FSCTL_QUERY_ALLOCATED_RANGES, FSCTL_SET_SPARSE},
        },
    };

    /// `FILE_SUPPORTS_SPARSE_FILES` of `GetVolumeInformation`.
    const SUPPORTS_SPARSE: u32 = 0x40;

    fn handle(file: &File) -> HANDLE {
        file.as_raw_handle() as HANDLE
    }

    pub fn mark_sparse(file: &File) -> io::Result<()> {
        let mut returned = 0u32;
        // SAFETY: the handle belongs to `file`, which outlives the call. FSCTL_SET_SPARSE
        // takes no input or output buffer (a null buffer of size 0 means "set sparse");
        // `returned` is a valid out pointer and no OVERLAPPED is used (synchronous handle).
        let ok = unsafe {
            DeviceIoControl(
                handle(file),
                FSCTL_SET_SPARSE,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn allocated_bytes(file: &File) -> io::Result<u64> {
        let mut info = FILE_STANDARD_INFO {
            AllocationSize: 0,
            EndOfFile: 0,
            NumberOfLinks: 0,
            DeletePending: 0,
            Directory: 0,
        };
        // SAFETY: `info` is a properly sized, writable FILE_STANDARD_INFO and the size
        // passed is its size; the handle belongs to `file`.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle(file),
                FileStandardInfo,
                (&mut info as *mut FILE_STANDARD_INFO).cast::<c_void>(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.AllocationSize.max(0) as u64)
    }

    pub fn fs_info(file: &File) -> io::Result<(String, bool)> {
        let mut flags = 0u32;
        let mut name = [0u16; 64];
        // SAFETY: the handle belongs to `file`; `flags` is a valid out pointer; `name` is a
        // writable buffer of the length passed; the unused outputs are null, which the API
        // allows.
        let ok = unsafe {
            GetVolumeInformationByHandleW(
                handle(file),
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut flags,
                name.as_mut_ptr(),
                name.len() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let end = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        Ok((
            String::from_utf16_lossy(&name[..end]),
            flags & SUPPORTS_SPARSE != 0,
        ))
    }

    /// `FSCTL_QUERY_ALLOCATED_RANGES`, in batches of 512 ranges.
    pub fn for_each_extent(
        file: &File,
        len: u64,
        f: &mut dyn FnMut(Extent) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut pos = 0u64;
        let mut out = [FILE_ALLOCATED_RANGE_BUFFER {
            FileOffset: 0,
            Length: 0,
        }; 512];
        while pos < len {
            let input = FILE_ALLOCATED_RANGE_BUFFER {
                FileOffset: pos as i64,
                Length: (len - pos) as i64,
            };
            let mut returned = 0u32;
            // SAFETY: `input` and `out` are valid for the sizes passed; `returned` is a valid
            // out pointer; the handle belongs to `file`; no OVERLAPPED (synchronous handle).
            let ok = unsafe {
                DeviceIoControl(
                    handle(file),
                    FSCTL_QUERY_ALLOCATED_RANGES,
                    (&input as *const FILE_ALLOCATED_RANGE_BUFFER).cast::<c_void>(),
                    size_of::<FILE_ALLOCATED_RANGE_BUFFER>() as u32,
                    out.as_mut_ptr().cast::<c_void>(),
                    std::mem::size_of_val(&out) as u32,
                    &mut returned,
                    ptr::null_mut(),
                )
            };
            // SAFETY: plain thread-local read, valid right after a failed call.
            let more = ok == 0 && unsafe { GetLastError() } == ERROR_MORE_DATA;
            if ok == 0 && !more {
                return Err(io::Error::last_os_error());
            }
            let n = (returned as usize / size_of::<FILE_ALLOCATED_RANGE_BUFFER>()).min(out.len());
            let Some(last) = out[..n].last().copied() else {
                if more {
                    return Err(io::Error::other("allocated ranges made no progress"));
                }
                break;
            };
            for r in &out[..n] {
                if r.FileOffset < 0 || r.Length < 0 {
                    return Err(io::Error::other("negative allocated range"));
                }
                f(Extent {
                    off: r.FileOffset as u64,
                    len: r.Length as u64,
                })?;
            }
            if !more {
                break;
            }
            let next = (last.FileOffset as u64).saturating_add(last.Length as u64);
            if next <= pos {
                return Err(io::Error::other("allocated ranges made no progress"));
            }
            pos = next;
        }
        Ok(())
    }
}
