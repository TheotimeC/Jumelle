Local filesystem: NTFS; peer filesystem: ext4; negotiated features: 0x1

Canary before / after: cpu 710 / 270 ms, io 4925 / 1616 ms

#### dense / windows->wsl / durable (128.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 1.144 (0.963) | 128.0 | 128.0 | 1 | 186 | 479 | 128.0 | yes |
| zeroskip | 0.909 (0.909) | 128.0 | 128.0 | 1 | 190 | 433 | 128.0 | yes |
| sparse | 0.968 (0.950) | 128.0 | 128.0 | 1 | 178 | 456 | 128.0 | yes |

#### dense / wsl->windows / durable (128.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 1.458 (0.917) | 128.0 | 128.0 | 1 | 177 | 155 | 128.0 | yes |
| zeroskip | 1.266 (0.843) | 128.0 | 128.0 | 1 | 186 | 114 | 128.0 | yes |
| sparse | 1.178 (0.919) | 128.0 | 128.0 | 1 | 171 | 256 | 128.0 | yes |

#### sparse / windows->wsl / durable (512.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 2.736 (2.497) | 512.0 | 512.0 | 1 | 810 | 156 | 512.0 | yes |
| zeroskip | 2.313 (2.197) | 512.0 | 64.0 | 64 | 752 | 138 | 64.0 | yes |
| sparse | 1.433 (1.195) | 64.0 | 64.0 | 64 | 894 | 162 | 64.0 | yes |

#### sparse / wsl->windows / durable (512.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 3.714 (2.861) | 512.0 | 512.0 | 1 | 852 | 141 | 512.0 | yes |
| zeroskip | 3.764 (3.757) | 512.0 | 64.0 | 64 | 859 | 67 | 64.0 | yes |
| sparse | 1.199 (1.003) | 64.0 | 64.0 | 64 | 864 | 56 | 64.0 | yes |

#### allhole / windows->wsl / durable (1024.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 5.155 (4.038) | 1024.0 | 1024.0 | 1 | 1678 | 138 | 1024.0 | yes |
| zeroskip | 4.462 (3.551) | 1024.0 | 0.000 | 0 | 1891 | 3 | 0.000 | yes |
| sparse | 1.926 (1.434) | 0.000 | 0.000 | 0 | 1920 | 9 | 0.000 | yes |

#### allhole / wsl->windows / durable (1024.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 7.140 (6.067) | 1024.0 | 1024.0 | 1 | 1431 | 133 | 1024.0 | yes |
| zeroskip | 6.447 (5.945) | 1024.0 | 0.000 | 0 | 1378 | 15 | 0.000 | yes |
| sparse | 2.751 (1.074) | 0.000 | 0.000 | 0 | 2731 | 16 | 0.000 | yes |

#### islands / windows->wsl / durable (256.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 2.358 (2.080) | 256.0 | 256.0 | 1 | 339 | 1143 | 256.0 | yes |
| zeroskip | 2.059 (1.882) | 256.0 | 256.0 | 1 | 341 | 1130 | 256.0 | yes |
| sparse | 1.902 (1.892) | 256.0 | 256.0 | 1 | 359 | 997 | 256.0 | yes |

#### islands / wsl->windows / durable (256.0 MiB logical)

| variant | wall median (min) s | stream MiB | dest allocated MiB | extents at dest | hash ms (send+recv) | flush ms | file bytes written MiB | verified |
|---|---:|---:|---:|---:|---:|---:|---:|:--:|
| dense | 1.880 (1.849) | 256.0 | 256.0 | 1 | 348 | 221 | 256.0 | yes |
| zeroskip | 2.180 (1.740) | 256.0 | 256.0 | 1 | 343 | 338 | 256.0 | yes |
| sparse | 1.343 (1.283) | 16.1 | 256.0 | 1 | 379 | 900 | 16.0 | yes |
