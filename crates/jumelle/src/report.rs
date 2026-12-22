//! What a sync did.

use crate::Side;
use serde::{Deserialize, Serialize};
use std::{borrow::Cow, fmt, time::Duration};

/// Why a path was not synced. Nothing was written for it; other paths continued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
pub enum SkipReason {
    /// A symbolic link, junction or other reparse point. Links are never followed.
    Symlink,
    /// A FIFO, socket or device.
    Special,
    /// A file with several hard links.
    HardLink,
    /// A name Windows cannot store (`a:b`, `CON`, trailing dot...).
    InvalidName,
    /// A name that is not valid UTF-8.
    NonUtf8Name,
    /// Larger than [`SyncOptions::max_file_size`](crate::SyncOptions::max_file_size).
    TooLarge,
    /// A cloud placeholder (OneDrive "online-only" file). Reading it would download it.
    Placeholder,
    /// The other side has a path equal to this one except for letter case. Windows
    /// folders are case-insensitive, so both cannot coexist there.
    CaseCollision,
    /// One side has a file where the other has a folder (or a file on its parent path).
    TypeConflict,
    /// The file changed while it was being copied. The next sync retries it.
    Changed,
    /// The destination appeared during the sync. The existing file was left untouched.
    Exists,
    /// An I/O error, such as a file locked by another program.
    Io,
    /// A Jumelle settings file (`jumelle.toml`, the ignore file, or a path given to
    /// [`SyncOptions::protect`](crate::SyncOptions::protect)) that exists only in WSL.
    /// Settings are never copied to Windows: the WSL side must not choose them.
    Protected,
    /// Deleting it would take this round over the mass-change threshold (a count and a
    /// fraction of the agreed files on one side; on Windows, deletions and overwrites
    /// count together). Nothing was deleted; approve the held lot (`jumelle approve
    /// <lot-id>`, see [`SyncReport::held_lot`]) or run again with `--allow-mass-delete` to
    /// apply the changes.
    MassDeletion,
    /// The root's tree identity does not match the agreed state. Reserved: this version
    /// stops the whole sync with an error instead (nothing is reconciled, SPEC I7).
    Identity,
    /// Replacing this Windows file by WSL's version or by a folder (an edit made in WSL, a
    /// file replaced by a folder there, a conflict WSL wins) would take this round over
    /// the mass-change threshold, with the deletions on Windows (ADR 0021). Neither side
    /// was changed; approve the held lot, as for [`MassDeletion`](Self::MassDeletion). The
    /// lot approves exactly the WSL version it held: if WSL changes the file again, that
    /// version is not approved.
    MassOverwrite,
}

impl fmt::Display for SkipReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Symlink => "symbolic link or reparse point",
            Self::Special => "special file",
            Self::HardLink => "file with several hard links",
            Self::InvalidName => "name not allowed on Windows",
            Self::NonUtf8Name => "name is not valid UTF-8",
            Self::TooLarge => "file larger than the size limit",
            Self::Placeholder => "cloud placeholder",
            Self::CaseCollision => "differs only by letter case from another path",
            Self::TypeConflict => "file on one side, folder on the other",
            Self::Changed => "changed during the sync",
            Self::Exists => "destination appeared during the sync",
            Self::Io => "I/O error",
            Self::Protected => "settings file, never copied from WSL",
            Self::MassDeletion => "deletion held back by the mass-deletion guard",
            Self::Identity => "tree identity does not match the agreed state",
            Self::MassOverwrite => "overwrite of a Windows file held back by the mass-change guard",
        })
    }
}

/// A path that was not synced, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Skipped {
    /// Tree-relative path, `/`-separated (lossy if the name is not UTF-8).
    pub path: String,
    /// The side where the problem was found.
    pub side: Side,
    /// Machine-readable reason.
    pub reason: SkipReason,
    /// Human-readable detail (may be empty).
    pub detail: String,
}

impl Skipped {
    pub(crate) fn new(
        path: impl Into<String>,
        side: Side,
        reason: SkipReason,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            path: path.into(),
            side,
            reason,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for Resolved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let loser = match self.winner {
            Side::Windows => Side::Wsl,
            Side::Wsl => Side::Windows,
        };
        write!(f, "{}: {} version kept", printable(&self.path), self.winner)?;
        if !self.kept.is_empty() {
            write!(f, ", {loser} version moved to {}", printable(&self.kept))?;
        }
        Ok(())
    }
}

