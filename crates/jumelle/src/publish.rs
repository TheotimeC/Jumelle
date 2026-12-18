//! Atomic, create-if-absent publication of incoming files.
//!
//! A file is written under a hidden temporary identity and only receives its final name
//! once complete (and, in [`Durability::Durable`] mode, flushed). Publishing never replaces
//! an existing entry: if the name appeared meanwhile (an editor save, a concurrent sync),
//! the incoming copy is dropped and the existing file is left untouched.
//!
//! * Linux: `O_TMPFILE` in the destination directory, then `linkat`. The unnamed inode
//!   disappears by itself if the process dies. Durable mode batches the flush with one
//!   `syncfs` for many files. Falls back to a named temporary file where `O_TMPFILE` is
//!   unsupported.
//! * Windows: a temporary file in the destination directory, marked delete-on-close while
//!   it is written (so a killed process leaves nothing behind), then renamed by handle
//!   without replacement.

use crate::{Durability, wire::random};
use cap_std::fs::Dir;
use jumelle_path::TEMP_PREFIX;
use std::{io, sync::Arc};

/// Files and bytes after which a durable batch is flushed and published.
const BATCH_FILES: usize = 256;
const BATCH_BYTES: u64 = 64 << 20;

pub(crate) use imp::open_file_budget;

fn temp_name() -> io::Result<String> {
    let bytes: [u8; 8] = random()?;
    Ok(format!("{TEMP_PREFIX}{:016x}", u64::from_le_bytes(bytes)))
}

/// Results of publications, by caller-chosen id.
pub(crate) type Published = Vec<(usize, io::Result<()>)>;

/// Commits incoming files, batching flushes where the platform allows it.
pub(crate) struct Publisher {
    durability: Durability,
    pending: Vec<(usize, Incoming)>,
    pending_bytes: u64,
    /// Most files kept open while a batch fills: each pending file holds a descriptor.
    max_pending: usize,
}

impl Publisher {
    #[cfg(test)]
    pub fn new(durability: Durability) -> Self {
        Self::with_max_pending(durability, BATCH_FILES)
    }

    /// A publisher whose batches hold at most `max_pending` files (at least one), so
    /// that many publishers together stay within the process's open-file limit.
    pub fn with_max_pending(durability: Durability, max_pending: usize) -> Self {
        Self {
            durability,
            pending: Vec::new(),
            pending_bytes: 0,
            max_pending: max_pending.clamp(1, BATCH_FILES),
        }
    }

    /// Publishes `file` now or later. Returns the publications completed by this call.
    pub fn commit(&mut self, id: usize, file: Incoming) -> Published {
        // A large file is flushed on its own: `fdatasync` on one file is cheaper than a
        // `syncfs` that also writes back whatever else the filesystem holds dirty.
        if !imp::BATCHED || self.durability == Durability::Fast || file.written >= BATCH_BYTES {
            return vec![(id, file.publish(self.durability))];
        }
        self.pending_bytes += file.written;
        self.pending.push((id, file));
        if self.pending.len() >= self.max_pending || self.pending_bytes >= BATCH_BYTES {
            self.flush()
        } else {
            Vec::new()
        }
    }

    /// Publishes everything still pending.
    pub fn flush(&mut self) -> Published {
        let batch = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        // One file (a tree identity, a restore, the last of a round) is flushed on its
        // own: a `syncfs` would also write back everything else the filesystem holds
        // dirty, such as files another program has just written (measured: 1.6 s for a
        // 256 MiB file written just before the first sync).
        if batch.len() == 1 {
            return batch
                .into_iter()
                .map(|(id, f)| (id, f.publish(self.durability)))
                .collect();
        }
        let Some((_, first)) = batch.first() else {
            return Vec::new();
        };
        match first.sync_filesystem() {
            Ok(()) => batch
                .into_iter()
                .map(|(id, f)| (id, f.publish(Durability::Fast)))
                .collect(),
            Err(e) => batch
                .into_iter()
                .map(|(id, _)| (id, Err(io::Error::new(e.kind(), e.to_string()))))
                .collect(),
        }
    }
}

