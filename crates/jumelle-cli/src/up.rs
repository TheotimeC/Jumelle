//! `jumelle up` and `jumelle down` (ADR 0024): a folder kept in sync in the background
//! with one command, and the end of it. Nothing here syncs: it chooses what the user did
//! not say, writes a `jumelle.toml` outside the project, and drives the pieces that exist
//! (the peer install, the session registry, the daemon, the logon entry).

use crate::{
    Output, autostart,
    config::{self, ModeArg, Resolved, SyncArgs, toml_string},
    daemon::{self, ReportBody},
    isolate,
    registry::{self, Registry},
    route, setup,
};
use clap::Args;
use jumelle::{
    FolderPair, Mode, SyncReport,
    ipc::{self, ReplyKind, Request},
    printable,
};
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Args, Default)]
pub struct UpArgs {
    /// Windows folder: a project, or a folder that holds several [default: the current
    /// one]. Created if it does not exist and --wsl names an existing project.
    folder: Option<PathBuf>,
    /// WSL folder, ~/... or absolute [default: ~/<name of the Windows folder>].
    #[arg(long, value_name = "PATH")]
    wsl: Option<String>,
    /// WSL distribution [default: the WSL default, or the only one that is not Docker's].
    #[arg(short, long)]
    distro: Option<String>,
    /// Session name [default: the folder's name].
    #[arg(long)]
    name: Option<String>,
    /// Never sync these (gitignore syntax), besides the usual build outputs; repeatable.
    #[arg(short, long = "ignore", value_name = "PATTERN")]
    ignore: Vec<String>,
    /// two-way, push-only (WSL -> Windows only), pull-only (Windows -> WSL only) or
    /// paused [default: two-way].
    #[arg(long, value_enum)]
    mode: Option<ModeArg>,
    /// Linux path of jumelle-peer [default: ~/.local/bin/jumelle-peer].
    #[arg(long)]
    peer: Option<String>,
    /// Where Jumelle keeps its own files on Windows (replaced and deleted files), outside
    /// the folder and on its drive [default: ~/.jumelle-stores].
    #[arg(long, value_name = "FOLDER")]
    store_dir: Option<String>,
    /// The same in WSL, ~/... or absolute, on the mount of the WSL folder
    /// [default: ~/.local/state/jumelle].
    #[arg(long, value_name = "FOLDER")]
    wsl_store_dir: Option<String>,
    /// Do not start the daemon at logon (an entry that exists stays).
    #[arg(long)]
    no_autostart: bool,
    /// Longest wait for the first sync; it goes on in the background past it.
    #[arg(long, value_parser = config::parse_duration, default_value = "10m")]
    timeout: Duration,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
pub struct DownArgs {
    /// The session's name, or its Windows folder [default: the current folder's].
    session: Option<String>,
    /// Print the result as JSON.
    #[arg(long)]
    json: bool,
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn shown(path: &Path) -> String {
    printable(&path.display().to_string()).into_owned()
}

// ---------------------------------------------------------------------------------------
// The Windows folder.

/// How two folders lie, real paths compared (links and letter case aside).
#[derive(Debug, PartialEq, Eq)]
enum Place {
    Same,
    Inside,
    Around,
    Apart,
}

fn place(folder: &Path, other: &Path) -> Place {
    match (
        config::same_or_inside(folder, other),
        config::same_or_inside(other, folder),
    ) {
        (true, true) => Place::Same,
        (true, false) => Place::Inside,
        (false, true) => Place::Around,
        (false, false) => Place::Apart,
    }
}

/// Refuses folders that would hand WSL much more than a project: a whole drive, the user
/// profile or a folder around it, Windows itself, Jumelle's own files, a network share.
fn check_folder(
    root: &Path,
    profile: Option<&Path>,
    windows: Option<&Path>,
    own: Option<&Path>,
) -> io::Result<()> {
    let refuse = |why: &str| {
        Err(invalid(format!(
            "{} {why}: everything in it would be copied to WSL and could be changed from there. \
             Choose the folder of a project, or one that holds only projects",
            shown(root)
        )))
    };
    if registry::on_share(root) {
        return Err(invalid(format!(
            "{} is on a network or WSL share: use a folder on a local drive",
            shown(root)
        )));
    }
    if root.parent().is_none() {
        return refuse("is a whole drive");
    }
    if profile.is_some_and(|p| matches!(place(root, p), Place::Same | Place::Around)) {
        return refuse("holds your user profile");
    }
    if windows.is_some_and(|w| place(root, w) != Place::Apart) {
        return refuse("is part of Windows");
    }
    if own.is_some_and(|o| place(root, o) != Place::Apart) {
        return refuse("holds Jumelle's own files");
    }
    Ok(())
}

fn folder(args: &UpArgs) -> io::Result<PathBuf> {
    let root = std::path::absolute(args.folder.clone().unwrap_or_else(|| ".".into()))?;
    check_folder(
        &root,
        config::home_dir().as_deref(),
        std::env::var_os("SystemRoot").map(PathBuf::from).as_deref(),
        config::local_dir("").as_deref(),
    )?;
    if root.is_dir() {
        return Ok(root);
    }
    if root.exists() {
        return Err(invalid(format!("{} is not a folder", shown(&root))));
    }
    if args.wsl.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} does not exist (to bring a WSL project to it, name that project: --wsl \
                 '~/app')",
                shown(&root)
            ),
        ));
    }
    Ok(root)
}

// ---------------------------------------------------------------------------------------
// The registered sessions.

struct Known {
    name: String,
    config: PathBuf,
    windows: PathBuf,
    linux: String,
    distro: String,
}

fn resolve_file(config: &Path) -> io::Result<Resolved> {
    config::resolve_unregistered(&SyncArgs {
        config: Some(config.to_owned()),
        ..SyncArgs::default()
    })
}

/// The registered sessions whose config can be read.
fn known(registry: &Registry) -> Vec<Known> {
    registry
        .sessions
        .iter()
        .filter_map(|e| {
            let pair = resolve_file(&e.config).ok()?.pair;
            Some(Known {
                name: e.name.clone(),
                config: e.config.clone(),
                windows: pair.windows_root,
                linux: pair.linux_root,
                distro: pair.distribution,
            })
        })
        .collect()
}

/// Where the settings of `up` come from.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    /// A registered session syncs this folder already.
    Session(String, PathBuf),
    /// Not registered, but this config, which an earlier `up` wrote, is for this folder.
    File(String, PathBuf),
    /// A new session, and the config to write.
    New(String, PathBuf),
    /// The same, for a project with a `jumelle.toml` of its own (last): the config to
    /// write is a copy of it. The project's file can change with any `git pull`, so it is
    /// never what the daemon reads.
    Own(String, PathBuf, PathBuf),
}

/// A session name from a folder name: the characters a name allows, others as `-`.
fn name_of(folder: &Path) -> String {
    let raw = folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name: String = raw
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '_' | '-' => c,
            _ => '-',
        })
        .take(registry::MAX_NAME - 4)
        .collect();
    let name = name.trim_matches(['-', '.']);
    if name.is_empty() {
        "project".to_owned()
    } else {
        name.to_owned()
    }
}

