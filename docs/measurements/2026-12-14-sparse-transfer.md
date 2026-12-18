# Sparse-file transfer experiment, 2026-12-14

Question: for developer fixtures (VM and disk images, preallocated databases, `truncate -s`
files, test blobs) that are mostly holes, is it worth teaching Jumelle to move holes as holes
between NTFS and ext4, and what would it cost?

**Status: experiment only.** Nothing in `jumelle`, `jumelle-peer`, the CLI or the wire format
changed. The lab is the new crate `crates/jumelle-sparse-lab` with its own stdio protocol, its
own peer mode and its own temp roots. No decision is taken here; the last section lists what
adopting it would require.

## Machine and caveats

- Laptop, Intel Core i7-1355U, 16 GiB RAM, Windows 11 Home 10.0.26300, Defender real-time
  protection **on**, volume NTFS with 4 KiB clusters.
- WSL 2.6.3, kernel 6.6.87.2, Ubuntu on ext4. The peer root is `/var/tmp`: `/tmp` in this
  distro is tmpfs, which would not be the filesystem under test. The peer reports its
  filesystem and the controller prints it (`ext4`).
- **The machine was loaded**: Docker Desktop, browsers, other agent sessions; free RAM between
  0.6 and 1.5 GiB. The lab's own CPU canary (BLAKE3 of 256 MiB in memory) read 199 to 710 ms
  during the runs; `jumelle-bench` read 90 to 100 ms on 2026-12-12 with the same task. The lab's
  I/O canary is not the same task as `jumelle-bench`'s, so only the CPU canary compares. Under
  the 1.5x rule of SPEC §13.2 these runs would be discarded for absolute timings. They are kept
  because the byte counts, allocated sizes and verification results do not depend on load, and
  the time ratios are consistent across the first trial run and the two measured runs. Treat
  every wall time as "about", and re-run on a quiet machine before quoting one.
- Caches are warm (fixtures were just written), so device speed is not measured.
- Windows to WSL means the controller on NTFS sends and the peer on ext4 receives; "WSL to
  Windows" is the reverse. Both use the ordinary `wsl.exe --exec` stdin/stdout pipes.

## Method

`sparse-lab run` (see `crates/jumelle-sparse-lab/src/main.rs` for the options) starts a peer,
then for each of 3 runs: builds each fixture on both sides from `(kind, length, seed)` with the
seed changed per run (different bytes every run, because Defender scans written content), checks
that both sides built the same bytes, then transfers each fixture in both directions in three
variants, rotating the variant order between runs. Each destination is removed before each
transfer.

Fixtures (all data is BLAKE3-XOF output, so incompressible and distinct per run):

| Fixture | Logical size | Data | Shape |
|---|---:|---:|---|
| `dense` | 128 MiB | 128 MiB | fully written |
| `sparse` | 512 MiB | 64 MiB | disk-image-like: 1 MiB of data at the start of each 8 MiB |
| `allhole` | 1 GiB | 0 | `truncate -s 1G` |
| `islands` | 256 MiB | 16 MiB | 4 KiB of data at the start of each 64 KiB (4 096 extents) |

Variants (same stream layout, so they are comparable byte for byte):

- `dense`: what Jumelle does today. Every logical byte is streamed and written.
- `zeroskip`: same stream; the receiver turns all-zero 256 KiB frames into holes. No negotiation.
- `sparse`: negotiated. The sender sends the extent list (`SEEK_DATA`/`SEEK_HOLE` on ext4,
  `FSCTL_QUERY_ALLOCATED_RANGES` on NTFS) and only the bytes of the data extents; the receiver
  validates the extents, sets the file sparse (`FSCTL_SET_SPARSE` on NTFS), sets its length and
  writes the extents.

In every variant the hash is BLAKE3 of the **logical** content (holes hashed as zeros), computed
by the sender while sending and by the receiver while writing, compared at the end. That equals
the hash a dense copy has, so it stays compatible with the hash cache and with the agreed state.

