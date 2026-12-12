# Preserve every version displaced by twinsync

## Context

An editor can create a file before a cycle and remove it before either endpoint scans it.
The controller cannot recover those bytes. During apply, the file that occupied a path
at scan time can also differ from the file twinsync is about to replace.

## Decision

I1 covers every version twinsync itself replaces or deletes. The executor must establish
durable recovery of the displaced bytes before committing the change. If it cannot, it
leaves the target in place and reports the path as blocked. The rule applies to both
endpoints, including conflict resolution, restore, type changes and replay of intents.
ADR 0001 defines the retention destination for displaced beta versions.

## Consequences

Preserving the scan hash alone is insufficient. Real filesystem contract tests must race
an editor save against apply and verify recovered file contents after restart. A failed
preservation operation must not advance the agreed state.

## Alternatives

Recovering every version present at cycle start would require consistent snapshots or
coordination with all writers. Those deployment requirements fall outside v1.
