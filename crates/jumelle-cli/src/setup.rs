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

pub(crate) fn wsl(distro: &str) -> Command {
    let mut c = Command::new("wsl.exe");
    if !distro.is_empty() {
        c.args(["--distribution", distro]);
    }
    c.arg("--exec");
    c
}

/// Output of a command run inside WSL, decoding wsl.exe's own UTF-16 messages.
pub(crate) fn text(bytes: &[u8]) -> String {
    jumelle::process_text(bytes)
}

/// Why `wsl.exe` failed: what it printed on stderr, or on stdout when stderr is empty
/// (`wsl.exe` prints some of its own errors, such as an unknown distribution, there).
pub(crate) fn failure_text(out: &std::process::Output) -> String {
    let said = text(&out.stderr);
    let said = if said.is_empty() {
        text(&out.stdout)
    } else {
        said
    };
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    let said: String = said.chars().take(400).collect();
    if said.is_empty() {
        format!("wsl.exe exited with {}", out.status)
    } else {
        said
    }
}

/// Docker Desktop's internal distributions can become the WSL default; they are not meant
/// for work and are reset by Docker updates.
pub(crate) fn docker_warning(name: &str) -> Option<String> {
    name.starts_with("docker-desktop").then(|| {
        format!(
            "{name} is Docker Desktop's internal distribution, not a place for your files; pass --distro <name> (see `wsl --list`) or set `distro` in jumelle.toml"
        )
    })
}

/// Expands a leading `~/` in a Linux path to `$HOME/` inside the shell script.
pub(crate) const EXPAND: &str =
    r#"p="$1"; case "$p" in "~/"*) p="$HOME/${p#\~/}";; "~") p="$HOME";; esac"#;

pub fn install_peer(args: &InstallArgs) -> io::Result<()> {
    let (version, name) = install(args)?;
    println!(
        "installed {} at {} in {}",
        printable(&version),
        args.to,
        printable(&name)
    );
    if let Some(warning) = docker_warning(&name) {
        eprintln!("warning: {}", printable(&warning));
    }
    Ok(())
}

/// Makes sure the peer of this release is at `peer` in `distro`, installing the one next
/// to `jumelle.exe` when it is missing or comes from another release. Another file there is
/// never replaced. Returns a line to show when something was done, or left as it is.
pub(crate) fn ensure_peer(distro: &str, peer: &str) -> io::Result<Option<String>> {
    if !(peer.starts_with('/') || peer.starts_with("~/")) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the peer's path must be absolute or ~/..., not {:?}",
                printable(peer)
            ),
        ));
    }
    let script = format!(
        r#"{EXPAND}; if [ ! -e "$p" ] && [ ! -L "$p" ]; then echo missing; exit; fi; exec "$p" --version"#
    );
    let out = wsl(distro)
        .args(["/bin/sh", "-c", &script, "sh", peer])
        .output()?;
    let said = text(&out.stdout);
    let found = peer_check(&said);
    if found == PeerCheck::Same {
        return Ok(None);
    }
    if said != "missing" && !(out.status.success() && said.starts_with("jumelle-peer ")) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{} exists in WSL and does not answer as a jumelle-peer: it was not replaced. If \
                 it is a damaged peer, install it again with `jumelle install-peer` (--to, \
                 --distro)",
                printable(peer)
            ),
        ));
    }
    let args = InstallArgs {
        distro: Some(distro.to_owned()),
        from: None,
        to: peer.to_owned(),
    };
    match install(&args) {
        Ok((version, name)) => Ok(Some(format!("installed {version} in {name}"))),
        // Same protocol: it works, with the settings its release knows.
        Err(e) if found == PeerCheck::OtherRelease => Ok(Some(format!(
            "warning: the peer in {distro} comes from another release and was not replaced: {e}"
        ))),
        Err(e) => Err(e),
    }
}

/// Copies the peer into WSL; returns what it says its version is, and the distribution.
fn install(args: &InstallArgs) -> io::Result<(String, String)> {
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
    let written = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("no stdin"))?
        .write_all(&bytes);
    // A script that stopped early (a folder it cannot create) also breaks the pipe: what
    // it said comes first.
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "installation failed: {}",
            printable(&failure_text(&out))
        )));
    }
    written?;
    let said = text(&out.stdout);
    let (name, version) = said.split_once('\n').unwrap_or(("", said.as_str()));
    Ok((version.trim().to_owned(), name.trim().to_owned()))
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

