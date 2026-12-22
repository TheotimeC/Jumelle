#![cfg(windows)]
mod scenarios;
use jumelle::{FolderPair, Transport};
use std::{
    io::{self, Write},
    process::{Command, Stdio},
};

#[test]
#[ignore = "requires Ubuntu WSL and JUMELLE_TEST_PEER pointing to the built Linux binary"]
fn transports_share_a_pair_and_copy_bytes_both_ways() -> io::Result<()> {
    let distro = std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into());
    let run = |args: &[&str]| {
        let out = Command::new("wsl.exe")
            .args(["-d", &distro, "--exec"])
            .args(args)
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        Ok(out.stdout)
    };
    let tmp = run(&["mktemp", "-d", "/tmp/jumelle-test-XXXXXXXX"])?;
    let root = std::str::from_utf8(&tmp).map_err(io::Error::other)?.trim();
    let local = tempfile::tempdir()?;
    let pair = FolderPair {
        windows_root: local.path().into(),
        distribution: distro.clone(),
        linux_root: root.into(),
        peer: std::env::var("JUMELLE_TEST_PEER").map_err(io::Error::other)?,
    };
    let result = (|| -> io::Result<()> {
        for (i, t) in [Transport::WslStdio, Transport::LocalTcp]
            .into_iter()
            .enumerate()
        {
            let src = format!("Windows 文件 {i}.bin");
            let dst = format!("Linux fichier {i}.bin");
            let alpha: Vec<_> = (0..1_100_033).map(|n| (n % 239) as u8).collect();
            let beta: Vec<_> = alpha.iter().rev().copied().collect();
            std::fs::write(local.path().join(&src), &alpha)?;
            let mut writer = Command::new("wsl.exe")
                .args(["-d", &distro, "--exec", "tee", &format!("{root}/{dst}")])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?;
            writer.stdin.take().unwrap().write_all(&beta)?;
            assert!(writer.wait()?.success());
            let report = pair.sync(t)?;
            assert_eq!((report.to_windows, report.to_wsl), (1, 1));
            assert!(report.conflicts.is_empty());
            assert_eq!(std::fs::read(local.path().join(&dst))?, beta);
            assert_eq!(run(&["cat", &format!("{root}/{src}")])?, alpha);
            let unchanged = pair.sync(t)?;
            assert_eq!((unchanged.to_windows, unchanged.to_wsl), (0, 0));
        }
        let name = "Windows 文件 0.bin";
        std::fs::write(local.path().join(name), b"edited")?;
        assert_eq!(pair.sync(Transport::WslStdio)?.conflicts, [name]);
        assert_eq!(
            run(&["wc", "-c", &format!("{root}/{name}")])?
                .split(|b| *b == b' ')
                .next(),
            Some(&b"1100033"[..])
        );
        Ok(())
    })();
    // Only the four explicitly generated fixture names, and the peer's own metadata
    // folder, are eligible for cleanup.
    for i in 0..2 {
        run(&[
            "rm",
            "-f",
            "--",
            &format!("{root}/Windows 文件 {i}.bin"),
            &format!("{root}/Linux fichier {i}.bin"),
        ])?;
    }
    run(&["rm", "-rf", "--", &format!("{root}/.jumelle")])?;
    run(&["rmdir", root])?;
    result
}

#[test]
#[ignore = "requires Ubuntu WSL and JUMELLE_TEST_PEER pointing to the built Linux binary"]
fn watch_follows_changes_through_real_wsl_both_ways() -> io::Result<()> {
    use jumelle::{StopToken, SyncOptions, WatchEvent, WatchMode, WatchOptions, watch};
    use std::{
        sync::mpsc,
        time::{Duration, Instant},
    };
    let distro = std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into());
    let wsl = |script: &str| -> io::Result<String> {
        let out = Command::new("wsl.exe")
            .args(["-d", &distro, "--exec", "sh", "-c", script])
            .output()?;
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let root = wsl("mktemp -d /tmp/jumelle-watch-XXXXXXXX")?
        .trim()
        .to_owned();
    let local = tempfile::tempdir()?;
    let pair = FolderPair {
        windows_root: local.path().into(),
        distribution: distro.clone(),
        linux_root: root.clone(),
        peer: std::env::var("JUMELLE_TEST_PEER").map_err(io::Error::other)?,
    };
    let stop = StopToken::new();
    let (tx, modes) = mpsc::channel();
    let token = stop.clone();
    let worker = std::thread::spawn(move || {
        let mut options = WatchOptions::default();
        options.rescan = None;
        watch(
            || pair.connect(Transport::WslStdio, SyncOptions::default()),
            &options,
            &token,
            |event| {
                if let WatchEvent::Mode(mode) = event {
                    let _ = tx.send(mode.clone());
                }
            },
        )
    });
    let result = (|| -> io::Result<()> {
        assert_eq!(
            modes
                .recv_timeout(Duration::from_secs(30))
                .map_err(io::Error::other)?,
            WatchMode::Events
        );
        std::thread::sleep(Duration::from_secs(1));
        std::fs::create_dir_all(local.path().join("a/b"))?;
        std::fs::write(local.path().join("a/b/from-windows.txt"), b"w")?;
        let started = Instant::now();
        while wsl(&format!("cat {root}/a/b/from-windows.txt"))? != "w" {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "Windows -> WSL never arrived"
            );
        }
        wsl(&format!(
            "mkdir -p {root}/c && printf l > {root}/c/from-linux.txt"
        ))?;
        let started = Instant::now();
        while std::fs::read(local.path().join("c/from-linux.txt"))
            .ok()
            .as_deref()
            != Some(b"l")
        {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "WSL -> Windows never arrived"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    })();
    stop.stop();
    let ended = worker.join().unwrap();
    let _ = wsl(&format!("rm -rf {root}"));
    result?;
    ended
}

