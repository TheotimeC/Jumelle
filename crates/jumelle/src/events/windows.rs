//! `ReadDirectoryChangesExW` on the root directory, watching the whole subtree.
//!
//! The first read is issued (overlapped) before [`start`] returns: the kernel only starts
//! queueing changes once a read exists, and the caller scans right after starting. One
//! thread then waits for each completion, parses the 1 MiB buffer (SPEC §7.1) and issues
//! the next read; changes that happen in between are queued by the kernel. The Ex variant
//! reports the file attributes of each entry, so a directory event can be told from a
//! file event. A zero-length completion means the buffer overflowed: everything is dirty.
//! Dropping the source cancels the pending read.
//!
//! This watches the folder by name, not through the capability handle used for reads and
//! writes. That is fine for hints: they only choose where to scan next, and the scan goes
//! through the checked [`Tree`](crate::tree::Tree).

use super::*;
use crate::{
    scan::MAX_PATH,
    scope::{Batch, Change},
    tempo::Mark,
};
use jumelle_path::{PathError, TreePath};
use std::{
    collections::HashMap,
    ffi::c_void,
    mem::offset_of,
    os::windows::ffi::OsStrExt,
    sync::atomic::{AtomicBool, Ordering},
    thread::JoinHandle,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_NOTIFY_ENUM_DIR, GetLastError, HANDLE, INVALID_HANDLE_VALUE},
    Storage::FileSystem::{
        CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_MODIFIED, FILE_ACTION_REMOVED,
        FILE_ACTION_RENAMED_NEW_NAME, FILE_ACTION_RENAMED_OLD_NAME, FILE_ATTRIBUTE_DIRECTORY,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED, FILE_LIST_DIRECTORY,
        FILE_NOTIFY_CHANGE_CREATION, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
        FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE, FILE_NOTIFY_EXTENDED_INFORMATION,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        ReadDirectoryChangesExW, ReadDirectoryNotifyExtendedInformation,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::CreateEventW,
    },
};

const BUFFER: usize = 1 << 20;
const FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
    | FILE_NOTIFY_CHANGE_DIR_NAME
    | FILE_NOTIFY_CHANGE_SIZE
    | FILE_NOTIFY_CHANGE_LAST_WRITE
    | FILE_NOTIFY_CHANGE_CREATION;

#[derive(Clone, Copy)]
struct Handle(HANDLE);
// SAFETY: a kernel handle may be used from any thread; each is closed once, by `Source`,
// after the thread using it has finished.
unsafe impl Send for Handle {}

