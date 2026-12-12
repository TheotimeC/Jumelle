//! The Linux side of Jumelle. Started by the controller through `wsl.exe`; not meant to
//! be run by hand except for `--version`.
use jumelle::{PROTOCOL_VERSION, Transport, VERSION, serve_peer};
use std::{path::Path, process::ExitCode};

const USAGE: &str = "usage: jumelle-peer stdio|tcp ROOT\n       jumelle-peer --version";

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let mode = args.first().and_then(|a| a.to_str());
    let transport = match (mode, args.len()) {
        (Some("--version" | "-V"), 1) => {
            println!("jumelle-peer {VERSION} (protocol {PROTOCOL_VERSION})");
            return ExitCode::SUCCESS;
        }
        (Some("stdio"), 2) => Transport::WslStdio,
        (Some("tcp"), 2) => Transport::LocalTcp,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match serve_peer(Path::new(&args[1]), transport) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("jumelle-peer: {e}");
            ExitCode::FAILURE
        }
    }
}