/// Decides [`Source`] for `root`; `dir` holds the configs `up` writes. Refuses a folder
/// inside or around another session's: the same files would then have two agreed states,
/// and each session would undo the other's work.
fn source(
    root: &Path,
    name: Option<&str>,
    registry: &Registry,
    known: &[Known],
    dir: &Path,
) -> io::Result<Source> {
    if let Some(name) = name {
        registry::check_name(name)?;
    }
    for k in known {
        match place(root, &k.windows) {
            Place::Apart => {}
            Place::Same => {
                if name.is_some_and(|n| !n.eq_ignore_ascii_case(&k.name)) {
                    return Err(invalid(format!(
                        "{} is synced already, as session `{}` (`jumelle down {}` first to \
                         rename it)",
                        shown(root),
                        printable(&k.name),
                        printable(&k.name)
                    )));
                }
                return Ok(Source::Session(k.name.clone(), k.config.clone()));
            }
            Place::Inside => {
                let below = config::inside_folder(root, &k.windows).unwrap_or_default();
                return Err(invalid(format!(
                    "{} is synced already, by session `{}`: it is {}/{} in WSL",
                    shown(root),
                    printable(&k.name),
                    printable(k.linux.trim_end_matches('/')),
                    printable(&below)
                )));
            }
            Place::Around => {
                return Err(invalid(format!(
                    "{} holds the folder of session `{}` ({}): run `jumelle down {}` first, then \
                     this again to sync the whole folder as one",
                    shown(root),
                    printable(&k.name),
                    shown(&k.windows),
                    printable(&k.name)
                )));
            }
        }
    }
    let taken = |n: &str| registry.get(n).is_some();
    if let Some(name) = name
        && taken(name)
    {
        return Err(registry::RegistryError::Exists(name.to_owned()).into());
    }
    let base = name.map_or_else(|| name_of(root), str::to_owned);
    let names = std::iter::once(base.clone())
        .chain((2..100).map(|n| format!("{base}-{n}")))
        .take(if name.is_some() { 1 } else { 99 });
    let own = root.join(config::CONFIG_FILE);
    for name in names {
        if taken(&name) {
            continue;
        }
        let file = dir.join(format!("{name}.toml"));
        if !file.exists() {
            return Ok(if own.is_file() {
                Source::Own(name, file, own)
            } else {
                Source::New(name, file)
            });
        }
        // Left by `jumelle down`: used again for its folder, never overwritten.
        if resolve_file(&file).is_ok_and(|r| place(root, &r.pair.windows_root) == Place::Same) {
            return Ok(Source::File(name, file));
        }
    }
    Err(invalid(format!(
        "a config of another folder has that name in {}: choose one with --name",
        shown(dir)
    )))
}

/// The first flag that asks for something else than the config in use says.
fn differs(args: &UpArgs, r: &Resolved) -> Option<&'static str> {
    let trimmed = |s: &str| s.trim_end_matches('/').to_owned();
    if args
        .wsl
        .as_deref()
        .is_some_and(|w| trimmed(w) != trimmed(&r.pair.linux_root))
    {
        return Some("--wsl");
    }
    if args
        .distro
        .as_deref()
        .is_some_and(|d| !d.eq_ignore_ascii_case(&r.pair.distribution))
    {
        return Some("--distro");
    }
    if args.mode.is_some_and(|m| Mode::from(m) != r.mode) {
        return Some("--mode");
    }
    if args.peer.as_deref().is_some_and(|p| p != r.pair.peer) {
        return Some("--peer");
    }
    if let Some(dir) = &args.store_dir {
        let asked = config::store_dir(dir, None, config::home_dir().as_deref()).ok();
        let same = (asked.as_deref().zip(r.store_dir.as_deref()))
            .is_some_and(|(a, b)| place(a, b) == Place::Same);
        if !same {
            return Some("--store-dir");
        }
    }
    let wsl = |s: &Option<String>| s.as_deref().map(trimmed);
    if args.wsl_store_dir.is_some() && wsl(&args.wsl_store_dir) != wsl(&r.wsl_store_dir) {
        return Some("--wsl-store-dir");
    }
    (!args.ignore.is_empty()).then_some("--ignore")
}

/// Refuses a `jumelle.toml` found in the project until the flags say the same as it does.
/// It may have come with a downloaded project: its author would choose which WSL folder is
/// copied into it (`~/.ssh`), and where, and which program is started there. The flags'
/// values are compared by [`differs`].
fn check_confirmed(args: &UpArgs, r: &Resolved) -> io::Result<()> {
    let p = &r.pair;
    let asks = [
        ("--wsl", &p.linux_root, args.wsl.is_some()),
        (
            "--distro",
            &p.distribution,
            args.distro.is_some() || p.distribution.is_empty(),
        ),
        (
            "--peer",
            &p.peer,
            args.peer.is_some() || p.peer == config::DEFAULT_PEER,
        ),
    ];
    if asks.iter().all(|(_, _, confirmed)| *confirmed) {
        return Ok(());
    }
    let mut run = "jumelle up".to_owned();
    for (flag, value, _) in asks {
        let implied = value.is_empty() || (flag == "--peer" && value == config::DEFAULT_PEER);
        if implied {
            continue;
        }
        if !config::pasteable(value) {
            return Err(invalid(format!(
                "this folder has its own {}, and its value for {flag} has characters `jumelle \
                 up` does not accept from a project: {:?}. Edit or remove that file",
                config::CONFIG_FILE,
                printable(value)
            )));
        }
        run += &format!(" {flag} '{value}'");
    }
    Err(invalid(format!(
        "this folder has its own {}, which may have come with the project. It would sync the \
         folder with {} in WSL. If you trust it, say so: {run}",
        config::CONFIG_FILE,
        printable(&p.linux_root),
    )))
}

// ---------------------------------------------------------------------------------------
// The WSL side.

/// The distribution to use: the one asked for, or the WSL default, or the only one, never
/// Docker's internal ones.
pub fn pick_distro(asked: Option<&str>) -> io::Result<String> {
    if let Some(name) = asked {
        return match setup::docker_warning(name) {
            Some(why) => Err(invalid(why)),
            None => Ok(name.to_owned()),
        };
    }
    let run = |args: &[&str]| {
        std::process::Command::new("wsl.exe")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| io::Error::new(e.kind(), format!("wsl.exe: {e} (`wsl --install`)")))
    };
    let listed = run(&["--list", "--quiet"])?;
    let names = usable(&setup::text(&listed.stdout));
    match names.as_slice() {
        [] => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no WSL distribution to work in: install one with `wsl --install Ubuntu`",
        )),
        [one] => Ok(one.clone()),
        _ => {
            let out = run(&["--exec", "/bin/sh", "-c", r#"echo "$WSL_DISTRO_NAME""#])?;
            let default = setup::text(&out.stdout);
            names
                .iter()
                .find(|n| n.eq_ignore_ascii_case(&default))
                .cloned()
                .ok_or_else(|| {
                    invalid(format!(
                        "several WSL distributions, and the default is not one to work in: \
                         choose with --distro ({})",
                        printable(&names.join(", "))
                    ))
                })
        }
    }
}

/// The names `wsl --list --quiet` printed, without Docker's.
fn usable(listed: &str) -> Vec<String> {
    listed
        .lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\0' || c == '\u{feff}'))
        .filter(|l| !l.is_empty() && setup::docker_warning(l).is_none())
        .map(str::to_owned)
        .collect()
}

/// The WSL folder as given: absolute or `~/...`, below the home folder or the root.
fn check_linux(linux: &str) -> io::Result<String> {
    let path = linux.trim_end_matches('/');
    let below = path.strip_prefix('~').unwrap_or(path);
    let ok = below.starts_with('/')
        && below
            .split('/')
            .skip(1)
            .all(|c| !matches!(c, "" | "." | ".."))
        && !path.contains(['\0', '\n']);
    if ok {
        Ok(path.to_owned())
    } else {
        Err(invalid(format!(
            "the WSL folder must be a folder of its own, ~/name or /path/name, not {:?}",
            printable(linux)
        )))
    }
}

