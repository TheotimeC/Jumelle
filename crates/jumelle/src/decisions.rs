//! What waits for the user's decision (ADR 0017): deletions the mass-deletion guard held
//! back (a *held lot*, approved with `jumelle approve <lot-id>`) and conflicts frozen by
//! their policy (resolved with `jumelle resolve`). Pure: no I/O, no time;
//! [`crate::state`] reads and writes the file.
//!
//! Kept per folder pair, next to the agreed state, as `<pair>.decisions`, replaced
//! atomically (temporary file, flush, rename) only when its content changes:
//!
//! ```text
//! "JUMLDC\0" | version u8 (1) | u64 last lot id ever issued for the pair
//! | u8 held lot present (0 or 1)
//!   [ u64 lot id | u64 created (seconds since 1970, controller clock)
//!   | u64 paths | per path: u8 side (0 Windows, 1 WSL), u32 length, path,
//!                           state on Windows, state in WSL ]
//! | u64 frozen | per conflict: u32 length, path, Windows version (u64 length, hash),
//!                              WSL version, agreed state, u32 length, rule (UTF-8)
//! | BLAKE3 of everything above (32)
//! ```
//!
//! States are encoded as in the journal (`0` absent, `1` folder, `2` file + length +
//! hash). A damaged file reads as "nothing waiting" (approving then fails with "unknown
//! lot" and the next round holds the deletions again); a newer version is refused.
//!
//! Nothing here is ever trusted over the trees: approving re-checks every held path
//! against both scans, and resolving re-checks both versions of the frozen path.

use crate::{
    Side,
    journal::{Cursor, MAX_SEQ, Newer, State, agreed_state, put_path, put_state},
    reconcile::{Agreed, Entry},
    scan::Manifest,
    tree::Version,
};
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, SystemTime},
};

const PREFIX: &[u8; 7] = b"JUMLDC\x00";
/// The format this build writes, and the newest it reads.
pub(crate) const VERSION: u8 = 1;
/// Longest rule label kept.
const MAX_RULE: usize = 4096;

/// A deletion the guard held back: the side it would have happened on, and what both
/// sides held then (`[Windows, WSL]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldPath {
    pub side: Side,
    pub path: String,
    pub states: [State; 2],
}

/// The deletions one round held back. Its id is the journal sequence number of that
/// round's intent (ADR 0016's lot id).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeldLotRecord {
    pub id: u64,
    /// Seconds since 1970 on the controller's clock.
    pub created: u64,
    /// Sorted by side, then path.
    pub paths: Vec<HeldPath>,
}

/// A conflict left in place by its policy (`freeze`): both versions as reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrozenRecord {
    pub path: String,
    /// `[Windows, WSL]`.
    pub versions: [Version; 2],
    pub agreed: State,
    /// The rule that froze it, as shown to the user.
    pub rule: String,
}

impl FrozenRecord {
    /// A short id that names this conflict and both of its versions: it changes when
    /// either side changes.
    pub(crate) fn id(&self) -> String {
        let mut h = blake3::Hasher::new();
        h.update(&(self.path.len() as u64).to_le_bytes());
        h.update(self.path.as_bytes());
        for v in &self.versions {
            h.update(&v.len.to_le_bytes());
            h.update(&v.hash);
        }
        h.finalize().to_hex()[..16].to_owned()
    }

    /// Whether the conflict is still as reported, so that a resolve may apply: both sides
    /// hold the reported versions (each compared with the record, never with the other
    /// side's metadata) and the agreed state did not change for the path.
    pub(crate) fn still_holds(
        &self,
        windows: &Manifest,
        wsl: &Manifest,
        agreed: Option<&Agreed>,
    ) -> bool {
        let path = self.path.as_str();
        [windows.get(path), wsl.get(path)] == [Some(&self.versions[0]), Some(&self.versions[1])]
            && agreed.map(|a| agreed_state(a, path)) == Some(self.agreed)
    }
}

/// Everything waiting for the user, for one folder pair.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Decisions {
    /// The latest held lot; a newer one supersedes it.
    pub held: Option<HeldLotRecord>,
    pub frozen: BTreeMap<String, FrozenRecord>,
    /// The highest lot id ever given to held deletions on this pair (0: none). The
    /// journal never numbers a record at or below it again, even after losing records,
    /// so an id a report showed never names another lot.
    pub last_lot: u64,
}

