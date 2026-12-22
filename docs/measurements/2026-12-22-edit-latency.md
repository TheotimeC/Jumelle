# Measurements, 2026-12-22: edit-to-visible latency (ADR 0025)

How long after a write on one side the new content can be read on the other, with a session
already running and idle.

## Machine

The laptop of [2026-12-12.md](2026-12-12.md): i7-1355U, 16 GiB, NVMe, Windows 11 with
Defender real-time protection on, WSL 2 with Ubuntu on ext4, shared with other programs.
Canary (BLAKE3 of 64 MiB on one thread): 22 to 77 ms over the runs below, so the machine was
not equally quiet throughout. **Compare only within one table**: its runs alternate.

## Method

- `jumelle-latency` (crates/jumelle-bench) against release builds: *before* is `main` at
  7292102 with its peer, *after* is ADR 0025 with its peer. `jumelle watch`, stdio
  transport, default settings (`durable`), Linux folder on ext4 in the home directory.
- One clock, the Windows one. A helper process in WSL writes or waits on request over its
  pipes; that round trip (0.3 to 1.4 ms) is included in every sample.
- `edit`, `create`, `delete`: one 2 kB file, 0.2 to 0.37 s apart. `burst`: 20 files, until
  the last one arrived. `chain`: 11 edits, each made as soon as the previous one arrived.
  `noisy`: an edit while another file of the same side is rewritten every 50 ms.
- Tables: median in ms over all runs, then the median of each run. The first sample of each
  scenario is a warm-up and dropped.

## 1 000 files (3 alternated runs, 10 samples each)

| scenario | direction | before | after | before, per run | after, per run |
|---|---|---:|---:|---|---|
| edit | → WSL | 153 | 78 | 131, 196, 138 | 154, 78, 36 |
| edit | → Windows | 169 | 52 | 158, 202, 173 | 70, 52, 32 |
| create | → WSL | 130 | 77 | 122, 178, 130 | 121, 81, 33 |
| create | → Windows | 162 | 48 | 153, 197, 157 | 66, 50, 25 |
| delete | → WSL | 121 | 30 | 120, 137, 118 | 33, 40, 24 |
| delete | → Windows | 149 | 16 | 147, 160, 146 | 21, 16, 13 |
| burst of 20 | → WSL | 176 | 69 | 163, 279, 155 | 145, 66, 59 |
| burst of 20 | → Windows | 224 | 79 | 218, 270, 190 | 129, 79, 55 |
| chain | → WSL | 170 | 39 | 173, 190, 148 | 57, 33, 32 |
| chain | → Windows | 188 | 31 | 198, 196, 155 | 48, 30, 23 |
| noisy | → WSL | 771 | 64 | 805, 759, 747 | 100, 48, 44 |
| noisy | → Windows | 756 | 59 | 783, 757, 752 | 95, 63, 32 |

The disk was busy during the first runs. In run 1, edits and creations → WSL were no
faster than before: what is left is mostly disk flushes, and those follow the disk.

## 40 000 files (2 alternated runs, 10 samples each)

| scenario | direction | before | after | before, per run | after, per run |
|---|---|---:|---:|---|---|
| edit | → WSL | 214 | 43 | 223, 207 | 39, 44 |
| edit | → Windows | 238 | 33 | 238, 238 | 30, 35 |
| delete | → WSL | 192 | 26 | 197, 183 | 25, 27 |
| delete | → Windows | 206 | 22 | 206, 206 | 23, 22 |
| noisy | → WSL | 741 | 52 | 739, 741 | 43, 56 |
| noisy | → Windows | 813 | 35 | 813, 818 | 33, 38 |

An earlier pair of runs, on a busier machine and with the Linux folder on tmpfs, gave 548 →
107 ms (→ WSL) and 524 → 220 ms (→ Windows) for `edit`: the ratio holds better than the
values.

## What is left: `durable` against `--fast`

*After* only, 1 000 files, 3 alternated runs of 12 samples, quiet machine.

| scenario | direction | durable (default) | `--fast` |
|---|---|---:|---:|
| edit | → WSL | 39 | 31 |
| edit | → Windows | 21 | 19 |
| create | → WSL | 34 | 28 |
| create | → Windows | 25 | 22 |
| delete | → WSL | 31 | 27 |
| delete | → Windows | 14 | 15 |

One `fdatasync` of a 2 kB file on this ext4: median 9 to 10 ms, 90th percentile 14 to 18.
Not flushing the copies saves at most 9 ms, so `durable` stays the default.

## Not measured

- Editors that save through several files, and `git checkout` (over 32 paths: a batch, with
  the wait of before).
- CPU and battery use of a session during hours of steady editing.
- Raw samples were not kept in the repository; CONTRIBUTING.md says how to run the tool.
