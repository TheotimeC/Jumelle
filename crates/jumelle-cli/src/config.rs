//! `jumelle.toml` and command-line flags, merged into one configuration.

use clap::{Args, ValueEnum};
use jumelle::{
    ConflictPolicy, Direction, Durability, FolderPair, Mode, SyncOptions, SyncReport, Transport,
    WatchOptions,
    status::{EventLogOptions, ReporterOptions},
};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    time::Duration,
};

pub const CONFIG_FILE: &str = "jumelle.toml";
pub const DEFAULT_PEER: &str = "~/.local/bin/jumelle-peer";

#[derive(Args, Clone, Default)]
pub struct SyncArgs {
    /// Windows folder (overrides `windows` in the config). With --wsl, defaults to the current directory.
    pub windows: Option<PathBuf>,
    /// Linux folder: absolute or ~/... (overrides `linux`).
    pub linux: Option<String>,
    /// WSL project folder, e.g. ~/app. Use instead of the Linux positional argument.
    #[arg(long, value_name = "PATH", conflicts_with = "linux")]
    pub wsl: Option<String>,
    /// Config file (default: ./jumelle.toml if it exists).
    #[arg(short, long)]
    pub config: Option<PathBuf>,
    /// A session registered with `jumelle session add`: its config file.
    #[arg(long, value_name = "NAME", conflicts_with = "config")]
    pub session: Option<String>,
    /// WSL distribution (default: the WSL default distribution).
    #[arg(short, long)]
    pub distro: Option<String>,
    /// Linux path of jumelle-peer [default: ~/.local/bin/jumelle-peer].
    #[arg(long)]
    pub peer: Option<String>,
    /// Transport between Windows and WSL.
    #[arg(long, value_enum)]
    pub transport: Option<TransportArg>,
    /// Apply changes in one direction only; the other side's changes wait.
    #[arg(long, value_enum, conflicts_with = "mode")]
    pub direction: Option<DirectionArg>,
    /// What rounds apply: two-way, push-only (WSL -> Windows only), pull-only
    /// (Windows -> WSL only) or paused; the rest is detected and queued [default:
    /// two-way, or `mode` in jumelle.toml].
    #[arg(long, value_enum)]
    pub mode: Option<ModeArg>,
    /// How a file changed differently on both sides is decided. The losing version is
    /// kept in the conflicts store of its side (`.jumelle/conflicts/`, or on Windows the
    /// `store-dir` store) [default: alpha-wins].
    #[arg(long, value_enum, value_name = "POLICY")]
    pub conflicts: Option<ConflictsArg>,
    /// Forget what both folders held at the last sync: copy what each side lacks, delete
    /// nothing, report different contents. Needed after a folder was replaced or
    /// re-created (tree identity error).
    #[arg(long)]
    pub reset_state: bool,
    /// Apply deletions and replacements of Windows files even past the mass-change limit
    /// (`mass-delete` in jumelle.toml), the held lot's included: for this sync, or the
    /// first full round of `run` and `watch` that completes, if it starts within 10 minutes
    /// of the command (later rounds hold them for `jumelle approve`). Refused by `repair`.
    #[arg(long)]
    pub allow_mass_delete: bool,
    /// Exclude paths (gitignore syntax); repeatable. Added to the config's list.
    #[arg(short, long = "ignore", value_name = "PATTERN")]
    pub ignore: Vec<String>,
    /// Skip the flushes that make copies survive a power loss (much faster on Windows).
    #[arg(long)]
    pub fast: bool,
    /// Show what would be copied, deleted and resolved; change nothing.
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
    /// Do not keep the Windows hash cache between runs: hash every Windows file again.
    #[arg(long)]
    pub no_hash_cache: bool,
    /// Also append notable events (rounds, conflicts, blocked paths...) to the pair's
    /// events.jsonl, next to its status.json (`[status] events` in jumelle.toml).
    #[arg(long)]
    pub events: bool,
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

/// `--mode` and `mode` in `jumelle.toml` (SPEC §4.1).
#[derive(Clone, Copy, PartialEq, Eq, Debug, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModeArg {
    /// Both directions.
    TwoWay,
    /// Only WSL -> Windows; Windows changes wait.
    PushOnly,
    /// Only Windows -> WSL; WSL changes wait.
    PullOnly,
    /// Nothing is applied; changes are detected and wait.
    Paused,
}

impl From<ModeArg> for Mode {
    fn from(m: ModeArg) -> Self {
        match m {
            ModeArg::TwoWay => Mode::TwoWay,
            ModeArg::PushOnly => Mode::PushOnly,
            ModeArg::PullOnly => Mode::PullOnly,
            ModeArg::Paused => Mode::Paused,
        }
    }
}

impl From<Mode> for ModeArg {
    fn from(m: Mode) -> Self {
        match m {
            Mode::TwoWay => ModeArg::TwoWay,
            Mode::PushOnly => ModeArg::PushOnly,
            Mode::PullOnly => ModeArg::PullOnly,
            Mode::Paused => ModeArg::Paused,
        }
    }
}

#[derive(Clone, Copy, ValueEnum, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ConflictsArg {
    /// Windows' version wins; the WSL version is kept in WSL's .jumelle/conflicts.
    AlphaWins,
    /// WSL's version wins; the Windows version is kept in Windows' .jumelle/conflicts (or
    /// its store-dir store).
    BetaWins,
    /// Change nothing; report the path until one side changes it.
    Freeze,
}

impl From<ConflictsArg> for ConflictPolicy {
    fn from(c: ConflictsArg) -> Self {
        match c {
            ConflictsArg::AlphaWins => ConflictPolicy::AlphaWins,
            ConflictsArg::BetaWins => ConflictPolicy::BetaWins,
            ConflictsArg::Freeze => ConflictPolicy::Freeze,
        }
    }
}

/// `conflicts` in `jumelle.toml`: a policy (`conflicts = "freeze"`, as in 0.3), or a
/// table with a default and ordered per-path rules (ADR 0017):
///
/// ```toml
/// [conflicts]
/// default = "alpha-wins"
/// rules = [{ pattern = "*.lock", policy = "freeze" }]
/// ```
#[derive(Default)]
struct ConflictsConfig {
    default: Option<ConflictsArg>,
    rules: Vec<ConflictRule>,
}

/// One rule: gitignore `pattern` (matched against the path from the root), `policy`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConflictRule {
    pattern: String,
    policy: ConflictsArg,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConflictsTable {
    default: Option<ConflictsArg>,
    #[serde(default)]
    rules: Vec<ConflictRule>,
}

impl<'de> Deserialize<'de> for ConflictsConfig {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Either;
        impl<'de> Visitor<'de> for Either {
            type Value = ConflictsConfig;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "a policy (\"alpha-wins\", \"beta-wins\" or \"freeze\") or a table with \
                     `default` and `rules`",
                )
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let policy = ConflictsArg::deserialize(de::value::StrDeserializer::<E>::new(v))?;
                Ok(ConflictsConfig {
                    default: Some(policy),
                    rules: Vec::new(),
                })
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                let t = ConflictsTable::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(ConflictsConfig {
                    default: t.default,
                    rules: t.rules,
                })
            }
        }
        d.deserialize_any(Either)
    }
}

