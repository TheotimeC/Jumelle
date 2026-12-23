# Jumelle — Specification v0.1

> Jumelle ships the `jumelle` command (ADR 0006); its Rust crates are internal (§17.1 #5).
> Commands in
> the target CLI and config examples of §12 that do not exist yet (`jumelle peer` as a
> subcommand, the `[session]` and `[transport]` tables) describe the design, not the
> current command line; the "as built" notes say what exists.

Status: **partially implemented** (Jumelle 0.3: the agreed state of ADR 0011, the move
detection of ADR 0012 and the `restore` command of ADR 0013; 0.4: the journal and
intent log of ADR 0016; per-path conflict rules and the `conflicts`, `resolve` and
`approve` commands of ADR 0017; `status.json`, `events.jsonl` and `jumelle status` of ADR 0018;
the daemon IPC of ADR 0019; `jumelle run`, the daemon, sessions, direction modes and
`jumelle repair` of ADR 0020; the mass-change guard of ADR 0021; the Windows store outside
the folder, `store-dir`, of ADR 0022; the resource limits of ADR 0023; the WSL store
outside the folder, `wsl-store-dir`, of ADR 0027).
Implemented: the `jumelle` CLI; one-shot and repeated sessions over both
transports; three-way reconciliation against a persisted agreed state (§4.2), so creations,
modifications, deletions, renames, empty folders and file/folder changes propagate both
ways, a rename or move on one side being a rename on the other (§8.4 step 4); conflict policies `alpha-wins` (default), `beta-wins` and `freeze` (§4.3), with
per-path rules and `jumelle resolve` for frozen paths (ADR 0017); the trash and conflicts
stores with trash pruning (§8.5); tree identity (I7); the mass-change guard (§8.6,
approval of the held lot with `jumelle approve <lot-id>`, or `--allow-mass-delete`); atomic
create-if-absent publication with optional durability (ADR 0005); skip-and-continue for
hostile or unreadable entries (ADR 0004); gitignore exclusions; a persistent Windows hash
cache (ADR 0009); one owner per pair through a lock file (§5); `jumelle restore` to list
and restore kept versions on either side (ADR 0013, create-if-absent). `jumelle watch` is event-driven (§7.5): it follows changes with native
watchers and targeted rounds that propagate edits and deletions too. The state store of
§11 (ADR 0016): a snapshot plus an append-only journal, an intent flushed before any
round changes a side, entries recorded as the Windows side's actions land, recovery of an
interrupted round by re-checking both sides, compaction, versioned formats with the 0.3
snapshot migrated. `jumelle conflicts` lists what waits for a decision (ADR 0017). Status and
events (§12.3, ADR 0018): `status.json` per pair with a heartbeat, optional rotated
`events.jsonl`, and `jumelle status [--json]`. Controller (§5.4, ADR 0020): `jumelle run` in
the foreground with a final flush, the per-user daemon hosting registered sessions over the
named pipe of ADR 0019, direction modes and triggers (§4.1) decided in the core, and the
same commands through the daemon or, when nothing owns the pair, run alone (a foreground
`jumelle run` cannot be steered). One-command setup, autostart at logon and isolation of a
WSL distribution (§12.1, ADR 0024). The remaining guarantees and milestones below are design
targets. This
document is the source of truth for scope, guarantees and architecture. When code and
spec disagree, fix one of them in the same change and say which in the commit message.

---

## 1. Purpose

Jumelle keeps two copies of a directory tree in sync, one on Windows (NTFS) and one on
Linux (ext4, typically inside WSL2 or a container), **fast** and **safely**.

The motivating case: a project lives on `C:\` so Windows tools (editors, `git.exe`,
Explorer) can use it, while a build or a sandboxed AI coding agent works on a Linux copy,
because touching files across the WSL2 boundary (9P / virtiofs) costs one round trip per
metadata operation. Measured on a reference workstation, a 13-step file-heavy benchmark took
**1 215 381 ms over virtiofs and 5 226 ms on native ext4** (×232). Jumelle makes the ext4
copy usable without giving up the Windows copy.

What makes it different from general-purpose sync tools:

1. **Built for the Windows ↔ Linux boundary**: NTFS semantics (case, 8.3 short names,
   reserved names, reparse points, antivirus latency) and WSL2 transports are first-class,
   not afterthoughts.
2. **The Linux side may be hostile.** The peer can be a sandbox where an untrusted agent
   writes arbitrary names and contents. Nothing it writes can make Jumelle write outside
   the Windows root, into `.git`, or destroy a Windows file without keeping a copy.
3. **Nothing is ever destroyed silently.** Every overwritten or deleted version is kept
   (conflicts store, trash) until retention expires, and every unsynced path is reported
   with a reason.
4. **Proven by simulation.** The core is deterministic and I/O-free, and is tested by
   deterministic simulation with injected faults, not only by example tests.

### Non-goals (v1)

- Syncing more than two endpoints, or Linux ↔ Linux, or macOS.
- Network sync over the internet (transports are pluggable, but v1 is tuned for local).
- Syncing `.git` directories file-by-file (tools should exchange git objects, e.g. bundles).
- A GUI. Jumelle exposes a status file and an event stream; UIs consume them.
- Running as a privileged service. Everything works as a standard (non-admin) user.

---

## 2. Vocabulary

| Term | Meaning |
|---|---|
| **alpha** | The Windows endpoint (NTFS root). Runs the controller. Trusted. |
| **beta** | The Linux endpoint (ext4 root). Runs the peer. **Untrusted.** |
| **controller** | The `jumelle` process on Windows: owns state, decides, applies on alpha. |
| **peer** | The `jumelle peer` process on Linux: scans, reads and writes beta on request. Makes no decisions. |
| **session** | One alpha root + one beta root + configuration + state. |
| **agreed state** | Per path, the last version both sides were known to hold (content hash + per-side metadata). |
| **cycle** | Scan (or use change hints) → reconcile → plan → apply → record. |
| **plan** | The list of actions the core decides for a cycle. |
| **lot** | A bounded group of actions applied together. |
| **tree identity** | A random id stored with each root and in the state; proves both roots are the ones the state describes. |

---

## 3. Guarantees (invariants)

These are checked by the simulation harness after every step (§14.3). A change that can
violate one of them is a bug, whatever its performance benefit.

| Id | Invariant |
|---|---|
| **I1 No loss** | Before Jumelle replaces or deletes a file, it durably preserves the version it actually displaces. That version remains recoverable across crashes until its retention policy permits removal. If preservation cannot be guaranteed, leave the file in place and report the path as blocked. Changes made solely by external writers are outside this guarantee. |
| **I2 Convergence** | With no new writes, both trees are equal (modulo exclusions and paths listed as blocked with a reason) after at most two cycles. |
| **I3 Idempotence** | A cycle that follows a converged cycle applies no action. |
| **I4 Confinement** | No write ever happens outside the alpha root or the beta root, nor inside a protected path (`.git` by default), whatever the names the beta side contains. |
| **I5 Visibility** | Every path that is not converged appears in status with a machine-readable reason. |
| **I6 Bounded deletion** | No lot deletes more than the configured threshold (count and fraction of the tree) without explicit approval. On the Windows side, existing files a lot would replace with the Linux side's content count with its deletions (ADR 0021). |
| **I7 Identity** | No reconciliation happens if either root's tree identity differs from the state's. An emptied or re-created root is never read as "everything was deleted". With the Windows store outside the folder (`store-dir`, ADR 0022), the identity is bound to the folder's NTFS identity, and a full scan that finds no synced file while WSL still holds agreed files is refused. |
| **I8 Crash safety** | Killing any process at any instant, then restarting, preserves I1 and reaches I2. |

---

## 4. Sync model

### 4.1 Directions and phases

A session is always bidirectional in its state, but the engine exposes **direction
control** so integrators can choose when each direction runs:

| Mode | Behaviour |
|---|---|
| `two-way` | Both directions continuously (default for general use). |
| `push-only` | Only beta → alpha is applied; alpha changes are detected and queued. |
| `pull-only` | Only alpha → beta is applied; beta changes are detected and queued. |
| `paused` | Detection continues, nothing is applied. |

Plus explicit triggers: `flush` (run a cycle now and wait), `checkpoint` (both directions,
then wait), `pull-now` (alpha → beta now and wait, with a timeout).

**Turn-based integration (reference integration for agents)**: run `push-only` while an
agent works; call `pull-now` (blocking, bounded) right before each agent turn starts;
call `flush` when the turn ends. Alpha edits made during a turn reach beta at the next
turn; the agent never sees files change under it mid-turn. This is a policy built from the
primitives above, not a special code path.

> As built (ADR 0020): a mode is a `Direction` of the core (`paused` is the new
> `Neither`). Reconciliation lists each path a forbidden side would have received in
> `queued` and keeps its agreed entry, so the first round whose mode allows it applies it;
> widening the mode runs a full round at once. Queued changes do not make a round
> unconverged (exit 0 when what the mode allows is published); `status.json` shows them
> (`mode`, `counts.queued_to_windows|wsl`, state `pending`). `flush` is a full round in
> the mode, `checkpoint` one in both directions, `pull-now` one alpha → beta; `resolve`
> and `approve` run in the mode, and `approve` is refused while `paused`. The final flush
> on stop is a round in the mode (a paused session applies nothing). Set by
> `mode = "..."` in `jumelle.toml`, `--mode`, or `jumelle mode` for a daemon session.

### 4.2 Reconciliation rules

Three-way comparison of agreed state, alpha scan and beta scan, per path:

| alpha | beta | Action |
|---|---|---|
| modified/created | unchanged/absent | copy alpha → beta |
| unchanged/absent | modified/created | copy beta → alpha |
| deleted | unchanged | delete on beta (to trash) |
| unchanged | deleted | delete on alpha (to trash) |
| deleted | modified | the modification wins (recreate on alpha) |
| modified | deleted | the modification wins (recreate on beta) |
| modified | modified, same content hash | converge, no write |
| modified | modified, different | **conflict** → policy (§4.3) |
| file | directory (or reverse) | directory wins, file goes to conflicts |
| any | target blocked (locked, unpublishable, special) | path reported, others continue |

"Modified" is decided by comparing each side to **its own** recorded metadata, never to the
other side's (no cross-side mtime comparison, ever). Doubtful cases are settled by hash
(§7.4).

### 4.3 Conflict policy

| Policy | Behaviour |
|---|---|
| `alpha-wins` **(default)** | Alpha's version is applied to beta; beta's version is **moved to the conflicts store**. Nothing to do for the user. |
| `beta-wins` | Symmetric. |
| `freeze` | Nothing applied for that path; both versions stay in place; path reported until resolved by `jumelle resolve`. |

The default is the simplest one: conflicts resolve themselves, Windows wins, and the losing
version is kept. Finer control is opt-in:

- **Per-path rules**: an ordered list of gitignore-style patterns, each with a policy; the
  first match wins, the session default applies otherwise.
  ```toml
  [conflicts]
  default = "alpha-wins"
  rules = [
    { pattern = "generated/**", policy = "beta-wins" },   # files the Linux side owns
    { pattern = "*.lock",       policy = "freeze" },      # decide by hand
  ]
  ```
- **Manual resolution** of frozen paths: `jumelle resolve <path> --keep alpha|beta`.
- **Restore**: `jumelle restore <conflict-id>` puts a preserved version back (the current
  one goes to the conflicts store in turn). As built (ADR 0013): `jumelle restore` copies
  a kept version back only where nothing different is in the way, and suggests `--to`
  otherwise.

There is deliberately no "newest wins" policy: it would require comparing mtimes across
sides, which the design forbids (clock drift between Windows and the WSL2 VM).

The loser is always preserved (I1). The conflicts store records path, hash, side, time and
the rule that decided.

> As built (ADR 0017): `conflicts` in `jumelle.toml` is a policy name (0.3) or the table
> above; `--conflicts` replaces `default` only. Patterns are gitignore patterns (`ignore`
> crate), matched case-insensitively against the path and its parents; `!` negations,
> comments and empty patterns are refused. Rules come only from the Windows-side config
> (ADR 0007). Frozen conflicts are recorded per pair in `<pair>.decisions` (both versions,
> the agreed state, the rule) and listed by `jumelle conflicts [--json]` (exit 1 if any)
> without a peer or the pair lock. `jumelle resolve <path> --keep alpha|beta` runs a
> targeted round on that one path after checking that both sides still hold the reported
> versions (each against its own record) and the agreed state did not change; otherwise
> it changes nothing and fails (exit 2). The record of the deciding rule is kept on the
> controller, in `<pair>.conflicts.jsonl` (one JSON line per conflict decided by a policy:
> time, path, loser's side, where it was kept, its size and hash, winner, winner's hash,
> rule), not in the stores inside the trees, where WSL's copy would be untrusted.

---

## 5. Architecture

### 5.1 Workspace layout

```
crates/
  jumelle-core/       no I/O, no clock, no threads: paths, rules, state model,
                       reconcile, planner, protocol messages, error types
  jumelle-proto/      framing, codec, versioning, flow control (no I/O: works on byte buffers)
  jumelle-fs/         trait FileSystem + impls: ntfs (cfg windows), posix (cfg unix), mem (sim)
  jumelle-transport/  trait Transport (bidirectional byte stream) + impls: process stdio,
                       tcp+token; later vsock
  jumelle-engine/     session driver: event loop, scheduling, watchers, executors, state store
  jumelle-sim/        deterministic simulation harness (mem fs, simulated transport,
                       fault injection, scripted and random actors)
  jumelle-cli/        the `jumelle` binary (controller CLI and `jumelle peer`)
  jumelle-bench/      benchmark harness (§13)
fuzz/                  cargo-fuzz targets (protocol decoder, path parser, state journal)
docs/                  this spec, ADRs (docs/adr/NNNN-title.md), measurements
```

The engine crate is `jumelle` (it also builds the native Linux helper `jumelle-peer`), the
CLI crate `jumelle-cli`. Every crate is internal (`publish = false`, §17.1 #5), the
prototype crates included.

### 5.2 Sans-I/O core

The core is a pure state machine: `fn step(state, event) -> (state, Vec<Command>)`.
Events are scan results, change hints, action results, timer ticks, user triggers.
Commands are "scan this", "read this", "write this", "move this to trash", "persist this".
The engine executes commands through the `FileSystem` and `Transport` traits; the
simulation executes them against in-memory implementations with a seeded scheduler.

Consequences, all mandatory:
- No `std::fs`, `std::time`, threads or randomness in `jumelle-core` and `jumelle-proto`.
- Time and randomness enter as event fields or injected providers.
- The same core binary logic runs in production and in simulation.

### 5.3 Processes

```
Windows                                          Linux (WSL2 distro or container)
Jumelle (controller)                            Jumelle peer
  state store, core, alpha executor   <-- one bidirectional byte stream -->   beta executor
  watcher (ReadDirectoryChangesExW)                                            watcher (inotify)
  status.json, events.jsonl
```

- The controller starts the peer through a transport (e.g. `wsl.exe -d <distro> --exec
  Jumelle peer --root <path>`, or `... podman exec -i <container> Jumelle peer ...`).
- One long-lived stream per session. The peer exits when the stream closes.
- The peer keeps no authoritative state (only caches); losing it loses nothing.

### 5.4 Two ways to run the controller

| Way | Use | Lifetime |
|---|---|---|
| **Foreground** — `jumelle run [<session>]` | scripts, CI, integrations that own the lifecycle (e.g. a launcher that starts and stops sync with an agent session) | until Ctrl+C or the parent exits; final flush on exit |
| **Background** — `jumelle daemon start` | everyday use: sessions keep syncing while the user works | until `jumelle daemon stop` or logoff |

Rules:
- **One daemon per Windows user**, running as that user, no admin, no Windows service.
  Autostart at logon through a value of the user's `Run` key (ADR 0024): written by
  `jumelle up`, removed by the `jumelle down` of the last session. It names
  `jumelle-background.exe`, which runs `jumelle daemon start` without a console window.
- The CLI talks to the daemon over a **named pipe** whose ACL grants access to the current
  user only (`\\.\pipe\jumelle-<user SID>`). Commands (`status`, `flush`, `mode`,
  `resolve`…) go through the daemon when it runs.
- A session is owned by **exactly one** controller at a time, enforced by an exclusive lock
  file in the session's state directory. `jumelle run` on a session owned by the daemon
  refuses with a clear message (or `--take-over` asks the daemon to release it).
- Both ways run the same engine code; the daemon only adds the IPC server and the session
  registry.
- Stopping either way does a final flush and refuses to report success if paths remain
  unpublished (exit code 1). A stop is read before every round, also while rounds run back
  to back. A round in progress finishes first, unless the peer keeps the session waiting
  for 30 s in total after the stop; the final flush then has 5 minutes of waiting of its
  own (at most 15 × `idle_timeout`). With `[limits]` (§13.3), both bounds grow by the
  peer's sleep budget (30 s at most), and a stop lifts the controller's pacing at once. Waiting is the time spent waiting for the peer's
  answers and in writes it had not read yet, all waits added up however short (so a
  large push the peer drains slowly counts too). Keepalives prove the peer alive, not
  that it progresses, so a peer still scanning or hashing before its manifest counts as
  waiting too: past the bound the peer is stopped, the round fails (recovered by the next
  sync from the journal) and the stop reports that the final flush did not run. A second
  Ctrl+C ends at once. The daemon's clients wait up to 10 minutes for a stop.

> As built (ADR 0020; reference `docs/daemon-ipc.md`). `jumelle run [SESSION]` and
> `jumelle watch` (its 0.3 name) and each daemon session run one engine loop under a
> `Control` (mode, triggers, stop, stop-after-final-flush). `run` stops with a final flush
> on Ctrl+C, Ctrl+Break, the console's close event, or the end of standard input with
> `--stop-on-eof` (a launcher's pipe); exit 0 converged, 1 unpublished or not flushed, 2
> error. The peer runs in a hidden console of its own, so Ctrl+C reaches only the
> controller. `--take-over` sends `take-over`: the daemon stops the session with a final
> flush, waits until the foreground run owns the pair (its `status.json` names a live
> process) and then until it ends, and takes it back; a run that does not show up within
> 2 minutes gives the pair back at once. Sessions are names for `jumelle.toml`
> files in `%LOCALAPPDATA%\jumelle\sessions.json` (`version` 1, atomic writes, typed errors
> on damage). `jumelle daemon start` spawns `jumelle daemon serve` detached (no console,
> own process group, outside the caller's job when allowed) and waits for a `ping`; each
> session runs on its own thread with its own long-lived peer and pair lock; a lost peer
> is reconnected with backoff, a crashed session restarted with backoff, both reported in
> `status.json` and the log (`%LOCALAPPDATA%\jumelle\daemon\daemon.log`, rotated at
> 1 MiB). `daemon stop` flushes every session in parallel (exit 1 if one stays
> unpublished). `status`, `flush`, `checkpoint`, `pull-now`, `mode`, `resolve`, `approve`
> and `session` go through the daemon when it runs the pair (by name or by its
> `status.json` path), with the output and exit codes they have locally; else they run
> locally, the round of a trigger, `resolve` or `approve` taking the pair lock, so a
> foreground `jumelle run` (which holds it) refuses them (exit 2) and `mode` cannot change
> its mode. Idle cost
> measured at 0.10 % of one core with one session.

> IPC (as built, ADR 0019, `jumelle::ipc`).
> The pipe's descriptor is `O:<SID>D:P(A;;GA;;;<SID>)S:(ML;;NWNR;;;ME)` (`HI` when the
> daemon runs elevated): the user only, no SYSTEM, and lower-integrity processes of the
> same user can neither read nor write it. The first instance uses
> `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a daemon never joins a name someone else holds;
> remote clients are rejected; a listening instance always exists while it runs. The
> client checks the server process (same user, integrity at least `min(own, medium)`) and
> the pipe object's owner and label before sending anything, and connects with
> identification-only impersonation; the server checks each client's token (same user, at
> least its own level). Frames: magic `JUMLIPC1`, then `u32` length + JSON, at most 1 MiB,
> a hello each way (IPC protocol and jumelle version), then one request per reply.
> Requests: `ping`, `status`, `flush`, `checkpoint`, `pull-now`, `set-mode`,
> `session-add|remove|list`, `take-over`, `resolve`, `approve`, `stop`; replies carry the
> exit class (0/1/2), a machine-readable kind, a message and an opaque JSON body. Another
> version is served `ping` and `stop` only, with a message to restart the daemon. Every
> read and write has a deadline; at most 16 clients are served at once (more are told
> busy). With no daemon, the CLI works locally; elsewhere than Windows there never is one.
> A pipe name held by a process that fails the client checks (another user, or a
> lower-integrity process of this user that created it first) is reported as squatted
> (`Error::Squatted`, naming its pid and integrity level): the daemon refuses to start
> with that message, and the CLI warns and works locally (the pair lock still keeps one
> owner per pair); nothing is ever sent to an unverified server. When the replacement
> listening instance cannot be created (instance limit, resources), the server turns that
> client away and keeps listening after a back-off (10 ms doubling to 1 s); only 64
> consecutive failures stop it. Connection counters are released by RAII and a panicking
> log handler cannot stop the accept loop. An inherit-only label ACE does not count as
> the pipe's label, and a pipe with only such labels is refused.

