#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Entry {
    Directory,
    File([u8; 32]),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Alpha,
    Beta,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    AlphaWins,
    BetaWins,
    Freeze,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Disposition {
    Trash,
    Conflicts,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Agreed,
    Frozen,
    Apply { source: Side, preserve: Disposition },
}

/// Accepts verified observations only. An absent observation means confirmed absence.
pub fn decide(
    base: Option<Entry>,
    alpha: Option<Entry>,
    beta: Option<Entry>,
    policy: Policy,
) -> Decision {
    use Decision::*;
    use Disposition::*;
    use Side::*;
    if alpha == beta {
        return Agreed;
    }
    let (source, preserve) = match (alpha, beta) {
        (Some(Entry::Directory), Some(Entry::File(_))) => (Alpha, Conflicts),
        (Some(Entry::File(_)), Some(Entry::Directory)) => (Beta, Conflicts),
        _ if base == beta => (Alpha, Trash),
        _ if base == alpha => (Beta, Trash),
        (None, _) => (Beta, Trash),
        (_, None) => (Alpha, Trash),
        _ => match policy {
            Policy::AlphaWins => (Alpha, Conflicts),
            Policy::BetaWins => (Beta, Conflicts),
            Policy::Freeze => return Frozen,
        },
    };
    Apply { source, preserve }
}