/// The `mass-delete` table of `jumelle.toml`.
#[derive(Deserialize, Default, Clone, Copy)]
#[serde(deny_unknown_fields)]
struct MassDeleteConfig {
    count: Option<usize>,
    fraction: Option<f64>,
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
    /// `two-way` (default), `push-only`, `pull-only`, `paused`; replaces `direction`.
    mode: Option<ModeArg>,
    #[serde(default)]
    conflicts: ConflictsConfig,
    mass_delete: Option<MassDeleteConfig>,
    durability: Option<DurabilityArg>,
    #[serde(default)]
    ignore: Vec<String>,
    /// File at the Windows root with more patterns; "" disables it.
    ignore_file: Option<String>,
    max_file_size: Option<String>,
    max_entries: Option<usize>,
    workers: Option<usize>,
    idle_timeout: Option<String>,
    /// Keep the Windows hash cache between runs (default true).
    hash_cache: Option<bool>,
    /// Where the Windows side keeps its `.jumelle` content instead of the Windows folder
    /// (ADR 0022): `~` is the user profile, a relative path is relative to this file.
    store_dir: Option<String>,
    /// The same for the WSL side (ADR 0027): a Linux path, absolute or `~/...`.
    wsl_store_dir: Option<String>,
    #[serde(default)]
    watch: WatchConfig,
    #[serde(default)]
    status: StatusConfig,
    #[serde(default)]
    limits: LimitsConfig,
}

/// The `[limits]` table of `jumelle.toml` (ADR 0023): what Jumelle may use on each side.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct LimitsConfig {
    /// Share of all logical processors, `"25%"` (1% to 100%).
    cpu: Option<String>,
    /// Content bytes per second, `"50MiB/s"` (at least 1MiB/s).
    max_rate: Option<String>,
    /// `"normal"` (default) or `"low"`.
    priority: Option<PriorityArg>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum PriorityArg {
    Normal,
    Low,
}

impl LimitsConfig {
    fn resolve(&self) -> io::Result<jumelle::Limits> {
        let limits = jumelle::Limits {
            cpu: self
                .cpu
                .as_deref()
                .map(parse_percent)
                .transpose()
                .map_err(invalid)?,
            max_rate: self
                .max_rate
                .as_deref()
                .map(parse_rate)
                .transpose()
                .map_err(invalid)?,
            priority: match self.priority {
                Some(PriorityArg::Low) => jumelle::Priority::Low,
                Some(PriorityArg::Normal) | None => jumelle::Priority::Normal,
            },
        };
        limits.validate().map_err(invalid)?;
        Ok(limits)
    }
}

/// `"25%"` as 0.25. Only a percentage is accepted, so that `cpu = "2"` (cores? percent?)
/// is not guessed.
pub fn parse_percent(text: &str) -> Result<f64, String> {
    let bad = || format!("limits.cpu must be a percentage such as \"25%\", not {text:?}");
    let number = text.trim().strip_suffix('%').ok_or_else(bad)?;
    let value: f64 = number.trim().parse().map_err(|_| bad())?;
    if !(1.0..=100.0).contains(&value) {
        return Err(format!(
            "limits.cpu must be between 1% and 100%, not {text:?}"
        ));
    }
    Ok(value / 100.0)
}

/// `"50MiB/s"` (also `"50MiB"`, per second implied) as bytes per second.
pub fn parse_rate(text: &str) -> Result<u64, String> {
    let t = text.trim();
    let size = t.strip_suffix("/s").unwrap_or(t);
    let bytes =
        parse_size(size).map_err(|e| format!("limits.max-rate: {e} (example: \"50MiB/s\")"))?;
    if bytes < jumelle::MIN_RATE {
        return Err(format!(
            "limits.max-rate must be at least 1MiB/s, not {text:?}"
        ));
    }
    Ok(bytes)
}

/// The `[status]` table of `jumelle.toml` (ADR 0018).
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct StatusConfig {
    /// Write events.jsonl (default false).
    events: Option<bool>,
    /// Rotate events.jsonl above this size (default 8MiB).
    events_max_size: Option<String>,
    /// Rotated events files kept (default 3).
    events_keep: Option<usize>,
    /// Longest time between two writes of status.json (default and maximum 5s).
    heartbeat: Option<String>,
}

/// The `[watch]` table of `jumelle.toml`.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct WatchConfig {
    /// Use change notifications (default true).
    events: Option<bool>,
    /// Sync a few finished changes at once, without waiting for `debounce` (default true).
    instant: Option<bool>,
    debounce: Option<String>,
    max_delay: Option<String>,
    rescan: Option<String>,
    interval: Option<String>,
}