---

## 6. Transports

### 6.1 Contract

A transport provides one reliable, ordered, bidirectional byte stream, plus a way to know it
closed. Everything above (framing, multiplexing, flow control) is the protocol's job.

### 6.2 Implementations

| Transport | v1 | Notes |
|---|---|---|
| **Process stdio** | yes | Spawns a command and uses its stdin/stdout. Covers `wsl.exe`, `podman exec -i`, `docker exec -i`, `ssh`, `kubectl exec -i`. |
| **TCP + token** | yes | Peer listens on 127.0.0.1 with a random port and a random token passed out of band; controller connects. Optional; some environments forbid it. |
| vsock / Hyper-V sockets | later | Needs admin on Windows (service GUID registration under HKLM). |

### 6.3 Known traps (measured)

- Spawning `wsl.exe` costs about **211 ms**: never spawn per operation.
- `wsl.exe` stdio reaches about **80 MB/s** in one direction with a concurrent reader.
- Writing a whole request then reading the reply **deadlocks** once the reply exceeds the
  pipe buffer (~64 KiB). Always read and write concurrently (two threads or async).
- `CreateNoWindow = true` on `wsl.exe` (via .NET `Process.Start`) produced exit code 0 and
  **no output**. Spawn with inherited or explicitly created pipe handles and test it.
