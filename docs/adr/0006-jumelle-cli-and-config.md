# The `jumelle` command and `jumelle.toml`

## Context

Jumelle 0.1 was only a Rust library (ADR 0003): using it meant writing a program, building
the peer inside WSL with a Rust toolchain, and creating both folders by hand. Most
developers who need a Windows ↔ WSL copy of a project want a command, a config file next
to the project, and a way to find out what is wrong when it does not work.

## Decision

Ship a `jumelle` binary (crate `jumelle-cli`) next to the library, with five commands:
`sync`, `watch`, `init`, `install-peer` and `doctor`.

- **Configuration.** `jumelle.toml` in the current directory, or `--config FILE`. Every
  key is optional and kebab-case; unknown keys are rejected so typos are reported.
  Command-line flags override the file; `--ignore` patterns add to the file's list.
  Relative paths in the file are relative to the file.
- **Peer installation.** Release archives contain the Linux peer, cross-compiled for musl
  (static). `install-peer` streams it into WSL through `wsl.exe` stdin, installs it
  atomically (`~/.local/bin/jumelle-peer` by default) and checks `--version`. No Rust
  toolchain is needed in WSL.
- **Defaults that just work.** An empty distribution means the WSL default distribution.
  `~/...` is accepted for the Linux folder and the peer. A missing root folder (either
  side) is created on first sync; `FolderPair` requires an absolute Windows root so that a
  relative path never creates folders in an unexpected place.
- **Stable outputs.** Exit codes: `0` converged, `1` conflicts or skipped paths, `2`
  error. `--json` prints one JSON object per pass (`converged`, counts, `copied`,
  `conflicts`, `skipped` with `side`, `reason`, `detail`). Human output may change between
  versions; the exit codes, the JSON keys and the `jumelle.toml` keys are the stable
  interface and change only with an ADR.
- **`watch`** keeps one session (one peer process, warm hash and directory caches) and runs
  a pass per interval; on error it reconnects with exponential backoff up to 60 s. It
  prints a report only when files moved or the list of problems changed.
- **`doctor`** checks, in order: WSL and the distribution (rejecting Docker Desktop's
  internal distribution), the peer and its protocol version, both folders (warning when the
  Linux folder is on a Windows drive), then a dry-run sync.

## Consequences

- Two binaries per release (`jumelle.exe`, `jumelle-peer`), built from one tag.
- The library stays usable on its own; the CLI uses only its public API.
- Creating missing roots means a typo in a path creates an empty folder and copies the
  other side into it. Nothing is deleted or overwritten, so the cost is disk space.

## Alternatives

- Library only: every user writes the same wrapper.
- Build the peer inside WSL with `cargo install`: needs a toolchain in every distribution.
- Per-user global config only: projects differ in folders and exclusions; a file next to
  the project is easier to share and to reason about.
- Refuse missing roots: one more manual step on every new pair, for no safety benefit
  since nothing is ever overwritten.
