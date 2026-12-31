# Performance & Caching

AntTP caches immutable data (chunks, and the archives and data maps made from them) so that repeated reads don't go back to the Autonomi Network. This page explains how the caches fit together, how to size them, and what the benchmarks in [#254](https://github.com/traktion/AntTP/issues/254) measured.

## Summary

*   **One cache is in charge:** AntTP's hybrid cache ([foyer](https://github.com/foyer-rs/foyer)), held in memory and on disk. ant-core's own in-memory chunk cache is cut down to its minimum (1 chunk) by default, so chunks aren't held in memory twice.
*   **A cache hit is about 100 times faster than a network read.** In the benchmarks, a 45 MB file took 0.11–0.13 s from cache, against 14–28 s from the network.
*   **The hybrid cache keeps its contents when AntTP disconnects from the network while idle.** ant-core's cache is dropped with the client, so the first read afterwards goes back to the network: about 20–24 s, against 0.11–0.13 s.
*   **Memory use stays within AntTP's settings.** ant-core's default cache (1,024 chunks, up to about 4 GB) isn't limited by any AntTP option.
*   **Both caches serve hits equally fast** (0.11–0.14 s for 45 MB). So the reasons to use the hybrid cache are memory use and keeping data across idle disconnects, not speed.

## How Caching Works

| Layer | Option | Holds | Survives an idle disconnect? |
| :--- | :--- | :--- | :--- |
| Decoded archive index cache, memory | Sized automatically from `--immutable-memory-cache-size` (2 MB per slot, default 64 MB; `0` disables) | Decoded archive indexes (`Arc<Archive>`), bounded by size in bytes so repeated requests for files in large archives don't re-decode or copy the index | Yes (serialised copy stays in the hybrid cache across restarts) |
| Hybrid cache, memory | `--immutable-memory-cache-size` (slots, default `32`) | Chunks, serialised archive indexes, and pointer and name lookups. A slot holds one entry: a chunk is up to 4 MB. | Yes |
| Hybrid cache, disk | `--immutable-disk-cache-size` (MB, default `1024`) | The same entries, on disk in `--map-cache-directory` | Yes, and across restarts |
| ant-core chunk cache | `--ant-core-chunk-cache-size` (chunks, default `1`) | Chunks fetched by the ant-core client | No: it is dropped with the client |

The ant-core client is created when it's first needed. After `--idle-disconnect` seconds without requests (default `30`), the client is dropped to free CPU and memory, and ant-core's cache goes with it.

### Reading a chunk

Every chunk read goes through the hybrid cache. The network is only used on a miss.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Memory as Hybrid Cache (memory)
    participant Disk as Hybrid Cache (disk)
    participant AntCore as ant-core Client
    participant Autonomi

    Client->>AntTP: GET /[ADDRESS]/[FILE]
    AntTP->>Memory: Get chunk
    alt Memory hit
        Memory-->>AntTP: Chunk
    else Memory miss
        AntTP->>Disk: Get chunk
        alt Disk hit
            Disk-->>AntTP: Chunk
        else Disk miss
            AntTP->>AntCore: Connect (if idle-disconnected), then get chunk
            AntCore->>Autonomi: Fetch chunk from closest peers
            Autonomi-->>AntCore: Chunk
            AntCore-->>AntTP: Chunk
            AntTP->>Memory: Insert chunk
            AntTP->>Disk: Insert chunk
        end
    end
    AntTP-->>Client: Data
```

### Streaming a file

A file is made of a data map and the chunks it lists. AntTP reads up to `--download-threads` chunks at once, each through the path above, and streams them to the client in order. Range requests only read the chunks that cover the range.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Cache as Hybrid Cache
    participant Autonomi

    Client->>AntTP: GET /[ADDRESS] (Range: bytes=X-Y)
    AntTP->>Cache: Get data map chunk
    Cache-->>AntTP: Data map (from cache, or fetched on a miss)
    par Up to download-threads chunks at once
        AntTP->>Cache: Get chunk 1
        Cache-->>AntTP: Chunk 1 (a hit, or fetched from Autonomi on a miss)
    and
        AntTP->>Cache: Get chunk 2
        Cache-->>AntTP: Chunk 2 (a hit, or fetched from Autonomi on a miss)
    end
    AntTP-->>Client: Stream bytes X-Y in order
```

### After an idle disconnect

The hybrid cache lives outside the ant-core client, so data cached before an idle disconnect can still be served without reconnecting.