- `\\wsl.localhost` / `\\wsl$` may be disabled by policy: never depend on them.
- Containers run with `--userns=keep-id:uid=N` must be **recreated** (not restarted) after
  `wsl --shutdown`, or the uid mapping changes.
- A host directory deleted and recreated while a container runs leaves the bind mount on the
  old inode: the container sees an empty tree. Tree identity (I7) catches this.
- **WSL localhost relay (TCP transport, NAT networking).** A port the peer starts listening
  on becomes reachable from Windows after 0.6 or 1.1 s (the relay polls). About one start
  in fifteen it never becomes reachable; retrying the connection faster than every 50 ms
  makes this worse (one in six). Jumelle gives a start 4 s, then replaces the peer (up to
  three starts).
- The same relay **deadlocks when both directions carry bulk data at once**: with 1 000
  files each way, the controller received 0 bytes, about 3 MB sat unread in the relay's
  Linux-side socket, and nothing moved until the idle timeout (traced with
  `JUMELLE_TRACE=1`). The data phase is therefore half-duplex over TCP (peer → controller,
  then controller → peer); the stdio transport stays full duplex. The controller also runs
  the same idle watchdog on TCP as on stdio.
- Docker Desktop can make its internal `docker-desktop` distribution the WSL default;
  `wsl.exe` without `--distribution` then runs there. `jumelle doctor` and `install-peer`
  detect it from `$WSL_DISTRO_NAME`.

---

## 7. Detection

### 7.1 Alpha (Windows)

- Change hints: `ReadDirectoryChangesExW` with `FILE_NOTIFY_EXTENDED_INFORMATION`, 1 MiB
  buffer, dedicated thread. On overflow (or any doubt), rescan the affected subtree.
- Scan: `NtQueryDirectoryFile` with `FileIdExtdDirectoryInformation` (many entries per call,
  includes file id and reparse tag), parallel across directories. Never follow reparse
  points. Prune excluded directories.
- Placeholder files (cloud files, offline attribute) are `special`, never "absent".

### 7.2 Beta (Linux)

- Change hints: inotify, used as a **monotonic dirty flag** plus per-directory hints;
  `IN_Q_OVERFLOW`, directory creation and directory moves trigger a subtree rescan.
  (fanotify needs `CAP_SYS_ADMIN`: not available rootless.)
- Scan: `getdents64` with large buffers via an fd-relative walk (`openat` with `O_NOFOLLOW |
  O_DIRECTORY`), `statx` without following links. Prune excluded directories. Names that are
  not valid UTF-8 are reported as `special` with their raw bytes.

### 7.3 Exclusions

- Syntax: **gitignore**, with its full semantics (negation `!`, anchoring `/`, `**`,
  directory-only trailing `/`, last match wins). Implement with a proven matcher (e.g. the
  `ignore` crate's gitignore builder) rather than a hand-written one.
- Sources, in order: built-in defaults (none except protected paths), the `[ignore]` patterns
  of `jumelle.toml`, then a **`.jumelleignore`** file at the alpha root (same syntax).
- The project's own `.gitignore` files are **not** used by default (they often exclude files
  people want synced, such as local configuration). Opt-in: `use_gitignore = true`.
- Protected paths (`.git`, Jumelle's own directories) are always excluded and cannot be
  re-included by a negation.
- Excluded directories are never entered by scans or watched (pruning is a major
  performance lever).
- Matching is case-insensitive on the alpha side (NTFS) and case-sensitive on the beta side;
  a pattern that matches a path on either side excludes it on both.
- Changing exclusions never deletes anything: a newly excluded path is simply no longer
  synced; a newly included one is reconciled like a new file.

### 7.4 Change decision

- Per side, a persistent scan cache: size, mtime (native unit), file id, and content hash.
  Jumelle today persists only the Windows side's cache (ADR 0009), outside the synced
  folder; the untrusted Linux side keeps its cache in memory for the life of a session.
- Unchanged metadata → unchanged, **except** the racy rule: an entry whose mtime is not
  strictly older than the time its cache entry was written is re-hashed.
- Same size, different mtime → hash before concluding (a `touch` is not a modification).
- Hash: **BLAKE3** (full 256 bits). Cryptographic, because the beta side may try to forge
  collisions; computed during the copy in one pass.

### 7.5 Following changes (`jumelle watch`, implemented in 0.3)

Hints are never the source of truth; they only say where to look first.

- **Sources.** Windows: `ReadDirectoryChangesExW` (1 MiB buffer, one overlapped read armed
  *before* the first scan, so no change can fall in the gap). Linux: inotify, one watch per
  directory, opened component by component without following links and watched through
  `/proc/self/fd/N` (the exact directory that was opened); excluded and protected
  directories are not watched; a moved or new directory is watched again and reported as a
  deep hint.
- **Hints.** A hint is a set of directories: *shallow* (rescan its direct entries) or *deep*
  (rescan its subtree: new, moved-in, renamed or removed directories). At most 1 024 per
  hint; more means "everything". The peer sends them as `HINT` frames (protocol 3), also
  while the controller is idle; they are held back during a round and never block it.
- **Targeted round.** Both sides scan only the union of the two sides' hints (the scope,
  sent in `RoundConfig`); the plan compares the same scope on both sides, so a targeted
  round can only do what a full round would have done (checked by simulation). The
  controller refuses a peer manifest entry outside the scope. The hash cache keeps entries
  outside the scope.
