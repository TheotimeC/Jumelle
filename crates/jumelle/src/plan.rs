//! Decides what to copy from two manifests. Pure: no I/O.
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

use crate::{Direction, Side, SkipReason, Skipped, scan::Manifest, tree::Version};
use std::collections::{HashMap, HashSet};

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
fn fold(s: &str) -> String {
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
fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(move |(i, _)| &path[..i])
}

/// What already exists (or is about to) on one side, for collision checks.
struct Occupancy<'a> {
    files: &'a Manifest,
    dirs: HashSet<&'a str>,
    /// Folded path (file or directory) to its spelling.
    folded: HashMap<String, &'a str>,
}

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
            if let Some(existing) = self.folded.get(&fold(prefix)) {
                if *existing != prefix {
                    return Some((
                        SkipReason::CaseCollision,
                        format!("{existing} already exists there"),
                    ));
                }
            }
        }
        None
    }
}

/// Plans one round. `windows` and `wsl` are the two manifests.
pub(crate) fn plan(windows: &Manifest, wsl: &Manifest, direction: Direction) -> Plan {
    let mut plan = Plan::default();
    for (path, a) in windows {
        if let Some(b) = wsl.get(path) {
            if a != b {
                plan.conflicts.push(path.clone());
            }
        }
    }
    copy(wsl, windows, Side::Windows, direction, &mut plan);
    copy(windows, wsl, Side::Wsl, direction, &mut plan);
    plan.skipped.sort_by(|a, b| a.path.cmp(&b.path));
    plan
}

/// Plans copies from `source` to `destination` (the side named `to`).
fn copy(
    source: &Manifest,
    destination: &Manifest,
    to: Side,
    direction: Direction,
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
        let p = plan(&w, &l, Direction::Both);
        assert_eq!(paths(&p.pull), ["dir/only-wsl"]);
        assert_eq!(paths(&p.push), ["only-windows"]);
        assert_eq!(p.conflicts, ["conflict"]);
        assert!(p.skipped.is_empty());
        assert!(plan(&w, &w, Direction::Both).pull.is_empty());
    }

    #[test]
    fn direction_limits_copies() {
        let w = manifest(&[("a", 1)]);
        let l = manifest(&[("b", 2)]);
        let to_wsl = plan(&w, &l, Direction::ToWsl);
        assert_eq!(
            (paths(&to_wsl.pull), paths(&to_wsl.push)),
            (vec![], vec!["a"])
        );
        let to_windows = plan(&w, &l, Direction::ToWindows);
        assert_eq!(
            (paths(&to_windows.pull), paths(&to_windows.push)),
            (vec!["b"], vec![])
        );
    }

    #[test]
    fn type_conflicts_block_both_directions() {
        let w = manifest(&[("shape", 1)]);
        let l = manifest(&[("shape/child", 2)]);
        let p = plan(&w, &l, Direction::Both);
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
        let p = plan(&w, &l, Direction::Both);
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
        let p = plan(&w, &l, Direction::Both);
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
    fn unicode_folding_matches_ntfs_for_common_letters() {
        assert_eq!(fold("café"), fold("CAFÉ"));
        assert_ne!(fold("straße"), fold("STRASSE"));
    }
}
