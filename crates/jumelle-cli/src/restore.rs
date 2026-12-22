//! `jumelle restore`: list the versions kept in `.jumelle/trash` and `.jumelle/conflicts`
//! on both sides, and put one back (ADR 0013). Through the daemon when it runs the pair,
//! which goes on syncing (ADR 0026); here otherwise.

use crate::{
    config,
    daemon::{self, KeptBody, RestoredBody},
    decide::PairArgs,
    route::{self, Route},
};
use clap::{Args, ValueEnum};
use jumelle::{
    Direction, Mode, Preserved, PreservedId, RestoreOutcome, Session, Side, human_bytes,
    ipc::{self, KeptKey, Request},
    printable,
};
use std::io;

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
    #[command(flatten)]
    pair: PairArgs,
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

/// Where the kept versions are reached.
pub(crate) enum Kept {
    /// A session of our own, which holds the pair lock like a sync: the list matches what a
    /// sync would see.
    Here(Box<Session>),
    /// The daemon's session of this name, between two of its rounds.
    Daemon(ipc::Client, String),
}

impl Kept {
    fn open(pair: &PairArgs) -> io::Result<Self> {
        let route = route::route(
            pair.session.as_deref(),
            || pair.resolve(),
            daemon::FINAL_FLUSH_WAIT,
        )?;
        Ok(match route {
            Route::Daemon(client, name) => Self::Daemon(client, name),
            Route::Local(r) => {
                let session = (r.pair.connect(r.transport, r.options.clone()))
                    .map_err(|e| route::busy_here("restore", e))?;
                Self::Here(Box::new(session))
            }
        })
    }

    pub(crate) fn list(
        &mut self,
        side: Option<Side>,
        path: Option<&str>,
    ) -> io::Result<Vec<Preserved>> {
        let (client, name) = match self {
            Self::Here(session) => return session.preserved(side, path),
            Self::Daemon(client, name) => (client, name),
        };
        // `src/` and an empty path are fine on a command line.
        let path = path
            .map(|p| p.trim_matches(['/', '\\']))
            .filter(|p| !p.is_empty());
        let mut all: Vec<Preserved> = Vec::new();
        loop {
            let after = all.last().map(|p| KeptKey {
                side: p.side,
                id: p.id.to_string(),
            });
            let request = Request::Kept {
                session: Some(name.clone()),
                side,
                path: path.map(str::to_owned),
                after,
            };
            let reply = daemon::request(client, &request)?;
            route::failure(&reply)?;
            let body: KeptBody = reply.body_as().map_err(unreadable)?;
            let more = body.more && !body.versions.is_empty();
            for v in body.versions {
                let id = PreservedId::parse(&v.id)
                    .ok_or_else(|| unreadable(format!("not a kept version: {}", v.id)))?;
                all.push(Preserved {
                    side: v.side,
                    id,
                    size: v.size,
                });
            }
            if !more {
                return Ok(all);
            }
        }
    }

    /// Also the mode of the running session, which decides whether the file is copied to
    /// the other side now.
    pub(crate) fn restore(
        &mut self,
        side: Side,
        id: &PreservedId,
        to: &str,
    ) -> io::Result<(RestoreOutcome, Option<Mode>)> {
        let (client, name) = match self {
            Self::Here(session) => {
                let outcome = session.restore(side, id, Some(to)).map_err(advise)?;
                return Ok((outcome, None));
            }
            Self::Daemon(client, name) => (client, name),
        };
        let request = Request::Restore {
            session: Some(name.clone()),
            side,
            id: id.to_string(),
            to: Some(to.to_owned()),
        };
        let reply = daemon::request(client, &request)?;
        route::failure(&reply)?;
        let body: RestoredBody = reply.body_as().map_err(unreadable)?;
        let outcome = if body.restored {
            RestoreOutcome::Restored { bytes: body.bytes }
        } else {
            RestoreOutcome::AlreadyThere
        };
        Ok((outcome, Some(body.mode)))
    }
}

fn unreadable(e: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("daemon: {}", printable(&e.to_string())))
}

/// A refused restore, with what to do about it.
pub(crate) fn advise(e: io::Error) -> io::Error {
    if e.kind() != io::ErrorKind::AlreadyExists {
        return e;
    }
    io::Error::new(
        e.kind(),
        format!("{e}. Restore it elsewhere with --to NEW-PATH, or move the existing file first"),
    )
}

pub fn run(args: &RestoreArgs) -> io::Result<u8> {
    let json = args.pair.json;
    let side = args.side.map(Side::from);
    if args.list {
        if args.to.is_some() {
            return Err(input("--to only applies when restoring, not with --list"));
        }
        let list = Kept::open(&args.pair)?.list(side, args.target.as_deref())?;
        print_list(&list, json);
        return Ok(0);
    }
    let Some(target) = args.target.as_deref() else {
        return Err(input(
            "what to restore? Give an ID or a path (see `jumelle restore --list`)",
        ));
    };
    let mut kept = Kept::open(&args.pair)?;
    let (side, id) = choose(&mut kept, side, target).map_err(|e| below_root(&args.pair, e))?;
    let to = args.to.clone().unwrap_or_else(|| id.path.clone());
    let (outcome, mode) = kept.restore(side, &id, &to)?;
    print_restored(side, &id, &to, outcome, mode, json);
    Ok(0)
}

/// Says where paths start to a user who looks for one from a folder inside the synced one.
fn below_root(pair: &PairArgs, e: io::Error) -> io::Error {
    let root = match (e.kind(), pair.resolve(), std::env::current_dir()) {
        (io::ErrorKind::NotFound, Ok(r), Ok(here))
            if config::same_or_inside(&here, &r.pair.windows_root)
                && !config::same_or_inside(&r.pair.windows_root, &here) =>
        {
            r.pair.windows_root
        }
        _ => return e,
    };
    io::Error::new(
        e.kind(),
        format!(
            "{e}. Paths start from the synced folder, {}",
            printable(&root.display().to_string())
        ),
    )
}

/// The side and version `target` names: an ID, or a path (its newest kept version).
pub(crate) fn choose(
    kept: &mut Kept,
    side: Option<Side>,
    target: &str,
) -> io::Result<(Side, PreservedId)> {
    let (path, id) = match PreservedId::parse(target) {
        Some(id) => (id.path.clone(), Some(id)),
        None => (target.trim_matches('/').replace('\\', "/"), None),
    };
    // Versions of exactly that path, newest first.
    let found: Vec<Preserved> = kept
        .list(side, Some(&path))?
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

/// How a file restored on `side` reaches the other one; `mode`: of the session that runs.
fn next(side: Side, mode: Option<Mode>) -> String {
    let other = other(side);
    let Some(mode) = mode else {
        return format!("the next sync copies it to {other}");
    };
    let applies = match mode.direction() {
        Direction::Both => true,
        Direction::ToWsl => other == Side::Wsl,
        Direction::ToWindows => other == Side::Windows,
        Direction::Neither => false,
    };
    if applies {
        format!("the running session copies it to {other} now")
    } else {
        format!("it reaches {other} once the session's mode ({mode}) allows it")
    }
}

fn print_restored(
    side: Side,
    id: &PreservedId,
    to: &str,
    outcome: RestoreOutcome,
    mode: Option<Mode>,
    json: bool,
) {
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
            "restored {} in the {side} folder from {} ({}); {}",
            printable(to),
            printable(&id.to_string()),
            human_bytes(bytes),
            next(side, mode)
        ),
        RestoreOutcome::AlreadyThere => println!(
            "{} in the {side} folder already holds that version: nothing to do",
            printable(to)
        ),
    }
}