/// Separates the files in the security probe's output.
const PROBE_MARK: &str = "@@jumelle-probe@@";

/// Reads, inside the distribution, `/etc/wsl.conf`, the first line of each `WSLInterop`
/// registration (`enabled` or `disabled`), `/proc/mounts`, `/etc/fstab`, and the default
/// user's id and groups, whether it may write to Docker's socket and the interop socket
/// WSL gave this process, separated by [`PROBE_MARK`]. Only `cat`, `head`, `id` and a permission test (`[ -w ]`, which writes
/// nothing) on system files: nothing from the synced tree runs, no sudo, no mount.
pub(crate) const SECURITY_PROBE: &str = r#"cat /etc/wsl.conf 2>/dev/null; echo; echo '@@jumelle-probe@@'; for f in /proc/sys/fs/binfmt_misc/WSLInterop*; do [ -r "$f" ] && head -n 1 "$f"; done; echo '@@jumelle-probe@@'; cat /proc/mounts 2>/dev/null; echo '@@jumelle-probe@@'; cat /etc/fstab 2>/dev/null; echo '@@jumelle-probe@@'; echo "uid=$(id -u 2>/dev/null)"; echo "groups=$(id -Gn 2>/dev/null)"; echo "interop=$WSL_INTEROP"; for s in /var/run/docker.sock /run/docker.sock; do [ -w "$s" ] && echo "socket=$s"; done; true"#;

/// What [`SECURITY_PROBE`] printed, split by file.
pub(crate) struct Probe<'a> {
    pub wsl_conf: &'a str,
    binfmt: &'a str,
    mounts: &'a str,
    pub fstab: &'a str,
    user: &'a str,
}

impl<'a> Probe<'a> {
    pub fn split(out: &'a str) -> Probe<'a> {
        let mut parts = out.splitn(5, PROBE_MARK);
        let mut next = || parts.next().unwrap_or("");
        Probe {
            wsl_conf: next(),
            binfmt: next(),
            mounts: next(),
            fstab: next(),
            user: next(),
        }
    }
}

/// Groups whose members can become root (`sudo`, `wheel`, `admin`), are root's group
/// (`root`), or hold a root-equivalent right: a container or VM manager (`docker`, `lxd`,
/// `incus`, `incus-admin`, `libvirt`) or raw access to disks (`disk`).
const PRIVILEGED_GROUPS: [&str; 10] = [
    "root",
    "sudo",
    "wheel",
    "admin",
    "docker",
    "lxd",
    "incus",
    "incus-admin",
    "libvirt",
    "disk",
];

/// Why the distribution's default user can mount Windows drives whatever `/etc/wsl.conf`
/// says (as root, through `drvfs`) or reach them through Docker Desktop; empty when it
/// cannot. `None` when the probe did not say (advice, like [`interop`]: root in the
/// distribution can lie).
pub(crate) fn privileges(probe: &Probe) -> Option<Vec<String>> {
    let mut uid = None;
    let mut groups = Vec::new();
    let mut sockets = Vec::new();
    for line in probe.user.lines().map(str::trim) {
        if let Some(v) = line.strip_prefix("uid=") {
            uid = v.trim().parse::<u32>().ok();
        } else if let Some(v) = line.strip_prefix("groups=") {
            groups.extend(v.split_whitespace().map(str::to_owned));
        } else if let Some(v) = line.strip_prefix("socket=") {
            sockets.push(v.trim().to_owned());
        }
    }
    let mut why = Vec::new();
    if uid? == 0 {
        why.push("is root (uid 0)".to_owned());
    }
    for group in PRIVILEGED_GROUPS {
        if groups.iter().any(|g| g == group) {
            why.push(format!("is in the `{group}` group"));
        }
    }
    if let Some(socket) = sockets.first() {
        why.push(format!("can write to {}", printable(socket)));
    }
    Some(why)
}

/// Whether processes in the distribution can start Windows programs (WSL interop).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Interop {
    /// Disabled in `/etc/wsl.conf` and not registered now.
    Disabled,
    /// Registered now (`/etc/wsl.conf` disables it but the distribution did not restart
    /// since, when `pending_restart`).
    Enabled { pending_restart: bool },
    /// Not registered now, but `/etc/wsl.conf` does not disable it: back at the next start.
    Temporarily,
}

