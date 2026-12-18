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
}
