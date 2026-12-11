# Performance Testing

K6 load tests that fetch files from an archive (a tar with an `archive.tar.idx` index) through a local AntTP, using the live Autonomi Network.

## Scripts

Both scripts read from archive `c9f7d82c093dcf47b3647a4a5b9ae64dfda038e5dabf3ff4f1f60ffaff870b5b`:

- `src/localhost-archive-autonomi-http.js`: 8 small images (about 3.5 MB per iteration).
- `src/localhost-archive-large-autonomi-http.js`: 2 videos, `st-patrick-monument.mp4` (105 MB) and `imim-mobile.mp4` (45 MB).

The older scripts that used non-archive addresses and old public archives have been removed, because those addresses no longer resolve and public archives are no longer supported. Their historical results are still in `results/` (up to 2025-06-30).

To check the files are still available, list the archive with `curl -H 'Accept: application/json' http://localhost:18888/c9f7d82c093dcf47b3647a4a5b9ae64dfda038e5dabf3ff4f1f60ffaff870b5b/`.

## How to run

1. Use the latest release binary. The rolling releases on GitHub are drafts, so `gh release list` shows the newest one first, and "Latest" may be an older tagged version:

   ```
   mkdir -p /tmp/anttp-rel && cd /tmp/anttp-rel
   gh release download <rolling-tag> -R <owner>/anttp -p anttp-linux-x86_64
   chmod +x anttp-linux-x86_64 && ./anttp-linux-x86_64 --version
   ```

2. Check the machine is quiet: no builds, IDE indexing, downloads or other AntTP/ant node instances, and little network traffic (`uptime`, `top`, `free -h`). On Wi-Fi, also check the link quality and that power save is off (`iw dev <iface> link`, `iw dev <iface> get power_save`). Make sure nothing else is listening on port 18888.

3. Create a new dated directory under `results/`, copy in the runner script from the previous run, and run it with the binary:

   ```
   mkdir results/<yyyy-mm-dd> && cp results/2026-12-11/run-archive-cache-bench.sh results/<yyyy-mm-dd>/
   results/<yyyy-mm-dd>/run-archive-cache-bench.sh /tmp/anttp-rel/anttp-linux-x86_64
   ```

   For each cache config and script, the runner:
   - starts a fresh AntTP (`-d 8`, gRPC disabled) with an empty cache directory under `~/.cache/anttp-perf`, so each run starts cold. Don't put the disk cache on `/tmp`, because tmpfs is RAM.
   - runs `k6 run -u 10 -i 1000 <script>`. The 1000 iterations are shared by 10 VUs, and k6 stops the run after its default 10 minute `maxDuration`.
   - writes `<script>-<config>.txt` (AntTP and k6 commands, versions, load, Wi-Fi link, k6 summary, AntTP peak RSS, network chunk fetches and cache reads), a k6 `--summary-export` JSON file, and the gzipped AntTP log.

   You can override the defaults with environment variables: `CONFIGS` (`name:memory_slots:disk_mb ...`, default `none:0:0 mem32:32:0 default:32:1024 large:128:10240`), `SCRIPTS`, `K6_ARGS`, `DOWNLOAD_THREADS` and `CACHE_ROOT`.

4. Write a `summary.md` in the dated directory with a table per script and any notes about the environment, as in `results/2026-12-11/summary.md`. To chart throughput from the k6 JSON exports, copy `chart.py` from the previous run and run `uv run --with matplotlib python3 chart.py . throughput-chart.png` in the new directory. Update the version and date in its title first.

To run one script against an AntTP that is already running:

`cat src/localhost-archive-autonomi-http.js; k6 run -u 10 -i 1000 src/localhost-archive-autonomi-http.js`

## Cache settings

- `--immutable-memory-cache-size` is in slots, and each slot holds one chunk of up to 4 MB. 0 turns the memory tier off.
- `--immutable-disk-cache-size` is in MB. 0 turns the disk tier off.

The release defaults are 32 memory slots and a 1024 MB disk cache. The small image set fits in a few chunks, so any memory cache holds all of it. The large video set is about 150 MB (roughly 40 chunks), which is more than 32 slots, so the disk tier and larger memory sizes make a big difference there. See `results/2026-12-11/summary.md`.

## Results

The localhost results run on a development laptop that reaches the live Autonomi Network over home office Wi-Fi. The connection also carries other traffic, but it is not congested. So these results indicate how AntTP performs on the live network rather than being definitive. Network performance varies from run to run, so compare runs from the same session where you can.

No browser caching is involved. Any caching comes from AntTP's own immutable hybrid cache, with the sizes recorded for each run.

- `results/2026-12-11/`: AntTP 0.27.2, both archive scripts, with no cache, memory only and two hybrid sizes.
- `results/2026-12-04/`: chunk-streamer 0.7.2 benchmark (not k6).
- Earlier directories: k6 runs of the removed non-archive scripts.