impl fmt::Display for Deleted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", printable(&self.path), self.side)?;
        if !self.kept.is_empty() {
            write!(f, ", kept in {}", printable(&self.kept))?;
        }
        Ok(())
    }
}

impl fmt::Display for Moved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} -> {} ({})",
            printable(&self.from),
            printable(&self.to),
            self.side
        )
    }
}

impl fmt::Display for Skipped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Paths and details may come from the WSL side: never let them drive the terminal.
        write!(
            f,
            "{} ({}): {}",
            printable(&self.path),
            self.side,
            self.reason
        )?;
        if !self.detail.is_empty() {
            write!(f, " ({})", printable(&self.detail))?;
        }
        Ok(())
    }
}

/// One copied (or, in a dry run, planned) file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copied {
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// Where it was written.
    pub to: Side,
    /// Its size in bytes.
    pub bytes: u64,
}

/// A conflict the [`ConflictPolicy`](crate::ConflictPolicy) decided (or, for a file
/// against a folder, the folder won). The losing version was moved, not deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// The side whose version both folders now hold.
    pub winner: Side,
    /// Where the losing version is kept, relative to the losing side's folder
    /// (`.jumelle/conflicts/<batch>/<path>`); for Windows with `store-dir` (ADR 0022), the
    /// absolute Windows path in the external store. Empty in a dry run.
    pub kept: String,
}

/// A file the sync deleted because the other side deleted it. It was moved, not unlinked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// The side where the sync deleted it.
    pub side: Side,
    /// Where the deleted version is kept, relative to that side's folder
    /// (`.jumelle/trash/<batch>/<path>`); for Windows with `store-dir` (ADR 0022), the
    /// absolute Windows path in the external store. Empty in a dry run.
    pub kept: String,
}

/// A file the sync renamed on one side because the other side renamed or moved it
/// (ADR 0012). No data was copied and nothing went to the trash: the same version is now
/// at `to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Moved {
    /// Tree-relative path it had, `/`-separated.
    pub from: String,
    /// Tree-relative path it has now.
    pub to: String,
    /// The side where the sync renamed it.
    pub side: Side,
}

/// A change the direction or the mode kept back (SPEC §4.1): it was detected and stays
/// queued until a round that may write `to` applies it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    /// Tree-relative path, `/`-separated (a file or a folder).
    pub path: String,
    /// The side it would be written to.
    pub to: Side,
}