pub struct Resolved {
    pub pair: FolderPair,
    /// The mode of the rounds (also in `options` as their direction).
    pub mode: Mode,
    /// The config file used, absolute, if any.
    pub config_path: Option<PathBuf>,
    pub transport: Transport,
    pub options: SyncOptions,
    /// Watch settings from the config file; flags of `jumelle watch` come on top.
    pub watch: WatchOptions,
    /// Where the agreed state, `status.json` and `events.jsonl` of the pair are kept.
    pub state_dir: Option<PathBuf>,
    /// `store-dir`, resolved and checked: the Windows store outside the folder (ADR 0022).
    pub store_dir: Option<PathBuf>,
    /// `wsl-store-dir`, as written (ADR 0027).
    pub wsl_store_dir: Option<String>,
    /// How `status.json` and `events.jsonl` are written.
    pub status: ReporterOptions,
    /// Nothing is changed, so nothing is reported in status.json either.
    pub dry_run: bool,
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

/// Whether `value`, between single quotes, is one plain argument in a command shown for
/// the user to paste, in PowerShell and in cmd: a quote or an `&` from a downloaded
/// project would end the argument and start a command of its own.
pub(crate) fn pasteable(value: &str) -> bool {
    value
        .chars()
        .all(|c| c.is_alphanumeric() || " ._-/~+@".contains(c))
}

/// What `jumelle up` takes over from a project's own config: how to sync, not where, with
/// what, or with which safety nets. Not `store-dir` (where replaced files are written) nor
/// `mass-delete` (the guard), nor `wsl-store-dir`, nor a key added later, until it is listed here.
const TAKEN_OVER: [&str; 15] = [
    "ignore",
    "ignore-file",
    "mode",
    "direction",
    "conflicts",
    "durability",
    "transport",
    "hash-cache",
    "workers",
    "max-file-size",
    "max-entries",
    "idle-timeout",
    "watch",
    "status",
    "limits",
];

/// The text of a config for `pair` with the harmless settings of the one at `path`, and
/// the names of those left out.
pub(crate) fn text_for_copy(
    path: &Path,
    pair: &FolderPair,
    store: Option<&str>,
    wsl_store: Option<&str>,
) -> io::Result<(String, Vec<String>)> {
    let text = std::fs::read_to_string(path)?;
    let mut table: toml::Table =
        toml::from_str(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let pair_keys = [
        ("windows", pair.windows_root.display().to_string()),
        ("linux", pair.linux_root.clone()),
        ("distro", pair.distribution.clone()),
        ("peer", pair.peer.clone()),
    ];
    let mut left_out = Vec::new();
    table.retain(|key, _| {
        let keep = TAKEN_OVER.contains(&key);
        if !keep && pair_keys.iter().all(|(k, _)| *k != key) {
            left_out.push(key.to_owned());
        }
        keep
    });
    let store = store.map(|s| ("store-dir", s.to_owned()));
    let wsl_store = wsl_store.map(|s| ("wsl-store-dir", s.to_owned()));
    for (key, value) in pair_keys.into_iter().chain(store).chain(wsl_store) {
        if !value.is_empty() {
            table.insert(key.into(), value.into());
        }
    }
    let text = toml::to_string(&table).map_err(io::Error::other)?;
    Ok((text, left_out))
}

pub fn resolve(args: &SyncArgs) -> io::Result<Resolved> {
    resolve_with(args, true)
}

/// [`resolve`] without comparing `store-dir` with the registered sessions (used while
/// listing them, see [`crate::registry::placed`]).
pub(crate) fn resolve_unregistered(args: &SyncArgs) -> io::Result<Resolved> {
    resolve_with(args, false)
}

fn resolve_with(args: &SyncArgs, check_registry: bool) -> io::Result<Resolved> {
    let registered = match &args.session {
        Some(name) => {
            let registry = crate::registry::Registry::load_default()?;
            let config = registry.config_of(name)?;
            // Nowhere the WSL side could have rewritten it.
            crate::registry::check_placement(
                name,
                &config,
                None,
                &crate::registry::placed(&registry, name),
            )?;
            Some(config)
        }
        None => None,
    };
    let given = args.config.clone().or(registered);
    let (config, base, config_path) = match &given {
        Some(path) => (
            load(path)?,
            path.parent().map(Path::to_path_buf),
            Some(std::path::absolute(path)?),
        ),
        None if Path::new(CONFIG_FILE).is_file() => (
            load(Path::new(CONFIG_FILE))?,
            None,
            Some(std::path::absolute(CONFIG_FILE)?),
        ),
        None => (Config::default(), None, None),
    };
    if config.mode.is_some() && config.direction.is_some() {
        return Err(invalid(
            "set either mode or direction in jumelle.toml, not both (mode replaces direction)"
                .into(),
        ));
    }
    let linux = args
        .wsl
        .clone()
        .or_else(|| args.linux.clone())
        .or(config.linux)
        .ok_or_else(|| {
            invalid(
                "specify the WSL project folder with --wsl '~/app' or set linux in jumelle.toml"
                    .into(),
            )
        })?;
    let windows = match (&args.windows, &config.windows) {
        (Some(w), _) => w.clone(),
        // Relative paths in a config file are relative to that file.
        (None, Some(w)) => match &base {
            Some(dir) if w.is_relative() => dir.join(w),
            _ => w.clone(),
        },
        (None, None) if args.wsl.is_some() => std::env::current_dir()?,
        (None, None) => {
            return Err(invalid(
                "specify the Windows folder, set windows in jumelle.toml, or use --wsl '~/app' from the Windows project folder".into(),
            ));
        }
    };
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
    // The WSL side is untrusted: a `jumelle.toml` it writes must never reach Windows, where
    // the next run could read it (it chooses the program started in WSL).
    let mut options = SyncOptions::default()
        .ignore(config.ignore)
        .ignore(args.ignore.iter().cloned())
        .protect([CONFIG_FILE])
        .dry_run(args.dry_run);
    if let Some(path) = &given
        && let Some(inside) = inside_folder(&std::path::absolute(path)?, &pair.windows_root)
    {
        options = options.protect_path(&inside);
    }
    if let Some(file) = config.ignore_file {
        options = options.ignore_file((!file.is_empty()).then_some(file.as_str()));
    }
    // A flag wins over the file; `mode` and `direction` name the same thing.
    let direction = |d: DirectionArg| match d {
        DirectionArg::Both => Direction::Both,
        DirectionArg::ToWsl => Direction::ToWsl,
        DirectionArg::ToWindows => Direction::ToWindows,
    };
    let mode = match (args.mode, args.direction) {
        (Some(m), _) => Mode::from(m),
        (None, Some(d)) => Mode::of(direction(d)),
        (None, None) => match (config.mode, config.direction) {
            (Some(m), _) => Mode::from(m),
            (None, Some(d)) => Mode::of(direction(d)),
            (None, None) => Mode::TwoWay,
        },
    };
    options = options.direction(mode.direction());
    // `--conflicts` replaces the default only: the per-path rules still come first.
    let default = args.conflicts.or(config.conflicts.default);
    options = options.conflicts(default.map_or(ConflictPolicy::AlphaWins, ConflictPolicy::from));
    for rule in config.conflicts.rules {
        options = options.conflict_rule(&rule.pattern, rule.policy.into());
    }
    let mass = config.mass_delete.unwrap_or_default();
    let fraction = mass.fraction.unwrap_or(0.2);
    if !(0.0..=1.0).contains(&fraction) {
        return Err(invalid(format!(
            "mass-delete.fraction must be between 0 and 1, not {fraction}"
        )));
    }
    // While listing the registered sessions (`check_registry` false), a store that fails
    // its checks still counts where it is: the comparison must not lose it.
    let store_dir = match &config.store_dir {
        Some(text) => {
            let store = store_dir(text, base.as_deref(), home_dir().as_deref())?;
            if check_registry {
                check_store_dir(&store, &pair.windows_root)?;
            }
            Some(store)
        }
        None => None,
    };
    // Compared with the registered sessions: this pair's store apart from their folders,
    // their stores apart from this pair's folder. (A registered pair run through its
    // config file meets its own entry, which `check_store_dir` already passed.) Pairs that
    // are not registered are never compared: nothing lists them.
    if check_registry {
        let except = args.session.as_deref().unwrap_or("");
        match &store_dir {
            Some(store) => {
                let others = crate::registry::placed(&registry_for_stores()?, except);
                crate::registry::check_stores(
                    except,
                    Some(store),
                    Some(&pair.windows_root),
                    &others,
                )?;
            }
            // Without `store-dir`, resolving works as it did before the option: a registry
            // that cannot be read changes nothing. Read only to keep this pair's folder
            // apart from another pair's store, which its WSL side could otherwise write.
            None => {
                if let Ok(registry) = registry_for_stores() {
                    let others = crate::registry::placed(&registry, except);
                    if others.iter().any(|o| o.store_dir.is_some()) {
                        crate::registry::check_stores(
                            except,
                            None,
                            Some(&pair.windows_root),
                            &others,
                        )?;
                    }
                }
            }
        }
    }
    options = options.windows_store(store_dir.clone());
    if let Some(dir) = &config.wsl_store_dir {
        // Checked here for its form; the peer checks where it is.
        pair.wsl_store_folder(dir)?;
    }
    options = options.wsl_store(config.wsl_store_dir.clone());
    let state_dir = local_dir("state");
    options = options
        .mass_delete(mass.count.unwrap_or(1000), fraction)
        .allow_mass_delete(args.allow_mass_delete)
        .reset_state(args.reset_state)
        .state_dir(state_dir.clone());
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
    let limits = config.limits.resolve()?;
    if !limits.is_unlimited() {
        options = options.limits(limits);
    }
    if !args.no_hash_cache && config.hash_cache != Some(false) {
        options = options.hash_cache_dir(local_dir("hash-cache"));
    }
    if let Some(text) = &config.idle_timeout {
        let timeout = match text.as_str() {
            "none" | "never" => None,
            t => Some(parse_duration(t).map_err(invalid)?),
        };
        options = options.idle_timeout(timeout);
    }
    let mut watch = WatchOptions::default();
    let w = &config.watch;
    let time = |text: &Option<String>| -> io::Result<Option<Duration>> {
        text.as_deref()
            .map(|t| parse_duration(t).map_err(invalid))
            .transpose()
    };
    if let Some(events) = w.events {
        watch.events = events;
    }
    if let Some(instant) = w.instant {
        watch.instant = instant;
    }
    if let Some(d) = time(&w.debounce)? {
        watch.debounce = d;
    }
    if let Some(d) = time(&w.max_delay)? {
        watch.max_delay = d;
    }
    if let Some(d) = time(&w.interval)? {
        watch.poll_interval = d;
    }
    if let Some(text) = &w.rescan {
        watch.rescan = parse_rescan(text).map_err(invalid)?;
    }
    let status = status_options(&config.status, args.events)?;
    Ok(Resolved {
        pair,
        mode,
        config_path,
        transport,
        options,
        watch,
        state_dir,
        store_dir,
        wsl_store_dir: config.wsl_store_dir,
        status,
        dry_run: args.dry_run,
        json: args.json,
        verbose: args.verbose,
        quiet: args.quiet,
    })
}

/// The `[status]` table and `--events`, checked.
fn status_options(c: &StatusConfig, events_flag: bool) -> io::Result<ReporterOptions> {
    let mut options = ReporterOptions::default();
    if let Some(text) = &c.heartbeat {
        let d = parse_duration(text).map_err(invalid)?;
        if !(Duration::from_millis(100)..=jumelle::status::DEFAULT_HEARTBEAT).contains(&d) {
            return Err(invalid(format!(
                "status.heartbeat must be between 100ms and 5s, not {text:?}"
            )));
        }
        options = options.heartbeat(d);
    }
    if events_flag || c.events == Some(true) {
        let max = match &c.events_max_size {
            Some(text) => parse_size(text).map_err(invalid)?,
            None => EventLogOptions::default().max_bytes,
        };
        let keep = c.events_keep.unwrap_or(EventLogOptions::default().keep);
        if keep > 100 {
            return Err(invalid(format!(
                "status.events-keep must be at most 100, not {keep}"
            )));
        }
        options = options.events(Some(EventLogOptions::new(max, keep)));
    }
    Ok(options)
}

/// A folder of Jumelle's own: `%LOCALAPPDATA%\jumelle\<name>` on Windows (`hash-cache`,
/// `state`), the XDG cache folder elsewhere. Never inside a synced folder.
pub fn local_dir(name: &str) -> Option<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("jumelle").join(name))
}