/// What is at the WSL folder.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Found {
    Missing,
    Empty,
    Used,
    NotAFolder,
}

/// A look at the distribution before anything changes.
#[derive(Debug, PartialEq, Eq)]
struct Look {
    distro: String,
    found: Found,
    /// The folder, with links resolved like every path below.
    real: String,
    home: String,
    /// The WSL folders of the known sessions, in their order.
    others: Vec<String>,
    /// The user can create folders next to the WSL folder.
    beside: bool,
    mounts: Vec<setup::Mount>,
}

impl Look {
    /// The mount `path` is on: its index in the table.
    fn mount_of(&self, path: &str) -> Option<usize> {
        (self.mounts.iter().enumerate())
            .filter(|(_, m)| below(path, &m.target))
            .max_by_key(|(i, m)| (m.target.trim_end_matches('/').len(), *i))
            .map(|(i, _)| i)
    }

    /// The mounts inside the WSL folder.
    fn inside(&self) -> impl Iterator<Item = &setup::Mount> {
        (self.mounts.iter()).filter(|m| m.target != self.real && below(&m.target, &self.real))
    }

    /// Refuses a `wsl-store-dir` the user chose that cannot work (the peer checks it again,
    /// with links resolved).
    fn check_store(&self, dir: &str) -> io::Result<()> {
        let full = match dir.strip_prefix('~') {
            Some(rest) => format!("{}{rest}", self.home.trim_end_matches('/')),
            None => dir.to_owned(),
        };
        if (self.others.iter().chain([&self.real])).any(|o| below(&full, o)) {
            return Err(invalid(format!(
                "--wsl-store-dir {} is inside a synced folder: choose one outside",
                printable(dir)
            )));
        }
        if self.mount_of(&full) != self.mount_of(&self.real) {
            return Err(invalid(format!(
                "--wsl-store-dir {} is not on the same mount as {}: replaced and deleted files \
                 are moved there. Choose a folder on that mount",
                printable(dir),
                printable(&self.real)
            )));
        }
        Ok(())
    }

    /// Where the WSL side keeps its identity, trash and conflicts (`wsl-store-dir`):
    /// outside the folder, on its mount (a kept version is moved there), and in no other
    /// synced folder. `None` if there is no such place.
    fn store(&self) -> Option<String> {
        let mount = self.mount_of(&self.real);
        let fits = |dir: &str| {
            mount.is_some()
                && self.mount_of(dir) == mount
                && !(self.others.iter().chain([&self.real])).any(|o| below(dir, o))
        };
        if fits(&format!("{}/{WSL_STORES}", self.home.trim_end_matches('/'))) {
            return Some(format!("~/{WSL_STORES}"));
        }
        let (parent, _) = self.real.rsplit_once('/')?;
        let beside = format!("{parent}/.jumelle-stores");
        (self.beside && fits(&beside)).then_some(beside)
    }
}

/// The usual `wsl-store-dir`, below the home folder: state of a program, as XDG names it.
const WSL_STORES: &str = ".local/state/jumelle";

fn look(distro: &str, linux: &str, known: &[Known]) -> io::Result<Look> {
    let script = format!(
        r#"real() {{ {0}; readlink -m -- "$p" 2>/dev/null || echo "$p"; }}; {0}; echo "$WSL_DISTRO_NAME"; if [ -d "$p" ]; then if [ -n "$(ls -A "$p" 2>/dev/null | head -n 1)" ]; then echo used; else echo empty; fi; elif [ -e "$p" ]; then echo other; else echo missing; fi; real "$p"; real "$HOME"; dir=$1; shift; for k; do real "$k"; done; d=$(real "$dir"); while d=$(dirname -- "$d"); [ ! -e "$d" ]; do :; done; if [ -w "$d" ]; then echo beside; else echo closed; fi; cat /proc/mounts"#,
        setup::EXPAND
    );
    let out = setup::wsl(distro)
        .args(["/bin/sh", "-c", &script, "sh", linux])
        .args(known.iter().map(|k| k.linux.as_str()))
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("wsl.exe: {e} (`wsl --install`)")))?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "WSL cannot start {}: {}",
            if distro.is_empty() {
                "the default distribution"
            } else {
                distro
            },
            setup::failure_text(&out)
        )));
    }
    parse_look(&setup::text(&out.stdout), known.len())
        .ok_or_else(|| io::Error::other("WSL gave no usable answer about the folder"))
}

fn parse_look(said: &str, known: usize) -> Option<Look> {
    let mut lines = said.lines().map(str::trim_end);
    let look = Look {
        distro: lines.next()?.to_owned(),
        found: match lines.next()? {
            "used" => Found::Used,
            "empty" => Found::Empty,
            "missing" => Found::Missing,
            "other" => Found::NotAFolder,
            _ => return None,
        },
        real: lines.next().filter(|p| p.starts_with('/'))?.to_owned(),
        home: lines.next().filter(|p| p.starts_with('/'))?.to_owned(),
        others: lines.by_ref().take(known).map(str::to_owned).collect(),
        beside: match lines.next()? {
            "beside" => true,
            "closed" => false,
            _ => return None,
        },
        mounts: setup::mounts(&lines.collect::<Vec<_>>().join("\n")),
    };
    (look.others.len() == known).then_some(look)
}

