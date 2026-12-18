//! The 0.2 planner and the helpers the reconciliation shares with it. Pure: no I/O.
//!
//! Rounds are decided by [`reconcile`](crate::reconcile) since the agreed state (ADR 0011).
//! [`plan`] is the 0.2 behaviour, kept (in tests) as the reference that a round without
//! agreed state must reproduce. It decides what to copy from two manifests:
//!
//! A file present on one side only is copied to the other, unless that would create a
//! path the destination cannot hold consistently:
//!
//! * a file where the destination has a folder, or below a destination file
//!   ([`SkipReason::TypeConflict`]);
//! * a path that differs only by letter case from one the destination already has, or
//!   from another file being copied ([`SkipReason::CaseCollision`]). Windows folders are
//!   case-insensitive; creating `Docs/a` next to `docs/b` on Linux would make the pair
//!   impossible to converge.
//!
//! A path present on both sides with different contents is a conflict and is left alone.
//!
//! A file is never copied to Windows at a [`Protection`] path (Jumelle's own settings):
//! the WSL side is untrusted and must not choose what the Windows side reads as settings
//! ([`SkipReason::Protected`]).

#[cfg(test)]
use crate::{Direction, Side, SkipReason, Skipped, scan::Manifest, tree::Version};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
#[cfg(test)]
use std::collections::HashSet;
use std::collections::{HashMap, VecDeque};
use std::io;

/// Paths that are never created on the Windows side.
pub(crate) struct Protection(Option<Gitignore>);

impl Protection {
    /// From gitignore patterns. Patterns and paths are both [`fold`]ed, so a WSL file
    /// named `JUMELLE.TOML` or `jumelle.toml` (or any spelling NTFS opens as the same
    /// file) is caught.
    pub(crate) fn new<S: AsRef<str>>(patterns: &[S]) -> io::Result<Self> {
        let mut builder = GitignoreBuilder::new("");
        builder
            .case_insensitive(true)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let mut any = false;
        for line in patterns {
            let line = line.as_ref();
            if line.trim().is_empty() {
                continue;
            }
            any = true;
            builder.add_line(None, &fold(line)).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("invalid protected pattern {line:?}: {e}"),
                )
            })?;
        }
        if !any {
            return Ok(Self(None));
        }
        builder
            .build()
            .map(|g| Self(Some(g)))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))
    }

    /// The pattern that matches exactly this tree-relative file (and what is below it).
    pub(crate) fn literal(path: &str) -> String {
        let path = path.replace('\\', "/");
        let path = path.trim_start_matches("./").trim_start_matches('/');
        let mut out = String::with_capacity(path.len() + 2);
        out.push('/');
        for c in path.chars() {
            if matches!(c, '\\' | '*' | '?' | '[' | ']' | ' ' | '!' | '#') {
                out.push('\\');
            }
            out.push(c);
        }
        out
    }

    /// True if `path` (a file) or one of its parent folders is protected.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.0
            .as_ref()
            .is_some_and(|g| g.matched_path_or_any_parents(fold(path), false).is_ignore())
    }
}

#[cfg(test)]
#[derive(Debug, Default)]
pub(crate) struct Plan {
    /// WSL -> Windows.
    pub pull: Vec<(String, Version)>,
    /// Windows -> WSL.
    pub push: Vec<(String, Version)>,
    pub conflicts: Vec<String>,
    pub skipped: Vec<Skipped>,
}

/// Approximates NTFS name comparison: per-character simple uppercase.
pub(crate) fn fold(s: &str) -> String {
    s.chars()
        .map(|c| {
            let mut up = c.to_uppercase();
            match (up.next(), up.next()) {
                (Some(u), None) => u,
                _ => c,
            }
        })
        .collect()
}

/// Proper ancestors of a path: `a/b/c` gives `a`, `a/b`.
pub(crate) fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(i, _)| &path[..i])
}

/// What already exists (or is about to) on one side, for collision checks.
#[cfg(test)]
struct Occupancy<'a> {
    files: &'a Manifest,
    dirs: HashSet<&'a str>,
    /// Folded path (file or directory) to its spelling.
    folded: HashMap<String, &'a str>,
}

