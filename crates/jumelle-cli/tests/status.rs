//! `jumelle status` as a process: where it looks, what it prints, its exit codes. The
//! status files are written here with the library's encoder, as a session would.

use jumelle::{
    FolderPair, Side,
    status::{Blocked, Heartbeat, STATUS_SCHEMA, State, Status, Timestamp, encode_status},
};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("project")).unwrap();
        Self { tmp }
    }

    fn local_app_data(&self) -> PathBuf {
        self.tmp.path().join("appdata")
    }

    fn project(&self) -> PathBuf {
        self.tmp.path().join("project")
    }

    /// Where `jumelle status --wsl ~/app` in the project folder looks.
    fn status_file(&self) -> PathBuf {
        let pair = FolderPair {
            windows_root: self.project(),
            distribution: String::new(),
            linux_root: "~/app".into(),
            peer: String::new(),
        };
        let dir = self.local_app_data().join("jumelle").join("state");
        pair.status_file(&dir).unwrap()
    }

    fn write(&self, status: &Status) {
        let file = self.status_file();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, encode_status(status)).unwrap();
    }

    fn run(&self, json: bool) -> (u8, String) {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jumelle"));
        cmd.arg("status")
            .args(["--wsl", "~/app"])
            .current_dir(self.project())
            .env("LOCALAPPDATA", self.local_app_data())
            .env("XDG_CACHE_HOME", self.local_app_data())
            .env(
                "JUMELLE_DAEMON_ENDPOINT",
                format!("statustest-{}", std::process::id()),
            );
        if json {
            cmd.arg("--json");
        }
        let out = cmd.output().unwrap();
        let code = out.status.code().unwrap() as u8;
        (code, String::from_utf8(out.stdout).unwrap())
    }

    fn json(&self) -> (u8, serde_json::Value) {
        let (code, text) = self.run(true);
        (
            code,
            serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}")),
        )
    }
}

fn live(state: State) -> Status {
    Status {
        schema: STATUS_SCHEMA,
        state,
        running: true,
        command: "watch".into(),
        version: jumelle::VERSION.into(),
        pid: std::process::id(),
        started: Timestamp::now(),
        heartbeat: Heartbeat {
            at: Timestamp::now(),
            interval_ms: 5000,
        },
        ..Status::default()
    }
}

#[test]
fn no_status_file_is_exit_code_2() {
    let env = Env::new();
    let (code, v) = env.json();
    assert_eq!(code, 2);
    assert_eq!(v["state"], serde_json::Value::Null);
    assert_eq!(v["problem"], "missing");
    let file = v["status_file"].as_str().unwrap();
    assert_eq!(Path::new(file), env.status_file());
}

#[test]
fn a_live_session_reports_its_state_and_exit_code() {
    let env = Env::new();
    for (state, code) in [
        (State::Synced, 0),
        (State::Syncing, 1),
        (State::Pending, 1),
        (State::Conflict, 1),
        (State::Offline, 1),
        (State::Error, 2),
    ] {
        env.write(&live(state));
        let (got, v) = env.json();
        assert_eq!(got, code, "{state}");
        assert_eq!(v["state"], state.as_str());
        assert_eq!(v["recorded_state"], state.as_str());
        assert_eq!(v["schema"], 1);
        let reason = if state == State::Offline {
            serde_json::json!("peer-lost")
        } else {
            serde_json::Value::Null
        };
        assert_eq!(v["offline_reason"], reason, "{state}");
        assert_eq!(v["command"], "watch");
    }
}

#[test]
fn a_stale_heartbeat_a_dead_writer_or_a_stopped_session_is_offline() {
    let env = Env::new();
    let mut stale = live(State::Synced);
    stale.heartbeat.at = Timestamp(Timestamp::now().millis() - 16_000);
    env.write(&stale);
    let (code, v) = env.json();
    assert_eq!(
        (code, &v["state"], &v["offline_reason"]),
        (1, &"offline".into(), &"stale-heartbeat".into())
    );
    assert_eq!(v["recorded_state"], "synced");
    assert!(v["heartbeat_age_ms"].as_u64().unwrap() >= 16_000);

    if jumelle::status::process_alive(std::process::id()).is_some() {
        let mut gone = live(State::Synced);
        // Exits at once; its id is free while nothing reuses it.
        let mut child = Command::new(env!("CARGO_BIN_EXE_jumelle"))
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        gone.pid = child.id();
        child.wait().unwrap();
        drop(child);
        env.write(&gone);
        let (code, v) = env.json();
        if v["offline_reason"] != serde_json::Value::Null {
            assert_eq!((code, &v["offline_reason"]), (1, &"process-gone".into()));
        }
    }

    let mut stopped = live(State::Synced);
    stopped.running = false;
    env.write(&stopped);
    let (code, v) = env.json();
    assert_eq!((code, &v["offline_reason"]), (1, &"stopped".into()));
    let (code, text) = env.run(false);
    assert_eq!(code, 1);
    assert!(text.starts_with("offline (stopped): watch (pid "), "{text}");
    assert!(text.contains("last state synced"), "{text}");
}

