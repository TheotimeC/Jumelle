//! `jumelle.toml` and command-line flags, merged into one configuration.

use clap::{Args, ValueEnum};
use jumelle::{Direction, Durability, FolderPair, SyncOptions, SyncReport, Transport};
use serde::Deserialize;
use std::{
    io,
    path::{Path, PathBuf},
    time::Duration,
};

pub const CONFIG_FILE: &str = "jumelle.toml";
pub const DEFAULT_PEER: &str = "~/.local/bin/jumelle-peer";

#[derive(Args, Clone, Default)]
pub struct SyncArgs {
    /// Windows folder (overrides `windows` in the config).
    pub windows: Option<PathBuf>,
    /// Linux folder: absolute or ~/... (overrides `linux`).
    pub linux: Option<String>,
    /// Config file (default: ./jumelle.toml if it exists).
    #[arg(short, long)]
    pub config: Option<PathBuf>,
    /// WSL distribution (default: the WSL default distribution).
    #[arg(short, long)]
    pub distro: Option<String>,
    /// Linux path of jumelle-peer [default: ~/.local/bin/jumelle-peer].
    #[arg(long)]
    pub peer: Option<String>,
    /// Transport between Windows and WSL.
    #[arg(long, value_enum)]
    pub transport: Option<TransportArg>,
    /// Copy only in one direction.
    #[arg(long, value_enum)]
    pub direction: Option<DirectionArg>,
    /// Exclude paths (gitignore syntax); repeatable. Added to the config's list.
    #[arg(short, long = "ignore", value_name = "PATTERN")]
    pub ignore: Vec<String>,
    /// Skip the flushes that make copies survive a power loss (much faster on Windows).
    #[arg(long)]
    pub fast: bool,
    /// Show what would be copied, copy nothing.
    #[arg(short = 'n', long)]
    pub dry_run: bool,
    /// Skip files larger than this (e.g. 500MiB, 2GiB).
    #[arg(long, value_parser = parse_size)]
    pub max_file_size: Option<u64>,
    /// Abort when a folder has more entries than this.
    #[arg(long)]
    pub max_entries: Option<usize>,
    /// Threads per side for hashing and writing.
    #[arg(long)]
    pub workers: Option<usize>,
    /// Print the report as JSON.
    #[arg(long)]
    pub json: bool,
    /// List every file and path.
    #[arg(short, long)]
    pub verbose: bool,
    /// Print nothing when everything is in sync.
    #[arg(short, long)]
    pub quiet: bool,
}

#[derive(Clone, Copy, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TransportArg {
    Stdio,
    Tcp,
}

#[derive(Clone, Copy, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DirectionArg {
    Both,
    ToWsl,
    ToWindows,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DurabilityArg {
    Durable,
    Fast,
}

/// The `jumelle.toml` file. Every key is optional.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Config {
    windows: Option<PathBuf>,
    linux: Option<String>,
    distro: Option<String>,
    peer: Option<String>,
    transport: Option<TransportArg>,
    direction: Option<DirectionArg>,
    durability: Option<DurabilityArg>,
    #[serde(default)]
    ignore: Vec<String>,
    /// File at the Windows root with more patterns; "" disables it.
    ignore_file: Option<String>,
    max_file_size: Option<String>,
    max_entries: Option<usize>,
    workers: Option<usize>,
    idle_timeout: Option<String>,
}

pub struct Resolved {
    pub pair: FolderPair,
    pub transport: Transport,
    pub options: SyncOptions,
    pub json: bool,
    pub verbose: bool,
    pub quiet: bool,
}

fn load(path: &Path) -> io::Result<Config> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| io::Error::new(e.kind(), format!("{}: {e}", path.display())))?;
    toml::from_str(&text).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {}", path.display(), e.to_string().trim()),
        )
    })
}

