//! `sparse-lab`: the experiment's command line. See the crate docs and
//! `docs/measurements/2026-12-14-sparse-transfer.md`.
//!
//! ```text
//! sparse-lab peer --temp-parent DIR [--no-sparse]         (started by the controller)
//! sparse-lab run  --peer LINUX_PATH [--distro Ubuntu] [--peer-temp /var/tmp] [options]
//! sparse-lab run  --local [options]
//! sparse-lab granularity [--temp-parent DIR]              (allocation unit probe)                        (peer as a child on this machine)
//! ```

use sparse_lab::{
    controller::{self, Direction, RunConfig, Spawn},
    engine::{MODES, Mode},
    fixture::{KINDS, Kind, MIB},
    peer::{self, PeerConfig},
};
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

const USAGE: &str = "usage:\n  sparse-lab peer --temp-parent DIR [--no-sparse]\n  sparse-lab run (--peer LINUX_PATH [--distro Ubuntu] [--peer-temp DIR] | --local)\n      [--runs 3] [--durability fast|durable|both] [--fixtures dense,sparse,allhole,islands]\n      [--variants dense,zeroskip,sparse] [--directions to-wsl,to-windows]\n      [--dense-mib 128] [--sparse-mib 512] [--allhole-mib 1024] [--islands-mib 256]\n      [--seed 1] [--peer-no-sparse] [--out results.md] [--csv raw.csv]";

fn main() -> ExitCode {
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn real_main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("peer") => run_peer(args.collect()),
        Some("run") => run(args.collect()),
        Some("granularity") => granularity(args.collect()),
        _ => Err(bad(USAGE)),
    }
}

fn run_peer(args: Vec<String>) -> io::Result<()> {
    let mut cfg = PeerConfig {
        temp_parent: std::env::temp_dir(),
        no_sparse: false,
    };
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--temp-parent" => cfg.temp_parent = it.next().ok_or_else(|| bad(USAGE))?.into(),
            "--no-sparse" => cfg.no_sparse = true,
            _ => return Err(bad(USAGE)),
        }
    }
    peer::run_peer(&cfg, io::stdin().lock(), io::stdout().lock())
}

/// `granularity [--temp-parent DIR]`: allocation per 4 KiB island, for spacings 8 KiB..1 MiB.
fn granularity(args: Vec<String>) -> io::Result<()> {
    let mut parent = std::env::temp_dir();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--temp-parent" => parent = it.next().ok_or_else(|| bad(USAGE))?.into(),
            _ => return Err(bad(USAGE)),
        }
    }
    for spacing in [8 << 10, 16 << 10, 32 << 10, 64 << 10, 128 << 10, 1 << 20] {
        let g = sparse_lab::probe::granularity(&parent, 4096, spacing)?;
        println!(
            "{}: {} islands of {} B every {} KiB -> allocated {} B ({} B per island), query reports {} extents / {} B",
            g.fs,
            g.islands,
            g.island_bytes,
            g.spacing >> 10,
            g.allocated,
            g.allocated / g.islands,
            g.reported_extents,
            g.reported_bytes
        );
    }
    Ok(())
}

fn list<T>(value: &str, parse: impl Fn(&str) -> Option<T>) -> io::Result<Vec<T>> {
    value
        .split(',')
        .map(|s| parse(s).ok_or_else(|| bad(format!("unknown value {s:?}"))))
        .collect()
}

