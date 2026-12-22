//! `jumelle-background.exe`: what Windows starts at logon (ADR 0024). It runs
//! `jumelle.exe daemon start` from its own folder and exits with its code. A program of
//! the Windows subsystem: unlike `jumelle.exe` itself, it opens no console window.

#![windows_subsystem = "windows"]

use std::process::{Command, ExitCode, Stdio};

fn main() -> ExitCode {
    let Ok(me) = std::env::current_exe() else {
        return ExitCode::from(2);
    };
    let mut command = Command::new(me.with_file_name("jumelle.exe"));
    command
        .args(["daemon", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    match command.status() {
        Ok(status) => ExitCode::from(
            status
                .code()
                .and_then(|c| u8::try_from(c).ok())
                .unwrap_or(2),
        ),
        Err(_) => ExitCode::from(2),
    }
}
