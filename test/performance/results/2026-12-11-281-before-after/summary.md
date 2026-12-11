# 2026-12-11: before and after the #281 hybrid cache fix

Both archive k6 scripts at the release default cache size (32 memory slots, 1024 MB disk), using the same method as `../2026-12-11`. That is `k6 run -u 10 -i 1000`, a fresh AntTP with an empty cache for each run, and `-d 8`.

- **before**: release 0.27.2 (`79229f1`, static musl build from the GitHub release).
- **after**: the #284 branch (0.27.4), built locally for `x86_64-unknown-linux-musl`, the same way as the release.
- **after-glibc**: the same branch built for the default glibc target. It's kept for reference only. Its peak RSS is about double, because glibc uses a different allocator, so it isn't directly comparable with the release.

This was on home office Wi-Fi, further from the access point than the `../2026-12-11` runs: signal -70 to -72 dBm instead of -45 dBm, with a receive rate of about 58 Mbit/s. The before and after-glibc runs alternated (small before, small after, large before, large after). The musl after runs followed straight after a musl build, so the load average was high at their start (5-minute load around 15).

`write_bytes` comes from `/proc/<pid>/io` and counts all of AntTP's disk writes, which here is almost entirely the disk cache. Disk blocks come from `du` of the sparse cache files.

## Before/after

![Disk cache writes, network chunk fetches and throughput, before and after the #281 fix](before-after-chart.png)

The chart shows the musl builds. To regenerate it, run `uv run --with matplotlib python3 chart.py . before-after-chart.png` from this directory.

## Small images: `localhost-archive-autonomi-http.js`

| Build | Iterations | Run time | Received | req median | req p95 | Disk writes | Disk blocks | Network chunk fetches | Peak RSS |
|-------------|-----:|-------:|--------:|------:|-------:|---------:|--------:|---:|-------:|
| before      | 1000 | 1m12s | 48 MB/s | 64ms | 134ms | 2512 MB | 1024 MB | 8 | 289 MB |
| after       | 1000 | 1m00s | 59 MB/s | 54ms | 106ms | 28 MB   | 9 MB    | 8 | 277 MB |
| after-glibc | 1000 | 1m03s | 55 MB/s | 46ms | 111ms | 37 MB   | 17 MB   | 8 | 611 MB |

## Large videos: `localhost-archive-large-autonomi-http.js`

| Build | Iterations | Run time | Received | req median | req p95 | Disk writes | Disk blocks | Network chunk fetches | Peak RSS |
|-------------|-----:|-------:|---------:|------:|------:|----------:|--------:|----:|--------:|
| before      | 740  | 10m07s | 183 MB/s | 3.52s | 9.27s | 17698 MB | 1015 MB | 682 | 1129 MB |
| after       | 1000 | 5m34s  | 451 MB/s | 1.60s | 2.05s | 192 MB   | 158 MB  | 43  | 1086 MB |
| after-glibc | 1000 | 4m47s  | 523 MB/s | 1.25s | 2.01s | 263 MB   | 225 MB  | 43  | 2025 MB |

No requests failed in any run, and no AntTP log had ERROR lines.

## Observations

- Disk writes fall from about 2.5 GB to 28 MB for the small images, and from 17.7 GB to 192 MB for the large videos. After the fix, the disk cache only receives chunks fetched from the network, plus foyer's own overhead.
- For the large videos, the fix also stops a lot of network fetching. Before, every memory hit wrote its chunk to disk again, so the 1 GB disk cache kept filling with copies and evicting the 150 MB working set. Chunks evicted from both memory and disk were then fetched from the network again (682 fetches). After the fix, the working set stays on disk and only 43 chunks are fetched. Throughput rises from 183 to 451 MB/s, and all 1000 iterations finish in 5.5 minutes rather than 740 in 10 minutes.
- The small images fit in memory, so the fix only removes the disk writes there. Throughput is similar, up from 48 to 59 MB/s.
- Peak RSS is unchanged between the two musl builds.
