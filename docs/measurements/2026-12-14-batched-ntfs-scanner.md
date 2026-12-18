# Batched NTFS scanner and richer cache stamp, 2026-12-14

Priority 1 of [sync-opportunities](2026-12-14-sync-opportunities.md): list each Windows
directory in batches through its guarded handle, and use the entry's file id and change time
as extra cache invalidators.

## What changed

- `crates/jumelle/src/scan/ntfs.rs` (new): `GetFileInformationByHandleEx` with
  `FileIdExtdDirectoryInfo` on the directory handle, 64 KiB per query. Entry fields are read
  by checked offsets (tied to `FILE_ID_EXTD_DIR_INFO` with `offset_of!`); a malformed buffer
  is an error, never a panic. Any directory the kernel refuses (`ERROR_INVALID_PARAMETER`,
  `ERROR_NOT_SUPPORTED`, ...) is listed by the portable `cap-std` code for that directory; a
  root that is refused disables the batched listing for the scan.
- `scan.rs`: the cache stamp is now size, mtime, **change time**, creation time and
  **128-bit file id** (Unix: ctime and inode as before). The racy rule now uses the later of
  mtime and change time. Saved cache format 2: a version 1 file is an empty cache (one full
  re-hash). Each scan reports `ScanStats` (folders, kernel queries, entries, cache hits,
  files hashed) and prints it under `JUMELLE_TRACE=1`.
- Handle validation: a directory opened after being listed must still be a plain directory
  (no junction, symlink or placeholder) and have the listed file id; a file opened for
  hashing must have the listed file id, else it is skipped as `Changed`.
- The portable listing is still used off Windows, on refusal, and in tests (`Listing::Portable`).

## What the stamp now catches (tests in `scan.rs`)

Run with the portable stamp (creation time only) and with the new one:

| Case | old stamp | new stamp |
|---|---|---|
| same-length rewrite, mtime restored | stale hash trusted | re-hashed |
| hard link added after caching | not noticed (cached hit hides it) | both names skipped `HardLink` |
| file deleted and recreated at once (NTFS tunnels the creation time) | stale hash trusted | re-hashed |
| rename-over save, replaced directory | already noticed (new creation time) | noticed |

The same tests pass on Linux (musl test binary run in Ubuntu/WSL2), where ctime and inode
give the same protection.

## Measurements

Same laptop as the other measurements, but **under load from other sessions**: the canary
read cpu 190–730 ms and io 430–1520 ms against a quiet reference of 86 ms and 310–390 ms (it
touched 102–109 ms / 262–311 ms in one quiet moment). Absolute times are therefore inflated and noisy;
every comparison alternates the variants in one process or session and gives the median.

Warm scan, nothing changed, hash cache trusted (`scan_bench` test: `JUMELLE_SCAN_BENCH_DIR`,
see the test for the command). Kernel
queries are 2 per folder (one batch, one end-of-listing).

| Tree | portable listing | batched listing | files opened |
|---|---:|---:|---:|
| 10 048 real source files, 1 706 folders, four sessions of 7–9 rounds | 0.66–2.6 s (medians) | 0.33–1.3 s (1.6–2.0× faster) | 0 / 0 |
| 100 480 files, 17 061 folders, 5 runs | 9.6 s (7.1–19.9) | 4.1 s (3.1–8.5) | 0 / 0 |

Empty cache (every file opened and hashed, Defender warm): 10k 1.28 s → 0.82 s, 100k
13.1 s → 8.4 s median (one run of 235 s / 191 s hit memory pressure in both variants).

End to end, `jumelle sync --to-wsl --fast`, no-op, 10 048 files, persistent cache, WSL peer
scanning too (baseline binary + baseline peer vs candidate + candidate peer, 7 alternating
runs): **0.83 s → 0.50 s median** (baseline 0.63–0.90, candidate 0.47–0.55). Cache file
1.45 MB → 1.69 MB.

The warm scan opened no files and the first scan after upgrading re-hashed all 10 048
(the saved cache was not read). Not measured: a Defender-cold 100k tree end to end, a
change-heavy workload, ReFS, network or FAT volumes.

## Limits

- The two extra identity checks cost one query per folder and one per hashed file. I could
  not isolate their cost under the load above; the totals above include them.
- The terminating query of each listing (`ERROR_NO_MORE_FILES`) is kept: stopping early on a
  short buffer would assume how a file system fills it, and a missed entry looks like a
  deletion.
- Any reparse point is still reported as a link (as before); cloud placeholders that are
  reparse points are not told apart.
- The change time can be set by a process with write-attributes access through
  `NtSetInformationFile`; Win32 `SetFileTime` cannot. The racy rule and the file id remain.
- FAT and some network shares report no file id or change time: those entries stamp as 0 and
  behave as before.
- If a volume reports a different file id for the opened handle than for the listing (not seen), the file is
  skipped as `Changed` and retried next round.
