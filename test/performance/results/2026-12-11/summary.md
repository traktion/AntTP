# 2026-12-11: archive k6 runs at several cache sizes

- AntTP 0.27.2, the rolling release `79229f1` (`anttp-linux-x86_64` asset), `-d 8` download threads.
- k6 v0.56.0, `k6 run -u 10 -i 1000 <script>`: 1000 iterations shared by 10 VUs, capped by k6's 10 minute `maxDuration`.
- Each run started a fresh AntTP with an empty cache directory on disk (`~/.cache/anttp-perf`, not tmpfs), so cache warm-up is included.
- Laptop on home office Wi-Fi (5 GHz, about -45 to -51 dBm, power save off), through the house router to the live Autonomi Network.
- Runs were made in table order, one after another. IntelliJ IDEA was open, and the load average climbed between runs because of the previous run's work (see the `# load:` line of each result).
- Archive: `c9f7d82c093dcf47b3647a4a5b9ae64dfda038e5dabf3ff4f1f60ffaff870b5b`.

Cache configs: memory is in slots (one chunk of up to 4 MB each) and disk is in MB. 0 turns that tier off.

| Config  | `--immutable-memory-cache-size` | `--immutable-disk-cache-size` |
|---------|---------------------------------|-------------------------------|
| none    | 0                               | 0                             |
| mem32   | 32                              | 0                             |
| default | 32                              | 1024                          |
| large   | 128                             | 10240                         |

## Throughput

![k6 throughput (data received, MB/s) for each archive run by cache config](throughput-chart.png)

To regenerate it from the k6 JSON exports: `uv run --with matplotlib python3 chart.py . throughput-chart.png` (run from this directory).

## Small images: `localhost-archive-autonomi-http.js` (8 files, about 3.5 MB per iteration)

| Config  | Iterations | Run time | Received  | req median | req p95 | Network chunk fetches | Peak RSS |
|---------|-----------:|---------:|----------:|-----------:|--------:|----------------------:|---------:|
| none    | 240        | 10m14s   | 1.4 MB/s  | 3.13s      | 4.21s   | 2904                  | 270 MB   |
| mem32   | 1000       | 1m02s    | 57 MB/s   | 55ms       | 107ms   | 8                     | 238 MB   |
| default | 1000       | 1m06s    | 53 MB/s   | 61ms       | 121ms   | 8                     | 277 MB   |
| large   | 1000       | 1m32s    | 38 MB/s   | 68ms       | 141ms   | 8                     | 287 MB   |

## Large videos: `localhost-archive-large-autonomi-http.js` (105 MB + 45 MB per iteration)

| Config  | Iterations | Run time | Received  | req median | req p95 | Network chunk fetches | Peak RSS |
|---------|-----------:|---------:|----------:|-----------:|--------:|----------------------:|---------:|
| none    | 270        | 10m20s   | 66 MB/s   | 10.93s     | 18.8s   | 1782                  | 614 MB   |
| mem32   | 420        | 10m09s   | 104 MB/s  | 7.25s      | 10.91s  | 1182                  | 696 MB   |
| default | 780        | 10m02s   | 195 MB/s  | 3.32s      | 8.13s   | 719                   | 1171 MB  |
| large   | 1000       | 6m15s    | 401 MB/s  | 1.79s      | 3.03s   | 43                    | 1079 MB  |

No requests failed in any run, and no AntTP log had ERROR lines.

## Observations

- With no cache, the small images take about 3 s per request, because every request fetches its chunks from the network again (2904 fetches). With any memory cache, the whole small working set fits in a few chunks, so after the first 8 fetches everything is served from memory and runs take about 1 minute.
- For the large videos, the working set (about 150 MB, roughly 40 chunks) is bigger than 32 memory slots, so mem32 keeps evicting and refetching chunks. A 1 GB disk cache roughly doubles throughput again. With 128 memory slots and a 10 GB disk cache, nearly everything is cached after the first pass (43 fetches), and all 1000 iterations finish in about 6 minutes.
- In the `large` config, the small-image run was slower than in mem32 or default, even though it made the same 8 network fetches. Its start-of-run load average was also the highest of the small-image runs (about 16), so this may be leftover load from the previous run, disk cache I/O, or both.
- The disk cache files are sparse. An idle AntTP writes only about 36 KB, but both small-image runs with a disk tier wrote close to the configured capacity (1.1 GB and 8.8 GB, from `du`), even though only 8 chunks (about 32 MB) came from the network. The cause is that foyer's `get_or_fetch` writes the chunk to disk again on every memory or disk hit. See [#281](https://github.com/traktion/AntTP/issues/281).
- The comparison with 2025-04-11 is only loose. Those runs used older non-archive addresses and a different video set (`to-autonomi.mp4` and `newcastle-promenade.mp4` no longer resolve), and they ran on a different network and AntTP version.
