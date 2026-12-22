//! `jumelle conflicts`, `jumelle resolve` and `jumelle approve` (ADR 0017): what waits for
//! the user, and the user's decisions.

use crate::config::{self, Resolved, SyncArgs, TransportArg};
use clap::{Args, ValueEnum};
use jumelle::{PendingDecisions, Session, Side, SkipReason, SyncReport, human_bytes, printable};
use std::{io, path::PathBuf};

/// The folder pair, as for `jumelle restore`.
#[derive(Args, Clone, Default)]
pub struct PairArgs {
    /// Windows folder (overrides `windows` in the config).
    #[arg(long, value_name = "PATH")]
    windows: Option<PathBuf>,
    /// Linux folder: absolute or ~/... (overrides `linux`).
    #[arg(long, visible_alias = "wsl", value_name = "PATH")]
    linux: Option<String>,
    /// Config file (default: ./jumelle.toml if it exists).
    #[arg(short, long)]
    config: Option<PathBuf>,
    /// A session registered with `jumelle session add` (instead of the folders).
    #[arg(long, value_name = "NAME", conflicts_with = "config")]
    pub session: Option<String>,
    /// WSL distribution (default: the WSL default distribution).
    #[arg(short, long)]
    distro: Option<String>,
    /// Linux path of jumelle-peer [default: ~/.local/bin/jumelle-peer].
    #[arg(long)]
    peer: Option<String>,
    /// Transport between Windows and WSL.
    #[arg(long, value_enum)]
    transport: Option<TransportArg>,
    /// Print the result as JSON.
    #[arg(long)]
    pub json: bool,
}

impl PairArgs {
    /// Without any folder, config or session: the pair of the registered session that syncs
    /// the current folder, or else of `./jumelle.toml`.
    pub fn resolve(&self) -> io::Result<Resolved> {
        let named = self.windows.is_some() || self.linux.is_some() || self.config.is_some();
        let session = match &self.session {
            None if !named => crate::up::session_here()?,
            session => session.clone(),
        };
        config::resolve(&SyncArgs {
            windows: self.windows.clone(),
            wsl: self.linux.clone(),
            config: self.config.clone(),
            session,
            distro: self.distro.clone(),
            peer: self.peer.clone(),
            transport: self.transport,
            json: self.json,
            ..SyncArgs::default()
        })
    }
}

#[derive(Args)]
pub struct ConflictsArgs {
    #[command(flatten)]
    pair: PairArgs,
}

#[derive(Args)]
pub struct ResolveArgs {
    /// The frozen path, as `jumelle conflicts` lists it.
    path: String,
    /// The version to keep: alpha (Windows) or beta (WSL). The other side's version is
    /// moved to its .jumelle/conflicts first.
    #[arg(long, value_enum)]
    keep: KeepArg,
    #[command(flatten)]
    pair: PairArgs,
}

#[derive(Args)]
pub struct ApproveArgs {
    /// The lot id the sync reported (`jumelle conflicts` shows it too).
    #[arg(value_name = "LOT-ID")]
    lot: u64,
    #[command(flatten)]
    pair: PairArgs,
}

#[derive(Clone, Copy, ValueEnum)]
enum KeepArg {
    /// The Windows version.
    #[value(alias = "windows")]
    Alpha,
    /// The WSL version.
    #[value(alias = "wsl")]
    Beta,
}

impl From<KeepArg> for Side {
    fn from(k: KeepArg) -> Self {
        match k {
            KeepArg::Alpha => Side::Windows,
            KeepArg::Beta => Side::Wsl,
        }
    }
}

/// Lists what waits, from the saved state (no peer, no lock: works while `watch` runs).
/// Exit code 1 if a conflict is frozen, 0 otherwise.
pub fn conflicts(args: &ConflictsArgs) -> io::Result<u8> {
    let r = args.pair.resolve()?;
    let pending = r.pair.pending_decisions(&r.options)?;
    // The listing (and its JSON) stays as it was; the damage is said on stderr.
    if let Some(warning) = &pending.warning {
        eprintln!("warning: {}", printable(warning));
    }
    let (text, code) = show_pending(&pending, r.json);
    print!("{text}");
    Ok(code)
}