#[cfg(test)]
impl<'a> Occupancy<'a> {
    fn new(files: &'a Manifest) -> Self {
        let mut dirs = HashSet::new();
        let mut folded = HashMap::new();
        for path in files.keys() {
            folded.entry(fold(path)).or_insert(path.as_str());
            for dir in ancestors(path) {
                if dirs.insert(dir) {
                    folded.entry(fold(dir)).or_insert(dir);
                }
            }
        }
        Self {
            files,
            dirs,
            folded,
        }
    }

    /// Why `path` cannot be created here, if it cannot.
    fn refuse(&self, path: &str) -> Option<(SkipReason, String)> {
        if self.dirs.contains(path) {
            return Some((
                SkipReason::TypeConflict,
                format!("{path} is a folder there"),
            ));
        }
        for dir in ancestors(path) {
            if self.files.contains_key(dir) {
                return Some((SkipReason::TypeConflict, format!("{dir} is a file there")));
            }
        }
        for prefix in ancestors(path).chain(std::iter::once(path)) {
            if let Some(existing) = self.folded.get(&fold(prefix))
                && *existing != prefix
            {
                return Some((
                    SkipReason::CaseCollision,
                    format!("{existing} already exists there"),
                ));
            }
        }
        None
    }
}

/// Plans one round. `windows` and `wsl` are the two manifests.
#[cfg(test)]
pub(crate) fn plan(
    windows: &Manifest,
    wsl: &Manifest,
    direction: Direction,
    protected: &Protection,
) -> Plan {
    let mut plan = Plan::default();
    for (path, a) in windows {
        if let Some(b) = wsl.get(path)
            && a != b
        {
            plan.conflicts.push(path.clone());
        }
    }
    copy(wsl, windows, Side::Windows, direction, protected, &mut plan);
    copy(
        windows,
        wsl,
        Side::Wsl,
        direction,
        &Protection(None),
        &mut plan,
    );
    plan.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    plan.pull = spread_folders(std::mem::take(&mut plan.pull));
    plan
}

/// Orders files so that consecutive ones are in different folders, keeping the order
/// within each folder.
///
/// Files are received in list order by a pool of writer threads. NTFS serializes
/// creations and renames inside one folder, so writers that all work in the same folder
/// (as they do in path order) mostly wait for each other: copying 10 000 files of real
/// source code to Windows took 28-32 s in path order and 24-27 s spread out, with a
/// quarter less kernel time. Linux folders do not show the effect, so only the files
/// going to Windows are reordered.
pub(crate) fn spread_folders<T>(items: Vec<(String, T)>) -> Vec<(String, T)> {
    let count = items.len();
    let mut slot: HashMap<String, usize> = HashMap::new();
    let mut folders: Vec<VecDeque<(String, T)>> = Vec::new();
    for item in items {
        let parent = item.0.rsplit_once('/').map_or("", |(parent, _)| parent);
        let index = match slot.get(parent) {
            Some(&index) => index,
            None => {
                slot.insert(parent.to_owned(), folders.len());
                folders.push(VecDeque::new());
                folders.len() - 1
            }
        };
        folders[index].push_back(item);
    }
    let mut spread = Vec::with_capacity(count);
    while !folders.is_empty() {
        folders.retain_mut(|files| match files.pop_front() {
            Some(file) => {
                spread.push(file);
                true
            }
            None => false,
        });
    }
    spread
}