pub fn resolve(args: &SyncArgs) -> io::Result<Resolved> {
    let (config, base) = match &args.config {
        Some(path) => (load(path)?, path.parent().map(Path::to_path_buf)),
        None if Path::new(CONFIG_FILE).is_file() => (load(Path::new(CONFIG_FILE))?, None),
        None => (Config::default(), None),
    };
    let windows = match (&args.windows, &config.windows) {
        (Some(w), _) => w.clone(),
        // Relative paths in a config file are relative to that file.
        (None, Some(w)) => match &base {
            Some(dir) if w.is_relative() => dir.join(w),
            _ => w.clone(),
        },
        (None, None) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "no Windows folder: pass one (jumelle sync C:\\path ~/path) or run `jumelle init`",
            ));
        }
    };
    let linux = args.linux.clone().or(config.linux).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "no Linux folder: pass one (jumelle sync C:\\path ~/path) or set `linux` in jumelle.toml",
        )
    })?;
    let pair = FolderPair {
        windows_root: std::path::absolute(windows)?,
        distribution: args.distro.clone().or(config.distro).unwrap_or_default(),
        linux_root: linux,
        peer: args
            .peer
            .clone()
            .or(config.peer)
            .unwrap_or_else(|| DEFAULT_PEER.into()),
    };
    let transport = match args.transport.or(config.transport) {
        Some(TransportArg::Tcp) => Transport::LocalTcp,
        _ => Transport::WslStdio,
    };
    let mut options = SyncOptions::default()
        .ignore(config.ignore)
        .ignore(args.ignore.iter().cloned())
        .dry_run(args.dry_run);
    if let Some(file) = config.ignore_file {
        options = options.ignore_file((!file.is_empty()).then_some(file.as_str()));
    }
    if let Some(d) = args.direction.or(config.direction) {
        options = options.direction(match d {
            DirectionArg::Both => Direction::Both,
            DirectionArg::ToWsl => Direction::ToWsl,
            DirectionArg::ToWindows => Direction::ToWindows,
        });
    }
    let fast = args.fast || matches!(config.durability, Some(DurabilityArg::Fast));
    options = options.durability(if fast {
        Durability::Fast
    } else {
        Durability::Durable
    });
    let max_file_size = match (args.max_file_size, &config.max_file_size) {
        (Some(n), _) => Some(n),
        (None, Some(text)) => Some(parse_size(text).map_err(invalid)?),
        _ => None,
    };
    if let Some(n) = max_file_size {
        options = options.max_file_size(n);
    }
    if let Some(n) = args.max_entries.or(config.max_entries) {
        options = options.max_entries(n);
    }
    if let Some(n) = args.workers.or(config.workers) {
        options = options.workers(n);
    }
    if let Some(text) = &config.idle_timeout {
        let timeout = match text.as_str() {
            "none" | "never" => None,
            t => Some(parse_duration(t).map_err(invalid)?),
        };
        options = options.idle_timeout(timeout);
    }
    Ok(Resolved {
        pair,
        transport,
        options,
        json: args.json,
        verbose: args.verbose,
        quiet: args.quiet,
    })
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Parses `512`, `64KiB`, `500MB`, `2GiB`, `1.5G`.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let t = text.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (number, unit) = t.split_at(split);
    let value: f64 = number
        .parse()
        .map_err(|_| format!("invalid size {text:?} (examples: 500MiB, 2GiB)"))?;
    let scale: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "kib" => 1024.0,
        "m" | "mb" => 1e6,
        "mib" => 1024.0 * 1024.0,
        "g" | "gb" => 1e9,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" => 1e12,
        "tib" => 1024f64.powi(4),
        other => return Err(format!("unknown size unit {other:?} in {text:?}")),
    };
    Ok((value * scale) as u64)
}

/// Parses `250ms`, `2s`, `1m`, `1h`, or a bare number of seconds.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let t = text.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (number, unit) = t.split_at(split);
    let value: f64 = number
        .parse()
        .map_err(|_| format!("invalid duration {text:?} (examples: 500ms, 2s, 1m)"))?;
    let seconds = match unit.trim() {
        "ms" => value / 1000.0,
        "" | "s" => value,
        "m" | "min" => value * 60.0,
        "h" => value * 3600.0,
        other => return Err(format!("unknown duration unit {other:?} in {text:?}")),
    };
    Duration::try_from_secs_f64(seconds).map_err(|_| format!("duration out of range: {text:?}"))
}