- **When a round starts** (ADR 0025). A few *finished* changes start a round at once:
  a file closed after writing (Linux says so: `IN_CLOSE_WRITE`), a rename into place, a
  deletion; on Windows, which does not say so, a file under 1 MiB that is not empty, 8 ms
  after the last notification of its folder. Everything else waits `debounce` (100 ms)
  after the last hint, at most `max_delay` (1 s) after the first: a file still being
  written (it holds back its own folder only), more than 32 changed paths or more than 8
  deletions within a second (the mass-change guard and move detection must see them
  together), and Jumelle's own publications, told by their temporary name on Windows and
  by the `#inode` name of a file without one and the lone `IN_CREATE` of its link on Linux. A folder that starts more than 20 rounds in
  a row without resting 100 ms gets a growing quiet time, up to `debounce`; the others
  stay quick. This only chooses *when* to look: a round re-reads both sides whatever
  started it. `instant = false` makes every change wait for `debounce`. Latency:
  [docs/measurements/2026-12-22-edit-latency.md](docs/measurements/2026-12-22-edit-latency.md).
- **Cost.** A targeted round reads the agreed state and the hash cache of its scope only,
  so it takes the same time in a large tree (checked against the whole computation at
  every round of the simulation).
- **Recovery.** A full scan runs at startup and after every reconnection; when a source
  reports lost events (inotify queue overflow, directory-changes buffer overflow), at most
  once per `min_full_gap` (5 s); every `rescan` (5 min) whatever the hints said; and when
  the exclusions change (the watchers are restarted first). If a source cannot be trusted
  (watch limit reached, folder replaced) or is unavailable, the session falls back to timed
  full scans (`interval`, 2 s) like 0.2. Timed and lost-event full scans wait from the
  end of the previous full round, so a round longer than its interval still leaves a gap;
  a stop and waiting commands are read before every round, even when rounds are due back
  to back.
- **Transient failures** (`Changed`, `Io`, `Exists`) are retried with growing delays
  (0.1 s to 60 s) without waiting for a new event.
- **Idle.** No timers other than the rescan, the retry and the peer's keepalive (a quarter
  of `idle_timeout`). The controller listens to the peer on a thread that is stopped by a
  `Ping`/`PONG` exchange before the next round.