/// Deletions the mass-deletion guard held back on one side (SPEC §8.6, ADR 0017), waiting
/// for approval: `jumelle approve <id>`, or [`Session::approve`](crate::Session::approve).
/// A round that holds other deletions makes a new lot, which supersedes this one.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeldLot {
    /// The lot id: the journal sequence number of the round that held the deletions
    /// (ADR 0016). A lot holding deletions on both sides is listed once per side.
    pub id: u64,
    /// Where the deletions would happen.
    pub side: Side,
    /// How many files.
    pub count: usize,
    /// When the round that held them ran (controller clock).
    pub created: SystemTime,
}

/// A conflict left in place by its policy (`freeze`), as the last round that looked at it
/// found it, waiting for `jumelle resolve <path> --keep windows|wsl` (or
/// [`Session::resolve`](crate::Session::resolve)).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrozenConflict {
    /// Names the path and both versions: it changes when either side changes.
    pub id: String,
    /// Tree-relative path, `/`-separated.
    pub path: String,
    /// Size of the Windows version.
    pub windows_size: u64,
    /// BLAKE3 of the Windows version, in hex.
    pub windows_hash: String,
    /// Size of the WSL version.
    pub wsl_size: u64,
    /// BLAKE3 of the WSL version, in hex.
    pub wsl_hash: String,
    /// The rule that froze it: `default (freeze)` or `rules[N] "pattern" (freeze)`.
    pub rule: String,
}

/// What waits for the user on a folder pair: frozen conflicts and held deletions.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PendingDecisions {
    /// Sorted by path.
    pub frozen: Vec<FrozenConflict>,
    /// At most one lot, listed once per side that holds deletions (Windows first).
    pub held: Vec<HeldLot>,
}

impl From<&Decisions> for PendingDecisions {
    fn from(d: &Decisions) -> Self {
        let hex = |h: &[u8; 32]| blake3::Hash::from_bytes(*h).to_hex().to_string();
        let frozen = d
            .frozen
            .values()
            .map(|f| FrozenConflict {
                id: f.id(),
                path: f.path.clone(),
                windows_size: f.versions[0].len,
                windows_hash: hex(&f.versions[0].hash),
                wsl_size: f.versions[1].len,
                wsl_hash: hex(&f.versions[1].hash),
                rule: f.rule.clone(),
            })
            .collect();
        let mut held = Vec::new();
        if let Some(lot) = &d.held {
            for side in [Side::Windows, Side::Wsl] {
                let count = lot.count(side);
                if count > 0 {
                    held.push(HeldLot {
                        id: lot.id,
                        side,
                        count,
                        created: SystemTime::UNIX_EPOCH
                            .checked_add(Duration::from_secs(lot.created))
                            .unwrap_or(SystemTime::UNIX_EPOCH),
                    });
                }
            }
        }
        Self { frozen, held }
    }
}

/// Approved deletions, by side and path, with what both sides held when they were held.
pub(crate) type Approved = HashMap<(Side, String), [State; 2]>;

impl HeldPath {
    /// The order of a lot's paths: side, then path.
    pub(crate) fn key(&self) -> (Side, &str) {
        (self.side, &self.path)
    }
}

impl HeldLotRecord {
    pub(crate) fn approved(&self) -> Approved {
        self.paths
            .iter()
            .map(|p| ((p.side, p.path.clone()), p.states))
            .collect()
    }

    /// How many deletions it holds on `side`.
    pub(crate) fn count(&self, side: Side) -> usize {
        self.paths.iter().filter(|p| p.side == side).count()
    }
}

/// What a round does to the held lot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldChange {
    /// Nothing held before or now (or a targeted round that held nothing): no change.
    Keep,
    /// The round held exactly the deletions of the current lot: it keeps its id.
    Same,
    /// The round held other deletions: a new lot supersedes the current one.
    New,
    /// A full round held nothing: the current lot is dropped.
    Clear,
}

/// The change a round makes to the held lot `current`, from the deletions it held (`now`,
/// sorted). A targeted round (`full` false) that holds nothing leaves the lot alone: it
/// did not look at the paths the lot names.
pub(crate) fn held_change(
    current: Option<&HeldLotRecord>,
    now: &[HeldPath],
    full: bool,
) -> HeldChange {
    match (current, now.is_empty()) {
        (Some(lot), false) if lot.paths == now => HeldChange::Same,
        (_, false) => HeldChange::New,
        (Some(_), true) if full => HeldChange::Clear,
        _ => HeldChange::Keep,
    }
}

