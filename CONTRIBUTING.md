# Contributing

Thanks for helping! This file is the practical guide; [AGENTS.md](AGENTS.md) lists the
rules that keep Jumelle safe, and [SPEC.md](SPEC.md) is the design.

## Setup

- Rust stable: `rustup update`. The minimum supported version (MSRV) is **1.88**
  (`rust-version` in `Cargo.toml`, required by `ignore` 0.4.30); CI checks it in the
  `msrv` job. To check locally:
  `rustup toolchain install 1.88 --profile minimal` then
  `cargo +1.88 check --locked --workspace --all-targets`. When you raise it, update
  `Cargo.toml`, the `msrv` job in `.github/workflows/ci.yml`, the README badge and the
  CHANGELOG together. Clippy follows the MSRV (it suggests let-chains and `as_chunks`
  from 1.88 on).
- For the Linux peer: `rustup target add x86_64-unknown-linux-musl` (no C toolchain
  needed: `rust-lld` links it, see `.cargo/config.toml`)
- For the real Windows ↔ WSL tests: Windows with WSL 2 and a distribution (Ubuntu by
  default) whose home is on ext4, plus `python3` in it

## Everyday commands

```sh
cargo build --workspace
cargo test --workspace            # unit tests + in-process end-to-end suite, any OS
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
cargo peer                        # Linux peer: target/x86_64-unknown-linux-musl/release/jumelle-peer
```

`crates/jumelle/tests/local.rs` runs the controller and the peer in one process over OS
pipes. It needs no WSL and runs on NTFS (Windows) and ext4 (Linux) in CI: put new
behaviour tests there first.

### Linux tests from a Windows machine

Cross-compile the test binaries and run them inside WSL, from an ext4 folder (not
`/tmp`, which is often a tmpfs, and not `/mnt/c`):

```powershell
cargo test --workspace --target x86_64-unknown-linux-musl --no-run
# copy each printed executable to e.g. /var/tmp/jt in WSL, then run it there:
wsl -d Ubuntu --cd /var/tmp/jt -- env TMPDIR=/var/tmp/jt/tmp ./local-<hash>
```

The `jumelle-sparse-lab` tests also need `SPARSE_LAB_EXE` set to the cross-compiled
`sparse-lab` binary. From Git Bash, set `MSYS_NO_PATHCONV=1` so Linux paths are not
rewritten.

### Simulation

`crates/jumelle/src/reconcile_sim.rs` runs the reconcile and apply logic against a model
of both sides (moves, case changes, excluded entries, faults) and checks the invariants
after every round. A fixed seed set runs with `cargo test`; for a long run:

```sh
JUMELLE_RECONCILE_SEEDS=2000 cargo test --release -p jumelle --lib reconcile_sim_long -- --ignored
```

A failing seed is printed; replay it with `JUMELLE_RECONCILE_SEED=<seed>`. Any change to
`reconcile`, `settle`, `apply` or `state` needs coverage there.

### Fuzzing

