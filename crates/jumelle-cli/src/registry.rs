//! The session registry (ADR 0020): named sessions, each a `jumelle.toml`, that the
//! daemon hosts and that `<session>` arguments name. One file per Windows user,
//! `%LOCALAPPDATA%\jumelle\sessions.json`:
//!
//! ```json
//! {"version":1,"sessions":[{"name":"app","config":"C:\\work\\app\\jumelle.toml"}]}
//! ```
//!
//! Written atomically (a temporary file flushed to disk, then renamed over the old one),
//! so a reader sees the old or the new list, never a mix. A file that cannot be read as
//! this format is an error naming the file, never an empty list: the user decides.

use serde::{Deserialize, Serialize};
use std::{
    fmt, fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

/// Version of the registry format.
pub const REGISTRY_VERSION: u32 = 1;
/// The longest session name.
pub const MAX_NAME: usize = 64;
/// The largest registry file read.
const MAX_FILE: u64 = 1 << 20;

/// One registered session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub name: String,
    /// Absolute path of its `jumelle.toml`.
    pub config: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    sessions: Vec<Entry>,
}

/// Why the registry could not be used.
#[derive(Debug)]
pub enum RegistryError {
    /// No folder for Jumelle's own files (LOCALAPPDATA unset).
    NoFolder,
    Io(PathBuf, io::Error),
    /// The file is not a registry this version can read.
    Corrupt(PathBuf, String),
    /// A newer format.
    Unsupported(PathBuf, u32),
    InvalidName(String),
    UnknownSession(String),
    Exists(String),
    /// A session's config sits where the WSL side could rewrite it.
    Exposed(String),
}

impl fmt::Display for RegistryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use jumelle::printable;
        match self {
            Self::NoFolder => f.write_str("no folder for Jumelle's files (set LOCALAPPDATA)"),
            Self::Io(path, e) => write!(f, "{}: {e}", path.display()),
            Self::Corrupt(path, why) => write!(
                f,
                "{}: not a session registry ({}); fix or delete the file",
                path.display(),
                printable(why)
            ),
            Self::Unsupported(path, v) => write!(
                f,
                "{}: registry format {v} is newer than this jumelle ({REGISTRY_VERSION}); \
                 update jumelle",
                path.display()
            ),
            Self::InvalidName(why) => f.write_str(why),
            Self::UnknownSession(name) => write!(
                f,
                "no session named `{}` (see `jumelle session list`)",
                printable(name)
            ),
            Self::Exists(name) => write!(
                f,
                "a session named `{}` already exists (remove it first)",
                printable(name)
            ),
            Self::Exposed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for RegistryError {}

impl From<RegistryError> for io::Error {
    fn from(e: RegistryError) -> Self {
        let kind = match &e {
            RegistryError::NoFolder => io::ErrorKind::NotFound,
            RegistryError::Io(_, e) => e.kind(),
            RegistryError::Corrupt(..) | RegistryError::Unsupported(..) => {
                io::ErrorKind::InvalidData
            }
            RegistryError::InvalidName(_) => io::ErrorKind::InvalidInput,
            RegistryError::UnknownSession(_) => io::ErrorKind::NotFound,
            RegistryError::Exists(_) => io::ErrorKind::AlreadyExists,
            RegistryError::Exposed(_) => io::ErrorKind::PermissionDenied,
        };
        io::Error::new(kind, e.to_string())
    }
}

/// A session name: 1 to [`MAX_NAME`] ASCII letters, digits, `.`, `_` or `-`, not
/// starting with `-` or `.`.
pub fn check_name(name: &str) -> Result<(), RegistryError> {
    let ok = !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.starts_with(['-', '.'])
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(())
    } else {
        Err(RegistryError::InvalidName(format!(
            "`{}` is not a valid session name: 1 to {MAX_NAME} letters, digits, `.`, `_` or \
             `-`, not starting with `-` or `.`",
            jumelle::printable(name)
        )))
    }
}

/// The registry file, read once.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Registry {
    pub sessions: Vec<Entry>,
}

/// `%LOCALAPPDATA%\jumelle\sessions.json`.
pub fn default_path() -> Result<PathBuf, RegistryError> {
    crate::config::local_dir("sessions.json").ok_or(RegistryError::NoFolder)
}

impl Registry {
    /// Reads the user's registry; a missing file is an empty registry.
    pub fn load_default() -> Result<Self, RegistryError> {
        Self::load(&default_path()?)
    }

