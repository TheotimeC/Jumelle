# Windows hot paths, 2026-12-14 (after 0.2.0)

What limits a sync on Windows once the 0.2 data path is in place, what was changed, and
what was tried and dropped. Same laptop as [2026-12-12.md](2026-12-12.md) (i7-1355U,
NVMe, Windows 11, Defender real-time protection and tamper protection on, WSL 2 on ext4).
During these runs the machine was under memory pressure (about 600 MB free, WSL VM shared
with Docker Desktop), so absolute times vary from run to run; every comparison below
alternates the variants in the same session and gives the range over the runs. The
jumelle-bench canaries stayed at about 86 ms (CPU) and 310–390 ms (I/O).

## Test data matters

Random-letter or repeated-byte files are misleading with Defender: it classifies them
quickly and skips work it does on real files. The main workload here is a **real source
tree**: 10 048 files, 132 MiB, many folders (copied from a Rust and TypeScript checkout).

## Where the time goes

| Path | Floor found | Evidence |
|---|---|---|
| WSL → Windows, small files | Defender scanning each new file on close, and NTFS serializing creations within one folder | `MsMpEng` uses 4–8 of 12 cores during a copy; `tar` into a Windows folder takes 13–21 s for the same tree |
| Windows → WSL, first read | Defender scanning each file on its first open | reading the freshly written tree once, single-threaded: 181 s; a second read: 0.7 s |
| Windows → WSL, large files | the `wsl.exe` pipe and ext4 under memory pressure | pipe 580 MB/s into `/dev/null`, 260–405 MB/s into an ext4 file; ext4 `fdatasync` about 240 MB/s |
| No-op check | opening every Windows file to hash it (each open is a Defender check) | see the hash cache below |

## Kept

### Alternate folders when writing to Windows

The files to create on Windows were written in path order, so the workers mostly created
files in the same folder at the same moment and waited on each other. They are now
interleaved: one file from each folder in turn, order within a folder kept
(`plan::spread_folders`).

| 10 048 source files → Windows | path order | folders alternated |
|---|---:|---:|
| replay of the receive pattern (8 threads) | 28–32 s | 24–27 s |
| kernel CPU of the writing process | — | about −25 % |
| jumelle-bench, median | 21.2 s | **19.8 s** |
| jumelle-bench, best run | 17.3 s | 14.4 s |

Toward WSL (ext4) the order makes no difference, so only files written to Windows are
reordered.

### More hashing threads on Windows

Hashing a cold Windows tree waits on Defender, not on the CPU, so more files in flight
help. The Windows scan now uses `4 × workers` threads (at most 32) for hashing.

| First sync of 10 048 source files → WSL (cold) | before | after |
|---|---:|---:|
| `--workers 8` vs `--workers 32` / `64` (probe) | 18.6–20.4 s | 15.6 s / 13.9 s |
| default workers, 8 → 32 hashing threads | 17.3–18.5 s | **13.6–14.6 s** |

### Persistent Windows hash cache (ADR 0009)

| No-op `jumelle sync`, 10 048 files, warm | in-memory cache (0.2) | saved cache |
|---|---:|---:|
| wall time | 0.38–0.41 s | **0.23–0.27 s** |

The cache file is 1.45 MB for these 10 048 files. The gain is larger on trees Defender
has not scanned recently, since unchanged files are no longer opened at all; the 0.2.0
measurements show a no-op over 100 000 files at 3 s to 66 s depending on that.

### Peer descriptor limit (bug fix)

With `--workers 32` the peer hit `EMFILE`: 3 084 of the 10 048 files were reported as
skipped. The peer now raises its soft `RLIMIT_NOFILE` toward the hard limit (the WSL
default soft limit is 10 240; many distributions use 1 024), and bounds the files a
durable batch keeps open and the directory handles it caches to a quarter of that
budget. After the fix: 10 048 copied, 0 skipped, at 32 and 64 workers.

## Tried and dropped

| Idea | Result |
|---|---|
| Batched durable flush on Windows, as git does (`core.fsync=batch`) | durable became as fast as `fast` on real code, but the flush has nothing left to save once Defender dominates; rejected, see ADR 0008 |
| Temporary names that fit 8.3, to avoid short-name generation | no difference beyond run-to-run noise |
| Pipelining the receive of large files (read the next chunk while writing) | no gain: the pipe and the disk are the limits |
| More writer threads into Windows than `workers` | no gain: Defender is already saturated |
| Alternating folders when writing into WSL | no effect on ext4 |

## Reproducing

```powershell
cargo build --release -p jumelle-cli -p jumelle-bench
.\target\release\jumelle-bench.exe --peer /home/<you>/.local/bin/jumelle-peer --runs 3
# real-code tree: copy a large checkout (without .git) to C:\path\code, then time
.\target\release\jumelle.exe sync C:\path\code ~/code --direction to-wsl
```

Run each variant at least three times, alternating, and record the canary with each
run.
