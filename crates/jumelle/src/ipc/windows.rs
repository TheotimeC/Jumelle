//! The named pipe of the daemon IPC (platform code; the only `unsafe` of `ipc`).
//!
//! Handles are opened for overlapped I/O so that every read and write can wait with a
//! deadline (and server reads also on the shutdown event), then cancel: a stuck client
//! never pins a thread. Each operation's `OVERLAPPED` and buffer live on the caller's
//! stack until the operation completed or was cancelled *and* waited for.

use super::{Error, Identity, conn::Stream};
use std::{
    io::{self, Read, Write},
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    ptr::{null, null_mut},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_INSUFFICIENT_BUFFER,
        ERROR_IO_PENDING, ERROR_NO_DATA, ERROR_OPERATION_ABORTED, ERROR_PATH_NOT_FOUND,
        ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, ERROR_SEM_TIMEOUT,
        GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
        WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Security::{
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        },
        DACL_SECURITY_INFORMATION, GetSecurityDescriptorOwner, GetSidSubAuthority,
        GetSidSubAuthorityCount, GetTokenInformation, LABEL_SECURITY_INFORMATION,
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        TOKEN_INFORMATION_CLASS, TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER,
        TokenIntegrityLevel, TokenUser,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, OPEN_EXISTING,
        PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
            GetNamedPipeServerProcessId, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
        },
        Threading::{
            CreateEventW, GetCurrentProcess, INFINITE, OpenProcess, OpenProcessToken,
            PROCESS_QUERY_LIMITED_INFORMATION, SetEvent, WaitForMultipleObjects,
        },
    },
};

/// Consecutive failures (connections that failed other than by a client leaving at once,
/// replacement instances that could not be created) after which one `accept` gives up.
const MAX_ACCEPT_FAILURES: u32 = 64;

/// The pause after the `failures`-th consecutive failure to set up a replacement
/// instance: 10 ms doubling up to 1 s, cut short by a shutdown.
fn backoff(failures: u32, shutdown: &Signal) {
    let ms = 10u64 << failures.saturating_sub(1).min(7);
    let end = Instant::now() + std::time::Duration::from_millis(ms.min(1000));
    while Instant::now() < end && !shutdown.is_set() {
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

/// Pipe buffer sizes, each way. Hellos and most replies fit, so a write rarely waits.
const BUFFER: u32 = 64 << 10;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn os_error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

/// Takes ownership of a handle a Win32 call just returned, or of its last error.
fn own(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `handle` is a valid handle just returned to us, owned by nobody else; the
    // OwnedHandle closes it exactly once.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn raw(h: &OwnedHandle) -> HANDLE {
    h.as_raw_handle()
}

/// A memory block from `LocalAlloc` (security descriptors, SDDL and SID strings), freed
/// on drop.
struct Local(*mut core::ffi::c_void);

// SAFETY: the block is plain memory owned by this value alone; LocalFree may be called
// from any thread.
unsafe impl Send for Local {}
// SAFETY: shared references only read the pointer value, never the block.
unsafe impl Sync for Local {}

impl Drop for Local {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer came from a Win32 call that allocates with LocalAlloc,
            // and is freed exactly once.
            unsafe { LocalFree(self.0) };
        }
    }
}

