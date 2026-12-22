# The daemon, sessions and modes: commands, routing and IPC replies

How `jumelle run`, the per-user daemon, sessions and direction modes behave as built
(SPEC §4.1, §5.4, §12.1; ADR 0019 for the pipe, ADR 0020 for this). The **reply bodies**
below and the `--json` outputs of `jumelle daemon`, `session` and `mode` are **stable
interfaces**: fields may be added, never removed or changed in meaning without an ADR.
Readers must ignore fields they do not know.

- [Modes](#modes)
- [`jumelle run`](#jumelle-run)
- [Sessions](#sessions)
- [The daemon](#the-daemon)
- [Which commands go through the daemon](#which-commands-go-through-the-daemon)
- [Reply bodies](#reply-bodies)
- [Starting the daemon at logon](#starting-the-daemon-at-logon)

## Modes

| Mode | Applies | Keeps queued |
|---|---|---|
| `two-way` (default) | both directions | nothing |
| `push-only` | WSL → Windows | Windows' changes, for WSL |
| `pull-only` | Windows → WSL | WSL's changes, for Windows |
| `paused` | nothing | everything |

Changes are detected in every mode. A queued change is applied by the first round whose
mode allows it; widening the mode (e.g. `push-only` → `two-way`) runs a full round at
once. Queued changes do not make a round fail: `jumelle flush` exits 0 when everything the
mode allows is published, and `status.json` shows the session `pending` with
`counts.queued_to_windows` and `counts.queued_to_wsl`.

Set it in `jumelle.toml` (`mode = "push-only"`; `direction` is the older name and cannot
be given with it), with `--mode` (`sync`, `run`, `watch`), or for a session the daemon
runs with `jumelle mode push-only [SESSION]` (kept until the daemon stops; the file is not
changed).

Triggers, each a full round that waits:

| Command | Round | Default wait |
|---|---|---|
| `jumelle flush [SESSION]` | in the session's mode | 10 min |
| `jumelle checkpoint [SESSION]` | both directions, whatever the mode | 10 min |
| `jumelle pull-now [SESSION]` | Windows → WSL only | 15 s |

`--timeout` changes the wait. Exit code: 0 in sync, 1 paths left (conflicts, blocked) or
no answer in time, 2 error (for instance the session is not connected). Through the
daemon, a request still waiting for its turn when the wait ends is dropped, and a round
that already started finishes. Without a daemon the wait starts once WSL and the peer
are up (that start, up to 2 minutes on a cold WSL, is not counted), and a round that
outlives it is abandoned; the next round recovers it (I8).

`jumelle resolve` and `jumelle approve` work in the session's mode. `approve` is refused
while the mode does not write a side the changes it would apply are on (`paused` writes
neither; deletions or overwrites on Windows in `pull-only`); the lot keeps waiting while
that mode only queues its changes, for an approval once the mode writes there. A lot
holds deletions and, on Windows, overwrites of existing files (ADR 0021): the round's
report lists them as skipped paths with reason `MassDeletion` or `MassOverwrite`. Held
changes stay held in every round the daemon runs, targeted or full, until approved. The
lot takes a new id whenever its content changes; `approve` with an older id applies what
that id listed and is unchanged since, and its report shows the rest still held under the
current id (`held_lot`). Exit code of `resolve`: 0 once the conflict is resolved (whatever
else the round left), 1 no answer in time, 2 refused or failed.

Reference turn-based integration: register the pair as a session, let the daemon run it
`push-only` while an agent works in WSL, call `jumelle pull-now` before each turn and
`jumelle flush` after it. This needs the daemon to own the session. With nothing running
the pair, each trigger is a round of its own (WSL and the peer started each time). A
foreground `jumelle run` (or `watch`, or a run after `--take-over`) holds the pair lock:
the triggers, `resolve` and `approve` are then refused (exit code 2), and `jumelle mode
MODE` has no running mode to change. A foreground run cannot be steered.

## `jumelle run`

`jumelle run [SESSION]` is the continuous controller in the foreground: the engine of
`jumelle watch` (which stays, with the folders as positional arguments) and of every
daemon session. Without SESSION the folders come from the flags or `./jumelle.toml`; a
first word that names no registered session is the Windows folder.

- Ctrl+C (or Ctrl+Break) stops after a **final flush** in the session's mode; a second
  Ctrl+C stops at once (the next sync recovers the round). A peer that keeps the session
  waiting after the first Ctrl+C is stopped, with the bounds of `daemon stop`. Closing the console window or
  logging off starts the same flush, but Windows ends the process after a few seconds.
  With `--stop-on-eof` the end of standard input stops it the same way: a launcher that
  starts `jumelle run` with a pipe as its input stops it by exiting.
- Exit code: 0 the final flush converged, 1 paths remain unpublished (or the peer was not
  reachable for the flush: never connected, or the connection was lost), 2 error (the
  final round failed, the pair is owned by another process, bad configuration).
- If the daemon runs this pair, `run` refuses with a message naming the session;
  `--take-over` asks the daemon to release it (after its own final flush) and runs it
  here. The daemon waits until this run owns the pair (its `status.json` names a live
  process) and then until it ends (or finds it already ended), and takes the pair back;
  if no run reports within 2 minutes (it failed to start, or keeps no status), the daemon
  takes the pair back then.
- The peer (`wsl.exe`) runs in a hidden console of its own, so Ctrl+C reaches only
  Jumelle, which still has a peer for its final flush.
- `--allow-mass-delete` approves the mass changes of the **first full round only**
  (ADR 0021), in whichever connection it happens, and only if it starts within 10
  minutes of the start of `jumelle run`: later rounds, in the same connection or after
  WSL restarts, hold them as a lot for `jumelle approve`. A round that fails before it
  starts applying them does not use the approval. A daemon session never
  approves mass changes by itself: its configuration has no such option.

## Sessions

`jumelle session add NAME [--config FILE]` registers a `jumelle.toml` (default
`./jumelle.toml`) under a name: letters, digits, `.`, `_`, `-`, at most 64, not starting
with `-` or `.`, unique ignoring case. The file must name both folders (the daemon has no
flags and no current folder). Since that file chooses the folders and the program started
in WSL, it must be somewhere the WSL side cannot change: a config on a share (`\\wsl$`,
`\\wsl.localhost`, any UNC path) or inside another registered pair's Windows folder
(unless it is named `jumelle.toml`, which every pair protects) is refused when added and
before each start (exit code 2, the daemon log); so is a pair whose Windows folder would
hold another session's config. `session remove NAME` unregisters it (a running daemon
stops it first, with a final flush: exit code 1 if paths may remain unpublished, 2 if the
flush failed; the session is removed either way). `session
list` shows each with its mode, state and what the host does with it.

The registry is `%LOCALAPPDATA%\jumelle\sessions.json`, written atomically:

```json
{ "version": 1, "sessions": [ { "name": "web", "config": "C:\\work\\web\\jumelle.toml" } ] }
```

A file that cannot be read, is not that shape, or has another `version` is an error
naming the file (exit code 2), never an empty list. Wherever a command takes the folders,
`--session NAME` (or the positional SESSION of `run`, `flush`, `checkpoint`, `pull-now`,
`mode`) takes them from the registry instead.

## The daemon

- `jumelle daemon start` starts `jumelle daemon serve` detached (no console, its own
  process group, outside the caller's job when allowed, working folder
  `%LOCALAPPDATA%\jumelle\daemon`) and waits until it answers (at most 20 s). Exit 0 also
  when one already runs; a warning on stderr when that one is of another version (restart
  it: `jumelle daemon stop`, then `jumelle daemon start`).
- One daemon per Windows user: the pipe `\\.\pipe\jumelle-<SID>` is created with
  `FILE_FLAG_FIRST_PIPE_INSTANCE`, so a second `serve` exits with an error ("another
  daemon already runs for this user"). If the name is held by a process that is not a
  trusted daemon (another user, or a lower-integrity process of this user), `serve`
  exits with an error naming its pid and integrity level ("... is held by a process
  jumelle does not trust"), and every command prints a warning and works without the
  daemon. End that process, then start the daemon again. If this user may not open the
  pipe at all (a descriptor that keeps this user out, or a daemon of this user running
  elevated), `serve` exits with "access to ... is denied" and logs it so.
- It runs every registered session on a thread of its own, each holding its pair lock and
  keeping its `status.json` (`command: "daemon"`). A lost peer is reconnected with growing
  delays (from the poll interval to 60 s) and reported (`state: offline`, the log); a
  session thread that stops unexpectedly is restarted (1 s, doubling to 60 s) and
  reported (`state: error`, the log). A pair another process owns is left alone and tried
  again later (`host: "waiting ..."`).
- `jumelle daemon stop` stops every session with a final flush in parallel, then the
  daemon. The round in progress may keep waiting for its peer for 30 s in total after the
  stop, and the final flush for 5 minutes (at most 15 × `idle-timeout`). Waiting is the
  time spent waiting for the peer's answers, all waits added up (keepalives do not end a
  wait, so a peer still scanning or hashing a large folder is waited for), and in writes
  it had not read yet. Past that the peer is stopped: the round fails, the session
  reports that the final flush did not run, and the next sync recovers the round from the
  journal. The clients (`daemon stop`, `session remove`, `take-over`) wait up to 10
  minutes. With `[limits]`, both bounds grow by the peer's sleep budget (30 s at most) and
  the session's pacing is lifted at the stop (ADR 0023). That covers both bounds, which
  count only the waits for the peer, but not
  unlimited work on the Windows side: a very long final flush can outlast the client,
  which then reports a timeout while the daemon goes on and stops by itself. Exit code:
  the worst session's, 0 all converged, 1 paths may remain unpublished in at least one (not converged, peer not reachable, or no flush ran because the session
  was waiting or restarting), 2 a final flush failed. The daemon stops in every case.
- `jumelle daemon status`: exit 0 running, 1 none, 2 a daemon of another version (stop and
  start it again).
- Log: `%LOCALAPPDATA%\jumelle\daemon\daemon.log`, rotated at 1 MiB, 3 old files kept.
- Tests and side-by-side installs: `LOCALAPPDATA` moves the registry, the state and the
  log; `JUMELLE_DAEMON_ENDPOINT=<suffix>` uses `\\.\pipe\jumelle-<SID>-<suffix>`.

Measured idle cost (one session of 200 files, change events on, Windows side only):
0.10 % of one core over 60 s, 9.9 MB working set.

## Which commands go through the daemon

`status`, `flush`, `checkpoint`, `pull-now`, `mode`, `resolve`, `approve`, `restore` and
`session add|remove|list` go through the daemon when it runs and runs the pair (matched by name,
or by the pair's `status.json` path), with the output and exit codes they have when run
here. Otherwise they run here: `status` reads `status.json`; `flush`, `checkpoint`,
`pull-now`, `resolve` and `approve` run one round of their own and take the pair lock (as
`restore` does, without a round), so they are refused (exit code 2) while another process owns the pair, a foreground
`jumelle run` or `watch` included; `mode MODE` is refused (no running mode to change). A
session the daemon has released to a foreground run (`host: "waiting ..."`) counts as not
run by it. `repair` and `sync` always run here, and
refuse a pair the daemon runs (the lock would refuse them anyway).

## Reply bodies

Every reply has `exit` (0/1/2), `kind`, `message` and `body` (ADR 0019). Bodies by
request:

| Request | `body` |
|---|---|
| `status` | `{"sessions": [{"name", "config", "status_file", "status"}]}`: `status` is the `status.json` document as it would be written now (`null` before the config could be read). |
| `flush`, `checkpoint`, `pull-now`, `resolve`, `approve` | `{"session", "mode", "report"}`: `report` is the round's report as `jumelle sync --json` prints it. No body when `kind` is `timeout` (`exit` 1) or the request failed. |
| `set-mode` | `{"session", "mode", "previous"}` |
| `kept` | `{"session", "versions": [{"side", "id", "size"}], "more"}`: the versions of `jumelle restore --list`, in its order, as many as fit in one reply. While `more` is true, the next ones come with `after` set to the `side` and `id` of the last one. |
| `restore` | `{"session", "mode", "restored", "bytes"}`: `restored` is false when the same content was already there. The session copies the file to the other side once `mode` allows it. |
| `session-list` | `{"sessions": [{"name", "config", "mode", "status_file", "state", "host"}]}`: `state` as in `status.json` (or `null`), `host` one of `starting`, `connecting`, `running`, `reconnecting: ...`, `waiting ...`, `restarting: ...`, `error: ...`, `stopped`. Without a daemon, `jumelle session list` builds the same entries itself, with `host` `not running (no daemon)`, or `error: ...` when the config cannot be read. |
| `session-add` | `{"session": {"name", "config"}}` |
| `session-remove`, `take-over`, `stop` | `{"sessions": [{"name", "exit", "message", "report"}]}`: each final flush, `exit` 0 converged, 1 paths may remain unpublished (or no flush ran), 2 the flush failed; `report` as above or `null`. The reply's own `exit` is at most 1: the removal, release or stop itself succeeded. |

A request with no `session` names the only session; with several, it is refused
(`invalid-request`). An unknown name is `unknown-session`.

`--json` outputs (one JSON document on standard output):

| Command | Output |
|---|---|
| `daemon start` | `{"running": true, "started": true, "pid", "log"}` when it started one; `{"running": true, "started": false, "pid", "version", "compatible"}` (no `log`) when one already runs |
| `daemon stop` | `{"exit", "kind", "message", "body"}` (the `stop` reply), or `{"running": false}` |
| `daemon status` | `{"running": true, "pid", "version", "compatible": true, "sessions"}` (`sessions` as in `session-list`); `{"running": true, "pid", "version", "compatible": false}` (no `sessions`) when a daemon of another version runs; or `{"running": false}` |
| `session add` | `{"name", "config", "hosted"}` |
| `session remove` | `{"name", "removed": true, "final_flush"}` (`final_flush` as in `stop`, or `null`) |
| `session list` | `{"daemon", "sessions"}` |
| `mode` | `{"session", "mode", "previous", "running"}` (`running`: a daemon session) |
| `flush`, `checkpoint`, `pull-now`, `resolve`, `approve` | the report of `jumelle sync --json` |

In every JSON output sides are `"windows"` and `"wsl"`, and text that may come from the
WSL side is escaped as in `status.json` (control and bidirectional characters).

## Starting the daemon at logon

`jumelle up` writes a value named `Jumelle` under
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (ADR 0024) that runs
`jumelle-background.exe`, next to `jumelle.exe`: it runs `jumelle daemon start` without a
console window and exits with its code. The `jumelle down` of the last session removes it;
Task Manager's "Startup apps" can switch it off. After moving the programs, run `jumelle
up` again. A scheduled task or a shortcut to `jumelle.exe daemon start` works too.

`daemon start` returns once the daemon answers, and does nothing if one already runs.