/// True if Linux path `a` is `b` or inside it.
fn below(a: &str, b: &str) -> bool {
    let (a, b) = (a.trim_end_matches('/'), b.trim_end_matches('/'));
    a.strip_prefix(b)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Refuses a WSL folder that is not a project's own: on a Windows drive, the home folder
/// or one around it (keys and settings of every tool), or shared with another session.
/// `chosen`: the user named it. `known` is what [`look`] was given.
fn check_look(look: &Look, linux: &str, chosen: bool, known: &[Known]) -> io::Result<()> {
    if let Some(why) = setup::docker_warning(&look.distro) {
        return Err(invalid(why));
    }
    let drive = look
        .real
        .strip_prefix("/mnt/")
        .and_then(|r| r.split('/').next())
        .is_some_and(|d| d.len() == 1 && d.as_bytes()[0].is_ascii_alphabetic());
    if drive {
        return Err(invalid(format!(
            "{} is the Windows drive itself ({}): choose a folder in WSL, such as ~/app",
            printable(linux),
            printable(&look.real)
        )));
    }
    let on = look.mount_of(&look.real).map(|i| &look.mounts[i]);
    if let Some((at, source)) = on.and_then(|m| Some((&m.target, m.windows.as_ref()?))) {
        return Err(invalid(format!(
            "{} is not a folder of WSL: it is on {}, the Windows folder {} seen from WSL, so it \
             has the same files already, slowly. Choose a folder in WSL itself, such as ~/app, \
             for programs to work in instead",
            printable(linux),
            printable(at),
            printable(source)
        )));
    }
    if let Some(m) = look.inside().find(|m| m.windows.is_some()) {
        return Err(invalid(format!(
            "{} holds a Windows folder: {} is mounted on {}. Its files would be copied from \
             Windows to Windows. Unmount it, or choose another folder with --wsl",
            printable(linux),
            printable(m.windows.as_deref().unwrap_or_default()),
            printable(&m.target)
        )));
    }
    if below(&look.home, &look.real) {
        return Err(invalid(format!(
            "{} holds the whole home folder of WSL, keys and settings included: choose a folder \
             of its own, such as ~/app",
            printable(linux)
        )));
    }
    if look.found == Found::NotAFolder {
        return Err(invalid(format!("{} is not a folder", printable(linux))));
    }
    for (k, theirs) in known.iter().zip(&look.others) {
        // An unnamed distribution is the default one: maybe this one.
        if !k.distro.is_empty() && !k.distro.eq_ignore_ascii_case(&look.distro) {
            continue;
        }
        if below(&look.real, theirs) || below(theirs, &look.real) {
            return Err(invalid(format!(
                "{} overlaps the WSL folder of session `{}` ({}): choose another with --wsl",
                printable(linux),
                printable(&k.name),
                printable(&k.linux)
            )));
        }
    }
    if look.found == Found::Used && !chosen {
        return Err(invalid(format!(
            "{} exists in {} and is not empty. If it is this project, say so: --wsl {} (files \
             on one side only are copied to the other, different ones are reported, nothing is \
             deleted). Otherwise choose another folder with --wsl",
            printable(linux),
            printable(&look.distro),
            if config::pasteable(linux) {
                format!("'{linux}'")
            } else {
                "and its path".to_owned()
            }
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// The config.

/// Never worth syncing: rebuilt on each side, large, and often different on Windows and
/// Linux.
const BUILD_OUTPUTS: [&str; 9] = [
    "node_modules/",
    "target/",
    "dist/",
    "build/",
    ".next/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.tmp",
];

/// Where the Windows side keeps replaced and deleted files: outside the folder, on its
/// drive (a kept version is moved there, never copied).
fn store_for(root: &Path, home: Option<&Path>) -> Option<String> {
    use std::path::Component;
    let drive = |p: &Path| match p.components().next() {
        Some(Component::Prefix(d)) => Some(d.as_os_str().to_string_lossy().to_uppercase()),
        _ => None,
    };
    let root = config::canonical(root)?;
    let wanted = drive(&root)?;
    if home
        .and_then(config::canonical)
        .is_some_and(|h| drive(&h).as_deref() == Some(wanted.as_str()))
    {
        return Some("~/.jumelle-stores".to_owned());
    }
    Some(format!(r"{wanted}\.jumelle-stores"))
}

/// The `--store-dir` the user chose, absolute, or why it cannot be used.
fn checked_store(dir: &str, pair: &FolderPair) -> io::Result<String> {
    let store = config::store_dir(dir, None, config::home_dir().as_deref())?;
    config::check_store_dir(&store, &pair.windows_root)?;
    pair.check_windows_store(&store)?;
    store
        .into_os_string()
        .into_string()
        .map_err(|_| invalid("--store-dir is not valid Unicode".into()))
}

/// Creates the folder the user chose for the WSL store, for its user only when it is new,
/// so that one that cannot be written is refused before anything is set up.
fn make_wsl_folder(distro: &str, dir: &str) -> io::Result<()> {
    let script = format!(
        r#"{}; umask 077; mkdir -p -- "$p" && [ -w "$p" ] && [ -x "$p" ]"#,
        setup::EXPAND
    );
    let out = setup::wsl(distro)
        .args(["/bin/sh", "-c", &script, "sh", dir])
        .output()?;
    if out.status.success() {
        return Ok(());
    }
    Err(invalid(format!(
        "--wsl-store-dir {} cannot be used by the default user of WSL: {}",
        printable(dir),
        printable(&setup::failure_text(&out))
    )))
}

struct Settings<'a> {
    windows: &'a Path,
    linux: &'a str,
    distro: &'a str,
    peer: Option<&'a str>,
    store: Option<&'a str>,
    wsl_store: Option<&'a str>,
    mode: Option<Mode>,
    ignore: &'a [String],
}

/// The few settings a user changes; the README lists the others.
fn config_text(s: &Settings<'_>) -> String {
    let mut ignore = String::new();
    for pattern in BUILD_OUTPUTS
        .iter()
        .copied()
        .chain(s.ignore.iter().map(String::as_str))
    {
        ignore += &format!("    {},\n", toml_string(pattern));
    }
    let set = |key: &str, value: Option<&str>| match value {
        Some(v) => format!("{key} = {}\n", toml_string(v)),
        None => String::new(),
    };
    format!(
        "# Written by `jumelle up`. Edit it, then run `jumelle up` again in the folder.\n\
         # All settings: https://github.com/TheotimeC/Jumelle#configuration\n\
         \n\
         windows = {}\n\
         linux = {}\n\
         distro = {}\n\
         {}\
         # Replaced and deleted files are kept here on each side, not in the project.\n\
         {}{}\
         mode = {}   # or \"push-only\" (WSL -> Windows), \"pull-only\", \"paused\"\n\
         \n\
         # Never synced (gitignore syntax). `.git` never is.\n\
         ignore = [\n\
         {ignore}\
         #   \".env\", \".env.*\",   # keep secrets away from what runs in WSL\n\
         ]\n\
         \n\
         # Uncomment to go easy on this PC.\n\
         # [limits]\n\
         # priority = \"low\"\n\
         # cpu = \"25%\"\n",
        toml_string(&s.windows.display().to_string()),
        toml_string(s.linux),
        toml_string(s.distro),
        set("peer", s.peer),
        set("store-dir", s.store),
        set("wsl-store-dir", s.wsl_store),
        toml_string(&s.mode.unwrap_or_default().to_string()),
    )
}

// ---------------------------------------------------------------------------------------
// The commands.

/// Longest wait for WSL and the peer to start.
const CONNECT_WAIT: Duration = Duration::from_secs(120);
/// How long a failing connection is given to recover (WSL may be starting).
const RETRY_WAIT: Duration = Duration::from_secs(20);

/// Waits for the session's first round; `None` if it still copies at the end of `timeout`.
fn first_sync(name: &str, timeout: Duration) -> io::Result<Option<SyncReport>> {
    let gone = || io::Error::other("the daemon stopped; see `jumelle daemon status`");
    let started = Instant::now();
    let mut failing: Option<Instant> = None;
    let mut client = daemon::client(Duration::from_secs(30), false)?.ok_or_else(gone)?;
    loop {
        let host = route::list(&mut client)?
            .into_iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
            .map(|e| e.host)
            .ok_or_else(gone)?;
        if host == "running" {
            break;
        }
        if host.starts_with("error:") {
            return Err(io::Error::other(host));
        }
        if host.starts_with(route::WAITING) {
            return Err(io::Error::new(
                io::ErrorKind::ResourceBusy,
                format!("session `{name}` is {host}: stop that `jumelle run` or `watch`"),
            ));
        }
        if host.starts_with("reconnecting:") {
            if failing.get_or_insert_with(Instant::now).elapsed() > RETRY_WAIT {
                return Err(io::Error::other(format!(
                    "{host} (the daemon keeps trying; `jumelle doctor --session {name}` checks \
                     each part)"
                )));
            }
        } else {
            failing = None;
        }
        if started.elapsed() > CONNECT_WAIT {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("WSL and the peer did not start within {CONNECT_WAIT:?} ({host})"),
            ));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let left = timeout.min(Duration::from_millis(ipc::MAX_TIMEOUT_MS));
    let reply = daemon::request(
        &mut client,
        &Request::Flush {
            session: Some(name.to_owned()),
            timeout_ms: left.as_millis() as u64,
        },
    )?;
    if reply.kind == ReplyKind::Timeout {
        return Ok(None);
    }
    route::failure(&reply)?;
    let body: ReportBody = reply
        .body_as()
        .map_err(|e| io::Error::other(format!("daemon: {e}")))?;
    config::report_from_value(&body.report).map(Some)
}

/// True if `root` or a folder in it is a git repository.
fn holds_git(root: &Path) -> bool {
    root.join(".git").exists()
        || std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .any(|e| e.path().join(".git").exists())
}

pub fn up(args: &UpArgs) -> io::Result<u8> {
    let say = |text: &str| {
        if !args.json {
            println!("{}", printable(text));
        }
    };
    let root = folder(args)?;
    let dir = config::local_dir("sessions").ok_or(registry::RegistryError::NoFolder)?;
    let registry = Registry::load_default()?;
    let known = known(&registry);
    let source = source(&root, args.name.as_deref(), &registry, &known, &dir)?;

    // The pair: from its config, or chosen here.
    let peer_asked = args.peer.as_deref().unwrap_or(config::DEFAULT_PEER);
    let (linux, distro, peer) = match &source {
        Source::Session(_, file) | Source::File(_, file) | Source::Own(_, _, file) => {
            let r = resolve_file(file)?;
            if place(&root, &r.pair.windows_root) != Place::Same {
                return Err(invalid(format!(
                    "{} is for {}, not for this folder",
                    shown(file),
                    shown(&r.pair.windows_root)
                )));
            }
            if let Some(flag) = differs(args, &r) {
                return Err(invalid(format!(
                    "this folder has settings already, and {flag} says otherwise: edit {}, then \
                     run `jumelle up` without {flag}",
                    shown(file)
                )));
            }
            if matches!(source, Source::Own(..)) {
                check_confirmed(args, &r)?;
            }
            (r.pair.linux_root, r.pair.distribution, r.pair.peer)
        }
        Source::New(..) => {
            let linux = match &args.wsl {
                Some(l) => check_linux(l)?,
                None => check_linux(&format!(
                    "~/{}",
                    root.file_name().unwrap_or_default().to_string_lossy()
                ))?,
            };
            let distro = pick_distro(args.distro.as_deref())?;
            (linux, distro, peer_asked.to_owned())
        }
    };
    let is_new = matches!(source, Source::New(..) | Source::Own(..));
    let others: &[Known] = match source {
        Source::Session(..) => &[],
        _ => &known,
    };
    let look = look(&distro, &linux, others)?;
    check_look(&look, &linux, !is_new || args.wsl.is_some(), others)?;
    if !root.exists() && look.found != Found::Used {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "neither {} nor {} in {} has anything to sync",
                shown(&root),
                printable(&linux),
                printable(&look.distro)
            ),
        ));
    }

    if let Some(dir) = args.wsl_store_dir.as_deref().filter(|_| is_new) {
        check_linux(dir).map_err(|_| {
            invalid(format!(
                "--wsl-store-dir must be ~/name or /path/name, not {:?}",
                printable(dir)
            ))
        })?;
        look.check_store(dir)?;
        make_wsl_folder(&distro, dir)?;
    }

    // From here on, things change.
    if let Some(done) = setup::ensure_peer(&distro, &peer)? {
        say(&done);
    }
    let (name, file) = match &source {
        Source::Session(name, file)
        | Source::File(name, file)
        | Source::New(name, file)
        | Source::Own(name, file, _) => (name.clone(), file.clone()),
    };
    if is_new {
        let pair = FolderPair {
            windows_root: root.clone(),
            distribution: distro.clone(),
            linux_root: linux.clone(),
            peer: peer.clone(),
        };
        let mut store = match &args.store_dir {
            Some(dir) => Some(checked_store(dir, &pair)?),
            None => store_for(&root, config::home_dir().as_deref()),
        };
        if let Some(text) = store.as_ref().filter(|_| args.store_dir.is_none()) {
            let checked = config::store_dir(text, None, config::home_dir().as_deref())
                .and_then(|dir| pair.check_windows_store(&dir));
            if let Err(e) = checked {
                say(&format!(
                    "note: replaced and deleted files are kept in {}\\.jumelle, inside the \
                     project ({e})",
                    root.display()
                ));
                store = None;
            }
        }
        let wsl_store = match &args.wsl_store_dir {
            Some(dir) => Some(dir.trim_end_matches('/').to_owned()),
            None => look.store(),
        };
        if wsl_store.is_none() {
            say(&format!(
                "note: in WSL, replaced and deleted files are kept in {linux}/.jumelle, inside \
                 the project: there is no other place for them on the mount it is on"
            ));
        }
        for m in look.inside() {
            say(&format!(
                "note: {} is a mount of its own inside the project: files there can be added \
                 but not replaced or deleted by a sync",
                m.target
            ));
        }
        std::fs::create_dir_all(&dir)?;
        let text = if let Source::Own(_, _, own) = &source {
            let (text, left_out) =
                config::text_for_copy(own, &pair, store.as_deref(), wsl_store.as_deref())?;
            if !left_out.is_empty() {
                say(&format!(
                    "note: not taken over from the project's {}: {} (set them in the settings \
                     below if you want them)",
                    config::CONFIG_FILE,
                    left_out.join(", ")
                ));
            }
            format!(
                "# Copied by `jumelle up` from the project's own {}, which is not read any \
                 more.\n# Edit this file, then run `jumelle up` again in the folder.\n\n{text}",
                config::CONFIG_FILE
            )
        } else {
            config_text(&Settings {
                windows: &root,
                linux: &linux,
                distro: &distro,
                peer: args.peer.as_deref(),
                store: store.as_deref(),
                wsl_store: wsl_store.as_deref(),
                mode: args.mode.map(Mode::from),
                ignore: &args.ignore,
            })
        };
        registry::write_atomic(&file, text.as_bytes())?;
    }
    let register = |name: &str| route::add_session(name, &file);
    if let Source::Session(name, _) = &source {
        // Hosted: hosted again, with the settings as they are now.
        let hosted = match daemon::client(Duration::from_secs(30), false)? {
            Some(mut c) => route::list(&mut c)?
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(name)),
            None => None,
        };
        if hosted.is_some_and(|e| !route::is_waiting(&e)) {
            // Everything the daemon would refuse is refused here, before it lets go.
            config::resolve(&SyncArgs {
                session: Some(name.clone()),
                ..SyncArgs::default()
            })?;
            route::remove_session(name)?;
            register(name)?;
        }
    } else if let Err(e) = register(&name) {
        if is_new {
            let _ = std::fs::remove_file(&file);
        }
        return Err(e);
    }
    if let daemon::Running::Already(server, _) = daemon::ensure_running()?
        && !server.compatible()
    {
        return Err(io::Error::other(format!(
            "the daemon that runs is jumelle {}: `jumelle daemon stop`, then `jumelle up` again",
            printable(&server.version)
        )));
    }
    if !args.no_autostart
        && let Err(e) = autostart::enable()
    {
        eprintln!("warning: the daemon will not start at logon: {e}");
    }
    say(&format!(
        "{name}: {} <-> {}:{linux}",
        root.display(),
        look.distro
    ));

    let report = first_sync(&name, args.timeout)?;
    let code = match &report {
        Some(r) if r.is_converged() => 0,
        _ => 1,
    };
    let starts = autostart::is_enabled();
    if args.json {
        println!(
            "{}",
            jumelle::status::to_safe_json(&serde_json::json!({
                "name": name, "windows": root, "linux": linux, "distro": look.distro,
                "config": file, "new": is_new, "autostart": starts,
                "state": match &report {
                    None => "copying",
                    Some(_) if code == 0 => "synced",
                    Some(_) => "attention",
                },
                "report": report.as_ref().map(config::report_value),
            }))
        );
        return Ok(code);
    }
    match &report {
        None => say("still copying, in the background: `jumelle status` shows how it goes"),
        Some(r) if code == 0 => say(&format!(
            "in sync: {} file(s) on Windows, {} in WSL",
            r.windows_files, r.wsl_files
        )),
        Some(r) => crate::print_report(r, Output::default()),
    }
    say(&format!(
        "runs in the background{}. Settings: {}. Stop: jumelle down",
        if starts { ", also after a restart" } else { "" },
        file.display()
    ));
    if is_new {
        notes(&root, &look.distro);
    }
    Ok(code)
}

/// What a new user would otherwise find out later.
fn notes(root: &Path, distro: &str) {
    if holds_git(root) {
        println!("note: .git stays on Windows: commit from there, not from WSL");
    }
    let said = setup::wsl(distro)
        .args(["/bin/sh", "-c", setup::SECURITY_PROBE])
        .output()
        .map(|out| setup::text(&out.stdout))
        .unwrap_or_default();
    if !said.is_empty() && !isolate::openings(&setup::Probe::split(&said)).is_empty() {
        println!(
            "note: programs in {} can still open the rest of this PC (/mnt/c): `jumelle isolate` \
             closes that",
            printable(distro)
        );
    }
}

/// The session `text` names: by its name, or by a folder that is its folder or inside it.
fn find<'a>(
    text: Option<&str>,
    registry: &'a Registry,
    known: &'a [Known],
) -> io::Result<&'a registry::Entry> {
    if let Some(entry) = text
        .filter(|t| registry::check_name(t).is_ok())
        .and_then(|t| registry.get(t))
    {
        return Ok(entry);
    }
    let folder = std::path::absolute(text.unwrap_or("."))?;
    session_of(&folder, false, known)
        .and_then(|k| registry.get(&k.name))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "no session syncs {} (`jumelle session list` shows them)",
                    printable(text.unwrap_or("this folder"))
                ),
            )
        })
}

