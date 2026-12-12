# Changelog

All notable changes. The format follows [Keep a Changelog](https://keepachangelog.com/);
versions follow [SemVer](https://semver.org/) for the CLI, `jumelle.toml` and `--json`.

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
  `workers` threads (at most 32) now open and read ahead of the stream, in a bounded
  window; the same run takes 78 s.

### Known limitations

- Edits and deletions are not propagated; a file changed on one side after it was synced
  is reported as a conflict. This needs the agreed state described in SPEC §4.
- Empty folders, permissions and timestamps are not replicated.
- The hash cache lives in memory: each `jumelle sync` re-hashes both trees. A no-op
  check of 100 000 files took 3 s to 66 s in our runs, depending on whether Defender had
  already scanned the files. `jumelle watch` keeps the cache between passes.

## [0.1.0]

- First library release: copy of files present on one side over `wsl.exe` stdio or
  authenticated loopback TCP; divergent files reported.