```mermaid
sequenceDiagram
    participant Client
    participant AntTP
    participant Cache as Hybrid Cache
    participant AntCore as ant-core Client
    participant Autonomi

    Client->>AntTP: GET /[ADDRESS]
    AntTP->>AntCore: Connect and fetch chunks
    AntCore->>Autonomi: Fetch chunks
    AntTP->>Cache: Insert chunks
    AntTP-->>Client: Data
    Note over AntTP,AntCore: No requests for --idle-disconnect seconds
    AntTP->>AntCore: Drop client (ant-core's chunk cache is freed)
    Client->>AntTP: GET /[ADDRESS] again
    AntTP->>Cache: Get chunks
    Cache-->>AntTP: Chunks (hits, no reconnect needed)
    AntTP-->>Client: Data
```

## Disk cache wipes on upgrade

The disk cache is kept across restarts and most upgrades. When a release must start from an empty disk cache, for example because an earlier version could cache bad data, AntTP wipes it the first time the new version starts, and logs that it did.

AntTP records the cache's generation in `.anttp-cache-generation` in `--map-cache-directory`. If it is missing or invalid, or differs from the generation built into AntTP, the cache files are deleted. Other files in the directory are kept. Nothing is checked or deleted while the disk cache is disabled (`--immutable-disk-cache-size 0`).

If the check or the wipe fails, for example because AntTP can't delete files in the directory, AntTP logs an error and runs without the disk cache until it is restarted. Data stored with `x-store-type: disk` is then only kept in memory.

A wipe also deletes data stored with `x-store-type: disk`, which has no copy on the network. Keep your own copy of anything you can't recreate.

## Uploading Changes

AntTP remembers which chunks are on the network, because it stored them or read them from there. Uploading them again skips them, without looking them up or getting quotes. So when a file is added to a large archive, only the chunks that changed are uploaded: usually 7, however large the archive is, plus those of the new file.

*   **Small archives:** all of an archive under about 12 MB changes, as it only has 3 chunks of content.
*   **Deleting a file:** everything after it in the archive moves, so most of those chunks change.
*   **Staged data:** data stored with `x-store-type: disk` isn't taken to be on the network, so publishing it uploads every chunk that isn't already there.

This is kept in the disk cache for `--stored-chunk-expiry` days (30 by default). If it has been evicted or wiped, there is no disk cache, or the list of bootstrap peers has changed, AntTP asks the network about each chunk again.

If AntTP tries to read a chunk and the network doesn't have it, the chunk is forgotten, so uploading the data again stores it, and pays for it. A chunk that is still in the local cache isn't read from the network, so its loss isn't noticed. To check every chunk of an upload, restart with `--stored-chunk-expiry 0` and upload the data again. Do this too if a test network was reset but has the same bootstrap peers.

## Tuning

*   **Memory cache size (`--immutable-memory-cache-size`):** each slot holds up to one 4 MB chunk, and also adds 2 MB to the separate memory-only decoded archive index cache (64 MB at the default of 32 slots). Allow for slots × 4 MB of chunk memory plus the decoded archive index budget and streaming buffers (see peak memory below). If you often re-read media, size it to hold the files you re-read most. Both memory caches evict the least frequently used entries (LFU), which held up well under seeking in the benchmarks.
*   **Shards:** the memory cache is split into shards so concurrent reads don't contend. AntTP uses up to one shard per download thread, but keeps at least 8 slots in each shard. Each shard gets an equal share of the slots, and with too many small shards a file's chunks would push each other out.
*   **Disk cache size (`--immutable-disk-cache-size`):** a cheap way to keep a large working set across idle disconnects and restarts.
*   **Turning caching off:** `--immutable-memory-cache-size 0 --immutable-disk-cache-size 0` turns the hybrid cache off, which is useful for measuring network performance. Data stored with `x-store-type: disk` isn't kept in this mode. ant-core keeps at least 1 chunk, because `--ant-core-chunk-cache-size 0` means its default of 1,024 rather than off.
*   **ant-core chunk cache (`--ant-core-chunk-cache-size`):** leave it at `1`. Raising it duplicates chunks the hybrid cache already holds.
*   **Download threads (`--download-threads`):** more threads speed up cold reads up to the limits of your network. In the benchmarks, 4–8 worked best on a home network, and 16 was limited by the router.

## Benchmark Results