/// Plans copies from `source` to `destination` (the side named `to`).
#[cfg(test)]
fn copy(
    source: &Manifest,
    destination: &Manifest,
    to: Side,
    direction: Direction,
    protected: &Protection,
    plan: &mut Plan,
) {
    if !direction.allows(to) {
        return;
    }
    let existing = Occupancy::new(destination);
    // Spellings accepted so far in this direction, to refuse `A/x` next to `a/y`.
    let mut accepted: HashMap<String, &str> = HashMap::new();
    for (path, version) in source {
        if destination.contains_key(path) {
            continue;
        }
        if protected.covers(path) {
            plan.skipped.push(Skipped::new(
                path.clone(),
                to,
                SkipReason::Protected,
                "create or edit it on the Windows side",
            ));
            continue;
        }
        let refusal = existing.refuse(path).or_else(|| {
            ancestors(path)
                .chain(std::iter::once(path.as_str()))
                .find_map(|prefix| match accepted.get(&fold(prefix)) {
                    Some(other) if *other != prefix => Some((
                        SkipReason::CaseCollision,
                        format!("{other} is copied in the same sync"),
                    )),
                    _ => None,
                })
        });
        match refusal {
            Some((reason, detail)) => {
                plan.skipped
                    .push(Skipped::new(path.clone(), to, reason, detail));
            }
            None => {
                for prefix in ancestors(path).chain(std::iter::once(path.as_str())) {
                    accepted.entry(fold(prefix)).or_insert(prefix);
                }
                let list = match to {
                    Side::Windows => &mut plan.pull,
                    Side::Wsl => &mut plan.push,
                };
                list.push((path.clone(), *version));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(n: u8) -> Version {
        Version {
            len: n as u64,
            hash: [n; 32],
        }
    }

    fn manifest(entries: &[(&str, u8)]) -> Manifest {
        entries
            .iter()
            .map(|(p, n)| (p.to_string(), v(*n)))
            .collect()
    }

    fn paths(list: &[(String, Version)]) -> Vec<&str> {
        list.iter().map(|(p, _)| p.as_str()).collect()
    }

    fn skips(plan: &Plan) -> Vec<(&str, Side, SkipReason)> {
        plan.skipped
            .iter()
            .map(|s| (s.path.as_str(), s.side, s.reason))
            .collect()
    }

    #[test]
    fn copies_missing_files_and_reports_conflicts() {
        let w = manifest(&[("same", 1), ("conflict", 1), ("only-windows", 2)]);
        let l = manifest(&[("same", 1), ("conflict", 2), ("dir/only-wsl", 3)]);
        let p = plan(&w, &l, Direction::Both, &Protection(None));
        assert_eq!(paths(&p.pull), ["dir/only-wsl"]);
        assert_eq!(paths(&p.push), ["only-windows"]);
        assert_eq!(p.conflicts, ["conflict"]);
        assert!(p.skipped.is_empty());
        assert!(
            plan(&w, &w, Direction::Both, &Protection(None))
                .pull
                .is_empty()
        );
    }

    #[test]
    fn direction_limits_copies() {
        let w = manifest(&[("a", 1)]);
        let l = manifest(&[("b", 2)]);
        let to_wsl = plan(&w, &l, Direction::ToWsl, &Protection(None));
        assert_eq!(
            (paths(&to_wsl.pull), paths(&to_wsl.push)),
            (vec![], vec!["a"])
        );
        let to_windows = plan(&w, &l, Direction::ToWindows, &Protection(None));
        assert_eq!(
            (paths(&to_windows.pull), paths(&to_windows.push)),
            (vec!["b"], vec![])
        );
    }

    #[test]
    fn type_conflicts_block_both_directions() {
        let w = manifest(&[("shape", 1)]);
        let l = manifest(&[("shape/child", 2)]);
        let p = plan(&w, &l, Direction::Both, &Protection(None));
        assert!(p.pull.is_empty() && p.push.is_empty());
        assert_eq!(
            skips(&p),
            [
                ("shape", Side::Wsl, SkipReason::TypeConflict),
                ("shape/child", Side::Windows, SkipReason::TypeConflict),
            ]
        );
    }

    #[test]
    fn case_collisions_are_refused_both_ways() {
        // Renamed with a different case on Windows: neither copy may be created.
        let w = manifest(&[("Readme.md", 1), ("docs/a", 1)]);
        let l = manifest(&[("README.md", 1), ("Docs/b", 2)]);
        let p = plan(&w, &l, Direction::Both, &Protection(None));
        assert!(p.pull.is_empty(), "{:?}", p.pull);
        assert!(p.push.is_empty(), "{:?}", p.push);
        assert_eq!(p.skipped.len(), 4);
        assert!(
            p.skipped
                .iter()
                .all(|s| s.reason == SkipReason::CaseCollision)
        );
    }

    #[test]
    fn case_variants_within_one_side_copy_only_once() {
        let w = manifest(&[]);
        let l = manifest(&[("Case", 1), ("case", 2), ("X/a", 3), ("x/b", 4)]);
        let p = plan(&w, &l, Direction::Both, &Protection(None));
        assert_eq!(paths(&p.pull), ["Case", "X/a"]);
        assert_eq!(
            skips(&p),
            [
                ("case", Side::Windows, SkipReason::CaseCollision),
                ("x/b", Side::Windows, SkipReason::CaseCollision),
            ]
        );
    }

    #[test]
    fn settings_files_are_never_copied_to_windows() {
        let protected = Protection::new(&[
            "jumelle.toml".to_owned(),
            Protection::literal(".jumelleignore"),
            Protection::literal("conf/my rules[1].txt"),
        ])
        .unwrap();
        let w = manifest(&[
            ("jumelle.toml", 1),
            ("conf/x", 1),
            ("other/jumelle.toml", 1),
        ]);
        let l = manifest(&[
            ("JUMELLE.toml", 2),         // case variant of a Windows file
            ("sub/Jumelle.Toml", 2),     // any depth
            (".JumelleIgnore", 2),       // only at the root...
            ("sub/.jumelleignore", 2),   // ...so this one is copied
            (".jumelle\u{131}gnore", 2), // dotless i: uppercases to I, like NTFS
            (".jumelleignore/inner", 2), // would turn the ignore file into a folder
            ("conf/MY RULES[1].txt", 2), // the literal pattern, another case
            ("conf/my rules1.txt", 2),   // not matched: [1] is not a class
            ("ok.txt", 2),
        ]);
        let p = plan(&w, &l, Direction::Both, &protected);
        assert_eq!(
            paths(&p.pull),
            ["conf/my rules1.txt", "ok.txt", "sub/.jumelleignore"]
        );
        let refused: Vec<_> = p
            .skipped
            .iter()
            .filter(|s| s.reason == SkipReason::Protected)
            .map(|s| s.side)
            .collect();
        assert_eq!(refused.len(), 6, "{:?}", p.skipped);
        assert!(refused.iter().all(|side| *side == Side::Windows));
        // Copies to WSL are not affected.
        assert_eq!(paths(&p.push), ["conf/x", "other/jumelle.toml"]);
    }

    #[test]
    fn literal_patterns_match_only_that_path() {
        assert_eq!(Protection::literal(".jumelleignore"), "/.jumelleignore");
        assert_eq!(Protection::literal(r"./a\b*"), r"/a/b\*");
        let p = Protection::new(&[Protection::literal("!x#")]).unwrap();
        assert!(p.covers("!X#") && !p.covers("d/!x#") && !p.covers("x"));
        assert!(!Protection::new::<&str>(&[]).unwrap().covers("anything"));
    }

    #[test]
    fn unicode_folding_matches_ntfs_for_common_letters() {
        assert_eq!(fold("café"), fold("CAFÉ"));
        assert_ne!(fold("straße"), fold("STRASSE"));
    }

    #[test]
    fn spreading_alternates_folders_and_keeps_each_folders_order() {
        let items: Vec<(String, ())> = ["a/1", "a/2", "a/3", "b/1", "top", "c/d/1", "c/d/2", "b/2"]
            .iter()
            .map(|p| (p.to_string(), ()))
            .collect();
        let spread: Vec<String> = spread_folders(items.clone())
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        assert_eq!(
            spread,
            ["a/1", "b/1", "top", "c/d/1", "a/2", "b/2", "c/d/2", "a/3"]
        );
        // Nothing lost or duplicated.
        let mut sorted = spread.clone();
        sorted.sort();
        let mut expected: Vec<String> = items.into_iter().map(|(p, _)| p).collect();
        expected.sort();
        assert_eq!(sorted, expected);
        assert!(spread_folders(Vec::<(String, ())>::new()).is_empty());
        let one: Vec<(String, ())> = vec![("x/1".into(), ()), ("x/2".into(), ())];
        assert_eq!(spread_folders(one.clone()), one);
    }

    #[test]
    fn files_for_windows_are_spread_across_folders() {
        let wsl = manifest(&[("a/1", 1), ("a/2", 2), ("b/1", 3), ("b/2", 4)]);
        let p = plan(&Manifest::new(), &wsl, Direction::Both, &Protection(None));
        assert_eq!(paths(&p.pull), ["a/1", "b/1", "a/2", "b/2"]);
    }
}
