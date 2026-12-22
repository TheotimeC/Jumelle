//! `jumelle status`: reads the pair's status.json, written by `jumelle sync` and
//! `jumelle watch` (ADR 0018). Takes no lock and starts no peer.

use crate::config::{self, SyncArgs};
use clap::Args;
use jumelle::{
    printable,
    status::{
        Observed, ReadError, STATUS_SCHEMA, State, Status, Timestamp, observe, process_alive,
        read_status, to_safe_json,
    },
};
use std::{io, path::Path};

#[derive(Args)]
pub struct StatusArgs {
    /// Windows folder (overrides `windows` in the config). With --wsl, defaults to the
    /// current directory.
    windows: Option<std::path::PathBuf>,
    /// Linux folder: absolute or ~/... (overrides `linux`).
    linux: Option<String>,
    /// WSL project folder, e.g. ~/app. Use instead of the Linux positional argument.
    #[arg(long, value_name = "PATH", conflicts_with = "linux")]
    wsl: Option<String>,
    /// Config file (default: ./jumelle.toml if it exists).
    #[arg(short, long)]
    config: Option<std::path::PathBuf>,
    /// WSL distribution (default: the WSL default distribution).
    #[arg(short, long)]
    distro: Option<String>,
    /// A session registered with `jumelle session add` (instead of the folders).
    #[arg(long, value_name = "NAME", conflicts_with = "config")]
    session: Option<String>,
    /// Print the status as JSON (the status.json schema, see docs/status-and-events.md).
    #[arg(long)]
    json: bool,
}

/// Exit code of `jumelle status` for the state a reader sees: 0 synced; 1 syncing,
/// pending, conflict or offline (nothing failed, but the pair is not known to be in sync
/// now); 2 error. A missing or unreadable status file is 2 too.
pub fn exit_code(state: State) -> u8 {
    match state {
        State::Synced => 0,
        State::Syncing | State::Pending | State::Conflict | State::Offline => 1,
        State::Error => 2,
    }
}

pub fn run(args: &StatusArgs) -> io::Result<u8> {
    let named = args.windows.is_some()
        || args.linux.is_some()
        || args.wsl.is_some()
        || args.config.is_some();
    let session = match &args.session {
        None if !named => crate::up::session_here()?,
        session => session.clone(),
    };
    let sync = SyncArgs {
        windows: args.windows.clone(),
        linux: args.linux.clone(),
        wsl: args.wsl.clone(),
        config: args.config.clone(),
        distro: args.distro.clone(),
        session: session.clone(),
        ..SyncArgs::default()
    };
    // The daemon's live status when it hosts the pair; the same rendering either way.
    if let Some(code) =
        crate::route::status_via_daemon(session.as_deref(), || config::resolve(&sync), args.json)?
    {
        return Ok(code);
    }
    let r = config::resolve(&sync)?;
    let dir = r.state_dir.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no folder for Jumelle's state (set LOCALAPPDATA)",
        )
    })?;
    let path = r.pair.status_file(&dir)?;
    let status = match read_status(&path) {
        Ok(status) => status,
        Err(e) => return Ok(no_status(&path, &e, args.json)),
    };
    let alive = if status.running {
        process_alive(status.pid)
    } else {
        None
    };
    let seen = observe(&status, Timestamp::now(), alive);
    if args.json {
        println!("{}", json(&status, &seen, &path));
    } else {
        print!("{}", human(&status, &seen, &path));
    }
    Ok(exit_code(seen.state))
}

fn no_status(path: &Path, e: &ReadError, json: bool) -> u8 {
    let problem = match e {
        ReadError::Missing => "missing",
        ReadError::Io(_) => "unreadable",
        ReadError::Invalid(_) => "invalid",
        ReadError::Unsupported(_) => "unsupported-schema",
    };
    if json {
        let value = serde_json::json!({
            "schema": STATUS_SCHEMA,
            "state": null,
            "problem": problem,
            "message": e.to_string(),
            "status_file": path.display().to_string(),
        });
        println!("{}", to_safe_json(&value));
    } else {
        // `ReadError`'s Display escapes what it quotes from the file.
        eprintln!("{e}: {}", printable(&path.display().to_string()));
        if matches!(e, ReadError::Missing) {
            eprintln!("run `jumelle sync` or `jumelle run` for this pair first");
        }
    }
    2
}

