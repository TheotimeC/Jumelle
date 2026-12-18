# jumelle-stress

jumelle 0.2.0; canary: cpu 258 ms, io 696 ms; distro Ubuntu

## Scale: many 4 KiB files

| case | files | time | files/s | controller peak MiB | peer peak MiB | check |
|---|---:|---:|---:|---:|---:|---|
| Windows → WSL | 10000 | 3.37 s | 2967 | 16 | 12 | ok |
| no-op | 10000 | 0.64 s | 31345 | 13 | 12 | ok |
| Windows → WSL | 50000 | 10.44 s | 4791 | 52 | 12 | ok |
| no-op | 50000 | 2.23 s | 44877 | 37 | 28 | ok |
| Windows → WSL | 100000 | 78.26 s | 1278 | 96 | 16 | ok |
| no-op | 100000 | 4.00 s | 50061 | 72 | 55 | ok |
| Windows → WSL | 200000 | 423.31 s | 472 | 181 | 32 | ok |
| no-op | 200000 | 244.40 s | 1637 | 125 | 108 | ok |
| WSL → Windows | 50000 | 102.95 s | 486 | 53 | 32 | ok |
| WSL → Windows, --fast | 50000 | 79.53 s | 629 | 53 | 32 | ok |

## One huge folder

| case | files | time | files/s | controller peak MiB | peer peak MiB | check |
|---|---:|---:|---:|---:|---:|---|
| 50 000 files in one folder → WSL | 50000 | 63.79 s | 784 | 51 | 12 | ok |
|   then no-op | 50000 | 2.51 s | 39762 | 39 | - | ok |
| 20 000 files in one folder → Windows | 20000 | 41.54 s | 481 | 25 | 14 | ok |
|   then no-op | 20000 | 0.68 s | 58722 | 21 | - | ok |

## Deep and long paths (WSL → Windows)

Created (target:actual relative length in bytes): `200:207 1000:1008 3000:3008 4000:4008 4096:error 36 4200:error 36 8000:error 36`, plus a file under 1 000 nested folders.

Result in 3.74 s: 5 file(s) arrived on Windows; skipped: none.

Windows → WSL with relative paths of about 3 000 and 6 000 bytes: 1 copied in 0.33 s; skipped: "InvalidName" (4138 bytes).

## Huge files

| case | size | time | MB/s | controller peak MiB | peer peak MiB | check |
|---|---:|---:|---:|---:|---:|---|
| Windows → WSL | 4 GiB | 41.37 s | 104 | 6 | 12 | ok, identical |
| WSL → Windows | 4 GiB | 42.31 s | 102 | 5 | 12 | ok, identical |
| over the default limit | 4 GiB | - | - | - | - | ok, skipped as TooLarge |

## Churn: both sides change during syncs (60 s)

- 10 syncs while Windows made 5792 changes and Linux 76365; 40019 files copied during the churn
- errors during the churn: none
- settled after 2 more pass(es); final: 32247 files on Windows, 32247 on WSL, 10884 conflict(s) reported (edits are not propagated in 0.2), 0 skipped
- leftover temporary files: Windows 0, WSL 0; paths on one side only (not reported): 0; differing but not reported: 0
- **converged correctly**

## Hostile Linux tree (synced to Windows)

Created on Linux: [('bad trailing char / too long', 2), ('case collision', 400), ('control character', 31), ('fifo', 50), ('forbidden character', 8), ('hard link', 50), ('invalid utf-8', 200), ('random unicode (valid)', 3000), ('reserved device name', 7), ('stream name', 200), ('symlink', 200)]

One pass in 6.96 s (exit code Some(1)): 3201 file(s) copied to Windows (3201 present), 0 conflict(s); skipped by reason: {"CaseCollision": 200, "HardLink": 100, "InvalidName": 247, "NonUtf8Name": 200, "Special": 50, "Symlink": 200}.
Nothing appeared next to the Windows root: true; leftover temporary files: 0. **ok**

## A/B: sending files one at a time vs read-ahead

`scale --scale 100000`, fresh files generated before each run, run back to back. "one at
a time" is the controller before the read-ahead change.

| controller | case | files | time | files/s | controller peak MiB | peer peak MiB |
|---|---|---:|---:|---:|---:|---:|
| one at a time | Windows → WSL | 100000 | 504.59 s | 198 | 94 | 17 |
| one at a time | no-op | 100000 | 65.98 s | 3031 | 72 | 55 |
| one at a time | WSL → Windows | 10000 | 23.21 s | 431 | 16 | 12 |
| one at a time | WSL → Windows, --fast | 10000 | 15.58 s | 642 | 16 | 12 |
| read-ahead | Windows → WSL | 100000 | 78.16 s | 1279 | 98 | 17 |
| read-ahead | no-op | 100000 | 32.86 s | 6086 | 72 | 55 |
| read-ahead | WSL → Windows | 10000 | 23.19 s | 431 | 16 | 12 |
| read-ahead | WSL → Windows, --fast | 10000 | 19.38 s | 516 | 16 | 12 |

`wide`, read-ahead build vs the same build limited to one reader thread, after the full
suite (order: read-ahead, read-ahead, one reader, one reader). The 63.79 s of the full
suite above, taken right after the 200 000-file case, was not reproduced.

| build | 50 000 in one folder → WSL | 20 000 in one folder → Windows |
|---|---:|---:|
| read-ahead | 10.18 s | 45.45 s |
| read-ahead | 8.96 s | 48.51 s |
| one reader | 8.61 s | 48.78 s |
| one reader | 20.24 s | 45.36 s |
