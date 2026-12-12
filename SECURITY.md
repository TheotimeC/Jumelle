# Security policy

Jumelle's Linux side may be a sandbox where untrusted code (for example an AI agent) writes
files. The Windows controller treats every name, content and message from that side as
hostile. A way around that is a vulnerability.

## Supported versions

| Version | Supported |
|---|---|
| 0.2.x | yes |
| < 0.2 | no |

## Reporting a vulnerability

Do not open a public issue. Report it privately through
[GitHub security advisories](https://github.com/TheotimeC/Jumelle/security/advisories/new).

Include the Jumelle version, Windows and WSL versions, and the steps or the tree that
reproduces the problem. You should get a first answer within 7 days.

## In scope

- A write, rename or delete outside the Windows or Linux root.
- Following a symlink, junction or reparse point.
- A Windows file overwritten or deleted without a kept copy.
- A name that NTFS or Windows tools mishandle getting through the path guard
  (`crates/jumelle-path`).
- A peer message that makes the controller panic, hang or exhaust memory.
- Anything from the tree being executed.

## Design

The rules are in [SPEC.md](SPEC.md) §3 (invariants) and §9 (security), and in
[AGENTS.md](AGENTS.md). Release archives come with SHA-256 checksums.
