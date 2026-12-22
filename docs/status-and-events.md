# `status.json` and `events.jsonl`

What a Jumelle session is doing, for UIs, scripts and integrations (SPEC §12.3, ADR 0018).
Both files are **stable interfaces**: their schema changes only as described in
[Evolution](#evolution), and any change needs an ADR.

- [Where the files are](#where-the-files-are)
- [Reading them safely](#reading-them-safely)
- [`status.json`](#statusjson)
- [How `state` is derived](#how-state-is-derived)
- [`jumelle status`](#jumelle-status)
- [`events.jsonl`](#eventsjsonl)
- [Evolution](#evolution)
- [Examples](#examples)

## Where the files are

Next to the pair's agreed state, in the controller's state folder, never inside a synced
folder:

| File | Path |
|---|---|
| status | `%LOCALAPPDATA%\jumelle\state\<pair>.status.json` |
| events | `%LOCALAPPDATA%\jumelle\state\<pair>.events.jsonl` |
| rotated events | `<pair>.events.1.jsonl` (newest) … `<pair>.events.<keep>.jsonl` (oldest) |

`<pair>` is the same 32-hex-digit name as `<pair>.state` and `<pair>.journal`: a hash of
the Windows folder (its real path), the Linux folder as configured and the distribution.
`jumelle status --json` prints the path as `status_file` (so does `jumelle session list
--json`, for each session).

Who writes them: the process that owns the pair (it holds the pair lock), i.e. a running
`jumelle sync`, `jumelle run` (or `watch`), a session of the daemon, or a one-off `flush`,
`checkpoint`, `pull-now`, `resolve`, `approve` or `repair` run without the daemon. Writing starts once the session is
connected and holds the lock, and ends (`"running": false`) before the lock is released.
A process that cannot take the lock never touches them, a `sync` that cannot connect at
all leaves them as they were, and a dry run (`--dry-run`) writes nothing.

When:

- `status.json` after every round, when a round has run for 0.5 s (state `syncing`,
  with copy progress), on (re)connection and failure, and **at least every heartbeat
  interval** (5 s by default, `[status] heartbeat`, at most 5 s) while the session runs,
  rounds included. A last time when the session stops, with `"running": false`.
- `events.jsonl` only when enabled (`jumelle.toml`: `[status] events = true`, or
  `--events` on `sync` / `watch`), as events happen.

Rounds never wait for either file: a thread writes them, and a write failure (disk full,
a reader holding the file) is traced and retried at the next write, never reported as a
sync failure.

## Reading them safely

**`status.json`** is replaced atomically: written to `<pair>.status.json.tmp-<pid>` in the
same folder, then renamed over the old one. A reader sees the old document or the new one,
never a mix. It is not flushed to disk: after a power loss it may be missing or damaged
until the next write (at most one heartbeat later if a session runs).

- Read the whole file, then parse. On Windows, open it with `FILE_SHARE_DELETE` (the
  default of Rust's `std::fs`, .NET's `FileShare.Delete`) or read it quickly: while a
  reader holds it without delete sharing, the writer's rename waits (it retries for about
  200 ms, then skips that write).
- Check `schema` first. A major version you do not know means you cannot read it.
- Ignore fields you do not know (fields are added within a major version).
- **Liveness is yours to check**: the writer cannot write "I am dead". Treat the session as
  `offline` when `running` is false, or the heartbeat (`heartbeat.at`) is older than
  **3 × `heartbeat.interval_ms`**, or the process `pid` no longer exists.
  `jumelle status` does exactly this.

**`events.jsonl`** is one JSON object per line, appended in batches through a buffer and
flushed to the system, **never fsynced**: a crash may lose the last lines, or leave the
last one cut short.

- **Ignore a last line that does not end with `\n`**: it may be cut. A cut line can never
  parse as a JSON object, but do not rely on that alone.
- Ignore any line that is not a JSON object.
- Check each line's `schema`; skip lines whose major version you do not know.
- When the writer opens the file again, it removes a cut tail before appending, so a cut
  line never glues itself to the next one.
- Rotation renames `events.jsonl` to `events.1.jsonl` (and `.1` to `.2`...); a follower
  (`tail -F`) reopens by name. Lines are never rewritten. A reader that keeps the file open
  without sharing deletion (most Windows programs) blocks the rename: the lines go on to
  `events.jsonl`, which grows past the limit, the rotated files stay as they are, and the
  next batch tries again. A rotation first renames `events.jsonl` to `events.0.jsonl`,
  then shifts the older files and renames `.0` to `.1`. If it stops in between (a reader
  holds a rotated file), `events.0.jsonl` stays, holding the lines that came just before
  the current file's (newer than `.1`), and older files may have a gap in their numbers;
  the writer finishes that rotation when it opens the log again, filling the gap instead
  of deleting the oldest file. A reader that wants all of the history reads `.<keep>` …
  `.1`, then `.0` if present, then `events.jsonl`.

**Untrusted text.** Paths, details and error messages may come from the WSL side, which is
untrusted. Both files:

- cap every path at 1024 bytes of UTF-8 (cut on a character boundary, with
  `"truncated": true`), every detail or message at 512 bytes (with `…`), every list at 100
  entries (the totals are in `counts`), and the whole `status.json` at 256 KiB (lists are
  halved further until it fits);
- escape, besides what JSON requires (C0 controls, `"`, `\`), DEL, the C1 controls
  (U+0080–U+009F), the format characters of Unicode category Cf (among them the
  bidirectional controls U+061C, U+200E, U+200F, U+202A–U+202E, U+2066–U+2069; the
  zero-width and invisible characters U+200B–U+200D, U+2060–U+2064, U+180E, U+00AD;
  the byte-order mark U+FEFF; the tag characters U+E0001, U+E0020–U+E007F) and
  U+2028/U+2029 as `\uXXXX` (a surrogate pair above U+FFFF). Printing either file raw on
  a terminal (`cat`, `tail -f`) cannot inject escape sequences, reorder text or hide it.

A program that shows these strings after parsing them must neutralise them again (Jumelle
uses its `printable` function: the same characters shown as `\u{..}`, and a backslash
that starts `\u{` shown as `\u{5c}`, so a name cannot spell a fake escape).
Never use a path from these files to build a command line or open a file without
validating it.

Non-UTF-8 names are reported with U+FFFD in place of invalid bytes (as `jumelle sync
--json` does).

## `status.json`

One JSON object, pretty-printed, newline-terminated. Timestamps are RFC 3339 in UTC with
milliseconds (`2026-12-18T09:30:00.250Z`). Every field below is always present (`null`
where the type says so), except `truncated`, written only when true. "Since" is the
schema version that added the field.

| Field | Type | Meaning | Since |
|---|---|---|---|
| `schema` | integer | Major schema version: `1`. | 1 |
| `state` | string | `synced`, `syncing`, `pending`, `conflict`, `error` or `offline`, as the writer derived it ([table](#how-state-is-derived)). A reader adds liveness on top. | 1 |
| `running` | boolean | True while the writer runs its session; false once it stopped cleanly (`jumelle sync` ended, `watch` was stopped). | 1 |
| `command` | string | Who owns the session: `sync`, `watch`, `run`, `daemon`, or a one-off command (`flush`, `checkpoint`, `pull-now`, `resolve`, `approve`, `repair`). New values may appear. | 1 |
| `mode` | string \| null | The session's direction mode (ADR 0020): `two-way`, `push-only` (WSL → Windows only), `pull-only` (Windows → WSL only) or `paused`. `null` from writers that predate modes. | 1 |
| `version` | string | Jumelle version of the writer. | 1 |
| `pid` | integer | Process id of the writer. | 1 |
| `roots.windows` | string | The Windows folder, absolute. | 1 |
| `roots.wsl` | string | The Linux folder as configured (`/home/me/app` or `~/app`). | 1 |
| `roots.distribution` | string | The WSL distribution; empty for the default one. | 1 |
| `started` | timestamp | When the writer started reporting. | 1 |
| `heartbeat.at` | timestamp | When this file was written. | 1 |
| `heartbeat.interval_ms` | integer | Longest time between two writes while `running`. | 1 |
| `peer.connected` | boolean | The controller has a working connection to the peer. | 1 |
| `peer.connections` | integer | Connections made by this writer (more than 1: the peer was restarted). | 1 |
| `peer.since` | timestamp \| null | When the current (or last) connection was made. | 1 |
| `counts.windows_files` | integer \| null | Files the scan of the last full round found in the Windows folder (after exclusions), before that round copied or deleted anything. | 1 |
| `counts.wsl_files` | integer \| null | The same for the WSL folder. | 1 |
| `counts.conflicts` | integer | Unresolved conflicts, all of them. | 1 |
| `counts.blocked` | integer | Blocked paths, all of them (held changes included). | 1 |
| `counts.held_deletions` | integer | Deletions held back by the mass-change guard (overwrites not included). | 1 |
| `counts.held_overwrites` | integer | Windows files the mass-change guard keeps WSL from replacing (ADR 0021). Absent from older writers: read as 0. | 1 |
| `counts.queued_to_windows` | integer | Changes detected on the WSL side that the mode keeps from Windows for now (`pull-only`, `paused`). Absent from older writers: read as 0. | 1 |
| `counts.queued_to_wsl` | integer | Changes detected on the Windows side that the mode keeps from WSL for now (`push-only`, `paused`). | 1 |
| `current_cycle` | object \| null | The round running now (see below); `null` between rounds. | 1 |
| `last_cycle` | object \| null | The last round that ended (see below); `null` before the first. | 1 |
| `error` | object \| null | Why the state is `error` or `offline` (see below); `null` after a successful round. | 1 |
| `conflicts` | array | First 100 unresolved conflicts, by path (see below). | 1 |
| `blocked` | array | First 100 blocked paths, by path (see below). | 1 |
| `held_lots` | array | Changes held back by the mass-change guard, one entry per lot and side (see below). | 1 |

`current_cycle`:

| Field | Type | Meaning | Since |
|---|---|---|---|
| `number` | integer | Round number within this writer's session, from 1. | 1 |
| `started` | timestamp | When it started. | 1 |
| `files_planned` | integer \| null | Files it will copy (both directions), once planned. | 1 |
| `bytes_planned` | integer \| null | Bytes it will copy, once planned. | 1 |
| `files_copied` | integer | Files copied so far. | 1 |
| `bytes_copied` | integer | Bytes copied so far. | 1 |

`last_cycle`:

| Field | Type | Meaning | Since |
|---|---|---|---|
| `number` | integer | Round number within this writer's session. | 1 |
| `started`, `ended` | timestamp | When it started and ended. | 1 |
| `duration_ms` | integer | Its duration. | 1 |
| `cause` | string \| null | Why it ran (continuous sessions): `startup`, `changes`, `retry`, `rescan`, `lost-events`, `settings`, `poll`; `mode` (the mode was widened: queued changes now apply), `flush`, `checkpoint`, `pull-now` (asked for), `resolve`, `approve` (a decision), `final-flush` (the session is stopping). `null` for a one-off command's round. New causes may appear. | 1 |
| `targeted` | boolean | It scanned only the folders that changed; its counts concern them. | 1 |
| `outcome` | string | `ok` (it may have left conflicts or blocked paths) or `error`. | 1 |
| `lot` | integer \| null | Its journal lot (ADR 0016): set when the agreed state is saved and the round had actions. | 1 |
| `changes.copied_to_windows`, `changes.copied_to_wsl` | integer | Files copied. | 1 |
| `changes.bytes_to_windows`, `changes.bytes_to_wsl` | integer | Bytes copied. | 1 |
| `changes.deleted_windows`, `changes.deleted_wsl` | integer | Files deleted (moved to the trash). | 1 |
| `changes.moved_windows`, `changes.moved_wsl` | integer | Files renamed. | 1 |
| `changes.resolved` | integer | Conflicts the policy decided (loser kept). | 1 |

`error`:

| Field | Type | Meaning | Since |
|---|---|---|---|
| `at` | timestamp | When it happened. | 1 |
| `kind` | string | The I/O error kind (`NotFound`, `UnexpectedEof`, `InvalidData`...): informational, not a closed set. | 1 |
| `message` | string | The message (capped). | 1 |
| `lost_connection` | boolean | It means the peer connection was lost (state `offline`, not `error`). | 1 |

`conflicts[]`: unresolved conflicts, where both sides changed the path differently and
both versions stay in place (policy `freeze`, a first sync, a resolution that failed).
Conflicts the policy decided are not listed: they are settled (see the `conflict` event).

| Field | Type | Meaning | Since |
|---|---|---|---|
| `id` | string | Stable id: 16 hex digits of a keyed BLAKE3 hash of the full path, so it names the conflict even when `path` is truncated. The same id as in `events.jsonl` and `jumelle conflicts --json`. It names the path, not the versions (`jumelle conflicts --json` lists the sizes and hashes of both). `jumelle resolve` takes the path. | 1 |
| `path` | string | Tree-relative path, `/`-separated. | 1 |
| `truncated` | boolean, optional | Present and true if `path` was cut. | 1 |
| `since` | timestamp | When it was first seen (kept across writers while it stands). | 1 |

`blocked[]`: paths that could not be synced (SPEC I5), with a machine-readable reason.

| Field | Type | Meaning | Since |
|---|---|---|---|
| `path` | string | Tree-relative path. | 1 |
| `truncated` | boolean, optional | Present and true if `path` was cut. | 1 |
| `side` | string | Where the problem was found: `windows` or `wsl`. | 1 |
| `reason` | string | A skip reason, as `jumelle sync --json` writes it (ADR 0004): `Symlink`, `Special`, `HardLink`, `InvalidName`, `NonUtf8Name`, `TooLarge`, `Placeholder`, `CaseCollision`, `TypeConflict`, `Changed`, `Exists`, `Io`, `Protected`, `MassDeletion`, `Identity`, `MassOverwrite`. New reasons may appear: treat an unknown one as "blocked". | 1 |
| `detail` | string | Human-readable detail (capped, may be empty). | 1 |

`held_lots[]`: changes held back by the mass-change guard (SPEC I6, §8.6, ADR 0021):
deletions on either side, and on Windows the existing files a round would replace with
WSL's version (an edit, a folder in place of the file, a conflict WSL wins). They are also
in `blocked`, with reason `MassDeletion` (a deletion) or `MassOverwrite` (an overwrite).

| Field | Type | Meaning | Since |
|---|---|---|---|
| `id` | integer \| null | The current id of the lot waiting for approval: `jumelle approve <id>` applies its changes (ADR 0017, ADR 0021). It changes whenever the lot's content does (a change joins, or a held change takes a new version); an older id still approves what it listed. `null` when no lot was recorded (no state folder, or a dry run). | 1 |
| `side` | string | Where the changes would happen. | 1 |
| `count` | integer | Held changes: `deletions + overwrites`. | 1 |
| `deletions` | integer | Held deletions. Absent from older writers: read `count` as deletions. | 1 |
| `overwrites` | integer | Held overwrites of Windows files (always 0 for `wsl`). Absent from older writers: read as 0. | 1 |
| `created` | timestamp | When they were first seen held. | 1 |

## How `state` is derived

The writer derives `state` from what the engine reported, and nothing else (no business
rule lives in the writer). The first rule that applies wins:

| # | Facts | `state` |
|---|---|---|
| 1 | a round is running, or a running session has not ended a round yet | `syncing` |
| 2 | the last round or connection attempt failed with a lost connection (`BrokenPipe`, `ConnectionReset`, `ConnectionAborted`, `ConnectionRefused`, `UnexpectedEof`, `NotConnected`, `TimedOut`) | `offline` |
| 3 | the last round or connection attempt failed otherwise (tree identity, configuration, peer missing...) | `error` |
| 4 | the last round left unresolved conflicts | `conflict` |
| 5 | the last round left blocked paths (held deletions included), or changes the mode keeps queued | `pending` |
| 6 | otherwise | `synced` |

A failure is forgotten when a round succeeds; a lost connection also when the peer
connects again. For a continuous session, "left" means across rounds: a targeted round
only updates the paths it looked at. `jumelle resolve` and `jumelle approve` run alone
update the conflicts and held lots from the saved decisions and keep the rest as the
previous writer left it.

A **reader** then decides what to show, first rule first:

| Condition | Shown | `offline_reason` |
|---|---|---|
| `running` is false | `offline` | `stopped` |
| process `pid` does not exist | `offline` | `process-gone` |
| `heartbeat.at` older than 3 × `heartbeat.interval_ms` | `offline` | `stale-heartbeat` |
| `state` is `offline` | `offline` | `peer-lost` |
| otherwise | `state` | `null` |

So after a one-shot `jumelle sync` the pair is `offline` (`stopped`): nothing keeps it in
sync any more. The result of that sync is in `recorded_state`, `last_cycle` and the lists,
and in the exit code of `jumelle sync` itself.

## `jumelle status`

```
jumelle status [WINDOWS] [LINUX] [--wsl PATH] [--config FILE | --session NAME] [--distro NAME] [--json]
```

Finds the pair like the other commands (flags, then `jumelle.toml`; `--session NAME`
takes it from a registered session), reads its
`status.json` and applies the reader rules above. It takes no lock and starts no peer.

| Exit code | When |
|---|---|
| `0` | `synced` (a live session reports the pair converged) |
| `1` | `syncing`, `pending`, `conflict` or `offline` (nothing failed, but the pair is not known to be in sync now) |
| `2` | `error`, or no readable status (missing file, damaged file, newer schema) |

`--json` prints the `status.json` document with `state` replaced by what the reader shows,
plus:

| Field | Type | Meaning |
|---|---|---|
| `recorded_state` | string | `state` as written in the file. |
| `offline_reason` | string \| null | `stopped`, `process-gone`, `stale-heartbeat`, `peer-lost`, or `null`. |
| `heartbeat_age_ms` | integer | Age of `heartbeat.at` (0 if in the future). |
| `status_file` | string | The file read. |

Without a readable file, `--json` prints
`{"schema": 1, "state": null, "problem": "missing" | "unreadable" | "invalid" | "unsupported-schema", "message": "...", "status_file": "..."}`
and exits with `2`.

The human output starts with `<state>: <command> (pid N), updated <age>` (or
`offline (<reason>): ...`), then the pair, the round in progress, the last round,
conflicts, blocked paths, held changes (as deletions and overwrites) and the file path. Every string from the file is
shown through `printable`.

## `jumelle conflicts --json`

```
jumelle conflicts [--windows PATH] [--wsl PATH] [--config FILE | --session NAME] [--distro NAME] [--json]
```

Lists what waits for a decision, from the pair's saved decisions and agreed state. It
takes no lock and starts no peer (it works while a `run` or the daemon owns the pair).
Exit code `1` if a conflict is frozen, `0` otherwise (held changes alone are not
conflicts), `2` on an error. A damaged decisions file or agreed state lists nothing, as a
session opening the pair would load nothing from it, and prints a warning on stderr.

`--json` prints one JSON object on one line (strings escaped as in `status.json`):

| Field | Type | Meaning |
|---|---|---|
| `frozen` | array | Conflicts frozen by their policy, by path (see below). |
| `held` | array | Changes held back by the mass-change guard: at most one lot, one entry per side that holds changes, Windows first (see below). |

`frozen[]`:

| Field | Type | Meaning |
|---|---|---|
| `id` | string | The conflict id: the same as `conflicts[].id` in `status.json` and `id` in the `conflict` event. |
| `path` | string | The path, relative to both folders. `jumelle resolve` takes it. |
| `windows` | object | The Windows version: `size` (integer, bytes) and `hash` (string, 64 hex digits of BLAKE3). |
| `wsl` | object | The WSL version, as `windows`. |
| `rule` | string | The rule that froze it: `default (freeze)` or `rules[N] "pattern" (freeze)`. |

`held[]`:

| Field | Type | Meaning |
|---|---|---|
| `id` | integer | The lot's current id: `jumelle approve <id>` applies its changes (an older id applies only what it listed, unchanged since). |
| `side` | string | Where the changes would happen: `windows` or `wsl`. |
| `count` | integer | Held changes on that side: `deletions + overwrites`. |
| `deletions` | integer | Held deletions on that side. |
| `overwrites` | integer | Held overwrites of Windows files (always 0 for `wsl`). |
| `created` | timestamp | When the lot was held (RFC 3339 UTC, as in `status.json`). |

## `events.jsonl`

Off by default. Turn it on with `[status] events = true` in `jumelle.toml` or `--events`
on `sync` / `watch`. Rotation: above `events-max-size` (default `8MiB`, at least 4 KiB)
the file is renamed and a new one started; `events-keep` (default 3, at most 100) old files
are kept, so the total stays below `(keep + 1) × max-size`. With `events-keep = 0` the
file is emptied when full.

```toml
[status]
events = true
events-max-size = "8MiB"
events-keep = 3
heartbeat = "5s"
```

Each line is one compact JSON object with these common fields, then the event's own:

| Field | Type | Meaning | Since |
|---|---|---|---|
| `schema` | integer | Major schema version of the line: `1`. | 1 |
| `time` | timestamp | When the event happened. | 1 |
| `pid` | integer | Process id of the writer (lines of successive sessions follow each other in one file). | 1 |
| `seq` | integer | Sequence number within this writer, from 1, without gaps (a gap means lines were lost). | 1 |
| `event` | string | The event type (below). New types may appear: skip the ones you do not know. | 1 |

| `event` | Own fields | When |
|---|---|---|
| `session-start` | `command`, `version`, `roots` (as in `status.json`) | A writer starts reporting (it owns the pair). |
| `session-stop` | `state` | It stops cleanly. |
| `peer-connected` | `connection` (integer, > 1: restarted) | Connected to the peer. |
| `peer-lost` | `kind`, `message` | The connection was lost (WSL restarted, laptop suspended, peer died). `watch` reconnects. |
| `error` | `kind`, `message` | A round or connection failed otherwise. |
| `cycle-start` | `cycle` | A round starts. |
| `cycle-end` | `cycle`, `outcome`, `state` (after the round), `duration_ms`, `cause`, `targeted`, `lot`, `changes` (as in `last_cycle`), `conflicts`, `blocked` (totals) | A round ends. |
| `conflict` | `id`, `path`, `truncated` (optional), `resolution` (`unresolved` or `resolved`), `winner` (`windows`, `wsl` or `null`), `kept` (where the loser is kept, see [Kept locations](#kept-locations), or `null`) | A conflict the policy decided (`resolved`, every time), or a new unresolved one (once per writer while it stands). |
| `blocked` | `path`, `truncated` (optional), `side`, `reason`, `detail` | A path becomes blocked (once per writer while it stays blocked). Held changes are not listed one by one. |
| `mass-deletion-held` | `id`, `side`, `count`, `deletions`, `overwrites` | The mass-change guard holds changes back (a new lot, or different counts). A new lot id alone (a held file saved again in WSL) emits no event: read the current id in `status.json`. `count` is `deletions + overwrites`; overwrites are Windows files WSL would replace (ADR 0021, always 0 for `wsl`). The event keeps its name. |
| `mode-changed` | `mode` | The session's mode changed (`jumelle mode`, ADR 0020). |
| `events-omitted` | `kind` (`conflict`, `blocked` or `queue`), `count` | More than 100 `conflict` or `blocked` events in one round (the rest are counted here), or events dropped because the writer fell behind. |

## Kept locations

`kept` (in the `conflict` event here, and in `sync --json`'s `deleted[]` and
`resolved[]`, and in `<pair>.conflicts.jsonl`) says where Jumelle put a version it
displaced. It has one of two forms:

- **Relative**, the default and every WSL value: `.jumelle/<store>/<batch>/<path>`,
  relative to the losing side's folder, `/`-separated, for example
  `.jumelle/trash/20261222T103354Z-e88c/src/main.rs`. `<store>` is `trash` or
  `conflicts`.
- **Absolute**, Windows values only when `store-dir` is set (ADR 0022): the Windows path
  of the version in the external store, `\`-separated, for example
  `C:\Users\me\.jumelle-stores\5924c97b1b32f5aa417498c7f9f81391\trash\20261222T103354Z-e88c\src\main.rs`.

Relative values always start with `.jumelle/`; absolute ones start with a drive letter
and `:\` (or `\\?\` if `store-dir` was written that way). Without `store-dir`, values are exactly those of earlier releases.
Restore IDs (`jumelle restore --list`) do not change with `store-dir`: they stay
`<store>/<batch>/<path>` on both sides.

## Evolution

Before the first release of schema 1, sides (`blocked[].side`, `held_lots[].side`, the
`winner` and `side` of events) changed from `Windows`/`Wsl` to `windows`/`wsl`, the
spelling of every other JSON output of Jumelle; readers in this repository accept both.

- Within a major `schema` version, changes are **additive only**: new fields, new
  `event` types, new values of the open sets (`blocked[].reason`, `last_cycle.cause`,
  `error.kind`). Readers must ignore unknown fields and event types and treat unknown
  reasons and causes generically.
- The `state` values, the meaning of existing fields and their types never change within a
  major version. Removing or renaming a field, changing a type or meaning, or adding a
  `state` value needs a new major version.
- Every field in the tables above came with schema 1, in Jumelle 0.4.0, the first release
  that writes these files. A field added later is listed with the schema version and the
  Jumelle version that added it (in "Since", e.g. `1 (0.5.0)`), and comes with an ADR.
- A writer writes one major version; `jumelle status` reads the one it knows and reports
  any other as `unsupported-schema` (exit code 2).

## Examples

A running `watch`, converged
([`crates/jumelle/tests/golden/status-v1-synced.json`](../crates/jumelle/tests/golden/status-v1-synced.json),
checked by the tests):

```json
{
  "schema": 1,
  "state": "synced",
  "running": true,
  "command": "watch",
  "mode": "two-way",
  "version": "0.3.0",
  "pid": 4242,
  "roots": {
    "windows": "C:\\work\\app",
    "wsl": "~/app",
    "distribution": "Ubuntu"
  },
  "started": "2026-12-18T09:30:00.250Z",
  "heartbeat": {
    "at": "2026-12-18T09:31:05.250Z",
    "interval_ms": 5000
  },
  "peer": {
    "connected": true,
    "connections": 1,
    "since": "2026-12-18T09:30:00.250Z"
  },
  "counts": {
    "windows_files": 1250,
    "wsl_files": 1250,
    "conflicts": 0,
    "blocked": 0,
    "held_deletions": 0,
    "held_overwrites": 0,
    "queued_to_windows": 0,
    "queued_to_wsl": 0
  },
  "current_cycle": null,
  "last_cycle": {
    "number": 3,
    "started": "2026-12-18T09:31:00.250Z",
    "ended": "2026-12-18T09:31:00.398Z",
    "duration_ms": 148,
    "cause": "changes",
    "targeted": true,
    "outcome": "ok",
    "lot": 17,
    "changes": {
      "copied_to_windows": 0,
      "copied_to_wsl": 2,
      "bytes_to_windows": 0,
      "bytes_to_wsl": 5120,
      "deleted_windows": 0,
      "deleted_wsl": 0,
      "moved_windows": 0,
      "moved_wsl": 0,
      "resolved": 0
    }
  },
  "error": null,
  "conflicts": [],
  "blocked": [],
  "held_lots": []
}
```

A round in progress with a frozen conflict, blocked paths (one with a hostile name) and
held changes:
[`status-v1-troubled.json`](../crates/jumelle/tests/golden/status-v1-troubled.json).
Every event type:
[`events-v1.jsonl`](../crates/jumelle/tests/golden/events-v1.jsonl), for example:

```json
{"schema":1,"time":"2026-12-18T09:30:05.250Z","pid":4242,"seq":6,"event":"blocked","path":"evil\u001b[2J\u202e","side":"wsl","reason":"InvalidName","detail":"name not allowed on Windows"}
{"schema":1,"time":"2026-12-18T09:30:06.250Z","pid":4242,"seq":7,"event":"mass-deletion-held","id":18,"side":"windows","count":1500,"deletions":900,"overwrites":600}
```

A shell check:

```powershell
jumelle status --json | ConvertFrom-Json | Select-Object state, offline_reason
```