/// Through the daemon when it hosts the pair (the same output and exit codes), here
/// otherwise.
pub fn resolve(args: &ResolveArgs) -> io::Result<u8> {
    let out = crate::Output::of_json(args.pair.json);
    if let Some(code) =
        crate::route::resolve_via_daemon(&args.pair, &args.path, args.keep.into(), out)?
    {
        return Ok(code);
    }
    let r = args.pair.resolve()?;
    let (path, keep) = (args.path.as_str(), Side::from(args.keep));
    let (report, code) = decide_here(&r, "resolve", &crate::engine::wsl, |s| {
        run_resolve(s, path, keep)
    })
    .map_err(|e| crate::route::busy_here("resolve", e))?;
    crate::print_report(&report, out);
    Ok(code)
}

pub fn approve(args: &ApproveArgs) -> io::Result<u8> {
    let out = crate::Output::of_json(args.pair.json);
    if let Some(code) = crate::route::approve_via_daemon(&args.pair, args.lot, out)? {
        return Ok(code);
    }
    let r = args.pair.resolve()?;
    let lot = args.lot;
    let (report, code) = decide_here(&r, "approve", &crate::engine::wsl, |s| run_approve(s, lot))
        .map_err(|e| crate::route::busy_here("approve", e))?;
    crate::print_report(&report, out);
    print_left_held(lot, &report, out);
    Ok(code)
}

/// After `jumelle approve <lot>`, says how many held changes it left waiting, and why.
pub(crate) fn print_left_held(lot: u64, report: &SyncReport, out: crate::Output) {
    if let (Some(note), false) = (left_held(lot, report), out.json) {
        println!("{note}");
    }
}

/// The changes an approval of `lot` left held (ADR 0021): those held again with a new
/// version after `lot` listed them, changed on either side since, or held for the first
/// time by this round. They wait under the lot's current id.
fn left_held(lot: u64, report: &SyncReport) -> Option<String> {
    let current = report.held_lot?;
    let left = (report.skipped.iter())
        .filter(|s| {
            matches!(
                s.reason,
                SkipReason::MassDeletion | SkipReason::MassOverwrite
            )
        })
        .count();
    Some(format!(
        "{left} held change(s) not applied: new, or changed since lot {lot} listed them (held \
         again with a new version, or changed on a side); they wait as lot {current}: check \
         them with `jumelle conflicts`, then `jumelle approve {current}`"
    ))
}

/// Runs a decision here, in a session of its own, and records it in the pair's
/// status.json as `sync` does (the daemon's sessions record theirs themselves).
fn decide_here(
    r: &Resolved,
    command: &str,
    open: crate::engine::Connect<'_>,
    decide: impl FnOnce(&mut Session) -> io::Result<(SyncReport, u8)>,
) -> io::Result<(SyncReport, u8)> {
    let reporter = crate::engine::reporter(r, command);
    if let Some(reporter) = &reporter {
        reporter.set_mode(r.mode);
    }
    let options = crate::engine::options(&r.options, None, reporter.as_ref());
    let mut session = crate::engine::connect(r, options, reporter.as_ref(), open)?;
    let result = decide(&mut session);
    if let Some(reporter) = &reporter {
        let outcome = match &result {
            Ok((report, _)) => Ok(report.clone()),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        };
        reporter.decision_result(&outcome, &session.pending_decisions());
        // Before the session releases the pair lock.
        reporter.finish();
    }
    drop(session);
    result
}

/// Resolves `path` keeping `keep`'s version. Exit code 0 when resolved; every refusal is
/// an error (exit code 2).
fn run_resolve(session: &mut Session, path: &str, keep: Side) -> io::Result<(SyncReport, u8)> {
    Ok((session.resolve(path, keep)?, 0))
}

/// Approves lot `lot`. Exit codes as for `jumelle sync` (0 in sync, 1 something left);
/// an id the waiting lot was never issued, or under which nothing still waits as it was,
/// is an error (exit code 2).
fn run_approve(session: &mut Session, lot: u64) -> io::Result<(SyncReport, u8)> {
    let report = session.approve(lot)?;
    let code = if report.is_converged() { 0 } else { 1 };
    Ok((report, code))
}