/// Reads a NUL-terminated UTF-16 string.
///
/// # Safety
/// `p` must point to a NUL-terminated UTF-16 string that stays valid during the call.
unsafe fn read_wide(p: *const u16) -> String {
    let mut len = 0;
    // SAFETY: the caller guarantees a terminator, so every index up to it is in bounds.
    while unsafe { *p.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` elements from `p` were just read.
    String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(p, len) })
}

/// A manual-reset event plus a flag, set once: the server's shutdown signal.
pub(crate) struct Signal {
    event: OwnedHandle,
    set: AtomicBool,
}

impl Signal {
    pub fn new() -> io::Result<Self> {
        // SAFETY: no security attributes, no name; returns an event we own, or null.
        let event = own(unsafe { CreateEventW(null(), 1, 0, null()) })?;
        Ok(Self {
            event,
            set: AtomicBool::new(false),
        })
    }

    pub fn set(&self) {
        self.set.store(true, Ordering::SeqCst);
        // SAFETY: `event` is a valid event handle owned by self.
        unsafe { SetEvent(raw(&self.event)) };
    }

    pub fn is_set(&self) -> bool {
        self.set.load(Ordering::SeqCst)
    }
}

fn new_event() -> io::Result<OwnedHandle> {
    // SAFETY: as in Signal::new; manual reset, as overlapped I/O requires.
    own(unsafe { CreateEventW(null(), 1, 0, null()) })
}

/// Milliseconds to wait until `deadline`, for WaitForMultipleObjects.
fn wait_ms(deadline: Option<Instant>) -> u32 {
    match deadline {
        None => INFINITE,
        Some(d) => d
            .saturating_duration_since(Instant::now())
            .as_millis()
            .min(u128::from(INFINITE - 1)) as u32,
    }
}

/// Why a wait ended without the operation completing.
enum Interrupted {
    Deadline,
    Shutdown,
}

/// Collects the result of an overlapped operation on `handle` started with `ov`:
/// `started` is what the starting call returned. If it is pending, waits as [`wait`] does.
fn finish(
    handle: HANDLE,
    ov: &mut OVERLAPPED,
    started: i32,
    deadline: Option<Instant>,
    shutdown: Option<&Signal>,
) -> io::Result<u32> {
    if started == 0 {
        // SAFETY: reads the calling thread's last error; no pointers.
        let err = unsafe { GetLastError() };
        if err != ERROR_IO_PENDING {
            return Err(os_error(err));
        }
        return wait(handle, ov, deadline, shutdown);
    }
    collect(handle, ov)
}

/// Waits for the pending overlapped operation on `handle` to complete, until `deadline` or
/// until `shutdown` is set. If either comes first, cancels the operation and waits for it
/// to finish, so that `ov` and its buffer are no longer in use when this returns.
fn wait(
    handle: HANDLE,
    ov: &mut OVERLAPPED,
    deadline: Option<Instant>,
    shutdown: Option<&Signal>,
) -> io::Result<u32> {
    let mut handles = [ov.hEvent, null_mut()];
    let mut count = 1;
    if let Some(s) = shutdown {
        handles[1] = raw(&s.event);
        count = 2;
    }
    // SAFETY: `handles` holds `count` valid event handles that outlive the call.
    let woke = unsafe { WaitForMultipleObjects(count, handles.as_ptr(), 0, wait_ms(deadline)) };
    if woke == WAIT_OBJECT_0 {
        return collect(handle, ov);
    }
    let cause = match woke {
        WAIT_TIMEOUT => Interrupted::Deadline,
        w if w == WAIT_OBJECT_0 + 1 => Interrupted::Shutdown,
        _ => return Err(cancel(handle, ov, io::Error::last_os_error())),
    };
    let mut got = 0u32;
    // SAFETY: `ov` is the OVERLAPPED of the operation started on `handle`, still alive.
    // Then wait (bWait = TRUE) until the cancelled operation finished, so the kernel no
    // longer writes to `ov` or the buffer.
    let done = unsafe {
        CancelIoEx(handle, ov);
        GetOverlappedResult(handle, ov, &mut got, 1)
    };
    if done != 0 {
        // It completed before the cancellation took effect.
        return Ok(got);
    }
    // SAFETY: reads the calling thread's last error; no pointers.
    let err = unsafe { GetLastError() };
    if err != ERROR_OPERATION_ABORTED {
        return Err(os_error(err));
    }
    Err(match cause {
        Interrupted::Deadline => io::ErrorKind::TimedOut.into(),
        Interrupted::Shutdown => io::Error::new(
            io::ErrorKind::ConnectionAborted,
            "the jumelle daemon is shutting down",
        ),
    })
}

/// The result of a completed overlapped operation.
fn collect(handle: HANDLE, ov: &mut OVERLAPPED) -> io::Result<u32> {
    let mut got = 0u32;
    // SAFETY: the operation on `handle` with `ov` completed (synchronously or its event
    // fired); bWait = FALSE only collects the result.
    if unsafe { GetOverlappedResult(handle, ov, &mut got, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(got)
}

/// Cancels the operation after a failed wait and waits for it, returning `error`.
fn cancel(handle: HANDLE, ov: &mut OVERLAPPED, error: io::Error) -> io::Error {
    let mut got = 0;
    // SAFETY: as in `finish`: cancel, then wait until the kernel released `ov`.
    unsafe {
        CancelIoEx(handle, ov);
        GetOverlappedResult(handle, ov, &mut got, 1);
    }
    error
}

fn overlapped(event: &OwnedHandle) -> OVERLAPPED {
    OVERLAPPED {
        hEvent: raw(event),
        ..Default::default()
    }
}

/// One connected end of the pipe, client or server.
pub(crate) struct Pipe {
    handle: OwnedHandle,
    event: OwnedHandle,
    /// Server side: reads end when the server shuts down.
    shutdown: Option<Arc<Signal>>,
    deadline: Option<Instant>,
}

impl Pipe {
    fn new(handle: OwnedHandle, shutdown: Option<Arc<Signal>>) -> io::Result<Self> {
        Ok(Self {
            handle,
            event: new_event()?,
            shutdown,
            deadline: None,
        })
    }

    fn past_deadline(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }
}

impl Read for Pipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.past_deadline() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let shutdown = self.shutdown.as_deref();
        if shutdown.is_some_and(Signal::is_set) {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = overlapped(&self.event);
        let h = raw(&self.handle);
        // SAFETY: `h` is open for overlapped I/O; `buf` (len bytes) and `ov` outlive the
        // operation, because `finish` returns only once it completed or was cancelled and
        // waited for.
        let started = unsafe { ReadFile(h, buf.as_mut_ptr(), len, null_mut(), &mut ov) };
        match finish(h, &mut ov, started, self.deadline, shutdown) {
            Ok(n) => Ok(n as usize),
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(c) if c == ERROR_BROKEN_PIPE as i32 || c == ERROR_PIPE_NOT_CONNECTED as i32
                ) =>
            {
                Ok(0)
            }
            Err(e) => Err(e),
        }
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.past_deadline() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        let len = buf.len().min(u32::MAX as usize) as u32;
        let mut ov = overlapped(&self.event);
        let h = raw(&self.handle);
        // SAFETY: as in `read`: `buf` and `ov` outlive the operation.
        let started = unsafe { WriteFile(h, buf.as_ptr(), len, null_mut(), &mut ov) };
        // Writes do not end on shutdown: a reply in flight still reaches its client.
        match finish(h, &mut ov, started, self.deadline, None) {
            Ok(0) => Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => Ok(n as usize),
            Err(e) if e.raw_os_error() == Some(ERROR_NO_DATA as i32) => {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            Err(e) => Err(e),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Stream for Pipe {
    fn set_deadline(&mut self, deadline: Option<Instant>) {
        self.deadline = deadline;
    }
}

/// The security descriptor of every instance: owner and only trustee the current user,
/// no inheritance, a mandatory label at the daemon's level (medium; high when elevated)
/// denying lower-integrity processes read and write access.
pub(crate) fn sddl(own: &Identity) -> String {
    let label = if own.integrity >= super::INTEGRITY_HIGH {
        "HI"
    } else {
        "ME"
    };
    let sid = &own.user_sid;
    format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NWNR;;;{label})")
}

fn security_descriptor(own: &Identity) -> io::Result<Local> {
    let text = wide(&sddl(own));
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `text` is NUL-terminated; on success `sd` receives a LocalAlloc block that
    // `Local` frees.
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Local(sd))
}

/// The server's listening side: always exactly one instance waiting for a client.
pub(crate) struct Listener {
    name: Vec<u16>,
    sd: Local,
    instances: u32,
    next: OwnedHandle,
    event: OwnedHandle,
}

fn create_instance(
    name: &[u16],
    sd: &Local,
    instances: u32,
    first: bool,
) -> io::Result<OwnedHandle> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: 0,
    };
    let mut open = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first {
        open |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // SAFETY: `name` is NUL-terminated; `sa` and the descriptor it points to are alive for
    // the call. Returns a handle we own, or INVALID_HANDLE_VALUE.
    own(unsafe { CreateNamedPipeW(name.as_ptr(), open, mode, instances, BUFFER, BUFFER, 0, &sa) })
}

impl Listener {
    pub fn bind(name: &str, own: &Identity, instances: u32) -> Result<Listener, Error> {
        let wname = wide(name);
        let sd = security_descriptor(own)?;
        let next = create_instance(&wname, &sd, instances, true).map_err(|e| {
            match e.raw_os_error() {
                // FILE_FLAG_FIRST_PIPE_INSTANCE: an instance of this name exists already.
                Some(c) if c == ERROR_ACCESS_DENIED as i32 || c == ERROR_PIPE_BUSY as i32 => {
                    Error::AddrInUse {
                        endpoint: name.to_owned(),
                    }
                }
                _ => Error::Io(e),
            }
        })?;
        Ok(Listener {
            name: wname,
            sd,
            instances,
            next,
            event: new_event()?,
        })
    }

    /// Waits for a client on the listening instance; returns it once a new listening
    /// instance replaced it, so the name never lacks one. `None` once `shutdown` is set.
    ///
    /// When the replacement instance cannot be created (the instance limit is reached,
    /// resources run short), the client is disconnected and the same instance listens
    /// again after a pause: `report` hears of each such failure. Only after
    /// [`MAX_ACCEPT_FAILURES`] consecutive failures does `accept` give up.
    pub fn accept(
        &mut self,
        shutdown: &Arc<Signal>,
        report: &mut dyn FnMut(&io::Error),
    ) -> Result<Option<Pipe>, Error> {
        let mut failures = 0;
        loop {
            if shutdown.is_set() {
                return Ok(None);
            }
            let h = raw(&self.next);
            let mut ov = overlapped(&self.event);
            // SAFETY: `h` is a pipe instance opened for overlapped I/O; `ov` outlives the
            // operation (`finish` waits for completion or cancellation).
            let started = unsafe { ConnectNamedPipe(h, &mut ov) };
            let connected = if started != 0 {
                Ok(0)
            } else {
                // SAFETY: reads the calling thread's last error; no pointers.
                match unsafe { GetLastError() } {
                    ERROR_PIPE_CONNECTED => Ok(0),
                    ERROR_IO_PENDING => wait(h, &mut ov, None, Some(shutdown)),
                    err => Err(os_error(err)),
                }
            };
            match connected {
                Ok(_) => {}
                Err(_) if shutdown.is_set() => return Ok(None),
                Err(e) => {
                    // A client that connected and left already (`ERROR_NO_DATA`) is
                    // ordinary; any other failure counts, so a broken pipe does not spin.
                    if e.raw_os_error() != Some(ERROR_NO_DATA as i32) {
                        failures += 1;
                        if failures > MAX_ACCEPT_FAILURES {
                            return Err(Error::Io(e));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    // SAFETY: `h` is a valid server pipe handle with no operation pending.
                    unsafe { DisconnectNamedPipe(h) };
                    continue;
                }
            }
            let fresh = match create_instance(&self.name, &self.sd, self.instances, false) {
                Ok(fresh) => fresh,
                Err(e) => {
                    // Keep serving with the instance we have: turn this client away and
                    // listen on it again, after a pause that grows with the failures.
                    // SAFETY: `h` is a valid server pipe handle with no operation pending.
                    unsafe { DisconnectNamedPipe(h) };
                    failures += 1;
                    report(&e);
                    if failures > MAX_ACCEPT_FAILURES {
                        return Err(Error::Io(e));
                    }
                    backoff(failures, shutdown);
                    continue;
                }
            };
            let conn = std::mem::replace(&mut self.next, fresh);
            match Pipe::new(conn, Some(shutdown.clone())) {
                Ok(pipe) => return Ok(Some(pipe)),
                // The connected instance is closed with `conn`; `next` listens already.
                Err(e) => {
                    failures += 1;
                    report(&e);
                    if failures > MAX_ACCEPT_FAILURES {
                        return Err(Error::Io(e));
                    }
                    backoff(failures, shutdown);
                }
            }
        }
    }

    /// The listening instance's security descriptor as SDDL (owner, DACL, label).
    #[cfg(test)]
    pub fn read_sddl(&self) -> io::Result<String> {
        read_sddl(raw(&self.next))
    }
}

/// Reads a handle's owner, DACL and label back from the kernel, as SDDL.
fn read_sddl(handle: HANDLE) -> io::Result<String> {
    let what = OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;
    let mut sd: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `handle` is a valid kernel object handle with READ_CONTROL; the descriptor
    // is a LocalAlloc block freed by `Local`.
    let err = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            what,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut sd,
        )
    };
    if err != 0 {
        return Err(os_error(err));
    }
    descriptor_text(&Local(sd))
}

/// A descriptor's owner, DACL and label as SDDL, the owner always as a full SID. Windows
/// writes well-known accounts there as aliases (`LA` for the built-in Administrator), which
/// cannot be compared with the SID of a token.
fn descriptor_text(sd: &Local) -> io::Result<String> {
    let (mut owner, mut defaulted) = (null_mut(), 0);
    // SAFETY: `sd.0` is a valid descriptor; `owner` receives a pointer into it, or null.
    if unsafe { GetSecurityDescriptorOwner(sd.0, &mut owner, &mut defaulted) } == 0 {
        return Err(io::Error::last_os_error());
    }
    if owner.is_null() {
        return Err(io::Error::other("the descriptor has no owner"));
    }
    let mut sid = null_mut();
    // SAFETY: `owner` is a SID inside `sd`, alive here; `sid` receives a LocalAlloc string.
    if unsafe { ConvertSidToStringSidW(owner, &mut sid) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let sid = Local(sid.cast());
    let what = DACL_SECURITY_INFORMATION | LABEL_SECURITY_INFORMATION;
    let mut text = null_mut();
    // SAFETY: `sd.0` is a valid descriptor; `text` receives a LocalAlloc string.
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd.0,
            SDDL_REVISION_1,
            what,
            &mut text,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let text = Local(text.cast());
    // SAFETY: NUL-terminated strings returned by the calls above, alive in `sid` and `text`.
    let (sid, rest) = unsafe { (read_wide(sid.0.cast()), read_wide(text.0.cast())) };
    Ok(format!("O:{sid}{rest}"))
}

/// The security descriptor of the pipe a client end is connected to, as SDDL (the client
/// opened it with GENERIC_READ, which includes READ_CONTROL).
pub(crate) fn pipe_identity(pipe: &Pipe) -> io::Result<String> {
    read_sddl(raw(&pipe.handle))
}

/// Fetches one token information class into an 8-byte aligned buffer.
fn token_info(token: &OwnedHandle, class: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<u64>> {
    let mut len = 0u32;
    // SAFETY: a size query: null buffer of length 0, `len` receives the size needed.
    let ok = unsafe { GetTokenInformation(raw(token), class, null_mut(), 0, &mut len) };
    // SAFETY: reads the calling thread's last error; no pointers.
    if ok != 0 || unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || len > 64 << 10 {
        return Err(io::Error::other("unexpected token information size"));
    }
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds at least `len` writable bytes, 8-byte aligned.
    let ok =
        unsafe { GetTokenInformation(raw(token), class, buf.as_mut_ptr().cast(), len, &mut len) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

fn token_identity(token: &OwnedHandle) -> io::Result<Identity> {
    let user = token_info(token, TokenUser)?;
    // SAFETY: GetTokenInformation(TokenUser) filled `user` with a TOKEN_USER whose SID
    // points inside the same buffer, alive for this block.
    let user_sid = unsafe {
        let tu = &*(user.as_ptr().cast::<TOKEN_USER>());
        let mut text = null_mut();
        if ConvertSidToStringSidW(tu.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let text = Local(text.cast());
        read_wide(text.0.cast())
    };
    let label = token_info(token, TokenIntegrityLevel)?;
    // SAFETY: as above, a TOKEN_MANDATORY_LABEL whose SID lies in `label`; a label SID has
    // at least one sub-authority, checked before indexing.
    let integrity = unsafe {
        let tml = &*(label.as_ptr().cast::<TOKEN_MANDATORY_LABEL>());
        let sid = tml.Label.Sid;
        let count = *GetSidSubAuthorityCount(sid);
        if count == 0 {
            return Err(io::Error::other(
                "the token's label SID has no sub-authority",
            ));
        }
        *GetSidSubAuthority(sid, u32::from(count) - 1)
    };
    Ok(Identity {
        user_sid,
        integrity,
    })
}

/// The identity of this process.
pub(crate) fn own_identity() -> Result<Identity, Error> {
    let mut token = null_mut();
    // SAFETY: the pseudo-handle of this process needs no closing; `token` receives a token
    // handle we own.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(Error::Io(io::Error::last_os_error()));
    }
    let token = own(token)?;
    Ok(token_identity(&token)?)
}

/// The identity of another process, from its token. Fails (closed) when this user may not
/// query it, which is the case for other users' processes.
fn process_identity(pid: u32) -> io::Result<Identity> {
    // SAFETY: plain values in; returns a process handle we own, or null.
    let process = own(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?;
    let mut token = null_mut();
    // SAFETY: `process` is valid with query rights; `token` receives a handle we own.
    if unsafe { OpenProcessToken(raw(&process), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let token = own(token)?;
    token_identity(&token)
}

/// The process at the other end of a server instance, as the kernel recorded it.
pub(crate) fn client_identity(pipe: &Pipe) -> Result<(u32, Identity), (u32, io::Error)> {
    let mut pid = 0u32;
    // SAFETY: `pipe.handle` is a connected server instance; `pid` is a live u32.
    if unsafe { GetNamedPipeClientProcessId(raw(&pipe.handle), &mut pid) } == 0 {
        return Err((0, io::Error::last_os_error()));
    }
    process_identity(pid)
        .map(|i| (pid, i))
        .map_err(|e| (pid, e))
}

/// Opens the pipe as a client, waiting while all instances are busy until `deadline`, and
/// reads the identity of the process serving it. Sends nothing.
pub(crate) fn connect(
    name: &str,
    deadline: Option<Instant>,
) -> Result<(Pipe, u32, Identity), Error> {
    let wname = wide(name);
    let handle = loop {
        // SAFETY: `wname` is NUL-terminated; no security attributes or template. The
        // identification level keeps the server from impersonating this user.
        let h = unsafe {
            CreateFileW(
                wname.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                null_mut(),
            )
        };
        if h != INVALID_HANDLE_VALUE {
            break own(h)?;
        }
        // SAFETY: reads the calling thread's last error; no pointers.
        match unsafe { GetLastError() } {
            ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => {
                return Err(Error::NoDaemon {
                    endpoint: name.to_owned(),
                });
            }
            ERROR_PIPE_BUSY => {
                let ms = wait_ms(deadline);
                if ms == 0 {
                    return Err(Error::Busy);
                }
                // SAFETY: `wname` is NUL-terminated.
                if unsafe { WaitNamedPipeW(wname.as_ptr(), ms.min(INFINITE - 1)) } == 0
                    // SAFETY: reads the calling thread's last error; no pointers.
                    && unsafe { GetLastError() } != ERROR_SEM_TIMEOUT
                {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            ERROR_ACCESS_DENIED => {
                return Err(Error::Refused(format!(
                    "access to {name} is denied: the daemon runs elevated (it serves \
                     elevated commands only), or another program holds the name"
                )));
            }
            err => return Err(Error::Io(os_error(err))),
        }
    };
    let mut pid = 0u32;
    // SAFETY: `handle` is a connected client end; `pid` is a live u32.
    if unsafe { GetNamedPipeServerProcessId(raw(&handle), &mut pid) } == 0 {
        return Err(Error::Refused(format!(
            "cannot tell which process serves {name}: {}",
            io::Error::last_os_error()
        )));
    }
    let identity = process_identity(pid).map_err(|e| {
        Error::Refused(format!(
            "cannot verify the process serving {name} (pid {pid}): {e}"
        ))
    })?;
    Ok((Pipe::new(handle, None)?, pid, identity))
}

/// Clears the inherit flag of this process's standard handles (see
/// [`super::keep_std_handles`]). A handle that is not a real one (no console, closed) is
/// skipped.
pub(crate) fn keep_std_handles() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
    let handles = [
        io::stdin().as_raw_handle(),
        io::stdout().as_raw_handle(),
        io::stderr().as_raw_handle(),
    ];
    for handle in handles {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            continue;
        }
        // SAFETY: `handle` is one of this process's standard handles, owned by the
        // process for its lifetime; changing its inherit flag touches no memory and
        // leaves the handle valid for this process.
        // A failure means a pseudo handle (a console's): nothing to keep from children.
        unsafe { SetHandleInformation(handle as HANDLE, HANDLE_FLAG_INHERIT, 0) };
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// What `pipe_identity` would read from a pipe with this descriptor.
    pub(crate) fn read_back(sddl_text: &str) -> io::Result<String> {
        descriptor_text(&parse(sddl_text)?)
    }

    fn parse(sddl_text: &str) -> io::Result<Local> {
        let text = wide(sddl_text);
        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: as in `security_descriptor`.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Local(sd))
    }

    /// Creates a bare pipe instance with any SDDL (a squatter, a foreign server).
    pub(crate) fn raw_instance(
        name: &str,
        sddl_text: &str,
        first: bool,
    ) -> io::Result<OwnedHandle> {
        create_instance(&wide(name), &parse(sddl_text)?, 4, first)
    }

    /// Waits for a client on a bare instance and wraps it.
    pub(crate) fn accept_raw(handle: OwnedHandle) -> io::Result<Pipe> {
        let event = new_event()?;
        let mut ov = overlapped(&event);
        let h = raw(&handle);
        // SAFETY: as in `Listener::accept`.
        let started = unsafe { ConnectNamedPipe(h, &mut ov) };
        if started == 0 {
            // SAFETY: reads the calling thread's last error; no pointers.
            match unsafe { GetLastError() } {
                // Connected (and perhaps gone already: reads see the end).
                ERROR_PIPE_CONNECTED | ERROR_NO_DATA => {}
                ERROR_IO_PENDING => {
                    let deadline = Instant::now() + std::time::Duration::from_secs(10);
                    wait(h, &mut ov, Some(deadline), None)?;
                }
                err => return Err(os_error(err)),
            }
        }
        Pipe::new(handle, None)
    }

    /// Tries to open `name` with `access` from a thread impersonating this user's token
    /// lowered to low integrity (as a sandboxed process of the same user would). Returns
    /// the error of the open, or `Ok` if it succeeded. With `lower: false` the same steps
    /// run at the token's own level, as a control.
    pub(crate) fn open_impersonating(name: &str, access: u32, lower: bool) -> io::Result<()> {
        use windows_sys::Win32::{
            Security::{
                Authorization::ConvertStringSidToSidW, DuplicateTokenEx, GetLengthSid,
                RevertToSelf, SID_AND_ATTRIBUTES, SecurityImpersonation, SetTokenInformation,
                TOKEN_ADJUST_DEFAULT, TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TokenImpersonation,
            },
            System::Threading::SetThreadToken,
        };
        /// `SE_GROUP_INTEGRITY`.
        const GROUP_INTEGRITY: u32 = 0x20;
        let name = wide(name);
        // A thread of its own: if reverting failed, the impersonation would end with it.
        std::thread::spawn(move || -> io::Result<()> {
            let mut token = null_mut();
            // SAFETY: pseudo-handle of this process; `token` receives a handle we own.
            if unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_QUERY,
                    &mut token,
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            let token = own(token)?;
            let mut dup = null_mut();
            // SAFETY: `token` has TOKEN_DUPLICATE; `dup` receives a handle we own.
            let ok = unsafe {
                DuplicateTokenEx(
                    raw(&token),
                    TOKEN_IMPERSONATE | TOKEN_QUERY | TOKEN_ADJUST_DEFAULT,
                    null(),
                    SecurityImpersonation,
                    TokenImpersonation,
                    &mut dup,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let dup = own(dup)?;
            if lower {
                let low = wide("S-1-16-4096");
                let mut sid = null_mut();
                // SAFETY: `low` is NUL-terminated; `sid` receives a LocalAlloc block.
                if unsafe { ConvertStringSidToSidW(low.as_ptr(), &mut sid) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                let sid = Local(sid);
                let label = TOKEN_MANDATORY_LABEL {
                    Label: SID_AND_ATTRIBUTES {
                        Sid: sid.0,
                        Attributes: GROUP_INTEGRITY,
                    },
                };
                // SAFETY: `label` and the SID it points to are alive for the call; the
                // length covers the structure and the SID.
                let ok = unsafe {
                    SetTokenInformation(
                        raw(&dup),
                        TokenIntegrityLevel,
                        (&raw const label).cast(),
                        size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(sid.0),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            // SAFETY: null thread pointer = the calling thread; `dup` is an impersonation
            // token with TOKEN_IMPERSONATE.
            if unsafe { SetThreadToken(null(), raw(&dup)) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: as in `connect`.
            let h = unsafe {
                CreateFileW(
                    name.as_ptr(),
                    access,
                    0,
                    null(),
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    null_mut(),
                )
            };
            let opened = own(h).map(drop);
            // SAFETY: ends this thread's impersonation; no pointers.
            if unsafe { RevertToSelf() } == 0 {
                return Err(io::Error::last_os_error());
            }
            opened
        })
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("the impersonating thread panicked")))
    }

    /// Opens a client end without any verification (a hostile client).
    pub(crate) fn open_raw(name: &str) -> io::Result<Pipe> {
        let (pipe, _, _) = connect(
            name,
            Instant::now().checked_add(std::time::Duration::from_secs(5)),
        )
        .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(pipe)
    }
}