/// Outcome of one sync.
#[derive(Debug, Default, Clone)]
#[non_exhaustive]
pub struct SyncReport {
    /// Files copied from WSL to Windows.
    pub to_windows: usize,
    /// Files copied from Windows to WSL.
    pub to_wsl: usize,
    /// Bytes copied from WSL to Windows.
    pub bytes_to_windows: u64,
    /// Bytes copied from Windows to WSL.
    pub bytes_to_wsl: u64,
    /// Every copied file (planned files in a dry run), sorted by path.
    pub copied: Vec<Copied>,
    /// Conflicts left unresolved: both versions are kept in place (policy
    /// [`Freeze`](crate::ConflictPolicy::Freeze), the first sync of a pair, or a
    /// resolution that could not be applied). Sorted.
    pub conflicts: Vec<String>,
    /// Conflicts decided by the policy in this sync, the losing version kept. Sorted.
    pub resolved: Vec<Resolved>,
    /// Files deleted because the other side deleted them (planned ones in a dry run).
    /// Sorted by path.
    pub deleted: Vec<Deleted>,
    /// Files deleted on the Windows side.
    pub deleted_windows: usize,
    /// Files deleted on the WSL side.
    pub deleted_wsl: usize,
    /// Files renamed because the other side renamed or moved them (planned ones in a dry
    /// run), sorted by `from`. A moved file is in neither [`copied`](Self::copied) nor
    /// [`deleted`](Self::deleted), and its bytes are not counted as copied.
    pub moved: Vec<Moved>,
    /// Files renamed on the Windows side.
    pub moved_windows: usize,
    /// Files renamed on the WSL side.
    pub moved_wsl: usize,
    /// Paths that could not be synced, with the reason. Sorted by path.
    pub skipped: Vec<Skipped>,
    /// Files seen in the Windows folder (after exclusions).
    pub windows_files: usize,
    /// Files seen in the WSL folder (after exclusions).
    pub wsl_files: usize,
    /// True if only part of the tree was scanned (a round triggered by change events).
    /// Then the counts and lists above concern that part only.
    pub targeted: bool,
    /// True if nothing was written because of [`SyncOptions::dry_run`](crate::SyncOptions::dry_run).
    pub dry_run: bool,
    /// Wall-clock duration of the sync.
    pub elapsed: Duration,
    /// The journal lot of this round (ADR 0016): the sequence number of its intent, when
    /// the agreed state is saved ([`SyncOptions::state_dir`](crate::SyncOptions::state_dir))
    /// and the round had actions to apply. `None` otherwise.
    pub lot: Option<u64>,
    /// The id of the lot of changes the mass-change guard held back in this sync (listed
    /// in [`skipped`](Self::skipped) as [`SkipReason::MassDeletion`] and
    /// [`SkipReason::MassOverwrite`]), to approve with `jumelle approve <id>` or
    /// [`Session::approve`](crate::Session::approve). `None` in a dry run, or when nothing
    /// was held.
    pub held_lot: Option<u64>,
    /// Changes the direction ([`SyncOptions::direction`](crate::SyncOptions::direction))
    /// kept back, sorted by side then path: detected and left queued for a round that
    /// allows them. They do not make a round unconverged: the direction was chosen. For a
    /// targeted round, within the scanned directories only.
    pub queued: Vec<Queued>,
    /// Folders a dry run would create or remove (they are not listed).
    pub(crate) planned_folders: usize,
}

impl SyncReport {
    /// True when, after this sync, both folders hold the same files (modulo exclusions and
    /// the direction): no unresolved conflict, nothing skipped, and in a dry run nothing
    /// to do. Conflicts the policy resolved do not count.
    pub fn is_converged(&self) -> bool {
        self.conflicts.is_empty()
            && self.skipped.is_empty()
            && (!self.dry_run
                || (self.copied.is_empty()
                    && self.deleted.is_empty()
                    && self.moved.is_empty()
                    && self.resolved.is_empty()
                    && self.planned_folders == 0))
    }
}

impl fmt::Display for SyncReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (copy, delete, rename) = if self.dry_run {
            ("would copy", "would delete", "would move")
        } else {
            ("copied", "deleted", "moved")
        };
        write!(
            f,
            "{copy} {} file(s) to Windows ({}), {} file(s) to WSL ({}); ",
            self.to_windows,
            human_bytes(self.bytes_to_windows),
            self.to_wsl,
            human_bytes(self.bytes_to_wsl),
        )?;
        if self.moved_windows + self.moved_wsl > 0 {
            write!(
                f,
                "{rename} {} on Windows, {} in WSL; ",
                self.moved_windows, self.moved_wsl
            )?;
        }
        if self.deleted_windows + self.deleted_wsl > 0 {
            write!(
                f,
                "{delete} {} on Windows, {} in WSL; ",
                self.deleted_windows, self.deleted_wsl
            )?;
        }
        if !self.resolved.is_empty() {
            write!(f, "{} conflict(s) resolved, ", self.resolved.len())?;
        }
        write!(
            f,
            "{} conflict(s), {} skipped, ",
            self.conflicts.len(),
            self.skipped.len(),
        )?;
        if !self.queued.is_empty() {
            let to_windows = self.queued.iter().filter(|q| q.to == Side::Windows).count();
            write!(
                f,
                "{} change(s) queued for Windows, {} for WSL, ",
                to_windows,
                self.queued.len() - to_windows
            )?;
        }
        write!(f, "in {:.2?}", self.elapsed)
    }
}