/// The registry [`resolve`] compares `store-dir` with: the user's (none without a folder
/// for Jumelle's files). In unit tests, the file [`TEST_REGISTRY`] names, or an empty
/// registry: no test reads the developer's %LOCALAPPDATA%.
fn registry_for_stores() -> Result<crate::registry::Registry, crate::registry::RegistryError> {
    #[cfg(not(test))]
    let loaded = crate::registry::Registry::load_default();
    #[cfg(test)]
    let loaded = TEST_REGISTRY.with(|file| match &*file.borrow() {
        Some(file) => crate::registry::Registry::load(file),
        None => Ok(crate::registry::Registry::default()),
    });
    match loaded {
        Err(crate::registry::RegistryError::NoFolder) => Ok(crate::registry::Registry::default()),
        other => other,
    }
}

#[cfg(test)]
thread_local! {
    /// The registry [`registry_for_stores`] reads in this test thread.
    pub(crate) static TEST_REGISTRY: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// The user profile, for a leading `~` in `store-dir`.
pub(crate) fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// The `store-dir` of a config file whose folder is `base`: a leading `~` (alone, or
/// followed by `/` or `\`) is the user profile `home`, a relative path is relative to
/// `base` (the current folder without a config file), as for the other path keys.
pub(crate) fn store_dir(
    text: &str,
    base: Option<&Path>,
    home: Option<&Path>,
) -> io::Result<PathBuf> {
    if text.trim().is_empty() {
        return Err(invalid("store-dir must not be empty".into()));
    }
    let path = match text.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => {
            let home = home.ok_or_else(|| {
                invalid("store-dir starts with ~ but the user profile folder is unknown".into())
            })?;
            home.join(rest.trim_start_matches(['/', '\\']))
        }
        _ => match base {
            Some(dir) if Path::new(text).is_relative() => dir.join(text),
            _ => PathBuf::from(text),
        },
    };
    std::path::absolute(path)
}

/// Refuses a `store-dir` the WSL side could reach or that cannot hold the Windows store:
/// on a network share or a device path, inside the Windows folder, the folder itself, or
/// a folder that contains it (compared on the real folders, see [`inside_folder`]). The
/// library checks the volume, the links and the file system on opened handles.
pub(crate) fn check_store_dir(store: &Path, windows_root: &Path) -> io::Result<()> {
    let shown = |p: &Path| jumelle::printable(&p.display().to_string()).into_owned();
    if crate::registry::on_share(store) {
        return Err(invalid(format!(
            "store-dir {} is on a network share or a device path: use a folder on the drive \
             of the Windows folder (for example ~/.jumelle-stores)",
            shown(store)
        )));
    }
    if same_or_inside(store, windows_root) || inside_folder(windows_root, store).is_some() {
        return Err(invalid(format!(
            "store-dir {} must be outside the Windows folder {} and must not contain it",
            shown(store),
            shown(windows_root)
        )));
    }
    Ok(())
}

/// True if `path` is the folder `root` or inside it, comparing the real folders (see
/// [`inside_folder`]) and, for equality, letter case and `\\?\` aside.
pub(crate) fn same_or_inside(path: &Path, root: &Path) -> bool {
    let equal = |a: &Path, b: &Path| a.as_os_str().eq_ignore_ascii_case(b.as_os_str());
    canonical(path)
        .zip(canonical(root))
        .is_some_and(|(a, b)| equal(&a, &b))
        || equal(&without_verbatim(path), &without_verbatim(root))
        || inside_folder(path, root).is_some()
}

/// `path` relative to `root`, `/`-separated, if it is inside it. Components are compared
/// case-insensitively, as Windows does.
pub(crate) fn relative_to(path: &Path, root: &Path) -> Option<String> {
    let mut rest = path.components();
    for want in root.components() {
        let got = rest.next()?;
        let upper = |c: std::path::Component<'_>| c.as_os_str().to_string_lossy().to_uppercase();
        if upper(got) != upper(want) {
            return None;
        }
    }
    let parts: Vec<String> = rest
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// `path` relative to `root`, `/`-separated, if it is inside it, comparing the real
/// folders: both are canonicalized (junctions, symbolic links, `subst` drives and 8.3
/// names resolved; a path that does not exist yet through its nearest existing
/// ancestor), the `\\?\` prefix removed, then compared as [`relative_to`] does. When
/// canonicalizing fails or finds the path outside, the text comparison (`\\?\` removed
/// too) still counts: a path is inside if either way says so, the real folders first.
pub(crate) fn inside_folder(path: &Path, root: &Path) -> Option<String> {
    let real = match (canonical(path), canonical(root)) {
        (Some(path), Some(root)) => relative_to(&path, &root),
        _ => None,
    };
    real.or_else(|| relative_to(&without_verbatim(path), &without_verbatim(root)))
}

/// The canonical form of `path`, `\\?\` removed. For a path that does not exist (yet),
/// its nearest existing ancestor canonicalized, with the rest appended.
pub(crate) fn canonical(path: &Path) -> Option<PathBuf> {
    let path = std::path::absolute(path).ok()?;
    let mut missing = Vec::new();
    let mut at = path.as_path();
    loop {
        if let Ok(real) = std::fs::canonicalize(at) {
            let mut real = without_verbatim(&real);
            real.extend(missing.iter().rev());
            return Some(real);
        }
        missing.push(at.file_name()?.to_owned());
        at = at.parent()?;
    }
}

/// `\\?\C:\x` as `C:\x` and `\\?\UNC\server\share\x` as `\\server\share\x`, so verbatim
/// and ordinary spellings of a path compare equal. Other paths are returned as they are.
fn without_verbatim(path: &Path) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(rest) if rest.as_bytes().get(1) == Some(&b':') => PathBuf::from(rest),
        _ => path.to_path_buf(),
    }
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

