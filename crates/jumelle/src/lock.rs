//! One owner per folder pair (ADR 0011, "One owner per pair"): a session that saves an
//! agreed state holds an exclusive lock on `<key>.lock`, next to the state file, for its
//! whole life. Two controllers on the same pair would otherwise read the same state, both
//! apply the same deletions and overwrite each other's state.
//!
//! The lock is an operating-system lock, never a "file exists" check: the system releases
//! it when the holding process ends, even if it is killed, so there is no stale lock to
//! clean up.
//!
//! * Windows: the file is kept open with write access and a share mode that only allows
//!   readers, so any other attempt to open it for writing fails with a sharing violation.
//! * Unix: `flock(LOCK_EX | LOCK_NB)` on the open file.
//!
//! The holder writes its process id and start time into the file, only to make the error
//! of a second process more helpful.

use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};

/// The exclusive lock of a folder pair, released when dropped.
#[derive(Debug)]
pub(crate) struct PairLock {
    path: PathBuf,
    _file: File,
}

impl PairLock {
    /// Takes the lock at `path` (creating the file and its folder), or fails at once with
    /// [`io::ErrorKind::ResourceBusy`] if another holder has it.
    pub(crate) fn acquire(path: &Path) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let mut file = match open_exclusive(path) {
            Ok(file) => file,
            Err(e) if is_held(&e) => return Err(busy(path)),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("cannot open the lock {}: {e}", path.display()),
                ));
            }
        };
        // Informational only: a failure here does not weaken the lock.
        let _ = file
            .set_len(0)
            .and_then(|()| write!(file, "{}", holder_line()))
            .and_then(|()| file.flush());
        Ok(Self {
            path: path.to_owned(),
            _file: file,
        })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Where sessions opened from clones of the same options hand their lock to each other,
/// so a watch keeps the pair locked across reconnections instead of letting another
/// process take it during the retry delay.
#[derive(Clone, Default)]
pub(crate) struct LockSlot(Arc<Mutex<Option<PairLock>>>);

impl LockSlot {
    /// The lock at `path`: the one left in the slot if it is for the same path, else a
    /// new one.
    pub(crate) fn acquire(&self, path: &Path) -> io::Result<PairLock> {
        let kept = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        match kept {
            Some(lock) if lock.path == path => Ok(lock),
            other => {
                drop(other);
                PairLock::acquire(path)
            }
        }
    }

    /// Keeps `lock` held for the next session opened from these options.
    pub(crate) fn keep(&self, lock: PairLock) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(lock);
    }
}

/// Takes the lock for `path`, through `slot` if there is one.
pub(crate) fn acquire(path: &Path, slot: Option<&LockSlot>) -> io::Result<PairLock> {
    match slot {
        Some(slot) => slot.acquire(path),
        None => PairLock::acquire(path),
    }
}

#[cfg(windows)]
fn open_exclusive(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    /// FILE_SHARE_READ: others may read who holds the lock, nobody else may write.
    const SHARE_READ: u32 = 1;
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(SHARE_READ)
        .open(path)
}

#[cfg(windows)]
fn is_held(e: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION.
    matches!(e.raw_os_error(), Some(32 | 33))
}

#[cfg(windows)]
fn open_for_reading(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    /// FILE_SHARE_READ | FILE_SHARE_WRITE: compatible with the holder's write access.
    const SHARE_READ_WRITE: u32 = 3;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(SHARE_READ_WRITE)
        .open(path)
}