The results below are from round 3 of [#254](https://github.com/traktion/AntTP/issues/254), run on 2026-12-09.

### Setup

*   Release build. Requests went straight to AntTP at `127.0.0.1:<port>` using `curl`. Each run started a fresh AntTP with an empty cache.
*   Test files from tarchive `c9f7d82c093dcf47b3647a4a5b9ae64dfda038e5dabf3ff4f1f60ffaff870b5b`:
    *   `imim-mobile.mp4`: 45 MB, about 11 chunks
    *   `imim-impossible-futures-pitch.mp4`: 115 MB, about 28 chunks
    *   `st-patrick-monument.mp4`: 105 MB, about 26 chunks
*   Configurations (the disk cache was `0` in all of them):
    *   **hybrid:** memory cache 32 slots (or 16), ant-core cache 1
    *   **ant-core:** hybrid cache off, ant-core cache 1,024 (or 16)
    *   **no cache:** hybrid cache off, ant-core cache 1
*   The connection was home Wi-Fi with variable throughput, and each run was done once. Network-bound timings (cold reads, passes over files) vary a lot, and 16-thread timings were limited by the router. Cache-hit timings, fetch counts and memory use are the reliable comparisons.

### Cache hits (45 MB file, cold read then 5 full and 5 ranged reads)

| Threads | Configuration | Cold read | Warm full read | Warm 1 MB range | Peak memory |
| :--- | :--- | :--- | :--- | :--- | :--- |
| 4 | hybrid | 13.7 s | **0.125 s** | **39 ms** | 619 MB |
| 4 | ant-core | 13.0 s | 0.132 s | 51 ms | 649 MB |
| 4 | no cache | 17.3 s | 14.3 s | 3.29 s | 235 MB |
| 8 | hybrid | 12.9 s | **0.112 s** | **40 ms** | 823 MB |
| 8 | ant-core | 11.3 s | 0.135 s | 51 ms | 824 MB |
| 8 | no cache | 27.5 s | 27.6 s | 5.43 s | 267 MB |
| 16 | hybrid | 16.7 s | **0.107 s** | **41 ms** | 1,101 MB |
| 16 | ant-core | 10.8 s | 0.129 s | 51 ms | 1,106 MB |
| 16 | no cache | 20.2 s | 14.8 s | 6.28 s | 250 MB |

Both caches serve hits at about the same speed. A hit is more than 100 times faster than reading from the network for a full read, and 80 to 150 times faster for a 1 MB range. Peak memory here is mostly streaming buffers, which grow with the number of download threads.

### Re-read after an idle disconnect (`--idle-disconnect 15`, then a 30 s wait)

| Threads | hybrid | ant-core |
| :--- | :--- | :--- |
| 4 | **0.13 s** | 19.6 s |
| 8 | **0.11 s** | 23.9 s |
| 16 | **0.11 s** | 24.3 s |

### Memory with default sizes (3 files, about 65 chunks, each read twice)

| Threads | Configuration | Peak memory | Second pass |
| :--- | :--- | :--- | :--- |
| 4 | hybrid (32 slots) | **352 MB** | 59 s |
| 4 | ant-core (1,024 chunks) | 571 MB | **0.5 s** |
| 8 | hybrid (32 slots) | **435 MB** | 69 s |
| 8 | ant-core (1,024 chunks) | 719 MB | **0.6 s** |
| 16 | hybrid (32 slots) | **544 MB** | 82 s |
| 16 | ant-core (1,024 chunks) | 875 MB | **0.5 s** |

ant-core's default holds the whole 270 MB working set. That is 30 times the hybrid cache's default number of slots, outside AntTP's settings, and costs 60% more memory. To get the same result with the hybrid cache, raise `--immutable-memory-cache-size` (for example to 128) or use the disk cache.

### Same budget of 16 chunks each

| Threads | Configuration | 115 MB file read 3 times: network fetches, peak memory | 50 random 4 MB seeks: network fetches, total time |
| :--- | :--- | :--- | :--- |
| 4 | hybrid | **90**, **247 MB** | **90**, 101 s |
| 4 | ant-core | ≤ 103, 278 MB | ≤ 145, 107 s |
| 8 | hybrid | **88**, 333 MB | **90**, 100 s |
| 8 | ant-core | ≤ 103, 312 MB | ≤ 140, 114 s |
| 16 | hybrid | **77**, 474 MB | **87**, 144 s |
| 16 | ant-core | ≤ 96, 507 MB | ≤ 141, 91 s |

The ant-core counts are upper bounds. ant-core doesn't log every network fetch, so they also include concurrent reads of the same chunk that shared one fetch. The hybrid cache counts are exact.

[<< Previous](configuration.md) | [Up](../README.md) | [Next >>](archive.md)