/// `5m`, or `never`/`none`/`0` for no periodic rescan.
pub fn parse_rescan(text: &str) -> Result<Option<Duration>, String> {
    if matches!(text.trim(), "never" | "none") {
        return Ok(None);
    }
    let d = parse_duration(text)?;
    Ok((!d.is_zero()).then_some(d))
}

/// A TOML basic string holding `text`.
pub(crate) fn toml_string(text: &str) -> String {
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
    jumelle::status::to_safe_json_line(&report_value(r))
}

/// The report as `--json` prints it (and as the daemon's replies carry it).
pub fn report_value(r: &SyncReport) -> serde_json::Value {
    serde_json::json!({
        "converged": r.is_converged(),
        "dry_run": r.dry_run,
        "to_windows": r.to_windows,
        "to_wsl": r.to_wsl,
        "bytes_to_windows": r.bytes_to_windows,
        "bytes_to_wsl": r.bytes_to_wsl,
        "windows_files": r.windows_files,
        "wsl_files": r.wsl_files,
        "targeted": r.targeted,
        "elapsed_ms": r.elapsed.as_millis() as u64,
        "copied": r.copied,
        "deleted_windows": r.deleted_windows,
        "deleted_wsl": r.deleted_wsl,
        "deleted": r.deleted,
        "resolved": r.resolved,
        "moved_windows": r.moved_windows,
        "moved_wsl": r.moved_wsl,
        "moved": r.moved,
        "conflicts": r.conflicts,
        "skipped": r.skipped,
        "held_lot": r.held_lot,
        "lot": r.lot,
        "queued": r.queued,
    })
}

/// A report back from [`report_value`]'s form (a daemon reply). Unknown fields are
/// ignored; a missing list is empty.
pub fn report_from_value(v: &serde_json::Value) -> io::Result<SyncReport> {
    fn get<T: serde::de::DeserializeOwned + Default>(v: &serde_json::Value, key: &str) -> T {
        v.get(key)
            .and_then(|x| serde_json::from_value(x.clone()).ok())
            .unwrap_or_default()
    }
    if !v.is_object() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the daemon's reply has no report",
        ));
    }
    let mut r = SyncReport::default();
    r.dry_run = get(v, "dry_run");
    r.to_windows = get(v, "to_windows");
    r.to_wsl = get(v, "to_wsl");
    r.bytes_to_windows = get(v, "bytes_to_windows");
    r.bytes_to_wsl = get(v, "bytes_to_wsl");
    r.windows_files = get(v, "windows_files");
    r.wsl_files = get(v, "wsl_files");
    r.targeted = get(v, "targeted");
    r.elapsed = Duration::from_millis(get(v, "elapsed_ms"));
    r.copied = get(v, "copied");
    r.deleted_windows = get(v, "deleted_windows");
    r.deleted_wsl = get(v, "deleted_wsl");
    r.deleted = get(v, "deleted");
    r.resolved = get(v, "resolved");
    r.moved_windows = get(v, "moved_windows");
    r.moved_wsl = get(v, "moved_wsl");
    r.moved = get(v, "moved");
    r.conflicts = get(v, "conflicts");
    r.skipped = get(v, "skipped");
    r.held_lot = get(v, "held_lot");
    r.lot = get(v, "lot");
    r.queued = get(v, "queued");
    Ok(r)
}

const TEMPLATE: &str = r#"# Jumelle configuration. Every key is optional; command-line flags win.
# Docs: https://github.com/TheotimeC/Jumelle#configuration

windows = {windows}
linux = {linux}
# distro = "Ubuntu"                      # default: the WSL default distribution
# peer = "~/.local/bin/jumelle-peer"     # where `jumelle install-peer` puts it
# transport = "stdio"                    # or "tcp"
# mode = "two-way"                       # or "push-only", "pull-only", "paused" (SPEC 4.1)
# conflicts = "alpha-wins"               # or "beta-wins", "freeze" (loser kept in its side's conflicts store)
# mass-delete = { count = 1000, fraction = 0.2 }  # deletions held back above max(count, fraction)
# durability = "durable"                 # or "fast" (skips power-loss flushes)
# max-file-size = "2GiB"
# max-entries = 1000000
# workers = 8
# idle-timeout = "120s"                  # or "none"
# hash-cache = true                      # keep Windows file hashes between runs
# Each folder gets a .jumelle/ folder (tree identity, trash, conflicts): list it in
# .gitignore, or set these two to keep them outside the folders.
# store-dir = "~/.jumelle-stores"        # same drive as the folder, local NTFS or ReFS
# wsl-store-dir = "~/.local/state/jumelle"  # same mount as the WSL folder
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

# Per-path conflict policies (gitignore patterns, first match wins). Replaces the
# `conflicts = "..."` line above, whose policy becomes `default`.
# [conflicts]
# default = "alpha-wins"
# rules = [
#     { pattern = "*.lock", policy = "freeze" },     # list with `jumelle conflicts`
#     { pattern = "generated/", policy = "beta-wins" },
# ]

# `jumelle watch` reacts to file changes on both sides. Uncomment to tune.
# [watch]
# events = true                          # false: timed full rounds only (see interval)
# instant = true                         # false: every change waits for debounce
# debounce = "100ms"                     # quiet time before syncing many changes at once
# max-delay = "1s"                       # ... but never wait longer than this
# rescan = "5m"                          # safety-net full scan; "never" disables
# interval = "2s"                        # time between rounds when events are off

# status.json (always written, next to the pair's state) and events.jsonl, for UIs and
# scripts: see `jumelle status` and docs/status-and-events.md.
# [status]
# events = false                         # true: append events to <pair>.events.jsonl
# events-max-size = "8MiB"               # rotate above this size
# events-keep = 3                        # rotated files kept
# heartbeat = "5s"                       # status.json rewritten at least this often

# What Jumelle may use on each side while it syncs (nothing is limited by default). The
# limits slow bursts down, never change what is synced; `workers` above sets the threads.
# [limits]
# cpu = "25%"                            # share of all logical processors, over about 1 s
#                                        # (in WSL: the scan and hashing, not the copies)
# max-rate = "50MiB/s"                   # file content copied or read for hashing, per side
# priority = "low"                       # let other programs go first (default "normal")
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
    if let Some(hint) = gitignore_hint(&windows) {
        println!("{hint}");
    }
    println!("next: `jumelle doctor` to check the setup, then `jumelle sync`");
    Ok(())
}