fn run(args: Vec<String>) -> io::Result<()> {
    let mut peer_path = None;
    let mut distro = "Ubuntu".to_owned();
    let mut peer_temp = "/var/tmp".to_owned();
    let mut local = false;
    let mut runs = 3usize;
    let mut durability = "durable".to_owned();
    let mut fixtures: Vec<Kind> = KINDS.to_vec();
    let mut variants: Vec<Mode> = MODES.to_vec();
    let mut directions = vec![Direction::ToPeer, Direction::FromPeer];
    let mut sizes = [128u64, 512, 1024, 256]; // dense, sparse, allhole, islands (MiB)
    let mut seed = 1u64;
    let mut peer_no_sparse = false;
    let mut out = None;
    let mut csv = None;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        let mut value = || it.next().ok_or_else(|| bad(USAGE));
        match a.as_str() {
            "--peer" => peer_path = Some(value()?),
            "--distro" => distro = value()?,
            "--peer-temp" => peer_temp = value()?,
            "--local" => local = true,
            "--runs" => runs = value()?.parse().map_err(|_| bad("bad --runs"))?,
            "--durability" => durability = value()?,
            "--fixtures" => fixtures = list(&value()?, Kind::from_name)?,
            "--variants" => variants = list(&value()?, Mode::from_name)?,
            "--directions" => {
                directions = list(&value()?, |s| match s {
                    "to-wsl" => Some(Direction::ToPeer),
                    "to-windows" => Some(Direction::FromPeer),
                    _ => None,
                })?
            }
            "--dense-mib" => sizes[0] = value()?.parse().map_err(|_| bad("bad size"))?,
            "--sparse-mib" => sizes[1] = value()?.parse().map_err(|_| bad("bad size"))?,
            "--allhole-mib" => sizes[2] = value()?.parse().map_err(|_| bad("bad size"))?,
            "--islands-mib" => sizes[3] = value()?.parse().map_err(|_| bad("bad size"))?,
            "--seed" => seed = value()?.parse().map_err(|_| bad("bad --seed"))?,
            "--peer-no-sparse" => peer_no_sparse = true,
            "--out" => out = Some(PathBuf::from(value()?)),
            "--csv" => csv = Some(PathBuf::from(value()?)),
            _ => return Err(bad(USAGE)),
        }
    }
    let durabilities = match durability.as_str() {
        "fast" => vec![false],
        "durable" => vec![true],
        "both" => vec![false, true],
        _ => return Err(bad("--durability is fast, durable or both")),
    };
    // Bounded on purpose: refuse sizes that would make a run take hours or fill a disk.
    if runs == 0 || runs > 20 || sizes.iter().any(|&s| s == 0 || s > 8192) {
        return Err(bad("--runs must be 1..=20 and sizes 1..=8192 MiB"));
    }
    let local_parent = std::env::temp_dir();
    let spawn = if local {
        Spawn::Local {
            exe: std::env::current_exe()?,
            temp_parent: local_parent.clone(),
            no_sparse: peer_no_sparse,
        }
    } else {
        Spawn::Wsl {
            distro,
            peer: peer_path.ok_or_else(|| bad("--peer or --local is required"))?,
            temp_parent: peer_temp,
            no_sparse: peer_no_sparse,
        }
    };
    let len_of = |k: Kind| MIB * sizes[k.to_u8() as usize];
    let cfg = RunConfig {
        spawn,
        local_parent: local_parent.clone(),
        runs,
        fixtures: fixtures.iter().map(|&k| (k, len_of(k))).collect(),
        variants,
        directions,
        durabilities,
        seed,
        want_sparse: true,
    };
    let (cpu0, io0) = controller::canary(&local_parent)?;
    let mut log = |line: &str| {
        eprintln!("{line}");
        let _ = io::stderr().flush();
    };
    let result = controller::run_matrix(&cfg, &mut log)?;
    let (cpu1, io1) = controller::canary(&local_parent)?;
    let mut text = format!(
        "Local filesystem: {}; peer filesystem: {}; negotiated features: {:#x}\n\nCanary before / after: cpu {cpu0} / {cpu1} ms, io {io0} / {io1} ms\n",
        result.local_fs, result.peer_fs, result.features
    );
    text.push_str(&controller::render_markdown(&result.rows));
    print!("{text}");
    if let Some(path) = out {
        std::fs::write(path, &text)?;
    }
    if let Some(path) = csv {
        std::fs::write(path, controller::render_csv(&result.rows))?;
    }
    if result.rows.iter().any(|r| !r.verified) {
        return Err(io::Error::other("some transfers did not verify"));
    }
    Ok(())
}
