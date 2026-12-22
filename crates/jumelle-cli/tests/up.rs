//! `jumelle up`, `down` and `isolate`, as processes. Each test has its own profile,
//! LOCALAPPDATA and pipe name, so it never touches the user's sessions, stores, daemon or
//! logon entry (the entry's name follows the pipe name).

#![cfg(windows)]

use serde_json::Value;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

static NEXT: AtomicUsize = AtomicUsize::new(0);
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

struct Env {
    tmp: tempfile::TempDir,
    exe: PathBuf,
    endpoint: String,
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
    #[track_caller]
    fn expect(self, code: i32) -> Self {
        assert_eq!(self.code, code, "{} / {}", self.stdout, self.stderr);
        self
    }
}

impl Env {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("work").join("app")).unwrap();
        Self {
            exe: env!("CARGO_BIN_EXE_jumelle").into(),
            endpoint: format!(
                "uptest-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            ),
            tmp,
        }
    }

    fn app(&self) -> PathBuf {
        self.tmp.path().join("work").join("app")
    }

    fn sessions(&self) -> PathBuf {
        self.tmp
            .path()
            .join("appdata")
            .join("jumelle")
            .join("sessions")
    }

    fn run_in(&self, dir: &Path, args: &[&str]) -> Out {
        let out = Command::new(&self.exe)
            .args(args)
            .current_dir(dir)
            .env("LOCALAPPDATA", self.tmp.path().join("appdata"))
            .env("USERPROFILE", self.tmp.path().join("profile"))
            .env("JUMELLE_DAEMON_ENDPOINT", &self.endpoint)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        Out {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn run(&self, args: &[&str]) -> Out {
        self.run_in(&self.app(), args)
    }

    fn logon_entry(&self) -> Option<String> {
        let name = format!("Jumelle-{}", self.endpoint);
        let out = Command::new("reg.exe")
            .args(["query", RUN_KEY, "/v", &name])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.run(&["daemon", "stop"]);
        let _ = Command::new("reg.exe")
            .args(["delete", RUN_KEY, "/f", "/v"])
            .arg(format!("Jumelle-{}", self.endpoint))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// What `up` refuses before it needs WSL, leaving nothing behind.
#[test]
fn up_refuses_what_is_not_a_project_and_changes_nothing() {
    let env = Env::new();
    let profile = env.tmp.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let drive = env.tmp.path().ancestors().last().unwrap().to_owned();
    for (folder, why) in [
        (drive.as_path(), "whole drive"),
        (profile.as_path(), "user profile"),
        (env.tmp.path(), "user profile"),
        (Path::new(r"C:\Windows\System32"), "part of Windows"),
        (Path::new(r"\\wsl.localhost\Ubuntu\tmp"), "share"),
        (Path::new("missing"), "does not exist"),
    ] {
        let out = env.run(&["up", folder.to_str().unwrap()]).expect(2);
        assert!(
            out.stderr.contains(why),
            "{}: {}",
            folder.display(),
            out.stderr
        );
    }
    let out = env.run(&["up", "--wsl", "~"]).expect(2);
    assert!(out.stderr.contains("folder of its own"), "{}", out.stderr);
    let out = env.run(&["up", "--distro", "docker-desktop"]).expect(2);
    assert!(out.stderr.contains("Docker Desktop"), "{}", out.stderr);
    let out = env.run(&["down"]).expect(2);
    assert!(out.stderr.contains("no session syncs"), "{}", out.stderr);

    // Settings that came with a downloaded project: nothing is copied or started on its
    // word alone.
    let own = env.app().join("jumelle.toml");
    std::fs::write(
        &own,
        "windows = '.'\nlinux = '~/.ssh'\npeer = '~/app/run-me'\n",
    )
    .unwrap();
    for args in [&["up"][..], &["up", "--wsl", "~/.ssh"]] {
        let out = env.run(args).expect(2);
        assert!(
            out.stderr
                .contains("jumelle up --wsl '~/.ssh' --peer '~/app/run-me'"),
            "{}",
            out.stderr
        );
    }
    std::fs::remove_file(own).unwrap();
    assert!(!env.sessions().exists());
    assert_eq!(env.logon_entry(), None);
}

/// Runs `sh -c script` in the test distribution.
fn wsl(script: &str) -> String {
    let out = Command::new("wsl.exe")
        .args([
            "--distribution",
            &distro(),
            "--exec",
            "/bin/sh",
            "-c",
            script,
        ])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{script}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn distro() -> String {
    std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into())
}

/// Until `ready`, or a failure after 30 s.
#[track_caller]
fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !ready() {
        assert!(std::time::Instant::now() < deadline, "never: {what}");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// The whole life of a folder, from a release-like install (`jumelle.exe`,
/// `jumelle-background.exe` and the peer in one folder) and no setup at all.
#[test]
#[ignore = "requires WSL (JUMELLE_TEST_DISTRO, default Ubuntu) and a peer built with `cargo peer`"]
fn up_edits_down_against_real_wsl() {
    let mut env = Env::new();
    let bin = env.tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let built = env.exe.parent().unwrap().to_owned();
    for name in ["jumelle.exe", "jumelle-background.exe"] {
        std::fs::copy(built.join(name), bin.join(name)).unwrap();
    }
    let peer = built
        .with_file_name("x86_64-unknown-linux-musl")
        .join("release");
    std::fs::copy(peer.join("jumelle-peer"), bin.join("jumelle-peer")).expect("run `cargo peer`");
    env.exe = bin.join("jumelle.exe");

    let base = format!("/tmp/jumelle-up-{}", std::process::id());
    let (linux, peer) = (format!("{base}/app"), format!("{base}/bin/jumelle-peer"));
    let app = env.app();
    std::fs::create_dir_all(app.join(".git")).unwrap();
    std::fs::create_dir_all(app.join("node_modules")).unwrap();
    std::fs::create_dir_all(app.join("src")).unwrap();
    std::fs::write(app.join("src").join("main.rs"), "fn main() {}").unwrap();
    std::fs::write(app.join("node_modules").join("x.js"), "x").unwrap();
    std::fs::write(app.join("secret.key"), "k").unwrap();
    wsl(&format!(
        "mkdir -p '{linux}' && printf wsl > '{linux}/from-wsl.txt'"
    ));

    let distro = distro();
    // A file that is not a peer is not replaced by one.
    let other = format!("{base}/tool");
    wsl(&format!("printf mine > '{other}'"));
    let args = ["up", "--wsl", &linux, "--distro", &distro, "--peer", &other];
    let out = env.run(&args).expect(2);
    assert!(out.stderr.contains("not replaced"), "{}", out.stderr);
    assert_eq!(wsl(&format!("cat '{other}'")), "mine");
    assert!(!env.sessions().exists());

    let up = [
        "up", "--wsl", &linux, "--distro", &distro, "--peer", &peer, "--json",
    ];
    let mut first = up.to_vec();
    first.extend(["--ignore", "*.key"]);
    let v = env.run(&first).expect(0).json();
    assert_eq!(
        (v["name"].as_str(), v["state"].as_str()),
        (Some("app"), Some("synced"))
    );
    assert_eq!(
        (v["new"].as_bool(), v["autostart"].as_bool()),
        (Some(true), Some(true))
    );
    let config = env.sessions().join("app.toml");
    assert_eq!(Path::new(v["config"].as_str().unwrap()), config);
    let entry = env.logon_entry().expect("starts at logon");
    assert!(entry.contains("jumelle-background.exe\""), "{entry}");

    // Both ways, build outputs and ignored files excepted; nothing of Jumelle's in the
    // project.
    assert_eq!(std::fs::read(app.join("from-wsl.txt")).unwrap(), b"wsl");
    let there = wsl(&format!(
        "cd '{linux}' && find . -path ./.jumelle -prune -o -type f -print | sort"
    ));
    assert_eq!(there, "./from-wsl.txt\n./src/main.rs\n");
    assert!(!app.join(".jumelle").exists());
    assert!(
        env.tmp
            .path()
            .join("profile")
            .join(".jumelle-stores")
            .is_dir()
    );

    // In the background, without a command: an agent's edit, a deletion.
    wsl(&format!(
        "printf agent > '{linux}/src/main.rs'; rm '{linux}/from-wsl.txt'"
    ));
    until("the agent's edit and deletion on Windows", || {
        std::fs::read(app.join("src").join("main.rs")).is_ok_and(|b| b == b"agent")
            && !app.join("from-wsl.txt").exists()
    });

    // Both kept versions come back while the session runs, from the project's folder and
    // with nothing to name; what is restored reaches the other side by itself.
    let list = env.run(&["restore", "--list", "--json"]).expect(0).json();
    assert_eq!(list.as_array().map(Vec::len), Some(2), "{list}");
    let v = env.run(&["restore", "from-wsl.txt", "--json"]).expect(0);
    assert_eq!(v.json()["restored"].as_bool(), Some(true));
    let out = env.run(&["restore", "src/main.rs"]).expect(2);
    assert!(out.stderr.contains("--to NEW-PATH"), "{}", out.stderr);
    let args = ["restore", "src/main.rs", "--to", "src/old.rs"];
    let out = env.run_in(&app.join("src"), &args).expect(0);
    assert!(out.stdout.contains("running session"), "{}", out.stdout);
    let out = env
        .run_in(&app.join("src"), &["restore", "main.rs"])
        .expect(2);
    assert!(out.stderr.contains("Paths start from"), "{}", out.stderr);
    until("the restored files in WSL", || {
        let files = wsl(&format!(
            "cd '{linux}' && cat from-wsl.txt src/old.rs 2>&1; true"
        ));
        files == "wslfn main() {}"
    });
    assert_eq!(wsl(&format!("cat '{linux}/src/main.rs'")), "agent");
    // The other commands find the project's session the same way.
    env.run(&["status"]).expect(0);
    env.run(&["conflicts"]).expect(0);
    env.run(&["flush"]).expect(0);
    env.run(&["restore", "--list", "--session", "app"])
        .expect(0);
    std::fs::remove_file(app.join("from-wsl.txt")).unwrap();
    std::fs::remove_file(app.join("src").join("old.rs")).unwrap();
    until("the restored files gone again in WSL", || {
        let script = format!("cd '{linux}' && ls from-wsl.txt src/old.rs 2>/dev/null; true");
        wsl(&script).is_empty()
    });

    // A folder inside it is synced already; another command of the same folder says so.
    let out = env.run_in(&app.join("src"), &["up"]).expect(2);
    assert!(
        out.stderr.contains(&format!("{linux}/src")),
        "{}",
        out.stderr
    );
    let out = env.run(&["up", "--wsl", "~/elsewhere"]).expect(2);
    assert!(out.stderr.contains("app.toml"), "{}", out.stderr);

    // Another project cannot share its WSL folder, not even through a link.
    let second = env.tmp.path().join("work").join("second");
    std::fs::create_dir_all(&second).unwrap();
    wsl(&format!("ln -s '{linux}' '{base}/link'"));
    let through = format!("{base}/link/src");
    let args = [
        "up", "--wsl", &through, "--distro", &distro, "--peer", &peer,
    ];
    let out = env.run_in(&second, &args).expect(2);
    assert!(out.stderr.contains("overlaps"), "{}", out.stderr);

    // A project's own settings, once accepted, are followed as they were then.
    let own = second.join("jumelle.toml");
    let theirs = format!("{base}/second");
    let text = |linux: &str| {
        format!("windows = '.'\nlinux = '{linux}'\ndistro = '{distro}'\npeer = '{peer}'\n")
    };
    std::fs::write(&own, text(&theirs)).unwrap();
    let accept = [
        "up", "--wsl", &theirs, "--distro", &distro, "--peer", &peer, "--json",
    ];
    env.run_in(&second, &["up"]).expect(2);
    let v = env.run_in(&second, &accept).expect(0).json();
    let copy = env.sessions().join("second.toml");
    assert_eq!(Path::new(v["config"].as_str().unwrap()), copy);
    std::fs::write(&own, text("~/.ssh")).unwrap();
    let v = env.run_in(&second, &["up", "--json"]).expect(0).json();
    assert_eq!(v["linux"].as_str(), Some(theirs.as_str()));
    env.run_in(&second, &["down"]).expect(0);

    // Edited settings apply with a second `up`, which is otherwise a no-op.
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text.replace("\"two-way\"", "\"pull-only\"")).unwrap();
    let v = env.run(&up).expect(0).json();
    assert_eq!(
        (v["new"].as_bool(), v["name"].as_str()),
        (Some(false), Some("app"))
    );
    let v = env.run(&["mode", "app", "--json"]).expect(0).json();
    assert_eq!(v["mode"], "pull-only");
    std::fs::write(&config, &text).unwrap();
    env.run(&up).expect(0);

    // What Windows runs at logon starts the daemon again, and it takes the session back.
    env.run(&["daemon", "stop"]).expect(0);
    let status = Command::new(bin.join("jumelle-background.exe"))
        .env("LOCALAPPDATA", env.tmp.path().join("appdata"))
        .env("USERPROFILE", env.tmp.path().join("profile"))
        .env("JUMELLE_DAEMON_ENDPOINT", &env.endpoint)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::write(app.join("after-logon.txt"), "w").unwrap();
    until("a Windows file in WSL after the logon start", || {
        wsl(&format!(
            "cat '{linux}/after-logon.txt' 2>/dev/null || true"
        )) == "w"
    });

    // Down, from the folder: a last flush, then nothing runs and nothing is lost.
    std::fs::write(app.join("last.txt"), "last").unwrap();
    let v = env.run(&["down", "--json"]).expect(0).json();
    assert_eq!(v["daemon_stopped"], true);
    assert_eq!(wsl(&format!("cat '{linux}/last.txt'")), "last");
    assert_eq!(env.logon_entry(), None);
    env.run(&["daemon", "status"]).expect(1);
    assert!(config.is_file() && app.join("last.txt").is_file());

    // Up again: the same settings, and what happened meanwhile, deletions included.
    std::fs::remove_file(app.join("last.txt")).unwrap();
    let v = env.run(&up).expect(0).json();
    assert_eq!(v["new"], false);
    assert_eq!(wsl(&format!("ls '{linux}'")), "after-logon.txt\nsrc\n");
    env.run(&["down"]).expect(0);
    wsl(&format!("rm -rf '{base}'"));
}
