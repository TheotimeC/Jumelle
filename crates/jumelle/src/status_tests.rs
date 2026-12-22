use super::*;
use crate::{Resolved, Side, SkipReason, Skipped, SyncReport};

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden");

/// Compares `bytes` with a golden file; `JUMELLE_UPDATE_GOLDEN=1` rewrites it instead.
fn golden(name: &str, bytes: &[u8]) {
    let path = Path::new(GOLDEN).join(name);
    if std::env::var_os("JUMELLE_UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(GOLDEN).unwrap();
        std::fs::write(&path, bytes).unwrap();
        return;
    }
    let want = std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e} (JUMELLE_UPDATE_GOLDEN=1 creates it)",
            path.display()
        )
    });
    // Git may check text files out with CRLF on Windows.
    let want = String::from_utf8(want).unwrap().replace("\r\n", "\n");
    assert_eq!(
        String::from_utf8_lossy(bytes),
        want,
        "{name} changed: a schema change needs an ADR (see docs/status-and-events.md)"
    );
}

const T0: Timestamp = Timestamp(1_797_586_200_250); // 2026-12-18T09:30:00.250Z

fn t(seconds: u64) -> Timestamp {
    Timestamp(T0.0 + seconds * 1000)
}

fn roots() -> Roots {
    Roots {
        windows: r"C:\work\app".into(),
        wsl: "~/app".into(),
        distribution: "Ubuntu".into(),
    }
}

fn synced() -> Status {
    Status {
        schema: STATUS_SCHEMA,
        state: State::Synced,
        running: true,
        command: "watch".into(),
        mode: Some("two-way".into()),
        version: "0.3.0".into(),
        pid: 4242,
        roots: roots(),
        started: T0,
        heartbeat: Heartbeat {
            at: t(65),
            interval_ms: 5000,
        },
        peer: PeerStatus {
            connected: true,
            connections: 1,
            since: Some(T0),
        },
        counts: Counts {
            windows_files: Some(1250),
            wsl_files: Some(1250),
            ..Counts::default()
        },
        current_cycle: None,
        last_cycle: Some(Cycle {
            number: 3,
            started: t(60),
            ended: Timestamp(t(60).0 + 148),
            duration_ms: 148,
            cause: Some("changes".into()),
            targeted: true,
            outcome: Outcome::Ok,
            lot: Some(17),
            changes: Changes {
                copied_to_wsl: 2,
                bytes_to_wsl: 5120,
                ..Changes::default()
            },
        }),
        error: None,
        conflicts: Vec::new(),
        blocked: Vec::new(),
        held_lots: Vec::new(),
    }
}

/// A conflict, blocked paths with hostile names, a held lot and a round in progress.
fn troubled() -> Status {
    let mut s = synced();
    s.state = State::Syncing;
    s.command = "sync".into();
    s.counts = Counts {
        windows_files: Some(9),
        wsl_files: Some(12),
        conflicts: 1,
        blocked: 4,
        held_deletions: 1,
        held_overwrites: 1,
        queued_to_windows: 0,
        queued_to_wsl: 2,
    };
    s.current_cycle = Some(CurrentCycle {
        number: 4,
        started: t(70),
        files_planned: Some(4),
        bytes_planned: Some(8192),
        files_copied: 1,
        bytes_copied: 2048,
    });
    s.last_cycle.as_mut().unwrap().cause = None;
    s.conflicts = vec![Conflict {
        id: conflict_id("docs/notes.md"),
        path: "docs/notes.md".into(),
        truncated: false,
        since: t(10),
    }];
    s.blocked = vec![
        blocked_entry(&Skipped::new(
            "a:b",
            Side::Wsl,
            SkipReason::InvalidName,
            "name not allowed on Windows",
        )),
        blocked_entry(&Skipped::new(
            "evil\u{1b}]0;pwned\u{7}\u{202e}txt.exe\u{85}",
            Side::Wsl,
            SkipReason::InvalidName,
            "detail\r\nwith \"quotes\"",
        )),
        blocked_entry(&Skipped::new(
            "old/gone.txt",
            Side::Windows,
            SkipReason::MassDeletion,
            "1 deletion(s) and 1 overwrite(s) of Windows files in one sync, more than the \
             limit of 0",
        )),
        blocked_entry(&Skipped::new(
            "src/main.rs",
            Side::Windows,
            SkipReason::MassOverwrite,
            "1 deletion(s) and 1 overwrite(s) of Windows files in one sync, more than the \
             limit of 0",
        )),
    ];
    s.held_lots = vec![HeldLot {
        id: None,
        side: Side::Windows,
        count: 2,
        deletions: 1,
        overwrites: 1,
        created: t(30),
    }];
    s
}

