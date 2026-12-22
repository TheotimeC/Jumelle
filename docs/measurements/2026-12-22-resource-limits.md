# Measurements, 2026-12-22: resource limits (ADR 0023)

What `[limits]` (`cpu`, `max-rate`, `priority`) does to time, CPU and memory on both sides,
what having no `[limits]` costs, how memory grows, and what the antivirus adds.

## Machine

The laptop of [2026-12-12.md](2026-12-12.md): i7-1355U (10 cores, **12 logical
processors**: a `cpu` share is of all 12), 16 GiB, NVMe, Windows 11 with Defender real-time
protection on, WSL 2 with Ubuntu on ext4. Shared with other workers and Docker Desktop:
during the first matrix (12:07 to 12:50) free memory was about 1.8 GiB and the C: drive ran
out of space once (that run failed and was redone); later the machine was much quieter. A
first sync to WSL took 13–22 s in the first matrix and 3.5–9 s later. **Only comparisons
inside one table, alternated in the same minutes, mean anything.** Canaries (jumelle-bench,
cpu / io): 74–84 ms / 280–344 ms around every scenario of the matrix (a quiet machine reads
about 80 ms / 300 ms): the spread came from memory pressure, the disk and Defender, not
from the CPU.

## Method

- Release builds: this branch (`t3/add-resource-limits`) and its base `92fcba4`, same
  toolchain, each with its own peer copy in `~/.cache/jumelle-dev/limits` (not the shared
  dev peer). `jumelle sync --config FILE` with its own `LOCALAPPDATA` and daemon endpoint
  per configuration, stdio transport, `durable`, **`hash-cache = false`** so that every
  no-op re-hashes the whole Windows tree (the worst case for pacing).