/// A hint when `root` is a git working tree whose `.gitignore` does not list `.jumelle`:
/// each synced folder gets a `.jumelle/` folder (tree identity, trash, conflicts) that
/// does not belong in the repository. User files are never edited.
fn gitignore_hint(root: &Path) -> Option<String> {
    if !root.join(".git").exists() {
        return None;
    }
    let listed = std::fs::read_to_string(root.join(".gitignore")).is_ok_and(|text| {
        text.lines().map(str::trim).any(|line| {
            matches!(
                line,
                ".jumelle"
                    | ".jumelle/"
                    | "/.jumelle"
                    | "/.jumelle/"
                    | ".jumelle/*"
                    | "/.jumelle/*"
            )
        })
    });
    (!listed).then(|| {
        "hint: this folder is a git repository: add `.jumelle/` to its .gitignore (Jumelle keeps its tree identity, trash and conflicts there, on both sides; `store-dir` keeps the Windows side's outside the folder)"
            .to_owned()
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn the_gitignore_hint_appears_only_for_git_trees_that_lack_it() {
        let root = std::env::temp_dir().join(format!("jumelle-gitignore-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        assert_eq!(gitignore_hint(&root), None, "not a git tree");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        assert!(gitignore_hint(&root).is_some(), "no .gitignore");
        std::fs::write(
            root.join(".gitignore"),
            "target/
",
        )
        .unwrap();
        assert!(gitignore_hint(&root).is_some(), "not listed");
        std::fs::write(
            root.join(".gitignore"),
            "target/
  .jumelle/  
",
        )
        .unwrap();
        assert_eq!(gitignore_hint(&root), None);
        std::fs::write(
            root.join(".gitignore"),
            "/.jumelle
",
        )
        .unwrap();
        let hint = gitignore_hint(&root);
        std::fs::remove_dir_all(&root).unwrap();
        assert_eq!(hint, None);
    }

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
    fn store_dir_expands_the_profile_and_follows_the_config_file() {
        let home = std::env::temp_dir().join("jumelle-home");
        let conf = std::env::temp_dir().join("jumelle-conf");
        let got = |text: &str| store_dir(text, Some(&conf), Some(&home));
        assert_eq!(got("~").unwrap(), home);
        assert_eq!(
            got("~/.jumelle-stores").unwrap(),
            home.join(".jumelle-stores")
        );
        #[cfg(windows)]
        assert_eq!(got(r"~\stores\x").unwrap(), home.join("stores").join("x"));
        // `~name` is not a profile: a relative path like any other.
        assert_eq!(got("~other").unwrap(), conf.join("~other"));
        assert_eq!(got("stores").unwrap(), conf.join("stores"));
        let absolute = std::env::temp_dir().join("elsewhere");
        assert_eq!(got(absolute.to_str().unwrap()).unwrap(), absolute);
        assert!(got("").is_err() && got("  ").is_err());
        assert!(
            store_dir("~/x", Some(&conf), None).is_err(),
            "no profile known"
        );
        // Without a config file: relative to the current folder.
        assert_eq!(
            store_dir("s", None, Some(&home)).unwrap(),
            std::env::current_dir().unwrap().join("s")
        );
    }

    #[test]
    fn store_dir_must_be_outside_the_folder_and_local() {
        let base = std::env::temp_dir().join(format!("jumelle-storedir-{}", std::process::id()));
        let root = base.join("docs");
        std::fs::create_dir_all(&root).unwrap();
        assert!(check_store_dir(&base.join("stores"), &root).is_ok());
        for bad in [
            root.clone(),
            root.join("stores"),
            root.join("a").join("b"),
            base.clone(),
            std::env::temp_dir(),
        ] {
            let e = check_store_dir(&bad, &root).unwrap_err();
            assert!(e.to_string().contains("outside"), "{bad:?}: {e}");
        }
        // Another spelling of the folder: letter case, the canonical `\\?\` form.
        let upper = PathBuf::from(root.to_string_lossy().to_uppercase()).join("s");
        assert!(check_store_dir(&upper, &root).is_err());
        let canonical = std::fs::canonicalize(&root).unwrap();
        assert!(check_store_dir(&canonical.join("s"), &root).is_err());
        // Through a junction that leads into the folder.
        let link = base.join("link");
        if tests::make_dir_link(&link, &root) {
            let e = check_store_dir(&link.join("stores"), &root).unwrap_err();
            assert!(e.to_string().contains("outside"), "{e}");
        }
        #[cfg(windows)]
        for share in [
            r"\\server\share\stores",
            r"\\wsl.localhost\Ubuntu\home\x",
            r"\\?\UNC\server\share\x",
            r"\\.\C:\x",
        ] {
            let e = check_store_dir(Path::new(share), &root).unwrap_err();
            assert!(e.to_string().contains("network"), "{share}: {e}");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Without `store-dir`, a registry that cannot be read changes nothing (as before the
    /// option); with it, the comparison it needs fails. A readable registry still keeps
    /// another pair's store out of a folder without `store-dir`.
    #[test]
    fn without_store_dir_the_registry_is_only_best_effort() {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_REGISTRY.with(|r| *r.borrow_mut() = None);
            }
        }
        let _reset = Reset;
        let tmp = tempfile::tempdir().unwrap();
        let file = |name: &str, text: String| {
            let path = tmp.path().join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let resolved = |config: &Path| {
            resolve(&SyncArgs {
                config: Some(config.to_owned()),
                ..SyncArgs::default()
            })
        };
        let plain = file("plain.toml", "windows = 'w'\nlinux = '~/w'\n".into());
        let stored = file(
            "stored.toml",
            "windows = 'w'\nlinux = '~/w'\nstore-dir = 'stores'\n".into(),
        );
        let registry = tmp.path().join("sessions.json");
        TEST_REGISTRY.with(|r| *r.borrow_mut() = Some(registry.clone()));
        for damaged in ["{ not json", r#"{"version": 999, "sessions": []}"#] {
            std::fs::write(&registry, damaged).unwrap();
            assert!(resolved(&plain).is_ok(), "{damaged}");
            assert!(resolved(&stored).is_err(), "{damaged}");
        }
        // A registered pair whose store is inside this pair's folder.
        let store = tmp.path().join("w").join("stores");
        let other = file(
            "other.toml",
            format!(
                "windows = 'o'\nlinux = '~/o'\nstore-dir = {:?}\n",
                store.display().to_string()
            ),
        );
        let mut sessions = crate::registry::Registry::default();
        sessions.add("other", other).unwrap();
        sessions.save(&registry).unwrap();
        let Err(e) = resolved(&plain) else {
            panic!("refused")
        };
        assert!(e.to_string().contains("other"), "{e}");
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
        assert!(c.store_dir.is_none());
        // The commented store-dir line, uncommented, is a valid key.
        let on = text.replace("# store-dir = ", "store-dir = ");
        let c: Config = toml::from_str(&on).unwrap();
        assert_eq!(c.store_dir.as_deref(), Some("~/.jumelle-stores"));
    }

    #[test]
    fn config_files_are_protected_from_wsl() {
        let root = std::env::temp_dir().join(format!("jumelle-protect-{}", std::process::id()));
        let mut args = SyncArgs {
            windows: Some(root.clone()),
            linux: Some("~/x".into()),
            ..SyncArgs::default()
        };
        let r = resolve(&args).unwrap();
        let shown = format!("{:?}", r.options);
        assert!(shown.contains(r#"protect: ["jumelle.toml"]"#), "{shown}");

        // An explicit config file inside the Windows folder is protected by its path.
        let config = root.join("conf").join("my sync.toml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "linux = '~/x'\n").unwrap();
        args.config = Some(config);
        let shown = format!("{:?}", resolve(&args).unwrap().options);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(
            shown.contains(r#"protect: ["jumelle.toml", "/conf/my\\ sync.toml"]"#),
            "{shown}"
        );

        let upper = PathBuf::from(root.to_string_lossy().to_uppercase());
        assert_eq!(
            relative_to(&upper.join("conf").join("my sync.toml"), &root).as_deref(),
            Some("conf/my sync.toml")
        );
        assert_eq!(relative_to(&root, &root), None);
        assert_eq!(
            relative_to(&std::env::temp_dir().join("other"), &root),
            None
        );
    }

    #[test]
    fn inside_folder_compares_real_folders() {
        let base = std::env::temp_dir().join(format!("jumelle-inside-{}", std::process::id()));
        let root = base.join("pair");
        std::fs::create_dir_all(root.join("conf")).unwrap();
        let canonical_root = std::fs::canonicalize(&root).unwrap();
        // The canonical spelling (`\\?\C:\...` on Windows) against the plain one, both ways,
        // and for a file that does not exist yet.
        let config = canonical_root.join("conf").join("a.toml");
        assert_eq!(
            inside_folder(&config, &root).as_deref(),
            Some("conf/a.toml")
        );
        assert_eq!(
            inside_folder(&root.join("conf").join("a.toml"), &canonical_root).as_deref(),
            Some("conf/a.toml")
        );
        assert_eq!(
            inside_folder(&root.join("new").join("deep").join("a.toml"), &root).as_deref(),
            Some("new/deep/a.toml")
        );
        assert_eq!(inside_folder(&base.join("other.toml"), &root), None);
        assert_eq!(
            inside_folder(&base.join("pairs").join("a.toml"), &root),
            None
        );
        #[cfg(windows)]
        {
            assert_eq!(
                without_verbatim(Path::new(r"\\?\C:\work\a.toml")),
                PathBuf::from(r"C:\work\a.toml")
            );
            assert_eq!(
                without_verbatim(Path::new(r"\\?\UNC\server\share\a")),
                PathBuf::from(r"\\server\share\a")
            );
            assert_eq!(
                without_verbatim(Path::new(r"\\?\Volume{x}\a")),
                PathBuf::from(r"\\?\Volume{x}\a")
            );
            // Neither path exists: the text comparison still sees one inside the other.
            assert_eq!(
                inside_folder(
                    Path::new(r"\\?\Q:\jumelle-none\pair\a.toml"),
                    Path::new(r"Q:\jumelle-none\pair")
                )
                .as_deref(),
                Some("a.toml")
            );
        }
        // A junction (or symbolic link) to the pair's folder: a config reached through it
        // is inside the pair.
        let link = base.join("link");
        if make_dir_link(&link, &root) {
            assert_eq!(
                inside_folder(&link.join("conf").join("a.toml"), &root).as_deref(),
                Some("conf/a.toml")
            );
            assert_eq!(
                inside_folder(&root.join("a.toml"), &link).as_deref(),
                Some("a.toml")
            );
        } else {
            eprintln!("skipped: cannot create a junction or a symbolic link here");
        }
        let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        std::fs::remove_dir_all(&base).unwrap();
    }

    /// A junction (Windows) or symbolic link (elsewhere) at `link` to the folder
    /// `target`; false when the system refuses.
    pub(crate) fn make_dir_link(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            // `mklink /J` needs no privilege, unlike a symbolic link.
            std::process::Command::new("cmd")
                .arg("/C")
                .arg("mklink")
                .arg("/J")
                .arg(link)
                .arg(target)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
                || std::os::windows::fs::symlink_dir(target, link).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn watch_table_parses_and_the_template_one_is_valid() {
        let text = TEMPLATE
            .replace("{windows}", &toml_string("C:/x"))
            .replace("{linux}", &toml_string("~/x"))
            .replace("# [watch]", "[watch]")
            .replace("# events = true", "events = true")
            .replace("# instant", "instant")
            .replace("# debounce", "debounce")
            .replace("# max-delay", "max-delay")
            .replace("# rescan", "rescan")
            .replace("# interval", "interval");
        let c: Config = toml::from_str(&text).unwrap();
        assert_eq!(c.watch.events, Some(true));
        assert_eq!(c.watch.instant, Some(true));
        assert_eq!(c.watch.debounce.as_deref(), Some("100ms"));
        assert_eq!(parse_rescan("never").unwrap(), None);
        assert_eq!(parse_rescan("0").unwrap(), None);
        assert_eq!(parse_rescan("5m").unwrap(), Some(Duration::from_secs(300)));
        assert!(
            toml::from_str::<Config>(
                "[watch]
debounse = '1s'"
            )
            .is_err()
        );
    }

    #[test]
    fn conflict_policy_and_mass_delete_keys_parse_and_are_checked() {
        let text = TEMPLATE
            .replace("{windows}", &toml_string("C:/x"))
            .replace("{linux}", &toml_string("~/x"))
            .replace("# conflicts", "conflicts")
            .replace("# mass-delete", "mass-delete");
        let c: Config = toml::from_str(&text).unwrap();
        assert!(matches!(c.conflicts.default, Some(ConflictsArg::AlphaWins)));
        assert!(c.conflicts.rules.is_empty());
        let mass = c.mass_delete.unwrap();
        assert_eq!((mass.count, mass.fraction), (Some(1000), Some(0.2)));
        for bad in [
            "conflicts = 'newest-wins'",
            "mass-delete = { count = 5, limit = 3 }",
        ] {
            assert!(toml::from_str::<Config>(bad).is_err(), "{bad}");
        }
        let root = std::env::temp_dir().join(format!("jumelle-mass-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let config = root.join("jumelle.toml");
        std::fs::write(
            &config,
            "windows = '.'
linux = '~/x'
mass-delete = { fraction = 1.5 }
",
        )
        .unwrap();
        let args = SyncArgs {
            config: Some(config.clone()),
            ..SyncArgs::default()
        };
        let error = resolve(&args).err().unwrap();
        assert!(error.to_string().contains("fraction"), "{error}");
        std::fs::write(
            &config,
            "windows = '.'
linux = '~/x'
conflicts = 'freeze'
",
        )
        .unwrap();
        let shown = format!("{:?}", resolve(&args).unwrap().options);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(shown.contains("conflicts: Freeze"), "{shown}");
        assert!(shown.contains("state_dir: Some("), "{shown}");
    }

    #[test]
    fn status_table_parses_and_is_checked() {
        let text = TEMPLATE
            .replace("{windows}", &toml_string("C:/x"))
            .replace("{linux}", &toml_string("~/x"))
            .replace("# [status]", "[status]")
            .replace("# events = false", "events = false")
            .replace("# events-max-size", "events-max-size")
            .replace("# events-keep", "events-keep")
            .replace("# heartbeat", "heartbeat");
        let c: Config = toml::from_str(&text).unwrap();
        assert_eq!(c.status.events, Some(false));
        let o = status_options(&c.status, false).unwrap();
        assert_eq!((o.heartbeat, o.events), (Duration::from_secs(5), None));
        let o = status_options(&c.status, true).unwrap();
        assert_eq!(o.events, Some(EventLogOptions::new(8 << 20, 3)));
        for bad in [
            "heartbeat = '10s'",
            "heartbeat = '1ms'",
            "events-keep = 1000",
        ] {
            let c: Config = toml::from_str(&format!(
                "[status]
events = true
{bad}"
            ))
            .unwrap();
            assert!(status_options(&c.status, false).is_err(), "{bad}");
        }
        assert!(
            toml::from_str::<Config>(
                "[status]
event = true"
            )
            .is_err()
        );
    }

    #[test]
    fn per_path_conflict_rules_parse_and_the_flag_replaces_only_the_default() {
        // The template's table, uncommented.
        let text = TEMPLATE
            .replace("{windows}", &toml_string("C:/x"))
            .replace("{linux}", &toml_string("~/x"))
            .replace("# [conflicts]", "[conflicts]")
            .replace("# default", "default")
            .replace("# rules = [", "rules = [")
            .replace("#     {", "    {")
            .replace("# ]", "]");
        let c: Config = toml::from_str(&text).unwrap();
        assert!(matches!(c.conflicts.default, Some(ConflictsArg::AlphaWins)));
        let rules: Vec<&str> = c
            .conflicts
            .rules
            .iter()
            .map(|r| r.pattern.as_str())
            .collect();
        assert_eq!(rules, ["*.lock", "generated/"]);
        assert!(matches!(c.conflicts.rules[0].policy, ConflictsArg::Freeze));
        // Without a default.
        let c: Config =
            toml::from_str("conflicts = { rules = [{ pattern = 'a', policy = 'beta-wins' }] }")
                .unwrap();
        assert!(c.conflicts.default.is_none());
        for bad in [
            "conflicts = { default = 'newest-wins' }",
            "conflicts = { defaults = 'freeze' }",
            "conflicts = { rules = [{ pattern = 'a' }] }",
            "conflicts = { rules = [{ pattern = 'a', policy = 'freeze', why = 'x' }] }",
            "conflicts = 3",
            "conflicts = 'freeze'\n[conflicts]\ndefault = 'freeze'",
        ] {
            let e = toml::from_str::<Config>(bad).err();
            assert!(e.is_some(), "{bad} accepted");
        }

        let root = std::env::temp_dir().join(format!("jumelle-rules-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let config = root.join("jumelle.toml");
        std::fs::write(
            &config,
            "windows = '.'\nlinux = '~/x'\n[conflicts]\ndefault = 'freeze'\n\
             rules = [{ pattern = '*.lock', policy = 'beta-wins' }]\n",
        )
        .unwrap();
        let mut args = SyncArgs {
            config: Some(config),
            ..SyncArgs::default()
        };
        let shown = format!("{:?}", resolve(&args).unwrap().options);
        assert!(shown.contains("conflicts: Freeze"), "{shown}");
        assert!(
            shown.contains(r#"conflict_rules: [("*.lock", BetaWins)]"#),
            "{shown}"
        );
        args.conflicts = Some(ConflictsArg::AlphaWins);
        let shown = format!("{:?}", resolve(&args).unwrap().options);
        std::fs::remove_dir_all(&root).unwrap();
        assert!(shown.contains("conflicts: AlphaWins"), "{shown}");
        assert!(
            shown.contains(r#"conflict_rules: [("*.lock", BetaWins)]"#),
            "{shown}"
        );
    }

    #[test]
    fn unknown_keys_are_rejected() {
        assert!(toml::from_str::<Config>("windos = 'x'").is_err());
    }
}

#[cfg(test)]
mod mode_tests {
    use super::*;
    use jumelle::Side;

    fn resolved(file: &str, flags: &[&str]) -> io::Result<Resolved> {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("jumelle.toml");
        std::fs::write(&path, format!("windows = 'w'\nlinux = '~/app'\n{file}\n")).unwrap();
        let mut argv = vec!["test", "--config", path.to_str().unwrap()];
        argv.extend_from_slice(flags);
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            sync: SyncArgs,
        }
        let cli = <Cli as clap::Parser>::try_parse_from(argv)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        resolve(&cli.sync)
    }

    #[test]
    fn limits_table_parses_is_checked_and_is_absent_by_default() {
        use jumelle::{Limits, Priority};
        let limits = |file: &str| resolved(file, &[]).map(|r| r.options.resource_limits().clone());
        assert_eq!(limits("").unwrap(), Limits::default());
        assert_eq!(limits("[limits]").unwrap(), Limits::default());
        assert_eq!(
            limits("[limits]\ncpu = '25%'\nmax-rate = '50MiB/s'\npriority = 'low'").unwrap(),
            Limits {
                cpu: Some(0.25),
                max_rate: Some(50 << 20),
                priority: Priority::Low,
            }
        );
        assert_eq!(
            limits("[limits]\nmax-rate = '2MB'\npriority = 'normal'").unwrap(),
            Limits {
                max_rate: Some(2_000_000),
                ..Limits::default()
            }
        );
        assert_eq!(limits("[limits]\ncpu = '100 %'").unwrap().cpu, Some(1.0));
        for bad in [
            "cpu = '0%'",
            "cpu = '0.5%'",
            "cpu = '101%'",
            "cpu = '25'",
            "cpu = 25",
            "cpu = 'a lot'",
            "max-rate = '100KiB/s'",
            "max-rate = '50MiB/h'",
            "max-rate = 50",
            "priority = 'high'",
            "memory = '1GiB'",
            "workers = 2",
        ] {
            let e = limits(&format!("[limits]\n{bad}")).expect_err(bad);
            assert!(
                matches!(
                    e.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
                ),
                "{bad}: {e}"
            );
        }
        // The template's table, uncommented, is valid.
        let text = TEMPLATE
            .replace("{windows}", &toml_string("C:/x"))
            .replace("{linux}", &toml_string("~/x"))
            .replace("# [limits]", "[limits]")
            .replace("# cpu =", "cpu =")
            .replace("# max-rate =", "max-rate =")
            .replace("# priority =", "priority =");
        let c: Config = toml::from_str(&text).unwrap();
        assert_eq!(
            c.limits.resolve().unwrap(),
            Limits {
                cpu: Some(0.25),
                max_rate: Some(50 << 20),
                priority: Priority::Low,
            }
        );
    }

    #[test]
    fn mode_comes_from_the_flag_then_the_file_then_two_way() {
        let mode = |file: &str, flags: &[&str]| resolved(file, flags).map(|r| r.mode);
        assert_eq!(mode("", &[]).unwrap(), Mode::TwoWay);
        assert_eq!(mode("mode = \"pull-only\"", &[]).unwrap(), Mode::PullOnly);
        assert_eq!(mode("mode = \"paused\"", &[]).unwrap(), Mode::Paused);
        // `direction` is the older name of the same setting.
        assert_eq!(
            mode("direction = \"to-windows\"", &[]).unwrap(),
            Mode::PushOnly
        );
        assert_eq!(
            mode("mode = \"paused\"", &["--mode", "push-only"]).unwrap(),
            Mode::PushOnly
        );
        assert_eq!(
            mode("mode = \"paused\"", &["--direction", "to-wsl"]).unwrap(),
            Mode::PullOnly
        );
        // Both in one file, an unknown mode, both flags: refused.
        assert!(mode("mode = \"paused\"\ndirection = \"both\"", &[]).is_err());
        assert!(mode("mode = \"one-way\"", &[]).is_err());
        assert!(mode("", &["--mode", "paused", "--direction", "both"]).is_err());
    }

    #[test]
    fn a_report_survives_the_daemon_reply() {
        let mut report = SyncReport::default();
        report.to_windows = 3;
        report.bytes_to_windows = 1234;
        report.copied.push(jumelle::Copied {
            path: "a.txt".into(),
            to: Side::Windows,
            bytes: 1234,
        });
        report.queued.push(jumelle::Queued {
            path: "b.txt".into(),
            to: Side::Wsl,
        });
        report.held_lot = Some(7);
        let value = report_value(&report);
        let back = report_from_value(&value).unwrap();
        assert_eq!(report_value(&back), value);
        assert_eq!(back.to_string(), report.to_string());
        assert_eq!(back.is_converged(), report.is_converged());
    }
}