#[test]
fn the_state_table_picks_the_first_rule_that_applies() {
    use Failure::*;
    let f = |syncing, failure, conflicts, blocked| Facts {
        syncing,
        failure,
        conflicts,
        blocked,
        queued: 0,
    };
    let cases = [
        (f(false, None, 0, 0), State::Synced),
        (f(false, None, 0, 4), State::Pending),
        (
            Facts {
                queued: 3,
                ..f(false, None, 0, 0)
            },
            State::Pending,
        ),
        (
            Facts {
                queued: 3,
                ..f(false, None, 2, 0)
            },
            State::Conflict,
        ),
        (f(false, None, 2, 0), State::Conflict),
        (f(false, None, 2, 4), State::Conflict),
        (f(false, Some(Error), 2, 4), State::Error),
        (f(false, Some(LostConnection), 2, 4), State::Offline),
        (f(true, Some(LostConnection), 2, 4), State::Syncing),
        (f(true, Some(Error), 0, 0), State::Syncing),
        (f(true, None, 0, 0), State::Syncing),
    ];
    for (facts, want) in cases {
        assert_eq!(derive_state(&facts), want, "{facts:?}");
    }
}

#[test]
fn connection_errors_are_offline_and_others_are_errors() {
    use io::ErrorKind::*;
    for kind in [
        BrokenPipe,
        UnexpectedEof,
        ConnectionReset,
        TimedOut,
        NotConnected,
    ] {
        assert!(is_lost_connection(&io::Error::new(kind, "x")), "{kind:?}");
    }
    for kind in [NotFound, InvalidData, PermissionDenied, ResourceBusy, Other] {
        assert!(!is_lost_connection(&io::Error::new(kind, "x")), "{kind:?}");
    }
}

#[test]
fn readers_see_stopped_gone_or_silent_writers_as_offline() {
    let s = synced();
    let at = s.heartbeat.at;
    let later = |ms: u64| Timestamp(at.0 + ms);
    let o = observe(&s, later(1000), Some(true));
    assert_eq!(
        (o.state, o.offline, o.heartbeat_age_ms),
        (State::Synced, None, 1000)
    );
    assert_eq!(observe(&s, later(15_000), None).state, State::Synced);
    let o = observe(&s, later(15_001), None);
    assert_eq!(
        (o.state, o.offline),
        (State::Offline, Some(OfflineReason::StaleHeartbeat))
    );
    let o = observe(&s, later(10), Some(false));
    assert_eq!(o.offline, Some(OfflineReason::ProcessGone));
    // A clock that went backwards is not staleness.
    assert_eq!(
        observe(&s, Timestamp(at.0 - 60_000), None).heartbeat_age_ms,
        0
    );
    let mut stopped = s.clone();
    stopped.running = false;
    assert_eq!(
        observe(&stopped, later(10), Some(true)).offline,
        Some(OfflineReason::Stopped)
    );
    let mut lost = s;
    lost.state = State::Offline;
    assert_eq!(
        observe(&lost, later(10), Some(true)).offline,
        Some(OfflineReason::PeerLost)
    );
}

#[test]
fn schema_v1_matches_the_golden_files_and_reads_back() {
    for (name, status) in [
        ("status-v1-synced.json", synced()),
        ("status-v1-troubled.json", troubled()),
    ] {
        let bytes = encode_status(&status);
        golden(name, &bytes);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.status.json");
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(read_status(&path).unwrap(), status, "{name}");
    }
}

