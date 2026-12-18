Local filesystem: NTFS; peer filesystem: ext4; negotiated features: 0x1

Canary before / after: cpu 309 / 310 ms, io 1537 / 1848 ms

#### dense / windows->wsl / fast (128.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 0.586 (0.544) | 128.0 | 128.0 | 1 | 194 | 0 | 128.0 | yes |
| zeroskip | 0.497 (0.451) | 128.0 | 128.0 | 1 | 203 | 0 | 128.0 | yes |
| sparse | 0.569 (0.442) | 128.0 | 128.0 | 1 | 184 | 0 | 128.0 | yes |

#### dense / wsl->windows / fast (128.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 0.892 (0.828) | 128.0 | 128.0 | 1 | 230 | 0 | 128.0 | yes |
| zeroskip | 0.902 (0.742) | 128.0 | 128.0 | 1 | 209 | 0 | 128.0 | yes |
| sparse | 1.264 (1.231) | 128.0 | 128.0 | 1 | 228 | 0 | 128.0 | yes |

#### sparse / windows->wsl / fast (512.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 3.075 (2.352) | 512.0 | 512.0 | 1 | 798 | 0 | 512.0 | yes |
| zeroskip | 2.450 (2.414) | 512.0 | 64.0 | 64 | 927 | 0 | 64.0 | yes |
| sparse | 1.314 (1.131) | 64.0 | 64.0 | 64 | 1029 | 0 | 64.0 | yes |

#### sparse / wsl->windows / fast (512.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 3.504 (3.421) | 512.0 | 512.0 | 1 | 850 | 0 | 512.0 | yes |
| zeroskip | 3.812 (3.635) | 512.0 | 5.0 | 64 | 964 | 0 | 64.0 | yes |
| sparse | 1.122 (1.106) | 64.0 | 0.000 | 64 | 842 | 0 | 64.0 | yes |

#### allhole / windows->wsl / fast (1024.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 4.940 (3.607) | 1024.0 | 1024.0 | 1 | 1796 | 0 | 1024.0 | yes |
| zeroskip | 4.149 (3.972) | 1024.0 | 0.000 | 0 | 1556 | 0 | 0.000 | yes |
| sparse | 1.598 (1.484) | 0.000 | 0.000 | 0 | 1597 | 0 | 0.000 | yes |

#### allhole / wsl->windows / fast (1024.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 6.045 (5.797) | 1024.0 | 1024.0 | 1 | 1395 | 0 | 1024.0 | yes |
| zeroskip | 6.678 (6.329) | 1024.0 | 0.000 | 0 | 1409 | 0 | 0.000 | yes |
| sparse | 1.476 (1.339) | 0.000 | 0.000 | 0 | 1473 | 0 | 0.000 | yes |

#### islands / windows->wsl / fast (256.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 1.080 (0.924) | 256.0 | 256.0 | 1 | 354 | 0 | 256.0 | yes |
| zeroskip | 1.026 (0.902) | 256.0 | 256.0 | 1 | 398 | 0 | 256.0 | yes |
| sparse | 0.983 (0.921) | 256.0 | 256.0 | 1 | 367 | 0 | 256.0 | yes |

#### islands / wsl->windows / fast (256.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 1.906 (1.594) | 256.0 | 256.0 | 1 | 387 | 0 | 256.0 | yes |
| zeroskip | 2.001 (1.904) | 256.0 | 256.0 | 1 | 359 | 0 | 256.0 | yes |
| sparse | 0.492 (0.376) | 16.1 | 0.000 | 1 | 459 | 0 | 16.0 | yes |
