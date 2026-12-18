//! `jumelle restore`: list the versions kept in `.jumelle/trash` and `.jumelle/conflicts`
//! on both sides, and put one back (ADR 0013).

use crate::config::{self, SyncArgs, TransportArg};
use clap::{Args, ValueEnum};
use jumelle::{Preserved, PreservedId, RestoreOutcome, Session, Side, human_bytes, printable};
use std::{io, path::PathBuf};

#[derive(Args)]
pub struct RestoreArgs {
    /// With --list: only versions of this path or below it. Otherwise: the version to
    /// restore, as an ID from --list (`trash/<batch>/<path>` or `conflicts/<batch>/<path>`)
    /// or as a path (its newest kept version).
    #[arg(value_name = "ID|PATH")]
    target: Option<String>,
    /// List the kept versions, newest first, instead of restoring one.
    #[arg(short, long)]
    list: bool,
    /// Only this side's versions (needed when both sides keep versions of a path).
    #[arg(long, value_enum)]
    side: Option<SideArg>,
    /// Restore to this path (inside the same folder) instead of the original one.
    #[arg(long, value_name = "NEW-PATH")]
    to: Option<String>,
    /// Windows folder (overrides `windows` in the config).
    #[arg(long, value_name = "PATH")]
    windows: Option<PathBuf>,
    /// Linux folder: absolute or ~/... (overrides `linux`).
    #[arg(long, visible_alias = "wsl", value_name = "PATH")]
    linux: Option<String>,
    /// Config file (default: ./jumelle.toml if it exists).
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// WSL distribution (default: the WSL default distribution).
    #[arg(short, long)]
    distro: Option<String>,
    /// Linux path of jumelle-peer [default: ~/.local/bin/jumelle-peer].
    #[arg(long)]
    peer: Option<String>,
    /// Transport between Windows and WSL.
    #[arg(long, value_enum)]
    transport: Option<TransportArg>,
    /// Print the list or the result as JSON.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum SideArg {
    Windows,
    Wsl,
}

impl From<SideArg> for Side {
    fn from(s: SideArg) -> Self {
        match s {
            SideArg::Windows => Side::Windows,
            SideArg::Wsl => Side::Wsl,
        }
    }
}

pub fn run(args: &RestoreArgs) -> io::Result<u8> {
    let sync = SyncArgs {
        windows: args.windows.clone(),
        wsl: args.linux.clone(),
        config: args.config.clone(),
        distro: args.distro.clone(),
        peer: args.peer.clone(),
        transport: args.transport,
        ..SyncArgs::default()
    };
    let r = config::resolve(&sync)?;
    let side = args.side.map(Side::from);
    if args.list {
        if args.to.is_some() {
            return Err(input("--to only applies when restoring, not with --list"));
        }
        // Holds the pair lock like a sync: the list matches what a sync would see.
        let mut session = r.pair.connect(r.transport, r.options.clone())?;
        let list = session.preserved(side, args.target.as_deref())?;
        print_list(&list, args.json);
        return Ok(0);
    }
    let Some(target) = args.target.as_deref() else {
        return Err(input(
            "what to restore? Give an ID or a path (see `jumelle restore --list`)",
        ));
    };
    let mut session = r.pair.connect(r.transport, r.options.clone())?;
    let (side, id) = choose(&mut session, side, target)?;
    let to = args.to.clone().unwrap_or_else(|| id.path.clone());
    match session.restore(side, &id, Some(&to)) {
        Ok(outcome) => {
            print_restored(side, &id, &to, outcome, args.json);
            Ok(0)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Err(io::Error::new(
            e.kind(),
            format!(
                "{e}. Restore it elsewhere with --to NEW-PATH, or move the existing file first"
            ),
        )),
        Err(e) => Err(e),
    }
}

/// The side and version `target` names: an ID, or a path (its newest kept version).
fn choose(
    session: &mut Session,
    side: Option<Side>,
    target: &str,
) -> io::Result<(Side, PreservedId)> {
    let (path, id) = match PreservedId::parse(target) {
        Some(id) => (id.path.clone(), Some(id)),
        None => (target.trim_matches('/').replace('\\', "/"), None),
    };
    // Versions of exactly that path, newest first.
    let found: Vec<Preserved> = session
        .preserved(side, Some(&path))?
        .into_iter()
        .filter(|p| p.id.path == path && id.as_ref().is_none_or(|id| *id == p.id))
        .collect();
    let Some(newest) = found.first() else {
        let what = match &id {
            Some(id) => format!("no kept version {id}"),
            None => format!("no kept version of {path}"),
        };
        let place = side.map_or("on either side".to_owned(), |s| {
            format!("in the {s} folder")
        });
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "{} {place} (see `jumelle restore --list`)",
                printable(&what)
            ),
        ));
    };
    if found.iter().any(|p| p.side != newest.side) {
        // Batch times come from each side's clock: never compared across sides.
        return Err(input(&format!(
            "both folders keep versions of {}: choose one with --side windows or --side wsl \
             (see `jumelle restore --list {}`)",
            printable(&path),
            printable(&path)
        )));
    }
    Ok((newest.side, newest.id.clone()))
}