#[test]
fn event_lines_match_the_golden_file() {
    let events = [
        Event::SessionStart {
            command: "watch".into(),
            version: "0.3.0".into(),
            roots: roots(),
        },
        Event::PeerConnected { connection: 1 },
        Event::CycleStart { cycle: 1 },
        Event::Conflict {
            id: conflict_id("docs/notes.md"),
            path: "docs/notes.md".into(),
            truncated: false,
            resolution: Resolution::Unresolved,
            winner: None,
            kept: None,
        },
        Event::Conflict {
            id: conflict_id("src/main.rs"),
            path: "src/main.rs".into(),
            truncated: false,
            resolution: Resolution::Resolved,
            winner: Some(Side::Windows),
            kept: Some(".jumelle/conflicts/20261218-093000/src/main.rs".into()),
        },
        Event::Blocked {
            path: "evil\u{1b}[2J\u{202e}".into(),
            truncated: false,
            side: Side::Wsl,
            reason: "InvalidName".into(),
            detail: "name not allowed on Windows".into(),
        },
        Event::MassDeletionHeld {
            id: Some(18),
            side: Side::Windows,
            count: 1500,
            deletions: 900,
            overwrites: 600,
        },
        Event::EventsOmitted {
            kind: "blocked".into(),
            count: 12,
        },
        Event::CycleEnd {
            cycle: 1,
            outcome: Outcome::Ok,
            state: State::Conflict,
            duration_ms: 812,
            cause: Some("startup".into()),
            targeted: false,
            lot: Some(18),
            changes: Changes {
                copied_to_windows: 3,
                bytes_to_windows: 900,
                resolved: 1,
                ..Changes::default()
            },
            conflicts: 1,
            blocked: 1513,
        },
        Event::PeerLost {
            kind: "UnexpectedEof".into(),
            message: "the WSL side closed the connection".into(),
        },
        Event::Error {
            kind: "InvalidData".into(),
            message: "WSL folder: tree identity does not match".into(),
        },
        Event::ModeChanged {
            mode: "push-only".into(),
        },
        Event::SessionStop {
            state: State::Offline,
        },
    ];
    let mut text = Vec::new();
    for (i, e) in events.iter().enumerate() {
        let line = encode_event(t(i as u64), 4242, i as u64 + 1, e);
        // Each line parses back to the same event.
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(value["schema"], 1);
        let back: Event = serde_json::from_value(value).unwrap();
        assert_eq!(&back, e);
        text.extend(line);
    }
    golden("events-v1.jsonl", &text);
}

#[test]
fn hostile_strings_are_escaped_and_capped() {
    let mut name = "\u{1b}[31m\u{9b}\u{7f}\u{202e}\u{2066}\u{2028}é中".repeat(200);
    name.push('😀');
    let s = Skipped::new(
        name.clone(),
        Side::Wsl,
        SkipReason::InvalidName,
        name.clone(),
    );
    let b = blocked_entry(&s);
    assert!(
        b.truncated && b.path.len() <= MAX_PATH_BYTES,
        "{}",
        b.path.len()
    );
    assert!(name.starts_with(&b.path));
    assert!(b.detail.len() <= MAX_TEXT_BYTES + '…'.len_utf8());
    let mut status = synced();
    status.blocked = vec![b.clone()];
    let bytes = encode_status(&status);
    let text = std::str::from_utf8(&bytes).unwrap();
    assert!(
        !text.chars().any(|c| escaped(c) && c != '\n'),
        "raw control or bidi character in {text}"
    );
    assert!(text.contains(r"\u001b[31m\u009b\u007f\u202e\u2066\u2028é中"));
    assert_eq!(
        serde_json::from_slice::<Status>(&bytes).unwrap().blocked,
        [b]
    );
    let line = encode_event(
        T0,
        1,
        1,
        &Event::Error {
            kind: "Other".into(),
            message: name.clone(),
        },
    );
    assert_eq!(line.iter().filter(|&&c| c == b'\n').count(), 1);
    assert!(
        !std::str::from_utf8(&line)
            .unwrap()
            .trim_end()
            .chars()
            .any(escaped)
    );
}