/// A boolean setting of a `wsl.conf` (`None` when not set). The last setting wins; keys
/// and section names are case-insensitive; `#` and `;` start comments.
fn wsl_conf_bool(conf: &str, section_name: &str, key_name: &str) -> Option<bool> {
    let mut section = String::new();
    let mut value = None;
    for line in conf.lines() {
        let line = line.split(['#', ';']).next().unwrap_or("").trim();
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            section = name.trim().to_ascii_lowercase();
        } else if section.eq_ignore_ascii_case(section_name)
            && let Some((key, v)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case(key_name)
        {
            match v.trim().trim_matches('"').to_ascii_lowercase().as_str() {
                "false" | "0" | "no" | "off" => value = Some(false),
                "true" | "1" | "yes" | "on" => value = Some(true),
                _ => {}
            }
        }
    }
    value
}

/// `[interop] enabled` of a `wsl.conf` (`None` when not set: enabled by default).
fn wsl_conf_interop(conf: &str) -> Option<bool> {
    wsl_conf_bool(conf, "interop", "enabled")
}

/// The interop part of the probe, judged. The output comes from the (untrusted)
/// distribution: an agent with root there can lie, so this is advice, not a guarantee.
pub(crate) fn interop(probe: &Probe) -> Interop {
    // The registration belongs to the WSL VM, which all distributions share: it shows here
    // while another one has interop on. A distribution started with interop off gives its
    // processes no interop socket, and Windows programs then fail to start.
    let no_socket = probe.user.lines().any(|l| l.trim() == "interop=");
    let configured_off = wsl_conf_interop(probe.wsl_conf) == Some(false);
    let registered =
        probe.binfmt.lines().any(|l| l.trim() == "enabled") && !(configured_off && no_socket);
    match (registered, configured_off) {
        (true, off) => Interop::Enabled {
            pending_restart: off,
        },
        (false, true) => Interop::Disabled,
        (false, false) => Interop::Temporarily,
    }
}

/// Undoes the octal escapes (`\040` for a space, `\134` for a backslash) of a
/// `/proc/mounts` or `/etc/fstab` field.
fn unescape_mount_field(field: &str) -> String {
    let b = field.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\\'
            && let Some(code) = b.get(i + 1..i + 4)
            && code.iter().all(|c| (b'0'..=b'7').contains(c))
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(code).unwrap_or(""), 8)
        {
            out.push(v);
            i += 4;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A Windows drive (or folder of one) mounted in the distribution.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WindowsMount {
    /// What is mounted, as the mount table names it (`C:\`).
    source: String,
    /// Where (`/mnt/c`).
    target: String,
    read_only: bool,
}

/// The Windows drives a mount table (`/proc/mounts` or `/etc/fstab`: `source target type
/// options ...`) mounts: `drvfs` mounts, 9p mounts of the `drvfs` share (how WSL 2 mounts
/// drives), and 9p or virtiofs mounts of a drive letter. WSL's own read-only 9p shares
/// (`drivers`, the GPU libraries) are not drives.
pub(crate) fn windows_mounts(table: &str) -> Vec<WindowsMount> {
    let mut found = Vec::new();
    for line in table.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [source, target, fstype, rest @ ..] = fields.as_slice() else {
            continue;
        };
        let options = rest.first().copied().unwrap_or("");
        let source = unescape_mount_field(source);
        let letter = {
            let s = source.as_bytes();
            s.len() >= 2 && s[0].is_ascii_alphabetic() && s[1] == b':'
        };
        let drive = match fstype.to_ascii_lowercase().as_str() {
            "drvfs" => true,
            "9p" => options.contains("aname=drvfs") || letter,
            "virtiofs" => letter || source.to_ascii_lowercase().contains("drvfs"),
            _ => false,
        };
        if drive {
            found.push(WindowsMount {
                source,
                target: unescape_mount_field(target),
                read_only: options.split(',').any(|o| o == "ro"),
            });
        }
    }
    found
}

/// A mount point of the distribution.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Mount {
    pub target: String,
    /// What Windows folder or drive it shows, if it is one.
    pub windows: Option<String>,
}

/// Every mount of `/proc/mounts`, in its order (a later one hides an earlier one).
pub(crate) fn mounts(table: &str) -> Vec<Mount> {
    table
        .lines()
        .filter_map(|line| {
            let target = unescape_mount_field(line.split_whitespace().nth(1)?);
            let windows = windows_mounts(line).pop().map(|m| m.source);
            Some(Mount { target, windows })
        })
        .collect()
}