pub(crate) use imp::Incoming;

#[cfg(unix)]
mod imp {
    use super::*;
    use rustix::{
        fd::{AsFd, AsRawFd, OwnedFd},
        fs::{AtFlags, CWD, Mode, OFlags},
        io::Errno,
    };
    use std::io::Write;

    /// Durable publication is batched with `syncfs`.
    pub(super) const BATCHED: bool = true;

    /// How many files this process may keep open. The soft limit is first raised to the
    /// hard limit (capped at 2^20): many systems start processes at 1 024, which a peer
    /// holding a batch of pending files per writer, plus folder handles, can exceed.
    pub(crate) fn open_file_budget() -> usize {
        use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
        static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
        *BUDGET.get_or_init(|| {
            let limit = getrlimit(Resource::Nofile);
            let wanted = limit.maximum.unwrap_or(1 << 20).min(1 << 20);
            if limit.current.is_some_and(|c| c < wanted) {
                let raised = Rlimit {
                    current: Some(wanted),
                    maximum: limit.maximum,
                };
                if setrlimit(Resource::Nofile, raised).is_ok() {
                    return wanted as usize;
                }
            }
            limit.current.map_or(1 << 20, |c| c.min(1 << 20) as usize)
        })
    }

    /// A file being received. Dropping it without publishing discards it.
    pub(crate) struct Incoming {
        file: std::fs::File,
        dir: Arc<Dir>,
        name: String,
        /// Name of the fallback temporary file, when `O_TMPFILE` is unavailable.
        temp: Option<String>,
        pub(super) written: u64,
    }

    impl Incoming {
        pub fn begin(dir: &Arc<Dir>, name: &str) -> io::Result<Self> {
            let mode = Mode::from_raw_mode(0o644);
            let (fd, temp): (OwnedFd, _) = match rustix::fs::openat(
                dir.as_fd(),
                ".",
                OFlags::WRONLY | OFlags::TMPFILE | OFlags::CLOEXEC,
                mode,
            ) {
                Ok(fd) => (fd, None),
                // Filesystems or kernels without O_TMPFILE support.
                Err(Errno::OPNOTSUPP | Errno::ISDIR | Errno::INVAL | Errno::NOENT) => {
                    let temp = temp_name()?;
                    let fd = rustix::fs::openat(
                        dir.as_fd(),
                        temp.as_str(),
                        OFlags::WRONLY
                            | OFlags::CREATE
                            | OFlags::EXCL
                            | OFlags::NOFOLLOW
                            | OFlags::CLOEXEC,
                        mode,
                    )?;
                    (fd, Some(temp))
                }
                Err(e) => return Err(e.into()),
            };
            Ok(Self {
                file: std::fs::File::from(fd),
                dir: dir.clone(),
                name: name.to_owned(),
                temp,
                written: 0,
            })
        }

        pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.file.write_all(data)?;
            self.written += data.len() as u64;
            Ok(())
        }

        pub(super) fn sync_filesystem(&self) -> io::Result<()> {
            rustix::fs::syncfs(&self.file).map_err(Into::into)
        }