/// The registered session a command without folders is about: the one that syncs the
/// current folder, or a folder around it. A `./jumelle.toml` comes before the latter only:
/// `up` runs a copy of a project's own file, which any `git pull` can change since.
pub(crate) fn session_here() -> io::Result<Option<String>> {
    let own = Path::new(config::CONFIG_FILE).is_file();
    let registry = match Registry::load_default() {
        Ok(registry) => registry,
        Err(_) if own => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let folder = std::env::current_dir()?;
    Ok(session_of(&folder, own, &known(&registry)).map(|k| k.name.clone()))
}

/// The session that syncs `folder` itself, or without `exact` a folder around it.
fn session_of<'a>(folder: &Path, exact: bool, known: &'a [Known]) -> Option<&'a Known> {
    known.iter().find(|k| match place(folder, &k.windows) {
        Place::Same => true,
        Place::Inside => !exact,
        Place::Around | Place::Apart => false,
    })
}

pub fn down(args: &DownArgs) -> io::Result<u8> {
    let registry = Registry::load_default()?;
    let known = known(&registry);
    let entry = find(args.session.as_deref(), &registry, &known)?;
    let removed = route::remove_session(&entry.name)?;
    // The last one: nothing is left for the daemon to do, now or at logon.
    let last = Registry::load_default()?.sessions.is_empty();
    if last {
        daemon::stop_running()?;
        if let Err(e) = autostart::disable() {
            eprintln!("warning: {e}");
        }
    }
    if args.json {
        println!(
            "{}",
            jumelle::status::to_safe_json(&serde_json::json!({
                "name": removed.name, "config": entry.config, "daemon_stopped": last,
                "final_flush": removed.final_flush,
            }))
        );
    } else {
        println!("{}", printable(&removed.message));
        println!(
            "the files on both sides and the settings ({}) stay; `jumelle up` starts again{}",
            shown(&entry.config),
            if last {
                ". No session is left: the daemon stopped, and no longer starts at logon"
            } else {
                ""
            }
        );
    }
    Ok(removed.exit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn known_at(name: &str, windows: &Path, linux: &str) -> Known {
        Known {
            name: name.into(),
            config: windows.join("x.toml"),
            windows: windows.into(),
            linux: linux.into(),
            distro: "Ubuntu".into(),
        }
    }

    #[test]
    fn a_folder_names_the_session_that_syncs_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (app, other) = (tmp.path().join("app"), tmp.path().join("other"));
        std::fs::create_dir_all(app.join("src")).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let known = [known_at("app", &app, "~/app")];
        let name = |p: &Path, exact| session_of(p, exact, &known).map(|k| k.name.as_str());
        assert_eq!(name(&app, false), Some("app"));
        assert_eq!(name(&app, true), Some("app"));
        assert_eq!(name(&app.join("src"), false), Some("app"));
        assert_eq!(name(&app.join("src"), true), None);
        assert_eq!(name(&other, false), None);
        assert_eq!(name(tmp.path(), false), None);
    }

    #[test]
    fn session_names_come_from_folder_names() {
        let name = |p: &str| name_of(Path::new(p));
        assert_eq!(name("/w/my-app.v2"), "my-app.v2");
        assert_eq!(name("/w/Mon projet (été)"), "Mon-projet---t");
        assert_eq!(name("/w/.config"), "config");
        assert_eq!(name("/w/日本"), "project");
        for p in ["/w/-x-", "/w/...", "/", "/w/é"] {
            assert!(registry::check_name(&name(p)).is_ok(), "{p}");
        }
        assert!(registry::check_name(&format!("{}-99", name(&"a".repeat(300)))).is_ok());
    }

    #[test]
    fn folders_that_hold_more_than_projects_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Users");
        let profile = base.join("me");
        let own = profile.join("AppData").join("Local").join("jumelle");
        let windows = tmp.path().join("Windows");
        let project = profile.join("work").join("app");
        for d in [&own, &windows, &project] {
            std::fs::create_dir_all(d).unwrap();
        }
        let check = |p: &Path| check_folder(p, Some(&profile), Some(&windows), Some(&own));
        assert!(check(&project).is_ok());
        assert!(check(&profile.join("work")).is_ok(), "a folder of projects");
        for bad in [
            tmp.path().to_path_buf(),
            base.clone(),
            profile.clone(),
            profile.join("AppData"),
            own.join("state"),
            windows.join("System32"),
            tmp.path().ancestors().last().unwrap().to_path_buf(),
        ] {
            assert!(check(&bad).is_err(), "{}", bad.display());
        }
        #[cfg(windows)]
        for share in [r"\\wsl.localhost\Ubuntu\home\me\app", r"\\server\share\app"] {
            assert!(check(Path::new(share)).is_err(), "{share}");
        }
    }

    #[test]
    fn a_folder_is_new_known_or_overlaps_a_session() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let docs = tmp.path().join("Docs");
        let app = docs.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let mut registry = Registry::default();
        let new = |name: &str| Source::New(name.into(), dir.join(format!("{name}.toml")));
        assert_eq!(
            source(&app, None, &registry, &[], &dir).unwrap(),
            new("app")
        );
        assert_eq!(
            source(&app, Some("web"), &registry, &[], &dir).unwrap(),
            new("web")
        );

        // Another folder of that name is registered: the next free name.
        let other = tmp.path().join("other").join("app");
        std::fs::create_dir_all(&other).unwrap();
        registry.add("app", dir.join("app.toml")).unwrap();
        let sessions = [known_at("app", &other, "~/other")];
        assert_eq!(
            source(&app, None, &registry, &sessions, &dir).unwrap(),
            new("app-2")
        );
        assert!(source(&app, Some("APP"), &registry, &sessions, &dir).is_err());

        // The same folder, one inside a session's, one around it.
        let sessions = [known_at("docs", &docs, "~/docs/")];
        assert!(matches!(
            source(&docs, None, &registry, &sessions, &dir).unwrap(),
            Source::Session(n, _) if n == "docs"
        ));
        let inside = source(&app, None, &registry, &sessions, &dir).unwrap_err();
        assert!(inside.to_string().contains("~/docs/app"), "{inside}");
        let sessions = [known_at("app", &app, "~/app")];
        let around = source(&docs, None, &registry, &sessions, &dir).unwrap_err();
        assert!(around.to_string().contains("jumelle down app"), "{around}");
    }

    #[test]
    fn earlier_settings_are_used_again_and_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let app = tmp.path().join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&dir).unwrap();
        let write = |file: &Path, windows: &Path| {
            let text = format!(
                "windows = {}\nlinux = \"~/app\"\n",
                toml_string(&windows.display().to_string())
            );
            std::fs::write(file, text).unwrap();
        };
        let file = dir.join("app.toml");
        let registry = Registry::default();
        write(&file, &app);
        assert_eq!(
            source(&app, None, &registry, &[], &dir).unwrap(),
            Source::File("app".into(), file.clone())
        );
        // Another folder's settings, or a file nobody can read: left alone.
        write(&file, &tmp.path().join("elsewhere"));
        let next = Source::New("app-2".into(), dir.join("app-2.toml"));
        assert_eq!(source(&app, None, &registry, &[], &dir).unwrap(), next);
        std::fs::write(&file, "windows = [").unwrap();
        assert_eq!(source(&app, None, &registry, &[], &dir).unwrap(), next);
        assert!(source(&app, Some("app"), &registry, &[], &dir).is_err());
        // The project's own jumelle.toml is copied, once.
        let own = app.join("jumelle.toml");
        std::fs::write(
            &own,
            "windows = '.'\nlinux = '~/app'\nstore-dir = '../kept'\nmode = 'push-only'\n\
             mass-delete = { count = 1000000 }\n[watch]\ndebounce = '1s'\n",
        )
        .unwrap();
        let copy = dir.join("app-2.toml");
        assert_eq!(
            source(&app, None, &registry, &[], &dir).unwrap(),
            Source::Own("app-2".into(), copy.clone(), own.clone())
        );
        let mut pair = resolve_file(&own).unwrap().pair;
        pair.windows_root = app.clone();
        let (text, left_out) =
            config::text_for_copy(&own, &pair, Some("~/.kept"), Some("~/.kept-wsl")).unwrap();
        assert_eq!(left_out, ["mass-delete", "store-dir"]);
        assert!(!text.contains("mass-delete"), "{text}");
        std::fs::write(&copy, &text).unwrap();
        let c = resolve_file(&copy).unwrap();
        assert_eq!(c.pair.windows_root, app);
        assert_eq!(c.mode, Mode::PushOnly);
        assert!(c.store_dir.is_some_and(|s| s.ends_with(".kept")));
        assert!(text.contains("wsl-store-dir = \"~/.kept-wsl\""), "{text}");
        assert_eq!(c.watch.debounce, Duration::from_secs(1));
        std::fs::write(&own, "windows = '.'\nlinux = '~/.ssh'\n").unwrap();
        assert_eq!(
            source(&app, None, &registry, &[], &dir).unwrap(),
            Source::File("app-2".into(), copy)
        );
    }

    #[test]
    fn the_written_config_resolves_to_what_was_asked() {
        let tmp = tempfile::tempdir().unwrap();
        let app = tmp.path().join("it's \"mine\" #1".replace('"', "'"));
        std::fs::create_dir_all(&app).unwrap();
        let file = tmp.path().join("s.toml");
        let ignore = vec!["*.log".to_owned(), "a\\ b\"/".to_owned()];
        let settings = Settings {
            windows: &app,
            linux: "~/my app",
            distro: "Ubuntu-24.04",
            peer: None,
            store: Some("~/.jumelle-stores"),
            wsl_store: Some("~/.local/state/jumelle"),
            mode: Some(Mode::PushOnly),
            ignore: &ignore,
        };
        std::fs::write(&file, config_text(&settings)).unwrap();
        let r = resolve_file(&file).unwrap();
        assert_eq!(r.pair.windows_root, app);
        assert_eq!(r.pair.linux_root, "~/my app");
        assert_eq!(r.pair.distribution, "Ubuntu-24.04");
        assert_eq!(r.pair.peer, config::DEFAULT_PEER);
        assert_eq!(r.mode, Mode::PushOnly);
        assert!(r.store_dir.is_some_and(|s| s.ends_with(".jumelle-stores")));

        // The same command again asks for nothing new; other flags do.
        let mut args = UpArgs {
            wsl: Some("~/my app/".into()),
            distro: Some("ubuntu-24.04".into()),
            ..UpArgs::default()
        };
        let r = resolve_file(&file).unwrap();
        assert_eq!(differs(&args, &r), None);
        args.mode = Some(ModeArg::TwoWay);
        assert_eq!(differs(&args, &r), Some("--mode"));
        args.wsl = Some("~/other".into());
        assert_eq!(differs(&args, &r), Some("--wsl"));

        // Settings that came with the project: all that says where and what must be named.
        let mut r = resolve_file(&file).unwrap();
        r.pair.peer = "~/my app/run-me".into();
        let refused = |args: &UpArgs, r: &Resolved| check_confirmed(args, r).unwrap_err();
        let mut args = UpArgs::default();
        let all = "jumelle up --wsl '~/my app' --distro 'Ubuntu-24.04' --peer '~/my app/run-me'";
        assert!(refused(&args, &r).to_string().ends_with(all));
        args.wsl = Some("~/my app".into());
        assert!(refused(&args, &r).to_string().ends_with(all));
        args.distro = Some("Ubuntu-24.04".into());
        assert!(refused(&args, &r).to_string().ends_with(all));
        args.peer = Some(r.pair.peer.clone());
        assert!(check_confirmed(&args, &r).is_ok());
        // Never a command to paste that would run another one.
        args.wsl = None;
        for bad in [
            "~/a'; calc; '",
            "~/a\u{2019}; calc",
            "~/a & calc",
            "~/$(calc)",
            "~/a\nb",
        ] {
            r.pair.linux_root = bad.into();
            let e = refused(&args, &r).to_string();
            assert!(!e.contains("jumelle up --wsl"), "{e}");
        }

        // Every line offered as a comment is valid once uncommented.
        let text = std::fs::read_to_string(&file).unwrap();
        let text = text
            .replace("#   \".env\"", "    \".env\"")
            .replace("# [limits]", "[limits]")
            .replace("# priority", "priority")
            .replace("# cpu", "cpu");
        std::fs::write(&file, text).unwrap();
        assert!(resolve_file(&file).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn the_store_is_on_the_drive_of_the_folder() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(
            store_for(tmp.path(), Some(tmp.path())).as_deref(),
            Some("~/.jumelle-stores")
        );
        let drive = tmp.path().display().to_string()[..2].to_uppercase();
        assert_eq!(
            store_for(tmp.path(), Some(Path::new(r"\\server\home"))).unwrap(),
            format!(r"{drive}\.jumelle-stores")
        );
    }

    #[test]
    fn docker_distributions_are_never_picked() {
        assert_eq!(
            usable("docker-desktop\r\nUbuntu\r\ndocker-desktop-data\r\n\r\n"),
            ["Ubuntu"]
        );
        assert!(usable("").is_empty());
        assert!(pick_distro(Some("docker-desktop")).is_err());
        assert_eq!(pick_distro(Some("Debian")).unwrap(), "Debian");
    }

    #[test]
    fn wsl_folders_are_folders_of_their_own() {
        assert_eq!(check_linux("~/app/").unwrap(), "~/app");
        assert_eq!(check_linux("/srv/my app").unwrap(), "/srv/my app");
        for bad in [
            "",
            "~",
            "~/",
            "/",
            "app",
            "~/a/../..",
            "~/./a",
            "~x/a",
            "~/a\nb",
        ] {
            assert!(check_linux(bad).is_err(), "{bad:?}");
        }
        let at = |real: &str, found: Found| Look {
            distro: "Ubuntu".into(),
            home: "/home/me".into(),
            found,
            real: real.into(),
            others: vec!["/home/me/docs".into()],
            beside: true,
            mounts: setup::mounts(TABLE),
        };
        let docs = [known_at("docs", Path::new("/w/docs"), "~/docs")];
        let check = |real: &str, found, chosen| {
            check_look(&at(real, found), "~/x", chosen, &docs).map_err(|e| e.to_string())
        };
        assert!(check("/home/me/app", Found::Missing, false).is_ok());
        assert!(check("/home/me/docs2", Found::Empty, false).is_ok());
        assert!(
            check("/mnt/data/app", Found::Missing, false).is_ok(),
            "a Linux disk"
        );
        // Not empty: only when the user named it.
        assert!(check("/home/me/app", Found::Used, true).is_ok());
        assert!(
            check("/home/me/app", Found::Used, false)
                .unwrap_err()
                .contains("--wsl")
        );
        for bad in [
            "/mnt/c/work/app",
            "/home/me",
            "/home",
            "/home/me/docs",
            "/home/me/docs/a",
        ] {
            assert!(check(bad, Found::Missing, true).is_err(), "{bad}");
        }
        assert!(check("/home/me/f", Found::NotAFolder, true).is_err());
        // Another distribution's ~/docs is another folder.
        let mut elsewhere = known_at("docs", Path::new("/w/docs"), "~/docs");
        elsewhere.distro = "Debian".into();
        let look = at("/home/me/docs", Found::Missing);
        assert!(check_look(&look, "~/docs", false, &[elsewhere]).is_ok());
    }

    /// `C:` mounted as usual, `C:\Docs` alone somewhere else and inside a WSL folder, a
    /// data disk, and a folder that is a mount of its own.
    const TABLE: &str = "/dev/sdc / ext4 rw 0 0\n\
        C:\\134 /mnt/c 9p rw,aname=drvfs;path=C:\\ 0 0\n\
        C:\\134Docs /srv/docs 9p rw,aname=drvfs;path=C:\\Docs 0 0\n\
        C:\\134My\\040Docs /home/me/mixed/win\\040docs drvfs rw 0 0\n\
        /dev/sdd /data ext4 rw 0 0\n\
        /dev/sdd /srv/own ext4 rw 0 0\n\
        /dev/sdd /home/me/part/data ext4 rw 0 0\n";

    /// A Windows folder can be mounted anywhere, not only under /mnt/<letter>.
    #[test]
    fn a_windows_folder_mounted_in_wsl_is_never_the_wsl_side() {
        let look = |real: &str| Look {
            distro: "Ubuntu".into(),
            home: "/home/me".into(),
            found: Found::Used,
            real: real.into(),
            others: Vec::new(),
            beside: true,
            mounts: setup::mounts(TABLE),
        };
        let check = |real: &str| check_look(&look(real), "~/x", true, &[]);
        for (bad, why) in [
            ("/srv/docs", r"C:\Docs"),
            ("/srv/docs/app", r"C:\Docs"),
            ("/home/me/mixed", r"C:\My Docs"),
            ("/home/me/mixed/win docs/app", r"C:\My Docs"),
        ] {
            let e = check(bad).unwrap_err().to_string();
            assert!(e.contains(why), "{bad}: {e}");
        }
        for good in [
            "/srv/docs2",
            "/home/me/mixed2",
            "/data/docs",
            "/home/me/part",
        ] {
            assert!(check(good).is_ok(), "{good}");
        }
        assert_eq!(look("/home/me/part").inside().count(), 1);
        assert_eq!(look("/home/me/app").inside().count(), 0);
    }

    #[test]
    fn the_wsl_store_is_outside_the_folder_on_its_mount() {
        let store = |real: &str, beside: bool, other: &str| {
            Look {
                distro: "Ubuntu".into(),
                home: "/home/me".into(),
                found: Found::Empty,
                real: real.into(),
                others: vec![other.into()],
                beside,
                mounts: setup::mounts(TABLE),
            }
            .store()
        };
        let home = Some("~/.local/state/jumelle".to_owned());
        assert_eq!(store("/home/me/Docs", false, "/x"), home);
        assert_eq!(store("/srv/app", false, "/x"), home, "the same disk");
        // Another disk: next to the folder, if the user may write there.
        let beside = Some("/data/.jumelle-stores".to_owned());
        assert_eq!(store("/data/docs", true, "/x"), beside);
        assert_eq!(store("/data/docs", false, "/x"), None);
        assert_eq!(
            store("/data/docs", true, "/data"),
            None,
            "in another's folder"
        );
        // A mount of its own has nothing beside it on the same mount.
        assert_eq!(store("/srv/own", true, "/x"), None);
        let chosen = |dir: &str| {
            Look {
                distro: "Ubuntu".into(),
                home: "/home/me".into(),
                found: Found::Empty,
                real: "/home/me/Docs".into(),
                others: vec!["/home/me/other".into()],
                beside: true,
                mounts: setup::mounts(TABLE),
            }
            .check_store(dir)
            .is_ok()
        };
        assert!(chosen("~/.x/y") && chosen("/var/lib/x") && chosen("/home/me/Docs2"));
        for bad in [
            "~/Docs/x",
            "/home/me/Docs",
            "~/other/x",
            "/data/x",
            "/mnt/c/x",
        ] {
            assert!(!chosen(bad), "{bad}");
        }
        // Never in the folder itself, nor in another session's.
        let beside = Some("/home/me/.jumelle-stores".to_owned());
        assert_eq!(store("/home/me/.local", true, "/x"), beside);
        assert_eq!(store("/home/me/app", true, "/home/me/.local"), beside);
    }

    #[test]
    fn the_look_into_wsl_is_parsed_strictly() {
        assert_eq!(
            parse_look(
                "Ubuntu\nused\n/home/me/app\n/home/me\n/data/docs\nbeside\n/dev/sdc / ext4 rw 0 0\n",
                1
            ),
            Some(Look {
                distro: "Ubuntu".into(),
                home: "/home/me".into(),
                found: Found::Used,
                real: "/home/me/app".into(),
                others: vec!["/data/docs".into()],
                beside: true,
                mounts: setup::mounts("/dev/sdc / ext4 rw 0 0"),
            })
        );
        for bad in [
            "",
            "Ubuntu\nused\n\n/home/me\n/b",
            "Ubuntu\nhm\n/a\n/home/me\n/b",
            "Ubuntu\nused\n/a",
            "Ubuntu\nused\n/a\n/home/me",
            "Ubuntu\nused\n/a\n/home/me\n/b\n/c",
            "Ubuntu\nused\n/a\n/home/me\n/b\n/c\nbeside",
            "Ubuntu\nused\n/a\n/home/me\n/b",
        ] {
            assert_eq!(parse_look(bad, 1), None, "{bad:?}");
        }
    }
}