/// Where Docker Desktop mounts, for every distribution at once, the Windows files and
/// folders its containers use. Not whole drives, though the mount table names the drive,
/// and nothing `/etc/wsl.conf` controls.
const DOCKER_MOUNTS: &str = "/mnt/wsl/docker-desktop-bind-mounts/";

/// How many Windows files or folders Docker containers opened to the distribution.
pub(crate) fn docker_mounts(probe: &Probe) -> usize {
    windows_mounts(probe.mounts)
        .iter()
        .filter(|m| m.target.starts_with(DOCKER_MOUNTS))
        .count()
}

/// Whether the distribution can reach the Windows drives through its filesystem.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DriveMounts {
    /// None mounted now, and none comes back at the next start.
    None,
    /// Mounted now. `pending_restart` when
    /// `/etc/wsl.conf` and `/etc/fstab` would mount none at the next start.
    Mounted {
        mounts: Vec<WindowsMount>,
        pending_restart: bool,
    },
    /// None mounted now, but the next start mounts some (automount is not disabled, or
    /// `/etc/fstab` mounts a drive and `mountFsTab` is not disabled).
    AtNextStart,
}

/// The drive-mount part of the probe, judged (advice, like [`interop`]).
pub(crate) fn drive_mounts(probe: &Probe) -> DriveMounts {
    let automount = wsl_conf_bool(probe.wsl_conf, "automount", "enabled") != Some(false);
    let fstab = wsl_conf_bool(probe.wsl_conf, "automount", "mountFsTab") != Some(false)
        && !windows_mounts(probe.fstab).is_empty();
    let comes_back = automount || fstab;
    let mut mounts = windows_mounts(probe.mounts);
    mounts.retain(|m| !m.target.starts_with(DOCKER_MOUNTS));
    match (mounts.is_empty(), comes_back) {
        (false, _) => DriveMounts::Mounted {
            mounts,
            pending_restart: !comes_back,
        },
        (true, true) => DriveMounts::AtNextStart,
        (true, false) => DriveMounts::None,
    }
}

/// "C:\ at /mnt/c (read-write), 3 other mount(s)", for a warning.
/// The shortest mount points come first (`/mnt/c` before Docker's bind mounts of it).
pub(crate) fn describe_mounts(mounts: &[WindowsMount]) -> String {
    const SHOWN: usize = 2;
    let mut sorted: Vec<&WindowsMount> = mounts.iter().collect();
    sorted.sort_by_key(|m| m.target.len());
    let mut text: Vec<String> = sorted
        .into_iter()
        .take(SHOWN)
        .map(|m| {
            format!(
                "{} at {} ({})",
                m.source,
                m.target,
                if m.read_only {
                    "read-only"
                } else {
                    "read-write"
                }
            )
        })
        .collect();
    if mounts.len() > SHOWN {
        text.push(format!("{} other mount(s)", mounts.len() - SHOWN));
    }
    text.join(", ")
}