/// `[limits]` (ADR 0023) against a real peer: they reach it and it says so; a round paced
/// to many times the idle timeout never trips the watchdog; and a peer that never sees its
/// limits (as a 0.3 peer ignores them) gets the one-time warning, the copies still paced.
#[test]
#[ignore = "requires Ubuntu WSL and JUMELLE_TEST_PEER pointing to the built Linux binary"]
fn limits_reach_a_real_peer_and_an_older_one_is_named() -> io::Result<()> {
    use jumelle::{Limits, Priority, SyncOptions};
    use std::time::{Duration, Instant};
    let distro = std::env::var("JUMELLE_TEST_DISTRO").unwrap_or_else(|_| "Ubuntu".into());
    let wsl = |script: &str| -> io::Result<String> {
        let out = Command::new("wsl.exe")
            .args(["-d", &distro, "--exec", "sh", "-c", script])
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    };
    let peer = std::env::var("JUMELLE_TEST_PEER").map_err(io::Error::other)?;
    let root = wsl("mktemp -d /tmp/jumelle-limits-XXXXXXXX")?
        .trim()
        .to_owned();
    let old = format!("{root}-old-peer");
    let local = tempfile::tempdir()?;
    let result = (|| -> io::Result<()> {
        wsl(&format!(
            "printf '#!/bin/sh\\nunset JUMELLE_PEER_LIMITS\\nexec {peer} \"$@\"\\n' > {old} \
             && chmod 755 {old} && head -c 6291456 /dev/urandom > {root}/l.bin"
        ))?;
        let data: Vec<u8> = (0..6usize << 20).map(|n| (n * 31 % 251) as u8).collect();
        std::fs::write(local.path().join("w.bin"), &data)?;
        let options = SyncOptions::default()
            // The peer beats every 2 s: 3 s left too little for a starved WSL VM.
            .idle_timeout(Some(Duration::from_secs(6)))
            .limits(Limits {
                cpu: Some(0.5),
                max_rate: Some(1 << 20),
                priority: Priority::Low,
            });
        let pair = FolderPair {
            windows_root: local.path().into(),
            distribution: distro.clone(),
            linux_root: root.clone(),
            peer: peer.clone(),
        };
        let mut session = pair.connect(Transport::WslStdio, options.clone())?;
        let started = Instant::now();
        let report = session.sync()?;
        let took = started.elapsed();
        assert_eq!((report.to_windows, report.to_wsl), (1, 1), "{report}");
        // Windows hashes 6 MiB and copies 12 MiB at 1 MiB/s: about 17 s, idle timeout 6 s.
        assert!(took >= Duration::from_secs(12), "took {took:?}");
        assert_eq!(
            session.limits_warning(),
            None,
            "the peer said it applies them"
        );
        drop(session);
        assert_eq!(std::fs::read(local.path().join("w.bin"))?, data);
        let older = FolderPair {
            peer: old.clone(),
            ..pair
        };
        let mut session = older.connect(Transport::WslStdio, options)?;
        session.sync()?;
        let warning = session.limits_warning().expect("a warning");
        assert!(warning.contains("jumelle install-peer"), "{warning}");
        assert_eq!(session.limits_warning(), None, "once");
        Ok(())
    })();
    let _ = wsl(&format!("rm -rf -- {root} {old}"));
    result
}
