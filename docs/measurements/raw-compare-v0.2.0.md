# jumelle-stress

jumelle 0.2.0; canary: cpu 154 ms, io 644 ms; distro Ubuntu

## Comparison with other ways to copy a tree between Windows and WSL

Median of 3 runs, fresh destination each run. `no-op` re-runs the tool on an already identical destination (tools with an incremental mode only). Only Jumelle verifies content (BLAKE3) and, without `--fast`, flushes to disk.

| dataset | direction | tool | median | min | files/s or MB/s | check |
|---|---|---|---:|---:|---:|---|
| 10 000 × 4 KiB | Windows → WSL | jumelle, no-op | 0.40 s | - | - | ok |
| 10 000 × 4 KiB | Windows → WSL | jumelle | 1.95 s | 1.18 s | 5123 files/s | ok |
| 10 000 × 4 KiB | Windows → WSL | jumelle --fast | 1.79 s | 1.03 s | 5584 files/s | ok |
| 10 000 × 4 KiB | Windows → WSL | tar, piped through wsl.exe | 1.42 s | 1.18 s | 7019 files/s | ok |
| 10 000 × 4 KiB | Windows → WSL | robocopy /MT:8 via \\wsl.localhost, no-op | 0.09 s | - | - | ok |
| 10 000 × 4 KiB | Windows → WSL | robocopy /MT:8 via \\wsl.localhost | 15.40 s | 14.26 s | 649 files/s | ok |
| 10 000 × 4 KiB | Windows → WSL | rsync -a via /mnt/c (in WSL), no-op | 6.17 s | - | - | ok |
| 10 000 × 4 KiB | Windows → WSL | rsync -a via /mnt/c (in WSL) | 38.04 s | 28.05 s | 263 files/s | ok |
| 10 000 × 4 KiB | Windows → WSL | cp -a via /mnt/c (in WSL) | 103.48 s | 82.33 s | 97 files/s | ok |
| 10 000 × 4 KiB | WSL → Windows | jumelle, no-op | 0.63 s | - | - | ok |
| 10 000 × 4 KiB | WSL → Windows | jumelle | 24.24 s | 23.95 s | 413 files/s | ok |
| 10 000 × 4 KiB | WSL → Windows | jumelle --fast | 16.81 s | 16.47 s | 595 files/s | ok |
| 10 000 × 4 KiB | WSL → Windows | tar, piped through wsl.exe | 5.78 s | 5.64 s | 1731 files/s | ok |
| 10 000 × 4 KiB | WSL → Windows | robocopy /MT:8 via \\wsl.localhost, no-op | 0.10 s | - | - | ok |
| 10 000 × 4 KiB | WSL → Windows | robocopy /MT:8 via \\wsl.localhost | 14.01 s | 12.33 s | 714 files/s | ok |
| 10 000 × 4 KiB | WSL → Windows | rsync -a via /mnt/c (in WSL), no-op | 26.76 s | - | - | ok |
| 10 000 × 4 KiB | WSL → Windows | rsync -a via /mnt/c (in WSL) | 225.31 s | 200.64 s | 44 files/s | ok |
| 10 000 × 4 KiB | WSL → Windows | cp -a via /mnt/c (in WSL) | 77.79 s | 70.42 s | 129 files/s | ok |
| 1 × 1 GiB | Windows → WSL | jumelle, no-op | 1.15 s | - | - | ok |
| 1 × 1 GiB | Windows → WSL | jumelle | 9.05 s | 8.33 s | 119 MB/s | ok |
| 1 × 1 GiB | Windows → WSL | jumelle --fast | 6.97 s | 4.96 s | 154 MB/s | ok |
| 1 × 1 GiB | Windows → WSL | tar, piped through wsl.exe | 4.30 s | 3.74 s | 250 MB/s | ok |
| 1 × 1 GiB | Windows → WSL | robocopy /MT:8 via \\wsl.localhost, no-op | 0.05 s | - | - | ok |
| 1 × 1 GiB | Windows → WSL | robocopy /MT:8 via \\wsl.localhost | 5.43 s | 5.16 s | 198 MB/s | ok |
| 1 × 1 GiB | Windows → WSL | rsync -a via /mnt/c (in WSL), no-op | 0.18 s | - | - | ok |
| 1 × 1 GiB | Windows → WSL | rsync -a via /mnt/c (in WSL) | 22.72 s | 17.42 s | 47 MB/s | ok |
| 1 × 1 GiB | Windows → WSL | cp -a via /mnt/c (in WSL) | 13.77 s | 11.34 s | 78 MB/s | ok |
| 1 × 1 GiB | WSL → Windows | jumelle, no-op | 0.66 s | - | - | ok |
| 1 × 1 GiB | WSL → Windows | jumelle | 6.32 s | 4.49 s | 170 MB/s | ok |
| 1 × 1 GiB | WSL → Windows | jumelle --fast | 4.92 s | 4.59 s | 218 MB/s | ok |
| 1 × 1 GiB | WSL → Windows | tar, piped through wsl.exe | 5.16 s | 4.50 s | 208 MB/s | ok |
| 1 × 1 GiB | WSL → Windows | robocopy /MT:8 via \\wsl.localhost, no-op | 0.04 s | - | - | ok |
| 1 × 1 GiB | WSL → Windows | robocopy /MT:8 via \\wsl.localhost | 4.97 s | 3.54 s | 216 MB/s | ok |
| 1 × 1 GiB | WSL → Windows | rsync -a via /mnt/c (in WSL), no-op | 0.13 s | - | - | ok |
| 1 × 1 GiB | WSL → Windows | rsync -a via /mnt/c (in WSL) | 7.82 s | 7.68 s | 137 MB/s | ok |
| 1 × 1 GiB | WSL → Windows | cp -a via /mnt/c (in WSL) | 6.81 s | 5.57 s | 158 MB/s | ok |
