//! Whether the process that wrote a `status.json` still runs (platform code).

/// `Some(true)` if a process with this id exists, `Some(false)` if none does, `None` if
/// this platform cannot tell. A reused id reads as alive: the heartbeat age catches that.
pub fn process_alive(pid: u32) -> Option<bool> {
    imp::alive(pid)
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, GetLastError},
        System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION},
    };

    /// `GetExitCodeProcess` reports this while the process runs.
    const STILL_ACTIVE: u32 = 259;

    pub(super) fn alive(pid: u32) -> Option<bool> {
        if pid == 0 {
            return Some(false);
        }
        // SAFETY: OpenProcess takes plain values and returns a handle we own, or null.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            // SAFETY: reads the calling thread's last-error value; no pointers.
            return match unsafe { GetLastError() } {
                ERROR_INVALID_PARAMETER => Some(false),
                ERROR_ACCESS_DENIED => Some(true),
                _ => None,
            };
        }
        let mut code = 0u32;
        // SAFETY: `handle` is a valid process handle opened above with query rights, and
        // `code` is a live u32 the call writes to.
        let ok = unsafe { GetExitCodeProcess(handle, &mut code) };
        // SAFETY: `handle` was returned by OpenProcess and is closed exactly once.
        unsafe { CloseHandle(handle) };
        (ok != 0).then_some(code == STILL_ACTIVE)
    }
}

#[cfg(target_os = "linux")]
mod imp {
    pub(super) fn alive(pid: u32) -> Option<bool> {
        if !std::path::Path::new("/proc/self").exists() {
            return None;
        }
        Some(pid != 0 && std::path::Path::new(&format!("/proc/{pid}")).exists())
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    pub(super) fn alive(_pid: u32) -> Option<bool> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_process_is_alive_and_a_finished_one_is_not() {
        if process_alive(std::process::id()).is_none() {
            return;
        }
        assert_eq!(process_alive(std::process::id()), Some(true));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        // While our handle keeps the exited process object, its id cannot be reused.
        #[cfg(windows)]
        assert_eq!(process_alive(pid), Some(false));
        drop(child);
        let _ = pid;
        assert_eq!(process_alive(0), Some(false));
    }
}