    pub fn load(path: &Path) -> Result<Self, RegistryError> {
        let bytes = match read_capped(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(RegistryError::Io(path.to_owned(), e)),
        };
        Self::decode(&bytes).map_err(|e| match e {
            Decode::Corrupt(why) => RegistryError::Corrupt(path.to_owned(), why),
            Decode::Unsupported(v) => RegistryError::Unsupported(path.to_owned(), v),
        })
    }

    fn decode(bytes: &[u8]) -> Result<Self, Decode> {
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        let version: Version =
            serde_json::from_slice(bytes).map_err(|e| Decode::Corrupt(e.to_string()))?;
        if version.version != REGISTRY_VERSION {
            return Err(if version.version > REGISTRY_VERSION {
                Decode::Unsupported(version.version)
            } else {
                Decode::Corrupt(format!("unknown version {}", version.version))
            });
        }
        let file: File =
            serde_json::from_slice(bytes).map_err(|e| Decode::Corrupt(e.to_string()))?;
        let mut seen = std::collections::HashSet::new();
        for entry in &file.sessions {
            check_name(&entry.name).map_err(|e| Decode::Corrupt(e.to_string()))?;
            if !seen.insert(entry.name.to_ascii_lowercase()) {
                return Err(Decode::Corrupt(format!(
                    "session `{}` is listed twice",
                    entry.name
                )));
            }
            if !entry.config.is_absolute() {
                return Err(Decode::Corrupt(format!(
                    "the config of `{}` is not an absolute path",
                    entry.name
                )));
            }
        }
        Ok(Self {
            sessions: file.sessions,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let file = File {
            version: REGISTRY_VERSION,
            sessions: self.sessions.clone(),
        };
        let mut bytes = serde_json::to_vec_pretty(&file).unwrap_or_default();
        bytes.push(b'\n');
        bytes
    }

    /// Writes the registry atomically.
    pub fn save(&self, path: &Path) -> Result<(), RegistryError> {
        write_atomic(path, &self.encode()).map_err(|e| RegistryError::Io(path.to_owned(), e))
    }

    pub fn save_default(&self) -> Result<(), RegistryError> {
        self.save(&default_path()?)
    }

    /// The session named `name` (letter case ignored).
    pub fn get(&self, name: &str) -> Option<&Entry> {
        self.sessions
            .iter()
            .find(|e| e.name.eq_ignore_ascii_case(name))
    }

    /// The config file of session `name`.
    pub fn config_of(&self, name: &str) -> Result<PathBuf, RegistryError> {
        check_name(name)?;
        self.get(name)
            .map(|e| e.config.clone())
            .ok_or_else(|| RegistryError::UnknownSession(name.to_owned()))
    }

    /// Adds a session; `config` must be absolute.
    pub fn add(&mut self, name: &str, config: PathBuf) -> Result<&Entry, RegistryError> {
        check_name(name)?;
        if self.get(name).is_some() {
            return Err(RegistryError::Exists(name.to_owned()));
        }
        if !config.is_absolute() {
            return Err(RegistryError::InvalidName(format!(
                "{} is not an absolute path",
                config.display()
            )));
        }
        self.sessions.push(Entry {
            name: name.to_owned(),
            config,
        });
        self.sessions.sort_by_key(|e| e.name.to_ascii_lowercase());
        Ok(self.get(name).expect("just added"))
    }

    /// Removes a session and returns it.
    pub fn remove(&mut self, name: &str) -> Result<Entry, RegistryError> {
        check_name(name)?;
        let at = self
            .sessions
            .iter()
            .position(|e| e.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| RegistryError::UnknownSession(name.to_owned()))?;
        Ok(self.sessions.remove(at))
    }
}

/// A registered session's pair, for [`check_placement`].
#[derive(Debug, Clone)]
pub struct Placed {
    pub name: String,
    pub config: PathBuf,
    pub windows_root: PathBuf,
    /// Its `store-dir`, if it has one (ADR 0022).
    pub store_dir: Option<PathBuf>,
}

/// The registered sessions other than `except`, with their Windows folders (a session
/// whose config cannot be read is left out: it has no folder anyone syncs).
///
/// Only registered sessions are listed, so only they are compared: two pairs run from
/// config files that were never added with `jumelle session add` are not checked
/// against each other (their folders, configs and stores), only each against itself and
/// against the registered sessions. Register every pair to have them all compared.
pub fn placed(registry: &Registry, except: &str) -> Vec<Placed> {
    registry
        .sessions
        .iter()
        .filter(|e| !e.name.eq_ignore_ascii_case(except))
        .filter_map(|e| {
            let r = crate::config::resolve_unregistered(&crate::config::SyncArgs {
                config: Some(e.config.clone()),
                ..Default::default()
            })
            .ok()?;
            Some(Placed {
                name: e.name.clone(),
                config: e.config.clone(),
                windows_root: r.pair.windows_root,
                store_dir: r.store_dir,
            })
        })
        .collect()
}

/// Refuses a session config the WSL side could rewrite, since it chooses the folders and
/// the program started in WSL: one on a share (`\\wsl$`, `\\wsl.localhost`, any UNC or
/// device path), or one inside another registered pair's Windows folder, where WSL can
/// write every file but `jumelle.toml` (a session's own config is protected in its own
/// pair). With `windows_root` (adding a session), also refuses a pair whose Windows
/// folder holds another session's config.
pub fn check_placement(
    name: &str,
    config: &Path,
    windows_root: Option<&Path>,
    others: &[Placed],
) -> Result<(), RegistryError> {
    use jumelle::printable;
    let shown = |p: &Path| printable(&p.display().to_string()).into_owned();
    if on_share(config) {
        return Err(RegistryError::Exposed(format!(
            "the config of session `{}` ({}) is on a network or WSL share, where it can be \
             changed from outside Windows: keep it on a local Windows drive",
            printable(name),
            shown(config)
        )));
    }
    let protected = |p: &Path| {
        p.file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(crate::config::CONFIG_FILE))
    };
    for other in others {
        if !protected(config) && crate::config::inside_folder(config, &other.windows_root).is_some()
        {
            return Err(RegistryError::Exposed(format!(
                "the config of session `{}` ({}) is inside the Windows folder of session `{}`, \
                 where the WSL side can change it: move it out, or name it {}",
                printable(name),
                shown(config),
                printable(&other.name),
                crate::config::CONFIG_FILE
            )));
        }
        if let Some(root) = windows_root
            && !protected(&other.config)
            && crate::config::inside_folder(&other.config, root).is_some()
        {
            return Err(RegistryError::Exposed(format!(
                "the Windows folder of session `{}` holds the config of session `{}` ({}), \
                 which the WSL side could then change: move that config out first",
                printable(name),
                printable(&other.name),
                shown(&other.config)
            )));
        }
    }
    Ok(())
}

/// Refuses Windows stores (`store-dir`, ADR 0022) the WSL side of a registered pair could
/// write, which would let it forge a tree identity or reach kept versions: `store`
/// inside another session's Windows folder, and, with `windows_root` (adding a session),
/// another session's store inside this pair's Windows folder. Pairs that are not
/// registered are not compared (see [`placed`]).
pub fn check_stores(
    name: &str,
    store: Option<&Path>,
    windows_root: Option<&Path>,
    others: &[Placed],
) -> Result<(), RegistryError> {
    use jumelle::printable;
    let shown = |p: &Path| printable(&p.display().to_string()).into_owned();
    for other in others {
        let apart = |a: &Path, b: &Path| {
            !crate::config::same_or_inside(a, b) && crate::config::inside_folder(b, a).is_none()
        };
        if let Some(store) = store
            && !apart(store, &other.windows_root)
        {
            return Err(RegistryError::Exposed(format!(
                "the store-dir of {} ({}) is inside the Windows folder of session `{}`, where \
                 its WSL side can write: move it out",
                if name.is_empty() {
                    "this pair".to_owned()
                } else {
                    format!("session `{}`", printable(name))
                },
                shown(store),
                printable(&other.name)
            )));
        }
        if let (Some(root), Some(theirs)) = (windows_root, &other.store_dir)
            && !apart(theirs, root)
        {
            return Err(RegistryError::Exposed(format!(
                "the Windows folder of session `{}` holds the store-dir of session `{}` ({}), \
                 which the WSL side could then write: move that store out first",
                printable(name),
                printable(&other.name),
                shown(theirs)
            )));
        }
    }
    Ok(())
}

/// A path on a share or a device rather than a local drive (`C:\...`, `\\?\C:\...`).
pub(crate) fn on_share(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        !matches!(
            path.components().next(),
            Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        )
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

enum Decode {
    Corrupt(String),
    Unsupported(u32),
}

fn read_capped(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let file = fs::File::open(path)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("larger than {MAX_FILE} bytes"),
        ));
    }
    Ok(bytes)
}