- **Hostile peer.** Hints are validated by the same path parser, bounded, and can only
  cause scans of directories the peer could legitimately change, one round at a time and
  ever slower for the same folder. Keepalives and hints prove the peer alive, not that it makes progress:
  while the controller waits for an answer (a reply, a manifest, the `PONG`), they may
  put it off for 15 × `idle_timeout` at most (30 min by default; never with
  `idle-timeout = "none"`), then the round fails. A first scan of a very large tree that
  takes longer never completes (the peer's hash cache dies with it), so the error names
  `idle-timeout` and `"none"`. A read or write blocked for
  `idle_timeout` stops the peer as before.

---

## 8. Transfer and apply

### 8.1 Transfer

- File contents are streamed in chunks (default 1 MiB) as protocol frames; no archives,
  no exchange directory, no size threshold.
- Pipelining: many requests in flight; no per-file round trip on the critical path.
- On Linux, incoming data may be moved from the pipe to the staging file with `splice(2)`.
- Optional compression (zstd level 1), adaptive: enabled only when the transport is the
  measured bottleneck. Off by default for local transports.
- Optional parallel streams for very large transfers, if one stream saturates (measure first).

### 8.2 Apply on alpha (Windows)

Per file, in a worker pool (default: 8 workers; configurable):

1. Resolve the parent through the **path guard** (§9.2), creating missing directories one
   by one and re-verifying each.
2. Write the new content to a staging file **on the same volume** as the target.
3. Set timestamps/attributes on the open handle (no separate call after close).
4. Bind the preservation and displacement to the same file version. A separate metadata
   check followed by a replacing rename has a race. If the target changed since the scan,
   leave it in place and report the change for reconciliation.
5. For replacement or deletion, preserve the current version under the durable intent
   (§11) before removing it. Publish staged data only if the destination still satisfies
   the operation's precondition. A file created in the gap must survive. If a handle,
   lock or filesystem cannot support these guarantees, report the path as blocked.
6. Re-stat; report the result; the core records it.

Measured on the reference workstation: about 0.86 ms per file created by extraction and
0.56 ms per `MoveFileExW`; 8 workers cut a 7 000-file apply from 9.9 s to 3.2 s (the cost is
mostly antivirus latency, not disk throughput). **Count operations per file**: every syscall
removed matters more than any CPU optimisation.

### 8.3 Apply on beta (Linux)

Open the parent with the safe resolver (§9.1) and stage data on the same filesystem.
Apply the preservation and publication preconditions of §8.2 to replacements and deletions.
An aside linked before an unconditional replacing rename can refer to an older inode.
An aside that is still writable through an editor's open descriptor can also change after
capture. Neither establishes durable preservation of the displaced bytes. Keep expected
overwritten versions in retention-managed trash and any displaced unexpected version in
conflicts (ADRs 0001 and 0002). Block the operation if these guarantees cannot be met.

### 8.4 Ordering inside a cycle

1. Deletions and type changes (file ↔ directory), so case-only renames and type swaps converge.
2. Directory creations.
3. File writes, in parallel.
4. Move detection: a deletion and a creation with the same content hash (or same file id on
   one side) become one rename. Big win for `git mv`, refactors, branch switches.

> Implemented (ADR 0011, ADR 0012) in this order on each side: displacements (deletions
> and type changes, into the trash or conflicts store), **moves**, folder removals
> (deepest first, only if empty), folder creations (shallowest first), file copies. Move
> detection pairs, per side, an agreed file the round would delete with a file it would
> create where nothing is, when both have the same content `Version`: one to one, in path
> order; empty files only when the pair is unique. It runs on the final decisions, so
> every check (protection, case collisions, direction, scope, mass deletion) applies to
> both halves first; on Windows a destination that would reuse another entry's spelling
> (except a case-only rename of the file itself) is left to delete-and-copy. A move is
> conditional like a displacement (source stamp checked on a handle, no link followed,
> rename by handle without replacing; Linux re-checks the moved inode) and creates the
> destination's folders. A failed move leaves both paths at their agreed state; the next
> round decides again. Moves are not counted by the mass-change guard. Pairing by
> file id is not implemented: a rename combined with an edit is a deletion and a copy.

### 8.5 Trash, conflicts, retention

> Implemented (ADR 0011) **inside** each root, in `.jumelle/trash/<batch>/` and
> `.jumelle/conflicts/<batch>/`, so that a displacement is a same-volume rename by handle
> and needs no access outside the root (the peer is confined to it). `.jumelle/` is never
> scanned or synced on either side, and `jumelle-path` refuses it as a synced name.
> Pruning runs after full, non-dry rounds only, on each side for its own trash.
> `jumelle restore` (ADR 0013) lists kept versions with IDs `<store>/<batch>/<path>` and
> copies one back on its own side, create-if-absent; the next sync propagates it. When the
> daemon runs the pair, its session lists and restores between two rounds and then
> propagates it itself (ADR 0026).
>
> As built (ADR 0022): on the Windows side only, `store-dir` in `jumelle.toml` moves the
> whole metadata folder (identity, trash, conflicts) to `<store-dir>\<pair>\`, `<pair>`
> being the stem of the pair's state files: the placement above, outside the root. It
> must be a local NTFS or ReFS folder on the root's volume, checked through handles, and
> it must be neither the root, inside it nor containing it (the first folder opened, a
> drive root that `subst` may map to the root, included), nor inside or around another
> registered pair's Windows folder or store (pairs that are not registered are not
> compared; without `store-dir` the registry is read best effort, so one that cannot be
> read never stops a pair). It is created one component at a time
> without following reparse points. There is no fallback to copy + delete: a
> displacement stays one rename by handle. Switching the option on moves an existing
> `<root>\.jumelle` there by the same kind of rename, under the pair lock and never in a
> dry run, restartable at each step. Switching it off or changing the path (compared as
> real paths) is refused (unless `--reset-state`) while the old store exists and holds
> something, and so is `restore` on the Windows side. Pruning, the 24 h rule,
> `restore`, `doctor` and the daemon work on the store. Kept Windows versions are then
> reported by absolute Windows path (§12.3). `.jumelle` stays excluded and protected at
> the root in every mode.
>
> As built (ADR 0027): `wsl-store-dir` does the same on the WSL side, in
> `<wsl-store-dir>/<pair>/`. The controller names that folder on the peer's command line
> (`jumelle-peer stdio ROOT --store FOLDER`), never in the protocol, and nothing in the
> tree can change it. The peer refuses a store inside the root or around it, one on
> another device or mount (compared by `statx` mount id: a displacement stays one
> `renameat2`), and one that is a link. An existing `<root>/.jumelle` becomes the store by
> one rename; next to a store that exists it is ignored, since anything in WSL can create
> it. Kept WSL versions are still reported as `.jumelle/<store>/<batch>/<path>`.

- Per side, on the same volume/filesystem as the root, outside the root.
- Retention: 7 days and 2 GiB per side by default (oldest first). The conflicts store is
  never purged automatically.

> As built (ADR 0021): the size limit never deletes a batch less than 24 hours old (one
> dated in the future counts as recent), so the versions a bad round just displaced stay
> recoverable for a day whatever their size. The cost: for up to a day the trash has no
> size cap; a large round, or an agent rewriting a large file again and again (each
> replaced version kept), can grow it until the disk is full. The age limit still applies to recent batches. The rule is a
> constant of the peer and of the controller, not a setting; the protocol is unchanged.
- `jumelle restore` never overwrites a different existing file.

### 8.6 Mass-change guard

A lot that would delete more than `max(N, F% of the tree)` paths (defaults: 1 000 and 20 %)
is not applied; it is reported and needs `jumelle approve <lot-id>`. Both directions.

> As built (ADR 0021): on the **Windows** side the guard counts, with the deletions, the
> existing Windows files the round would replace with the WSL side's content: edits,
> replacement by a folder, conflicts the WSL version wins (`beta-wins`). Above the same
> threshold (`mass-delete`) all of them are held as one lot, kept in `<pair>.decisions`
> (format version 3). On the WSL side it counts deletions only. New files and moves are
> never counted; a first sync (no agreed state) has no guard. A held overwrite leaves
> both sides and the agreed entry untouched: it is reported as blocked with reason
> `MassOverwrite` (a held deletion: `MassDeletion`). A replacement is never half held:
> when a held path is a folder replaced by a file or a file replaced by a folder (on
> either side of the pair), every counted change below it is held with it, and the paths
> below it that the round would create are left for after the approval (reported as
> type conflicts).
>
> **Held is sticky, by path.** Once a (side, path) is in the waiting lot, every later
> round, full or scoped (a watch round over one folder), in any mode, holds its guarded
> change (an overwrite or deletion of the Windows file; a deletion of the WSL file)
> whatever the threshold and whatever version the other side now holds. It leaves the lot
> only when it is approved (below); when no guarded change is left there (both sides
> agree again, or Windows changed so that the policy no longer replaces or deletes the
> Windows file, or the held side removed the file itself); when `jumelle resolve` decides
> that path; or when a round with `--allow-mass-delete` applies it. A round that does not
> look at a path (outside its scope, unreadable, a resolve of another path) keeps it as
> recorded, and so does a round that looks at it but whose mode or checks keep it from
> applying the change (queued by a one-way mode, a protected path, a destination that
> changed). A held Windows deletion that WSL turned into a rename stays queued, and held,
> while the mode does not write Windows (it plans no rename there); the next round that
> writes Windows renames the file, and a rename is never counted. A held change that changes kind stays held: an overwrite that becomes a
> deletion (WSL deleted the file), a file WSL replaced by a folder (the folder's content
> is then held with it, never half held). Changes held for the first time join the
> waiting lot; a round never replaces the lot with a subset. Held changes do **not**
> count toward the threshold of the round's other changes: holding them changes nothing
> on disk, and counting them would freeze every small unrelated change while a lot waits;
> the other changes are counted among themselves and held only if they pass the
> threshold on their own. (`jumelle repair` holds every deletion and overwrite it finds,
> with a threshold of 0; its lot is sticky like any other, so the earlier notion of a
> repair-pinned lot is gone.)
>
> **Lot ids and approval.** Each held change records the lot id at which its current
> state (what both sides held when it was last held) was first held, its `since`. A lot
> id is the sequence number of the intent of the round that issued it (a round that
> holds changes writes an intent even with nothing else to do), and a new id is issued
> only when the lot's content changes: a change joins, or a held change is held again
> with another state (an agent in WSL saving a held file again). A change that goes
> v1 → v2 → v1 gets a new `since` each time. The lot remembers the ids it was issued (at
> most the 1 024 newest). `jumelle approve N` refuses (exit 2), naming the current id, an
> `N` the lot was never issued (unknown, already applied, too old, or after a damaged
> decisions file) and an `N` under which no change still waits; otherwise it runs a full
> round in which exactly the changes with `since <= N` whose states on both sides still
> match the record are exempt from the guard. The others stay held under the current id;
> the CLI says how many and why. An id printed a minute ago therefore still approves
> everything unchanged since, and never applies a state first held after it. Lot ids are
> never reused, across restarts and even after damage to the journal or the decisions
> file (see §11). A restricted mode refuses the approval (exit 2) when a change `N`
> would apply is on a side it does not write. `status.json` shows the current id; the
> `mass-deletion-held` event is emitted when the held counts change, not for a new id
> alone, so an agent editing a held file does not emit an event every round.
>
> `--allow-mass-delete` approves every round of a one-shot `jumelle sync`, the waiting
> lot's changes included. On `jumelle run` and `jumelle watch` it approves the first full
> round only, in whichever connection it happens, and only if that round starts within
> 10 minutes of the start of the command (a monotonic clock): later rounds, in the same
> connection or after a reconnection, hold mass changes for `jumelle approve`. A round
> that fails before it starts applying an approved plan does not use the approval; one
> that starts applying changes past the threshold (or changes of the waiting lot) uses it
> even if it fails later, so that a peer cannot keep it alive by failing rounds, nor by
> failing connections past the 10 minutes. `jumelle repair` refuses the flag: it applies
> no deletion or overwrite, approved or not.
>
> Consequences. A WSL branch switch that changes more files than the threshold leaves
> Windows partly switched until the approval: new files and renames land at once, edits
> of existing Windows files and deletions wait in the lot. The trash keeps every replaced
> version and, for 24 hours, has no size cap (§8.5): an agent rewriting a large file
> again and again can grow it until then.

---

## 9. Security model

### 9.1 Beta side (untrusted tree, trusted peer binary)

- Every path is resolved with `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS |
  RESOLVE_NO_MAGICLINKS)` when available (Linux ≥ 5.6), otherwise by a component-by-component
  walk with `O_NOFOLLOW` and `dir_fd`. Never build a full path and open it.
- Symbolic links, hard links with `nlink > 1`, FIFOs, sockets, devices: `special`, not synced.
- The peer never executes anything derived from tree content (no git, no shell, no hooks).
- Recommended deployment: the peer runs in a locked container (no network, read-only root
  filesystem, all capabilities dropped, only the beta root and its staging mounted).
- **WSL interop must be off, and no Windows drive mounted, where the agent runs.** With
  interop enabled (the WSL default), any process in the distribution can start Windows
  programs (`jumelle.exe`, `cmd.exe`, `powershell.exe`) as the Windows user: such a process
  is a trusted client of the daemon's pipe and has the user's rights on the Windows side.
  Separately, WSL mounts the Windows drives (`C:` at `/mnt/c`, read-write, as the Windows
  user) by default (`[automount]`, independent of interop): a process there can rewrite
  `%LOCALAPPDATA%\jumelle` (sessions, state, decisions, session configurations) or put a
  program in the Startup folder. Either bypasses every guard in this section and §9.2.
  When the Linux side is hostile, in that distribution's `/etc/wsl.conf` set `[interop]`
  `enabled=false` and `[automount]` `enabled=false`, mount no Windows drive from
  `/etc/fstab` (or set `[automount]` `mountFsTab=false`), then `wsl --terminate <distro>`;
  keep the agent from root there, or run the agent in a container with neither interop
  nor Windows mounts. `jumelle isolate` (ADR 0024) makes these edits, keeps the previous
  file, restarts the distribution and reports what is still open. `wsl.conf` binds nobody who can become root: root can edit it, or
  mount a drive with `drvfs` whatever it says. So can a member of `sudo`, `wheel`,
  `admin` or `root`, and the container, VM and disk groups (`docker`, `lxd`, `incus`,
  `incus-admin`, `libvirt`, `disk`) and Docker's socket are root-equivalent (with Docker
  Desktop the socket can also mount the Windows drives into a container): the agent's
  user must be none of these. Docker Desktop also mounts the Windows files its containers
  use under `/mnt/wsl/docker-desktop-bind-mounts`, which every distribution sees whatever
  its `wsl.conf` says: only removing those containers closes them. The `WSLInterop`
  registration is shared by the whole WSL VM: it shows in an isolated distribution while
  another one has interop on, but Windows programs do not start there (its processes get
  no interop socket), which is how `doctor` and `isolate` tell the two apart.
  `jumelle doctor` reads `/etc/wsl.conf`, the `WSLInterop` registration, `/proc/mounts`,
  `/etc/fstab`, the default user's `id` and whether it may write to
  `/var/run/docker.sock` inside the distribution (system files and a permission test
  only: nothing from the tree runs, no sudo, no mount). It warns while interop is on, a
  Windows drive is mounted (or comes back at the next start), or that user is root, in
  one of those groups or can use the socket; its "no drive mounted" line says that this
  holds only for programs that cannot mount one, and its user line claims no known route,
  not safety. Not checked: sudo rules naming the user, setuid programs, an agent running
  as another user. The distribution reports its own state, so the check is advice: an agent with
  root there can lie to it.

### 9.2 Alpha side (trusted tree, untrusted names coming from beta)

The path guard, used for every write, rename, trash and conflict placement:
- Reject: absolute paths, `.`/`..` segments, empty segments, control characters, `<>:"|?*\`,
  trailing dot or space, reserved device names (`CON`, `NUL`, `COM1`…, with or without
  extension), names that are not valid UTF-8, segments over 255 UTF-16 units.
