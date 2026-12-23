<div align="center">

<img src="logo.svg" alt="Jumelle logo: binoculars (jumelles in French) whose twin lenses are a Windows folder and a WSL folder, joined by a sync bridge" width="240"/>

# Jumelle

[![CI](https://img.shields.io/github/actions/workflow/status/TheotimeC/Jumelle/ci.yml?branch=main&label=CI)](https://github.com/TheotimeC/Jumelle/actions/workflows/ci.yml)
[![Version](https://img.shields.io/badge/version-0.4.2-blue)](CHANGELOG.md)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![Rust 1.88+](https://img.shields.io/badge/rust-1.88%2B-orange)](Cargo.toml)
[![Platform](https://img.shields.io/badge/platform-Windows%20%E2%87%84%20WSL%202-0078D4)](#-quick-start)

**A file-heavy benchmark: 20 minutes across the WSL boundary, 5 seconds on native ext4** ([SPEC §1](SPEC.md#1-purpose)).

### ⚡ Fast, safe file sync between a Windows folder and a WSL folder 🛡️

[Quick start](#-quick-start) · [Releases](https://github.com/TheotimeC/Jumelle/releases) · [Design spec](SPEC.md) · [Changelog](CHANGELOG.md)

</div>

<div align="center">

<img src="docs/assets/demo.gif" alt="Demo: jumelle sync copies 2,000 files from Windows to WSL in 416 ms; an agent in WSL writes src/retry.rs; the next jumelle sync brings it back to Windows in 120 ms" width="800"/>

<sub>Timings from a real run of <code>jumelle 0.2.0</code> (release build, i7-1355U laptop, Ubuntu on WSL 2, 2 000 × 4 KiB files).</sub>

</div>

> [!IMPORTANT]
> **Status: early.** Jumelle propagates new files, edits, deletions, renames and empty
> folders in both directions, from the state both folders agreed on after the last sync
> ([semantics](#-what-a-sync-does)). Replaced and deleted files are kept in a trash, and
> `jumelle restore` puts them back.

## 🤔 Why Jumelle

I run AI coding agents in a sandbox on Windows, inside WSL. The agent needs the project on
Linux; my editor and Windows tools need it on `C:\`. So the files have to be shared across
the WSL boundary, and every way of doing that fell short:

- **Shared file systems are too slow.** `/mnt/c` and `\\wsl$` go through 9P or virtiofs,
  with one round trip per metadata operation. A file-heavy benchmark took 20 minutes over
  virtiofs and 5 seconds on native ext4, a factor of 232 ([SPEC §1](SPEC.md#1-purpose)).
- **General-purpose sync tools did not fit.** They are not built for NTFS rules on one
  side and an untrusted writer on the other. In a trial, Mutagen propagated an emptied
  Linux root to Windows as a mass deletion, and copied about 12× slower from Linux to
  Windows ([SPEC appendix A](SPEC.md#appendix-a--prior-art-and-lessons)).

So I built Jumelle. The agent works on a native ext4 copy at full speed, the Windows copy
stays where your tools expect it, and Jumelle moves files between the two. Everything that
comes from the Linux side is treated as hostile: names are checked against NTFS rules,
links are never followed, and a file is never destroyed: one that is replaced or deleted
is moved to a trash first.

```text
C:\work\app  ⇄  jumelle  ⇄  ~/app (ext4 inside WSL, where the agent works)
```

> [!IMPORTANT]
> **Security note: turn WSL interop and the Windows drive mounts off where an untrusted
> agent runs.** By default, any process in a WSL distribution can start Windows programs
> (`cmd.exe`, `powershell.exe`, `jumelle.exe`) as you, and can read and rewrite your
> Windows files through `/mnt/c` (including Jumelle's own state in `%LOCALAPPDATA%` and
> your Startup folder), which goes around everything Jumelle checks. In that distribution
> run `jumelle isolate --yes`, or by hand set `[interop]` `enabled=false` and
> `[automount]` `enabled=false` in `/etc/wsl.conf`, mount no Windows drive from
> `/etc/fstab`, and run `wsl --terminate <distro>`. Run the
> agent as a user that is not root, in none of the `sudo`, `wheel`, `admin`, `docker`,
> `lxd`, `incus`, `libvirt` and `disk` groups, with no sudo rule, and without access to
> `/var/run/docker.sock` (or in a container with no Windows mounts): root mounts a drive
> whatever `wsl.conf` says, and Docker can reach them too: the Windows files that Docker
> Desktop's containers mount are visible in every distribution.
> `jumelle doctor` warns while interop is on, a Windows drive is mounted, or the default
> WSL user has one of these rights
> ([SPEC §9.1](SPEC.md#91-beta-side-untrusted-tree-trusted-peer-binary)).

<div align="center">

| | Jumelle |
|---|---:|
| ✏️ An edit, visible on the other side | **20–45 ms** |
| ⚡ 2 000 small files → WSL | **0.49 s** |
| 🔍 No-op check, 4 000 files | **0.17 s** |
| 📁 Rename a 2 000-file folder | **0.3–0.8 s**, nothing copied |
| 🧵 Processes per session | **1** `wsl.exe` |
| 🛡️ Files destroyed | **0** (replaced or deleted files go to a trash) |

<sub>Medians on a quiet laptop, see [Performance](#-performance).</sub>

</div>

## ✨ Features

- 🪄 **One command.** `jumelle up` in a project keeps it in sync with WSL from then on, in
  the background, also after a restart. No configuration to write first.
- ✏️ **Near-instant.** A saved file is copied as soon as it is finished: 20 to 45 ms on a
  quiet machine, also in a tree of 40 000 files or while a log is being written next to it.
- ⚡ **Fast.** One `wsl.exe` process per session, full-duplex streaming, no per-file round
  trips, parallel hashing and writing. 2 000 small files reach WSL in about 0.5 s; an
  unchanged 4 000-file tree is checked in under 0.2 s ([measurements](#-performance)).
- 🛡️ **Safe.** No version is destroyed: a replaced or deleted file is moved to a trash
  (or a conflicts folder) first, and a round that would delete many files waits for
  approval. Files are published atomically (never half-written). Symlinks, junctions and special
  files are never followed. Everything coming from Linux is treated as untrusted.
- ♻️ **Recoverable.** `jumelle restore --list` shows every kept version on both sides;
  `jumelle restore <path>` puts one back without overwriting anything.
- 🔁 **Keeps going.** A locked file, a hostile name or a file being edited mid-sync is
  reported and skipped; the rest of the tree still syncs.
- ⚙️ **Configurable.** A `jumelle.toml`, gitignore-style exclusions, one-way modes,
  durability, size and entry limits, worker count, and JSON output for scripts.
- 📡 **Observable.** Each pair has a `status.json` (state, conflicts, blocked paths, a
  heartbeat) and an optional `events.jsonl` for UIs and scripts; `jumelle status` reads it.

## 📖 Contents

- [Quick start](#-quick-start)
- [Everyday use](#-everyday-use)
- [Commands](#-commands)
- [Configuration](#%EF%B8%8F-configuration)
- [What a sync does](#-what-a-sync-does)
- [Restore a file](#%EF%B8%8F-restore-a-file)
- [Status for UIs and scripts](#-status-for-uis-and-scripts)
- [Run in the background](#-run-in-the-background)
- [Performance](#-performance)
- [Troubleshooting](#-troubleshooting)
- [Development](#%EF%B8%8F-development)

## 🚀 Quick start

1. Download `jumelle-<version>-x86_64-windows.zip` from the
   [releases page](https://github.com/TheotimeC/Jumelle/releases), unzip it, and run its
   installer (no administrator rights; it copies three files to
   `%LOCALAPPDATA%\Programs\Jumelle` and adds that folder to your `PATH`):

   ```powershell
   powershell -ExecutionPolicy Bypass -File install.ps1
   ```

2. In a new terminal, in your project (or in a folder that holds
   [all your projects](#many-repositories-in-one-folder)):

   ```powershell
   cd C:\work\app
   jumelle up
   ```

That is all. The project is now also at `~/app` in WSL, and stays in sync both ways in the
background, also after a restart of Windows. Run your agent in `~/app`.

`jumelle up` picks the WSL distribution (never Docker's), installs the Linux peer there,
and keeps its settings and the replaced or deleted files outside the project, so nothing of
Jumelle shows up in it, on Windows or in WSL. It refuses a whole drive, your user profile, a
folder that overlaps one that is synced already, and a WSL folder that is a Windows folder
mounted there (it has the same files already).
Flags for the first time (later, [edit the settings](#change-the-settings)):

```powershell
jumelle up --wsl '~/code/app'          # another WSL folder, or one that exists already
jumelle up --distro Debian             # another distribution
jumelle up --ignore '.env'             # never sync these, besides the usual build outputs
jumelle up --mode push-only            # one way only: WSL -> Windows
jumelle up --wsl-store-dir '~/.x'      # where Jumelle keeps its files in WSL (--store-dir: on Windows)
```

3. If you do not trust what runs in WSL, close its access to the rest of the PC:

   ```powershell
   jumelle isolate          # shows what is open and what would change
   jumelle isolate --yes    # no /mnt/c and no Windows programs in WSL; restarts it
   ```

   Synced folders keep working: Jumelle does not use `/mnt/c`. `jumelle isolate --undo
   --yes` takes it back. See the [security note](#-why-jumelle) for what it cannot close.

To run a pair by hand instead, without the background: `jumelle install-peer` once, then
`jumelle watch --wsl '~/app'` (until Ctrl+C) or `jumelle sync --wsl '~/app'` (one pass).
`jumelle doctor --wsl '~/app'` checks each part.

**Upgrading from 0.3:** stop anything running Jumelle, replace `jumelle.exe`; the peer can
stay (same protocol). `sync --json` now writes sides as `"windows"`/`"wsl"`: update
scripts that matched `"Windows"`/`"Wsl"`. Details in the
[changelog](CHANGELOG.md#upgrading-from-03).

**Upgrading from 0.2:** run `jumelle install-peer` again (the protocol changed). The first
sync after the upgrade behaves like 0.2 once (copies only, deletes nothing); from the
second one on, edits, deletions and renames propagate.

### Build from source

```powershell
rustup target add x86_64-unknown-linux-musl
cargo build --release -p jumelle-cli         # target\release\jumelle.exe
cargo peer                                   # Linux peer, cross-compiled (no C toolchain needed)
.\target\release\jumelle.exe install-peer --from target\x86_64-unknown-linux-musl\release\jumelle-peer
```

## 🧭 Everyday use

Run these in the project's folder. From anywhere else, add the session's name:
`--session app`, or just `app` for `flush` and `mode`. It is the folder's name, unless you
chose another with `--name`; `jumelle session list` shows them all.

| To | Run |
|---|---|
| see how it goes | `jumelle status` |
| see everything that runs | `jumelle daemon status` |
| stop syncing a project (the files stay on both sides) | `jumelle down`, in the project |
| start it again, or apply edited settings | `jumelle up`, in the project |
| pause, then go on | `jumelle mode paused`, `jumelle mode two-way` |
| be sure everything is copied now | `jumelle flush` |
| see what waits for you (conflicts, large deletions) | `jumelle conflicts` |
| let a large deletion through | `jumelle approve <LOT-ID>` |
| get a replaced or deleted file back | `jumelle restore <PATH>` |
| find out what is wrong | `jumelle doctor --session app` |

**Git.** `.git` is never synced, so the WSL copy is the working tree only: commit, switch
branches and read the diff on Windows. `git status` there shows what the agent changed.

**Build outputs.** `node_modules`, `target`, `.venv` and the like are not synced either:
install dependencies and build on each side.

**Get a file back.** Replaced and deleted files are kept
([details](#%EF%B8%8F-restore-a-file)). In the project's folder, while it goes on syncing:

```powershell
jumelle restore --list
jumelle restore src/main.rs
```

### With an AI agent

Start the agent in the WSL folder (`~/app`). With nothing else to set up, what it writes
appears on Windows at once, and what you save on Windows appears under it at once.

- **Keep it away from the rest of the PC**: `jumelle isolate`
  ([quick start](#-quick-start), step 3), and a Linux user without `sudo` or `docker`.
- **Keep secrets out of WSL**: add `".env"` and `".env.*"` to `ignore`. What was copied
  before stays: delete it in WSL by hand (an excluded file is never deleted for you).
- **Do not let files change under it in the middle of a turn**: hold Windows' changes back,
  and let them through between turns:

  ```powershell
  jumelle mode push-only app      # until `mode two-way`, `jumelle up`, or a restart
  jumelle pull-now app            # before each turn: Windows' changes go to WSL
  jumelle flush app               # after it: exit code 0 when everything is on Windows
  ```

### Change the settings

`jumelle up` writes one short file per project,
`%LOCALAPPDATA%\jumelle\sessions\<name>.toml` (it prints the path). Edit it, then run
`jumelle up` again in the project. What people change most:

| To | Put in the file |
|---|---|
| leave more out (gitignore syntax) | a line in `ignore`, such as `"*.log",` |
| sync a build output after all | remove its line from `ignore` |
| sync one way only | `mode = "push-only"` (WSL → Windows) or `"pull-only"` |
| let WSL win conflicts | `conflicts = "beta-wins"`; `"freeze"` to decide each by hand |
| go easy on the PC | uncomment `[limits]` ([details](#limit-what-jumelle-uses)) |
| copy less eagerly | `[watch]` with `instant = false`, `debounce = "500ms"` |

Keys without a table (`mode`, `conflicts`...) go above the first `[table]`. A typo is an
error, not a silent default. Everything else: [Configuration](#%EF%B8%8F-configuration).

## 🧰 Commands

| Command | What it does |
|---|---|
| `jumelle up [FOLDER]` | Keeps a folder in sync with WSL from now on, in the background ([quick start](#-quick-start)). Run it again to apply edited settings. Waits for the first sync (`--timeout`, default 10 min; it goes on past it). Exit code `0` in sync, `1` paths need attention or still copying, `2` error. `--no-autostart` leaves the start at logon out; `--json` for scripts. |
| `jumelle down [NAME\|FOLDER]` | Stops what `up` set up, after a final flush. Files, kept versions and settings stay; `up` starts again where it stopped. With the last session, the daemon and its start at logon go too. |
| `jumelle isolate [--yes\|--undo]` | Closes WSL's access to the Windows drives and programs in one distribution (`/etc/wsl.conf`, the previous file is kept), restarts it, and reports what is still open. Without `--yes` it only shows. Exit code `0` nothing open, `1` something is, `2` error. |
| `jumelle sync [WINDOWS] [LINUX]` | One pass. Exit code `0` in sync, `1` conflicts, skipped paths or changes held by the mass-change guard, `2` error (including a [tree identity](#agreed-state-trash-and-conflicts) mismatch). |
| `jumelle run [SESSION]` | Keeps the pair in sync in the foreground (the same engine as `watch` and the daemon) until Ctrl+C, then runs a **final flush**: exit code `0` converged, `1` paths remain unpublished, `2` error. `--stop-on-eof` also stops it when its standard input ends (for a launcher that owns it). Refuses a pair the daemon runs unless `--take-over` ([details](#-run-in-the-background)). |
| `jumelle watch` | `jumelle run` under its 0.3 name, with the folders as arguments. Follows changes on both sides with native notifications (inotify, `ReadDirectoryChangesExW`), scanning only the folders that changed. A full scan runs at start, after lost events and every 5 minutes. Reconnects with backoff if WSL restarts. Falls back to a full pass every `--interval 2s` if notifications are unavailable (or with `--poll`). A few finished changes are copied at once; many at once are batched. Tune with `--debounce 100ms`, `--max-delay 1s`, `--rescan 5m` or a `[watch]` table. |
| `jumelle init [WINDOWS] [LINUX]` | Writes a commented `jumelle.toml`. |
| `jumelle install-peer` | Copies `jumelle-peer` into WSL (`~/.local/bin` by default) and checks its version. |
| `jumelle doctor` | Checks WSL, the peer version (an older protocol fails with the `install-peer` hint), both folders and runs a dry-run sync. |
| `jumelle restore --list [PATH-PREFIX]` | Lists the versions kept in `.jumelle/trash` and `.jumelle/conflicts` on both sides, newest first, with an ID for each. |
| `jumelle restore <ID\|PATH> [--to NEW-PATH]` | Puts a kept version back on its side, without replacing anything ([details](#%EF%B8%8F-restore-a-file)). |
| `jumelle status [--json]` | What the running (or last) `sync`/`watch` of the pair reports: state, last round, conflicts, blocked paths, held changes. Reads a file only. Exit code `0` synced, `1` syncing, pending, conflict or offline, `2` error or no status ([details](#-status-for-uis-and-scripts)). |
| `jumelle conflicts` | Lists what waits for a decision, from the last sync: conflicts frozen by their policy (both sizes and hashes, the rule) and changes held by the mass-change guard (lot id, deletions and overwrites). Needs no WSL; works while `watch` runs. Exit code `1` if a conflict is frozen. |
| `jumelle resolve <PATH> --keep alpha\|beta` | Resolves a frozen conflict: keeps the Windows (`alpha`) or WSL (`beta`) version on both sides; the other one goes to `.jumelle/conflicts/` first. Refused (exit code `2`) if either side changed the file since it was reported. |
| `jumelle approve <LOT-ID>` | Applies the changes the mass-change guard held, by a lot id a sync or `jumelle conflicts` printed: those that id listed whose files both sides still hold as they were (for an overwrite, WSL's version included). The others stay held under the lot's current id, which it prints (exit code `1`). Refused (exit code `2`) for an id the lot was never given or under which nothing still waits as it was, and while the session's mode does not write a side those changes are on (always while `paused`). |
| `jumelle flush [SESSION]` | A full round now in the session's [mode](#modes), and wait (`--timeout`, default 10 min). Exit codes of `sync`; `1` also when no answer came in time. |
| `jumelle checkpoint [SESSION]` | A full round in both directions now, whatever the mode, and wait. |
| `jumelle pull-now [SESSION]` | Brings Windows' changes to WSL now and waits at most `--timeout` (default 15 s; without a daemon, starting WSL and the peer is not counted): call it before an agent's turn. |
| `jumelle mode [MODE] [SESSION]` | Shows the mode, or changes it in a session the daemon runs: `two-way`, `push-only`, `pull-only`, `paused`. |
| `jumelle session add\|remove\|list` | Names a `jumelle.toml` as a session for the daemon (`add NAME [--config FILE]`). |
| `jumelle daemon start\|stop\|status` | The per-user background controller ([details](#-run-in-the-background)). |
| `jumelle repair` | Hashes every file again on both sides and reconciles them in the pair's mode (refused while `paused`), deleting nothing: deletions it finds, and replacements of Windows files by WSL's version, are held as a lot for `jumelle approve`, and no later sync applies them unasked, whatever the mass-change limit. Refuses `--allow-mass-delete`. |

Common flags for `sync`, `run`, `watch`, `repair` and `doctor`. The other commands on a
pair take only the folder flags, `--config`, `--distro` and `--json`, plus: `--session`,
`--peer` and `--transport` (`conflicts`, `resolve`, `approve`, `flush`, `checkpoint`,
`pull-now`, `mode`, `restore`); `--session` (`status`). In the folder of a registered
session, none of these is needed.

| Flag | Meaning |
|---|---|
| `-n, --dry-run` | Plan only: show what would be copied, deleted or resolved; changes nothing and saves no state. |
| `--mode two-way\|push-only\|pull-only\|paused` | Which directions apply ([modes](#modes)); `--direction to-wsl\|to-windows\|both` is the older form. |
| `--session NAME` | The folders of a registered session (`jumelle session add`). |
| `--conflicts alpha-wins\|beta-wins\|freeze` | Who wins when both sides changed a file: Windows (default), WSL, or nobody (both kept, reported until `jumelle resolve`). The loser is kept in `.jumelle/conflicts/`. Replaces the default policy only: per-path rules still apply. |
| `--allow-mass-delete` | Apply the deletions and replacements of Windows files the mass-change guard would hold, the held lot's included: for every round of `sync`, but for the **first full round only** of `run` and `watch`, if it starts within 10 minutes of the command (later rounds hold them for `jumelle approve`, which applies one reviewed lot). Refused by `repair`. |
| `--reset-state` | Forget the saved agreed state (after a tree identity error, or to start over); the next pass behaves like a first sync. |
| `-i, --ignore PATTERN` | Extra exclusion, gitignore syntax (repeatable). |
| `--fast` | Skip power-loss flushes (see [durability](#durability)). |
| `--json` | Machine-readable report on stdout. |
| `--events` | Also append events to the pair's `events.jsonl` ([details](#-status-for-uis-and-scripts)). |
| `-v, --verbose` / `-q, --quiet` | Every path / nothing when in sync. |
| `-d, --distro NAME` | WSL distribution (default: the WSL default). |
| `--max-file-size 2GiB`, `--max-entries N`, `--workers N` | Limits and parallelism. |
| `--no-hash-cache` | Hash every Windows file again instead of reusing the saved hashes. |
| `--transport stdio\|tcp` | Stream over `wsl.exe` stdio (default) or local TCP. |

## ⚙️ Configuration

Every setting has a default, so you can skip this section. The same keys work in both
places:

- **With `jumelle up`**: `%LOCALAPPDATA%\jumelle\sessions\<name>.toml`, applied by the next
  `jumelle up` ([what people change most](#change-the-settings)). If the project has its own
  `jumelle.toml`, `up` asks you to confirm the WSL folder it names (it prints the command),
  then works from a copy in that place: later changes of the project's file are not
  followed, and its `store-dir` and `mass-delete` are left out. Read such a file first when the project is not yours.
- **By hand** (`sync`, `watch`, `run`...): `jumelle.toml` in the current folder, or
  `--config FILE`; `jumelle init` writes a commented one. Command-line flags win. Relative
  paths are relative to the file.

```toml
windows = 'C:\work\app'
linux = "~/app"                       # absolute or ~/...
distro = "Ubuntu"                     # default: the WSL default distribution
peer = "~/.local/bin/jumelle-peer"
transport = "stdio"                   # or "tcp"
mode = "two-way"                      # or "push-only", "pull-only", "paused" (replaces `direction`)
durability = "durable"                # or "fast"
max-file-size = "2GiB"
max-entries = 1000000
workers = 8                           # threads per side (default: CPU count, 2 to 8)
idle-timeout = "120s"                 # stop a peer that makes no progress (keepalives alone: 15x this); "none" to disable
ignore-file = ".jumelleignore"        # "" to disable
hash-cache = true                     # keep Windows file hashes between runs (see below)
conflicts = "alpha-wins"              # or "beta-wins", "freeze"; or the table below
mass-delete = { count = 1000, fraction = 0.2 }   # deletions (and, on Windows, replaced files) per side held without approval
# store-dir = "~/.jumelle-stores"     # keep the Windows side's .jumelle here, not in the folder (see below)
# wsl-store-dir = "~/.local/state/jumelle"  # the same for the WSL side

ignore = ["node_modules/", "target/", ".venv/", "*.tmp"]

# Instead of `conflicts = "..."` (one or the other): a default and per-path rules
# (gitignore patterns, first match wins).
# [conflicts]
# default = "alpha-wins"
# rules = [
#     { pattern = "*.lock", policy = "freeze" },         # decide by hand: jumelle resolve
#     { pattern = "generated/", policy = "beta-wins" },  # files the Linux side owns
# ]

[watch]
events = true                         # false: poll every `interval` instead
instant = true                        # false: every change waits for `debounce`
debounce = "100ms"                    # quiet time before syncing many changes at once
max-delay = "1s"                      # longest wait after the first change of a burst
rescan = "5m"                         # full scan this often; "never" to disable
interval = "2s"                       # poll interval without events

[status]
events = false                        # true: write events.jsonl (or --events)
events-max-size = "8MiB"              # rotate events.jsonl above this size
events-keep = 3                       # rotated files kept
heartbeat = "5s"                      # status.json rewritten at least this often (max 5s)

# No limits unless this table is present (see "Limit what Jumelle uses").
# [limits]
# cpu = "25%"                         # share of all logical processors (1% to 100%); in WSL, scan and hashing only
# max-rate = "50MiB/s"                # content hashed plus copied, per side (at least 1MiB/s)
# priority = "low"                    # or "normal" (default)
```

Unknown keys are an error, so a typo does not go unnoticed. The values shown are the
defaults, except `windows`, `linux`, `distro`, `ignore` and the commented `[limits]`
example: by default nothing is limited. `store-dir` and `wsl-store-dir` have no default:
without them, each side's `.jumelle` stays in its folder. The file `jumelle up` writes
sets three of them: these two (outside the project) and `ignore` (`node_modules/`,
`target/`, `dist/`, `build/`, `.next/`, `.venv/`, `venv/`, `__pycache__/`, `*.tmp`).

### When a change is copied (`[watch]`)

With `instant = true`, a few finished changes are copied at once. Jumelle still waits for
`debounce` without a change (at most `max-delay`) when acting at once would do harm:

- a file still being written (on Windows, which does not say when a file is closed: an
  empty one or one of 1 MiB or more);
- more than 32 paths at once (a branch switch), or more than 8 deletions within a second, so
  that the [mass-change guard](#agreed-state-trash-and-conflicts) sees them together;
- a folder that never rests: it alone slows down, the others stay quick.

A Windows program that writes a small file in several steps, pausing in between, can have an
intermediate version copied; the final one follows. `instant = false` makes every change
wait for `debounce`.

### Exclusions

Patterns use **gitignore syntax** (negation, `**`, anchoring, `dir/`) and match
case-insensitively. They come from `ignore` in the config, `--ignore` flags, and a
`.jumelleignore` file at the Windows root. `.git/` is always excluded: sync the working
tree, not the repository internals. Excluded paths are neither scanned nor copied on
either side, and changing exclusions never deletes anything.

Settings files (`.jumelleignore`, the configured `ignore-file`, `jumelle.toml` at any
depth) are never copied from WSL to Windows: create and edit them on the Windows side. One
that appears only in WSL is reported as skipped (`Protected`). One that is deleted or
edited in WSL is put back from Windows (the WSL edit is kept in `.jumelle/conflicts/`),
and the report says so; it is never deleted or replaced on Windows.

### Durability

`durable` (default) flushes every received file to disk before it gets its final name, so
a power cut never leaves a truncated file under a real name. On Linux the flush is batched
(one `syncfs` per 256 files or 64 MiB; large files are flushed individually). `fast`
skips flushes: the file is still published atomically and verified (BLAKE3), but a crash
of the whole machine may lose recent copies. `fast` mostly helps on the Windows side,
where each flush is expensive.

### Hash cache

Jumelle remembers the hash of each Windows file in
`%LOCALAPPDATA%\jumelle\hash-cache\` (one small file per synced folder), so the next
`jumelle sync` does not open files that have not changed. This matters on Windows, where
opening a file makes Defender scan it. A file is hashed again if its size, times or file
id differ, or if it changed less than 2 seconds before the cache was written. A damaged
cache file is ignored. The receiving side checks every copy against the expected hash, so
a stale entry cannot produce a wrong file: the copy is refused and redone on the next
pass. Turn the cache off with `--no-hash-cache` or `hash-cache = false`; deleting the
folder is always safe.

### Windows store outside the folder (`store-dir`)

By default the Windows folder holds a hidden `.jumelle\` (tree identity, trash,
conflicts). With `store-dir = "~/.jumelle-stores"` in `jumelle.toml` (config only, no
flag), it lives in `<store-dir>\<pair>\` instead, `<pair>` being 32 hex digits, the same
name as the pair's files in `%LOCALAPPDATA%\jumelle\state\`. A leading `~` is your
profile; a relative path is relative to the config file. The WSL side has
[its own setting](#wsl-store-outside-the-folder-wsl-store-dir).

- The store must be on the **same drive** as the Windows folder, on a **local NTFS or
  ReFS** drive (not FAT32/exFAT, not a network share): a replaced file is moved there by
  a rename, never copied. It must not be the folder, inside it or contain it (also
  through a drive letter mapped with `subst`), nor be inside (or around) another
  registered session's folder or store. Links, junctions and mount points on its path
  are refused. All of this is checked before anything changes; `jumelle doctor` shows
  the store and whether it is bound to the folder. Pairs that are not registered
  (`jumelle session add`) are not compared with each other: register them all. Without
  `store-dir`, a pair still refuses a folder that holds a registered session's store,
  but a registry it cannot read changes nothing.
- **Switching it on** for a folder that has a `.jumelle\` moves it there (one rename, at
  the next sync that changes something; a dry run moves nothing). If both exist, the sync
  stops and says which one to keep.
- **Switching it off or changing it** is refused while the old store exists (and holds
  something), and so are `restore` and `restore --list` for Windows: the message says
  what to move where (switched off: rename the store folder itself to `.jumelle` in the
  Windows folder). Other spellings of the same folder (letter case, a trailing `\`,
  `\\?\`, an 8.3 name) are no change. `--reset-state` starts over instead (a first sync,
  which deletes nothing; the old store stays where it is, but `restore` no longer lists
  it).
- The store remembers the folder's NTFS identity. A folder deleted and re-created,
  restored from a backup or copied from another drive is refused like a changed tree
  identity (`--reset-state` binds the store to it again, keeping the trash and conflicts).
  A folder **renamed or moved** on the same drive is a new pair: the first sync names
  the old store folder to rename so its identity and kept versions follow. A **second
  pair** of the same Windows folder (another WSL folder) with the same `store-dir` is
  told to run its first sync with `--reset-state` to get a store of its own (or, if it
  replaces the first pair, to rename that pair's store).
- An **emptied folder** is refused: if a full sync finds no file at all in the Windows
  folder while files were in sync and WSL still holds some of them, nothing is deleted in
  WSL (empty folders left behind do not count). Delete those files in WSL instead (the
  next sync then records that both sides are empty), or run `--reset-state` to copy the
  WSL files back; for a session the daemon runs, `jumelle run <session> --take-over
  --reset-state` (in two-way mode: `pull-only` copies nothing to Windows). The same holds
  when `run` or the daemon notices the files going folder by folder: once none of them is
  left on Windows, the round is refused. Subfolders deleted slowly, one after another, are
  ordinary deletions until then (kept in WSL's trash). This also refuses deleting the very
  last file of the folder on Windows: delete it in WSL.
- Reports then give kept Windows versions as absolute paths in the store
  (`C:\Users\me\.jumelle-stores\5924...\trash\20261222T103354Z-e88c\src\main.rs`);
  WSL ones, and every value without `store-dir`, stay `.jumelle/trash/...`.

### WSL store outside the folder (`wsl-store-dir`)

By default the WSL folder holds a `.jumelle/` too. With
`wsl-store-dir = "~/.local/state/jumelle"` (config only; `jumelle up` sets it) it lives in
`<wsl-store-dir>/<pair>/` instead, and programs that work in the folder see only its files.

- It must be **on the same mount** as the WSL folder (a replaced file is moved there, never
  copied) and outside it. For a folder on another disk, `jumelle up` uses
  `.jumelle-stores` next to it. A folder that is a mount of its own has no such place: its
  `.jumelle` stays inside, and `up` says so.
- **Switching it on** moves the folder's `.jumelle` there at the next sync, with everything
  it keeps. The peer must be 0.4.2 or later (`jumelle up` updates it). **Switching it off**,
  or changing it, is refused as a missing tree identity: move the store folder back to
  `.jumelle` in the WSL folder (or to its new place), or use `--reset-state`.
- A WSL folder that was **deleted and created again**, or **emptied** (`rm -rf ~/Docs/*`), is
  refused and nothing is deleted on Windows; `--reset-state` starts over and copies the
  Windows files back. An emptied folder is accepted again as soon as one file is in it: the
  other files then count as deleted, and are kept in the Windows trash as usual.
- Reports and `restore` still name kept WSL versions `.jumelle/trash/...`: read `.jumelle`
  as that folder.
- The peer itself stays visible in WSL as a process and at `~/.local/bin/jumelle-peer`.

### Choose where Jumelle keeps its files

`jumelle up` takes both places the first time (later, edit the settings):

```powershell
jumelle up C:\Docs --store-dir C:\hidden\win --wsl-store-dir '~/.local/share/.hidden'
```

| What | Where | Chosen with |
|---|---|---|
| settings, state, logs | `%LOCALAPPDATA%\jumelle` on Windows; none in WSL | - |
| replaced and deleted Windows files | `~/.jumelle-stores` | `--store-dir` (same drive as the folder) |
| replaced and deleted WSL files | `~/.local/state/jumelle` | `--wsl-store-dir` (same mount as the folder) |
| the program in WSL | `~/.local/bin/jumelle-peer` | `--peer` |

In WSL the folder must be writable by the default user, which runs the peer. Jumelle closes
it to other users, but a program that runs **as that same user** can open it wherever it is:
to keep an agent out, run it in a sandbox or container that shows it only the synced folder.

### Many repositories in one folder

To sync a folder such as `C:\Docs` that holds many git repositories, without a Jumelle
folder in any of them, sync that folder, as one pair:

```powershell
jumelle up C:\Docs
```

A repository inside it is then synced as part of it (`C:\Docs\app` is `~/Docs/app`), and
`jumelle up` in one of them says so instead of syncing it twice. New repositories are
picked up as they appear.

- **`.git` is never synced**, in any repository, at any depth: the WSL copy is the working
  trees only, so `git` does not work there and commits happen on Windows. `git status` on
  Windows shows what the WSL side changed.
- **The repositories' `.gitignore` files are not used.** Exclusions come only from
  `ignore`, `--ignore` and `.jumelleignore` at the top of the synced folder (gitignore
  syntax): list build outputs and dependencies there, or they are synced.
- Nothing of Jumelle is written in `C:\Docs` or `~/Docs` (`up` sets `store-dir` and
  `wsl-store-dir`; on Windows a file being received
  appears for a moment under a `.jumelle-tmp-` name next to its final place), so the
  repositories need no `.gitignore` entry.

### Limit what Jumelle uses

By default Jumelle uses what it can: a first sync of a big tree, or an agent rewriting
thousands of files, keeps every worker busy. On a laptop, beside your editor and builds:

```toml
workers = 4             # threads per side: bounds the peak (and memory in flight)

[limits]
priority = "low"        # yield the CPU and disk to everything else
cpu = "25%"             # at most a quarter of the machine, averaged over a second
max-rate = "100MiB/s"   # content hashed plus copied, per side
```

- **`priority = "low"`** lets everything else go first. Windows: background mode for
  Jumelle's worker threads (low CPU, I/O and memory priority). WSL: nice 10 and the idle
  I/O class (which WSL 2's virtual disk does not honour today). Alone on the machine it
  does not slow copies to WSL, but on Windows its I/O also waits behind Defender scanning
  the files Jumelle just wrote: a copy of 10 000 files to Windows took 3.5 times as long.
  Fine for a daemon nobody waits on; leave it out for a big first sync you watch.
- Any `[limits]`, `priority = "low"` alone included, also changes the **order of copies**
  within a round: copies that replace a file first, then the others, smallest first, so
  small edits land early during a large copy. What is copied stays the same.
- **`cpu`** is Jumelle's own CPU time, as a share of all logical processors (`25%` of 12
  processors is 3 processors' worth). On Windows it covers everything Jumelle does. In WSL
  it covers only the peer's **scanning and hashing**: the CPU the peer spends sending and
  receiving copies is not counted: copying many small files, the peer can use most of a
  processor while Windows stays at its share. Use `max-rate` to slow copies in WSL too. On
  processors with efficiency cores a capped round can need up to about 1.5 times the CPU
  time it needs uncapped.
- **`max-rate`** counts the bytes each side reads to hash plus the bytes it copies; with
  `max-rate = "50MiB/s"` a first sync of 1 GiB takes about 40 s (read once to hash, once to
  copy).
- Limits make rounds longer, never different. Steps that move a file aside and replace it
  never wait: the round pays for them beforehand (at most 30 s of each limit) and
  afterwards (at most 30 s more), so replacing very large files, or much work of that
  kind, goes over the average. A stop (`Ctrl+C`, `jumelle daemon stop`) lifts the limits for the final
  flush. Each daemon session has its own limits.
- A sleeping round keeps no Windows folder locked that it is not using: after about a
  second of sleep it closes the folder handles it had open, so you can rename or delete a
  folder it is not copying into or from. Still locked until they are done: the folder of a
  file being copied and those of the few files read ahead (with their parent folders), and
  the folders a scan is going through until it ends.
- On the WSL side, `cpu` and `max-rate` slow the peer's scanning and hashing by at most
  30 s per round; copies both ways are paced from Windows, by `max-rate` only. A peer
  older than 0.4 ignores its limits and Jumelle warns once: run `jumelle install-peer`. A
  modified or hostile peer can ignore them too; the Windows-side limits hold whatever the
  peer does, except for replacing existing files: a round waits at most about a minute
  for them (30 s before, 30 s after), so rewriting many large files goes past the limit.
- Not counted: the antivirus scanning the files Jumelle writes (Defender's own process,
  5 to 7 times Jumelle's CPU for a copy of small files to Windows; a limit only spreads it
  over a longer time), and the WSL VM's own work.
- There is no memory limit: memory grows with the number of files (about 1.1 KiB each on
  Windows, 0.6 KiB in WSL), which `max-entries` bounds, not with file sizes. Figures:
  [docs/measurements](docs/measurements/2026-12-22-resource-limits.md).

## 🔄 What a sync does

Each pass scans both folders, hashes files (BLAKE3; Windows hashes are
[cached between runs](#hash-cache), WSL hashes between the passes of a `watch` session)
and compares each side with the **agreed state**: what both folders held after the last
completed sync. A side's file or folder has *changed* if it was created, edited, deleted or
turned from a file into a folder since then. Each side is only compared with its own
previous state (never a Windows time with a Linux time). Then, for each path:

| Windows | WSL | Result |
|---|---|---|
| unchanged | unchanged | nothing to do |
| changed | unchanged | the Windows state goes to WSL (copy, edit or deletion) |
| unchanged | changed | the WSL state goes to Windows |
| changed | changed the same way | nothing to write |
| deleted | edited or created | the edit wins: the file is copied back |
| edited | edited differently | **conflict**: decided by `conflicts` (Windows wins by default); the losing version is kept in `.jumelle/conflicts/` |
| file | folder | the folder wins; the file is moved to `.jumelle/conflicts/` |

- A file renamed or moved on one side, or a whole folder moved (`git mv`, a refactor, a
  branch switch), is **renamed** on the other side: nothing is copied again and nothing
  goes to the trash. This needs the content to be unchanged; a rename combined with an
  edit is a deletion plus a creation. Empty folders are created and removed too; a
  folder is only removed once it is empty. A folder deleted on one side that still holds
  excluded or unsyncable files on the other is kept there, reported once, and created
  again on the first side by the next sync: excluded files are never deleted.
- **The first sync** (or after `--reset-state`, an upgrade from 0.2, or a damaged state
  file) has nothing to compare with: files present on one side are copied, different
  contents are reported as conflicts and left as they are, and nothing is deleted. From
  the next sync on, such a conflict is decided by the `conflicts` policy.
- Permissions and timestamps are not replicated.
- Skipped, with a reason in the report: symlinks and junctions, FIFOs and devices,
  hard-linked files, names Windows cannot hold (`aux.txt`, `a:b`, trailing dot or space),
  non-UTF-8 names, files over the size limit, cloud placeholders (OneDrive "online-only"),
  paths that differ only by case (`Readme` vs `README`), file/folder clashes, files that
  changed during the copy, and files an editor created meanwhile. A file that could not be
  read is never taken as deleted.
- A missing root folder is created on first sync.

### Agreed state, trash and conflicts

The agreed state is saved on Windows in `%LOCALAPPDATA%\jumelle\state\`: per folder pair,
a checksummed snapshot (`.state`) and a journal of what each sync changed (`.journal`). A
sync writes its intent there before changing anything and records the changes as they
land, so a sync that is killed or loses power part-way is picked up by the next one,
which checks both folders again; a dry run writes nothing. Deleting both files is safe:
the next sync behaves like a first sync. A state written by a newer Jumelle is refused
(exit code `2`) rather than misread.

Each root holds a `.jumelle/` folder, which is never synced (add it to your `.gitignore`).
With [`store-dir`](#windows-store-outside-the-folder-store-dir), the Windows side's is
`<store-dir>\<pair>\` instead, with the same content plus `root` (the folder's NTFS
identity); a `.jumelle` in the Windows folder is then still never synced.
[`wsl-store-dir`](#wsl-store-outside-the-folder-wsl-store-dir) does the same in WSL.

- `.jumelle/id`: a random **tree identity**. If a root's identity does not match the
  saved state (the folder was replaced, restored from a backup, or the WSL distribution
  was reinstalled), the sync stops with exit code `2` instead of reading the difference
  as deletions. Check the folders, then run once with `--reset-state`.
- `.jumelle/trash/<batch>/`: files replaced by an edit or deleted by a sync, at their
  original relative path ([restore one](#%EF%B8%8F-restore-a-file)). The trash is pruned
  after each full sync: entries older than 7 days go, then the oldest until it is under
  2 GiB, except entries of the last 24 hours, which the size limit never removes: for up
  to a day the trash has no size cap, so a large round, or an agent in WSL rewriting a
  large file again and again (each replaced version is kept), can fill the disk.
- `.jumelle/conflicts/<batch>/`: versions that lost a conflict. Never pruned.

**Mass-change guard.** If one sync would delete more files on one side than
`max(count, fraction × synced files)` (by default `max(1000, 20%)`), none of those
deletions are applied: they are reported as skipped (exit code `1`) and stay pending, as a
lot with an id (`jumelle conflicts` shows it). On Windows, files WSL would replace (an
edit, a folder in place of the file, a conflict WSL wins under `beta-wins`) count with the
deletions: past the limit they are held in the same lot, and Windows keeps its version
until you approve. New files and renames are never counted, and a first sync has no
guard. A held change then **stays held**, path by path, in every later sync, full or
limited to a folder (`watch`), whatever the limit and whatever WSL does to the file
meanwhile, until you approve it, `jumelle resolve` decides it, `--allow-mass-delete`
applies it, or there is nothing left to apply (both sides agree again, Windows changed
the file so that it would no longer be replaced or deleted, or WSL gave a held deletion's
content another name: that is a rename, and Windows keeps the content under it). Held changes do not count
toward the limit of other changes, which go through as usual. Changes held later join the
same lot. The lot takes a new id whenever its content changes (a change joins, or WSL
saves a held file again); check the changes, then run `jumelle approve <LOT-ID>` with the
id you were shown: it applies the changes that id listed whose files both sides still
hold as they were (WSL's version included), and keeps the others held under the lot's
current id, which it prints. An id the lot was never given, or under which nothing still
waits as it was, is refused (exit code `2`) with the current id. `--allow-mass-delete`
approves them instead: for a whole `jumelle sync`, but only the first full round of `run`
or `watch`, and only within 10 minutes of its start. Copies of new files still go through.

A branch switched in WSL that changes more files than the limit leaves Windows partly
switched until you approve: new files and renames land at once, edits of existing files
and deletions wait in the lot.

**One sync at a time.** A `sync` or `watch` (and a `restore` the daemon does not do) holds a lock on its pair of
folders (`%LOCALAPPDATA%\jumelle\state\<pair>.lock`) for its whole run; a second one on
the same pair stops at once with exit code `2` and names the holder. It is an operating
system lock, released when the process exits or is killed, so there is never a stale lock
to delete.

**`jumelle watch`** runs the same sync as `jumelle sync`, triggered by change
notifications on both sides and limited to the folders that changed. It holds the lock and
the WSL session across passes, rescans everything at start, after lost events and every
5 minutes, and reconnects with backoff if WSL restarts. Stop it with Ctrl+C.

### Safety model

The Linux side may run untrusted code (for example an AI agent), so the Windows controller
treats everything the peer says as hostile:

- every name is parsed once and checked against NTFS rules before any write; paths cannot
  escape the root (`..`, absolute paths, alternate data streams, device names);
- directories are opened one component at a time without following links or reparse
  points, through capability handles (`cap-std`);
- files are written under a temporary name (marked delete-on-close on Windows, `O_TMPFILE`
  on Linux) and renamed **without replacement** once complete and verified; a crash leaves
  nothing behind;
- sizes, entry counts and message lengths are bounded; the session is authenticated on
  TCP with a random key;
- settings files (`jumelle.toml`, `.jumelleignore`) are never copied from WSL, so the Linux
  side cannot choose exclusions or the program `wsl.exe` starts;
- names and messages from the peer are printed with control characters escaped, so they
  cannot inject terminal escape sequences.

## ♻️ Restore a file

Every file a sync replaced or deleted, and every conflict loser, is kept on the side that
lost it (in its `.jumelle/`, or on Windows in the
[`store-dir`](#windows-store-outside-the-folder-store-dir) store). List them:

```text
> jumelle restore --list src/
SIDE     KEPT AT (UTC)             SIZE  ID
wsl      2026-12-14 10:15:00    4.0 KiB  trash/20261214T101500Z-3f2a/src/main.rs
windows  2026-12-13 18:02:11    3.1 KiB  conflicts/20261213T180211Z-91c0/src/lib.rs
2 version(s). Restore one: jumelle restore <ID> [--side windows|wsl] [--to NEW-PATH]
```

Restore by ID, or by path for its newest version. Paths start from the synced folder:

```powershell
jumelle restore trash/20261214T101500Z-3f2a/src/main.rs
jumelle restore src/lib.rs --to src/lib.old.rs
```

- The kept version is **copied** back to its original path (or `--to`) on the side that
  kept it, and stays in the store. A session the daemon runs (`jumelle up`) goes on during
  a restore and copies the file to the other side at once; otherwise the next sync does.
- It **never replaces** a different file: if something else is at that path, nothing is
  written and the message suggests `--to`. If the same content is already there, it says
  so and does nothing.
- An ID can exist on both sides: add `--side windows` or `--side wsl`. A path kept on both
  sides also needs `--side` (times from the two sides are never compared).
- `--json` prints the list or the result as JSON. Exit code `0` done, `2` error.

## 📡 Status for UIs and scripts

While `jumelle sync`, `run`, `watch` or a daemon session runs, it keeps a `status.json` for its pair next to
the pair's state (`%LOCALAPPDATA%\jumelle\state\<pair>.status.json`): the state
(`synced`, `syncing`, `pending`, `conflict`, `error`, `offline`), the last and current
round, conflicts with ids, blocked paths with their reasons, changes held by the
mass-change guard, and a heartbeat rewritten at least every 5 s. With `--events` (or
`[status] events = true`) it also appends one JSON line per round, conflict, blocked path,
held lot, peer connection or loss and error to `<pair>.events.jsonl`, rotated by size.

```text
> jumelle status
pending: watch (pid 18244), updated 2 s ago
pair: C:\work\app <-> Ubuntu:~/app
last round: 2026-12-18T09:31:00.398Z (148 ms, changes, targeted), ok: copied 0 to Windows, 2 to WSL; deleted 0/0; moved 0/0; 0 conflict(s) resolved
files: 1250 on Windows, 1250 in WSL
blocked (1):
  node_modules/.bin/tsc (WSL): Symlink (symbolic link or reparse point)
status file: C:\Users\me\AppData\Local\jumelle\state\0f3a….status.json
```

- `jumelle status --json` prints the same document; `state` is what you should show, and
  `recorded_state` what the session wrote.
- A session that stopped, crashed or whose heartbeat is older than three intervals is
  `offline`; after a one-shot `jumelle sync`, its result stays in `recorded_state`.
- Paths from WSL are capped and control characters escaped in both files, so printing
  them is safe.
- The schema is versioned and only grows; see
  [docs/status-and-events.md](docs/status-and-events.md) before writing a reader.

## 🌙 Run in the background

`jumelle run` keeps a pair in sync for as long as it runs. The **daemon** does the same
for every registered session, in the background, until you stop it or log off.
[`jumelle up`](#-quick-start) sets all of it up; by hand, with a `jumelle.toml` of your
own:

```powershell
cd C:\work\app; jumelle session add app       # a name for .\jumelle.toml (both folders set)
jumelle daemon start                            # detached; log in %LOCALAPPDATA%\jumelle\daemon
jumelle daemon status                           # sessions, their mode and state
jumelle flush app                               # commands go through the daemon when it runs
jumelle daemon stop                             # final flush of each session; exit 1 if paths stay unpublished, 2 if a flush failed
```

- One daemon per Windows user, no admin. It talks to the CLI over a named pipe only your
  user (at your integrity level) can open.
- `status`, `flush`, `checkpoint`, `pull-now`, `mode`, `resolve`, `approve` and `session`
  go through the daemon when it runs the pair, with the output and exit codes they have
  without it. Without the daemon, `flush`, `checkpoint`, `pull-now`, `resolve` and
  `approve` run their own round and need the pair free: while a foreground `jumelle run`
  or `watch` owns it (after `--take-over` too), they are refused (exit code `2`), and
  `jumelle mode MODE` cannot change its mode. A foreground run cannot be steered; only
  `status` and `conflicts` work beside it.
- `jumelle run` on a pair the daemon runs is refused; `jumelle run --take-over` asks the
  daemon to hand it over (after its final flush) and the daemon takes it back after the
  run ends.
- A lost WSL connection is retried with backoff; a session that crashes is restarted;
  both show in `jumelle status` and the log.
- `jumelle up` also starts the daemon at each logon, without a window (`jumelle down` of
  the last session, or Task Manager's "Startup apps", turns that off; `session add` and
  `daemon start` alone do not turn it on). WSL then starts at logon too.

### Modes

| Mode | Applies | Waits (queued) |
|---|---|---|
| `two-way` | both ways | nothing |
| `push-only` | WSL → Windows | Windows' changes |
| `pull-only` | Windows → WSL | WSL's changes |
| `paused` | nothing | everything |

Changes are still detected; a queued change applies as soon as the mode allows it.
`jumelle status` shows the mode and how many changes wait. For an agent working in WSL:
register the pair as a session in `push-only` mode and let the daemon run it, then call
`jumelle pull-now` before each turn and `jumelle flush` after it, so files never change
under the agent mid-turn. This needs the daemon to own the session (or nothing at all
running the pair, each trigger then being one round of its own); it does not work beside
a foreground `jumelle run`, which holds the pair.

Details, JSON outputs and the daemon's replies:
[docs/daemon-ipc.md](docs/daemon-ipc.md).

## 📊 Performance

**While it runs** (0.4): from a write on one side to the new content on the other. Medians
of two alternated runs in a tree of 40 000 files, `durable` mode, WSL folder on ext4
([docs/measurements](docs/measurements/2026-12-22-edit-latency.md)):

| Scenario | Before | 0.4 |
|---|---:|---:|
| edit a file on Windows, see it in WSL | 214 ms | **43 ms** |
| edit a file in WSL, see it on Windows | 238 ms | **33 ms** |
| delete a file, either way | 192–206 ms | **22–26 ms** |
| edit a file while a log is written next to it, either way | 741–813 ms | **35–52 ms** |

On a busy disk an edit can take 70 to 150 ms: what is left is mostly disk flushes.

**One pass** (`jumelle sync`).
Medians of 3 runs on a laptop (i7-1355U, Windows 11 with Defender on, WSL 2, NVMe),
2 000 × 4 KiB files or one 256 MiB file, `durable` mode, stdio transport, including the
`wsl.exe` start. The full tables, with canaries, are in
[docs/measurements](docs/measurements/2026-12-12.md).

| Scenario | v0.1 | v0.2 |
|---|---:|---:|
| 2 000 small files → WSL | 10.6 s | **0.49 s** |
| 2 000 small files → Windows | 9.0 s | **2.7 s** |
| 256 MiB file → WSL | 1.7 s | 1.7 s |
| 256 MiB file → Windows | 2.1 s | **1.6 s** |
| no-op check, 4 000 files | 1.2 s | **0.17 s** |
| 1 000 + 1 000 files, both ways | 9.6 s | **2.1 s** |

**0.3** adds the agreed state (deletions, renames, conflict policy). Compared with 0.2 in
alternated runs ([docs/measurements](docs/measurements/2026-12-15-agreed-state.md)), it
is not slower on any of the rows above: the no-op check is 13–16 % faster with the saved
state and hash cache, and copies are within noise. Those runs were made on a heavily
loaded machine, so their absolute times are not comparable with the table above. New in
0.3, on 2 000 files in one folder, with that load:

| Scenario | 0.3 |
|---|---:|
| folder renamed on Windows, renamed in WSL | 0.45 s |
| folder renamed in WSL, renamed on Windows | 0.8 s |
| folder deleted on Windows, moved to the WSL trash | 0.36 s |
| folder deleted in WSL, moved to the Windows trash | 0.69 s |

Copies to Windows are bounded by NTFS and Defender: each new file costs a create, a
rename and a flush. `--fast` removes the flush. Excluding the destination folder from
real-time scanning helps too.

### Limits and comparison

Stress tests (`jumelle-stress`) copied 200 000 files in one pass, 50 000 files in one
folder, 4 GiB files each way and paths of 4 000 bytes, survived 82 000 concurrent edits
and a tree of hostile names, and measured Jumelle against tar, robocopy, rsync and cp:

| | 10 000 small files → WSL | → Windows | 1 GiB → WSL | → Windows |
|---|---:|---:|---:|---:|
| jumelle | 1.95 s | 24.2 s | 9.1 s | 6.3 s |
| jumelle --fast | 1.79 s | 16.8 s | 7.0 s | 4.9 s |
| tar, piped through `wsl.exe` | 1.42 s | 5.8 s | 4.3 s | 5.2 s |
| robocopy /MT:8 via `\\wsl.localhost` | 15.4 s | 14.0 s | 5.4 s | 5.0 s |
| rsync -a via `/mnt/c` | 38.0 s | 225 s | 22.7 s | 7.8 s |

Toward WSL Jumelle is close to a raw tar stream; toward Windows, tools that write files in
place are faster than Jumelle's verified, atomic, no-replace publishing. Limits, memory
figures, caveats and public sources:
[docs/measurements/stress-2026-12-12.md](docs/measurements/stress-2026-12-12.md).

## 🩺 Troubleshooting

- **`jumelle doctor` first.** It names the failing piece and the fix.
- **"WSL interop is enabled"** (`jumelle doctor`): see the security note below.
- **"docker-desktop is Docker Desktop's internal distribution"**: Docker Desktop can
  become the WSL default. Pass `--distro Ubuntu` (or set `distro`) to every command,
  including `install-peer`.
- **peer not found**, or **"the Linux peer speaks protocol N but this controller speaks
  protocol 4"**: run
  `jumelle install-peer` (with the same `--distro`) so the peer comes from the same release.
- **"the ... folder's tree identity (.jumelle/id) is missing / differs"**: one root is not the folder the
  last sync saw (replaced, restored, or the distribution was reinstalled). Check both
  folders, then run `jumelle sync --reset-state` once.
- **"the Windows folder ... is not the folder its Jumelle store ... was made for"**,
  **"... its Jumelle store ... does not exist"** (`store-dir`): the folder was re-created,
  restored or copied, or the store was deleted or moved. Check the folder, then run
  `jumelle sync --reset-state` once (it deletes nothing).
- **"the Windows folder ... holds no synced file"** (`store-dir`): the folder was emptied.
  Nothing was deleted in WSL. To delete everything, delete those files in WSL too; to get
  them back, run `jumelle sync --reset-state` (a session the daemon runs:
  `jumelle run <session> --take-over --reset-state`).
- **"store-dir changed from ... to ..."**, **"... but store-dir is not set now"**, **"both
  ... and ... exist"**, **"... holds the tree identity and kept versions of the Windows
  folder ... under another pair"**, **"... is the store of another pair that syncs this
  same Windows folder"**: the message names the folder to move or rename, or says to use
  `--reset-state`. Nothing was changed.
- **"another jumelle (...) is already running for this pair of folders"**: only one
  process (the daemon, a `run` or `watch`, or a command such as `sync`) may own a pair of
  folders at a time (exit code `2`). The message names the lock file and the process
  holding it: stop that `run` (or wait for that `sync`) and run again; if it is the
  daemon, use `jumelle flush` or `jumelle run --take-over`. The lock is released automatically when the holder exits or is
  killed, so there is never a stale lock to delete. `jumelle doctor` reports the same
  error in its dry run while a `watch` runs.
- **"deletion held back by the mass-deletion guard"** or **"overwrite of a Windows file
  held back by the mass-change guard"**: check that the changes are intended (`jumelle
  conflicts` lists the lot), then run the `jumelle approve <LOT-ID>` the message names.
- **"changed since it was reported as a frozen conflict"** (`jumelle resolve`): a side
  edited the file after the sync that froze it. Run `jumelle sync` (or look at `jumelle
  conflicts`), then resolve again.
- **Linux folder on `/mnt/c/...`**, or on any other mount of a Windows folder: that is the
  Windows disk seen through 9P; pick a folder under `~` instead.
- **TCP transport refused or slow to start**: it depends on WSL localhost forwarding,
  which can be disabled by policy and takes about a second to expose a port. Prefer the
  default `stdio` transport, which is also faster.
- **Something is slow or stuck**: set `JUMELLE_TRACE=1` (and `WSLENV=JUMELLE_TRACE/u` to
  trace the peer too) to print each phase with timings. A session that makes no progress
  for `idle-timeout` (120 s) is stopped with an explanation; a peer that only sends
  keepalives without answering, after 15 times that (30 min). A first scan of a very
  large WSL folder (millions of files, or hashing hundreds of GiB) can exceed that and
  then never completes, since each new peer starts hashing again: raise `idle-timeout`,
  or set it to `"none"`, for such a tree. Stopping (Ctrl+C, `daemon
  stop`) cuts a peer that keeps the round in progress waiting for 30 s, or the final
  flush for 5 minutes; a second Ctrl+C stops at once.
- **Many skipped "changed during the copy"**: a build or editor was writing at that
  moment; the next pass copies them.
- **"kept: it still holds entries that are not synced"**: a folder was deleted on one side
  but holds excluded or unsyncable files on the other. Jumelle never deletes those; it
  keeps the folder and recreates it on the first side. Delete it by hand on both sides if
  you really want it gone.
- **`Protected` "... restored in WSL"**: something in WSL deleted or edited a settings file.
  Windows' version was put back; the WSL edit is in `.jumelle/conflicts/` (see
  `jumelle restore --list`). Edit settings on Windows.
- **"already exists in the ... folder and differs"** from `jumelle restore`: restore under
  another name with `--to NEW-PATH`, or move the existing file away first.

## 🛠️ Development

See [CONTRIBUTING.md](CONTRIBUTING.md). In short:

```sh
cargo test --workspace                       # unit + in-process end-to-end tests
cargo clippy --workspace --all-targets -- -D warnings
cargo peer                                   # cross-compiled Linux peer
```

Jumelle is a command-line tool: its stable interfaces are the `jumelle` command (exit
codes, `--json`), `jumelle.toml`, `status.json` and `events.jsonl`. The Rust crates are
internal (`publish = false`) and have no API kept stable between releases.

Design: [SPEC.md](SPEC.md). Project layout:

```text
crates/jumelle/        the engine (internal): scan, plan, transfer, protocol, peer, transports
crates/jumelle-path/   the one place where names and paths are parsed
crates/jumelle-cli/    the `jumelle` command
crates/jumelle-bench/  benchmark harness (Windows + WSL)
crates/jumelle-*/     prototypes of the full SPEC engine (state, simulation)
```

## 🤝 Get involved

- 🚀 **Try it:** follow the [quick start](#-quick-start); `jumelle doctor` tells you what is missing.
- 📚 **Learn how it works:** the [design spec](SPEC.md).
- 🐛 **Report a problem:** [open an issue](https://github.com/TheotimeC/Jumelle/issues) with the output of `jumelle doctor`.
- 🔧 **Contribute:** read [CONTRIBUTING.md](CONTRIBUTING.md) and the rules in [AGENTS.md](AGENTS.md).
- ⭐ **Useful to you?** A star helps other WSL users find it.

## 📄 License

MIT, see [LICENSE](LICENSE).