/// The doctor's lines about WSL interop and the Windows drive mounts: Windows programs
/// started from WSL run as this Windows user, and a mounted drive lets processes in WSL
/// rewrite this user's files (Jumelle's own state included), outside every guard of the
/// pair (SPEC §9.1).
fn check_wsl_isolation(c: &mut Checks, distro: &str, label: &str) {
    let restart = if distro.is_empty() {
        "`wsl --shutdown`".to_owned()
    } else {
        format!("`wsl --terminate {distro}`")
    };
    let out = match wsl(distro).args(["/bin/sh", "-c", SECURITY_PROBE]).output() {
        Ok(out) if out.status.success() => text(&out.stdout),
        _ => {
            c.warn(&format!(
                "cannot tell whether WSL interop is enabled or Windows drives are mounted in \
                 {label}"
            ));
            return;
        }
    };
    let probe = Probe::split(&out);
    match interop(&probe) {
        Interop::Disabled => c.ok(&format!(
            "WSL interop is disabled in {label}: programs in WSL cannot start Windows programs"
        )),
        Interop::Enabled {
            pending_restart: true,
        } => c.warn(&format!(
            "WSL interop is still enabled in {label}: /etc/wsl.conf disables it from the next \
             start; restart the distribution with {restart}"
        )),
        Interop::Enabled {
            pending_restart: false,
        } => c.warn(&format!(
            "WSL interop is enabled in {label}: any process there can start Windows programs \
             (jumelle.exe, cmd.exe) as you, outside every guard of Jumelle. If an untrusted \
             agent writes in WSL, disable it: `jumelle isolate` (`[interop]` `enabled=false` \
             in /etc/wsl.conf, then {restart}), or run the agent in a container; see the \
             README's security note"
        )),
        Interop::Temporarily => c.warn(&format!(
            "WSL interop is off in {label} for now, but /etc/wsl.conf does not disable it: it \
             comes back when the distribution restarts; set `[interop]` `enabled=false` there"
        )),
    }
    match drive_mounts(&probe) {
        DriveMounts::None => c.ok(&format!(
            "no Windows drive is mounted in {label}, and /etc/wsl.conf and /etc/fstab mount \
             none at the next start: programs in WSL cannot reach your Windows files unless \
             they can mount a drive themselves (root, sudo, Docker: see the next line)"
        )),
        DriveMounts::Mounted {
            mounts,
            pending_restart: true,
        } => c.warn(&format!(
            "Windows drives are still mounted in {label} ({}): /etc/wsl.conf and /etc/fstab \
             mount none from the next start; restart the distribution with {restart}",
            describe_mounts(&mounts)
        )),
        DriveMounts::Mounted {
            mounts,
            pending_restart: false,
        } => c.warn(&format!(
            "Windows drives are mounted in {label} ({}): any process there can read and \
             rewrite your Windows files, Jumelle's own state in %LOCALAPPDATA%\\jumelle and \
             your Startup folder included, outside every guard of Jumelle. If an untrusted \
             agent writes in WSL, unmount them: `jumelle isolate` (`[automount]` \
             `enabled=false` in /etc/wsl.conf, no Windows drive in /etc/fstab or \
             `mountFsTab=false`, then {restart}), or run the agent in a container with no \
             Windows mounts; see the README's security note",
            describe_mounts(&mounts)
        )),
        DriveMounts::AtNextStart => c.warn(&format!(
            "no Windows drive is mounted in {label} for now, but /etc/wsl.conf does not \
             prevent it: the drives come back when the distribution restarts; set \
             `[automount]` `enabled=false` there and mount no Windows drive from /etc/fstab"
        )),
    }
    match docker_mounts(&probe) {
        0 => {}
        n => c.warn(&format!(
            "Docker containers with Windows folders open {n} Windows file(s) or folder(s) to \
             {label} (under {DOCKER_MOUNTS}), whatever /etc/wsl.conf says: remove those \
             containers and restart Docker Desktop to close them"
        )),
    }
    match privileges(&probe) {
        None => c.warn(&format!(
            "cannot tell whether the default user of {label} can mount Windows drives (root, \
             sudo, Docker)"
        )),
        Some(why) if why.is_empty() => c.ok(&format!(
            "no known way for the default user of {label} to mount Windows drives: it is not \
             root, in no group that can become root or drive containers ({}), and cannot \
             write to Docker's socket. Not checked: sudo rules naming the user, setuid \
             programs, and an agent running as another user",
            PRIVILEGED_GROUPS.join(", ")
        )),
        Some(why) => c.warn(&format!(
            "the default user of {label} {}: it can mount your Windows drives (drvfs) \
             whatever /etc/wsl.conf says, or reach them through Docker Desktop. If an \
             untrusted agent writes in WSL, run it as a user that is not root, in none of \
             these groups and without access to Docker's socket (or in a container without \
             it); see the README's security note",
            why.join(", ")
        )),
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
            check_wsl_isolation(&mut c, &distro, &label);
        }
        Ok(out) => {
            c.fail(&format!(
                "WSL cannot start {label}: {} (check --distro; `wsl -l` lists distributions)",
                failure_text(&out)
            ));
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
                    "peer {peer} is {version}, built from another release than this jumelle \
                     ({}): run `jumelle install-peer` to install the matching one",
                    jumelle::VERSION
                )),
                PeerCheck::OtherProtocol => c.fail(&format!(
                    "peer {peer} is {version}, this jumelle needs protocol {PROTOCOL_VERSION}: \
                     run `jumelle install-peer`"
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
    if let Some(store) = &r.store_dir {
        // Read-only: the volume, links and file system of store-dir (ADR 0022).
        match r.pair.check_windows_store(store) {
            Ok(text) => c.ok(&format!("Windows store {text}")),
            Err(e) => c.fail(&format!("store-dir: {e}")),
        }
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

    // End to end, without copying anything; not while the daemon owns the pair.
    if let Ok(Some(name)) = crate::route::hosted_session(&r) {
        c.ok(&format!(
            "the daemon runs this pair as session `{name}`: dry run skipped (`jumelle status` \
             shows how it goes)"
        ));
        println!("all good");
        return Ok(0);
    }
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
    fn wsl_conf_interop_settings_are_read() {
        assert_eq!(wsl_conf_interop(""), None);
        assert_eq!(
            wsl_conf_interop("[boot]\nsystemd=true\n\n[user]\ndefault=me\n"),
            None
        );
        assert_eq!(wsl_conf_interop("[interop]\nenabled=false\n"), Some(false));
        assert_eq!(
            wsl_conf_interop("[Interop]\n  Enabled = \"False\"  # off\n"),
            Some(false)
        );
        assert_eq!(
            wsl_conf_interop("[interop]\nappendWindowsPath=false\nenabled=true\n"),
            Some(true)
        );
        // Another section's `enabled`, a commented-out line, the last value wins.
        assert_eq!(wsl_conf_interop("[automount]\nenabled=false\n"), None);
        assert_eq!(wsl_conf_interop("[interop]\n# enabled=false\n"), None);
        assert_eq!(
            wsl_conf_interop("[interop]\nenabled=false\n[interop]\nenabled=true\n"),
            Some(true)
        );
    }

    /// A probe output as [`SECURITY_PROBE`] prints it.
    fn probe_output(conf: &str, binfmt: &str, mounts: &str, fstab: &str) -> String {
        format!("{conf}\n{PROBE_MARK}\n{binfmt}{PROBE_MARK}\n{mounts}{PROBE_MARK}\n{fstab}")
    }

    #[test]
    fn privileges_that_can_mount_windows_drives_are_found() {
        let judge = |user: &str| {
            let out = format!("{}{PROBE_MARK}\n{user}", probe_output("", "", "", ""));
            privileges(&Probe::split(&out))
        };
        let plain = "uid=1000\ngroups=me adm dialout cdrom plugdev\n";
        assert_eq!(judge(plain), Some(vec![]));
        for group in ["lxd", "incus", "incus-admin", "libvirt", "disk", "root"] {
            let user = format!("uid=1000\ngroups=me {group}\n");
            assert_eq!(judge(&user).map(|w| w.len()), Some(1), "{group}");
        }
        assert_eq!(
            judge("uid=0\ngroups=root\n"),
            Some(vec![
                "is root (uid 0)".to_owned(),
                "is in the `root` group".to_owned()
            ])
        );
        assert_eq!(
            judge("uid=1000\ngroups=me sudo docker\nsocket=/var/run/docker.sock\n"),
            Some(vec![
                "is in the `sudo` group".to_owned(),
                "is in the `docker` group".to_owned(),
                "can write to /var/run/docker.sock".to_owned(),
            ])
        );
        assert_eq!(
            judge("uid=1000\ngroups=wheel admin\n").map(|w| w.len()),
            Some(2)
        );
        // Partial names are not the groups.
        assert_eq!(judge("uid=1000\ngroups=sudoers dockerd\n"), Some(vec![]));
        // Nothing said (an older probe, a broken `id`): no reassurance.
        assert_eq!(judge(""), None);
        assert_eq!(judge("uid=\ngroups=\n"), None);
        assert_eq!(privileges(&Probe::split("garbage")), None);
    }

    #[test]
    fn interop_is_judged_from_the_config_and_the_registration() {
        let judge = |conf: &str, binfmt: &str| {
            let out = probe_output(conf, binfmt, "", "");
            interop(&Probe::split(&out))
        };
        let off = "[interop]\nenabled=false\n";
        assert_eq!(judge(off, ""), Interop::Disabled);
        assert_eq!(judge(off, "disabled\n"), Interop::Disabled);
        assert_eq!(
            judge(off, "enabled\n"),
            Interop::Enabled {
                pending_restart: true
            }
        );
        assert_eq!(
            judge("[boot]\nsystemd=true\n", "enabled\n"),
            Interop::Enabled {
                pending_restart: false
            }
        );
        // Registered by another distribution: this one has no interop socket.
        let socket = |conf: &str, socket: &str| {
            let out = probe_output(conf, "enabled\n", "", "");
            interop(&Probe::split(&format!(
                "{out}{PROBE_MARK}\nuid=1000\ninterop={socket}\n"
            )))
        };
        assert_eq!(socket(off, ""), Interop::Disabled);
        assert_eq!(
            socket(off, "/run/WSL/8_interop"),
            Interop::Enabled {
                pending_restart: true
            }
        );
        assert_eq!(
            socket("", ""),
            Interop::Enabled {
                pending_restart: false
            }
        );
        assert_eq!(judge("", ""), Interop::Temporarily);
        // `enabled` inside wsl.conf is not a registration.
        assert_eq!(judge("enabled", ""), Interop::Temporarily);
        assert_eq!(SECURITY_PROBE.matches(PROBE_MARK).count(), 4);
    }

    /// Lines of a real WSL 2 `/proc/mounts` (Ubuntu, default settings, Docker Desktop
    /// running): C: through the drvfs 9p share, at /mnt/c and at a Docker bind mount, and
    /// WSL's own read-only `drivers` share.
    const WSL_MOUNTS: &str = "\
none /mnt/wsl tmpfs rw,relatime 0 0
drivers /usr/lib/wsl/drivers 9p ro,nosuid,nodev,noatime,aname=drivers;fmask=222;dmask=222,cache=5,access=client,msize=65536,trans=fd,rfd=8,wfd=8 0 0
/dev/sdf / ext4 rw,relatime,discard,errors=remount-ro,data=ordered 0 0
none /usr/lib/wsl/lib overlay rw,nosuid,nodev,noatime,lowerdir=/gpu_lib_packaged:/gpu_lib_inbox,upperdir=/gpu_lib/rw/upper,workdir=/gpu_lib/rw/work,uuid=on 0 0
C:\\134 /mnt/c 9p rw,noatime,aname=drvfs;path=C:\\;uid=1000;gid=1000;symlinkroot=/mnt/,cache=5,access=client,msize=65536,trans=fd,rfd=6,wfd=6 0 0
C:\\134 /mnt/wsl/docker-desktop-bind-mounts/Ubuntu/05fd 9p rw,noatime,aname=drvfs;path=C:\\;uid=1000;gid=1000;symlinkroot=/mnt/,cache=5,access=client,msize=65536,trans=fd,rfd=6,wfd=6 0 0
binfmt_misc /proc/sys/fs/binfmt_misc binfmt_misc rw,relatime 0 0
";

    #[test]
    fn windows_drive_mounts_are_found_in_the_mount_table() {
        let found = windows_mounts(WSL_MOUNTS);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(
            found[0],
            WindowsMount {
                source: r"C:\".into(),
                target: "/mnt/c".into(),
                read_only: false
            }
        );
        assert!(
            found[1]
                .target
                .starts_with("/mnt/wsl/docker-desktop-bind-mounts/")
        );
        // drvfs (WSL 1, fstab), a read-only drive, an escaped space, virtiofs.
        let others = windows_mounts(
            "D: /mnt/d drvfs rw,noatime 0 0\n\
             E:\\134 /mnt/my\\040e 9p ro,aname=drvfs;path=E:\\ 0 0\n\
             C:\\134 /mnt/c virtiofs rw,relatime 0 0\n\
             # F: /mnt/f drvfs defaults 0 0\n\
             tools /mnt/tools 9p ro,aname=tools 0 0\n\
             /dev/sdb /data ext4 rw 0 0\n\
             short line\n",
        );
        assert_eq!(
            others,
            vec![
                WindowsMount {
                    source: "D:".into(),
                    target: "/mnt/d".into(),
                    read_only: false
                },
                WindowsMount {
                    source: r"E:\".into(),
                    target: "/mnt/my e".into(),
                    read_only: true
                },
                WindowsMount {
                    source: r"C:\".into(),
                    target: "/mnt/c".into(),
                    read_only: false
                },
            ]
        );
        assert!(windows_mounts("").is_empty());
        assert_eq!(unescape_mount_field(r"a\040b\134\9x\04"), r"a b\\9x\04");
        assert_eq!(
            describe_mounts(&found),
            r"C:\ at /mnt/c (read-write), C:\ at /mnt/wsl/docker-desktop-bind-mounts/Ubuntu/05fd (read-write)"
        );
        let three: Vec<WindowsMount> = windows_mounts(&WSL_MOUNTS.repeat(2))
            .into_iter()
            .take(3)
            .collect();
        assert!(describe_mounts(&three).ends_with(", 1 other mount(s)"));
    }

    #[test]
    fn drive_mounts_are_judged_from_the_config_fstab_and_mounts() {
        let judge = |conf: &str, mounts: &str, fstab: &str| {
            let out = probe_output(conf, "", mounts, fstab);
            drive_mounts(&Probe::split(&out))
        };
        let off = "[automount]\nenabled=false\n";
        // The defaults: C: mounted, and back at every start.
        assert!(matches!(
            judge("[boot]\nsystemd=true\n", WSL_MOUNTS, ""),
            DriveMounts::Mounted { ref mounts, pending_restart: false }
                if mounts.len() == 1 && mounts[0].target == "/mnt/c"
        ));
        // What Docker's containers mount is not a drive, and is counted apart.
        let docker: String = WSL_MOUNTS
            .lines()
            .filter(|l| !l.contains(" /mnt/c "))
            .map(|l| format!("{l}\n"))
            .collect();
        assert_eq!(judge(off, &docker, ""), DriveMounts::None);
        let out = probe_output(off, "", &docker, "");
        assert_eq!(docker_mounts(&Probe::split(&out)), 1);
        // Disabled in wsl.conf, not restarted yet.
        assert!(matches!(
            judge(off, WSL_MOUNTS, ""),
            DriveMounts::Mounted {
                pending_restart: true,
                ..
            }
        ));
        assert_eq!(judge(off, "", ""), DriveMounts::None);
        assert_eq!(
            judge(off, "/dev/sdf / ext4 rw 0 0\n", "# nothing\n"),
            DriveMounts::None
        );
        // Not mounted now (unmounted by hand), but automount is on.
        assert_eq!(judge("", "", ""), DriveMounts::AtNextStart);
        // Automount off, but fstab mounts a drive, unless mountFsTab is off too.
        let fstab = "C: /mnt/c drvfs defaults 0 0\n";
        assert_eq!(judge(off, "", fstab), DriveMounts::AtNextStart);
        assert_eq!(
            judge("[automount]\nenabled=false\nmountFsTab=false\n", "", fstab),
            DriveMounts::None
        );
        // A probe without its separators (an old or broken distribution) mounts nothing
        // it can see, and does not claim to be safe.
        assert_eq!(
            drive_mounts(&Probe::split("garbage")),
            DriveMounts::AtNextStart
        );
    }

    #[test]
    fn wsl_conf_settings_of_other_sections_are_read() {
        let conf = "[automount]\nEnabled = false\nmountFsTab=0\n[interop]\nenabled=true\n";
        assert_eq!(wsl_conf_bool(conf, "automount", "enabled"), Some(false));
        assert_eq!(wsl_conf_bool(conf, "automount", "mountfstab"), Some(false));
        assert_eq!(wsl_conf_bool(conf, "interop", "enabled"), Some(true));
        assert_eq!(wsl_conf_bool(conf, "boot", "enabled"), None);
    }

    #[test]
    fn wsl_failures_are_read_from_stderr_or_else_stdout() {
        let output = |stdout: &[u8], stderr: &[u8]| std::process::Output {
            status: std::process::ExitStatus::default(),
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        };
        // What `wsl.exe --distribution NoSuchDistro` prints: UTF-16LE, on stdout.
        let mut no_distro = Vec::new();
        for c in "There is no distribution with the supplied name.\r\nError code: \
                  Wsl/Service/WSL_E_DISTRO_NOT_FOUND\r\n"
            .encode_utf16()
        {
            no_distro.extend_from_slice(&c.to_le_bytes());
        }
        assert_eq!(
            failure_text(&output(&no_distro, b"")),
            "There is no distribution with the supplied name. Error code: \
             Wsl/Service/WSL_E_DISTRO_NOT_FOUND"
        );
        assert_eq!(failure_text(&output(b"ignored", b"sh: boom\n")), "sh: boom");
        assert!(failure_text(&output(b"", b"")).starts_with("wsl.exe exited with"));
        assert_eq!(
            failure_text(&output(&b"x".repeat(10_000), b"")).len(),
            400,
            "bounded"
        );
    }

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