fn input(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.to_owned())
}

fn side_name(side: Side) -> &'static str {
    match side {
        Side::Windows => "windows",
        Side::Wsl => "wsl",
    }
}

fn other(side: Side) -> Side {
    match side {
        Side::Windows => Side::Wsl,
        Side::Wsl => Side::Windows,
    }
}

/// `2026-12-14 15:30:12`: the UTC time of the sync that kept the version, from its batch
/// name (`YYYYMMDDTHHMMSSZ-xxxx`, already checked by `PreservedId`).
fn when(id: &PreservedId) -> String {
    let b = id.batch.as_bytes();
    let text = |r: std::ops::Range<usize>| String::from_utf8_lossy(b.get(r).unwrap_or(b"?"));
    format!(
        "{}-{}-{} {}:{}:{}",
        text(0..4),
        text(4..6),
        text(6..8),
        text(9..11),
        text(11..13),
        text(13..15)
    )
}

fn print_list(list: &[Preserved], json: bool) {
    if json {
        let items: Vec<_> = list
            .iter()
            .map(|p| {
                serde_json::json!({
                    "id": p.id.to_string(),
                    "side": side_name(p.side),
                    "store": p.id.store,
                    "batch": p.id.batch,
                    "time": format!("{}Z", when(&p.id).replace(' ', "T")),
                    "path": p.id.path,
                    "size": p.size,
                })
            })
            .collect();
        println!("{}", serde_json::Value::Array(items));
        return;
    }
    if list.is_empty() {
        println!("no kept versions");
        return;
    }
    println!("{:<8} {:<19} {:>10}  ID", "SIDE", "KEPT AT (UTC)", "SIZE");
    for p in list {
        println!(
            "{:<8} {:<19} {:>10}  {}",
            side_name(p.side),
            when(&p.id),
            human_bytes(p.size),
            printable(&p.id.to_string())
        );
    }
    println!(
        "{} version(s). Restore one: jumelle restore <ID> [--side windows|wsl] [--to NEW-PATH]",
        list.len()
    );
}

fn print_restored(side: Side, id: &PreservedId, to: &str, outcome: RestoreOutcome, json: bool) {
    if json {
        let (restored, bytes) = match outcome {
            RestoreOutcome::Restored { bytes } => (true, bytes),
            RestoreOutcome::AlreadyThere => (false, 0),
        };
        println!(
            "{}",
            serde_json::json!({
                "id": id.to_string(),
                "side": side_name(side),
                "to": to,
                "restored": restored,
                "already_there": !restored,
                "bytes": bytes,
            })
        );
        return;
    }
    match outcome {
        RestoreOutcome::Restored { bytes } => println!(
            "restored {} in the {side} folder from {} ({}); the next sync copies it to {}",
            printable(to),
            printable(&id.to_string()),
            human_bytes(bytes),
            other(side)
        ),
        RestoreOutcome::AlreadyThere => println!(
            "{} in the {side} folder already holds that version: nothing to do",
            printable(to)
        ),
    }
}