/// Where a committed round decided, for [`Decisions::record_round`]: inside its scope (and
/// on the one path of a `jumelle resolve`), and not on a path its scans could not read.
pub(crate) struct Decided<'a> {
    /// The round's scope (`None`: a full round).
    pub scope: Option<&'a crate::scope::Scope>,
    /// The one path a `jumelle resolve` decides.
    pub only: Option<&'a str>,
    /// Paths the scans skipped (held at their agreed state by `hold_unreadable`, with
    /// everything below them; `""` holds the whole tree).
    unreadable: std::collections::BTreeSet<&'a str>,
}

impl<'a> Decided<'a> {
    pub(crate) fn new(
        scope: Option<&'a crate::scope::Scope>,
        only: Option<&'a str>,
        unreadable: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        Self {
            scope,
            only,
            unreadable: (unreadable.into_iter())
                .map(|p| p.trim_end_matches('/'))
                .collect(),
        }
    }

    /// True if the round decided `path`: a frozen record there is replaced by what the
    /// round found (or dropped). A path held unreadable was not looked at: its record
    /// stays, as a hostile peer could otherwise erase it by reporting a skip.
    pub(crate) fn covers(&self, path: &str) -> bool {
        self.scope.is_none_or(|s| s.covers(path))
            && self.only.is_none_or(|o| o == path)
            && !self.held_unreadable(path)
    }

    fn held_unreadable(&self, path: &str) -> bool {
        if self.unreadable.is_empty() {
            return false;
        }
        self.unreadable.contains("")
            || self.unreadable.contains(path)
            || (path.match_indices('/')).any(|(i, _)| self.unreadable.contains(&path[..i]))
    }
}

impl Decisions {
    /// The held lot `lot` names, if it is the one waiting for approval; otherwise why not
    /// (unknown, applied, or superseded by a newer lot), naming the lot that waits. The
    /// rule of `jumelle approve <lot>`, shared by the session and the simulation.
    pub(crate) fn waiting_lot(&self, lot: u64) -> Result<&HeldLotRecord, String> {
        match &self.held {
            Some(h) if h.id == lot => Ok(h),
            waiting => Err(format!(
                "lot {lot} is not waiting for approval (unknown, already applied or \
                 superseded by a newer sync); {}",
                match waiting {
                    Some(h) => format!(
                        "the lot waiting for approval is {} ({} deletion(s) on Windows, {} \
                         in WSL)",
                        h.id,
                        h.count(Side::Windows),
                        h.count(Side::Wsl)
                    ),
                    None => "no deletions are waiting for approval".to_owned(),
                }
            )),
        }
    }

    /// Records what a committed round decided, after its commit: the change to the held
    /// lot and the frozen conflicts of `actions` where the round decided (`decided`). True
    /// if anything changed. The one place both the session and the simulation do it.
    pub(crate) fn record_round(
        &mut self,
        rules: &crate::conflict_rules::Rules,
        actions: &crate::reconcile::Actions,
        held: HeldChange,
        new_id: impl FnOnce() -> u64,
        created: u64,
        decided: &Decided<'_>,
    ) -> bool {
        let frozen: Vec<FrozenRecord> = (actions.frozen.iter())
            .map(|f| FrozenRecord {
                path: f.path.clone(),
                versions: f.versions,
                agreed: f.agreed,
                rule: rules.label(f.rule),
            })
            .collect();
        self.record(held, &actions.held, new_id, created, frozen, |path| {
            decided.covers(path)
        })
    }

    /// Records what a committed round decided: the change to the held lot (`held`, with
    /// the deletions it held and the id a new lot takes) and the frozen conflicts it found
    /// where it decided (see [`update_frozen`](Self::update_frozen)). True if anything
    /// changed. The session and the simulation share it.
    pub(crate) fn record(
        &mut self,
        held: HeldChange,
        held_now: &[HeldPath],
        new_id: impl FnOnce() -> u64,
        created: u64,
        frozen: Vec<FrozenRecord>,
        decided: impl Fn(&str) -> bool,
    ) -> bool {
        let mut changed = false;
        match held {
            HeldChange::New => {
                let id = new_id();
                self.held = Some(HeldLotRecord {
                    id,
                    created,
                    paths: held_now.to_vec(),
                });
                self.last_lot = self.last_lot.max(id);
                changed = true;
            }
            HeldChange::Clear => {
                self.held = None;
                changed = true;
            }
            HeldChange::Same | HeldChange::Keep => {}
        }
        self.update_frozen(frozen, decided) || changed
    }

