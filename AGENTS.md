# AGENTS.md

Guidance for AI coding agents (and humans) working on this repository.

## What this project is

**Jumelle** keeps a directory tree in sync between Windows (NTFS) and Linux (ext4, usually
inside WSL2 or a container), fast and safely. A controller runs on Windows; a peer runs on
Linux; they talk over one bidirectional byte stream (e.g. the stdio of `wsl.exe`).

The Linux side may be a sandbox where an untrusted AI agent writes files. **Treat everything
coming from the Linux side (names, contents, metadata, peer messages) as hostile.**

Current state (0.3, unreleased: ADRs 0011 to 0013): the `jumelle` library and CLI
reconcile both sides against a persisted agreed state, so edits, deletions, renames and
folders propagate; replaced and deleted files go to `.jumelle/trash` or
`.jumelle/conflicts` in each root, and `jumelle restore` lists and restores them.
See the status at the top of SPEC.md. The stable interfaces today are the `jumelle` CLI
(exit codes, `--json`), `jumelle.toml` and the wire protocol version (ADR 0006).

Target product shape (decided, see SPEC §17.1):
- **CLI only.** All crates are internal (`publish = false`); there is no Rust library API to
  keep stable. The stable interfaces are the CLI, `jumelle.toml`, `status.json` and
  `events.jsonl`: changing any of them needs an ADR.
- The controller runs **in the foreground** (`jumelle run`) **or as a per-user daemon**
  (`jumelle daemon start`); both use the same engine. One owner per session, enforced by a
  lock file.
- Conflicts default to **alpha (Windows) wins, loser kept**; per-path rules, `beta-wins` and
  `freeze` are opt-in.
- Exclusions use **gitignore** syntax (`.jumelleignore` + config), via a proven matcher.

The full specification is in [`docs/SPEC.md`](docs/SPEC.md). Read sections 3 (invariants),
5 (architecture) and 9 (security) before changing code. Design decisions are recorded as ADRs
in `docs/adr/`.

## Repository layout

```
crates/jumelle/             library: scan, plan, transfer, publish, protocol, peer, transports
crates/jumelle-path/        the one place where names and paths are parsed and checked
crates/jumelle-cli/         the `jumelle` binary (up/down, sync, run/watch, daemon, session, status, isolate...)
crates/jumelle-bench/       benchmark harness (Windows + WSL, records a canary)
crates/jumelle-core/       prototype: pure reconcile/planner logic for the agreed state
crates/jumelle-proto/      prototype: framing, codec, flow control
crates/jumelle-fs/         prototype: FileSystem trait + mem implementation
crates/jumelle-sim/        prototype: deterministic simulation harness with fault injection
fuzz/                       cargo-fuzz targets
docs/                       adr/, measurements/
SPEC.md                     the design
```

## Build, test, run

```sh
cargo build --workspace
cargo test --workspace                       # unit tests + in-process end-to-end (tests/local.rs)
cargo peer                                   # Linux peer, cross-compiled (alias in .cargo/config.toml)
# real Windows <-> WSL suite: see CONTRIBUTING.md (JUMELLE_TEST_PEER, --ignored)
cargo test -p jumelle-sim                   # simulation, fixed seed set
JUMELLE_SIM_SEEDS=100000 cargo test -p jumelle-sim --release -- --ignored   # long run
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo +nightly fuzz run proto_decode         # fuzzing (needs cargo-fuzz)

# release builds
cargo build -p jumelle-cli --release --target x86_64-pc-windows-msvc
cargo build -p jumelle --bin jumelle-peer --release --target x86_64-unknown-linux-musl
```

Contract tests for NTFS only run on Windows; for ext4 only on Linux. CI runs both.

## Non-negotiable rules

### Invariants

Never merge a change that can break an invariant of SPEC §3 (no loss, convergence,
idempotence, confinement, visibility, bounded deletion, tree identity, crash safety). If a
change touches reconcile, planner, apply or state, it must come with simulation coverage.

### Core purity

- No `std::fs`, `std::net`, `std::time::SystemTime/Instant`, threads, or randomness in
  `jumelle-core` and `jumelle-proto`. Time and randomness are passed in.
- All decisions happen in the core. Executors (fs, engine) execute commands and report
  results; they contain no business rules.

### Safety

- **Never compare an mtime from one side with an mtime from the other side.** Each side is
  compared only with its own recorded metadata.
