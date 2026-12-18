//! Per-path conflict rules (SPEC §4.3, ADR 0017). Pure: no I/O.
//!
//! An ordered list of gitignore-style patterns, each with a [`Policy`]. For a conflict at
//! a path the **first** rule whose pattern matches decides; the session default applies
//! when none does. Patterns are matched like the exclusions: case-insensitively (as NTFS
//! compares names), and a pattern that matches a folder covers every file below it
//! (`generated/` and `generated/**` both cover `generated/a/b.rs`). Matching is done by
//! the `ignore` crate, one matcher per rule, never by hand.
//!
//! Negated patterns (`!x`) are refused: in an ordered, first-match list they could only
//! mean "this rule never matches", which is a mistake rather than a rule.
//!
//! The rules come from the Windows side only (`jumelle.toml` or the library options):
//! the WSL side never chooses settings (ADR 0007), and `jumelle.toml` is protected.
//!
//! A `jumelle resolve` adds an override for one path ([`Rules::resolve`]), checked before
//! the rules.

use crate::{plan::fold, reconcile::Policy};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::{collections::HashMap, io};

/// Which rule decided a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    /// No rule matched: the session default.
    Default,
    /// The rule at this index (0-based) of the configured list.
    Pattern(usize),
    /// A `jumelle resolve` of this path.
    Resolve,
}

/// The conflict policy of every path of a round.
#[derive(Clone)]
pub(crate) struct Rules {
    default: Policy,
    patterns: Vec<(Gitignore, Policy, String)>,
    resolve: HashMap<String, Policy>,
}

impl Rules {
    /// The `default` policy and the ordered `(pattern, policy)` rules.
    pub(crate) fn new<S: AsRef<str>>(default: Policy, rules: &[(S, Policy)]) -> io::Result<Self> {
        let mut patterns = Vec::with_capacity(rules.len());
        for (i, (pattern, policy)) in rules.iter().enumerate() {
            let pattern = pattern.as_ref();
            patterns.push((matcher(i, pattern)?, *policy, pattern.to_owned()));
        }
        Ok(Self {
            default,
            patterns,
            resolve: HashMap::new(),
        })
    }

    /// Decides the conflict at `path` (exact tree path) by `policy`, before any rule.
    pub(crate) fn resolve(mut self, path: &str, policy: Policy) -> Self {
        self.resolve.insert(path.to_owned(), policy);
        self
    }

    /// The policy for a conflict at `path`, and the rule that chose it.
    pub(crate) fn decide(&self, path: &str) -> (Policy, Rule) {
        if let Some(policy) = self.resolve.get(path) {
            return (*policy, Rule::Resolve);
        }
        if !self.patterns.is_empty() {
            let folded = fold(path);
            for (i, (matcher, policy, _)) in self.patterns.iter().enumerate() {
                if matcher
                    .matched_path_or_any_parents(&folded, false)
                    .is_ignore()
                {
                    return (*policy, Rule::Pattern(i));
                }
            }
        }
        (self.default, Rule::Default)
    }

    /// How `rule` is shown in reports and in the conflicts log: `default (alpha-wins)`,
    /// `rules[0] "generated/**" (beta-wins)`, `resolve (alpha-wins)`.
    pub(crate) fn label(&self, rule: Rule) -> String {
        match rule {
            Rule::Default => format!("default ({})", self.default.name()),
            Rule::Pattern(i) => match self.patterns.get(i) {
                Some((_, policy, pattern)) => {
                    format!("rules[{i}] {pattern:?} ({})", policy.name())
                }
                None => format!("rules[{i}]"),
            },
            Rule::Resolve => "resolve".to_owned(),
        }
    }
}