/// The listing of `jumelle conflicts` and its exit code.
fn show_pending(p: &PendingDecisions, json: bool) -> (String, u8) {
    let code = u8::from(!p.frozen.is_empty());
    if json {
        return (
            format!("{}\n", jumelle::status::to_safe_json_line(&pending_json(p))),
            code,
        );
    }
    let mut out = String::new();
    if p.frozen.is_empty() {
        out.push_str("no frozen conflicts\n");
    } else {
        out.push_str(&format!(
            "{} frozen conflict(s) (both versions kept; resolve with `jumelle resolve <path> \
             --keep alpha|beta`):\n",
            p.frozen.len()
        ));
        for f in &p.frozen {
            out.push_str(&format!(
                "  {}  [{}]  Windows {} {}, WSL {} {}  ({})\n",
                printable(&f.path),
                f.id,
                human_bytes(f.windows_size),
                &f.windows_hash[..12.min(f.windows_hash.len())],
                human_bytes(f.wsl_size),
                &f.wsl_hash[..12.min(f.wsl_hash.len())],
                printable(&f.rule)
            ));
        }
    }
    for lot in &p.held {
        out.push_str(&format!(
            "held changes: lot {}, {} on {} (approve with `jumelle approve {}`)\n",
            lot.id,
            lot.changes(),
            lot.side,
            lot.id
        ));
    }
    (out, code)
}