    /// Records the frozen conflicts a round found: every frozen path that the round
    /// decided (`decided(path)`) is replaced by what it found now. True if anything
    /// changed.
    pub(crate) fn update_frozen(
        &mut self,
        now: Vec<FrozenRecord>,
        decided: impl Fn(&str) -> bool,
    ) -> bool {
        let before = self.frozen.clone();
        self.frozen.retain(|path, _| !decided(path));
        for f in now {
            self.frozen.insert(f.path.clone(), f);
        }
        before != self.frozen
    }

    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(64);
        out.extend_from_slice(PREFIX);
        out.push(VERSION);
        out.extend_from_slice(&self.last_lot.to_le_bytes());
        match &self.held {
            None => out.push(0),
            Some(lot) => {
                out.push(1);
                out.extend_from_slice(&lot.id.to_le_bytes());
                out.extend_from_slice(&lot.created.to_le_bytes());
                out.extend_from_slice(&(lot.paths.len() as u64).to_le_bytes());
                for p in &lot.paths {
                    out.push(match p.side {
                        Side::Windows => 0,
                        Side::Wsl => 1,
                    });
                    put_path(&mut out, &p.path);
                    put_state(&mut out, p.states[0]);
                    put_state(&mut out, p.states[1]);
                }
            }
        }
        out.extend_from_slice(&(self.frozen.len() as u64).to_le_bytes());
        for f in self.frozen.values() {
            put_path(&mut out, &f.path);
            for v in &f.versions {
                out.extend_from_slice(&v.len.to_le_bytes());
                out.extend_from_slice(&v.hash);
            }
            put_state(&mut out, f.agreed);
            let rule = truncated(&f.rule);
            out.extend_from_slice(&(rule.len() as u32).to_le_bytes());
            out.extend_from_slice(rule.as_bytes());
        }
        let checksum = *blake3::hash(&out).as_bytes();
        out.extend_from_slice(&checksum);
        out
    }

    /// Reads a decisions file. `Ok(None)` if it is damaged or not such a file; an error
    /// only for a newer format version (checked before the checksum).
    pub(crate) fn decode(bytes: &[u8]) -> Result<Option<Self>, Newer> {
        if let Some(head) = bytes.get(..8)
            && head[..7] == PREFIX[..]
            && head[7] > VERSION
        {
            return Err(Newer {
                version: head[7],
                supported: VERSION,
            });
        }
        Ok(decode_known(bytes))
    }
}

/// `rule` cut to [`MAX_RULE`] bytes at a character boundary.
fn truncated(rule: &str) -> &str {
    if rule.len() <= MAX_RULE {
        return rule;
    }
    let mut end = MAX_RULE;
    while !rule.is_char_boundary(end) {
        end -= 1;
    }
    &rule[..end]
}

fn decode_known(bytes: &[u8]) -> Option<Decisions> {
    let (body, checksum) = bytes.split_at_checked(bytes.len().checked_sub(32)?)?;
    if blake3::hash(body).as_bytes() != checksum {
        return None;
    }
    let mut r = Cursor(body);
    if r.take(7)? != PREFIX || r.u8()? != VERSION {
        return None;
    }
    let last_lot = r.u64()?;
    if last_lot > MAX_SEQ {
        return None;
    }
    let held = match r.u8()? {
        0 => None,
        1 => {
            let id = r.u64()?;
            let created = r.u64()?;
            let n = r.count()?;
            let mut paths = Vec::new();
            for _ in 0..n {
                let side = match r.u8()? {
                    0 => Side::Windows,
                    1 => Side::Wsl,
                    _ => return None,
                };
                let path = r.path()?;
                let states = [r.state()?, r.state()?];
                // A held deletion is of a file that side holds.
                let held_file = match side {
                    Side::Windows => states[0],
                    Side::Wsl => states[1],
                };
                if !matches!(held_file, Some(Entry::File(_))) {
                    return None;
                }
                paths.push(HeldPath { side, path, states });
            }
            // Sorted and without duplicates, as written; numbered like the journal.
            if id == 0 || id > last_lot || paths.windows(2).any(|w| w[0].key() >= w[1].key()) {
                return None;
            }
            Some(HeldLotRecord { id, created, paths })
        }
        _ => return None,
    };
    let mut frozen = BTreeMap::new();
    for _ in 0..r.count()? {
        let path = r.path()?;
        let versions = [r.version()?, r.version()?];
        let agreed = r.state()?;
        let len = u32::from_le_bytes(r.array()?) as usize;
        if len > MAX_RULE {
            return None;
        }
        let rule = std::str::from_utf8(r.take(len)?).ok()?.to_owned();
        let record = FrozenRecord {
            path: path.clone(),
            versions,
            agreed,
            rule,
        };
        // Sorted and without duplicates, as written: what decodes encodes back the same.
        if frozen
            .last_key_value()
            .is_some_and(|(last, _): (&String, _)| *last >= path)
        {
            return None;
        }
        frozen.insert(path, record);
    }
    if !r.0.is_empty() {
        return None;
    }
    Some(Decisions {
        held,
        frozen,
        last_lot,
    })
}