#[test]
fn lists_and_the_whole_file_are_bounded() {
    // A hostile tree: many long names made of characters that escape to six bytes each.
    let worst = "\u{1}".repeat(5000);
    let skipped: Vec<Skipped> = (0..10_000)
        .map(|i| {
            Skipped::new(
                format!("{worst}{i}"),
                Side::Wsl,
                SkipReason::Io,
                worst.clone(),
            )
        })
        .collect();
    let conflicts: Vec<String> = (0..10_000).map(|i| format!("{worst}/{i}")).collect();
    let report = SyncReport {
        skipped,
        conflicts,
        ..SyncReport::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let reporter = Reporter::new(
        SessionInfo::new("sync", "C:/x", "~/x", ""),
        ReporterOptions::default(),
    );
    reporter.attach(dir.path().join("p.status.json"));
    reporter.round_finished(&report, Standing::of(&report), None);
    let snapshot = reporter.snapshot();
    assert_eq!(snapshot.blocked.len(), MAX_LISTED);
    assert_eq!(snapshot.conflicts.len(), MAX_LISTED);
    assert_eq!(
        (snapshot.counts.blocked, snapshot.counts.conflicts),
        (10_000, 10_000)
    );
    assert!(snapshot.blocked.iter().all(|b| b.truncated));
    let bytes = encode_status(&snapshot);
    assert!(bytes.len() <= MAX_STATUS_BYTES, "{}", bytes.len());
    let back: Status = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(back.counts.blocked, 10_000);
    assert!(!back.blocked.is_empty() && back.blocked.len() < MAX_LISTED);
    reporter.finish();
    let written = std::fs::read(dir.path().join("p.status.json")).unwrap();
    assert!(written.len() <= MAX_STATUS_BYTES);
}

#[test]
fn replacing_the_file_is_atomic_for_readers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.status.json");
    let small = encode_status(&synced());
    let large = encode_status(&troubled());
    replace_file(&path, &small).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            let mut reads = 0;
            while !stop.load(Ordering::Relaxed) {
                match std::fs::read(&path) {
                    Ok(bytes) => {
                        assert!(bytes == small || bytes == large, "torn read");
                        reads += 1;
                    }
                    // Between the old file's removal and the rename on some systems.
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    // A Windows reader that hits the rename itself.
                    Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {}
                    Err(e) => panic!("{e}"),
                }
            }
            reads
        });
        for i in 0..300 {
            replace_file(&path, if i % 2 == 0 { &large } else { &small }).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        assert!(reader.join().unwrap() > 0);
    });
    // No temporary file is left behind.
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
    assert_eq!(names.len(), 1);
}

#[test]
fn reading_reports_missing_damaged_and_newer_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.status.json");
    assert!(matches!(read_status(&path), Err(ReadError::Missing)));
    std::fs::write(&path, b"{\"schema\":1,\"state\":\"syn").unwrap();
    assert!(matches!(read_status(&path), Err(ReadError::Invalid(_))));
    std::fs::write(&path, b"{\"state\":\"synced\"}").unwrap();
    assert!(matches!(read_status(&path), Err(ReadError::Invalid(_))));
    std::fs::write(&path, b"{\"schema\":2,\"state\":\"something new\"}").unwrap();
    assert!(matches!(read_status(&path), Err(ReadError::Unsupported(2))));
    // Unknown fields (added later within schema 1) are ignored, missing ones default.
    std::fs::write(
        &path,
        b"{\"schema\":1,\"state\":\"pending\",\"future\":{\"x\":1},\"running\":true}",
    )
    .unwrap();
    let s = read_status(&path).unwrap();
    assert_eq!(
        (s.state, s.running, s.counts.blocked),
        (State::Pending, true, 0)
    );
}

#[test]
fn file_names_follow_the_state_file() {
    let state = Path::new("dir").join("0123abcd.state");
    let status = status_file_of(&state);
    assert_eq!(status, Path::new("dir").join("0123abcd.status.json"));
    assert_eq!(
        events_file_of(&status),
        Path::new("dir").join("0123abcd.events.jsonl")
    );
    assert_eq!(
        eventlog::rotated(&events_file_of(&status), 2),
        Path::new("dir").join("0123abcd.events.2.jsonl")
    );
}