#[cfg(unix)]
fn open_exclusive(path: &Path) -> io::Result<File> {
    use rustix::fs::{FlockOperation, flock};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

#[cfg(unix)]
fn is_held(e: &io::Error) -> bool {
    e.raw_os_error() == Some(rustix::io::Errno::WOULDBLOCK.raw_os_error())
}

#[cfg(unix)]
fn open_for_reading(path: &Path) -> io::Result<File> {
    File::open(path)
}

/// The error of a second owner. The holder may be the daemon, a foreground `run` or
/// `watch`, or a one-off command (`sync`, `flush`, `repair`...).
fn busy(path: &Path) -> io::Error {
    let mut message = format!(
        "another jumelle (the daemon, a `run` or `watch`, or a command such as `sync` or \
         `flush`) is already running for this pair of folders (lock: {})",
        path.display()
    );
    if let Some(holder) = read_holder(path) {
        message.push_str(&format!("; held by {holder}"));
    }
    message.push_str(
        "; if the daemon runs the pair, `jumelle flush` runs a round through it and \
         `jumelle run --take-over` runs the pair here instead",
    );
    io::Error::new(io::ErrorKind::ResourceBusy, message)
}

/// What the holder wrote, if it reads as plain short text.
fn read_holder(path: &Path) -> Option<String> {
    let mut text = String::new();
    open_for_reading(path)
        .ok()?
        .take(200)
        .read_to_string(&mut text)
        .ok()?;
    let text = text.trim();
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || " :-_.,".contains(c));
    plain.then(|| text.to_owned())
}

/// `pid 1234, since 2026-12-14T10:00:00Z`.
fn holder_line() -> String {
    let secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("pid {}, since {}", std::process::id(), utc(secs))
}

/// Formats Unix seconds as an ISO 8601 UTC time (civil-from-days, H. Hinnant).
fn utc(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::process::{Command, Stdio};

    /// Set to a lock path, makes [`child_holds_the_lock`] take that lock and wait.
    const CHILD_ENV: &str = "JUMELLE_TEST_LOCK_CHILD";

    #[test]
    fn a_second_holder_fails_until_the_first_is_dropped() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("state").join("pair.lock");
        let first = PairLock::acquire(&path)?;
        let err = PairLock::acquire(&path).expect_err("the lock is held");
        assert_eq!(err.kind(), io::ErrorKind::ResourceBusy);
        let text = err.to_string();
        assert!(text.contains("already running for this pair"), "{text}");
        assert!(
            text.contains("the daemon") && text.contains("jumelle run --take-over"),
            "{text}"
        );
        assert!(text.contains(&path.display().to_string()), "{text}");
        assert!(
            text.contains(&format!("pid {}", std::process::id())),
            "{text}"
        );
        drop(first);
        PairLock::acquire(&path)?;
        Ok(())
    }

    #[test]
    fn a_slot_hands_the_lock_over_and_stays_exclusive() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("pair.lock");
        let slot = LockSlot::default();
        let lock = slot.acquire(&path)?;
        // While a session holds it, nobody else gets it, even through the same slot.
        assert!(slot.acquire(&path).is_err());
        slot.keep(lock);
        // Kept in the slot: still held against others...
        assert!(PairLock::acquire(&path).is_err());
        // ...and handed to the next session.
        let again = slot.acquire(&path)?;
        drop(again);
        PairLock::acquire(&path)?;
        Ok(())
    }

    #[test]
    fn utc_formats_known_times() {
        assert_eq!(utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(utc(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc(1_797_249_599), "2026-12-14T11:59:59Z");
    }

    /// Run by [`the_lock_is_released_when_the_holder_is_killed`] in a child process.
    #[test]
    #[ignore = "helper run in a child process"]
    fn child_holds_the_lock() -> io::Result<()> {
        let Some(path) = std::env::var_os(CHILD_ENV) else {
            return Ok(());
        };
        let _lock = PairLock::acquire(Path::new(&path))?;
        println!("locked");
        io::stdout().flush()?;
        std::thread::sleep(std::time::Duration::from_secs(120));
        Ok(())
    }

    #[test]
    fn the_lock_is_released_when_the_holder_is_killed() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("pair.lock");
        let mut child = Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "lock::tests::child_holds_the_lock",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD_ENV, &path)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let stdout = child.stdout.take().expect("piped");
        let locked = io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            // libtest may print "test <name> ... " on the same line first.
            .any(|line| line.trim_end().ends_with("locked"));
        let held = PairLock::acquire(&path);
        child.kill()?;
        child.wait()?;
        assert!(locked, "the child never took the lock");
        let err = held.expect_err("the child holds the lock");
        assert_eq!(err.kind(), io::ErrorKind::ResourceBusy);
        assert!(err.to_string().contains("held by pid"), "{err}");
        // The system released it with the process: no stale lock.
        PairLock::acquire(&path)?;
        Ok(())
    }
}
