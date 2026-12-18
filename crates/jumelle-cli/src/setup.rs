//! `install-peer` and `doctor`.

use crate::config::{self, DEFAULT_PEER, SyncArgs};
use clap::Args;
use jumelle::{PROTOCOL_VERSION, SyncOptions, printable};
use std::{
    io::{self, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::Instant,
};

#[derive(Args)]
pub struct InstallArgs {
    /// WSL distribution (default: the WSL default distribution).
    #[arg(short, long)]
    distro: Option<String>,
    /// Linux peer binary on this machine [default: jumelle-peer next to jumelle.exe].
    #[arg(long)]
    from: Option<PathBuf>,
    /// Where to install it inside WSL.
    #[arg(long, default_value = DEFAULT_PEER)]
    to: String,
}

fn wsl(distro: &str) -> Command {
    let mut c = Command::new("wsl.exe");
    if !distro.is_empty() {
        c.args(["--distribution", distro]);
    }
    c.arg("--exec");
    c
}

/// Output of a command run inside WSL, decoding wsl.exe's own UTF-16 messages.
fn text(bytes: &[u8]) -> String {
    let zeros = bytes.iter().skip(1).step_by(2).filter(|b| **b == 0).count();
    if bytes.len() >= 4 && zeros * 2 >= bytes.len() / 2 {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        String::from_utf16_lossy(&units).trim().to_owned()
    } else {
        String::from_utf8_lossy(bytes).trim().to_owned()
    }
}

/// Docker Desktop's internal distributions can become the WSL default; they are not meant
/// for work and are reset by Docker updates.
fn docker_warning(name: &str) -> Option<String> {
    name.starts_with("docker-desktop").then(|| {
        format!(
            "{name} is Docker Desktop's internal distribution, not a place for your files; pass --distro <name> (see `wsl --list`) or set `distro` in jumelle.toml"
        )
    })
}

/// Expands a leading `~/` in a Linux path to `$HOME/` inside the shell script.
const EXPAND: &str = r#"p="$1"; case "$p" in "~/"*) p="$HOME/${p#\~/}";; "~") p="$HOME";; esac"#;

pub fn install_peer(args: &InstallArgs) -> io::Result<()> {
    let source = match &args.from {
        Some(p) => p.clone(),
        None => std::env::current_exe()?.with_file_name("jumelle-peer"),
    };
    let bytes = std::fs::read(&source).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "cannot read the Linux peer at {}: {e}\n\
                 Download jumelle-peer (Linux x86_64) from the release page next to jumelle.exe, \
                 build it with `cargo build --release -p jumelle --bin jumelle-peer --target \
                 x86_64-unknown-linux-musl`, or pass --from",
                source.display()
            ),
        )
    })?;
    if !bytes.starts_with(b"\x7fELF") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is not a Linux executable", source.display()),
        ));
    }
    let distro = args.distro.clone().unwrap_or_default();
    let script = format!(
        r#"set -e; {EXPAND}; mkdir -p "$(dirname "$p")"; t="$p.tmp.$$"; cat > "$t"; chmod 755 "$t"; mv -f "$t" "$p"; echo "$WSL_DISTRO_NAME"; "$p" --version"#
    );
    let mut child = wsl(&distro)
        .args(["/bin/sh", "-c", &script, "sh", &args.to])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no stdin"))?
        .write_all(&bytes)?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "installation failed: {}",
            text(&out.stderr)
        )));
    }
    let said = text(&out.stdout);
    let (name, version) = said.split_once('\n').unwrap_or(("", said.as_str()));
    println!(
        "installed {} at {} in {}",
        printable(version.trim()),
        args.to,
        printable(name.trim())
    );
    if let Some(warning) = docker_warning(name.trim()) {
        eprintln!("warning: {}", printable(&warning));
    }
    Ok(())
}

/// How a peer's `--version` line compares with this controller.
#[derive(Debug, PartialEq, Eq)]
enum PeerCheck {
    Same,
    /// Same protocol, another release: works, but an unreleased protocol may have changed.
    OtherRelease,
    /// Another protocol (or not a jumelle peer): every sync is refused.
    OtherProtocol,
}

fn peer_check(version: &str) -> PeerCheck {
    if !version.contains(&format!("(protocol {PROTOCOL_VERSION})")) {
        PeerCheck::OtherProtocol
    } else if version.starts_with(&format!("jumelle-peer {} ", jumelle::VERSION)) {
        PeerCheck::Same
    } else {
        PeerCheck::OtherRelease
    }
}

struct Checks {
    failed: bool,
}

impl Checks {
    fn ok(&self, what: &str) {
        println!("  ok    {}", printable(what));
    }
    fn warn(&self, what: &str) {
        println!("  warn  {}", printable(what));
    }
    fn fail(&mut self, what: &str) {
        self.failed = true;
        println!("  FAIL  {}", printable(what));
    }
}