#[test]
fn held_lots_follow_the_round_that_holds_them() {
    let held = |side, path: &str| Skipped::new(path, side, SkipReason::MassDeletion, "");
    let standing = [
        held(Side::Windows, "a"),
        Skipped::new("b", Side::Windows, SkipReason::MassOverwrite, ""),
        held(Side::Wsl, "c"),
        Skipped::new("d", Side::Wsl, SkipReason::Io, ""),
    ];
    let lots = held_lots(&standing, &standing, Some(7), &[], t(1));
    assert_eq!(
        lots,
        [
            HeldLot {
                id: Some(7),
                side: Side::Windows,
                count: 2,
                deletions: 1,
                overwrites: 1,
                created: t(1)
            },
            HeldLot {
                id: Some(7),
                side: Side::Wsl,
                count: 1,
                deletions: 1,
                overwrites: 0,
                created: t(1)
            },
        ]
    );
    // A later targeted round that did not look at them keeps id and creation time; a
    // round that holds them again gives its lot id.
    let again = [held(Side::Wsl, "c")];
    let later = held_lots(&standing, &again, Some(9), &lots, t(5));
    assert_eq!((later[0].id, later[0].created), (Some(7), t(1)));
    assert_eq!((later[1].id, later[1].created), (Some(9), t(1)));
    assert!(held_lots(&standing[3..], &[], None, &later, t(6)).is_empty());
}

fn report_with(skipped: Vec<Skipped>, conflicts: Vec<String>) -> SyncReport {
    SyncReport {
        skipped,
        conflicts,
        windows_files: 3,
        wsl_files: 4,
        elapsed: Duration::from_millis(12),
        ..SyncReport::default()
    }
}

fn events_of(path: &Path) -> Vec<serde_json::Value> {
    read_events(path).unwrap()
}

fn names(events: &[serde_json::Value]) -> Vec<String> {
    events
        .iter()
        .map(|e| e["event"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_reporter_writes_status_and_new_events_only() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("p.status.json");
    let options = ReporterOptions::default()
        .heartbeat(Duration::from_secs(60))
        .events(Some(EventLogOptions::default()));
    let reporter = Reporter::new(SessionInfo::new("watch", r"C:\w", "~/w", "Ubuntu"), options);
    assert!(
        !file.exists() && reporter.events_file().is_none(),
        "nothing before attach"
    );
    reporter.attach(file.clone());
    let events = reporter.events_file().unwrap();
    reporter.connected();
    reporter.round_started();
    let skip = Skipped::new("bad:name", Side::Wsl, SkipReason::InvalidName, "");
    let mut first = report_with(vec![skip.clone()], vec!["clash".into()]);
    first.resolved.push(Resolved {
        path: "won".into(),
        winner: Side::Windows,
        kept: ".jumelle/conflicts/b/won".into(),
    });
    reporter.round_finished(&first, Standing::of(&first), Some("startup"));
    // The same problems again: no new per-path event.
    let second = report_with(vec![skip], vec!["clash".into()]);
    reporter.round_started();
    reporter.round_finished(&second, Standing::of(&second), Some("changes"));
    let s = reporter.snapshot();
    assert_eq!(s.state, State::Conflict);
    assert_eq!((s.counts.conflicts, s.counts.blocked), (1, 1));
    assert_eq!(s.conflicts[0].path, "clash");
    assert_eq!(s.last_cycle.as_ref().unwrap().number, 2);
    assert_eq!(
        s.last_cycle.as_ref().unwrap().cause.as_deref(),
        Some("changes")
    );
    reporter.failed(&io::Error::new(io::ErrorKind::UnexpectedEof, "peer gone"));
    assert_eq!(reporter.snapshot().state, State::Offline);
    reporter.connected();
    assert_eq!(reporter.snapshot().state, State::Conflict, "back online");
    reporter.finish();
    let written = read_status(&file).unwrap();
    assert!(!written.running);
    assert_eq!(written.state, State::Conflict);
    assert_eq!(written.peer.connections, 2);
    let all = events_of(&events);
    assert_eq!(
        names(&all),
        [
            "session-start",
            "peer-connected",
            "cycle-start",
            "conflict",
            "conflict",
            "blocked",
            "cycle-end",
            "cycle-start",
            "cycle-end",
            "peer-lost",
            "peer-connected",
            "session-stop",
        ]
    );
    assert_eq!(all[3]["resolution"], "resolved");
    assert_eq!(all[4]["resolution"], "unresolved");
    assert_eq!(all[5]["reason"], "InvalidName");
    assert_eq!(all[6]["state"], "conflict");
    let seqs: Vec<u64> = all.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[1] == w[0] + 1));
}