- For each existing directory component from the root: the on-disk name (as listed by its
  parent) must equal the expected segment ordinally — this defeats 8.3 aliases (`GIT~1`) and
  case variants (`.GIT`) — and it must not be a reparse point (junction, symlink, mount point).
- Missing components are created one at a time and verified the same way after creation.
- Case collisions (two beta names equal under NTFS case folding or NFC normalisation): one
  wins deterministically, the other is reported `unpublishable`.
- Protected paths (default: `.git`, the Jumelle state directory) are never written, matched
  case-insensitively and after the on-disk name check above.
- Settings the alpha side reads (the ignore file, the CLI config file) are never created
  from beta: a beta-only file at such a path is reported `Protected` and not copied
  (ADR 0007). Beta must not choose exclusions or the command that starts the peer.
- Text from beta (names, details, peer stderr) and from files any local process could
  write (`status.json`, error messages that quote them) is printed with control
  characters, Unicode format characters (category Cf: bidirectional controls, zero-width
  and tag characters, the byte-order mark...) and the line and paragraph separators
  escaped as `\u{..}`; a backslash that starts `\u{` is escaped too (`\u{5c}`), so a name
  cannot spell a fake escape. JSON outputs escape the same characters as `\uXXXX`. Such
  text never reaches a terminal raw.

### 9.3 Protocol

- Every message from the peer is validated: sizes bounded, paths parsed by the single path
  parser, hashes checked against content received.
- Limits (configurable): frame size, path length, entries per scan, file size.
- No peer can hold a round forever: a read or write blocked for `idle_timeout` stops the
  peer process; keepalives and hints may put an awaited answer off for 15 ×
  `idle_timeout` at most (§7); a stop cuts a connection whose peer has kept the session
  waiting for 30 s in total, or 5 minutes during the final flush (§5.4). The peer's own
  pacing (§13.3) is bounded per round and those bounds grow by it, so a peer that only
  obeys its limits is never cut; one that ignores them gains nothing. A cut round is
  recovered by the next one, like a crash (§11).
- The decoder is fuzzed (§14.6).

---

## 10. Protocol

- Frame: `u32 length | u8 type | u32 request_id | payload` (little endian).
- Payload encoding: a compact, versioned binary format (e.g. postcard or bincode with explicit
  versioning). No JSON on the hot path.
- Handshake: `Hello { protocol_version, peer_version, build_hash, capabilities }`. Mismatch →
  the controller refuses and reports which side to update.
- Flow control: credit-based per direction (the receiver grants N frames / M bytes).
- Requests: `TreeId`, `Scan { full | since cache }`, `Hints` (pushed), `Stat [paths]`,
  `Read { path, offset }` (streamed), `WriteBegin / WriteChunk / WriteCommit { expected }`,
  `Trash [paths]`, `Restore`, `Purge`, `Status`.
- Every request has a deadline; on expiry the controller drops the stream and restarts the
  peer (a per-root lock on the peer side prevents two peers writing the same tree).

---

## 11. State store

- Location: controller side, per session, under the user's local app data.
- Format: snapshot file + append-only journal; every journal record has a sequence number and
  a checksum; a torn last record is ignored.
- **Intent log**: before any action that changes a side, write and fsync an intent; on
  restart, every unsettled intent is completed or rolled back by re-checking both sides.
  This is what makes I8 hold.
- Compaction: write a new snapshot to a temp file, fsync, rename atomically, truncate the
  journal.
- Versioned format with explicit migrations; unknown future versions are refused.
- Tree identity: random 128-bit id written in each root's staging area and in the state.

> As built (ADR 0027): with `wsl-store-dir`, the WSL identity is in
> `<wsl-store-dir>/<pair>/id`, next to `root`, the binding to the root's inode and birth
> time (the device number is left out: WSL can renumber its disks at each start). A
> binding that differs is refused unless there is no agreed state (a first sync, which
> writes it again). Emptied, a root keeps both, so the peer says at each round whether the
> root holds any file that could be synced (`Identity::Hollow`), also in a round limited to
> some folders; the controller then refuses the round while Windows holds an agreed file.
>
> As built (ADR 0022): with `store-dir`, the Windows identity is in `<store-dir>\<pair>\id`,
> next to `root`, the binding to the root's NTFS identity (`"{volume:016x} {file:032x}\n"`:
> volume serial and 128-bit `FILE_ID_INFO`). A binding that differs or cannot be read is
> refused like a different identity; `--reset-state` writes it again and keeps the id. The
> controller records the store-dir a pair uses in `<pair>.store` (`jumelle-store 1`, the
> absolute store-dir, then the Windows folder), so that a run with another store-dir, or
> none, while the old store exists is refused instead of starting a first sync. A first
> sync that would create a store refuses while another store in the same store-dir is
> bound to the root (a renamed folder's, or a second pair's of the same folder when that
> store's record names this folder: `--reset-state` then creates a store of its own). A
> round that finds no synced file left in the Windows folder (one limited to some folders
> looks up the files outside them), nothing unreadable,
> while the agreed state holds non-excluded files and WSL still holds at least one of
> them, is refused too (an emptied folder keeps its file id); with WSL emptied as well,
> the round records it.

> Implemented (ADR 0016) in `jumelle::journal` (pure) and `jumelle::state` (files), as
> `<pair>.state` (snapshot, format 3: the format of 0.3 plus the last journal sequence it
> includes and the lots still open; formats 1 and 2 are read as is and rewritten at the
> first write) and `<pair>.journal` (format 2: its header names the snapshot it follows by
> that snapshot's checksum; a journal naming another snapshot, such as one left by a
> downgrade to 0.3 and an upgrade, is ignored and the next write rebases (`--reset-state`,
> with no state to write, starts the journal again under a header naming the snapshot, so
> that its first-sync intent is read even if the round is interrupted; such an intent is
> read even after a gap in the numbers); a format-1 journal is replayed only on a format-2
> snapshot). Journal records carry *agreed entries* (a path and the state both
> sides held there), each written only once true, so any prefix of the journal is a safe
> agreed state. Granularity: one **intent per round** (its sequence number is the lot
> id), flushed before the plan reaches the peer and before the first Windows action; it
> lists the entries the round records if everything succeeds and counts its actions.
> **Progress** records (not flushed) carry the entries the Windows side completes: after
> its displacements, moves and folder steps, then per 512 files copied to Windows and at
> least every 100 ms while copies wait. The
> WSL side's outcomes arrive at the end of a round (protocol 4); a **commit** (not
> flushed) records what the round settled and closes the lot. No fsync and no round trip
> per file. Restart: a lot without a commit is open; the next full round, after the
> identity check (I7), records each of its targets that both scans show and leaves every
> other path at its entry; a lot with a target at or below a path the scan could not read
> stays open until a full round can read it (only such lots: the round's commit closes
> every other one, writing a snapshot when they come after a lot kept open); so the reconciliation redoes or undoes what remains (a version
> moved aside whose replacement never landed is "modified against deleted" and is copied
> again); nothing is ever moved or deleted by recovery itself (I1), and every deletion or overwrite it
> leads to passes the mass-change guard again (I6). Reading stops at the first torn,
> damaged or out-of-sequence record; the next write cuts it off. Compaction runs at a
> commit when the journal is larger than both 1 MiB and the snapshot, and carries the
> open lots into the snapshot; a crash between the snapshot's rename and the journal's truncation leaves records
> the snapshot includes, which are skipped. A first sync's intent makes the replayed state
> "none" (an interrupted first sync starts over) and its commit is a snapshot. A snapshot
> or journal of a newer format is an error (exit code 2), also when a session is moved to
> another state folder; a damaged snapshot reads as no state. Lot ids (sequence numbers) are never reused (ADR 0017): reading counts the
> numbers of the valid records past a damaged one or a gap, a store that skipped numbers
> writes a snapshot before appending, a journal started again without a snapshot goes on
> after its counted records, `<pair>.decisions` keeps the highest held-lot id, and
> numbers above 2^62 read as damage and are never written. A damaged (present but
> unreadable) decisions file makes the next number start 2^32 above what the journal and
> snapshot show, a floor written back into the rewritten file (ADR 0021): the journal's
> tail may have been lost before it (a journal compacted past max(1 MiB, snapshot size)
> never holds near 2^32 records since its snapshot). The limit: losing the journal's tail
> *and deleting* the decisions file (not damaging it), or deleting the whole state folder,
> starts numbering again from what is left, so an id printed before may name a later lot;
> list the held changes again (`jumelle conflicts`) before approving after such a reset. Measured cost
> ([docs/measurements/2026-12-18-journal.md](docs/measurements/2026-12-18-journal.md)):
> within noise everywhere except rounds applying thousands of Windows-side operations
> (+21 % for 5 000 moves), caused by the intent's flush preceding them; options are in
> ADR 0016.

---

## 12. Interfaces

### 12.1 CLI

The current `jumelle` CLI accepts `--wsl PATH` on `sync`, `watch`, `doctor`
and `restore`. The WSL folder is explicit. The Windows root defaults to the current
directory when neither a Windows argument nor the config supplies it (ADR 0014).