fn pending_json(p: &PendingDecisions) -> serde_json::Value {
    let frozen: Vec<_> = (p.frozen.iter())
        .map(|f| {
            serde_json::json!({
                "id": f.id,
                "path": f.path,
                "windows": { "size": f.windows_size, "hash": f.windows_hash },
                "wsl": { "size": f.wsl_size, "hash": f.wsl_hash },
                "rule": f.rule,
            })
        })
        .collect();
    let held: Vec<_> = (p.held.iter())
        .map(|h| {
            serde_json::json!({
                "id": h.id,
                "side": h.side,
                "count": h.count,
                "deletions": h.deletions,
                "overwrites": h.overwrites,
                // RFC 3339, like every timestamp of status.json and events.jsonl.
                "created": jumelle::status::Timestamp::from(h.created),
            })
        })
        .collect();
    serde_json::json!({ "frozen": frozen, "held": held })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jumelle::{ConflictPolicy, SyncOptions, serve};
    use std::{fs, path::Path, thread::JoinHandle};

    /// A Windows and a WSL folder in a temporary folder, synced in-process.
    struct Pair {
        tmp: tempfile::TempDir,
    }

    impl Pair {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            for side in ["windows", "wsl", "state"] {
                fs::create_dir(tmp.path().join(side)).unwrap();
            }
            Self { tmp }
        }

        fn root(&self, side: Side) -> std::path::PathBuf {
            self.tmp.path().join(match side {
                Side::Windows => "windows",
                Side::Wsl => "wsl",
            })
        }

        fn write(&self, side: Side, path: &str, data: &str) {
            let p = self.root(side).join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }

        fn read(&self, side: Side, path: &str) -> Option<String> {
            fs::read_to_string(self.root(side).join(path)).ok()
        }

        fn options(&self) -> SyncOptions {
            SyncOptions::default()
                .state_dir(Some(self.tmp.path().join("state")))
                .conflicts(ConflictPolicy::AlphaWins)
                .conflict_rule("*.lock", ConflictPolicy::Freeze)
                .mass_delete(2, 0.0)
        }

        fn connect(&self) -> (Session, JoinHandle<io::Result<()>>) {
            let (from_peer, to_controller) = io::pipe().unwrap();
            let (from_controller, to_peer) = io::pipe().unwrap();
            let root = self.root(Side::Wsl);
            let peer = std::thread::spawn(move || serve(&root, from_controller, to_controller));
            let session =
                Session::from_streams(self.root(Side::Windows), from_peer, to_peer, self.options())
                    .unwrap();
            (session, peer)
        }

        /// One sync in a new session; what waits afterwards.
        fn sync(&self) -> (SyncReport, PendingDecisions) {
            let (mut session, peer) = self.connect();
            let report = session.sync().unwrap();
            let pending = session.pending_decisions();
            drop(session);
            peer.join().unwrap().unwrap();
            (report, pending)
        }

        fn with_session<T>(&self, f: impl FnOnce(&mut Session) -> T) -> T {
            let (mut session, peer) = self.connect();
            let out = f(&mut session);
            drop(session);
            peer.join().unwrap().unwrap();
            out
        }
    }

    fn json(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn a_frozen_conflict_is_listed_then_resolved() {
        let p = Pair::new();
        p.write(Side::Windows, "Cargo.lock", "base");
        p.write(Side::Windows, "src/main.rs", "base");
        p.sync();
        p.write(Side::Windows, "Cargo.lock", "windows");
        p.write(Side::Wsl, "Cargo.lock", "wsl");
        p.write(Side::Windows, "src/main.rs", "windows");
        p.write(Side::Wsl, "src/main.rs", "wsl");
        let (report, pending) = p.sync();
        // The rule froze the lock file; the default decided the other one.
        assert_eq!(report.conflicts, ["Cargo.lock"]);
        assert_eq!(p.read(Side::Wsl, "src/main.rs").as_deref(), Some("windows"));

        let (text, code) = show_pending(&pending, true);
        assert_eq!(code, 1);
        let v = json(&text);
        let f = &v["frozen"][0];
        assert_eq!(f["path"], "Cargo.lock");
        assert_eq!(f["rule"], "rules[0] \"*.lock\" (freeze)");
        assert_eq!(f["windows"]["size"], 7);
        assert_eq!(f["wsl"]["size"], 3);
        assert_eq!(f["windows"]["hash"].as_str().unwrap().len(), 64);
        assert_ne!(f["windows"]["hash"], f["wsl"]["hash"]);
        // The same id as status.json and events.jsonl give this conflict.
        assert_eq!(f["id"], jumelle::status::conflict_id("Cargo.lock"));
        assert_eq!(v["held"], serde_json::json!([]));
        let (text, _) = show_pending(&pending, false);
        assert!(
            text.contains("Cargo.lock") && text.contains("1 frozen"),
            "{text}"
        );

        // Not frozen: refused, nothing changed.
        let e = p.with_session(|s| run_resolve(s, "src/main.rs", Side::Wsl).unwrap_err());
        assert_eq!(e.kind(), io::ErrorKind::NotFound, "{e}");
        // Changed since it was reported: refused.
        p.write(Side::Wsl, "Cargo.lock", "wsl, again");
        let e = p.with_session(|s| run_resolve(s, "Cargo.lock", Side::Wsl).unwrap_err());
        assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{e}");
        assert_eq!(
            p.read(Side::Windows, "Cargo.lock").as_deref(),
            Some("windows")
        );
        // Seen again by a sync: resolvable.
        let (_, pending) = p.sync();
        assert_eq!(pending.frozen[0].wsl_size, 10);
        let (report, code) = p
            .with_session(|s| run_resolve(s, "Cargo.lock", Side::Wsl))
            .unwrap();
        assert_eq!(code, 0);
        assert_eq!(report.resolved.len(), 1);
        assert_eq!(
            p.read(Side::Windows, "Cargo.lock").as_deref(),
            Some("wsl, again")
        );
        let (_, pending) = p.sync();
        assert_eq!(show_pending(&pending, false).1, 0);
        let kept = p.root(Side::Windows).join(".jumelle").join("conflicts");
        assert!(kept.is_dir(), "the Windows version is kept");
        assert!(config::report_json(&report).contains("\"held_lot\":null"));
    }

    #[test]
    fn held_deletions_are_approved_by_their_lot_id() {
        let p = Pair::new();
        for name in ["a", "b", "c", "d"] {
            p.write(Side::Windows, name, name);
        }
        p.sync();
        for name in ["a", "b", "c"] {
            fs::remove_file(p.root(Side::Wsl).join(name)).unwrap();
        }
        let (report, pending) = p.sync();
        let lot = report.held_lot.expect("held");
        assert_eq!(pending.held.len(), 1);
        assert_eq!((pending.held[0].id, pending.held[0].count), (lot, 3));
        assert_eq!(pending.held[0].side, Side::Windows);
        let v = json(&config::report_json(&report));
        assert_eq!(v["held_lot"], lot);
        let (text, code) = show_pending(&pending, true);
        assert_eq!(code, 0, "held deletions are not conflicts");
        assert_eq!(json(&text)["held"][0]["id"], lot);
        // Sides are lowercase, as everywhere else in Jumelle's JSON.
        assert_eq!(json(&text)["held"][0]["side"], "windows");
        // RFC 3339, as in status.json, and recent.
        let created = json(&text)["held"][0]["created"]
            .as_str()
            .unwrap()
            .to_owned();
        let at = jumelle::status::Timestamp::parse(&created).expect(&created);
        let age = jumelle::status::Timestamp::now()
            .millis()
            .abs_diff(at.millis());
        assert!(created.ends_with('Z') && age < 600_000, "{created}");

        // An unknown lot: refused, with the waiting one named.
        let e = p.with_session(|s| run_approve(s, lot + 100).unwrap_err());
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains(&format!("is {lot}")), "{e}");
        assert!(p.read(Side::Windows, "a").is_some());

        // A path changed since it was held is not deleted by the approval.
        p.write(Side::Windows, "c", "edited");
        let (report, code) = p.with_session(|s| run_approve(s, lot)).unwrap();
        assert_eq!(code, 0, "{report}");
        assert_eq!(p.read(Side::Windows, "a"), None);
        assert_eq!(p.read(Side::Windows, "b"), None);
        assert_eq!(p.read(Side::Wsl, "c").as_deref(), Some("edited"));
        // Applied: the lot is gone.
        let e = p.with_session(|s| run_approve(s, lot).unwrap_err());
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(e.to_string().contains("no changes are waiting"), "{e}");
    }

    #[test]
    fn held_overwrites_are_listed_apart_from_deletions() {
        let p = Pair::new();
        for name in ["a", "b", "c", "d"] {
            p.write(Side::Windows, name, name);
        }
        p.sync();
        // WSL edits two files and deletes one: three Windows files displaced, limit 2.
        p.write(Side::Wsl, "a", "from wsl");
        p.write(Side::Wsl, "b", "from wsl");
        fs::remove_file(p.root(Side::Wsl).join("c")).unwrap();
        let (report, pending) = p.sync();
        let lot = report.held_lot.expect("held");
        assert_eq!(p.read(Side::Windows, "a").as_deref(), Some("a"));
        let h = &pending.held[0];
        assert_eq!((h.count, h.deletions, h.overwrites), (3, 1, 2));
        let (text, _) = show_pending(&pending, false);
        assert!(
            text.contains(&format!(
                "held changes: lot {lot}, 1 deletion(s) and 2 overwrite(s) on {}",
                Side::Windows
            )),
            "{text}"
        );
        let (text, _) = show_pending(&pending, true);
        let v = json(&text);
        assert_eq!(
            (&v["held"][0]["deletions"], &v["held"][0]["overwrites"]),
            (&serde_json::json!(1), &serde_json::json!(2))
        );
        // Approved: WSL's versions replace Windows' files, which go to the trash.
        let (report, code) = p.with_session(|s| run_approve(s, lot)).unwrap();
        assert_eq!(code, 0, "{report}");
        assert_eq!(p.read(Side::Windows, "a").as_deref(), Some("from wsl"));
        assert_eq!(p.read(Side::Windows, "b").as_deref(), Some("from wsl"));
        assert_eq!(p.read(Side::Windows, "c"), None);
    }

    #[test]
    fn an_older_id_approves_what_it_listed_and_the_rest_keeps_waiting() {
        let p = Pair::new();
        let names = ["a", "b", "c", "d", "e", "f", "g"];
        for name in names {
            p.write(Side::Windows, name, name);
        }
        p.sync();
        for name in ["a", "b", "c"] {
            fs::remove_file(p.root(Side::Wsl).join(name)).unwrap();
        }
        let first = p.sync().0.held_lot.unwrap();
        // A later sync holds more: they join the lot under a new id; the first id still
        // approves what it listed.
        for name in ["d", "e", "f"] {
            fs::remove_file(p.root(Side::Wsl).join(name)).unwrap();
        }
        let second = p.sync().0.held_lot.unwrap();
        assert!(second > first);
        let (report, code) = p.with_session(|s| run_approve(s, first)).unwrap();
        // Something is left (held): exit code 1, as for a sync.
        assert_eq!(code, 1, "{report:?}");
        for name in ["a", "b", "c"] {
            assert_eq!(p.read(Side::Windows, name), None, "{name}");
        }
        for name in ["d", "e", "f", "g"] {
            assert!(p.read(Side::Windows, name).is_some(), "{name}");
        }
        assert_eq!(report.held_lot, Some(second));
        let note = left_held(first, &report).expect("left held");
        assert!(
            note.starts_with("3 held change(s) not applied")
                && note.contains(&format!("jumelle approve {second}")),
            "{note}"
        );
        // An id never issued is refused, naming the waiting lot.
        let e = p.with_session(|s| run_approve(s, second + 1).unwrap_err());
        assert!(
            e.to_string()
                .contains(&format!("the lot waiting for approval is {second}")),
            "{e}"
        );
        let (report, code) = p.with_session(|s| run_approve(s, second)).unwrap();
        assert_eq!(code, 0);
        assert_eq!(left_held(second, &report), None);
        for name in ["d", "e", "f"] {
            assert_eq!(p.read(Side::Windows, name), None, "{name}");
        }
        assert!(Path::new(&p.root(Side::Windows).join("g")).exists());
        // Applied: no id is waiting any more.
        let e = p.with_session(|s| run_approve(s, first).unwrap_err());
        assert!(e.to_string().contains("no changes are waiting"), "{e}");
    }

    #[test]
    fn keep_accepts_alpha_beta_and_side_names() {
        use clap::Parser;
        #[derive(Parser)]
        struct Cli {
            #[command(flatten)]
            resolve: ResolveArgs,
        }
        for (word, side) in [
            ("alpha", Side::Windows),
            ("windows", Side::Windows),
            ("beta", Side::Wsl),
            ("wsl", Side::Wsl),
        ] {
            let cli = Cli::try_parse_from(["x", "a.txt", "--keep", word]).unwrap();
            assert_eq!(Side::from(cli.resolve.keep), side);
        }
        assert!(Cli::try_parse_from(["x", "a.txt", "--keep", "newest"]).is_err());
        assert!(
            Cli::try_parse_from(["x", "a.txt"]).is_err(),
            "--keep is required"
        );
    }

    /// The pair as `jumelle` resolves it, and a connector that opens it in-process with
    /// the test's state folder and policies (the reporter's hooks kept).
    fn resolved(p: &Pair) -> Resolved {
        let toml = p.tmp.path().join("jumelle.toml");
        fs::write(
            &toml,
            format!(
                "windows = '{}'\nlinux = '{}'\n",
                p.root(Side::Windows).display(),
                p.root(Side::Wsl).display()
            ),
        )
        .unwrap();
        config::resolve(&SyncArgs {
            config: Some(toml),
            ..SyncArgs::default()
        })
        .unwrap()
    }

    fn open(p: &Pair) -> impl Fn(&Resolved, SyncOptions) -> io::Result<Session> + '_ {
        move |_, o| {
            let o = o
                .state_dir(Some(p.tmp.path().join("state")))
                .hash_cache_dir(None)
                .conflicts(ConflictPolicy::AlphaWins)
                .conflict_rule("*.lock", ConflictPolicy::Freeze)
                .mass_delete(2, 0.0);
            let (from_peer, to_controller) = io::pipe()?;
            let (from_controller, to_peer) = io::pipe()?;
            let root = p.root(Side::Wsl);
            std::thread::spawn(move || serve(&root, from_controller, to_controller));
            Session::from_streams(p.root(Side::Windows), from_peer, to_peer, o)
        }
    }

    #[test]
    fn repair_writes_only_the_sides_the_pair_mode_allows() {
        let p = Pair::new();
        p.write(Side::Windows, "agreed", "base");
        p.sync();
        // New on each side since the last round.
        p.write(Side::Windows, "from-windows", "w");
        p.write(Side::Wsl, "from-wsl", "l");
        let mut r = resolved(&p);
        r.json = true;
        // Push-only writes Windows only: the Windows file stays queued, WSL's arrives.
        r.mode = jumelle::Mode::PushOnly;
        let open = open(&p);
        crate::route::repair_here(r, &open).unwrap();
        assert_eq!(
            p.read(Side::Wsl, "from-windows"),
            None,
            "WSL is not written"
        );
        assert_eq!(p.read(Side::Windows, "from-wsl").as_deref(), Some("l"));
        // Pull-only, the other way round.
        p.write(Side::Wsl, "from-wsl-2", "l2");
        let mut r = resolved(&p);
        r.json = true;
        r.mode = jumelle::Mode::PullOnly;
        crate::route::repair_here(r, &open).unwrap();
        assert_eq!(
            p.read(Side::Windows, "from-wsl-2"),
            None,
            "Windows is not written"
        );
        assert_eq!(p.read(Side::Wsl, "from-windows").as_deref(), Some("w"));
    }

    fn status(p: &Pair) -> jumelle::status::Status {
        let dir = p.tmp.path().join("state");
        let file = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|f| f.to_string_lossy().ends_with(".status.json"))
            .expect("a status.json");
        jumelle::status::read_status(&file).unwrap()
    }

    #[test]
    fn resolve_and_approve_update_status_json() {
        let p = Pair::new();
        for name in ["a.lock", "b.lock", "f1", "f2", "f3", "f4"] {
            p.write(Side::Windows, name, "base");
        }
        p.sync();
        for name in ["a.lock", "b.lock"] {
            p.write(Side::Windows, name, "windows");
            p.write(Side::Wsl, name, "wsl");
        }
        for name in ["f1", "f2", "f3"] {
            fs::remove_file(p.root(Side::Wsl).join(name)).unwrap();
        }
        // A sync that writes status.json, as `jumelle sync` does.
        let r = resolved(&p);
        let open = open(&p);
        let reporter = crate::engine::reporter(&r, "sync").unwrap();
        let options = crate::engine::options(&r.options, None, Some(&reporter));
        let mut session = crate::engine::connect(&r, options, Some(&reporter), &open).unwrap();
        let result = session.sync();
        reporter.sync_result(&result);
        reporter.finish();
        drop(session);
        let lot = result.unwrap().held_lot.expect("held");
        let s = status(&p);
        assert_eq!(s.state.as_str(), "conflict");
        assert_eq!(s.counts.conflicts, 2);
        assert_eq!(s.held_lots.len(), 1);
        assert_eq!(s.counts.windows_files, Some(6));

        // Resolving one conflict leaves the other one and the held lot listed.
        let (_, code) = decide_here(&r, "resolve", &open, |s| {
            run_resolve(s, "a.lock", Side::Wsl)
        })
        .unwrap();
        assert_eq!(code, 0);
        let s = status(&p);
        assert_eq!(s.command, "resolve");
        assert_eq!(s.state.as_str(), "conflict");
        let paths: Vec<&str> = s.conflicts.iter().map(|c| c.path.as_str()).collect();
        assert_eq!(paths, ["b.lock"]);
        assert_eq!(s.held_lots.len(), 1);
        assert_eq!(s.held_lots[0].id, Some(lot));
        assert_eq!(s.counts.windows_files, Some(6), "kept from the sync");

        decide_here(&r, "resolve", &open, |s| {
            run_resolve(s, "b.lock", Side::Windows)
        })
        .unwrap();
        let s = status(&p);
        assert_eq!(s.state.as_str(), "pending", "the held lot still waits");
        assert!(s.conflicts.is_empty());
        assert_eq!(s.counts.held_deletions, 3);

        // Approving the lot clears it: in sync.
        let (_, code) = decide_here(&r, "approve", &open, |s| run_approve(s, lot)).unwrap();
        assert_eq!(code, 0);
        let s = status(&p);
        assert_eq!(s.command, "approve");
        assert_eq!(s.state.as_str(), "synced", "{s:?}");
        assert!(s.held_lots.is_empty());
        assert_eq!(s.counts.blocked, 0);

        // A refused decision is reported as an error, the standing kept for the next.
        let e = decide_here(&r, "approve", &open, |s| run_approve(s, lot)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
    }
}