#[test]
fn a_failed_round_is_an_error_until_a_round_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let reporter = Reporter::new(SessionInfo::default(), ReporterOptions::default());
    reporter.attach(dir.path().join("p.status.json"));
    assert_eq!(reporter.snapshot().state, State::Syncing, "starting");
    reporter.round_started();
    reporter.sync_result(&Err(io::Error::new(io::ErrorKind::InvalidData, "identity")));
    let s = reporter.snapshot();
    assert_eq!(s.state, State::Error);
    assert_eq!(s.last_cycle.as_ref().unwrap().outcome, Outcome::Error);
    assert_eq!(s.error.as_ref().unwrap().message, "identity");
    reporter.connected();
    assert_eq!(
        reporter.snapshot().state,
        State::Error,
        "an error survives a reconnection"
    );
    reporter.round_started();
    reporter.sync_result(&Ok(report_with(Vec::new(), Vec::new())));
    let s = reporter.snapshot();
    assert_eq!((s.state, s.error.is_none()), (State::Synced, true));
    assert_eq!(s.counts.windows_files, Some(3));
}

#[test]
fn the_heartbeat_rewrites_the_file_while_idle() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("p.status.json");
    let reporter = Reporter::new(
        SessionInfo::default(),
        ReporterOptions::default().heartbeat(Duration::from_millis(50)),
    );
    reporter.attach(file.clone());
    let report = report_with(Vec::new(), Vec::new());
    reporter.round_finished(&report, Standing::of(&report), None);
    let deadline = Instant::now() + Duration::from_secs(10);
    let first = loop {
        if let Ok(s) = read_status(&file)
            && s.last_cycle.is_some()
        {
            break s.heartbeat.at;
        }
        assert!(Instant::now() < deadline, "no status written");
        std::thread::sleep(Duration::from_millis(5));
    };
    let fresher = loop {
        let at = read_status(&file).map(|s| s.heartbeat.at).unwrap_or(first);
        if at > first {
            break at;
        }
        assert!(Instant::now() < deadline, "heartbeat not refreshed");
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(fresher > first);
    let written = read_status(&file).unwrap();
    assert_eq!((written.state, written.running), (State::Synced, true));
    assert_eq!(written.heartbeat.interval_ms, 50);
    reporter.finish();
    assert!(!read_status(&file).unwrap().running);
}

#[test]
fn per_path_events_are_capped_per_round() {
    let dir = tempfile::tempdir().unwrap();
    let reporter = Reporter::new(
        SessionInfo::default(),
        ReporterOptions::default().events(Some(EventLogOptions::default())),
    );
    reporter.attach(dir.path().join("p.status.json"));
    let skipped: Vec<Skipped> = (0..250)
        .map(|i| Skipped::new(format!("f{i:03}"), Side::Wsl, SkipReason::Symlink, ""))
        .collect();
    let mut held: Vec<Skipped> = (0..2000)
        .map(|i| Skipped::new(format!("h{i}"), Side::Windows, SkipReason::MassDeletion, ""))
        .collect();
    held.extend(skipped);
    let report = report_with(held, Vec::new());
    reporter.round_finished(&report, Standing::of(&report), None);
    let events_file = reporter.events_file().unwrap();
    reporter.finish();
    let all = events_of(&events_file);
    let count = |name: &str| all.iter().filter(|e| e["event"] == name).count();
    assert_eq!(count("blocked"), MAX_PATH_EVENTS);
    assert_eq!(count("mass-deletion-held"), 1);
    let omitted = all.iter().find(|e| e["event"] == "events-omitted").unwrap();
    assert_eq!(
        (omitted["kind"].as_str(), omitted["count"].as_u64()),
        (Some("blocked"), Some(150))
    );
    let held = all
        .iter()
        .find(|e| e["event"] == "mass-deletion-held")
        .unwrap();
    assert_eq!(held["count"], 2000);
    assert_eq!(held["side"], "windows");
}

