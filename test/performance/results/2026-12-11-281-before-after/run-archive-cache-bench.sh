#!/usr/bin/env bash
# Runs the archive k6 scripts against AntTP at several immutable cache sizes.
# Each (cache config, script) pair gets a fresh AntTP process and an empty cache directory,
# so every run starts cold and includes cache warm-up.
#
# Usage: run-archive-cache-bench.sh <anttp-binary> [output-dir]
#   CACHE_ROOT  where disk caches go (default ~/.cache/anttp-perf; avoid tmpfs, as it is RAM)
#   CONFIGS     space-separated name:memory_slots:disk_mb (default below)
#   SCRIPTS     space-separated k6 scripts (default: both archive scripts)
#   K6_ARGS     k6 load arguments (default: -u 10 -i 1000, which stops at k6's 10 minute maxDuration)
set -euo pipefail

ANTTP_BIN=${1:?usage: $0 <anttp-binary> [output-dir]}
OUT_DIR=${2:-$(dirname "$0")}
SRC_DIR=${SRC_DIR:-$(cd "$(dirname "$0")/../../src" && pwd)}
CACHE_ROOT=${CACHE_ROOT:-$HOME/.cache/anttp-perf}
CONFIGS=${CONFIGS:-"none:0:0 mem32:32:0 default:32:1024 large:128:10240"}
SCRIPTS=${SCRIPTS:-"localhost-archive-autonomi-http.js localhost-archive-large-autonomi-http.js"}
K6_ARGS=${K6_ARGS:-"-u 10 -i 1000"}
DOWNLOAD_THREADS=${DOWNLOAD_THREADS:-8}
IFACE=$(ip route | awk '/default/ && !iface {iface=$5} END {print iface}')  # no early exit: SIGPIPE would fail pipefail

mkdir -p "$OUT_DIR" "$CACHE_ROOT"

for cfg in $CONFIGS; do
  IFS=: read -r name mem disk <<< "$cfg"
  for script in $SCRIPTS; do
    base="${script%.js}-${name}"
    cache_dir="$CACHE_ROOT/$base/"
    rm -rf "$cache_dir"
    anttp_cmd=("$ANTTP_BIN" -l 127.0.0.1:18888 --grpc-disabled -d "$DOWNLOAD_THREADS"
               --immutable-memory-cache-size "$mem" --immutable-disk-cache-size "$disk" -m "$cache_dir")
    "${anttp_cmd[@]}" > "$OUT_DIR/$base.anttp.log" 2>&1 &
    pid=$!
    until curl -s -o /dev/null -m 2 http://127.0.0.1:18888/; do sleep 1; done

    {
      echo "# date:   $(date -Is)"
      echo "# anttp:  $("$ANTTP_BIN" --version)"
      echo "# k6:     $(k6 version | head -1)"
      echo "# cache:  $name (memory slots=$mem, disk MB=$disk)"
      echo "# load:   $(cut -d' ' -f1-3 /proc/loadavg)"
      echo "# wifi:   $(iw dev "$IFACE" link 2>/dev/null | awk '/freq|signal/{printf "%s ", $0}')"
      echo "\$ ${anttp_cmd[*]}"
      echo "\$ cat $script; k6 run $K6_ARGS $script"
      cat "$SRC_DIR/$script"
      echo
      # drop k6's per-second progress lines, keeping the final summary
      # shellcheck disable=SC2086
      k6 run --no-color $K6_ARGS --summary-export "$OUT_DIR/$base.json" "$SRC_DIR/$script" 2>&1 \
        | awk '/data_received/{seen=1} { if (!seen && ($0 ~ /^running \(/ || $0 ~ /^default +[\[↓✓✗]/)) next; print }' | cat -s
      echo
      echo "# anttp disk write_bytes: $(awk '/write_bytes/{print $2}' /proc/$pid/io)"
      echo "# anttp peak RSS: $(awk '/VmHWM/{print $2, $3}' /proc/$pid/status)"
      # the disk cache files are sparse, so du shows blocks actually written, not the configured capacity
      echo "# anttp disk cache blocks written (du): $(du -sh "$cache_dir" 2>/dev/null | cut -f1)"
      echo "# anttp chunks fetched from network: $(grep -c 'from network - storing' "$OUT_DIR/$base.anttp.log" || true)"
      echo "# anttp chunk reads via hybrid cache: $(grep -c 'retrieved chunk for .* from hybrid cache' "$OUT_DIR/$base.anttp.log" || true)"
      echo "# anttp log ERROR lines: $(grep -c ' ERROR ' "$OUT_DIR/$base.anttp.log" || true)"
    } > "$OUT_DIR/$base.txt"

    kill "$pid"; wait "$pid" 2>/dev/null || true
    rm -rf "$cache_dir"
    # redact the random app seed AntTP suggests at startup when none is given
    sed -i -E 's/(Try this one: )\[[0-9a-f]+\]/\1[redacted]/' "$OUT_DIR/$base.anttp.log"
    gzip -f "$OUT_DIR/$base.anttp.log"
    echo "done $base"
  done
done