Targets live in `fuzz/` (cargo-fuzz, nightly): `proto_decode`, `path_parse`, and through
the `fuzzing` feature of `jumelle`, `peer_round` (a full or scoped round as the
controller decodes it), `peer_restore`, `peer_idle`, `saved_files` (state and hash
cache decoders), `journal_decode` (the journal of the agreed state, replayed and
recovered), `decisions_decode` (held deletions and frozen conflicts), `ipc_decode`
(the daemon's named-pipe frames, as the server and the client decode them) and
`sddl_decode` (the owner and label read from the security descriptor of whatever holds the
daemon's pipe name).

```sh
cargo +nightly fuzz run peer_round                 # needs `cargo install cargo-fuzz`
cargo check --locked --manifest-path fuzz/Cargo.toml --bins # builds the targets on stable
cargo test -p jumelle --features fuzzing --lib fuzzing   # sanity run of the entry points
```

cargo-fuzz needs Linux (or macOS) and a C++ compiler for libFuzzer. From Windows, run it in
WSL on a copy of the repository in the ext4 home (not `/mnt/c`, which is much slower):

```sh
sudo apt-get install build-essential
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- --default-toolchain nightly
cargo install cargo-fuzz --locked
cargo fuzz run -O peer_round fuzz/corpus/peer_round fuzz/seeds/peer_round -- -max_total_time=600
```

`-O` builds like a release. Add `-a` from time to time for debug assertions and overflow
checks (an arithmetic overflow on hostile input is then reported), at about a thirteenth of
the speed on the `peer_*` targets. The first folder is the working corpus (ignored by
git); `fuzz/seeds/<target>` holds small,
hand-made samples (regenerate them with `JUMELLE_FUZZ_SEEDS=<absolute path>/fuzz/seeds
cargo test -p jumelle --features fuzzing --lib write_seeds -- --ignored`). Every target
also runs for 5 minutes each night in `.github/workflows/fuzz.yml`, which uploads any
failing input as an artifact. Replay one with `cargo fuzz run <target> <file>` and
minimise it with `cargo fuzz tmin <target> <file>`, then add it as a unit test in the crate
that owns the decoder, next to the existing `fuzzing` tests. Do not commit a large
generated corpus.

### Dependency audit

```sh
cargo install cargo-deny --locked
cargo deny check     # advisories, licences, bans, sources: see deny.toml
```

CI runs it on every change and daily (`.github/workflows/audit.yml`). An exception
(`ignore`, `skip`, a licence `exceptions` entry) needs a `reason`.

### Real Windows ↔ WSL tests

Run them from **PowerShell** on Windows (not from inside WSL, and not from Git Bash,
which rewrites `/home/...` paths). CI runs the light cases nightly and on demand on a
hosted `windows-2025` runner with WSL 2 (`.github/workflows/wsl.yml`); it is not a pull
request check.

```powershell
cargo peer
cargo run -p jumelle-cli -- install-peer --from target\x86_64-unknown-linux-musl\release\jumelle-peer
$env:JUMELLE_TEST_PEER = '/home/<you>/.local/bin/jumelle-peer'   # absolute Linux path
$env:JUMELLE_TEST_DISTRO = 'Ubuntu'   # distribution to use; default Ubuntu (not docker-desktop)
cargo test --release -p jumelle --test wsl -- --ignored --test-threads=2
cargo test -p jumelle-cli --test up -- --ignored   # `jumelle up` to `jumelle down`
```

Pass the same distribution to `install-peer` (`--distro`) as to `JUMELLE_TEST_DISTRO`.

`watch` has its own real-WSL test (`watch_follows_changes_through_real_wsl_both_ways`) in the
same suite. The targeted-round simulation (`watch_sim.rs`) runs 6 seeds by default; use
`JUMELLE_SIM_SEEDS=200 cargo test -p jumelle --lib sim::` for more, or
`JUMELLE_SIM_SEED=<seed>` to replay one.

Add `--skip file_size_boundary --skip excessive_entry_count` for a quick run: those two
move 2 GiB each way and create 100 001 files.

## Benchmarks

```powershell
cargo build --release -p jumelle-bench
.\target\release\jumelle-bench.exe --peer /home/<you>/.local/bin/jumelle-peer --runs 3
.\target\release\jumelle-bench.exe --peer ... --state --scenario rename_on_wsl,delete_on_wsl
```

`--state` measures with the agreed state saved between syncs, like the CLI; the
`rename_*` and `delete_*` scenarios always use it.

Each run prints a canary (fixed CPU and I/O tasks). Compare two runs only when their
canaries are within 1.5× of each other, and use the median of at least three runs. Commit
results under `docs/measurements/` with the machine description.

`jumelle-latency` measures the time from a write to its copy under a running `watch`, in
both directions (about a minute; `--jumelle` picks the build to compare):

```powershell
.\target\release\jumelle-latency.exe --peer /home/<you>/.local/bin/jumelle-peer --files 1000
```

Stress tests and the comparison with tar, robocopy, rsync and cp (Windows only; slow: the
full set takes about an hour and needs ~10 GiB free on both sides):

```powershell
.\target\release\jumelle-stress.exe --peer /home/<you>/.local/bin/jumelle-peer all
.\target\release\jumelle-stress.exe --peer ... --scale 10000,50000 --runs 1 scale compare
```

Suites: `scale`, `wide`, `deep`, `huge`, `churn`, `hostile`, `compare`. Results go to
stdout, or to a Markdown file with `--out`.

## Pull requests

1. One concern per PR. Read the SPEC sections you touch.
2. Tests first where practical: a planner unit test, a `tests/local.rs` scenario, a
   hostile-name case for anything that parses names or paths.
3. `cargo fmt`, `clippy -D warnings` and `cargo test --workspace` pass.
4. The description says what changed, which invariants (SPEC §3) are affected, how it
   was tested, what could not be tested (for example NTFS behaviour from Linux), and
   benchmark numbers when performance is involved.
5. A design change gets an ADR in `docs/adr/` and a SPEC update in the same PR.

Changing the wire format requires bumping `wire::MAGIC`/`PROTOCOL` (currently
`JUMELLE4`, protocol 4) so mismatched peers are detected, and a CHANGELOG line telling
users to run `jumelle install-peer`.

## Releasing

The shipped crates (`jumelle`, `jumelle-cli`, `jumelle-path`) share one version,
`[workspace.package] version` in the root `Cargo.toml`; every crate is `publish = false`.
Versions follow SemVer for the CLI (exit codes, `--json`), `jumelle.toml`, `status.json`
and `events.jsonl`: a breaking change to one of them bumps the minor version while we are
below 1.0, and gets an "Upgrading from" section in the CHANGELOG.

1. Set the version, then `cargo update -w` and
   `cargo update -p jumelle -p jumelle-path --manifest-path fuzz/Cargo.toml`, so both
   lock files follow (CI builds with `--locked`).
2. Move the CHANGELOG's `[Unreleased]` entries under the new version and date; update the
   README badge and `SECURITY.md`'s supported versions.
3. Tag `vX.Y.Z` on `main` and push the tag. `.github/workflows/release.yml` refuses a tag
   that differs from `jumelle-cli`'s or `jumelle`'s version, runs the tests and publishes
   `jumelle.exe`, the Linux peers and `SHA256SUMS`.
