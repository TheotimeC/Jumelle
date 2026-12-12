//! Portable, tree-relative path validation shared by both ends of Jumelle.
//!
//! A [`TreePath`] is a `/`-separated relative path whose every component can be created
//! on NTFS as well as on ext4. This is the single place where names coming from the
//! (untrusted) Linux side are parsed. Disk executors must still verify each component on
//! disk (case variants, 8.3 aliases, reparse points).

/// Prefix of the temporary files Jumelle creates while publishing. Never synced.
pub const TEMP_PREFIX: &str = ".jumelle-tmp-";

/// A lexical tree-relative path. Disk executors must additionally verify each component.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TreePath(String);

/// Why a path was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathError {
    /// Not valid UTF-8.
    Encoding,
    /// The whole path, or one component (in UTF-16 units), is too long.
    Length,
    /// Empty component, `.`/`..`, trailing dot or space, control or reserved character.
    Component,
    /// A reserved Windows device name such as `CON`, `NUL` or `COM1`.
    Device,
    /// A protected name (`.git`, Jumelle's own files). Skipped silently by scans.
    Protected,
}

impl std::fmt::Display for PathError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Encoding => "name is not valid UTF-8",
            Self::Length => "name or path is too long",
            Self::Component => {
                r#"name is empty, ends with a dot or space, or contains a character Windows forbids (<>:"|?*\ or a control character)"#
            }
            Self::Device => "name is reserved by Windows (CON, NUL, COM1...)",
            Self::Protected => "path is protected and never synced",
        })
    }
}

impl std::error::Error for PathError {}

impl TreePath {
    /// Parses a `/`-separated relative path of at most `max_bytes` bytes.
    pub fn parse(bytes: &[u8], max_bytes: usize) -> Result<Self, PathError> {
        if bytes.len() > max_bytes {
            return Err(PathError::Length);
        }
        let name = std::str::from_utf8(bytes).map_err(|_| PathError::Encoding)?;
        for part in name.split('/') {
            if part.is_empty()
                || part.ends_with(['.', ' '])
                || part
                    .chars()
                    .any(|c| c.is_control() || "<>:\"|?*\\".contains(c))
            {
                return Err(PathError::Component);
            }
            if part.encode_utf16().count() > 255 {
                return Err(PathError::Length);
            }
            let upper = part.to_ascii_uppercase();
            if matches!(upper.as_str(), ".GIT" | ".TWINSYNC" | ".JUMELLE")
                || upper.starts_with(".JUMELLE-TMP-")
            {
                return Err(PathError::Protected);
            }
            let stem = upper
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end_matches(' ');
            if matches!(stem, "CON" | "NUL" | "AUX" | "PRN" | "CONIN$" | "CONOUT$")
                || stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|s| {
                        matches!(
                            s,
                            "0" | "1"
                                | "2"
                                | "3"
                                | "4"
                                | "5"
                                | "6"
                                | "7"
                                | "8"
                                | "9"
                                | "¹"
                                | "²"
                                | "³"
                        )
                    })
            {
                return Err(PathError::Device);
            }
        }
        Ok(Self(name.to_owned()))
    }

    /// The path as validated, `/`-separated.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The parent directory (`""` for a top-level entry) and the final component.
    pub fn split_parent(&self) -> (&str, &str) {
        match self.0.rsplit_once('/') {
            Some((parent, name)) => (parent, name),
            None => ("", &self.0),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_invalid_and_protected_components() {
        for name in [
            "",
            "/",
            "../a",
            "a//b",
            "a\\b",
            "a:b",
            ".Git/hooks",
            "prn.x",
            "aux .txt",
            "COM¹",
            "a ",
            "a.",
            "a\n",
        ] {
            assert!(TreePath::parse(name.as_bytes(), 4096).is_err(), "{name:?}");
        }
        assert!(TreePath::parse(&[0xff], 4096).is_err());
        assert!(TreePath::parse("🌲".repeat(128).as_bytes(), 4096).is_err());
        assert!(TreePath::parse("café/notes.txt".as_bytes(), 4096).is_ok());
        assert!(TreePath::parse(b"COM10", 4096).is_ok());
        assert!(TreePath::parse(b".gitignore", 4096).is_ok());
        assert!(TreePath::parse(b"a/.jumelle-tmp", 4096).is_ok());
    }

    #[test]
    fn split_parent() {
        let p = TreePath::parse(b"a/b/c", 4096).unwrap();
        assert_eq!(p.split_parent(), ("a/b", "c"));
        let p = TreePath::parse(b"top", 4096).unwrap();
        assert_eq!(p.split_parent(), ("", "top"));
    }
}
