//! `jumelle daemon`, `session`, `mode`, `run` and the routing of commands, as processes.
//! Each test has its own LOCALAPPDATA (state, registry, daemon log) and its own pipe name
//! (`JUMELLE_DAEMON_ENDPOINT`), so it never sees or starts the user's daemon; a daemon a
//! test starts is stopped (or killed) when the test ends.
//!
//! The sessions name a WSL distribution that does not exist: their peer never starts,
//! which is what these tests need (no WSL here; the real peer is in the WSL suite).

#![cfg(windows)]

use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Env {
    tmp: tempfile::TempDir,
    endpoint: String,
    daemon: Option<u32>,
}

struct Out {
    code: i32,
    stdout: String,
    stderr: String,
}

impl Out {
    fn json(&self) -> Value {
        serde_json::from_str(self.stdout.trim())
            .unwrap_or_else(|e| panic!("{e}: {:?} / {:?}", self.stdout, self.stderr))
    }
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("project").join("w")).unwrap();
        Self {
            endpoint: format!(
                "clitest-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ),
            tmp,
            daemon: None,
        }
    }

    fn appdata(&self) -> PathBuf {
        self.tmp.path().join("appdata")
    }

    fn project(&self) -> PathBuf {
        self.tmp.path().join("project")
    }

    /// A session config whose peer cannot start; `mode` as given.
    fn config(&self, mode: &str) -> PathBuf {
        let path = self.project().join("jumelle.toml");
        std::fs::write(
            &path,
            format!(
                "windows = 'w'\nlinux = '~/jumelle-cli-test'\ndistro = 'jumelle-test-no-such-distro'\n\
                 mode = \"{mode}\"\n[watch]\nevents = false\ninterval = \"1h\"\n"
            ),
        )
        .unwrap();
        path
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_jumelle"));
        cmd.args(args)
            .current_dir(self.project())
            .env("LOCALAPPDATA", self.appdata())
            .env("XDG_CACHE_HOME", self.appdata())
            .env("JUMELLE_DAEMON_ENDPOINT", &self.endpoint)
            .stdin(Stdio::null());
        cmd
    }

    fn run(&self, args: &[&str]) -> Out {
        let out = self.command(args).output().unwrap();
        Out {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn start_daemon(&mut self) -> Value {
        let out = self.run(&["daemon", "start", "--json"]);
        assert_eq!(out.code, 0, "{}", out.stderr);
        let v = out.json();
        self.daemon = v["pid"].as_u64().map(|p| p as u32);
        v
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(pid) = self.daemon {
            let _ = self.run(&["daemon", "stop"]);
            // Never leave one behind, even if stopping failed.
            let _ = Command::new("taskkill")
                .args(["/F", "/PID", &pid.to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

fn registry(appdata: &Path) -> Value {
    let text = std::fs::read_to_string(appdata.join("jumelle").join("sessions.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

#[test]
fn sessions_and_modes_without_a_daemon() {
    let env = Env::new();
    let out = env.run(&["daemon", "status", "--json"]);
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert_eq!(out.json(), serde_json::json!({"running": false}));
    assert_eq!(env.run(&["daemon", "stop"]).code, 0);

    let config = env.config("push-only");
    let out = env.run(&["session", "add", "web", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = out.json();
    assert_eq!(
        (v["name"].as_str(), v["hosted"].as_bool()),
        (Some("web"), Some(false))
    );
    let saved = registry(&env.appdata());
    assert_eq!(saved["version"], 1);
    assert_eq!(saved["sessions"][0]["name"], "web");
    assert_eq!(
        PathBuf::from(saved["sessions"][0]["config"].as_str().unwrap()),
        std::path::absolute(&config).unwrap()
    );
    // Names are checked, duplicates refused.
    assert_eq!(env.run(&["session", "add", "-bad"]).code, 2);
    assert_eq!(env.run(&["session", "add", "WEB"]).code, 2);

    let out = env.run(&["session", "list", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = out.json();
    assert_eq!(v["daemon"], false);
    assert_eq!(v["sessions"][0]["name"], "web");
    assert_eq!(v["sessions"][0]["mode"], "push-only");

    let out = env.run(&["mode", "web", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = out.json();
    assert_eq!(
        (v["mode"].as_str(), v["running"].as_bool()),
        (Some("push-only"), Some(false))
    );
    // No running session to change.
    let out = env.run(&["mode", "paused", "web"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("mode = \"paused\""), "{}", out.stderr);

    // `--session` resolves through the registry in the older commands too.
    let out = env.run(&["status", "--session", "web", "--json"]);
    assert_eq!(out.code, 2, "{}", out.stderr);
    assert_eq!(out.json()["problem"], "missing");

    // A run whose peer never starts: stopped by the end of its input, nothing flushed.
    let out = env.run(&["run", "web", "--stop-on-eof"]);
    assert_eq!(out.code, 1, "{}", out.stderr);
    assert!(out.stderr.contains("in mode push-only"), "{}", out.stderr);

    let out = env.run(&["session", "remove", "web", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(registry(&env.appdata())["sessions"], serde_json::json!([]));
    assert_eq!(env.run(&["session", "remove", "web"]).code, 2);

    // A damaged registry is an error, never an empty list.
    std::fs::write(env.appdata().join("jumelle").join("sessions.json"), "{oops").unwrap();
    let out = env.run(&["session", "list"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("sessions.json"), "{}", out.stderr);
    // Nor is a session name then taken for a folder.
    let out = env.run(&["run", "web", "--stop-on-eof"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("sessions.json"), "{}", out.stderr);
}

#[test]
fn daemon_lifecycle_and_routing() {
    let mut env = Env::new();
    env.config("push-only");
    assert_eq!(env.run(&["session", "add", "web"]).code, 0);

    let v = env.start_daemon();
    assert_eq!(v["started"], true);
    let pid = v["pid"].as_u64().unwrap();
    let again = env.run(&["daemon", "start", "--json"]).json();
    assert_eq!(
        (again["started"].as_bool(), again["pid"].as_u64()),
        (Some(false), Some(pid))
    );
    // A second daemon (as `start` would spawn it) cannot take the pipe.
    let out = env.run(&["daemon", "serve"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("another daemon"), "{}", out.stderr);

    let out = env.run(&["daemon", "status", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = out.json();
    assert_eq!(v["running"], true);
    assert_eq!(v["compatible"], true);
    assert_eq!(v["sessions"][0]["name"], "web");
    assert_eq!(v["sessions"][0]["mode"], "push-only");

    // Mode: shown and changed through the daemon.
    let v = env.run(&["mode", "web", "--json"]).json();
    assert_eq!(
        (v["mode"].as_str(), v["running"].as_bool()),
        (Some("push-only"), Some(true))
    );
    let out = env.run(&["mode", "two-way", "web", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    let v = out.json();
    assert_eq!(
        (v["mode"].as_str(), v["previous"].as_str()),
        (Some("two-way"), Some("push-only"))
    );
    // Found by its folder pair too (./jumelle.toml), not only by name.
    let v = env.run(&["mode", "--json"]).json();
    assert_eq!(
        (v["session"].as_str(), v["mode"].as_str()),
        (Some("web"), Some("two-way"))
    );

    // Status comes from the daemon's session.
    let out = env.run(&["status", "--json"]);
    let v = out.json();
    assert_eq!(v["command"], "daemon", "{}", out.stdout);
    assert_eq!(v["mode"], "two-way");

    // The session is not connected (no such distribution): a flush says so, exit 2.
    let out = env.run(&["flush", "web", "--timeout", "5s"]);
    assert_eq!(out.code, 2, "{} / {}", out.stdout, out.stderr);
    assert!(out.stderr.contains("not connected"), "{}", out.stderr);

    // A foreground run of a daemon's session is refused, pointing at --take-over.
    let out = env.run(&["run", "--stop-on-eof"]);
    assert_eq!(out.code, 2);
    assert!(out.stderr.contains("--take-over"), "{}", out.stderr);
    // Repair refuses too.
    assert_eq!(env.run(&["repair"]).code, 2);

    let out = env.run(&["session", "list", "--json"]);
    assert_eq!(out.json()["daemon"], true);

    // Stop: the final flush could not run (never connected), so exit 1.
    let out = env.run(&["daemon", "stop", "--json"]);
    assert_eq!(out.code, 1, "{} / {}", out.stdout, out.stderr);
    let v = out.json();
    assert_eq!(v["body"]["sessions"][0]["name"], "web");
    assert_eq!(v["body"]["sessions"][0]["exit"], 1);
    env.daemon = None;
    assert_eq!(env.run(&["daemon", "status"]).code, 1);
    let log = std::fs::read_to_string(
        env.appdata()
            .join("jumelle")
            .join("daemon")
            .join("daemon.log"),
    )
    .unwrap();
    assert!(log.contains("mode push-only -> two-way"), "{log}");
    assert!(log.contains("exited"), "{log}");
}

/// Runs `sh -c script` in the test distribution.
fn wsl(distro: &str, script: &str) -> std::process::Output {
    Command::new("wsl.exe")
        .args(["--distribution", distro, "--exec", "/bin/sh", "-c", script])
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Waits until the daemon says its session `web` is running.
fn until_running(env: &Env) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(90);
    loop {
        let v = env.run(&["daemon", "status", "--json"]).json();
        if v["sessions"][0]["host"] == "running" {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "not running: {v}");
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
}

/// The daemon and `run` against the real peer in WSL (`JUMELLE_TEST_PEER`,
/// `JUMELLE_TEST_DISTRO`, as for the library's WSL suite). Run from PowerShell:
/// `cargo test -p jumelle-cli --test daemon -- --ignored`.
#[test]
#[ignore = "needs WSL and an installed peer"]
fn daemon_and_run_against_real_wsl() {
    let peer = std::env::var("JUMELLE_TEST_PEER").expect("JUMELLE_TEST_PEER");
    let distro = std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into());
    let mut env = Env::new();
    let linux = format!(
        "/tmp/jumelle-cli-daemon-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    );
    assert!(
        wsl(&distro, &format!("mkdir -p '{linux}'"))
            .status
            .success()
    );
    std::fs::write(
        env.project().join("jumelle.toml"),
        format!("windows = 'w'\nlinux = '{linux}'\ndistro = '{distro}'\npeer = '{peer}'\n"),
    )
    .unwrap();
    let w = env.project().join("w");
    assert_eq!(env.run(&["session", "add", "web"]).code, 0);
    env.start_daemon();
    until_running(&env);

    // Two-way through the daemon.
    std::fs::write(w.join("a.txt"), "from windows").unwrap();
    let out = env.run(&["flush", "web"]);
    assert_eq!(out.code, 0, "{} / {}", out.stdout, out.stderr);
    let cat = wsl(&distro, &format!("cat '{linux}/a.txt'"));
    assert_eq!(String::from_utf8_lossy(&cat.stdout), "from windows");

    // Pull-only: WSL's change is queued, then a take-over run (two-way) brings it.
    assert_eq!(env.run(&["mode", "pull-only", "web"]).code, 0);
    assert!(
        wsl(&distro, &format!("printf agent > '{linux}/b.txt'"))
            .status
            .success()
    );
    let out = env.run(&["flush", "web", "--json"]);
    assert_eq!(out.code, 0, "{}", out.stderr);
    assert_eq!(out.json()["queued"][0]["path"], "b.txt", "{}", out.stdout);
    assert!(!w.join("b.txt").exists());
    let v = env.run(&["status", "--json"]).json();
    assert_eq!(v["mode"], "pull-only", "{v}");
    assert_eq!(v["counts"]["queued_to_windows"], 1, "{v}");
    assert_eq!(env.run(&["pull-now", "web"]).code, 0);
    assert!(!w.join("b.txt").exists());

    let out = env.run(&["run", "--take-over", "--stop-on-eof"]);
    assert_eq!(out.code, 0, "{} / {}", out.stdout, out.stderr);
    assert_eq!(std::fs::read(w.join("b.txt")).unwrap(), b"agent");
    // The daemon takes the pair back once the run has ended.
    until_running(&env);

    std::fs::write(w.join("c.txt"), "last").unwrap();
    let out = env.run(&["daemon", "stop", "--json"]);
    assert_eq!(out.code, 0, "{} / {}", out.stdout, out.stderr);
    env.daemon = None;
    let cat = wsl(&distro, &format!("cat '{linux}/c.txt'"));
    assert_eq!(String::from_utf8_lossy(&cat.stdout), "last");
    wsl(&distro, &format!("rm -rf '{linux}'"));
}