Measured per transfer: wall time from issuing the command until the receiver has verified,
flushed (durable) and published the file, so it **includes** reading, extent queries, both
logical hash passes and the flush; bytes written to and read from the pipe by the controller
(frame headers included); bytes the destination file allocates; time inside BLAKE3 on each
side. Outside the timed section, each source fixture is read sequentially once per run.
After each transfer the destination is read sequentially and checked against the source
hash and length. These reads are independent of extent discovery. Everything ran in
two modes: durable (`sync_all` before publishing, as Jumelle's default) and fast (no flush).

Reproduce (PowerShell; Git Bash rewrites `/home/...` arguments):

```powershell
cargo build --release -p jumelle-sparse-lab
cargo build --release -p jumelle-sparse-lab --target x86_64-unknown-linux-musl   # the peer
# copy target\x86_64-unknown-linux-musl\release\sparse-lab into the distro, then:
.\target\release\sparse-lab.exe run --peer /home/<you>/.cache/jumelle-dev/sparse-lab/sparse-lab `
    --distro Ubuntu --peer-temp /var/tmp --runs 3 --durability durable --out out.md --csv out.csv
.\target\release\sparse-lab.exe granularity            # allocation unit probe, either OS
.\target\release\sparse-lab.exe run --local --runs 1   # no WSL: peer as a local child process
cargo test --release -p jumelle-sparse-lab             # 8 tests, also run inside WSL on ext4
```

Raw data: [raw-sparse-lab-durable.md](raw-sparse-lab-durable.md) /
[.csv](raw-sparse-lab-durable.csv), [raw-sparse-lab-fast.md](raw-sparse-lab-fast.md) /
[.csv](raw-sparse-lab-fast.csv), [raw-sparse-lab-granularity.txt](raw-sparse-lab-granularity.txt).
All 144 measured transfers verified (hash and length equal on both sides).

## Results

Durable mode, median of 3 runs. Wall times in seconds, with the stream size and the allocated
size at the destination. "zs" is `zeroskip`.

| Fixture, direction | Wall: dense / zs / sparse | Stream (MiB): dense / zs / sparse | Allocated at dest (MiB): dense / zs / sparse |
|---|---|---|---|
| dense, Windows to WSL | 1.14 / 0.91 / 0.97 | 128 / 128 / 128 | 128 / 128 / 128 |
| dense, WSL to Windows | 1.46 / 1.27 / 1.18 | 128 / 128 / 128 | 128 / 128 / 128 |
| sparse, Windows to WSL | 2.74 / 2.31 / **1.43** | 512 / 512 / **64** | 512 / **64** / **64** |
| sparse, WSL to Windows | 3.71 / 3.76 / **1.20** | 512 / 512 / **64** | 512 / **64** / **64** |
| allhole, Windows to WSL | 5.16 / 4.46 / **1.93** | 1024 / 1024 / **0.0002** | 1024 / **0** / **0** |
| allhole, WSL to Windows | 7.14 / 6.45 / **2.75** | 1024 / 1024 / **0.0001** | 1024 / **0** / **0** |
| islands, Windows to WSL | 2.36 / 2.06 / 1.90 | 256 / 256 / 256 | 256 / 256 / 256 |
| islands, WSL to Windows | 1.88 / 2.18 / **1.34** | 256 / 256 / **16.1** | 256 / 256 / 256 |

The same table in fast mode (no flush) has the same stream and allocation figures and
similar ratios (allhole 4.9 / 4.1 / 1.6 s and 6.0 / 6.7 / 1.5 s; sparse 3.1 / 2.5 / 1.3 s and
3.5 / 3.8 / 1.1 s). Individual runs vary by up to 3x on this machine (one dense run took 10.8 s
against a median of 3.7 s), so differences under about 30 % between variants, such as the
`dense` fixture rows, are noise.

What the numbers say:

1. **Stream bytes are exact and load-independent.** `sparse` sends the data extents plus a
   few hundred bytes of framing: 512 to 64 MiB, 1 GiB to 199 B (Windows to WSL) and 133 B
   (WSL to Windows). `zeroskip` never reduces stream bytes.
2. **Allocation: both `zeroskip` and `sparse` keep holes as holes** when the data aligns with
   the destination's allocation unit (sparse fixture: 64 MiB allocated for 64 MiB of data, on
   both filesystems; all-hole: 0 bytes). Dense stays dense: a destination written the
   way Jumelle writes today allocates the full logical size even when the source was empty.
3. **Time: 1.9 to 3.1x faster for the sparse fixture, 2.6 to 2.7x for all-hole**, but it
   stops at the cost of **hashing the zeros**. For `allhole` the hash passes alone took 1.9 s
   (Windows to WSL: 1.57 s sending on NTFS, 0.35 s receiving on ext4) and 2.7 s (WSL to
   Windows: 0.35 s sending, 2.28 s receiving on NTFS) per 1 GiB, and the wall time is about
   their sum: the receiver hashes after the end-of-file frame because nothing arrives before it.
   Logical hashing runs at about 0.4 to 3 GB/s on this loaded machine (the NTFS side was 4 to 6.5
   times slower than the ext4 side, with the same binary source and `pure` BLAKE3), so a
   sparse transfer is bounded below by the slowest side's BLAKE3 over the **logical** size.
4. **`zeroskip` is a half measure.** It gets the allocation saving without a protocol change,
   but it streams and scans every byte (the receiver's zero check cost 0.25 to 1.0 s per
   0.5 to 1 GiB) and only sped up Windows to WSL (about 15 %); WSL to Windows it was equal to
   `dense` (within noise). It also only turns whole 256 KiB frames into holes.
5. **Dense files pay nothing visible.** One extent, one extent query (0 to 88 ms on NTFS in
   individual runs, 0 on ext4) and one re-query; the `dense` fixture rows are within noise.
6. **Allocation granularity decides small islands** (`granularity` probe, flushed,
   16 islands of 4 KiB; [raw](raw-sparse-lab-granularity.txt)):

   | Spacing | NTFS allocated per island | NTFS extents reported | ext4 allocated per island |
   |---:|---:|---:|---:|
   | 8 KiB | 8 KiB | 1 | 4.25 KiB |
   | 16 KiB | 16 KiB | 1 | 4.25 KiB |
   | 32 KiB | 32 KiB | 1 | 4.25 KiB |
   | 64 KiB | 64 KiB | 1 | 4.25 KiB |
   | 128 KiB and more | 64 KiB | one per island | 4.25 KiB |

   NTFS allocates sparse files in **64 KiB units** (a 4 KiB write costs 64 KiB) and reports
   those units as data; ext4 allocates 4 KiB blocks (the extra 0.25 KiB per island is
   file-level overhead). Consequences seen in the `islands` rows: an NTFS source sends
   all 256 MiB (no stream saving), and an NTFS destination allocates 256 MiB even when the
   stream carried only 16 MiB. Only ext4 to NTFS saved stream bytes (16x) and time.
   The NTFS extent query on this volume exposed gaps only once the fixture left whole allocation units empty.
7. **Measurement artifact to know about:** in fast mode the NTFS destination reported
   0 to 5 MiB allocated for 16 to 64 MiB of freshly written sparse data (`sparse`/`zeroskip`
   WSL to Windows). The durable runs, which flush before measuring, show the true values
   above. Most likely NTFS allocates cached writes lazily; this was not investigated further.
   Allocated sizes in this document therefore come from durable runs.

## Practical adoption costs

What it would take to put this into Jumelle, from what the lab needed. None of this was done.

**Negotiated framing.** The lab's HELLO (peer announces a feature bitmask, controller answers
with the intersection; tested with a peer that refuses and a volume that fails the probe)
shows the shape. In production the peer sends only the protocol magic today, and
`RoundConfig` carries the controller's per-round choices. So: the peer must announce a
capability (a wire change: bump `wire::MAGIC`/`PROTOCOL`, which CONTRIBUTING requires,
and write an ADR plus the SPEC §10 update that already describes `Hello { capabilities }`);
the controller then asks for sparse in `RoundConfig`; both ends fall back to today's dense
frames otherwise. Each file would add a begin message (mode, length, extent count), `EXTENTS`
frames (4 096 extents of 16 bytes per frame) and keep `DATA`/`END` as they are. A mismatched
old peer already fails cleanly on the magic.

**Size and resource bounds** (enforced by the lab receiver, with hostile-stream tests):
- Logical length per file: capped (16 GiB in the lab). A sparse file costs a peer one small
  message but costs the receiver CPU: 1 GiB of hole is about 1 to 2.5 s of hashing here, so
  holes must be charged to the lot's byte budget, not to the stream bytes, or one 133-byte
  message can pin a core for minutes. `max_file_size` in `RoundConfig` already exists; it
  has to apply to the logical size.
- Extents per file: capped (65 536 = 1 MiB of memory). More extents than that, or a source
  whose query fails, must fall back to dense for that file (the lab sender errors out instead).
- Extents must be ascending, disjoint, non-empty, inside the file, with no overflow; data
  frames must match the announced extent bytes exactly; a wrong hash, early end or extra data
  is refused and nothing is published (tested: 13 hostile cases).
- Volumes that do not support sparse files (exFAT/FAT, some network and removable volumes)
  would **zero-fill** on `set_len`, which turns a hostile hole into a disk-fill. The lab
  probes before offering the feature: `GetVolumeInformationByHandle` flags on Windows and a
  4 MiB probe file (allocation must stay under half) on both sides.
- Keep wire savings and destination allocation separate. For small ext4 holes sent to NTFS, the islands fixture saved wire bytes even when destination allocation stayed dense.

**Durability.** Staging, flush, then publish stays the order; a sparse file needs nothing
extra. `sync_all` on a sparse NTFS file cost 3 to 16 ms for all-hole and 56 to 162 ms for the
sparse fixture, no worse than dense. The staging file already has its final length from the
start (`set_len`), which is harmless because it is not visible under its final name until
the flush. Linux batching with `syncfs` and the Windows delete-on-close temp file keep working
unchanged. The lab does not fsync the directory entry or test power loss.

**Sender consistency.** Hole logic reads less than the file, so a file that changes during the
pass could be reported consistent. The lab re-checks length and re-queries the extents after
the pass and fails the file if either changed. Production would also have to keep its racy rule
and the scan version check; the hash is of the logical content, so the persistent hash cache
(ADR 0009) needs no change.

**Operations per file on Windows (AGENTS performance rule).** Not measured here. For a file
that goes the sparse way the receiver adds `FSCTL_SET_SPARSE`, `SetEndOfFile` and a seek per
extent; the sender adds two `FSCTL_QUERY_ALLOCATED_RANGES`. Small files must not pay this:
the sparse path should apply only to files above a size threshold and only when the scan
already shows allocated size well below logical size (one more call per large file at scan).
A before-and-after count from the instrumented FileSystem is needed before any change to the
apply path.

**Semantics.** Sparseness would be an optimisation, not state: equal logical content means
equal files, so a dense copy on one side and a sparse copy on the other are not a divergence
and nothing is rewritten to change allocation. The sparse attribute is not synced as metadata.
No invariant of SPEC §3 is affected by the lab (it never overwrites: it publishes create-if-
absent into its own roots). For production, I1 and I4 are unchanged if the existing
`Tree`/`Incoming` path guard keeps doing all writes; the lab itself opens everything
through `cap-std` handles and validates names with `jumelle-path`.

**Things this could improve first** (measured need, not built):
- Overlap the receiver's hashing of holes with the sender's: the receiver knows the extents
  before any data, so it could hash leading and trailing zeros while the sender hashes. For
  all-hole files that would cut the wall time toward the slower side alone instead of the sum.
- Multi-threaded BLAKE3 for large logical sizes (the `rayon` feature of `blake3`).
  Neither was tried.

**Not tested:** ReFS and Dev Drive, NTFS-compressed files, files over 16 GiB, more than 65 536
extents, `\\wsl$` and `/mnt/c` (forbidden by AGENTS), power loss, the TCP transport, ARM, a
second Linux filesystem (btrfs and xfs also have `SEEK_DATA`, only tmpfs and ext4 were run),
and any quiet-machine absolute timing.

## Verification

- `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings` (lab,
  Windows and musl targets) and `cargo test --workspace --release` pass; the production
  crates are untouched (`git diff` shows only `Cargo.lock` gaining the lab).
- The lab's 8 tests pass on NTFS (Windows) and ext4 (WSL, `/var/tmp`).
- 144 of 144 measured transfers verified with an independent re-read.
- A separate Windows–Ubuntu smoke run verified all 12 durable transfers of dense,
  sparse and all-hole fixtures across both directions. The 16 MiB sparse fixture
  carried about 2 MiB each way. The 16 MiB all-hole fixture carried 199 bytes to WSL
  and 133 bytes to Windows, with zero allocated data bytes at each destination. This
  was a debug build under load and supplies a correctness check only.