        pub(super) fn publish(mut self, durability: Durability) -> io::Result<()> {
            if durability == Durability::Durable {
                self.file.sync_data()?;
            }
            let dir = self.dir.as_fd();
            match self.temp.take() {
                Some(temp) => {
                    let linked = rustix::fs::linkat(
                        dir,
                        temp.as_str(),
                        dir,
                        self.name.as_str(),
                        AtFlags::empty(),
                    );
                    let _ = rustix::fs::unlinkat(dir, temp.as_str(), AtFlags::empty());
                    linked.map_err(Into::into)
                }
                None => {
                    let proc_path = format!("/proc/self/fd/{}", self.file.as_raw_fd());
                    match rustix::fs::linkat(
                        CWD,
                        proc_path.as_str(),
                        dir,
                        self.name.as_str(),
                        AtFlags::SYMLINK_FOLLOW,
                    ) {
                        // No /proc: AT_EMPTY_PATH works when the caller may use it.
                        Err(Errno::NOENT) if !std::path::Path::new("/proc/self/fd").exists() => {
                            rustix::fs::linkat(
                                &self.file,
                                "",
                                dir,
                                self.name.as_str(),
                                AtFlags::EMPTY_PATH,
                            )
                            .map_err(Into::into)
                        }
                        r => r.map_err(Into::into),
                    }
                }
            }
        }
    }

    impl Drop for Incoming {
        fn drop(&mut self) {
            if let Some(temp) = &self.temp {
                let _ = rustix::fs::unlinkat(self.dir.as_fd(), temp.as_str(), AtFlags::empty());
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use cap_std::fs::{OpenOptions, OpenOptionsExt};
    use std::{
        io::Write,
        os::windows::io::{AsRawHandle, RawHandle},
    };
    use windows_sys::{
        Wdk::Storage::FileSystem::{
            FILE_RENAME_INFORMATION, FileRenameInformation, NtSetInformationFile,
        },
        Win32::{
            Foundation::{GENERIC_WRITE, RtlNtStatusToDosError},
            Storage::FileSystem::{
                DELETE, FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
            },
            System::IO::IO_STATUS_BLOCK,
        },
    };

    /// Each file is flushed on its own handle; parallel workers hide the latency.
    pub(super) const BATCHED: bool = false;

    /// Windows has no small per-process handle limit (about 16 million).
    pub(crate) fn open_file_budget() -> usize {
        1 << 20
    }

    /// A file being received. Dropping it without publishing discards it.
    pub(crate) struct Incoming {
        file: std::fs::File,
        dir: Arc<Dir>,
        name: String,
        pub(super) written: u64,
    }

    impl Incoming {
        pub fn begin(dir: &Arc<Dir>, name: &str) -> io::Result<Self> {
            let mut options = OpenOptions::new();
            options
                .write(true)
                .create_new(true)
                .access_mode(GENERIC_WRITE | DELETE)
                // Nobody else may open the file while it is incomplete.
                .share_mode(0);
            let file = dir.open_with(temp_name()?, &options)?.into_std();
            // From here on, closing the handle (including a crash) deletes the file.
            set_delete_on_close(&file, true)?;
            Ok(Self {
                file,
                dir: dir.clone(),
                name: name.to_owned(),
                written: 0,
            })
        }

        pub fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
            self.file.write_all(data)?;
            self.written += data.len() as u64;
            Ok(())
        }

        pub(super) fn sync_filesystem(&self) -> io::Result<()> {
            self.file.sync_all()
        }

        pub(super) fn publish(self, durability: Durability) -> io::Result<()> {
            if durability == Durability::Durable {
                self.file.sync_all()?;
            }
            set_delete_on_close(&self.file, false)?;
            let renamed = rename_no_replace(&self.file, self.dir.as_raw_handle(), &self.name);
            if renamed.is_err() {
                // Back to delete-on-close: the temporary disappears with the handle.
                let _ = set_delete_on_close(&self.file, true);
            }
            renamed
        }
    }

    fn set_delete_on_close(file: &std::fs::File, delete: bool) -> io::Result<()> {
        let info = FILE_DISPOSITION_INFO {
            DeleteFile: delete as u8,
        };
        // SAFETY: the handle is a valid open file handle owned by `file` for the whole
        // call, and `info` is a properly initialised FILE_DISPOSITION_INFO whose size is
        // passed alongside it.
        let ok = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle() as _,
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

    /// Renames the open file to `name` inside `dir`, failing if `name` exists. Uses
    /// `NtSetInformationFile` because the Win32 wrapper resolves a relative target name
    /// against the process's current directory instead of a directory handle.
    fn rename_no_replace(file: &std::fs::File, dir: RawHandle, name: &str) -> io::Result<()> {
        let wide: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = wide.len() * 2;
        let size = size_of::<FILE_RENAME_INFORMATION>() + name_bytes;
        // u64 storage keeps the structure (which contains a handle) aligned.
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
        // SAFETY: `buffer` is zeroed, 8-byte aligned and at least
        // size_of::<FILE_RENAME_INFORMATION>() + name_bytes long, so the header fields
        // and the trailing variable-length name fit. ReplaceIfExists stays 0 (FALSE).
        // Both handles are valid for the duration of the call; `iosb` is a writable
        // IO_STATUS_BLOCK.
        let status = unsafe {
            (*info).RootDirectory = dir as _;
            (*info).FileNameLength = name_bytes as u32;
            std::ptr::copy_nonoverlapping(
                wide.as_ptr(),
                (&raw mut (*info).FileName).cast::<u16>(),
                wide.len(),
            );
            let mut iosb: IO_STATUS_BLOCK = std::mem::zeroed();
            NtSetInformationFile(
                file.as_raw_handle() as _,
                &mut iosb,
                info.cast_const().cast(),
                size as u32,
                FileRenameInformation,
            )
        };
        if status < 0 {
            // SAFETY: plain conversion of a status code, no pointers involved.
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cap_std::ambient_authority;

    fn names(dir: &std::path::Path) -> Vec<String> {
        let mut v: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn publish_creates_only_complete_files_and_never_replaces() -> io::Result<()> {
        for durability in [Durability::Durable, Durability::Fast] {
            let tmp = tempfile::tempdir()?;
            let dir = Arc::new(Dir::open_ambient_dir(tmp.path(), ambient_authority())?);
            let mut publisher = Publisher::new(durability);

            let mut a = Incoming::begin(&dir, "a.txt")?;
            a.write_all(b"alpha")?;
            assert!(!tmp.path().join("a.txt").exists(), "visible before publish");
            let mut done = publisher.commit(1, a);
            done.extend(publisher.flush());
            assert_eq!(done.len(), 1);
            assert!(done[0].1.is_ok());
            assert_eq!(std::fs::read(tmp.path().join("a.txt"))?, b"alpha");

            // An existing destination is never replaced.
            std::fs::write(tmp.path().join("b.txt"), b"editor")?;
            let mut b = Incoming::begin(&dir, "b.txt")?;
            b.write_all(b"incoming")?;
            let mut done = publisher.commit(2, b);
            done.extend(publisher.flush());
            let err = done.pop().unwrap().1.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "{err}");
            assert_eq!(std::fs::read(tmp.path().join("b.txt"))?, b"editor");

            // An abandoned transfer leaves nothing behind.
            let mut c = Incoming::begin(&dir, "c.txt")?;
            c.write_all(b"partial")?;
            drop(c);
            assert_eq!(names(tmp.path()), ["a.txt", "b.txt"]);
        }
        Ok(())
    }

    #[test]
    fn a_small_budget_bounds_the_files_a_durable_batch_keeps_open() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = Arc::new(Dir::open_ambient_dir(tmp.path(), ambient_authority())?);
        let mut publisher = Publisher::with_max_pending(Durability::Durable, 3);
        let mut published = 0;
        for i in 0..7 {
            let mut f = Incoming::begin(&dir, &format!("f{i}"))?;
            f.write_all(b"x")?;
            published += publisher.commit(i, f).len();
            assert!(
                i + 1 - published <= 3,
                "{} files pending",
                i + 1 - published
            );
        }
        published += publisher.flush().len();
        assert_eq!(published, 7);
        assert_eq!(names(tmp.path()).len(), 7);
        Ok(())
    }
}
