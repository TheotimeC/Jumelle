# Protocol 2, parallel receive and atomic publication

## Context

Measurements of version 0.1 on the reference workstation (see
`docs/measurements/2026-12-12.md`): about 190 files/s for 4 KiB files in either direction,
i.e. 5 ms per file. Profiling showed:

- one `fsync` per file: 5.7–6.7 ms on WSL2 ext4, 2.5–3 ms on NTFS;
- a staging file plus hard link plus unlink per file (three namespace operations);
- one full listing of every parent directory per received file (quadratic in wide
  directories);
- sequential hashing, sequential writes, and a half-duplex data phase;
- the peer writing binary data through Rust's line-buffered `Stdout`;
- manifests sent as one message capped at 8 MiB, which fails before the 100 000-entry
  limit when paths are long.

## Decision

**Wire protocol 2.** The stream starts with the magic `JUMELLE2` (the last byte is the
version, so an outdated peer is reported as such). Then frames `kind | u32 len | payload`:
control messages (postcard), data chunks of up to 256 KiB, file ends (`Complete` or
`Failed(reason)`), and keepalives that readers skip. Long lists travel as several messages
of 2 048 items. A session can run many rounds; the controller closes the stream to end it.

**Full duplex.** Each side sends its outgoing files from one thread while another thread
receives. Over the TCP transport the data phase is half-duplex instead (files from the
peer first, then to the peer), because the WSL localhost relay deadlocks when both
directions carry bulk data at once (SPEC §6.3). The ordering is fixed, so both ends agree
without negotiation. Files up to 1 MiB are buffered and handed to a pool of writer threads; larger
files are streamed to disk by the receiving thread.

**Atomic, create-if-absent publication.**

- Linux: `O_TMPFILE` in the destination directory, then `linkat` through
  `/proc/self/fd` (or `AT_EMPTY_PATH`). The unnamed inode vanishes if the process dies.
  Falls back to a named `.jumelle-tmp-*` file where `O_TMPFILE` is unsupported.
- Windows: a `.jumelle-tmp-*` file created in the destination directory with no sharing
  and marked delete-on-close while it is written, then renamed by handle with
  `NtSetInformationFile(FileRenameInformation, RootDirectory = directory handle,
  ReplaceIfExists = FALSE)`. (`SetFileInformationByHandle(FileRenameInfo)` resolves a
  relative target against the process's current directory and rejects a root handle, so
  it cannot be used.)

Both refuse to replace an existing name, so an editor save that lands between the scan and
the publication survives. `.jumelle-tmp-*` names are protected: never scanned nor synced.

**Durability is an option.** `Durable` (default) flushes data before the name appears:
one `syncfs` per batch of up to 256 files / 64 MiB on Linux (a file of 64 MiB or more is
flushed on its own with `fdatasync`, which does not write back unrelated dirty data), one
flush per file on Windows (run in parallel by the writer pool). `Fast` skips flushes; an interrupted sync still never
leaves a partial file, but a power loss can.

**Caches.** Directory handles are resolved once per round and reused; on Windows the
spelling check lists each parent directory once per round. A `Session` keeps an in-memory
hash cache keyed by size, mtime, ctime/creation time and inode, with the racy-git rule
(entries modified within 2 s of being recorded are re-hashed).

## Consequences

- 4 KiB files: about 4 000 files/s to WSL and 750 files/s to Windows, durable (NTFS plus
  antivirus is the floor on Windows).
- The peer and the controller must come from the same release; a mismatch is reported
  with the two protocol numbers.
- `unsafe` appears in `publish.rs` (Windows) for two documented system calls.
- The staging directory next to each root is gone, so a root's parent no longer needs to
  be writable.

## Alternatives

- Keep a staging directory and hard links: one more namespace operation per file and a
  writable parent required.
- Rename over the destination: replaces an editor's save.
- Per-file `fsync` on Linux: 6 ms per file; 32 parallel `fsync`s still cost 0.37 ms per
  file, against about 0.1 ms with batched `syncfs`.
- Write directly to the final name: a crash leaves a truncated file visible.