pub struct Source {
    directory: Handle,
    event: Handle,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

/// The state of the read in flight. It must not move while the kernel may write to it, so
/// it lives in a `Box` that is handed to the watching thread.
struct Read {
    directory: Handle,
    overlapped: OVERLAPPED,
    buffer: Vec<u64>,
}

// SAFETY: the raw pointers inside OVERLAPPED are only the event handle (see `Handle`).
unsafe impl Send for Read {}

impl Read {
    fn issue(&mut self, event: Handle) -> io::Result<()> {
        // SAFETY: OVERLAPPED is plain data for which all-zero is the documented initial
        // state.
        self.overlapped = unsafe { std::mem::zeroed() };
        self.overlapped.hEvent = event.0;
        // SAFETY: the buffer and the OVERLAPPED are heap data owned by `self`, which
        // outlives the read (the watching thread owns it until the read completed or was
        // cancelled); the handle is open (it is closed after that thread was joined).
        let ok = unsafe {
            ReadDirectoryChangesExW(
                self.directory.0,
                self.buffer.as_mut_ptr().cast::<c_void>(),
                BUFFER as u32,
                1,
                FILTER,
                std::ptr::null_mut(),
                &mut self.overlapped,
                None,
                ReadDirectoryNotifyExtendedInformation,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

pub fn start(
    root: &Path,
    _dir: &Arc<Dir>,
    ignore: Option<Gitignore>,
    dirty: Arc<Dirty>,
) -> io::Result<Source> {
    let mut wide: Vec<u16> = if root.starts_with(r"\\") {
        root.as_os_str().encode_wide().collect()
    } else {
        // `\\?\` lifts the 260 character limit.
        std::ffi::OsStr::new(r"\\?\")
            .encode_wide()
            .chain(root.as_os_str().encode_wide())
            .collect()
    };
    wide.push(0);
    // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call; the other
    // arguments are plain values or null, as documented for CreateFileW.
    let directory = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            std::ptr::null_mut(),
        )
    };
    if directory == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let directory = Handle(directory);
    // SAFETY: a manual-reset, initially non-signalled, unnamed event.
    let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if event.is_null() {
        let error = io::Error::last_os_error();
        // SAFETY: opened above, not shared yet.
        unsafe { CloseHandle(directory.0) };
        return Err(error);
    }
    let event = Handle(event);
    let close = |error: io::Error| {
        // SAFETY: both handles were opened here and no thread uses them.
        unsafe {
            CloseHandle(directory.0);
            CloseHandle(event.0);
        }
        error
    };
    let mut read = Box::new(Read {
        directory,
        // SAFETY: OVERLAPPED is a plain C struct of integers, pointers and a handle, for
        // which all-zero bytes are the documented initial state.
        overlapped: unsafe { std::mem::zeroed() },
        buffer: vec![0u64; BUFFER / 8],
    });
    // Armed before returning: from here on every change is queued for the thread below.
    read.issue(event).map_err(close)?;
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::Builder::new()
        .name("jumelle-watch".into())
        .spawn(move || {
            let mut read = read;
            run(&mut read, event, &flag, ignore, &dirty)
        });
    match thread {
        Ok(thread) => Ok(Source {
            directory,
            event,
            stop,
            thread: Some(thread),
        }),
        Err(e) => {
            // The closure moved `read`; its read is cancelled by closing the handle.
            Err(close(e))
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let Some(thread) = self.thread.take() else {
            return;
        };
        for _ in 0..400 {
            // SAFETY: the handle is still open (closed below, after the thread ends).
            unsafe { CancelIoEx(self.directory.0, std::ptr::null()) };
            if thread.is_finished() {
                let _ = thread.join();
                // SAFETY: the only user of the handles has finished.
                unsafe {
                    CloseHandle(self.directory.0);
                    CloseHandle(self.event.0);
                }
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // The thread is stuck: leak it and the handles rather than close handles that
        // are in use.
    }
}

fn run(
    read: &mut Read,
    event: Handle,
    stop: &AtomicBool,
    ignore: Option<Gitignore>,
    dirty: &Dirty,
) {
    let mut own = Own::default();
    loop {
        let mut returned = 0u32;
        // SAFETY: waits for the read issued on this handle with this OVERLAPPED.
        let ok =
            unsafe { GetOverlappedResult(read.directory.0, &read.overlapped, &mut returned, 1) };
        if stop.load(Ordering::Acquire) {
            return;
        }
        if ok == 0 {
            // SAFETY: reads the calling thread's last error.
            if unsafe { GetLastError() } != ERROR_NOTIFY_ENUM_DIR {
                // The folder was deleted or renamed, or the handle is broken.
                dirty.everything();
                dirty.unreliable();
                return;
            }
            dirty.everything();
        } else if returned == 0 {
            // The buffer overflowed and the entries were lost.
            dirty.everything();
        } else {
            // SAFETY: the kernel wrote `returned` bytes at the start of the buffer.
            let bytes = unsafe {
                std::slice::from_raw_parts(
                    read.buffer.as_ptr().cast::<u8>(),
                    (returned as usize).min(BUFFER),
                )
            };
            match parse(bytes, ignore.as_ref(), &mut own) {
                None => dirty.everything(),
                Some(batch) => dirty.add(batch),
            }
        }
        if read.issue(event).is_err() {
            dirty.everything();
            dirty.unreliable();
            return;
        }
    }
}

/// Jumelle's own publications among the events, told by the temporary name a file is
/// renamed from. They still are hints, but not urgent ones ([`Mark::Echo`]).
#[derive(Default)]
struct Own {
    /// The latest old name of a rename: Jumelle's (or in its folders), or not.
    from_protected: bool,
    /// Files published, with the modification time they had: an event that shows the same
    /// is about the publication, not a later write (its size may be reported late).
    published: HashMap<String, i64>,
}

/// Publications remembered at once.
const MAX_OWN: usize = 4096;

/// Files from this size on may be written for a while, with pauses.
const LARGE: i64 = 1 << 20;

fn protected(path: &str) -> bool {
    matches!(
        TreePath::parse(path.as_bytes(), MAX_PATH),
        Err(PathError::Protected)
    )
}

impl Own {
    /// When to act on an event about a file. Windows does not tell when a writer closes
    /// a file: an empty one was just created or truncated, and is about to be written; a
    /// large one may be written in pieces.
    fn mark(&mut self, action: u32, path: &str, size: i64, modified: i64) -> Mark {
        match action {
            FILE_ACTION_RENAMED_OLD_NAME => {
                self.from_protected = protected(path);
                self.published.remove(path);
                // The new name says more, unless it is in one of Jumelle's stores.
                Mark::Echo
            }
            FILE_ACTION_RENAMED_NEW_NAME if self.from_protected => {
                if self.published.len() >= MAX_OWN {
                    self.published.clear();
                }
                self.published.insert(path.to_owned(), modified);
                Mark::Echo
            }
            FILE_ACTION_RENAMED_NEW_NAME => Mark::Done,
            FILE_ACTION_REMOVED => {
                self.published.remove(path);
                Mark::Deleted
            }
            _ if self.published.get(path) == Some(&modified) => Mark::Echo,
            _ => {
                self.published.remove(path);
                match size {
                    1..LARGE => Mark::Done,
                    _ => Mark::Open,
                }
            }
        }
    }
}

/// Decodes a buffer of `FILE_NOTIFY_EXTENDED_INFORMATION` records into hints. `None` if
/// the buffer does not make sense (treated as "something was lost").
fn parse(bytes: &[u8], ignore: Option<&Gitignore>, own: &mut Own) -> Option<Batch> {
    const NAME: usize = offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileName);
    let u32_at = |rec: &[u8], at: usize| -> Option<u32> {
        Some(u32::from_le_bytes(rec.get(at..at + 4)?.try_into().ok()?))
    };
    let i64_at = |rec: &[u8], at: usize| -> Option<i64> {
        Some(i64::from_le_bytes(rec.get(at..at + 8)?.try_into().ok()?))
    };
    let mut batch = Batch::default();
    let mut offset = 0usize;
    loop {
        let rec = bytes.get(offset..)?;
        let next = u32_at(
            rec,
            offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, NextEntryOffset),
        )?;
        let action = u32_at(rec, offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, Action))?;
        let attributes = u32_at(
            rec,
            offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileAttributes),
        )?;
        let name_len = u32_at(
            rec,
            offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileNameLength),
        )? as usize;
        let size = i64_at(rec, offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, FileSize))?;
        let modified = i64_at(
            rec,
            offset_of!(FILE_NOTIFY_EXTENDED_INFORMATION, LastModificationTime),
        )?;
        let raw = rec.get(NAME..NAME.checked_add(name_len)?)?;
        let units: Vec<u16> = raw
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        let path = String::from_utf16_lossy(&units).replace('\\', "/");
        let dir = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
        let change = match action {
            FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME if dir => Some(Change::NewDir),
            FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => Some(Change::File),
            // Content changes of a directory are reported by its entries.
            FILE_ACTION_MODIFIED if dir => None,
            FILE_ACTION_MODIFIED => Some(Change::File),
            FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME if dir || attributes == 0 => {
                Some(Change::Gone)
            }
            FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => Some(Change::File),
            _ => Some(Change::Gone),
        };
        let mark = match action {
            _ if !dir => own.mark(action, &path, size, modified),
            FILE_ACTION_REMOVED => Mark::Deleted,
            _ => Mark::Done,
        };
        if let Some(change) = change {
            batch.event(ignore, &path, change, mark);
        }
        if next == 0 {
            return Some(batch);
        }
        offset = offset.checked_add(next as usize)?;
    }
}