#[test]
fn human_output_lists_problems_without_terminal_controls() {
    let env = Env::new();
    let mut s = live(State::Pending);
    s.counts.blocked = 250;
    s.blocked = vec![Blocked {
        path: "evil\u{1b}[2J\u{202e}name".into(),
        truncated: false,
        side: Side::Wsl,
        reason: "InvalidName".into(),
        detail: "name not allowed on Windows".into(),
    }];
    env.write(&s);
    let (code, text) = env.run(false);
    assert_eq!(code, 1);
    assert!(text.starts_with("pending: watch (pid "), "{text}");
    assert!(text.contains("blocked (250):"), "{text}");
    assert!(
        text.contains(r"evil\u{1b}[2J\u{202e}name (WSL): InvalidName"),
        "{text}"
    );
    assert!(text.contains("... and 249 more"), "{text}");
    assert!(
        !text.chars().any(|c| c.is_control() && c != '\n'),
        "{text:?}"
    );
    let (_, json) = env.run(true);
    assert!(
        !json.chars().any(|c| c.is_control() && c != '\n'),
        "{json:?}"
    );
    assert!(!json.contains('\u{202e}'));
}

#[test]
fn a_newer_schema_is_refused() {
    let env = Env::new();
    let file = env.status_file();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, br#"{"schema":2,"state":"hyperspace"}"#).unwrap();
    let (code, v) = env.json();
    assert_eq!((code, &v["problem"]), (2, &"unsupported-schema".into()));
}

/// `jumelle sync --events` against a real WSL distribution writes the status and events
/// `jumelle status` reads, hostile names included.
#[cfg(windows)]
#[test]
#[ignore = "requires Ubuntu WSL and JUMELLE_TEST_PEER pointing to the built Linux binary"]
fn a_real_sync_writes_what_status_reads() {
    let distro = std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into());
    let peer = std::env::var("JUMELLE_TEST_PEER").expect("JUMELLE_TEST_PEER");
    let wsl = |args: &[&str]| {
        let out = Command::new("wsl.exe")
            .args(["-d", &distro, "--exec"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let root = wsl(&["mktemp", "-d", "/tmp/jumelle-status-XXXXXXXX"]);
    let root = root.trim().to_owned();
    wsl(&[
        "sh",
        "-c",
        r#"cd "$1" && echo ok > ok.txt && echo x > 'a:b' && echo y > "$(printf 'evil\033[2J')""#,
        "sh",
        &root,
    ]);
    let env = Env::new();
    let jumelle = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_jumelle"))
            .args(args)
            .args(["--wsl", &root, "-d", &distro])
            .current_dir(env.project())
            .env("LOCALAPPDATA", env.local_app_data())
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            String::from_utf8(out.stdout).unwrap(),
        )
    };
    let result = std::panic::catch_unwind(|| {
        let (code, _) = jumelle(&["sync", "--peer", &peer, "--events", "--quiet"]);
        assert_eq!(code, 1, "two names are skipped");
        let (code, text) = jumelle(&["status", "--json"]);
        assert_eq!(code, 1, "{text}");
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["state"], "offline");
        assert_eq!(v["offline_reason"], "stopped");
        assert_eq!(v["recorded_state"], "pending");
        assert_eq!(v["command"], "sync");
        assert_eq!(v["counts"]["blocked"], 2);
        let paths: Vec<&str> = v["blocked"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["a:b", "evil\u{1b}[2J"]);
        assert!(text.contains(r"evil\u001b[2J"), "{text}");
        assert_eq!(v["last_cycle"]["changes"]["copied_to_windows"], 1);
        let file = PathBuf::from(v["status_file"].as_str().unwrap());
        let events = jumelle::status::read_events(&jumelle::status::events_file_of(&file)).unwrap();
        let blocked = events.iter().filter(|e| e["event"] == "blocked").count();
        assert_eq!(blocked, 2);
        let (code, human) = jumelle(&["status"]);
        assert_eq!(code, 1);
        assert!(
            human.contains(r"evil\u{1b}[2J (WSL): InvalidName"),
            "{human}"
        );
    });
    wsl(&[
        "sh",
        "-c",
        r#"cd "$1" && rm -f -- ok.txt 'a:b' "$(printf 'evil\033[2J')" && rm -rf -- .jumelle && cd / && rmdir -- "$1""#,
        "sh",
        &root,
    ]);
    if let Err(panic) = result {
        std::panic::resume_unwind(panic);
    }
}