/// `text` made safe to print on a terminal. Control characters (C0, DEL and C1, which
/// start escape sequences), format characters (bidirectional controls, which reorder what
/// is shown; zero-width and invisible characters, which hide text; tag characters) and
/// the line and paragraph separators are replaced by `\u{..}`. A backslash that starts
/// `\u{` is written `\u{5c}`, so that text which merely looks like an escape cannot pass
/// for one: a `\u{1b}` on the screen always stands for a character that was replaced.
///
/// Use it on anything that may come from the WSL side, once, before printing it.
/// Escaping text twice escapes the backslashes of the first pass (`\u{1b}` becomes
/// `\u{5c}u{1b}`): still safe, but it no longer shows the original text.
pub fn printable(text: &str) -> Cow<'_, str> {
    if !text.chars().any(hostile) && !text.contains("\\u{") {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if hostile(c) || (c == '\\' && rest[1..].starts_with("u{")) {
            out.push_str(&format!("\\u{{{:x}}}", c as u32));
        } else {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    Cow::Owned(out)
}

/// True for the characters [`printable`] replaces and the safe JSON of `status.json`
/// escapes: control characters (C0, DEL and C1), the line and paragraph separators
/// (U+2028, U+2029), and the format characters (Unicode category Cf: bidirectional
/// controls, zero-width and word-joiner characters, the byte-order mark, invisible
/// operators, tag characters...).
pub(crate) fn hostile(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{180E}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{2064}'
                | '\u{2066}'..='\u{206F}'
                | '\u{FEFF}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0001}'
                | '\u{E0020}'..='\u{E007F}'
        )
}

/// Formats a byte count for humans (`1.5 MiB`).
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printable_neutralises_terminal_controls() {
        assert!(matches!(printable("src/main.rs"), Cow::Borrowed(_)));
        assert_eq!(printable("café 中文"), "café 中文");
        assert_eq!(printable("a\x1b]0;pwned\x07b"), r"a\u{1b}]0;pwned\u{7}b");
        assert_eq!(printable("x\u{9b}2Jy\r\n"), r"x\u{9b}2Jy\u{d}\u{a}");
        assert_eq!(printable("evil\u{202e}txt.exe"), r"evil\u{202e}txt.exe");
        // Text that is already terminal-safe is left alone, Windows paths included.
        assert!(matches!(
            printable(r"C:\Users\me\src\a.rs"),
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn printable_escapes_invisible_and_separator_characters() {
        for (raw, shown) in [
            ("a\u{200b}b", r"a\u{200b}b"),
            ("a\u{200d}b", r"a\u{200d}b"),
            ("a\u{2060}b\u{2064}", r"a\u{2060}b\u{2064}"),
            ("\u{feff}bom", r"\u{feff}bom"),
            ("mongolian\u{180e}", r"mongolian\u{180e}"),
            ("soft\u{ad}hyphen", r"soft\u{ad}hyphen"),
            ("tag\u{e0041}\u{e007f}", r"tag\u{e0041}\u{e007f}"),
            ("line\u{2028}para\u{2029}", r"line\u{2028}para\u{2029}"),
            ("iso\u{2066}late\u{2069}", r"iso\u{2066}late\u{2069}"),
        ] {
            assert_eq!(printable(raw), shown, "{raw:?}");
        }
    }

    #[test]
    fn printable_cannot_be_imitated_by_literal_escapes() {
        // A name that spells an escape is shown differently from a replaced character.
        let literal = printable(r"a\u{1b}b").into_owned();
        let real = printable("a\x1bb").into_owned();
        assert_eq!(real, r"a\u{1b}b");
        assert_eq!(literal, r"a\u{5c}u{1b}b");
        assert_ne!(literal, real);
        // Escaping twice stays safe; it shows the first escape's text.
        assert_eq!(printable(&real), r"a\u{5c}u{1b}b");
        // A backslash that does not start `\u{` is kept.
        assert_eq!(printable("a\\b\x07"), r"a\b\u{7}");
    }

    #[test]
    fn skipped_display_escapes_peer_strings() {
        let s = Skipped::new("a\x1b[2Jb", Side::Wsl, SkipReason::Io, "boom\x07");
        let shown = s.to_string();
        assert!(!shown.chars().any(char::is_control), "{shown:?}");
        assert!(shown.contains(r"a\u{1b}[2Jb") && shown.contains(r"boom\u{7}"));
    }
}