- **Never follow symlinks or reparse points.** Open directories one component at a time
  through `jumelle::tree::Tree` (cap-std handles, no-follow, reparse points rejected, Windows
  spelling checked). Every write goes through `Tree::dir` and `publish::Incoming`.
- **Never build a full path from untrusted input and open it directly.**
- **Never destroy a version**: an overwritten or deleted file goes to the conflicts store or
  trash first. Deletions must pass the mass-deletion guard.
- **Never execute anything derived from tree content** (no shell, no git, no hooks) in the peer.
- Paths are parsed in exactly one place (`jumelle-path`). Do not add ad-hoc string
  checks elsewhere.
- No `panic!`, `unwrap()` or `expect()` on data that comes from the peer, the disk or the
  network. Return typed errors.
- `unsafe` only in platform modules (`jumelle::publish`, `jumelle::events::windows`,
  `jumelle::scan::ntfs`, `jumelle::store`, `jumelle::status::alive`,
  `jumelle::ipc::windows`, `jumelle::limits::os` (thread CPU time and thread priority for
  `[limits]`, ADR 0023), the `jumelle-sparse-lab` experiment's `fsx`; `jumelle-fs` and
  `jumelle-transport` in the prototypes), each block with a `// SAFETY:` comment
  explaining the invariant.

### Performance

- No per-file round trip between controller and peer on any hot path; pipeline requests.
- On Windows, minimise filesystem operations per file; when changing the apply path, report
  operations per file (from the instrumented FileSystem) before and after.
- Never spawn a process per operation (spawning `wsl.exe` costs ~200 ms).
- Read and write a transport stream concurrently; writing a full request before reading the
  reply deadlocks on large replies.
- Performance claims need numbers from `jumelle-bench` with the canary recorded. One run is
  not a measurement.

## How to work on a task

1. Read the relevant SPEC sections and ADRs. If the task conflicts with the spec, stop and
   say so instead of improvising.
2. Write or update tests first where practical: unit or property tests in the core, a
   simulation scenario for behaviour, a contract test for a filesystem behaviour, a hostile
   corpus entry for anything touching names or paths.
3. Keep changes small and focused; one concern per pull request.
4. Run `fmt`, `clippy -D warnings`, the tests for your OS and the fixed-seed simulation.
5. In the PR description: what changed, which invariants are affected, how it was tested,
   what could not be tested (e.g. NTFS behaviour from a Linux machine), and benchmark numbers
   if performance is involved.
6. A design decision that changes the spec goes in a new ADR (`docs/adr/NNNN-title.md`:
   context, decision, consequences, alternatives) and updates SPEC.md in the same PR.

## Simulation tips

- Every failing simulation prints its seed. Reproduce with
  `JUMELLE_SIM_SEED=<seed> cargo test -p jumelle-sim reproduce -- --nocapture`.
- Minimise the failing trace, then add it to `crates/jumelle-sim/regressions/`.
- When you add a new I/O operation to the FileSystem trait, add its fault points to the
  simulated implementation in the same change.

## Glossary

| Term | Meaning |
|---|---|
| alpha | Windows endpoint, trusted, runs the controller |
| beta | Linux endpoint, untrusted tree, runs the peer |
| agreed state | last version both sides were known to hold, per path |
| cycle | scan or hints → reconcile → plan → apply → record |
| lot | bounded group of actions applied together |
| tree identity | random id proving a root is the one the state describes |
| path guard | Windows-side check of every path component before any write |
| racy rule | re-hash entries whose mtime is not older than their cache record |
| canary | fixed CPU and I/O tasks recorded with every benchmark run |

## Things that look like good ideas but are not

- Trusting size + mtime alone to skip a file (racy writes, clock drift in WSL2).
- Using `\\wsl.localhost` or `\\wsl$` from Windows (often disabled by policy, and slow).
- Using `std::fs::rename` or `std::fs::write` on the Windows side without the path guard.
- A Windows `FileSystemWatcher` (or any change notification) as the source of truth: it is a
  hint; correctness comes from scans compared with the agreed state.
- Compressing on a local transport by default: the bottleneck is NTFS, not the stream.
- Treating an empty Linux root as "the user deleted everything": check tree identity first.
- A "newest wins" conflict policy: it compares mtimes across sides, which is forbidden.
- Writing a gitignore matcher by hand: use a proven implementation; the edge cases
  (negation, anchoring, `**`, directory-only patterns) are where bugs hide.
- Putting logic in the daemon: it only hosts sessions and the named-pipe IPC; the engine is
  the same as in `jumelle run`.