```
Jumelle up [<folder>] [--wsl <path>]       one-command background sync (ADR 0024)
Jumelle down [<session>|<folder>]          the end of it
Jumelle isolate [--yes|--undo]             no Windows drives or programs in a distribution
Jumelle init <alpha> <beta> --transport <spec> [--config jumelle.toml]
Jumelle run [<session>] [--take-over]      foreground session (continuous)
Jumelle daemon start|stop|status           per-user background controller (§5.4)
Jumelle session add|remove|list            sessions managed by the daemon
Jumelle status [<session>] [--json]        through the daemon when it runs
Jumelle flush | checkpoint | pull-now [--timeout 15s]
Jumelle mode two-way|push-only|pull-only|paused
Jumelle conflicts | resolve <path> --keep alpha|beta | restore <id>
Jumelle approve <lot-id>                   mass-change guard
Jumelle repair                             full re-reconciliation by hash, never deletes
Jumelle doctor                             diagnostic archive (no file contents)
Jumelle peer --root <path> [--staging <path>]   (run by the transport on Linux)
```

Exit codes: 0 converged, 1 pending/conflicts, 2 failure.

> As built (ADR 0024): `jumelle up` only composes the pieces below (peer install, config,
> registry, daemon) and holds no sync decision. The config it writes is outside the synced
> folder, in `%LOCALAPPDATA%\jumelle\sessions\<name>.toml`, and is never overwritten. It
> refuses, before changing anything, a drive root, a folder that is or holds the user
> profile, Windows or Jumelle's files, a share, a WSL folder that is or holds the home
> folder or is on a Windows drive, a non-empty WSL folder the user did not name, and a
> folder inside or around another session's, on either side: the same file under two
> agreed states would make each session undo the other's work (paths compared with links
> resolved). A `jumelle.toml` found in the folder may have come with a downloaded project:
> its WSL folder, and its distribution and peer if it sets them, must be named on the
> command line before anything is run or copied; `up` then works from a copy in its own
> folder, so a later change of the project's file changes nothing. The copy takes only
> listed settings: neither `store-dir` nor `mass-delete`. A file that does not answer as a `jumelle-peer` is
> never replaced by the install. `session add` stays the way to register any other layout.
>
> Implemented today: `sync`, `watch`, `init`, `install-peer`, `doctor`, `restore`, and
> `jumelle status [--json]` (ADR 0018), which reads the pair's `status.json` without the
> daemon (no lock, no peer); exit code 0 synced, 1 syncing, pending, conflict or offline,
> 2 error or no readable status.
>
> As built (ADR 0020): `jumelle run [SESSION] [--take-over] [--stop-on-eof]`, `jumelle
> daemon start|stop|status`, `jumelle session add|remove|list`, `jumelle flush|checkpoint|
> pull-now [SESSION] [--timeout]`, `jumelle mode [MODE] [SESSION]` and `jumelle repair`
> (one round in the pair's mode, refused while `paused`, that hashes everything again and
> holds every deletion as a lot to approve: it never deletes, and later rounds hold that
> lot's deletions again whatever their threshold until it is approved; since ADR 0021 it
> holds the overwrites of Windows files it finds too). `jumelle approve`
> is refused while the mode does not write a side the lot changes; a round in such a
> mode keeps the lot while it only queues those deletions. `--session NAME` selects a registered session
> wherever the folders are taken; `status [--session]` reads through the daemon when it
> runs the pair. `jumelle peer` is `jumelle-peer` (a separate binary).
>
> As built (ADR 0017): `jumelle conflicts [--json]` (exit 1 if a conflict is frozen),
> `jumelle resolve <path> --keep alpha|beta` (`windows`/`wsl` accepted; exit 0 resolved,
> 2 refused) and `jumelle approve <lot-id>` (exit codes of `sync`; 2 for a lot that is
> not the one waiting) take the folder-pair options of `jumelle restore`. The report's
> JSON has `held_lot`.
>
> As built (ADR 0026): `restore` goes through the daemon like `resolve`. Without a folder,
> `--config` or `--session`, the commands that take these options and `status` work on the
> registered session that syncs the current folder; else on `./jumelle.toml`; else on the
> session that syncs a folder around it. `sync`, `run`, `watch`, `repair` and `doctor`
> only look at `./jumelle.toml`.

### 12.2 Config (`jumelle.toml`)

> As built, the file is flat (see the README): `windows`, `linux`, `distro`, `mode`
> (`two-way`, `push-only`, `pull-only`, `paused`; `direction` is the older name and the two
> are exclusive), `conflicts`, `ignore`, `[watch]`, `[status]`... A session is a name for
> such a file (`jumelle session add`), not a `[session]` table. `store-dir` (ADR 0022,
> config only) puts the Windows side's `.jumelle` content in `<store-dir>\<pair>\`; a
> leading `~` is the user profile, a relative path is relative to the file (§8.5, §11).
> `wsl-store-dir` (ADR 0027, config only), an absolute or `~/...` Linux path, does so for
> the WSL side.

```toml
[session]
name = "myproject"
alpha = 'C:\work\myproject'
beta = "/home/me/work/myproject"
mode = "two-way"

[conflicts]
default = "alpha-wins"
rules = [
  { pattern = "generated/**", policy = "beta-wins" },
]

[transport]
kind = "process"
command = ["wsl.exe", "-d", "Ubuntu", "--exec", "Jumelle", "peer", "--root", "/home/me/work/myproject"]

[ignore]
patterns = ["node_modules/", "target/", "dist/", ".venv/", "*.tmp"]   # gitignore syntax
file = ".jumelleignore"        # at the alpha root, gitignore syntax
use_gitignore = false           # honour the project's .gitignore files too
protected = [".git"]            # always excluded, cannot be negated

[limits]                        # as built: resource limits only (§13.3, ADR 0023);
cpu = "25%"                     # max-file-size and mass-delete are top-level keys
max-rate = "50MiB/s"
priority = "low"

[performance]
alpha_workers = 8
compression = "auto"
```

### 12.3 Status and events (for UIs and integrations)

- `status.json`, rewritten atomically after each cycle and at least every 5 s: schema
  version, state (`synced | syncing | pending | conflict | error | offline`), counts,
  blocked paths with reasons (capped list + total), conflicts with ids, last cycle times,
  heartbeat.
- `events.jsonl` (optional, append-only, rotated): one JSON object per notable event
  (cycle, conflict, blocked path, guard triggered, peer restarted).
- A UI must treat a heartbeat older than 3× the interval as `offline`.

> Implemented (ADR 0018, schema 1, reference in
> [docs/status-and-events.md](docs/status-and-events.md)) by `jumelle::status`: a
> `Reporter` that `sync` and `watch` attach once they hold the pair lock, writing from its
> own thread, so rounds do no reporting I/O. `<pair>.status.json` sits next to
> `<pair>.state` and is replaced atomically (temporary file, rename; not fsynced) after
> each round, after 0.5 s of a running round (copy progress in `current_cycle`), on
> connection and failure, and at least every heartbeat (default and maximum 5 s,
> `[status] heartbeat`). The written `state` is derived from engine facts alone, first
> rule first: round running → `syncing`; lost connection → `offline`; other failure →
> `error`; unresolved conflicts → `conflict`; blocked paths (held changes included), or
> changes the mode keeps queued → `pending`; else `synced`. Readers add liveness: `running: false`, a process that no
> longer exists, or a heartbeat older than 3 intervals reads as `offline`, the written
> state kept as `recorded_state`. Blocked paths carry the ADR 0004 reasons; conflicts a
> stable id (hash of the full path); `held_lots` the journal lot id (ADR 0016) of the
> round that held the changes, and how many of them are deletions and overwrites
> (ADR 0021). `events.jsonl` (off by default; `[status] events` or
> `--events`): one JSON object per line (`schema`, `time`, `pid`, `seq`, `event`),
> appended in flushed batches without fsync, a cut tail removed before appending, rotated
> by size (`events-max-size`, `events-keep`). Paths are capped at 1024 bytes, texts at
> 512, lists at 100 with totals, `status.json` at 256 KiB, and both files escape control
> and bidirectional characters so they are safe to print raw. Schema evolution is
> additive within a major version; readers ignore unknown fields. A kept version's
> location (`kept` in reports, the `conflict` event, `<pair>.conflicts.jsonl`) is
> `.jumelle/<store>/<batch>/<path>`, relative to the losing side's folder; with
> `store-dir` (ADR 0022) a Windows one is the absolute Windows path in the store instead.

---

## 13. Performance

### 13.1 Levers, by expected impact

1. **Do less**: exclusions; skip identical content; move detection; persistent scan caches.
2. **Fewer NTFS operations per file**: metadata on open handles; rename through the handle;
   one staging write; no redundant stats.
3. **Parallel alpha apply** (antivirus latency bound).
4. **No scans in steady state**: change hints, targeted rescans.
5. **No round trips**: pipelined streaming protocol, large writes (≥ 1 MiB).
6. Hash once, during copy (BLAKE3).
7. Compression only when the transport is the bottleneck.

The NTFS + antivirus floor (~0.5–0.9 ms per file written, sequential) does not move with the
language. A realistic target for a 7 000-file burst is **≈ 3 s end to end** on the reference
workstation.

### 13.2 Benchmark harness

- Scenarios: initial sync of 50 000 files; 7 000-file burst each direction; 100-file lot;
  single 5 GiB file; idle CPU over 10 minutes; edit-to-visible latency each direction;
  rename of a directory with 5 000 files (move detection).
- Every run records: wall time, operations per file (from an instrumented FileSystem),
  bytes on the transport, CPU, and a **canary** (fixed CPU task + fixed I/O task) so runs on
  a shared or loaded machine can be compared. Runs whose canary exceeds 1.5× its baseline are
  discarded.
