# Changelog

All notable changes. The format follows [Keep a Changelog](https://keepachangelog.com/);
versions follow [SemVer](https://semver.org/) for the CLI, `jumelle.toml` and `--json`.

## [0.4.2] - 2026-12-23

Upgrading: run the new `install.ps1`. Sessions, settings and the agreed state stay as they
are. A project set up by an earlier version keeps its `.jumelle` in WSL until
`wsl-store-dir` is in its settings (below).

### Added

- **Nothing of Jumelle in the WSL folder either** (`wsl-store-dir`, ADR 0027). The tree
  identity, trash and conflicts of the WSL side can live outside the folder, as `store-dir`
  does on Windows, so the programs that work there see only the project. `jumelle up` sets
  it for new projects (`~/.local/state/jumelle`). For a project from an earlier version, add
  `wsl-store-dir = "~/.local/state/jumelle"` to its settings and run `jumelle up` in it: its
  `.jumelle` is moved there with what it keeps. A WSL folder that was emptied, or deleted
  and created again, is still refused rather than read as deletions.

- `jumelle up --store-dir FOLDER --wsl-store-dir FOLDER` choose where each side's files are
  kept when a project is set up.

### Fixed

- `jumelle up` recognises a Windows folder mounted anywhere in WSL, not only under
  `/mnt/<letter>`: it refuses to use one as the WSL side, or a WSL folder that has one
  mounted inside, and names the mount.
- A peer that cannot be installed (a folder that cannot be written) is reported with WSL's
  own message instead of "the pipe has been ended".

## [0.4.1] - 2026-12-22

Upgrading from 0.4.0: run the new `install.ps1`, which stops the daemon and starts it
again. Sessions, settings and the agreed state stay as they are, and the 0.4.0 peer works
(the wire protocol is unchanged).

### Changed

- **`jumelle restore` works while the project syncs** (ADR 0026). It goes through the
  daemon when it runs the pair, and the running session copies the restored file to the
  other side at once. No more `jumelle down` and `--config` first. It also takes
  `--session NAME`.
- **In a synced project's folder, commands need no `--session`** (ADR 0026): `restore`,
  `status`, `conflicts`, `resolve`, `approve`, `flush`, `checkpoint`, `pull-now` and `mode`
  find the registered session that syncs the current folder, or a folder around it. The
  session of the current folder itself also comes before a `jumelle.toml` there, which
  `jumelle up` runs a copy of.

### Fixed

- A refused `restore` (nothing kept under that name, a different file in the way) no
  longer ends the connection it ran on.

## [0.4.0] - 2026-12-22

### Upgrading from 0.3

- **BREAKING: sides in the `--json` reports.** `sync --json`, and the per-round reports
  of `watch --json` (and `run`), write sides as `"windows"` and `"wsl"`, like every other
  JSON output of Jumelle; 0.3.0 wrote `"Windows"` and `"Wsl"`. The fields are
  `copied[].to`, `deleted[].side`, `moved[].side`, `skipped[].side` and
  `resolved[].winner`. A filter such as `jq '.copied[] | select(.to == "Wsl")'` now
  silently matches nothing: compare with `"wsl"` (or accept both spellings if a script
  must read either release). This change is why the release is 0.4.0.
- **Stop Jumelle before replacing `jumelle.exe`**: Windows does not let a running
  program's file be replaced. From 0.3, stop every `jumelle watch` (0.3 has no daemon).
  From 0.4 on, also run `jumelle daemon stop` before an upgrade and `jumelle daemon start`
  after it: a daemon of another version answers only `ping` and `stop`, and
  `jumelle daemon status` exits `2` asking to restart it.
- **The peer can stay.** The wire protocol is unchanged (`JUMELLE4`, protocol 4), so the
  0.3.0 peer works; `jumelle doctor` warns that it comes from another release until
  `jumelle install-peer` replaces it. A 0.3.0 peer ignores the new `[limits]` (Jumelle
  warns once); the Windows side and the copies still apply them.
- **The agreed state is migrated**: the 0.3 `<pair>.state` is read as it is and rewritten
  as format 3 plus a `<pair>.journal` at the first write. No `--reset-state`; nothing is
  copied again.
- **Downgrading to 0.3 drops the agreed state**: the next 0.3 sync is a first sync (it
  copies what each side lacks, reports different contents as conflicts, deletes
  nothing). Upgrading again afterwards is safe: the journal 0.4 left behind is not
  replayed on the state 0.3 rewrote.
- **`jumelle watch` ends with a final flush.** In 0.3, Ctrl+C ended `watch` at once
  (Windows ended the process; Jumelle set no exit code). Now the first Ctrl+C runs a final
  flush and `watch` exits `0` converged, `1` paths remain unpublished, `2` error; a second
  Ctrl+C stops at once with exit code `130`.
- **The mass-change guard also holds overwrites of Windows files** (ADR 0021). A round
  that would replace more existing Windows files with WSL's version (edits, a folder in
  place of a file, conflicts WSL wins under `beta-wins`), counted together with its
  deletions on Windows, than `mass-delete` allows now holds all of them as one lot, as
  it held deletions in 0.3: exit code `1`, skipped paths with the new reason
  `MassOverwrite`, `jumelle approve <lot-id>` to apply them. An agent that rewrites
  many files in WSL at once (a formatter, a code generator, a branch switch inside WSL)
  now stops for approval where 0.3 applied it; raise `mass-delete` if that is expected.
  The WSL side still counts deletions only; new files and renames never count. A branch
  switch in WSL past the limit leaves Windows partly switched until you approve: new
  files and renames land, edits and deletions wait.
- **Held changes stay held until approved** (ADR 0021). In 0.3 a held deletion was
  applied by any later round that found it under the limit, a `watch` round over one
  folder included, and a later sync holding a different set replaced the lot. Now a
  held change stays held, path by path, in every later round, whatever the limit and
  whatever WSL does to the file, until `jumelle approve`, `jumelle resolve` or
  `--allow-mass-delete` applies it, or there is nothing left to apply (a held deletion
  whose content WSL gives another name becomes a rename). Changes held
  later join the lot, under a new id; `jumelle approve` with an older id applies what
  it listed and is unchanged since, and leaves the rest held (exit code `1`). Held
  changes do not count toward the limit of other changes.
- **`--allow-mass-delete` on `jumelle watch` (and `run`) covers the first full round
  only** (ADR 0021). In 0.3 it approved every mass deletion for the whole `watch`, after
  every reconnection. Now later rounds, in the same connection or after a reconnection,
  hold mass changes for `jumelle approve <lot-id>`, and the first full round itself
  must start within 10 minutes of the start of `run` or `watch`. `jumelle sync
  --allow-mass-delete` is unchanged; `jumelle repair --allow-mass-delete`, which 0.3
  accepted and ignored, is refused (exit code `2`).
- **The trash keeps the last 24 hours whatever its size** (ADR 0021): the size limit
  (2 GiB) no longer deletes a batch less than a day old, so for up to a day the trash
  has no size cap: a large round, or an agent rewriting a large file again and again,
  can grow it. The age limit is unchanged.
- **The decisions file is written as format 3** (`<pair>.decisions`, new in 0.4: only
  0.4 pre-releases wrote formats 1 and 2, which are still read; their held lot keeps its
  id). An earlier build refuses format 3 as written by a newer Jumelle and lists no held
  lot or frozen conflict.
- Everything else in `--json`, `jumelle.toml` and the CLI is added, not changed: readers
  that ignore unknown fields need no change.

### Added

- **`jumelle up`** and **`jumelle down`** (ADR 0024): one command keeps a Windows folder in
  sync with WSL in the background, now and after each logon. It picks the distribution
  (never Docker's), installs or updates the peer, writes a short settings file in
  `%LOCALAPPDATA%\jumelle\sessions\`, keeps replaced files in a `store-dir` outside the
  project, registers the session, starts the daemon and waits for the first sync. Run
  again, it applies edited settings. It refuses a whole drive, the user profile, the WSL
  home folder, `/mnt/c`, a non-empty WSL folder nobody named, and folders that overlap a
  session's.
- **`jumelle isolate`** (ADR 0024): closes a distribution's access to the Windows drives
  and programs (`/etc/wsl.conf`), restarts it and reports what is still open; `--undo`.
- **Changes are copied at once** (ADR 0025): a running session no longer waits 100 ms
  (up to 1 s while anything else kept changing) before it copies a saved file. An edit
  reaches the other side in 20 to 45 ms on a quiet machine instead of 130 to 240, and in
  30 to 60 ms instead of 750 while a log is being written elsewhere in the tree. Many changes at once, and files
  still being written, are batched as before. `instant = false` in `[watch]` restores the
  old pace. A file that could not be read is tried again after 0.1 s instead of 1 s.
- A sync keeps no Windows folder open while it waits for WSL or for the disk: renaming or
  deleting a folder that was just changed fails less often with "used by another process".
- A round over a few folders takes the same time whatever the size of the tree (it went
  over the whole agreed state: 60 ms with 40 000 files).
- `jumelle-latency`, a benchmark of the time from a write to its copy.
- `install.ps1` in the Windows archive installs or upgrades Jumelle for the current user,
  stopping and restarting the daemon. The archive also holds `jumelle-background.exe`,
  which starts the daemon at logon without a console window.
- `store-dir` in `jumelle.toml` (ADR 0022): keeps the Windows side's `.jumelle` (tree
  identity, trash, conflicts) in `<store-dir>\<pair>\` instead of the synced folder, for
  folders of many git repositories. It must be a local NTFS or ReFS folder on the same
  drive, outside the folder and outside every other registered pair's folder and store,
  all checked through handles before anything changes. Switching it on moves an existing
  `.jumelle` there by one rename (under the pair lock, never in a dry run, restartable);
  switching it off or changing it (another spelling of the same folder is no change) is
  refused while the old store exists, and so is `restore` for Windows, naming what to
  move (or `--reset-state`). The store is bound to the folder's NTFS identity, so a
  re-created, restored or copied folder is refused like a changed tree identity, and a
  full sync that finds the Windows folder emptied while WSL still holds its files is
  refused instead of deleting everything in WSL (once they are deleted in WSL too, the
  next sync records it). Kept Windows versions are then reported by absolute path
  (`kept` in `--json`, the `conflict` event, `<pair>.conflicts.jsonl`); without the key
  nothing changes, on disk or in any output, and a registry that cannot be read does not
  stop such a pair. The WSL side and the protocol are unchanged.
  `jumelle init` writes it commented out; `jumelle doctor` checks it. The README has a
  "many repositories in one folder" recipe.
- `jumelle run [SESSION]` (ADR 0020): keeps a pair in sync in the foreground until Ctrl+C
  (or the end of its input with `--stop-on-eof`), then runs a final flush; exit code `0`
  converged, `1` paths remain unpublished (or the peer was not reachable for the flush),
  `2` error (a final round that failed included). It refuses a pair the daemon runs
  unless `--take-over`, which asks the daemon to hand it over: the daemon waits until the
  foreground run owns the pair and then until it ends (at most 2 minutes if it never
  takes the pair) before taking it back. `jumelle run NAME` reports a damaged session
  registry instead of taking NAME for a folder.
- The per-user daemon: `jumelle daemon start|stop|status`. It runs every registered
  session in the background, each with its own peer, restarts a crashed session and
  reconnects a lost peer with backoff, logs to `%LOCALAPPDATA%\jumelle\daemon`, and
  flushes every session when stopped (`daemon stop` exits with the worst final flush: `1`
  if paths stay unpublished or a session ran no final flush, `2` if one failed).
  `daemon start` does not keep its caller's output pipe open. A pair whose `status.json`
  heartbeat stopped is not taken as owned by another process; a command the daemon could
  not start before its caller stopped waiting is dropped (answered as timed out), never
  run later. `daemon start` warns when the running daemon is another version. Stopping
  cuts a peer that keeps the round in progress waiting for 30 s in total, or the final
  flush for 5 minutes (keepalives alone, as while a peer rescans, count as waiting); the
  next sync recovers the interrupted round. No autostart is installed; the README lists per-user ways to start it at
  logon.
- Sessions: `jumelle session add|remove|list` name `jumelle.toml` files in
  `%LOCALAPPDATA%\jumelle\sessions.json`; `--session NAME` (or a positional session)
  selects one wherever the folders are taken. `session remove` exits with the session's
  final flush (`1` unpublished, `2` failed). A session name is never hosted twice.
- Direction modes `two-way`, `push-only`, `pull-only` and `paused` (`mode` in
  `jumelle.toml`, `--mode`, `jumelle mode` for a daemon session): changes are still
  detected and queued until the mode allows them. Triggers `jumelle flush`,
  `jumelle checkpoint` and `jumelle pull-now [--timeout]`; without a daemon, the timeout
  counts from the moment WSL and the peer are up (starting them is bounded at 2 minutes on
  its own). `pull-now` or `checkpoint` in a session whose mode is narrower than the
  trigger's round is followed by a full round in the mode, so changes noticed meanwhile
  do not wait for the next event.
- `status`, `flush`, `checkpoint`, `pull-now`, `mode`, `resolve`, `approve` and `session`
  go through the daemon when it runs the pair, with the output and exit codes they have
  without it. Without the daemon, the triggers, `resolve` and `approve` run a round of
  their own and take the pair lock: a foreground `jumelle run` refuses them, and cannot
  have its mode changed. `sync`, `repair` and `doctor` ask the daemon whether it runs the
  pair only to say so; a daemon that does not answer within 2 seconds is left to the pair
  lock. The daemon's replies and the new `--json` outputs are documented in
  [docs/daemon-ipc.md](docs/daemon-ipc.md).
- `jumelle repair`: re-hashes every file on both sides and reconciles them in the pair's
  mode (refused while `paused`), deleting nothing: deletions it finds are held as a lot
  for `jumelle approve`, and later syncs keep them held whatever their mass-deletion
  limit, as every held lot (ADR 0021). It refuses `--allow-mass-delete`.
- `status.json` per folder pair (SPEC §12.3, ADR 0018), next to its state in
  `%LOCALAPPDATA%\jumelle\state`: state (`synced`, `syncing`, `pending`, `conflict`,
  `error`, `offline`), mode, counts (`queued_to_windows` and `queued_to_wsl`: queued
  changes make the state `pending`), the last and current round, conflicts with ids,
  blocked paths with their reasons, deletions held by the mass-deletion guard, and a
  heartbeat. `sync`, `run`, `watch`, daemon sessions and local triggers rewrite it
  atomically after each round and at least every 5 s. Schema 1 is a stable interface:
  [docs/status-and-events.md](docs/status-and-events.md).
- `jumelle status [--json]`: reads that file (no lock, no peer); a stopped session, a
  process that is gone or a heartbeat older than three intervals is `offline`. Exit code
  `0` synced, `1` syncing, pending, conflict or offline, `2` error or no status.
- `events.jsonl` (off by default): one JSON object per round, conflict, blocked path,
  held mass deletion, peer connection or loss, mode change and error, rotated by size.
  Turn it on with `--events` or a new `[status]` table in `jumelle.toml` (`events`,
  `events-max-size`, `events-keep`, `heartbeat`).
- Per-path conflict rules (ADR 0017): `conflicts` in `jumelle.toml` can be a table with a
  `default` policy and ordered `rules = [{ pattern, policy }]` (gitignore patterns, first
  match wins). `conflicts = "..."` keeps working; `--conflicts` replaces the default only.
- `jumelle conflicts [--json]`: lists conflicts frozen by their policy (id, both sizes and
  hashes, the deciding rule) and deletions held by the mass-deletion guard (lot id,
  side, count), from the saved state as a session would load it, without WSL; exit code
  1 if a conflict is frozen; a warning on stderr if the saved state or decisions are
  damaged. A conflict has one id everywhere: `conflicts --json`, `status.json` and
  `events.jsonl`. The JSON is documented in
  [docs/status-and-events.md](docs/status-and-events.md). A frozen conflict is kept through a round that cannot
  read its path (too large, locked, unreadable in WSL) and decided again once it can.
- `jumelle resolve <path> --keep alpha|beta`: resolves a frozen conflict in a round
  limited to that file; the other version goes to `.jumelle/conflicts/` first. Refused
  (exit code 2) if either side changed the file since it was reported; through the
  daemon, exit code 1 when no answer came in time.
- `jumelle approve <lot-id>`: applies the changes the mass-change guard held that the id
  listed, only where both sides still hold what they held, and says how many it left
  held under the lot's current id; an id the waiting lot was never given, or under
  which nothing still waits as it was, is refused (exit code 2), and so is an approval
  that would change a side the session's mode does not write (the lot keeps waiting). Held changes say which lot to
  approve, and the report's JSON has `held_lot`. Lot ids are never reused. `resolve` and
  `approve` update `status.json`.
- New files in the state folder: `<pair>.decisions` (held lot and frozen conflicts) and
  `<pair>.conflicts.jsonl` (one line per conflict decided by a policy, with the rule;
  rotated above 4 MiB, `<pair>.conflicts.1.jsonl` to `.3` kept).
- `--json` reports list `queued`; round causes `mode`, `flush`, `checkpoint`, `pull-now`,
  `resolve`, `approve`, `final-flush`; event `mode-changed`.
- Fuzz targets `decisions_decode`, `journal_decode` (the journal of the agreed state,
  replayed and recovered), `ipc_decode` (the daemon's named-pipe frames) and
  `sddl_decode` (the owner and label of whatever holds the daemon's pipe name).
- Resource limits (ADR 0023): an optional `[limits]` table in `jumelle.toml` with `cpu`
  (Jumelle's CPU time as a share of all logical processors, `"1%"` to `"100%"`; in WSL
  it counts the peer's scan and hashing, not its copies), `max-rate` (content bytes hashed plus copied per second, per side, at least
  `1MiB/s`) and `priority = "low"` (background CPU, I/O and memory priority for the
  worker threads on Windows; nice 10 and the idle I/O class in WSL). Limits make rounds
  longer, never different: steps that move a file aside and replace it never wait, and a
  stop lifts the limits for the final flush. Each daemon session has its own. The peer
  receives its limits at launch, in its environment (no protocol change), and slows its
  scan and hashing by at most 30 s per round; the stop grace and the final-flush bound
  grow by that much when it has limits. A 0.3.0 peer ignores them, and `sync`, `run` and
  the daemon warn once: run `jumelle install-peer`. Without `[limits]` nothing changes
  (measured: `docs/measurements/2026-12-22-resource-limits.md`). No memory limit: memory
  grows with the number of files (bounded by `max-entries`), and barely with `workers`.
  Any `[limits]`, `priority = "low"` alone included, copies replacing files first, then
  smallest first.

### Fixed

- `jumelle doctor` no longer asks forever to restart a distribution that is isolated
  already while another one has interop on or Docker Desktop shares mounts: it tells
  WSL's VM-wide registration from the distribution's own, and lists the Windows files
  Docker containers open to WSL apart from the drives.
- `jumelle doctor` no longer prints a run of spaces in the middle of its peer-version
  messages (a broken line continuation in 0.3.0).
- A missing or mistyped `--distro` shows the message of `wsl.exe` instead of raw bytes
  (`sync`, `run`, `watch`, `doctor`).
- `--reset-state` is no longer forgotten by `run`/`watch` when the first connection
  fails before the reset was written (WSL still starting, a peer lost before the first
  round started): it applies until a round has written its first-sync intent, and is not
  repeated after that, so an interrupted first round is recovered from the journal.
- A connection that fails after `wsl.exe` started no longer leaks a thread and a process
  handle.
- A peer can no longer hold a round forever by sending keepalives without answering: a
  wait for an answer fails after 15 times `idle-timeout` (30 minutes by default). A first
  scan of a very large WSL folder that takes longer needs a larger `idle-timeout` (or
  `"none"`); the error says so.
- Saving the state is retried when another program (an antivirus) briefly holds the file
  just written: the retry did not recognise that error.

### Security

- Terminal output escapes every Unicode format character (zero-width, invisible, tag
  characters, the byte-order mark, besides the bidirectional controls), the line and
  paragraph separators, and a backslash that starts `\u{` (shown `\u{5c}`, so a name
  cannot spell a fake escape). JSON outputs (`status.json`, `events.jsonl`, `--json`,
  `<pair>.conflicts.jsonl`) escape the same characters.
- `jumelle status` escapes the details of a damaged `status.json` it quotes in its error.
- The daemon IPC reports a pipe name held by an untrusted process (`Squatted`, with its
  pid and integrity level) instead of a misleading "probably running already"; the CLI
  warns and works locally. A failure to create the next listening instance no longer
  stops the daemon. A pipe whose only integrity labels are inherit-only is refused.
- A session's config is refused, when added and before each start, where the WSL side
  could rewrite it: on a share (`\\wsl$`, `\\wsl.localhost`, any UNC or device path) or
  inside another registered pair's Windows folder unless it is named `jumelle.toml`; so
  is a pair whose Windows folder would hold another session's config. Folders are compared
  by their real location (junctions, symbolic links, `subst` drives, 8.3 names, `\\?\`
  paths).
- `jumelle doctor` warns when WSL interop is enabled in the distribution: a process
  there can start Windows programs as the user, outside every guard. It also warns while
  Windows drives are mounted there (by default `C:` at `/mnt/c`, writable). SPEC §9.1 and
  the README say to turn both off where an untrusted agent runs: `[interop]` and
  `[automount]` in `/etc/wsl.conf`, and no Windows drive in `/etc/fstab`. Since root can
  mount a drive whatever `wsl.conf` says, it also warns when the default WSL user is root,
  in a group that can become root or drive containers (`sudo`, `wheel`, `admin`, `root`,
  `docker`, `lxd`, `incus`, `incus-admin`, `libvirt`, `disk`), or can write to Docker's socket
  (root-equivalent, and able to reach the drives through Docker Desktop); its "no drive
  mounted" line states that condition.
- `read_events` skips lines over 1 MiB and reads at most 256 MiB of a file.
- Dependency audit in CI: `cargo deny check` (`deny.toml`) fails on any RustSec
  vulnerability or unsound advisory, a yanked crate, a licence that is not compatible with
  MIT, or a crate from outside crates.io.
- Nightly fuzzing: every cargo-fuzz target runs for 5 minutes each night
  (`.github/workflows/fuzz.yml`), starting from a committed seed corpus (`fuzz/seeds`).
  Each target first ran for 10 minutes with no crash, timeout or out-of-memory input
  (`docs/measurements/2026-12-18-fuzzing.md`).

### Changed

- **BREAKING** (see "Upgrading from 0.3"): sides are written `"windows"` and `"wsl"` in
  every JSON output (`status.json`, `events.jsonl`, `--json` reports, `conflicts --json`),
  as `conflicts.jsonl` and `restore --json` already did; Jumelle still reads the earlier
  `"Windows"`/`"Wsl"`. `conflicts --json` and `sync --json` escape control and
  bidirectional characters as `status.json` does.
- `jumelle watch` is now `jumelle run` under its old name: Ctrl+C runs a final flush before
  it exits (a second Ctrl+C stops at once), and its exit code says whether the pair
  converged.
- `wsl.exe` (the peer) runs in a hidden console of its own: Ctrl+C reaches only Jumelle,
  which can still flush over it, and no console window opens for a background session.
- `direction` in `jumelle.toml` is now the older name of `mode`; setting both is an error.
- The "already running" message says what may own the pair (the daemon, a `run` or
  `watch`, another command) and points to `jumelle flush` and `jumelle run --take-over`.
- The agreed state is now a snapshot plus a journal (ADR 0016): `<pair>.state` (format 3)
  and a new `<pair>.journal` (format 2) in the state folder. Each sync writes and flushes
  an intent before it changes either side, records changes as they land (copies to
  Windows at least every 100 ms and every 512 files) and ends with a commit, so a sync
  killed part-way (or after a power cut) is recovered by the next one, which re-checks
  both folders instead of forgetting what was done: changes made after the interruption
  are no longer mistaken for conflicts. Rounds left open by a crash stay open until a full
  round recovers them. A round that changes nothing no longer rewrites the state, and a
  round that changes a few files writes a few records instead of the whole state. The
  snapshot and the decisions file are written through temporary files of their own.
- The 0.3 state is migrated automatically (see "Upgrading from 0.3").
- A state written by a newer Jumelle is refused with an error (exit code 2) naming the
  file, instead of being read as "no state"; `--reset-state` starts over.
- If the intent cannot be written (disk full, permissions), the sync stops before
  changing anything (exit code 2).
- The mass-deletion guard is now the mass-change guard (ADR 0021, see "Upgrading from
  0.3"): on the Windows side it counts the existing files a round would replace with
  WSL's version together with the deletions, against the same `mass-delete` threshold,
  and holds all of them as one lot. A held overwrite leaves both sides and the agreed
  state untouched and is reported as skipped with reason `MassOverwrite` (the `--json`
  report, `status.json`, `events.jsonl`); a replacement of a folder by a file or of a file
  by a folder is never half held, the paths below it wait with it. `jumelle approve`
  applies a held overwrite only while both sides still hold what they held, WSL's new
  version included. `jumelle repair` holds the overwrites it finds too. `status.json`
  gains `counts.held_overwrites` and `held_lots[].deletions`/`.overwrites`
  (`counts.held_deletions` now counts deletions only); the `mass-deletion-held` event and
  `conflicts --json` gain `deletions` and `overwrites`; `jumelle conflicts` and
  `jumelle status` print both counts. The decisions file is format 3.
- A held change stays held by path in every later round, full or targeted, until it is
  approved, resolved, applied by `--allow-mass-delete` or no longer a change the guard
  counts; held changes do not count toward the limit of the round's other changes; new
  held changes join the waiting lot, which a round never replaces with a subset. Each
  held change records the lot id at which its current version was first held; the lot
  takes a new id only when its content changes, and `jumelle approve <id>` applies the
  changes held at or before that id that are unchanged. The `mass-deletion-held` event
  follows the held counts, not the id (status.json shows the current id). The separate
  repair-pinned lot is gone: every lot is sticky.
- A damaged decisions file makes the next lot ids start 2^32 above what the journal
  shows (the floor is written back): if the journal had lost its tail too, an id could
  otherwise repeat a held lot's, and a stale `jumelle approve` apply a lot nobody
  reviewed.
- `--allow-mass-delete` on `jumelle run` and `jumelle watch` approves the first full round
  only, in whichever connection it happens, if it starts within 10 minutes of the start
  of the command; a round that fails before it starts applying
  approved changes does not use it, one that starts applying them does, even if it fails
  later. `jumelle status` points to `jumelle approve <lot-id>` for a held lot.
- Trash pruning never deletes, for size, a batch less than 24 hours old (one dated in
  the future counts as recent); the age limit still applies. No protocol change.
- The shipped crates share one version (`[workspace.package]`) and are not published:
  Jumelle is a command-line tool, with no Rust API kept stable between releases.
- Dependencies: cap-std and cap-fs-ext 4.0.3 (the confinement layer: no change in how paths
  are resolved or links refused), getrandom 0.4, windows-sys 0.101. MSRV stays 1.88.
- CI actions: checkout 7, upload-artifact 7, download-artifact 8, action-gh-release 3.
  The release workflow checks the tag against the versions of both `jumelle-cli` and
  `jumelle`.
- A nightly job runs the real Windows ↔ WSL suite on a hosted Windows runner, without its
  two heavy cases (`.github/workflows/wsl.yml`), and another the long simulations
  (`.github/workflows/simulation.yml`). The simulation also models power cuts.

## [0.3.0] - 2026-12-18

### Upgrading from 0.2

- Run `jumelle install-peer` (or `jumelle doctor`, which says so): the wire protocol is
  now 4, and an older peer is refused with a message pointing to `install-peer`.
- The first sync after upgrading has no agreed state yet and behaves like 0.2 once: it
  copies what each side lacks, reports different contents as conflicts and deletes
  nothing. From the second sync on, edits, deletions and renames propagate.
- Each root gets a `.jumelle/` folder (tree identity, trash, conflicts). It is never
  synced, but add `.jumelle/` to your `.gitignore` (`jumelle init` reminds you when the
  Windows folder is a git checkout; it never edits your files).
- New flags: `--conflicts`, `--allow-mass-delete`, `--reset-state`, `--no-hash-cache`
  (`sync`, `watch`); `--wsl` (`sync`, `watch`, `doctor`, `restore`) for running from
  the Windows project folder without a config file;
  `--poll`, `--debounce`, `--max-delay`, `--rescan` (`watch`); the new
  `jumelle restore` command. New `jumelle.toml` keys: `conflicts`, `mass-delete`,
  `hash-cache`, `[watch]`.

### Security

- Settings files are never copied from WSL to Windows: `.jumelleignore`, the configured
  ignore file, `jumelle.toml` at any depth, and a `--config` file inside the Windows
  folder. A WSL agent could otherwise un-exclude files with negations, or choose the
  program started in WSL. Such a file is reported as skipped with reason `Protected`.
- A settings file deleted or changed in WSL is restored there from Windows (the WSL
  version goes to `.jumelle/conflicts`), and reported as skipped with reason
  `Protected`; it is never deleted or replaced on Windows.
- Every list the peer sends is capped at 1 GiB in total (each message was already capped
  at 16 MiB), and the peer's restore and listing replies are validated like its scans:
  batch names, paths, duplicates and prefixes.
- Fuzz targets for every protocol 4 message the controller decodes (a full round, a
  scoped round, restore, idle frames) and for the saved state and hash cache decoders.
- Text from the peer (skipped paths, details, stderr) is escaped before it is printed:
  control and bidirectional formatting characters become `\u{..}`, so it cannot inject
  terminal escape sequences.

### Added

- **`jumelle restore`** (ADR 0013): `jumelle restore --list [--side windows|wsl]
  [PATH-PREFIX]` lists the versions kept in `.jumelle/trash` and `.jumelle/conflicts` on
  both sides, newest first, with stable IDs (`trash/<batch>/<path>`). `jumelle restore
  <ID|PATH> [--side ..] [--to NEW-PATH]` copies one back on its own side; it never
  replaces a different file (use `--to`), and the next sync copies it to the other side.
  Takes the pair lock; `--json` supported. Wire protocol 4 gains the `Preserved` and
  `Restore` requests (reinstall the peer).
- A folder deleted on one side that still holds excluded or unsyncable entries on the
  other is kept there, dropped from the agreed state and reported once (reason
  `Changed`), instead of being reported again at every sync.
- `jumelle doctor` fails with the `install-peer` hint when the installed peer speaks
  another protocol, and warns when it is another release.
- `jumelle init` prints a hint when the Windows folder is a git checkout whose
  `.gitignore` lacks `.jumelle`.
- `jumelle-bench --state` and the `rename_on_windows`, `rename_on_wsl`,
  `delete_on_windows`, `delete_on_wsl` scenarios.
- **Edits, deletions and folders are propagated** (ADR 0011). Each sync compares each side
  with the agreed state, what both folders held after the last completed sync, saved in
  `%LOCALAPPDATA%\jumelle\state` (checksummed, written by temp file and rename, only after
  a completed sync; never by a dry run). Renames, empty folders, folder deletions and
  file/folder changes converge. A deletion against an edit keeps the edit.
- A replaced or deleted file is moved to `.jumelle/trash/<batch>/` on its own side, a
  conflict loser to `.jumelle/conflicts/<batch>/`. The trash is pruned after each full
  sync (older than 7 days, then oldest first above 2 GiB); conflicts are kept. `.jumelle/`
  is never scanned or synced.
- Conflicts are decided by a policy: `--conflicts alpha-wins|beta-wins|freeze` and
  `conflicts = "..."` in `jumelle.toml` (default `alpha-wins`: Windows wins, the loser is
  kept). `freeze` keeps both and reports the conflict as before.
- Tree identity (`.jumelle/id` in each root): a root that does not match the saved state
  stops the sync with exit code `2` and a message pointing to `--reset-state`, instead of
  reading an emptied or replaced folder as deletions.
- Mass-deletion guard: a sync that would delete more than `max(count, fraction × synced
  files)` on one side (default 1000 and 0.2) holds those deletions back, reported as
  skipped with reason `MassDeletion` (exit code `1`). `--allow-mass-delete` applies them;
  `mass-delete = { count = .., fraction = .. }` in `jumelle.toml` sets the threshold.
- `--reset-state` forgets the saved state; the next sync behaves like a first sync.
- One owner per pair of folders: a `sync` or `watch` holds an exclusive lock
  (`<pair>.lock` next to the state file) for its whole run. A second one on the same pair
  stops with exit code `2` and "another jumelle (sync or watch) is already running for
  this pair of folders (lock: ...)", instead of racing on the state and applying the same
  deletions twice. The lock is an OS lock (share mode on Windows, `flock` on Linux),
  released when the process ends, even if killed. `watch` keeps it across reconnections.
  Library: `SyncOptions::keep_pair_lock`; sessions without `state_dir` take no lock.
- `--json` reports gain `deleted_windows`, `deleted_wsl`, `deleted` (`path`, `side`,
  `kept`) and `resolved` (`path`, `winner`, `kept`).
- **Renames and moves are renames** (ADR 0012): a file renamed or moved on one side (and
  so a whole folder moved) is renamed on the other side, by handle and without replacing
  anything, instead of being copied again and the old file trashed. Detected by content
  (`Version`), paired in path order; a rename plus an edit is still a deletion plus a
  copy. Moves are not deletions for the mass-deletion guard. Reports gain `moved`
  (`from`, `to`, `side`), `moved_windows` and `moved_wsl` (library `SyncReport::moved`,
  `Moved`; `--json` too), and the summary line "moved N on Windows, M in WSL". Wire
  protocol 4 (unreleased) gains a move list and move outcomes: reinstall the peer.
- Library: `SyncOptions::state_dir`, `reset_state`, `conflicts` (`ConflictPolicy`),
  `allow_mass_delete`, `mass_delete`, `trash_retention`; `SyncReport::resolved`,
  `deleted`, `deleted_windows`, `deleted_wsl`; `Resolved`, `Deleted`;
  `SkipReason::MassDeletion`.
- `jumelle watch` is event-driven: native watchers on both sides (inotify in the peer,
  `ReadDirectoryChangesExW` on Windows) produce hints, batched by `--debounce` (100 ms) and
  `--max-delay` (1 s), and each batch is a targeted round that scans only the changed
  folders on both sides. Full scans at start, after reconnection, when a watcher reports
  lost events, when the exclusions change and every `--rescan` (5 min). Transient failures
  are retried without new events.
- `[watch]` table in `jumelle.toml` (`events`, `debounce`, `max-delay`, `rescan`,
  `interval`); `--poll` keeps the old timed behaviour. `--json` reports gain `targeted`.
- Library: `jumelle::watch`, `WatchOptions`, `WatchEvent`, `StopToken`; `SyncReport::targeted`.

- `SyncOptions::protect` and `protect_path`, `SkipReason::Protected` (`"Protected"` in
  `--json`), `jumelle::printable`.
- Persistent Windows hash cache (ADR 0009): `jumelle sync` no longer opens Windows files
  that have not changed since the last run, so Defender does not scan them again. Stored
  in `%LOCALAPPDATA%\jumelle\hash-cache`, checksummed, racy rule kept. `--no-hash-cache`
  and `hash-cache = false` turn it off; `SyncOptions::hash_cache_dir` (off by default in
  the library).

### Performance

- A file deleted in WSL is moved to the Windows trash by threads grouped by folder, like
  moves: deleting 2 000 files in WSL took about 9 ms per file to apply on Windows, now
  0.69 s in all (machine loaded).
- A durable batch of one file (the tree identity on the first sync, a restore) is flushed
  with `fdatasync` on that file instead of `syncfs`, which also wrote back whatever else
  WSL held dirty: first sync of a freshly written 256 MiB file to Windows 3.3 s → 2.3 s.
- With the agreed state and hash cache (the CLI), the no-op check of 4 000 files is
  13–16 % faster than in 0.2; copies are within noise. Measurements:
  `docs/measurements/2026-12-15-agreed-state.md`.

- Files copied to Windows are written in an order that alternates between folders, since
  NTFS serializes creations within one folder: 10 000 source files 28–32 s → 24–27 s.
- Windows files are hashed by up to `4 × workers` threads (at most 32), which keeps more
  Defender scans in flight: first sync of 10 000 source files to WSL 17.3–18.5 s →
  13.6–14.6 s.
- No-op check of 10 000 Windows files 0.38–0.41 s → 0.23–0.27 s (hash cache).
  Measurements: `docs/measurements/2026-12-14-windows-hot-paths.md`.

### Fixed

- A folder that could not be created (for example a symlink in its place in WSL) is no
  longer reported in addition to the file below it: one skip per cause.
- The peer could run out of file descriptors with many workers (`EMFILE`, files reported
  as skipped): it now raises its soft descriptor limit toward the hard limit, and bounds
  the files a durable batch keeps open and the directory handles it caches.

### Changed

- Minimum supported Rust version is now 1.88 (needed by `ignore` 0.4.30).
- **Wire protocol 4**: the peer reports its tree identity and folders, the controller
  sends displacements and folder operations, the peer reports their outcomes. **Not
  compatible with 2 or 3**: run `jumelle install-peer` after upgrading; an older peer is
  refused with a message saying so.
- The first sync after upgrading has no agreed state and behaves like 0.2 (copies what each
  side lacks, reports different contents as conflicts, deletes nothing); later syncs
  propagate edits and deletions, and resolve those conflicts by the policy.
- Empty folders are now created on the other side.
- A file that could not be read during a scan is held at its agreed state, never taken as
  deleted.
- Wire protocol 3 (hint and pong frames, `Watch`/`Ping`/`Unwatch` requests, scoped rounds).
  **Not compatible with 2**: run `jumelle install-peer` after upgrading; an old peer is
  refused with an explicit message. One-shot `sync` is otherwise unchanged.
- `jumelle watch --interval` now means the poll interval used when events are off or
  unavailable (it was the only mode).

## [0.2.0] - 2026-12-12

### Added

- The `jumelle` command: `sync`, `watch`, `init`, `install-peer`, `doctor` (ADR 0006).
- `jumelle.toml` configuration; flags override it. `--json` reports; exit codes `0`
  converged, `1` conflicts or skipped paths, `2` error.
- Exclusions in gitignore syntax from the config, `--ignore` and `.jumelleignore`.
- Options: `direction` (one-way sync), `durability` (`durable` or `fast`), `dry_run`,
  `max_file_size`, `max_entries`, `workers`, `idle_timeout`, progress callback.
- `Session`: repeated passes over one peer process with warm caches (hash cache with the
  racy-git rule, directory handles).
- Release workflow: `jumelle.exe` plus static Linux peers (x86_64, aarch64), checksums.
- Benchmark harness `jumelle-bench` with canary; measurements in `docs/measurements`.
- Stress and comparison harness `jumelle-stress` (scale, one huge folder, deep paths, 4 GiB
  files, concurrent edits, hostile names; tar, robocopy, rsync, cp). Results in
  `docs/measurements/stress-2026-12-12.md`.
- `JUMELLE_TRACE=1` prints each phase of a round (forward it to the peer with
  `WSLENV=JUMELLE_TRACE/u`).
- In-process end-to-end test suite (`tests/local.rs`) that runs on Windows and Linux CI.

### Changed

- **Wire protocol 2** (ADR 0005): framed, chunked lists, keepalives, many rounds per
  session. A 0.1 peer is reported as outdated.
- **Full-duplex, parallel data phase**; files are published atomically and never replace
  an existing file (`O_TMPFILE` + `linkat` on Linux, delete-on-close temp + no-replace
  rename by handle on Windows). The staging folder next to each root is gone.
- **Skip and continue** (ADR 0004): symlinks, special files, hard links, invalid or
  non-UTF-8 names, oversized files, cloud placeholders, case collisions, file/folder
  clashes, files changed during the copy and files created meanwhile are reported with a
  typed `SkipReason` instead of aborting the pass.
- A missing root folder is created on first sync. `FolderPair::windows_root` must be
  absolute; an empty `distribution` means the WSL default; `~/` works for the Linux root
  and the peer path.
- Error messages include what the peer printed (`wsl.exe` UTF-16 output decoded) and a
  hint when the peer is missing.

### Fixed

- Per-file `fsync` and link operations made copies cost ~5 ms per file: 2 000 small
  files to WSL now take ~0.5 s instead of 10.6 s.
- Quadratic directory listings when receiving many files into one folder.
- Manifests over 8 MiB failed well below the entry limit.
- The TCP peer timed out after 30 s during long scans; the peer's stdout was
  line-buffered.
- TCP transport: the WSL localhost relay deadlocks when both directions carry bulk data
  at once, which hung two-way syncs; the data phase is now half-duplex over TCP. A peer
  whose port the relay never exposes is replaced (previously the pass failed after 30 s,
  about one start in fifteen). The idle watchdog now also covers TCP.
- `Readme`/`README`-style case collisions no longer abort the pass.
- Files were opened and read one at a time by the sending side, so a tree Defender had
  not scanned yet went at ~200 files/s: 100 000 fresh files to WSL took 505 s. Up to
  `workers` threads now open and read ahead of the stream, in a bounded window; the same
  run takes 78 s.

### Known limitations

- Edits and deletions are not propagated; a file changed on one side after it was synced
  is reported as a conflict. This needs the agreed state described in SPEC §4.
- Empty folders, permissions and timestamps are not replicated.
- The hash cache lives in memory: each `jumelle sync` re-hashes both trees. A no-op
  check of 100 000 files took 3 s to 66 s in our runs, depending on whether Defender had
  already scanned the files. `jumelle watch` keeps the cache between passes. (The Windows
  cache is kept between runs since 0.3.0.)

## [0.1.0]

- First library release: copy of files present on one side over `wsl.exe` stdio or
  authenticated loopback TCP; divergent files reported.
