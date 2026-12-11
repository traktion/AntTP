# 2026-12-11: global allocators for musl builds (#285)

Fully cached reads with four builds of AntTP 0.27.4 (`6ea900a`, plus the allocator change), to see whether a faster global allocator helps the static musl release builds. The cache-hit path makes many large allocations, such as a copy of up to 4 MB per chunk read.

- **musl**: `x86_64-unknown-linux-musl`, musl's built-in allocator (as released up to 0.27.4).
- **mimalloc**: the same, with `mimalloc` 0.1.52 as `#[global_allocator]`.
- **jemalloc**: the same, with `tikv-jemallocator` 0.8.0 as `#[global_allocator]`.
- **glibc**: the default `x86_64-unknown-linux-gnu` target with glibc's allocator, for reference.

The three musl builds were built the same way as CI (`cargo build --release --target x86_64-unknown-linux-musl`), and `file` reports them as `static-pie linked`.

## Method

`run-allocator-bench.sh` does the following for each build and script:

- Starts a fresh AntTP with a memory-only cache: `--immutable-memory-cache-size 128 --immutable-disk-cache-size 0`, and `-d 8`.
- Warms the cache with one pass of the script (`k6 run -u 1 -i 1`).
- Measures `k6 run -u 10 -d 60s`. Every measured run fetched 0 chunks from the network (no `from network - storing` lines after warm-up), so there is no network or Wi-Fi in the measurement.

Each build ran 3 rounds, with the build order rotated each round (musl, mimalloc, jemalloc, glibc; then mimalloc first; then jemalloc first), so build order doesn't favour any build.

- **Throughput** is k6's `data_received` rate.
- **CPU s/GB** is AntTP's `utime + stime` from `/proc/<pid>/stat` during the measured run, divided by GB received. k6 runs on the same machine and takes a lot of CPU, so this shows AntTP's own cost even where k6 limits throughput.
- **Peak RSS** is `VmHWM` at the end of the run, including warm-up and the memory cache.

The machine was a 12-core laptop with 38 GB RAM, quiet apart from the IDE (1-minute load average 1.97 before the first run). Runs went back to back, so later runs start with a high load average from the previous run's k6 and AntTP. That applies to every build equally.

## Results

![Throughput, AntTP CPU per GB and peak RSS for each allocator](allocator-chart.png)

Each value is the median of 3 runs. To regenerate the chart and tables, run `uv run --with matplotlib python3 chart.py . allocator-chart.png` from this directory.

### Large videos: `localhost-archive-large-autonomi-http.js`

| Build | Throughput | CPU s/GB | Peak RSS | req median | req p95 | Requests |
|---|---:|---:|---:|---:|---:|---:|
| musl (current) | 519 MB/s | 15.49 | 1030 MB | 1.45s | 2.06s | 422 |
| musl + mimalloc | 654 MB/s | 12.86 | 2594 MB | 1.08s | 1.72s | 530 |
| musl + jemalloc | 661 MB/s | 13.28 | 1801 MB | 1.06s | 1.68s | 536 |
| glibc (reference) | 600 MB/s | 14.88 | 1877 MB | 1.17s | 1.96s | 488 |

Per run (round: throughput MB/s, CPU s/GB, peak RSS MB, start load, network fetches, failed, ERROR lines):

- musl (current): r1: 512, 15.12, 1059, 1.97, 0, 0%, 0; r2: 519, 15.52, 1030, 18.08, 0, 0%, 0; r3: 530, 15.49, 859, 14.68, 0, 0%, 0
- musl + mimalloc: r1: 651, 12.86, 2594, 7.51, 0, 0%, 0; r2: 654, 12.63, 2612, 17.40, 0, 0%, 0; r3: 670, 12.89, 2564, 11.11, 0, 0%, 0
- musl + jemalloc: r1: 676, 12.91, 1801, 18.21, 0, 0%, 0; r2: 661, 13.36, 1812, 13.96, 0, 0%, 0; r3: 659, 13.28, 1779, 11.85, 0, 0%, 0
- glibc (reference): r1: 603, 14.62, 1899, 17.45, 0, 0%, 0; r2: 600, 14.88, 1877, 17.45, 0, 0%, 0; r3: 595, 15.20, 1863, 13.81, 0, 0%, 0

### Small images: `localhost-archive-autonomi-http.js`

| Build | Throughput | CPU s/GB | Peak RSS | req median | req p95 | Requests |
|---|---:|---:|---:|---:|---:|---:|
| musl (current) | 66 MB/s | 122.31 | 236 MB | 55ms | 112ms | 9104 |
| musl + mimalloc | 92 MB/s | 95.30 | 864 MB | 37ms | 92ms | 12648 |
| musl + jemalloc | 93 MB/s | 97.74 | 596 MB | 36ms | 94ms | 12824 |
| glibc (reference) | 79 MB/s | 116.01 | 555 MB | 47ms | 102ms | 10864 |

Per run (round: throughput MB/s, CPU s/GB, peak RSS MB, start load, network fetches, failed, ERROR lines):

- musl (current): r1: 68, 118.15, 232, 14.62, 0, 0%, 0; r2: 66, 122.31, 245, 18.76, 0, 0%, 0; r3: 65, 124.51, 236, 18.33, 0, 0%, 0
- musl + mimalloc: r1: 89, 94.49, 875, 30.19, 0, 0%, 0; r2: 92, 95.30, 864, 32.79, 0, 0%, 0; r3: 92, 98.02, 856, 31.66, 0, 0%, 0
- musl + jemalloc: r1: 93, 95.48, 590, 34.82, 0, 0%, 0; r2: 93, 98.10, 596, 31.41, 0, 0%, 0; r3: 93, 97.74, 606, 26.97, 0, 0%, 0
- glibc (reference): r1: 80, 112.75, 555, 32.26, 0, 0%, 0; r2: 79, 116.01, 545, 31.99, 0, 0%, 0; r3: 78, 116.07, 556, 30.73, 0, 0%, 0

No requests failed in any run, and no AntTP log had ERROR lines.

## Observations

- musl's built-in allocator is the slowest of the four. With jemalloc, throughput rises by 27% for the large videos (519 to 661 MB/s) and by 41% for the small images (66 to 93 MB/s). AntTP's CPU per GB served falls by 14% and 20%, and request medians fall from 1.45s to 1.06s and from 55ms to 36ms.
- mimalloc and jemalloc are within a few percent of each other on throughput and CPU. mimalloc uses about 3% less CPU per GB, but its peak RSS is about 45% higher than jemalloc's (2.6 GB against 1.8 GB for the large videos, and 864 MB against 596 MB for the small images).
- Both beat glibc, the reference, on throughput and CPU. jemalloc's peak RSS is close to glibc's.
- The cost is memory. musl's allocator returns large blocks to the OS straight away, so it has the lowest peak RSS (1.0 GB and 236 MB). jemalloc keeps freed memory in per-thread caches and arenas, which raises peak RSS to about 1.75× for the large videos and 2.5× for the small images. That's in line with glibc, which earlier non-musl builds used.
- The small-image script needs about 7× more CPU per GB than the large videos for every build. That points to per-request overhead rather than the allocator, and might be worth a separate look.

## Decision

The musl release builds (`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`) now use jemalloc as the global allocator, set in `src/main.rs` under `#[cfg(target_env = "musl")]`. Of the two faster allocators it has the lower memory cost, and it keeps the portable static binaries. Other targets (glibc, Windows) keep their system allocators.