#[test]
fn a_new_lot_id_alone_emits_no_event() {
    // WSL saves a held file again in every round: the lot takes a new id each time
    // (ADR 0021), which status.json shows; the event stream says only when what is
    // held changes.
    let dir = tempfile::tempdir().unwrap();
    let reporter = Reporter::new(
        SessionInfo::default(),
        ReporterOptions::default().events(Some(EventLogOptions::default())),
    );
    let file = dir.path().join("p.status.json");
    reporter.attach(file.clone());
    let held = |n: usize, reason: SkipReason| -> Vec<Skipped> {
        (0..n)
            .map(|i| Skipped::new(format!("h{i}"), Side::Windows, reason, ""))
            .collect()
    };
    let round = |lot: u64, skipped: Vec<Skipped>| {
        let mut report = report_with(skipped, Vec::new());
        report.held_lot = Some(lot);
        reporter.round_finished(&report, Standing::of(&report), None);
    };
    for lot in [4, 6, 9] {
        round(lot, held(3, SkipReason::MassOverwrite));
    }
    // One more change joins: a new event.
    let mut more = held(3, SkipReason::MassOverwrite);
    more.push(Skipped::new(
        "x",
        Side::Windows,
        SkipReason::MassDeletion,
        "",
    ));
    round(11, more);
    let events_file = reporter.events_file().unwrap();
    reporter.finish();
    assert_eq!(read_status(&file).unwrap().held_lots[0].id, Some(11));
    let ids: Vec<_> = (events_of(&events_file).iter())
        .filter(|e| e["event"] == "mass-deletion-held")
        .map(|e| (e["id"].as_u64(), e["deletions"].as_u64()))
        .collect();
    assert_eq!(ids, [(Some(4), Some(0)), (Some(11), Some(1))]);
}

#[test]
fn sides_are_lowercase_in_json_and_old_names_still_read() {
    assert_eq!(
        serde_json::to_string(&Side::Windows).unwrap(),
        "\"windows\""
    );
    assert_eq!(serde_json::to_string(&Side::Wsl).unwrap(), "\"wsl\"");
    for (text, side) in [
        ("\"windows\"", Side::Windows),
        ("\"Windows\"", Side::Windows),
        ("\"wsl\"", Side::Wsl),
        ("\"Wsl\"", Side::Wsl),
    ] {
        assert_eq!(serde_json::from_str::<Side>(text).unwrap(), side);
    }
}

#[test]
fn one_line_json_escapes_like_status_json() {
    let line = to_safe_json_line(&serde_json::json!({"path": "a\u{202e}b\u{2028}c"}));
    let escaped = ["a", "u202eb", "u2028c"].join("\\");
    assert_eq!(line, format!("{{\"path\":\"{escaped}\"}}"));
}

#[test]
fn damaged_status_errors_cannot_drive_the_terminal() {
    // serde quotes the bad value in its message: a crafted enum value must not reach the
    // terminal raw, whichever field carries it.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.status.json");
    let evil = r"\u001b]0;pwned\u0007\u001b[2J\u202e\u200b";
    for doc in [
        format!(r#"{{"schema":1,"state":"{evil}"}}"#),
        format!(
            r#"{{"schema":1,"state":"error","blocked":[{{"path":"a","side":"{evil}","reason":"x"}}]}}"#
        ),
        format!(r#"{{"schema":1,"state":"error","last_cycle":{{"outcome":"{evil}"}}}}"#),
    ] {
        std::fs::write(&path, doc.as_bytes()).unwrap();
        let e = read_status(&path).unwrap_err();
        assert!(matches!(e, ReadError::Invalid(_)), "{e:?}");
        let shown = e.to_string();
        assert!(!shown.chars().any(escaped), "{shown:?}");
        assert!(shown.contains(r"\u{1b}"), "{shown:?}");
    }
}

#[test]
fn safe_json_escapes_format_characters_outside_the_bmp() {
    let line = to_safe_json_line(&serde_json::json!({"p": "a\u{200b}\u{feff}\u{e0041}b"}));
    assert!(!line.chars().any(escaped), "{line}");
    let escaped_text = ["a", "u200b", "ufeff", "udb40", "udc41b"].join("\\");
    assert_eq!(line, format!("{{\"p\":\"{escaped_text}\"}}"));
    let back: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(back["p"], "a\u{200b}\u{feff}\u{e0041}b");
}
