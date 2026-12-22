//! Platform code of the resource limits (ADR 0023): the CPU time of the calling thread,
//! and a lower scheduling priority for it, restored by [`restore`].
//!
//! Every call acts on the calling thread only, never on the process: the daemon hosts
//! sessions with different limits in one process.

use std::{io, time::Duration};

/// What [`lower`] changed, for [`restore`].
#[derive(Debug)]
pub(crate) struct Saved {
    #[cfg(target_os = "linux")]
    nice: Option<i32>,
    #[cfg(target_os = "linux")]
    ioprio: Option<i32>,
}

#[cfg(windows)]
mod imp {
    use super::Saved;
    use std::{io, time::Duration};
    use windows_sys::Win32::{
        Foundation::FILETIME,
        System::Threading::{
            GetCurrentThread, GetThreadTimes, SetThreadInformation, SetThreadPriority,
            THREAD_MODE_BACKGROUND_BEGIN, THREAD_MODE_BACKGROUND_END,
            THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            THREAD_POWER_THROTTLING_STATE, ThreadPowerThrottling,
        },
    };

    pub(super) fn thread_cpu() -> Option<Duration> {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        // SAFETY: GetCurrentThread returns a pseudo-handle valid in this thread, and the
        // four pointers are live FILETIMEs the call writes to.
        let ok = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return None;
        }
        let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
        // FILETIME counts 100 ns units.
        Some(Duration::from_nanos(
            (ticks(kernel) + ticks(user)).saturating_mul(100),
        ))
    }

    /// Background mode: low CPU, I/O and memory priority for this thread, and EcoQoS
    /// (efficiency cores, lower clocks) where Windows offers it.
    pub(super) fn lower() -> io::Result<Saved> {
        // SAFETY: plain values on this thread's pseudo-handle.
        if unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) } == 0 {
            return Err(io::Error::last_os_error());
        }
        power_throttling(true);
        Ok(Saved {})
    }

    pub(super) fn restore(_: Saved) {
        power_throttling(false);
        // SAFETY: plain values on this thread's pseudo-handle. Fails only if the thread
        // was not in background mode, which leaves nothing to restore.
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_END) };
    }

    /// EcoQoS on, or back to "let the system decide" (the state of a thread nobody set).
    /// Best effort: older Windows versions refuse the information class.
    fn power_throttling(on: bool) {
        let mask = if on {
            THREAD_POWER_THROTTLING_EXECUTION_SPEED
        } else {
            0
        };
        let state = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: mask,
            StateMask: mask,
        };
        // SAFETY: `state` is a live THREAD_POWER_THROTTLING_STATE and the size passed is
        // its size; the handle is this thread's pseudo-handle.
        unsafe {
            SetThreadInformation(
                GetCurrentThread(),
                ThreadPowerThrottling,
                (&raw const state).cast(),
                size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
            )
        };
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::Saved;
    use rustix::{
        process::{getpriority_process, setpriority_process},
        thread::gettid,
        time::{ClockId, clock_gettime},
    };
    use std::{io, time::Duration};

    /// `IOPRIO_WHO_PROCESS`: the id is a thread id.
    const WHO_PROCESS: libc::c_int = 1;
    const CLASS_SHIFT: i32 = 13;
    /// `IOPRIO_CLASS_IDLE`: served only when no other I/O waits. Unprivileged since 2.6.25.
    const CLASS_IDLE: i32 = 3;
    /// The nice value of a low-priority thread.
    const NICE: i32 = 10;

    pub(super) fn thread_cpu() -> Option<Duration> {
        let t = clock_gettime(ClockId::ThreadCPUTime);
        Some(Duration::new(
            u64::try_from(t.tv_sec).ok()?,
            u32::try_from(t.tv_nsec).ok()?,
        ))
    }

    fn ioprio_get() -> Option<i32> {
        let tid = gettid().as_raw_nonzero().get();
        // SAFETY: ioprio_get takes two integers and returns an integer; no memory is
        // passed.
        let r = unsafe { libc::syscall(libc::SYS_ioprio_get, WHO_PROCESS, tid) };
        i32::try_from(r).ok().filter(|v| *v >= 0)
    }

    fn ioprio_set(value: i32) -> bool {
        let tid = gettid().as_raw_nonzero().get();
        // SAFETY: ioprio_set takes three integers; no memory is passed.
        unsafe { libc::syscall(libc::SYS_ioprio_set, WHO_PROCESS, tid, value) == 0 }
    }

    /// Nice 10 and the idle I/O class for this thread (Linux applies both per thread).
    pub(super) fn lower() -> io::Result<Saved> {
        let tid = Some(gettid());
        let nice = getpriority_process(tid).ok();
        if nice.is_none_or(|n| n < NICE) {
            setpriority_process(tid, NICE)?;
        }
        let ioprio = ioprio_get();
        let ioprio = ioprio_set(CLASS_IDLE << CLASS_SHIFT)
            .then_some(ioprio)
            .flatten();
        Ok(Saved { nice, ioprio })
    }

    /// The I/O class always comes back; the nice value only where the kernel lets an
    /// unprivileged thread lower it again (`RLIMIT_NICE`). Low-priority workers are
    /// therefore only used on threads that end with them (ADR 0023).
    pub(super) fn restore(saved: Saved) {
        if let Some(value) = saved.ioprio {
            ioprio_set(value);
        }
        if let Some(nice) = saved.nice {
            let _ = setpriority_process(Some(gettid()), nice);
        }
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod imp {
    use super::Saved;
    use std::{io, time::Duration};

    pub(super) fn thread_cpu() -> Option<Duration> {
        None
    }

    pub(super) fn lower() -> io::Result<Saved> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }

    pub(super) fn restore(_: Saved) {}
}

/// CPU time (user and kernel) the calling thread used so far; `None` where unknown.
pub(crate) fn thread_cpu() -> Option<Duration> {
    imp::thread_cpu()
}

/// Lowers the calling thread's scheduling priority.
pub(crate) fn lower() -> io::Result<Saved> {
    imp::lower()
}

/// Gives the calling thread back what [`lower`] changed.
pub(crate) fn restore(saved: Saved) {
    imp::restore(saved)
}