fn matcher(index: usize, pattern: &str) -> io::Result<Gitignore> {
    let bad = |why: String| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("conflict rule {index} ({pattern:?}): {why}"),
        )
    };
    let line = pattern.trim();
    if line.is_empty() {
        return Err(bad("empty pattern".into()));
    }
    if line.starts_with('!') {
        return Err(bad(
            "negated patterns mean nothing in an ordered list where the first match wins; \
             put a more specific rule first instead"
                .into(),
        ));
    }
    if line.starts_with('#') {
        return Err(bad(
            "a pattern starting with # is a comment in gitignore syntax; write \\# for a \
             name that starts with #"
                .into(),
        ));
    }
    let mut builder = GitignoreBuilder::new("");
    builder
        .case_insensitive(true)
        .map_err(|e| bad(e.to_string()))?;
    builder
        .add_line(None, &fold(line))
        .map_err(|e| bad(e.to_string()))?;
    builder.build().map_err(|e| bad(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rules(list: &[(&str, Policy)]) -> Rules {
        Rules::new(Policy::AlphaWins, list).unwrap()
    }

    #[test]
    fn the_first_matching_rule_wins_and_the_default_applies_otherwise() {
        let r = rules(&[
            ("generated/**", Policy::BetaWins),
            ("*.lock", Policy::Freeze),
            ("generated/keep.lock", Policy::AlphaWins),
        ]);
        assert_eq!(
            r.decide("generated/a/b.rs"),
            (Policy::BetaWins, Rule::Pattern(0))
        );
        // Rule 0 comes first: rule 2 never decides this path.
        assert_eq!(
            r.decide("generated/keep.lock"),
            (Policy::BetaWins, Rule::Pattern(0))
        );
        assert_eq!(
            r.decide("deep/Cargo.lock"),
            (Policy::Freeze, Rule::Pattern(1))
        );
        assert_eq!(r.decide("src/main.rs"), (Policy::AlphaWins, Rule::Default));
        assert_eq!(r.label(Rule::Default), "default (alpha-wins)");
        assert_eq!(r.label(Rule::Pattern(1)), r#"rules[1] "*.lock" (freeze)"#);
    }

    #[test]
    fn patterns_follow_gitignore_syntax_case_insensitively() {
        let r = rules(&[
            ("/top.txt", Policy::Freeze),
            ("build/", Policy::BetaWins),
            ("docs/*.md", Policy::Freeze),
        ]);
        assert_eq!(r.decide("top.txt").0, Policy::Freeze);
        assert_eq!(r.decide("TOP.TXT").0, Policy::Freeze, "NTFS-like matching");
        assert_eq!(
            r.decide("sub/top.txt").0,
            Policy::AlphaWins,
            "anchored at the root"
        );
        assert_eq!(
            r.decide("build/out/x.o").0,
            Policy::BetaWins,
            "a folder rule covers what is below"
        );
        assert_eq!(r.decide("a/build/x").0, Policy::BetaWins);
        assert_eq!(
            r.decide("build").0,
            Policy::AlphaWins,
            "folder-only pattern"
        );
        assert_eq!(r.decide("docs/a.md").0, Policy::Freeze);
        assert_eq!(r.decide("docs/sub/a.md").0, Policy::AlphaWins);
    }

    #[test]
    fn a_resolve_comes_before_every_rule() {
        let r = rules(&[("*", Policy::Freeze)]).resolve("a/b", Policy::BetaWins);
        assert_eq!(r.decide("a/b"), (Policy::BetaWins, Rule::Resolve));
        assert_eq!(r.decide("a/c"), (Policy::Freeze, Rule::Pattern(0)));
    }

    #[test]
    fn bad_patterns_are_refused_with_their_index() {
        for bad in ["", "   ", "!keep.txt", "# comment"] {
            let e = Rules::new(
                Policy::AlphaWins,
                &[("ok", Policy::Freeze), (bad, Policy::Freeze)],
            )
            .err()
            .unwrap_or_else(|| panic!("{bad:?} accepted"));
            assert!(e.to_string().contains("conflict rule 1"), "{e}");
        }
        assert!(Rules::new(Policy::AlphaWins, &[("\\#hash", Policy::Freeze)]).is_ok());
    }
}