/// A TOML basic string holding `text`.
fn toml_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn report_json(r: &SyncReport) -> String {
    let value = serde_json::json!({
        "converged": r.is_converged(),
        "dry_run": r.dry_run,
        "to_windows": r.to_windows,
        "to_wsl": r.to_wsl,
        "bytes_to_windows": r.bytes_to_windows,
        "bytes_to_wsl": r.bytes_to_wsl,
        "windows_files": r.windows_files,
        "wsl_files": r.wsl_files,
        "elapsed_ms": r.elapsed.as_millis() as u64,
        "copied": r.copied,
        "conflicts": r.conflicts,
        "skipped": r.skipped,
    });
    value.to_string()
}

const TEMPLATE: &str = r#"# Jumelle configuration. Every key is optional; command-line flags win.
# Docs: https://github.com/TheotimeC/Jumelle#configuration

windows = {windows}
linux = {linux}
# distro = "Ubuntu"                      # default: the WSL default distribution
# peer = "~/.local/bin/jumelle-peer"     # where `jumelle install-peer` puts it
# transport = "stdio"                    # or "tcp"
# direction = "both"                     # or "to-wsl", "to-windows"
# durability = "durable"                 # or "fast" (skips power-loss flushes)
# max-file-size = "2GiB"
# max-entries = 1000000
# workers = 8
# idle-timeout = "120s"                  # or "none"
# ignore-file = ".jumelleignore"         # more patterns, at the Windows root; "" disables

# Excluded from both sides (gitignore syntax).
ignore = [
    "node_modules/",
    "target/",
    "dist/",
    "build/",
    ".venv/",
    "__pycache__/",
    "*.tmp",
]
"#;

pub fn init(windows: Option<PathBuf>, linux: Option<String>, force: bool) -> io::Result<()> {
    let path = Path::new(CONFIG_FILE);
    if path.exists() && !force {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "jumelle.toml already exists (use --force to overwrite)",
        ));
    }
    let windows = std::path::absolute(windows.unwrap_or_else(|| PathBuf::from(".")))?;
    let name = windows
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project")
        .to_owned();
    let linux = linux.unwrap_or_else(|| format!("~/{name}"));
    let text = TEMPLATE
        .replace("{windows}", &toml_string(&windows.display().to_string()))
        .replace("{linux}", &toml_string(&linux));
    std::fs::write(path, text)?;
    println!("wrote {CONFIG_FILE}: {} <-> {linux}", windows.display());
    println!("next: `jumelle doctor` to check the setup, then `jumelle sync`");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_and_durations() {
        assert_eq!(parse_size("2GiB").unwrap(), 2 << 30);
        assert_eq!(parse_size("500MB").unwrap(), 500_000_000);
        assert_eq!(parse_size("1.5 KiB").unwrap(), 1536);
        assert_eq!(parse_size("42").unwrap(), 42);
        assert!(parse_size("12 parsecs").is_err());
        assert_eq!(parse_duration("250ms").unwrap(), Duration::from_millis(250));
        assert_eq!(parse_duration("2").unwrap(), Duration::from_secs(2));
        assert_eq!(parse_duration("1m").unwrap(), Duration::from_secs(60));
        assert!(parse_duration("soon").is_err());
        assert!(parse_duration("99999999999999999999999h").is_err());
    }

    #[test]
    fn template_is_valid_config() {
        let windows = r#"C:\work\it's "quoted"\app"#;
        let text = TEMPLATE
            .replace("{windows}", &toml_string(windows))
            .replace("{linux}", &toml_string("~/app"));
        let c: Config = toml::from_str(&text).unwrap();
        assert_eq!(c.windows.as_deref(), Some(Path::new(windows)));
        assert_eq!(c.linux.as_deref(), Some("~/app"));
        assert_eq!(c.ignore.len(), 7);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("windos = 'x'").is_err());
    }
}