pub fn doctor(args: &SyncArgs) -> io::Result<u8> {
    let mut c = Checks { failed: false };
    println!("jumelle {} (protocol {PROTOCOL_VERSION})", jumelle::VERSION);
    let resolved = config::resolve(args);
    let distro = match &resolved {
        Ok(r) => r.pair.distribution.clone(),
        Err(_) => args.distro.clone().unwrap_or_default(),
    };
    let label = if distro.is_empty() {
        "default distribution".to_owned()
    } else {
        distro.clone()
    };

    // WSL itself.
    let probe = r#"echo "$WSL_DISTRO_NAME"; uname -r"#;
    match wsl(&distro).args(["/bin/sh", "-c", probe]).output() {
        Ok(out) if out.status.success() => {
            let said = text(&out.stdout);
            let (name, kernel) = said.split_once('\n').unwrap_or(("", said.as_str()));
            let name = name.trim();
            match docker_warning(name) {
                Some(warning) => c.fail(&warning),
                None if distro.is_empty() => c.ok(&format!(
                    "WSL runs {name}, the default distribution (kernel {})",
                    kernel.trim()
                )),
                None => c.ok(&format!("WSL runs {name} (kernel {})", kernel.trim())),
            }
            if c.failed {
                return Ok(2);
            }
        }
        Ok(out) => {
            c.fail(&format!("WSL cannot start {label}: {}", text(&out.stderr)));
            return Ok(2);
        }
        Err(e) => {
            c.fail(&format!("wsl.exe: {e} (install WSL with `wsl --install`)"));
            return Ok(2);
        }
    }

    let peer = resolved
        .as_ref()
        .map(|r| r.pair.peer.clone())
        .unwrap_or_else(|_| args.peer.clone().unwrap_or_else(|| DEFAULT_PEER.into()));
    let script = format!(r#"{EXPAND}; exec "$p" --version"#);
    match wsl(&distro)
        .args(["/bin/sh", "-c", &script, "sh", &peer])
        .output()
    {
        Ok(out) if out.status.success() => {
            let version = text(&out.stdout);
            match peer_check(&version) {
                PeerCheck::Same => c.ok(&format!("peer {peer}: {version}")),
                PeerCheck::OtherRelease => c.warn(&format!(
                    "peer {peer} is {version}, built from another release than this jumelle                      ({}): run `jumelle install-peer` to install the matching one",
                    jumelle::VERSION
                )),
                PeerCheck::OtherProtocol => c.fail(&format!(
                    "peer {peer} is {version}, this jumelle needs protocol {PROTOCOL_VERSION}:                      run `jumelle install-peer`"
                )),
            }
        }
        _ => c.fail(&format!(
            "peer not found at {peer}: run `jumelle install-peer`"
        )),
    }

    let r = match resolved {
        Ok(r) => r,
        Err(e) => {
            c.warn(&format!("folders not checked: {e}"));
            return Ok(if c.failed { 2 } else { 0 });
        }
    };
    let windows = &r.pair.windows_root;
    let mut missing = false;
    if windows.is_dir() {
        c.ok(&format!("Windows folder {}", windows.display()));
    } else if !windows.exists() {
        missing = true;
        c.ok(&format!(
            "Windows folder {} does not exist yet: the first sync creates it",
            windows.display()
        ));
    } else {
        c.fail(&format!("{} is not a folder", windows.display()));
    }
    let script =
        format!(r#"{EXPAND}; test -e "$p" || exit 3; test -d "$p" || exit 4; stat -f -c %T "$p""#);
    match wsl(&distro)
        .args(["/bin/sh", "-c", &script, "sh", &r.pair.linux_root])
        .output()
    {
        Ok(out) if out.status.success() => {
            let fs = text(&out.stdout);
            if fs.contains("9p")
                || fs.contains("v9fs")
                || fs.contains("drvfs")
                || r.pair.linux_root.starts_with("/mnt/")
            {
                c.warn(&format!(
                    "Linux folder {} is on {fs}: it is a Windows drive, which defeats the purpose; use a folder in the Linux filesystem (~/...)",
                    r.pair.linux_root
                ));
            } else {
                c.ok(&format!("Linux folder {} ({fs})", r.pair.linux_root));
            }
        }
        Ok(out) if out.status.code() == Some(3) => {
            missing = true;
            c.ok(&format!(
                "Linux folder {} does not exist yet: the first sync creates it",
                r.pair.linux_root
            ))
        }
        Ok(out) if out.status.code() == Some(4) => {
            c.fail(&format!("{} is not a folder", r.pair.linux_root))
        }
        _ => c.fail(&format!(
            "cannot inspect Linux folder {}",
            r.pair.linux_root
        )),
    }
    if c.failed {
        return Ok(2);
    }
    if missing {
        println!("all good: run `jumelle sync`");
        return Ok(0);
    }

    // End to end, without copying anything.
    let start = Instant::now();
    let options = r.options.clone().dry_run(true);
    match r.pair.connect(r.transport, SyncOptions::clone(&options)).and_then(|mut s| s.sync()) {
        Ok(report) => c.ok(&format!(
            "dry run in {:.0?}: {} file(s) would go to Windows, {} to WSL, {} conflict(s), {} skipped",
            start.elapsed(),
            report.to_windows,
            report.to_wsl,
            report.conflicts.len(),
            report.skipped.len()
        )),
        Err(e) => c.fail(&format!("dry run failed: {e}")),
    }
    if !c.failed {
        println!("all good: run `jumelle sync`");
    }
    Ok(if c.failed { 2 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_peers_are_told_to_reinstall() {
        let this = format!(
            "jumelle-peer {} (protocol {PROTOCOL_VERSION})",
            jumelle::VERSION
        );
        assert_eq!(peer_check(&this), PeerCheck::Same);
        assert_eq!(
            peer_check("jumelle-peer 0.2.0 (protocol 2)"),
            PeerCheck::OtherProtocol
        );
        assert_eq!(
            peer_check("jumelle-peer 0.2.9 (protocol 3)"),
            PeerCheck::OtherProtocol
        );
        assert_eq!(
            peer_check("bash: jumelle-peer: not found"),
            PeerCheck::OtherProtocol
        );
        assert_eq!(
            peer_check(&format!("jumelle-peer 0.0.1 (protocol {PROTOCOL_VERSION})")),
            PeerCheck::OtherRelease
        );
    }
}
