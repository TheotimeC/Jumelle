# Measurements, 2026-12-15: the cost of the agreed state (0.2.0 vs 0.3.0)

## Machine

Same laptop as [2026-12-12.md](2026-12-12.md) (i7-1355U, 16 GiB, NVMe, Windows 11 with
Defender on, WSL 2, Ubuntu on ext4). **The machine was heavily loaded** during these runs
(Docker Desktop, OneDrive sync, several Electron editors; CPU load 70 % at the start): the
io canary read 0.46–6.6 s, against 0.31–0.39 s on a quiet machine. Absolute times below
are therefore much slower than in earlier measurements, especially for small files to
Windows and WSL, where Defender and folder contention dominate. Only the **alternated
comparisons** are meaningful, and even those have a wide spread.

## Method

- `jumelle-bench`, stdio transport, `durable`, 2 000 × 4 KiB files in 20 folders, one
  256 MiB file, `noop` over 4 000 files (and 10 000 with `--small-files 5000`).
- Three rounds, alternated in this order: 0.2.0 (built from commit `7d78a0b`, its own peer),
  0.3.0 without saved state (each sync is a first sync, as in 0.2), 0.3.0 with `--state`
  (agreed state and hash cache saved between syncs, as the CLI does). One run per scenario
  per round, so each cell is the median of 3 alternated runs, with the range.
- Every scenario starts from fresh folders and includes the `wsl.exe` start.
- Rename and deletion scenarios (new in 0.3.0, `--state` only): an initial sync of 2 000
  files under `old/`, then the folder is renamed (or deleted) on one side and the next sync
  is timed. Medians of 3 runs.

## Results

| Scenario | 0.2.0 | 0.3.0, no state | 0.3.0 `--state` |
|---|---:|---:|---:|
| 2 000 × 4 KiB → WSL | 15.05 s (13.19–16.78) | 5.16 s (5.05–5.24) | 4.20 s (3.19–4.45) |
| 2 000 × 4 KiB → Windows | 4.73 s (2.56–5.18) | 5.01 s (4.93–5.18) | 2.73 s (2.38–3.97) |
| no-op, 4 000 files | 199 ms (192–282) | 213 ms (212–232) | 168 ms (155–196) |
| no-op, 10 000 files | 592 ms (565–593) | 568 ms (551–719) | 514 ms (388–557) |
| 1 000 + 1 000 both ways | 5.13 s (4.66–8.08) | 5.97 s (5.10–6.19) | 1.84 s (1.43–6.64) |
| 256 MiB → WSL ¹ | 2.60 s (2.20–3.58) | 2.38 s (2.09–2.61) | |
| 256 MiB → Windows ¹ | 2.38 s (2.18–2.77) | 2.26 s (2.22–2.86) | |

¹ After the fix below, 5 (→ WSL) and 3 (→ Windows) alternated runs without state.

Canaries (cpu / io): 0.2.0 rounds 94–110 ms / 2.9–4.9 s; 0.3.0 rounds 101–114 ms /
1.0–2.1 s; 10 000-file no-op rounds 150–192 ms / 1.1–6.6 s; large-file re-runs
149–193 ms / 0.46–4.8 s. The 0.2.0 rounds happened to get the higher io canaries, which
favours 0.3.0 in the small-file rows: read the 3× gain on 2 000 files → WSL as "not
slower", not as a speed-up. It does match the Windows hashing change of 0.3.0 (more
Defender scans in flight, see
[2026-12-14-windows-hot-paths.md](2026-12-14-windows-hot-paths.md)).

Rename and deletion of a 2 000-file folder (0.3.0 `--state`, canary cpu 181 ms, io
3.27 s):

| Scenario | median | min |
|---|---:|---:|
| rename on Windows (renamed in WSL) | 448 ms | 316 ms |
| rename in WSL (renamed on Windows) | 825 ms | 673 ms |
| delete on Windows (moved to the WSL trash) | 356 ms | 280 ms |
| delete in WSL (moved to the Windows trash) | 686 ms | 664 ms |

For comparison, 0.2.0 does not propagate either: a rename was copied again under the new
name and the old copy came back, and a deletion was undone.

## Findings

- **No-op: no regression.** Without state, 0.3.0 is within 7 % of 0.2.0 (4 000 files) and
  equal at 10 000; with the agreed state and hash cache, as the CLI runs, it is 13–16 %
  faster. The agreed state costs one checksummed file read and write per sync.
- **Copies: no regression after one fix.** In the first set, one 256 MiB file to Windows
  took 3.30 s in 0.3.0 against 1.63 s in 0.2.0, in all 6 runs of 0.3.0. Cause, from
  `JUMELLE_TRACE`: on the first sync the peer creates `.jumelle/id`, published durably
  through the batched publisher, whose flush is a `syncfs`; that wrote back the 256 MiB the
  benchmark had just written in WSL (1.6 s). **Fixed**: a batch of one file is flushed on
  its own with `fdatasync` (as large files already were). Real users paid this once, on
  the first sync after creating many files in WSL; restores of one file paid it too.
- **Deleting in WSL was slow** before this round's fix: 200 files took 1.84 s (9 ms per
  file), because displacements into the Windows trash ran on 8 threads interleaved across
  folders, which contend on NTFS (the same effect ADR 0012 measured for moves). They are
  now grouped by folder like moves: 2 000 files in 542 ms in a quick check (3 runs, machine
  loaded), 686 ms in the table above.
- **Unexplained:** with `--state`, first copies of small files are faster than without
  (both directions, and the both-ways row), although the copy path is the same. The hash
  cache changes how Windows files are read at scan time; this was not investigated
  further.

## Raw output

[raw-agreed-state-2026-12-15.txt](raw-agreed-state-2026-12-15.txt) holds the full output
of the alternated set (all tables with their canary lines; the large-file rows there are
from before the fix). The large-file re-runs after the fix are the medians quoted above.
Commands:

```sh
jumelle-bench --peer $PEER --distro Ubuntu --transport stdio --runs 1 --small-files 2000 \
  --large-mib 256 --scenario small_to_wsl,small_to_windows,large_to_wsl,large_to_windows,noop,mixed [--state]
jumelle-bench --peer $PEER --distro Ubuntu --transport stdio --runs 1 --small-files 5000 --scenario noop [--state]
jumelle-bench --peer $PEER --distro Ubuntu --transport stdio --runs 3 --small-files 2000 \
  --scenario rename_on_windows,rename_on_wsl,delete_on_windows,delete_on_wsl --state
```