/// The status as `jumelle status --json` prints it: the file's document, with `state`
/// replaced by what the reader sees, plus `recorded_state`, `offline_reason`,
/// `heartbeat_age_ms` and `status_file`.
pub fn json(status: &Status, seen: &Observed, path: &Path) -> String {
    let mut value = serde_json::to_value(status).unwrap_or_default();
    if let Some(map) = value.as_object_mut() {
        map.insert("state".into(), seen.state.as_str().into());
        map.insert("recorded_state".into(), status.state.as_str().into());
        map.insert(
            "offline_reason".into(),
            seen.offline.map(|r| r.as_str()).into(),
        );
        map.insert("heartbeat_age_ms".into(), seen.heartbeat_age_ms.into());
        map.insert("status_file".into(), path.display().to_string().into());
    }
    to_safe_json(&value)
}

fn ago(ms: u64) -> String {
    match ms {
        0..1000 => format!("{ms} ms ago"),
        1000..120_000 => format!("{} s ago", ms / 1000),
        120_000..7_200_000 => format!("{} min ago", ms / 60_000),
        _ => format!("{} h ago", ms / 3_600_000),
    }
}

/// The human-readable report. Every string from the file goes through `printable`: paths
/// and details may come from the WSL side.
pub fn human(s: &Status, seen: &Observed, path: &Path) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    let p = |text: &str| printable(text).into_owned();
    let who = format!("{} (pid {})", p(&s.command), s.pid);
    let _ = match seen.offline {
        None => writeln!(
            out,
            "{}: {who}, updated {}",
            seen.state,
            ago(seen.heartbeat_age_ms)
        ),
        Some(reason) => writeln!(
            out,
            "offline ({}): {who}, last state {}, updated {}",
            reason.as_str(),
            s.state,
            ago(seen.heartbeat_age_ms)
        ),
    };
    let distro = if s.roots.distribution.is_empty() {
        String::new()
    } else {
        format!("{}:", p(&s.roots.distribution))
    };
    let _ = writeln!(
        out,
        "pair: {} <-> {distro}{}",
        p(&s.roots.windows),
        p(&s.roots.wsl)
    );
    if let Some(c) = &s.current_cycle {
        let _ = write!(out, "round {} running since {}", c.number, c.started);
        if let Some(planned) = c.files_planned {
            let _ = write!(out, ": {}/{planned} file(s) copied", c.files_copied);
        }
        out.push('\n');
    }
    if let Some(c) = &s.last_cycle {
        let ch = &c.changes;
        let _ = writeln!(
            out,
            "last round: {} ({} ms{}{}), {}: copied {} to Windows, {} to WSL; deleted {}/{}; moved {}/{}; {} conflict(s) resolved",
            c.ended,
            c.duration_ms,
            c.cause
                .as_deref()
                .map(|x| format!(", {}", p(x)))
                .unwrap_or_default(),
            if c.targeted { ", targeted" } else { "" },
            match c.outcome {
                jumelle::status::Outcome::Ok => "ok",
                jumelle::status::Outcome::Error => "failed",
            },
            ch.copied_to_windows,
            ch.copied_to_wsl,
            ch.deleted_windows,
            ch.deleted_wsl,
            ch.moved_windows,
            ch.moved_wsl,
            ch.resolved,
        );
    }
    if let Some(mode) = &s.mode {
        let queued = s.counts.queued_to_windows + s.counts.queued_to_wsl;
        if queued > 0 {
            let _ = writeln!(
                out,
                "mode: {} ({} change(s) queued for Windows, {} for WSL)",
                p(mode),
                s.counts.queued_to_windows,
                s.counts.queued_to_wsl
            );
        } else {
            let _ = writeln!(out, "mode: {}", p(mode));
        }
    }
    if let (Some(w), Some(l)) = (s.counts.windows_files, s.counts.wsl_files) {
        let _ = writeln!(out, "files: {w} on Windows, {l} in WSL");
    }
    if let Some(e) = &s.error {
        let _ = writeln!(out, "error ({}): {}", p(&e.kind), p(&e.message));
    }
    let more = |out: &mut String, total: u64, shown: usize| {
        if total > shown as u64 {
            let _ = writeln!(out, "  ... and {} more", total - shown as u64);
        }
    };
    if s.counts.conflicts > 0 {
        let _ = writeln!(out, "conflicts ({}):", s.counts.conflicts);
        for c in &s.conflicts {
            let cut = if c.truncated { "..." } else { "" };
            let _ = writeln!(out, "  {}{cut} (id {})", p(&c.path), p(&c.id));
        }
        more(&mut out, s.counts.conflicts, s.conflicts.len());
    }
    if s.counts.blocked > 0 {
        let _ = writeln!(out, "blocked ({}):", s.counts.blocked);
        for b in &s.blocked {
            let cut = if b.truncated { "..." } else { "" };
            let _ = write!(out, "  {}{cut} ({}): {}", p(&b.path), b.side, p(&b.reason));
            if !b.detail.is_empty() {
                let _ = write!(out, " ({})", p(&b.detail));
            }
            out.push('\n');
        }
        more(&mut out, s.counts.blocked, s.blocked.len());
    }
    for lot in &s.held_lots {
        let (id, apply) = match lot.id {
            Some(i) => (format!(" (lot {i})"), format!("jumelle approve {i}")),
            None => (String::new(), "jumelle sync --allow-mass-delete".to_owned()),
        };
        let _ = writeln!(
            out,
            "held changes: {} on {}{id}, since {}; apply them with `{apply}`",
            lot.changes(),
            lot.side,
            lot.created
        );
    }
    let _ = writeln!(out, "status file: {}", path.display());
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jumelle::status::{Blocked, Heartbeat, OfflineReason};

    fn sample() -> Status {
        Status {
            schema: 1,
            state: State::Pending,
            running: true,
            command: "watch".into(),
            pid: 7,
            heartbeat: Heartbeat {
                at: Timestamp(1_000_000),
                interval_ms: 5000,
            },
            blocked: vec![Blocked {
                path: "evil\u{1b}[2J\u{202e}".into(),
                truncated: false,
                side: jumelle::Side::Wsl,
                reason: "InvalidName\u{7}".into(),
                detail: "x\u{9b}y".into(),
            }],
            ..Status::default()
        }
    }

    #[test]
    fn exit_codes_follow_the_convention() {
        assert_eq!(exit_code(State::Synced), 0);
        for s in [
            State::Syncing,
            State::Pending,
            State::Conflict,
            State::Offline,
        ] {
            assert_eq!(exit_code(s), 1, "{s}");
        }
        assert_eq!(exit_code(State::Error), 2);
    }

    #[test]
    fn human_output_is_terminal_safe() {
        let mut s = sample();
        s.counts.blocked = 1;
        let seen = observe(&s, Timestamp(1_001_000), Some(true));
        let text = human(&s, &seen, Path::new("x.status.json"));
        assert!(
            text.starts_with("pending: watch (pid 7), updated 1 s ago\n"),
            "{text}"
        );
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(!text.contains('\u{202e}'));
        assert!(text.contains(r"evil\u{1b}[2J\u{202e} (WSL): InvalidName\u{7} (x\u{9b}y)"));
    }

    #[test]
    fn json_output_says_what_the_reader_sees() {
        let s = sample();
        let seen = observe(&s, Timestamp(1_000_000 + 60_000), Some(true));
        assert_eq!(seen.offline, Some(OfflineReason::StaleHeartbeat));
        let text = json(&s, &seen, Path::new("x.status.json"));
        assert!(
            !text
                .chars()
                .any(|c| c.is_control() && c != '\n' && c != ' ')
        );
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["state"], "offline");
        assert_eq!(v["recorded_state"], "pending");
        assert_eq!(v["offline_reason"], "stale-heartbeat");
        assert_eq!(v["heartbeat_age_ms"], 60_000);
        assert_eq!(v["blocked"][0]["path"], "evil\u{1b}[2J\u{202e}");
    }
}
