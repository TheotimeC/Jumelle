//! `store-dir` (ADR 0022) as the command line checks it, before anything connects: a
//! store the WSL side of this pair or of a registered one could write is refused. Each
//! test has its own LOCALAPPDATA (state, registry) and daemon pipe name, so no real
//! session or daemon is involved.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

struct Env {
    tmp: tempfile::TempDir,
}

impl Env {
    fn new() -> Self {
        Self {
            tmp: tempfile::tempdir().unwrap(),
        }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.tmp.path().join(rel)
    }

    /// Writes a config for the Windows folder `windows` (created) with `store-dir`.
    fn config(&self, name: &str, windows: &str, store: &str) -> PathBuf {
        std::fs::create_dir_all(self.path(windows)).unwrap();
        let file = self.path(&format!("{name}.toml"));
        let text = format!(
            "windows = {:?}\nlinux = \"~/{name}\"\nstore-dir = {:?}\n",
            self.path(windows).display().to_string(),
            store
        );
        std::fs::write(&file, text).unwrap();
        file
    }

    fn run(&self, args: &[&str]) -> (i32, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_jumelle"))
            .args(args)
            .current_dir(self.tmp.path())
            .env("LOCALAPPDATA", self.path("appdata"))
            .env("XDG_CACHE_HOME", self.path("appdata"))
            .env(
                "JUMELLE_DAEMON_ENDPOINT",
                format!("storedirtest-{}-{}", std::process::id(), args.len()),
            )
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.code().unwrap_or(-1), text)
    }
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn a_store_in_the_synced_folder_is_refused_before_anything_happens() {
    let e = Env::new();
    // Relative to the config file, like `windows`.
    let config = e.config("a", "docs", "docs/stores");
    let (code, text) = e.run(&["sync", "-c", s(&config)]);
    assert_eq!(code, 2, "{text}");
    assert!(
        text.contains("must be outside the Windows folder"),
        "{text}"
    );
    assert!(!e.path("docs/stores").exists());
    assert!(std::fs::read_dir(e.path("docs")).unwrap().next().is_none());
}

#[test]
fn a_store_in_a_registered_pair_s_folder_is_refused() {
    let e = Env::new();
    let b = e.config("b", "b-docs", s(&e.path("shared").join("b-stores")));
    let (code, text) = e.run(&["session", "add", "b", "-c", s(&b)]);
    assert_eq!(code, 0, "{text}");
    // a keeps its store in b's Windows folder, which b's WSL side can write.
    let a = e.config("a", "a-docs", s(&e.path("b-docs").join("a-stores")));
    let (code, text) = e.run(&["sync", "-c", s(&a)]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("session `b`"), "{text}");
    let (code, text) = e.run(&["session", "add", "a", "-c", s(&a)]);
    assert_ne!(code, 0, "{text}");
    assert!(text.contains("session `b`"), "{text}");
    // c's Windows folder would hold b's store: refused when adding c.
    let c = e.config("c", "shared", s(&e.path("c-stores")));
    let (code, text) = e.run(&["session", "add", "c", "-c", s(&c)]);
    assert_ne!(code, 0, "{text}");
    assert!(text.contains("store-dir of session `b`"), "{text}");
}

#[test]
fn a_damaged_registry_does_not_break_a_pair_without_store_dir() {
    let e = Env::new();
    std::fs::create_dir_all(e.path("appdata/jumelle")).unwrap();
    std::fs::write(e.path("appdata/jumelle/sessions.json"), "{ damaged").unwrap();
    std::fs::create_dir_all(e.path("plain")).unwrap();
    let plain = e.path("plain.toml");
    let text = format!(
        "windows = {:?}\nlinux = \"~/plain\"\n",
        e.path("plain").display().to_string()
    );
    std::fs::write(&plain, text).unwrap();
    let (code, text) = e.run(&["status", "-c", s(&plain)]);
    // It gets as far as the pair's own files (none yet: nothing ever ran).
    assert!(!text.contains("sessions.json"), "{text}");
    assert!(text.contains("no status file"), "{code}: {text}");
    // With store-dir, the comparison it needs cannot be made: refused.
    let stored = e.config("stored", "stored-docs", "stores");
    let (code, text) = e.run(&["status", "-c", s(&stored)]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("sessions.json"), "{text}");
}
