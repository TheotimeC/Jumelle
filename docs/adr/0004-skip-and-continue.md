# Report unsyncable paths and continue

## Context

Version 0.1 aborted the whole sync on the first entry it could not handle: a symbolic
link, a FIFO, a hard link, a name Windows forbids (`a:b`, `CON`), a file locked by another
Windows program, a file growing while it was copied, two Linux names that differ only by
case, or a file on one side where the other has a folder. Real development trees contain
such entries all the time (`node_modules/.bin` and `.venv/bin` are full of symbolic links,
log files grow, editors lock files). One of them made every later sync fail, and the error
named a single path.

SPEC §4.2 already says: "any | target blocked (locked, unpublishable, special) | path
reported, others continue". I5 requires every non-converged path to be visible with a
machine-readable reason.

## Decision

Per-path problems never abort a sync. They become `Skipped { path, side, reason, detail }`
entries in `SyncReport::skipped`, with a stable `SkipReason` (`Symlink`, `Special`,
`HardLink`, `InvalidName`, `NonUtf8Name`, `TooLarge`, `Placeholder`, `CaseCollision`,
`TypeConflict`, `Changed`, `Exists`, `Io`). Nothing is written for a skipped path.

Only session-level failures are errors: unreadable root, broken stream, protocol mismatch,
invalid configuration, the entry limit (a guard against unexcluded huge trees).

Case collisions and file/folder conflicts are refused by the planner before any transfer,
in both directions, because creating one of them would make the pair impossible to
converge (for example `Docs/b` created on Linux next to `docs/a`).

A file whose bytes or size differ from the scan when it is transferred is not published
(`Changed`); the next sync retries it. A destination that appears between the scan and the
publication is left untouched (`Exists`).

## Consequences

- A sync completes in trees with links, special files and busy files.
- Callers decide what a skipped path means for them; the CLI exits with code 1 when a
  report is not converged.
- Tests assert reasons instead of errors (`tests/local.rs`, `tests/scenarios`).

## Alternatives

- Abort (0.1): safe but unusable on real trees.
- Silently ignore unsupported entries: violates I5.
- Follow symbolic links: violates I4 (confinement).
