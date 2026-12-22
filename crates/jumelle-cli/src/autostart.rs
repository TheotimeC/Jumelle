//! The daemon at logon (ADR 0024): one value under this user's `Run` key, which Task
//! Manager's "Startup apps" lists and can switch off. `jumelle up` writes it, the
//! `jumelle down` of the last session removes it. Written with Windows' own `reg.exe`, a
//! process per change and none per sync.

use std::{
    io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

/// The value's name. A daemon with its own pipe name (tests, side-by-side installs) has
/// its own value too, and never touches the user's.
fn value_name() -> String {
    match std::env::var(crate::daemon::ENDPOINT_ENV) {
        Ok(suffix) if !suffix.is_empty() => format!("Jumelle-{suffix}"),
        _ => "Jumelle".to_owned(),
    }
}

/// What Windows runs at logon: the launcher without a console window, or `jumelle.exe`
/// itself when an install lacks it.
fn command_line(exe: &Path, launcher: Option<&Path>) -> String {
    match launcher {
        Some(launcher) => format!("\"{}\"", launcher.display()),
        None => format!("\"{}\" daemon start", exe.display()),
    }
}

fn reg(args: &[&str]) -> io::Result<std::process::Output> {
    // By full path: never a `reg.exe` of the current folder or of the PATH.
    let system = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    Command::new(PathBuf::from(system).join("System32").join("reg.exe"))
        .args(args)
        .stdin(Stdio::null())
        .output()
}

/// Starts the daemon at each logon from now on, from where this program is now.
pub fn enable() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let launcher = exe.with_file_name("jumelle-background.exe");
    let line = command_line(&exe, launcher.is_file().then_some(launcher.as_path()));
    let name = value_name();
    let out = reg(&[
        "add", RUN_KEY, "/v", &name, "/t", "REG_SZ", "/d", &line, "/f",
    ])?;
    if out.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "reg.exe could not write {RUN_KEY}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

/// True if the daemon starts at logon (as far as the `Run` key says).
pub fn is_enabled() -> bool {
    reg(&["query", RUN_KEY, "/v", &value_name()]).is_ok_and(|out| out.status.success())
}

/// No longer starts the daemon at logon. True if it did.
pub fn disable() -> io::Result<bool> {
    if !is_enabled() {
        return Ok(false);
    }
    let out = reg(&["delete", RUN_KEY, "/v", &value_name(), "/f"])?;
    if out.status.success() {
        Ok(true)
    } else {
        Err(io::Error::other(format!(
            "reg.exe could not change {RUN_KEY}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_logon_command_quotes_its_path_and_prefers_the_launcher() {
        let exe = Path::new(r"C:\Program Files\Jumelle\jumelle.exe");
        let launcher = Path::new(r"C:\Program Files\Jumelle\jumelle-background.exe");
        assert_eq!(
            command_line(exe, Some(launcher)),
            r#""C:\Program Files\Jumelle\jumelle-background.exe""#
        );
        assert_eq!(
            command_line(exe, None),
            r#""C:\Program Files\Jumelle\jumelle.exe" daemon start"#
        );
    }
}
