#!/usr/bin/env bash
# Compares AntTP builds (e.g. different global allocators) on fully cached reads (#285).
# For each round, build and script: start a fresh AntTP with a memory-only cache, warm the cache
# with one pass of the script, then measure a fixed-duration k6 run. Build order rotates each round.
#
# Usage: run-allocator-bench.sh <output-dir> <name>=<anttp-binary>...
#   ROUNDS        number of rounds (default 3)
#   SCRIPTS       space-separated k6 scripts (default: both archive scripts)
#   K6_ARGS       measured k6 load arguments (default: -u 10 -d 60s)
#   WARMUP_ARGS   warm-up k6 arguments (default: -u 1 -i 1)
#   MEMORY_SLOTS  immutable memory cache size (default 128); the disk cache is disabled
set -euo pipefail

OUT_DIR=${1:?usage: $0 <output-dir> <name>=<anttp-binary>...}
shift
BUILDS=("$@")
[ ${#BUILDS[@]} -gt 0 ] || { echo "no builds given" >&2; exit 1; }
SRC_DIR=${SRC_DIR:-$(cd "$(dirname "$0")/../../src" && pwd)}
ROUNDS=${ROUNDS:-3}
SCRIPTS=${SCRIPTS:-"localhost-archive-large-autonomi-http.js localhost-archive-autonomi-http.js"}
K6_ARGS=${K6_ARGS:-"-u 10 -d 60s"}
WARMUP_ARGS=${WARMUP_ARGS:-"-u 1 -i 1"}
MEMORY_SLOTS=${MEMORY_SLOTS:-128}
DOWNLOAD_THREADS=${DOWNLOAD_THREADS:-8}
CLK_TCK=$(getconf CLK_TCK)
CACHE_DIR=$(mktemp -d)  # unused with a 0 MB disk cache, but AntTP wants a path
trap 'rm -rf "$CACHE_DIR"' EXIT

mkdir -p "$OUT_DIR"

cpu_ticks() { awk '{print $14 + $15}' "/proc/$1/stat"; }  # utime + stime
network_fetches() { grep -c 'from network - storing' "$1" || true; }

for round in $(seq 1 "$ROUNDS"); do
  n=${#BUILDS[@]}
  for i in $(seq 0 $((n - 1))); do
    IFS== read -r name bin <<< "${BUILDS[$(( (i + round - 1) % n ))]}"
    for script in $SCRIPTS; do
      base="${script%.js}-$name-r$round"
      log="$OUT_DIR/$base.anttp.log"
      anttp_cmd=("$bin" -l 127.0.0.1:18888 --grpc-disabled -d "$DOWNLOAD_THREADS"
                 --immutable-memory-cache-size "$MEMORY_SLOTS" --immutable-disk-cache-size 0 -m "$CACHE_DIR/")
      "${anttp_cmd[@]}" > "$log" 2>&1 &
      pid=$!
      until curl -s -o /dev/null -m 2 http://127.0.0.1:18888/; do sleep 1; done

      # shellcheck disable=SC2086
      k6 run --no-color --quiet $WARMUP_ARGS "$SRC_DIR/$script" > /dev/null 2>&1
      warm_fetches=$(network_fetches "$log")
      load=$(cut -d' ' -f1-3 /proc/loadavg)
      cpu_before=$(cpu_ticks "$pid")
      {
        echo "# date:   $(date -Is)"
        echo "# build:  $name ($(file -b "$bin" | cut -d, -f1-2,4))"
        echo "# anttp:  $("$bin" --version)"
        echo "# k6:     $(k6 version | head -1)"
        echo "# cache:  memory slots=$MEMORY_SLOTS, disk MB=0"
        echo "# load:   $load"
        echo "\$ ${anttp_cmd[*]}"
        echo "\$ k6 run $WARMUP_ARGS $script  # warm-up, output discarded"
        echo "\$ k6 run $K6_ARGS $script"
        # drop k6's per-second progress lines, keeping the final summary
        # shellcheck disable=SC2086
        k6 run --no-color $K6_ARGS --summary-export "$OUT_DIR/$base.json" "$SRC_DIR/$script" 2>&1 \
          | awk '/data_received/{seen=1} { if (!seen && ($0 ~ /^running \(/ || $0 ~ /^default +[\[↓✓✗]/)) next; print }' | cat -s
        cpu_after=$(cpu_ticks "$pid")
        echo
        echo "# anttp cpu seconds (measured run): $(awk -v t=$((cpu_after - cpu_before)) -v hz="$CLK_TCK" 'BEGIN {printf "%.2f", t / hz}')"
        echo "# anttp peak RSS: $(awk '/VmHWM/{print $2, $3}' /proc/$pid/status)"
        echo "# anttp chunks fetched from network (warm-up): $warm_fetches"
        echo "# anttp chunks fetched from network (measured run): $(( $(network_fetches "$log") - warm_fetches ))"
        echo "# anttp log ERROR lines: $(grep -c ' ERROR ' "$log" || true)"
      } > "$OUT_DIR/$base.txt"

      kill "$pid"; wait "$pid" 2>/dev/null || true
      # redact the random app seed AntTP suggests at startup, and home paths
      sed -i -E -e 's/(Try this one: )\[[0-9a-f]+\]/\1[redacted]/' -e "s#$HOME#~#g" "$log" "$OUT_DIR/$base.txt"
      gzip -f "$log"
      echo "done $base"
    done
  done
done