/// A file of every kind of content: for tests and the fuzz seeds.
#[cfg(any(test, feature = "fuzzing"))]
pub(crate) fn sample() -> Decisions {
    let v = |n: u8| Version {
        len: u64::from(n),
        hash: [n; 32],
    };
    let file = |n: u8| Some(Entry::File(v(n)));
    let frozen = FrozenRecord {
        path: "a/clash.txt".into(),
        versions: [v(2), v(3)],
        agreed: file(1),
        rule: "default (freeze)".into(),
    };
    Decisions {
        last_lot: 42,
        held: Some(HeldLotRecord {
            id: 42,
            created: 1_800_000_000,
            paths: vec![
                HeldPath {
                    side: Side::Windows,
                    path: "x".into(),
                    states: [file(4), None],
                },
                HeldPath {
                    side: Side::Wsl,
                    path: "d/y".into(),
                    states: [Some(Entry::Dir), file(5)],
                },
            ],
        }),
        frozen: [(frozen.path.clone(), frozen)].into_iter().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(n: u8) -> Version {
        Version {
            len: u64::from(n),
            hash: [n; 32],
        }
    }

    fn file(n: u8) -> State {
        Some(Entry::File(v(n)))
    }

    #[test]
    fn round_trip_and_damage() {
        let d = sample();
        let bytes = d.encode();
        assert_eq!(Decisions::decode(&bytes), Ok(Some(d.clone())));
        assert_eq!(
            Decisions::decode(&Decisions::default().encode()),
            Ok(Some(Decisions::default()))
        );
        for cut in 0..bytes.len() {
            assert_eq!(Decisions::decode(&bytes[..cut]), Ok(None), "cut at {cut}");
        }
        let mut flipped = bytes.clone();
        flipped[20] ^= 1;
        assert_eq!(Decisions::decode(&flipped), Ok(None));
        let mut newer = bytes;
        newer[7] = VERSION + 1;
        assert!(
            Decisions::decode(&newer).is_err(),
            "a newer format is refused"
        );
    }

    #[test]
    fn invalid_contents_behind_a_valid_checksum_are_refused() {
        let seal = |mut body: Vec<u8>| {
            body.truncate(body.len() - 32);
            let c = *blake3::hash(&body).as_bytes();
            body.extend_from_slice(&c);
            body
        };
        // A held "deletion" of a file the side does not hold.
        let mut d = sample();
        if let Some(lot) = &mut d.held {
            lot.paths[0].states = [None, file(4)];
        }
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        // Unsorted paths.
        let mut d = sample();
        if let Some(lot) = &mut d.held {
            lot.paths.reverse();
        }
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        // A lot numbered past the last lot id.
        let mut d = sample();
        d.last_lot = 41;
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        let mut d = sample();
        d.last_lot = u64::MAX;
        if let Some(lot) = &mut d.held {
            lot.id = u64::MAX;
        }
        assert_eq!(
            Decisions::decode(&seal(d.encode())),
            Ok(None),
            "no overflow"
        );
        // A path the tree parser refuses.
        let mut d = sample();
        if let Some(lot) = &mut d.held {
            lot.paths[0].path = "../x".into();
        }
        assert_eq!(Decisions::decode(&seal(d.encode())), Ok(None));
        // Frozen conflicts out of order or repeated (found by fuzzing: such a file
        // decoded, then encoded back to other bytes).
        let only = |path: &str| {
            let record = FrozenRecord {
                path: path.into(),
                versions: [v(2), v(3)],
                agreed: file(1),
                rule: "default (freeze)".into(),
            };
            let d = Decisions {
                frozen: [(path.to_owned(), record)].into_iter().collect(),
                ..Decisions::default()
            };
            let bytes = d.encode();
            // Header, last lot, no held lot, count: then the record, then the checksum.
            bytes[8 + 8 + 1 + 8..bytes.len() - 32].to_vec()
        };
        let mut both = Decisions::default().encode();
        both.truncate(8 + 8 + 1);
        both.extend_from_slice(&2u64.to_le_bytes());
        let sorted = [only("a"), only("b")].concat();
        let well_formed = seal([both.clone(), sorted, vec![0; 32]].concat());
        let decoded = Decisions::decode(&well_formed).unwrap().unwrap();
        assert_eq!(decoded.encode(), well_formed);
        for records in [[only("b"), only("a")], [only("a"), only("a")]] {
            let bytes = seal([both.clone(), records.concat(), vec![0; 32]].concat());
            assert_eq!(Decisions::decode(&bytes), Ok(None));
        }
    }

    #[test]
    fn the_frozen_id_names_both_versions() {
        let d = sample();
        let f = &d.frozen["a/clash.txt"];
        let mut other = f.clone();
        assert_eq!(other.id(), f.id());
        other.versions[1] = v(9);
        assert_ne!(other.id(), f.id());
        assert_eq!(f.id().len(), 16);
    }

    #[test]
    fn held_changes() {
        let d = sample();
        let lot = d.held.as_ref().unwrap();
        assert_eq!(held_change(Some(lot), &lot.paths, true), HeldChange::Same);
        assert_eq!(
            held_change(Some(lot), &lot.paths[..1], false),
            HeldChange::New
        );
        assert_eq!(held_change(None, &lot.paths, false), HeldChange::New);
        assert_eq!(held_change(Some(lot), &[], false), HeldChange::Keep);
        assert_eq!(held_change(Some(lot), &[], true), HeldChange::Clear);
        assert_eq!(held_change(None, &[], true), HeldChange::Keep);
    }

    #[test]
    fn frozen_conflicts_are_replaced_where_the_round_decided() {
        let mut d = sample();
        assert!(!d.update_frozen(Vec::new(), |p| p.starts_with("elsewhere/")));
        assert!(d.update_frozen(Vec::new(), |_| true));
        assert!(d.frozen.is_empty());
        let f = sample().frozen.into_values().next().unwrap();
        assert!(d.update_frozen(vec![f.clone()], |_| true));
        assert!(!d.update_frozen(vec![f], |_| true));
    }

    #[test]
    fn paths_held_unreadable_are_not_decided() {
        let full = Decided::new(None, None, ["a/b/", "c"]);
        for (path, decided) in [
            ("a/b", false),
            ("a/b/c", false),
            ("a/bc", true),
            ("a", true),
            ("c", false),
            ("c/d/e", false),
            ("cd", true),
            ("x", true),
        ] {
            assert_eq!(full.covers(path), decided, "{path}");
        }
        assert!(!Decided::new(None, None, [""]).covers("anything/at/all"));
        let resolve = Decided::new(None, Some("x"), std::iter::empty());
        assert!(resolve.covers("x") && !resolve.covers("y"));
        let mut scope = crate::scope::Scope::default();
        scope.add_shallow("s");
        let scoped = Decided::new(Some(&scope), None, ["s/held"]);
        assert!(scoped.covers("s/f") && !scoped.covers("s/held") && !scoped.covers("t/f"));
    }

    #[test]
    fn approve_must_name_the_waiting_lot() {
        let mut d = sample();
        let id = d.held.as_ref().unwrap().id;
        assert_eq!(d.waiting_lot(id).map(|h| h.id), Ok(id));
        let why = d.waiting_lot(id + 1).unwrap_err();
        assert!(why.contains(&format!("is {id} (")), "{why}");
        d.held = None;
        let why = d.waiting_lot(id).unwrap_err();
        assert!(why.contains("no deletions are waiting"), "{why}");
    }
}
