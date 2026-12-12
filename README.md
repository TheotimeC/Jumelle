<div align="center">

<img src="logo.svg" alt="Jumelle logo: binoculars (jumelles in French) whose twin lenses are a Windows folder and a WSL folder, joined by a sync bridge" width="240"/>

# Jumelle

[![CI](https://img.shields.io/github/actions/workflow/status/TheotimeC/Jumelle/ci.yml?branch=main&label=CI)](https://github.com/TheotimeC/Jumelle/actions/workflows/ci.yml)
[![Version](https://img.shields.io/badge/version-0.2.0-blue)](CHANGELOG.md)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)
[![Rust 1.87+](https://img.shields.io/badge/rust-1.87%2B-orange)](Cargo.toml)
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
> **Status: 0.2, early.** Jumelle copies files that exist on only one side and reports
> files that differ on both sides. It does **not** propagate edits or deletions yet:
> that needs a persistent shared state, which is planned ([semantics](#-what-a-sync-does)).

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
links are never followed, and nothing on Windows is overwritten or deleted.

```text
C:\work\app  ⇄  jumelle  ⇄  ~/app (ext4 inside WSL, where the agent works)
```

<div align="center">

| | Jumelle 0.2 |
|---|---:|
| ⚡ 2 000 small files → WSL | **0.49 s** |
| 🔍 No-op check, 4 000 files | **0.17 s** |
| 🧵 Processes per session | **1** `wsl.exe` |
| 🛡️ Files overwritten or deleted | **0** |

<sub>Medians of 3 runs, see [Performance](#-performance).</sub>

</div>

## ✨ Features

- ⚡ **Fast.** One `wsl.exe` process per session, full-duplex streaming, no per-file round
  trips, parallel hashing and writing. 2 000 small files reach WSL in about 0.5 s; an
  unchanged 4 000-file tree is checked in under 0.2 s ([measurements](#-performance)).
- 🛡️ **Safe.** Nothing is overwritten or deleted. Files are published atomically
  (never half-written, never replacing an existing file). Symlinks, junctions and special
  files are never followed. Everything coming from Linux is treated as untrusted.
- 🔁 **Keeps going.** A locked file, a hostile name or a file being edited mid-sync is
  reported and skipped; the rest of the tree still syncs.
- ⚙️ **Configurable.** A `jumelle.toml`, gitignore-style exclusions, one-way modes,
  durability, size and entry limits, worker count, JSON output, and a Rust library API.

## 📖 Contents

- [Quick start](#-quick-start)
- [Commands](#-commands)
- [Configuration](#%EF%B8%8F-configuration)
- [What a sync does](#-what-a-sync-does)
- [Use it as a library](#-use-it-as-a-library)
- [Performance](#-performance)
- [Troubleshooting](#-troubleshooting)
- [Development](#%EF%B8%8F-development)

## 🚀 Quick start

1. Download `jumelle-<version>-x86_64-windows.zip` from the
   [releases page](https://github.com/TheotimeC/Jumelle/releases) and unzip it somewhere
   on your `PATH`. It contains `jumelle.exe` and the Linux peer `jumelle-peer`.
2. Install the peer into WSL (no Rust needed in WSL):

   ```powershell
   jumelle install-peer            # default distribution; add --distro Ubuntu to choose
   ```

3. In your project folder:

   ```powershell
   cd C:\work\app
   jumelle init                    # writes jumelle.toml: C:\work\app <-> ~/app
   jumelle doctor                  # checks WSL, the peer and both folders
   jumelle sync                    # one pass
   jumelle watch                   # or keep syncing every 2 s
   ```

You can also skip the config file: `jumelle sync C:\work\app ~/app`.

### Build from source

```powershell
rustup target add x86_64-unknown-linux-musl
cargo build --release -p jumelle-cli         # target\release\jumelle.exe
cargo peer                                   # Linux peer, cross-compiled (no C toolchain needed)
.\target\release\jumelle.exe install-peer --from target\x86_64-unknown-linux-musl\release\jumelle-peer
```

## 🧰 Commands

| Command | What it does |
|---|---|
| `jumelle sync [WINDOWS] [LINUX]` | One pass. Exit code `0` in sync, `1` conflicts or skipped paths, `2` error. |
| `jumelle watch [--interval 2s]` | One pass per interval over one connection, with caches kept warm. Reconnects with backoff if WSL restarts. |
| `jumelle init [WINDOWS] [LINUX]` | Writes a commented `jumelle.toml`. |
| `jumelle install-peer` | Copies `jumelle-peer` into WSL (`~/.local/bin` by default) and checks its version. |
| `jumelle doctor` | Checks WSL, the peer version, both folders and runs a dry-run sync. |

Common flags for `sync`, `watch` and `doctor`:

| Flag | Meaning |
|---|---|
| `-n, --dry-run` | Plan only: show what would be copied. |
| `--direction to-wsl\|to-windows\|both` | One-way sync. |
| `-i, --ignore PATTERN` | Extra exclusion, gitignore syntax (repeatable). |
| `--fast` | Skip power-loss flushes (see [durability](#durability)). |
| `--json` | Machine-readable report on stdout. |
| `-v, --verbose` / `-q, --quiet` | Every path / nothing when in sync. |
| `-d, --distro NAME` | WSL distribution (default: the WSL default). |
| `--max-file-size 2GiB`, `--max-entries N`, `--workers N` | Limits and parallelism. |
| `--transport stdio\|tcp` | Stream over `wsl.exe` stdio (default) or local TCP. |

## ⚙️ Configuration

Settings are read from `jumelle.toml` in the current folder (or `--config FILE`);
command-line flags win. Every key is optional. Relative paths are relative to the file.

```toml
windows = 'C:\work\app'
linux = "~/app"                       # absolute or ~/...
distro = "Ubuntu"                     # default: the WSL default distribution
peer = "~/.local/bin/jumelle-peer"
transport = "stdio"                   # or "tcp"
direction = "both"                    # or "to-wsl", "to-windows"
durability = "durable"                # or "fast"
max-file-size = "2GiB"
max-entries = 1000000
workers = 8                           # threads per side for hashing and writing
idle-timeout = "120s"                 # stop a peer that makes no progress; "none" to disable
ignore-file = ".jumelleignore"        # "" to disable

ignore = ["node_modules/", "target/", ".venv/", "*.tmp"]
```

### Exclusions

Patterns use **gitignore syntax** (negation, `**`, anchoring, `dir/`) and match
case-insensitively. They come from `ignore` in the config, `--ignore` flags, and a
`.jumelleignore` file at the Windows root. `.git/` is always excluded: sync the working
tree, not the repository internals. Excluded paths are neither scanned nor copied on
either side, and changing exclusions never deletes anything.

### Durability

`durable` (default) flushes every received file to disk before it gets its final name, so
a power cut never leaves a truncated file under a real name. On Linux the flush is batched
(one `syncfs` per 256 files or 64 MiB; large files are flushed individually). `fast`
skips flushes: the file is still published atomically and verified (BLAKE3), but a crash
of the whole machine may lose recent copies. `fast` mostly helps on the Windows side,
where each flush is expensive.

## 🔄 What a sync does

Each pass scans both folders, hashes files (BLAKE3, cached between passes of a `watch`
session) and then, for each path:

| Windows | WSL | Result |
|---|---|---|
| file | missing | copied to WSL |
| missing | file | copied to Windows |
| file | same content | nothing to do |
| file | different content | **conflict**: both kept as they are, reported |

- Edits and deletions are **not propagated** in 0.2: a file edited after it was synced
  shows up as a conflict, and a deleted file comes back from the other side. Propagating
  them safely needs a persistent agreed state and a store for replaced versions (SPEC §4,
  §8). Until then, use `--direction` for one-way flows (for example an agent writes in WSL
  and you pull with `--direction to-windows`).
- Empty folders, permissions and timestamps are not replicated.
- Skipped, with a reason in the report: symlinks and junctions, FIFOs and devices,
  hard-linked files, names Windows cannot hold (`aux.txt`, `a:b`, trailing dot or space),
  non-UTF-8 names, files over the size limit, cloud placeholders (OneDrive "online-only"),
  paths that differ only by case (`Readme` vs `README`), file/folder clashes, files that
  changed during the copy, and files an editor created meanwhile.
- A missing root folder is created on first sync.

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
  TCP with a random key.

## 📦 Use it as a library

```rust
use jumelle::{Direction, FolderPair, SyncOptions, Transport};

fn main() -> std::io::Result<()> {
    let pair = FolderPair {
        windows_root: r"C:\work\app".into(),
        distribution: String::new(), // WSL default
        linux_root: "~/app".into(),
        peer: "~/.local/bin/jumelle-peer".into(),
    };
    let options = SyncOptions::default()
        .ignore(["node_modules/", "target/"])
        .direction(Direction::Both)
        .on_progress(|event| eprintln!("{event:?}"));

    // A session keeps one peer and warm caches across passes.
    let mut session = pair.connect(Transport::WslStdio, options)?;
    let report = session.sync()?;
    println!("{report}");
    for skipped in &report.skipped {
        eprintln!("skipped {skipped}");
    }
    Ok(())
}
```

`SyncReport` lists copied files, conflicts and skipped paths with typed reasons
(`SkipReason`). `jumelle::serve` runs a peer over any pair of streams, which is how the
test suite runs both sides in one process.

## 📊 Performance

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

Copies to Windows are bounded by NTFS and Defender: each new file costs a create, a
rename and a flush. `--fast` removes the flush. Excluding the destination folder from
real-time scanning helps too.

## 🩺 Troubleshooting

- **`jumelle doctor` first.** It names the failing piece and the fix.
- **"docker-desktop is Docker Desktop's internal distribution"**: Docker Desktop can
  become the WSL default. Pass `--distro Ubuntu` (or set `distro`) to every command,
  including `install-peer`.
- **peer not found**: run `jumelle install-peer` (with the same `--distro`).
- **Linux folder on `/mnt/c/...`**: that is the Windows disk seen through 9P; pick a
  folder under `~` instead.
- **TCP transport refused or slow to start**: it depends on WSL localhost forwarding,
  which can be disabled by policy and takes about a second to expose a port. Prefer the
  default `stdio` transport, which is also faster.
- **Something is slow or stuck**: set `JUMELLE_TRACE=1` (and `WSLENV=JUMELLE_TRACE/u` to
  trace the peer too) to print each phase with timings. A session that makes no progress
  for `idle-timeout` (120 s) is stopped with an explanation.
- **Many skipped "changed during the copy"**: a build or editor was writing at that
  moment; the next pass copies them.

## 🛠️ Development

See [CONTRIBUTING.md](CONTRIBUTING.md). In short:

```sh
cargo test --workspace                       # unit + in-process end-to-end tests
cargo clippy --workspace --all-targets -- -D warnings
cargo peer                                   # cross-compiled Linux peer
```

Design: [SPEC.md](SPEC.md) and the decisions in [docs/adr](docs/adr). Project layout:

```text
crates/jumelle/        library: scan, plan, transfer, protocol, peer, transports
crates/jumelle-path/   the one place where names and paths are parsed
crates/jumelle-cli/    the `jumelle` command
crates/jumelle-bench/  benchmark harness (Windows + WSL)
crates/twinsync-*/     prototypes of the full SPEC engine (state, simulation)
```

## 🤝 Get involved

- 🚀 **Try it:** follow the [quick start](#-quick-start); `jumelle doctor` tells you what is missing.
- 📚 **Learn how it works:** the [design spec](SPEC.md) and the [decision records](docs/adr).
- 🐛 **Report a problem:** [open an issue](https://github.com/TheotimeC/Jumelle/issues) with the output of `jumelle doctor`.
- 🔧 **Contribute:** read [CONTRIBUTING.md](CONTRIBUTING.md) and the rules in [AGENTS.md](AGENTS.md).
- ⭐ **Useful to you?** A star helps other WSL users find it.

## 📄 License

MIT, see [LICENSE](LICENSE).
