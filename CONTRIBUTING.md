# Contributing

Thanks for helping! This file is the practical guide; [AGENTS.md](AGENTS.md) lists the
rules that keep Jumelle safe, and [SPEC.md](SPEC.md) is the design.

## Setup

- Rust stable (1.87 or newer): `rustup update`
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

Cross-compile the test binaries and run them inside WSL:

```powershell
cargo test -p jumelle --target x86_64-unknown-linux-musl --no-run
# then, for each printed test executable:
wsl --cd /tmp --exec /mnt/c/path/to/Jumelle/target/x86_64-unknown-linux-musl/debug/.../local-<hash>
```

### Real Windows ↔ WSL tests

```powershell
cargo peer
cargo run -p jumelle-cli -- install-peer --from target\x86_64-unknown-linux-musl\release\jumelle-peer
$env:JUMELLE_TEST_PEER = '/home/<you>/.local/bin/jumelle-peer'   # absolute path
cargo test --release -p jumelle --test wsl -- --ignored --test-threads=2
```

Add `--skip file_size_boundary --skip excessive_entry_count` for a quick run: those two
move 2 GiB each way and create 100 001 files.

## Benchmarks

```powershell
cargo build --release -p jumelle-bench
.\target\release\jumelle-bench.exe --peer /home/<you>/.local/bin/jumelle-peer --runs 3
```

Each run prints a canary (fixed CPU and I/O tasks). Compare two runs only when their
canaries are within 1.5× of each other, and use the median of at least three runs. Commit
results under `docs/measurements/` with the machine description.

## Pull requests

1. One concern per PR. Read the SPEC sections you touch.
2. Tests first where practical: a planner unit test, a `tests/local.rs` scenario, a
   hostile-name case for anything that parses names or paths.
3. `cargo fmt`, `clippy -D warnings` and `cargo test --workspace` pass.
4. The description says what changed, which invariants (SPEC §3) are affected, how it
   was tested, what could not be tested (for example NTFS behaviour from Linux), and
   benchmark numbers when performance is involved.
5. A design change gets an ADR in `docs/adr/` and a SPEC update in the same PR.

Changing the wire format requires bumping `wire::MAGIC`/`PROTOCOL` so mismatched peers are
detected.