- Results are committed under `docs/measurements/` with the machine description.

### 13.3 Resource limits (ADR 0023)

`[limits]` in `jumelle.toml` (`cpu`, `max-rate`, `priority`) caps what one session uses:
everything it does on Windows, and in WSL the peer's scanning and hashing (`cpu` does not
count the peer's CPU for copies; `max-rate` paces copies for both sides from Windows).
Absent, nothing changes and nothing is paid. Token buckets with a one-second
burst are charged by the worker loops (thread CPU time, content bytes hashed or copied);
**calm** work (scan, hashing, the pause before the intent, copies that create a file)
sleeps when a bucket is in debt and runs at background priority with `priority = "low"`;
**urgent** work (displacements and the copies that replace a displaced file, the journal)
never sleeps, so no crash window grows: its bytes are prepaid before the intent (at most
30 s of the rate) and anything past that is charged as it arrives, as a debt of at most
30 s of each rate (urgent CPU too) that the next calm work repays; beyond, urgent work
exceeds the average rather than stall later rounds. The controller paces
every copy for both sides. The peer receives its limits in `JUMELLE_PEER_LIMITS` (through
`WSLENV`, no protocol change), acknowledges them on stderr, and paces its scan and
hashing within a sleep budget of 30 s per round (a 0.3.0 peer ignores them: one warning).
No round keeps a cached folder handle while it waits for the peer (its scan, the end of its
copies) or flushes the intent: Windows refuses to rename or delete an open folder.
A sleeping copy keeps no cached folder handle either: before a sleep, about once a second,
the round's cached Windows handles are dropped and every later use
resolves its folder again (no-follow walk, spelling check), so only the folders of files
open for a copy (and those a running scan holds) stay locked against renaming.
A stop lifts the pacing; priority stays. A hostile peer can ignore its limits; the
Windows side's hold regardless, except for replacing copies past the 30 s bounds above
(paid before, owed after). Any `[limits]`, `priority = "low"` alone included, orders
a round's copies (replacing copies first, then smallest first). Memory has no limit: it
grows with entries, bounded by `max-entries`, and barely with `workers` (its in-flight
buffers).

---

## 14. Testing strategy (how trust is earned)

All layers are required before a release.

1. **Unit tests** of the core (rules, path parser, planner).
2. **Property tests** (`proptest`) of reconcile/planner: for any agreed state and scans, the
   plan satisfies I1–I7.
3. **Deterministic simulation** (`jumelle-sim`): two in-memory filesystems, a simulated
   transport, a seeded scheduler, actors that write randomly on both sides (including hostile
   names), and fault injection at every I/O point (crash, delay, lock, disk full, stream
   cut, partial write). Invariants checked after every step. Failing seeds are minimised and
   added to the regression corpus. CI runs a fixed seed set on every change and a large random
   batch nightly.
4. **Contract tests** of each FileSystem implementation: the same test suite runs against
   `mem`, `posix` (ext4) and `ntfs` (Windows CI runner), proving the simulation's model matches
   reality. On both NTFS and ext4, interleave an editor save with replacement and deletion.
   Cover in-place writes through an already-open handle, atomic editor renames, and a new
   destination appearing just before publish. Verify the actual displaced bytes survive
   restart, or the operation blocks and the editor's version remains in place. Inject
   preservation failures and verify that the target remains untouched and reported.
5. **Hostile corpus** (beta side): `GIT~1/hooks/x`, `.GIT/x`, names with newline or control
   characters, non-UTF-8 names, `Makefile` + `makefile`, `CON.txt`, `a:b`, trailing dots,
   a symlink to `$HOME`, a directory swapped for a symlink during apply, hard links, FIFOs,
   paths over 260 characters, a file under an existing alpha junction.
6. **Fuzzing** (`cargo-fuzz`): protocol decoder, path parser, journal reader. Every
   target runs nightly in CI from a committed seed corpus (`fuzz/seeds`); a crash, timeout
   or out-of-memory input becomes a regression test in the owning crate.
7. **Crash loop** on a real Windows + WSL2 machine: random kills of controller, peer,
   `wsl.exe` and container during edits on both sides; after each restart verify I1 and I2.

---

## 15. Platforms and toolchain

- Rust stable, edition 2024, MSRV pinned in `rust-toolchain.toml`.
- Targets: `x86_64-pc-windows-msvc` (controller), `x86_64-unknown-linux-musl` (peer, static).
  ARM64 later.
- Windows 10 1809+ / Windows 11; features newer than 1809 (POSIX rename semantics, extended
  directory change info) are detected at runtime with a fallback.
- Linux kernel ≥ 5.4; `openat2` used when available (≥ 5.6).
- Supply chain: `cargo deny check` (`deny.toml`) in CI refuses RustSec vulnerabilities and
  unsound advisories, yanked crates, licences incompatible with MIT and any source other
  than crates.io. Actions are pinned by commit; Dependabot proposes upgrades.
- Suggested crates: `windows-sys`, `rustix`, `blake3`, `ignore` (gitignore matcher), `zstd` (feature-gated), `crossbeam`,
  `serde` + `postcard`, `toml`, `clap`, `thiserror`, `tracing`, `proptest`.

---

## 16. Roadmap

| Milestone | Content | Exit criterion |
|---|---|---|
| M0 Skeleton | workspace, core types, path parser, mem FS, sim harness running a trivial actor | CI green, fuzz targets compile |
| M1 Core | reconcile, planner, state store with intents, all invariants in sim | 10⁶ sim steps with faults, 0 violations |
| M2 One-way | beta → alpha apply on real FS through process-stdio transport | contract tests green on ext4 + NTFS; hostile corpus blocked |
| M3 Two-way | both directions, conflicts, trash, guards, tree identity | crash loop 200 iterations clean |
| M4 Watchers + daemon | inotify + ReadDirectoryChangesExW, targeted rescans; per-user daemon, named-pipe IPC, session ownership lock | idle CPU < 1 %, latency targets met; CLI works identically with and without the daemon |
| M5 Performance | parallel apply, move detection, handle-level metadata, splice | 7 000-file burst ≤ 3–4 s on reference machine |
| M6 Release | docs, status/events schema frozen, install guide, v0.1.0 | external user test |

---

## 17. Decisions and open questions

### 17.1 Decided (2026-12-12)

| # | Question | Decision | Where |
|---|---|---|---|
| 1 | Default conflict policy | `alpha-wins` (simplest: automatic, loser kept); per-path rules, `beta-wins` and `freeze` available | §4.3 |
| 2 | Background process or foreground only | **Both**: `jumelle run` (foreground) and a per-user daemon, same engine, one owner per session | §5.4 |
| 3 | Exclusion syntax | **gitignore**, full semantics, `.jumelleignore` + config; project `.gitignore` opt-in | §7.3 |
| 6 | Autostart of the daemon at logon | **`Run` key of the user**, set by `jumelle up`, removed by the last `jumelle down`; no window, no admin, visible in Task Manager | §5.4, ADR 0024 |
| 5 | Library API | **None: CLI only.** Every crate is internal (`publish = false`); there is no Rust API to keep stable. The stable interfaces are the `jumelle` CLI (exit codes, `--json`), `jumelle.toml`, `status.json` and `events.jsonl`; changing one needs an ADR. (Supersedes the public library of ADR 0003; the transports it chose, WSL stdio and authenticated loopback TCP, stay as `--transport`.) | AGENTS.md, ADR 0003 |

### 17.2 Open

4. Windows ARM64 and Linux arm64 in v1?

---

## Appendix A — Prior art and lessons

- **Mutagen**: general-purpose, MIT, Go. Same three-way model, staging + atomic relocation,
  per-component case check on write. In a trial on the reference workstation it **propagated
  an emptied Linux root as a mass deletion to Windows** without halting, and Linux → Windows
  was ~12× slower than a purpose-built engine (97.4 s for 7 000 files). Lesson: tree identity
  and a deletion guard are mandatory, and the Windows apply path must be optimised directly.
- **Unison**: formal specification of a file synchronizer (Pierce & Vouillon). Use it to check
  the reconciliation table for gaps. GPL: read, don't copy.
- **git "racy git"** (`Documentation/technical/racy-git.txt`): stat caches miss writes within
  the timestamp granularity; hence the racy rule (§7.4).
- **git `core.protectNTFS`**: the list of NTFS-dangerous names git refuses; a good reference
  for the path guard.

## Appendix B — Reference measurements

Reference workstation: Windows, non-admin, corporate antivirus, WSL 2.7.3, kernel 6.6,
podman 5.6 rootless.

| Measure | Value |
|---|---|
| 13-step benchmark, virtiofs / ext4 | 1 215 381 ms / 5 226 ms |
| `wsl.exe` spawn | 211 ms (p50) |
| `wsl.exe` stdio throughput | ~80 MB/s |
| NTFS file create (extraction) | 0.86–0.94 ms |
| `MoveFileExW` replace | 0.56 ms |
| NTFS delete | 0.5 ms |
| NTFS scan | ~0.014 ms/entry (55 000 entries ≈ 800 ms) |
| 7 000-file apply, 1 vs 8 workers | 9.9 s vs 3.2 s |
| ext4 scan, 60 000 files, pruned (Python prototype) | 0.07–0.10 s |
| ext4 file create | ~0.04 ms |
