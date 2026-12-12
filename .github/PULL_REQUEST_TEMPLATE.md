## What changed

<!-- One concern per pull request. -->

## Invariants

<!-- Which invariants of SPEC §3 this touches (no loss, convergence, idempotence,
confinement, visibility, bounded deletion, tree identity, crash safety), or "none".
A change to reconcile, planner, apply or state comes with simulation coverage. -->

## How it was tested

- [ ] `cargo fmt --all --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace`
- [ ] `cargo test -p twinsync-sim` (if the prototypes are touched)
- [ ] Real Windows ↔ WSL suite (see CONTRIBUTING.md)

## Not tested

<!-- For example NTFS behaviour from a Linux machine. -->

## Performance

<!-- If performance is involved: jumelle-bench numbers with the canary, before and after. -->

## Interfaces

- [ ] No change to the CLI, `jumelle.toml`, `--json` or the wire protocol, or an ADR is included
- [ ] CHANGELOG.md updated if users see the change