/// Writes `bytes` to a temporary file next to `path`, flushes it, then renames it over
/// `path` (in Jumelle's own folder, never in a synced tree).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "the file has no parent folder")
    })?;
    fs::create_dir_all(dir)?;
    let name = path
        .file_name()
        .map_or_else(|| "file".into(), |n| n.to_string_lossy().into_owned());
    let tmp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(name: &str) -> PathBuf {
        std::env::temp_dir().join(name).join("jumelle.toml")
    }

    #[test]
    fn round_trip_and_atomic_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("sessions.json");
        let mut r = Registry::load(&path).unwrap();
        assert!(r.sessions.is_empty(), "a missing file is an empty registry");
        r.add("web", abs("web")).unwrap();
        r.add("App.1", abs("app")).unwrap();
        r.save(&path).unwrap();
        let back = Registry::load(&path).unwrap();
        assert_eq!(back, r);
        assert_eq!(
            back.sessions
                .iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>(),
            ["App.1", "web"]
        );
        assert_eq!(back.config_of("app.1").unwrap(), abs("app"));
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, ["sessions.json"], "no temporary file left");
    }

    #[test]
    fn names_are_checked_and_unique() {
        let mut r = Registry::default();
        for bad in [
            "",
            "-x",
            ".x",
            "a b",
            "a/b",
            "a\\b",
            "é",
            "x\u{1b}",
            &"n".repeat(65),
        ] {
            assert!(
                matches!(r.add(bad, abs("x")), Err(RegistryError::InvalidName(_))),
                "{bad:?}"
            );
        }
        r.add("a", abs("a")).unwrap();
        assert!(matches!(
            r.add("A", abs("b")),
            Err(RegistryError::Exists(_))
        ));
        assert!(matches!(
            r.add("rel", PathBuf::from("jumelle.toml")),
            Err(RegistryError::InvalidName(_))
        ));
        assert!(matches!(
            r.config_of("nope"),
            Err(RegistryError::UnknownSession(_))
        ));
        assert_eq!(r.remove("A").unwrap().name, "a");
        assert!(r.sessions.is_empty());
    }

    #[test]
    fn damaged_files_are_typed_errors_never_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.json");
        let cases: &[(&[u8], &str)] = &[
            (b"", "corrupt"),
            (b"{", "corrupt"),
            (b"[]", "corrupt"),
            (b"{\"version\":1}", "corrupt"),
            (b"{\"version\":0,\"sessions\":[]}", "corrupt"),
            (b"{\"version\":2,\"sessions\":[]}", "unsupported"),
            (
                b"{\"version\":1,\"sessions\":[{\"name\":\"a b\",\"config\":\"C:\\\\x\"}]}",
                "corrupt",
            ),
            (
                b"{\"version\":1,\"sessions\":[{\"name\":\"a\",\"config\":\"rel\"}]}",
                "corrupt",
            ),
            (b"{\"version\":1,\"sessions\":[],\"extra\":true}", "corrupt"),
        ];
        for (bytes, want) in cases {
            fs::write(&path, bytes).unwrap();
            let got = match Registry::load(&path) {
                Err(RegistryError::Corrupt(..)) => "corrupt",
                Err(RegistryError::Unsupported(..)) => "unsupported",
                other => panic!("{:?}: {other:?}", String::from_utf8_lossy(bytes)),
            };
            assert_eq!(got, *want, "{:?}", String::from_utf8_lossy(bytes));
        }
        // Duplicates, letter case ignored.
        let a = abs("a").display().to_string().replace('\\', "\\\\");
        let text = format!(
            "{{\"version\":1,\"sessions\":[{{\"name\":\"a\",\"config\":\"{a}\"}},{{\"name\":\"A\",\"config\":\"{a}\"}}]}}"
        );
        fs::write(&path, text).unwrap();
        assert!(matches!(
            Registry::load(&path),
            Err(RegistryError::Corrupt(..))
        ));
        // Oversized.
        fs::write(&path, vec![b' '; (MAX_FILE + 1) as usize]).unwrap();
        assert!(matches!(Registry::load(&path), Err(RegistryError::Io(..))));
    }

    #[cfg(windows)]
    #[test]
    fn a_config_on_a_share_is_refused() {
        for path in [
            r"\\wsl$\Ubuntu\home\me\app\jumelle.toml",
            r"\\wsl.localhost\Ubuntu\home\me\jumelle.toml",
            r"\\server\share\jumelle.toml",
            r"\\?\UNC\wsl$\Ubuntu\jumelle.toml",
            r"\\.\pipe\jumelle.toml",
        ] {
            let got = check_placement("a", Path::new(path), None, &[]);
            assert!(
                matches!(got, Err(RegistryError::Exposed(_))),
                "{path}: {got:?}"
            );
            let shown = got.unwrap_err().to_string();
            assert!(shown.contains("share"), "{shown}");
        }
        for path in [r"C:\work\app.toml", r"\\?\C:\work\app.toml"] {
            check_placement("a", Path::new(path), None, &[]).unwrap();
        }
    }

    #[test]
    fn a_store_inside_another_pair_or_holding_one_is_refused() {
        let root = std::env::temp_dir().join("jumelle-store-placement");
        let b = Placed {
            name: "b".into(),
            config: root.join("conf").join("b.toml"),
            windows_root: root.join("b"),
            store_dir: Some(root.join("a").join("b-stores")),
        };
        let others = [b];
        let ok = check_stores("a", Some(&root.join("stores")), None, &others);
        assert!(ok.is_ok(), "{ok:?}");
        // a's store in b's Windows folder: b's WSL side could write it.
        let got = check_stores("a", Some(&root.join("b").join("s")), None, &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        // Adding a, whose Windows folder holds b's store.
        let got = check_stores("a", None, Some(&root.join("a")), &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        assert!(check_stores("a", None, Some(&root.join("c")), &others).is_ok());
        // A Windows folder inside a store, both ways.
        let got = check_stores("a", Some(&root), None, &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        let got = check_stores(
            "a",
            None,
            Some(&root.join("a").join("b-stores").join("x")),
            &others,
        );
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        // Equal folders count as inside, both ways.
        let got = check_stores("a", Some(&root.join("b")), None, &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        let got = check_stores("a", None, Some(&root.join("a").join("b-stores")), &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
    }

    #[test]
    fn a_config_inside_another_pair_is_refused_unless_protected_there() {
        let root = std::env::temp_dir().join("jumelle-placement");
        let b = Placed {
            name: "b".into(),
            config: root.join("conf").join("b.toml"),
            windows_root: root.join("b"),
            store_dir: None,
        };
        let others = [b.clone()];
        // Any other name inside b's Windows folder: WSL syncs it.
        let inside = root.join("b").join("sub").join("a.toml");
        let got = check_placement("a", &inside, None, &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        assert!(got.unwrap_err().to_string().contains("session `b`"));
        // Letter case does not hide it.
        let upper = PathBuf::from(root.join("B").join("a.toml").display().to_string());
        assert!(check_placement("a", &upper, None, &others).is_err());
        // Every pair protects jumelle.toml, in any case.
        check_placement(
            "a",
            &root.join("b").join("sub").join("jumelle.toml"),
            None,
            &others,
        )
        .unwrap();
        check_placement("a", &root.join("b").join("JUMELLE.TOML"), None, &others).unwrap();
        // Outside, or next to the folder with a longer name: fine.
        check_placement("a", &root.join("a.toml"), None, &others).unwrap();
        check_placement("a", &root.join("bb").join("a.toml"), None, &others).unwrap();

        // A new pair whose folder would hold b's config.
        let got = check_placement("a", &root.join("a.toml"), Some(&root.join("conf")), &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        assert!(
            got.unwrap_err()
                .to_string()
                .contains("config of session `b`")
        );
        check_placement("a", &root.join("a.toml"), Some(&root.join("a")), &others).unwrap();
    }

    #[test]
    fn a_config_reached_through_another_spelling_of_a_pair_is_refused() {
        let base = std::env::temp_dir().join(format!("jumelle-placed-{}", std::process::id()));
        let b_root = base.join("b");
        std::fs::create_dir_all(&b_root).unwrap();
        let others = [Placed {
            name: "b".into(),
            config: base.join("b.toml"),
            windows_root: b_root.clone(),
            store_dir: None,
        }];
        // The canonical (`\\?\C:\...` on Windows) spelling of b's folder.
        let canonical = std::fs::canonicalize(&b_root).unwrap();
        let got = check_placement("a", &canonical.join("a.toml"), None, &others);
        assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        // A junction (or symbolic link) to b's folder.
        let link = base.join("link");
        if crate::config::tests::make_dir_link(&link, &b_root) {
            let got = check_placement("a", &link.join("a.toml"), None, &others);
            assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
            // A new pair whose folder is the junction would hold b's config... and one
            // whose folder is b's, reached through the junction, b's own config aside.
            let got = check_placement(
                "a",
                &base.join("a.toml"),
                Some(&link),
                &[Placed {
                    config: b_root.join("b.toml"),
                    ..others[0].clone()
                }],
            );
            assert!(matches!(got, Err(RegistryError::Exposed(_))), "{got:?}");
        } else {
            eprintln!("skipped: cannot create a junction or a symbolic link here");
        }
        let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        std::fs::remove_dir_all(&base).unwrap();
    }
}