- Data: a real source tree (10 048 files, 132 MiB, crates' sources) plus a 512 MiB random
  file on Windows: **→ WSL is 10 049 files, 644 MiB**; **→ Windows is the source tree
  only** (10 048 files, 132 MiB) from WSL.
- One run = a first sync into an empty destination, then a **no-op** sync with the agreed
  state kept. The configurations are interleaved inside each round, 3 rounds, after one
  warm-up run per direction; cells are medians with the range.
- Measured after `jumelle.exe` exits, from its handle: wall time, CPU time (user + kernel,
  `GetProcessTimes`), peak working set (`K32GetProcessMemoryInfo`). WSL side: a wrapper
  runs the peer and records `getrusage(RUSAGE_CHILDREN)` (user + sys CPU, `ru_maxrss`).
  **% machine** = CPU seconds / wall / 12 (WSL also has 12 processors).
- Expected bounds: `cpu = "2%"` is 0.24 CPU-seconds per second plus one second of burst;
  `max-rate` counts the bytes read to hash plus the bytes copied, with one second of burst.

## Results: each limit

### Windows → WSL (10 049 files, 644 MiB)

| configuration | first sync | Windows CPU | Windows peak | WSL CPU | WSL peak | no-op | Windows CPU (no-op) |
|---|---:|---:|---:|---:|---:|---:|---:|
| none | 14.3 s (13.5–20.3) | 5.3 s | 27 MiB | 3.8 s | 12 MiB | 0.89 s (0.80–1.02) | 2.4 s |
| `cpu = "25%"` | 20.0 s (18.0–21.9) | 4.8 s | 32 MiB | 3.6 s | 12 MiB | 0.94 s (0.72–0.96) | 2.4 s |
| `cpu = "2%"` | 42.5 s (38.1–53.3) | 8.8 s | 31 MiB | 3.5 s | 12 MiB | 16.3 s (13.9–16.7) | 4.2 s |
| `max-rate = "50MiB/s"` | 28.5 s (27.1–30.9) | 5.1 s | 32 MiB | 3.2 s | 12 MiB | 12.28 s (12.27–12.28) | 2.9 s |

### WSL → Windows (10 048 files, 132 MiB)

| configuration | first sync | Windows CPU | Windows peak | WSL CPU | WSL peak | no-op | Windows CPU (no-op) |
|---|---:|---:|---:|---:|---:|---:|---:|
| none | 36.2 s (24.3–48.7) | 46.0 s | 22 MiB | 9.9 s | 12 MiB | 2.6 s (1.1–7.9) | 3.1 s |
| `cpu = "25%"` | 26.8 s (15.7–41.6) | 40.7 s | 23 MiB | 3.8 s | 16 MiB | 0.76 s (0.52–0.88) | 2.6 s |
| `cpu = "2%"` | 148 s (130–175) | 31.9 s | 33 MiB | 2.9 s | 16 MiB | 14.5 s (13.7–25.1) | 3.8 s |
| `max-rate = "50MiB/s"` | 22.6 s (15.2–28.0) | 18.3 s | 30 MiB | 3.8 s | 16 MiB | 2.19 s (2.04–2.20) | 1.9 s |

`priority = "low"` has its own section below: it was first measured with EcoQoS, which
was then removed.

What the tables show:

- **`cpu` holds.** With `cpu = "2%"` Jumelle's Windows CPU over the wall time is 0.21
  CPU-s/s (first sync to WSL), 0.22 (to Windows) and 0.26 on the no-ops, which is the 0.24
  of the share plus the one-second burst spread over a 15 s round. **`cpu = "25%"` does
  not bind** on this laptop: Jumelle averages 2–13 % of the machine (its peak is in the
  hashing, a few processors for a few seconds), and a round shorter than about a second
  fits in the burst. The share is of all logical processors: 25 % is three processors'
  worth here.
- **The same work costs more CPU-seconds when throttled**: 5.3 → 8.8 s for the first sync
  to WSL, 2.4 → 4.2 s for the no-op. See [CPU time is not work](#cpu-time-is-not-work).
- **`max-rate` holds and is predictable.** The no-op re-hashes 644 MiB: (644 − 50) / 50 =
  11.9 s plus 0.4 s of start-up, measured 12.27–12.28 s. The first sync counts 1 288 MiB
  on Windows (read once to hash, once to send): 24.8 s plus the scan, measured 27–31 s.
  Toward Windows the rate also **halved Jumelle's CPU time** (18 s against 46 s) without
  making the copy slower: fewer files created per second means less contention in NTFS
  and the filter drivers. The WSL side's 132 MiB are hashed by the peer within its budget.
- **Peaks grow by 4–20 MiB under a limit**, never with file size: the in-flight buffers
  fill while a paced consumer waits. On the sending side the read-ahead holds at most
  `readers × 4` files buffered only below 256 KiB; on the receiving side the queue holds
  at most `workers × 4` small files (1 MiB each at most). Both are bounded by `workers`.
- **The WSL side** uses 3–10 CPU-seconds per sync and 12–16 MiB, whatever the limit, and
  stays under 1 % of the machine with `cpu = "2%"` or `max-rate`: the peer paces its scan
  and hashing within its 30 s budget per round, and the controller paces its copies.

## No `[limits]` costs nothing

The base (`92fcba4`) against this branch, both without `[limits]`, alternated.

| scenario | runs | base | this branch | Windows CPU base / branch | peaks base / branch |
|---|---:|---:|---:|---:|---:|
| no-op, hash cache on ¹ | 10 + 10 | 0.635 s (0.53–0.70) | 0.640 s (0.51–0.70) | 0.23 / 0.22 s | 24 / 24 MiB, 12 / 12 MiB |
| no-op, re-hash 644 MiB ¹ | 10 + 10 | 0.877 s (0.82–1.00) | 0.874 s (0.84–0.97) | 1.84 / 1.76 s | 24 / 24 MiB, 12 / 12 MiB |
| first sync → WSL, 644 MiB ¹ | 5 + 5 | 5.06 s (4.38–5.61) | 4.53 s (4.07–5.40) | 5.25 / 5.41 s | 27 / 27 MiB, 12 / 12 MiB |
| first sync → Windows, 132 MiB | 10 + 10 | 21.5 s (16.1–23.8) | 22.4 s (20.1–23.4) | 22.8 / 23.4 s | 22 / 22 MiB, 12 / 12 MiB |

¹ The base binary ran from `%TEMP%` (see the trap below); toward WSL nothing new is
written on Windows, which is where that matters.

No difference beyond the noise: toward Windows the medians differ by 0.9 s (4 %), with a
Mann–Whitney U of 63 out of 100 (p ≈ 0.35), and CPU and memory are the same. Without
`[limits]` no pacer exists: each hook is one `Option` test, the peer gets no environment
variable, and the copy order is unchanged.

**A trap found on the way**: the same binary run from `%TEMP%` instead of the worktree
made Defender defer its scans differently: toward Windows the first sync was a few
seconds faster and the following no-op took 14–23 s instead of 0.6–0.8 s (3 + 3 runs of
the identical file). The first comparison above put the base in `%TEMP%` and was
redone with both binaries under the worktree's `target\`. Compare binaries from the same
folder.

## `priority = "low"` and EcoQoS

First built with Windows' background mode **and EcoQoS** (`ThreadPowerThrottling`), then
with background mode only (what ships). Alternated, 3 rounds, medians:

| configuration | → WSL first sync | → WSL no-op | → Windows first sync | → Windows no-op |
|---|---:|---:|---:|---:|
| none | 3.57 s (3.51–14.7) | 0.89 s | 15.8 s (15.4–16.7) | 0.57 s |
| `low`, background mode + EcoQoS | 7.69 s (6.58–8.95) | 2.61 s | 67.9 s (65.1–69.2) | 14.9 s |
| `low`, background mode only ¹ | 3.08 s (2.98–3.58) | 0.74 s | | |

A second alternated series with the final build, both from the worktree:

| configuration | → WSL first sync | → WSL no-op | → Windows first sync | → Windows no-op |
|---|---:|---:|---:|---:|
| none | 9.07 s (6.55–9.16) | 1.12 s | 20.4 s (18.8–23.4) | 0.75 s (0.66–1.29) |
| `low` (background mode only) | 8.12 s (5.87–12.2) | 0.92 s | 70.8 s (58.7–93.4) | 13–102 s |

¹ Run from `%TEMP%`; its → Windows figures are left out (see the trap above).

- **EcoQoS slowed everything, even alone on the machine**: it moves the threads to the
  efficiency cores at low clocks whether or not anything competes. Twice the time and twice
  the CPU-seconds toward WSL. Removed: `priority` is about who goes first, and `cpu` is the
  way to use less.
- **Background mode costs nothing toward WSL** (reading on Windows, writing in WSL).
- **Toward Windows it made a copy of 10 000 files 3.5 times longer**, alone on the machine:
  background I/O waits behind every other I/O, and Defender is scanning the files Jumelle
  just created. A round that re-reads those files right after (here the no-op, with the
  hash cache off) waits behind the same backlog: 13 to 102 s. With the hash cache on, the
  files Jumelle wrote are not read again unless they were written less than 2 s before the
  cache was saved.
- In WSL, nice 10 has no visible cost; the idle I/O class does nothing on WSL 2's virtual
  disk (`none` scheduler).

So `priority = "low"` suits a daemon nobody waits on; for a large first sync to Windows
that someone watches, leave it out.

## CPU time is not work

The cap is on CPU time, and the same work does not always cost the same CPU time. A
no-op re-hashing 644 MiB on Windows, `jumelle.exe` pinned to one kind of core:

| cores | no limits | `cpu = "2%"` |
|---|---:|---:|
| unpinned (2 runs each) | 1.9–2.5 CPU-s, 1.6–1.7 s | 3.7–3.8 CPU-s, 14.5–15.2 s |
| performance cores only (0–3) | 2.33 CPU-s, 1.8 s | **2.47 CPU-s**, 9.6 s |
| efficiency cores only (4–11) | 3.14 CPU-s, 2.0 s | 5.20 CPU-s, 20.9 s |

On the performance cores the throttled round costs the same CPU time: pacing itself costs
nothing (sleeping in 50 ms slices, one thread CPU clock read per chunk or directory). Left
to the scheduler, the short bursts after each sleep land more often on this processor's
efficiency cores (8 of its 10), which do less work per CPU-second. The processor ran at
200–223 % of nominal frequency during the throttled runs (143–171 % without), so this is
not frequency scaling. Consequence: a capped round is slower than CPU-time arithmetic
says, by up to 1.5× here. Choose a `cpu` share for the CPU you want left free, not for a
completion time.

## Memory

Peak memory against the number of files: 4 KiB files in folders of 100, Windows → WSL,
first sync then a no-op (the no-op holds both sides' trees: the agreed state, both scans,
the hash cache), no limits, `workers = 8`.

| files | Windows peak, first / no-op | WSL peak, first / no-op |
|---:|---:|---:|
| 10 000 | 21 / 22 MiB | 12 / 12 MiB |
| 50 000 | 60 / 67 MiB | 12 / 32 MiB |
| 50 000, `workers = 2` | 59 / 67 MiB | 12 / 32 MiB |
| 100 000 | 108 / 124 MiB | 17 / 63 MiB |
| 10 049 files, one of them 512 MiB (above) | 27 / 24 MiB | 12 / 12 MiB |

- **It grows with entries**: about **1.1 KiB per file on Windows** and **0.6 KiB per file in
  WSL** (the peer holds its own scan and the manifest it receives). At the default
  `max-entries` (1 000 000 per side) that is about 1.1 GiB and 0.6 GiB.
- **Not with file size**: a 512 MiB file adds 6 MiB (streaming buffers); the stress tests
  copied 4 GiB with 6 MiB on the controller.
- **Barely with `workers`** for small files: the in-flight buffers are bounded by
  `workers × 4` files of at most 1 MiB on the receiving side and `readers × 4` files below
  256 KiB on the sending side, and they fill only when the consumer is slower (a limit, or
  slow storage: +4 to +20 MiB in the tables above).
- Nothing unbounded was found: per-file structures are capped by `max-entries` and the
  protocol's list size bound (1 GiB per message), everything else by `workers`.

**A `memory` limit would not be honest.** Jumelle cannot pace memory: what it holds is the
trees of the round. A limit could only refuse a round past some size, which is
`max-entries` measured less predictably, or spill manifests to disk, a different design.
Lower `max-entries` (about 1.1 KiB per file on Windows) and `workers` instead.

## The antivirus

Defender's own process (`MsMpEng.exe`) is not Jumelle and is not counted by any limit. Its
CPU time, read from the raw performance counter before and after each run (first sync,
no-op, and 20 s after, so that its deferred scans are included), against Jumelle's:

| run (2 each) | Jumelle first sync | Jumelle Windows CPU | MsMpEng CPU |
|---|---:|---:|---:|
| → Windows, 10 048 files, no limits | 18.0–23.1 s | 19.7–25.5 s | 112–179 s |
| → Windows, `max-rate = "20MiB/s"` | 24.3–26.2 s | 24.9–25.7 s | 147–150 s |
| → WSL, 644 MiB, no limits | 7.4–8.1 s | 7.6–8.7 s | 4.4–4.6 s |
| → WSL, `max-rate = "20MiB/s"` | 65.7–66.1 s | 7.3–7.4 s | 8.6–8.8 s |

- **Toward Windows, the antivirus uses 5 to 7 times Jumelle's CPU**: every file Jumelle
  creates is scanned. That work is per file, so **no limit reduces it**: a binding
  `max-rate` or `cpu` spreads it over a longer time (fewer files per second, so less of the
  machine at any moment), and `priority = "low"` makes Jumelle wait for it. Excluding the
  destination folder from real-time scanning is what removes it.
- Toward WSL, Defender only sees the files Jumelle reads, already scanned: a few seconds,
  plus its background activity over a longer round.
- Whatever the antivirus's file-system filter does in Jumelle's own threads (in the kernel,
  on create, write and close) is part of Jumelle's CPU time, so `cpu` counts it.

## Raw data

The per-run records (one JSON object per sync: configuration, wall, CPU, peaks, the
peer's environment) are in
[raw-resource-limits-2026-12-22.jsonl](raw-resource-limits-2026-12-22.jsonl), the A/B
no-ops in [raw-resource-limits-ab-2026-12-22.jsonl](raw-resource-limits-ab-2026-12-22.jsonl).
Labels: `none`, `cpu25`, `cpu2`, `rate50`, `low` (first matrix, `low` with EcoQoS);
`e-*` the EcoQoS series; `f-*` the final `low`; `ab*` the base comparisons (`ab-*` with
the base in `%TEMP%`, `ab2-*` both under the worktree); `path-*` the same binary from two
folders; `mem-*` the memory series; `av-*` the antivirus series.
