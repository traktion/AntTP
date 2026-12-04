#!/usr/bin/env bash
# Integrated AntTP benchmark: chunk-streamer 0.7.1 (crates.io) vs local (issue #7 fix).
# Usage: bench.sh <rounds> <threads...>
# Both binaries are built with ant-core's chunk cache at its minimum (ChunkCache::new(1), see
# AntTP #254) and run with AntTP's caches at 0, so chunks are fetched from the network on each read.
# One AntTP process per (round, threads, binary) keeps a stable set of peer connections for the
# whole test set. The binary order alternates per round. The last test repeats the first full
# read of imim-mobile.mp4: matching net_fetches show the caches are effectively off.
set -u
S=/tmp/claude-1000/s/412614363703/scratchpad
OUT=$S/bench
mkdir -p $OUT/logs $OUT/cache
ROUNDS=${1:-1}; shift
THREADS=${@:-4 8 16}
BASE=http://127.0.0.1:18888
ARCHIVE=c9f7d82c093dcf47b3647a4a5b9ae64dfda038e5dabf3ff4f1f60ffaff870b5b
WARMUP=1_bogEVpJvgx_gMHQoHMoSLg.jpeg
RESULTS=$OUT/results.tsv
[ -f $RESULTS ] || printf "round\tbin\tthreads\tfile\ttest\trange\tcode\tttfb_s\ttotal_s\tbytes\texpected\tnet_fetches\tsha256\n" > $RESULTS

# file test range expected
TESTS="imim-mobile.mp4 full full 45415184
st-patrick-monument.mp4 full full 105008246
st-patrick-monument.mp4 2chunks 0-4194304 4194305
st-patrick-monument.mp4 1M-6M 1000000-6000000 5000001
st-patrick-monument.mp4 mid40M 20000000-59999999 40000000
st-patrick-monument.mp4 tail1M 103959670-105008245 1048576
st-patrick-monument.mp4 small 100-200 101
imim-mobile.mp4 2chunks 0-4194304 4194305
imim-mobile.mp4 1M-6M 1000000-6000000 5000001
imim-mobile.mp4 tail1M 44366608-45415183 1048576
imim-mobile.mp4 full-repeat full 45415184"

LOG=""
start() { # bin threads tag
  pkill -f "$S/bin/anttp-" 2>/dev/null; sleep 2
  LOG=$OUT/logs/$3.log
  $S/bin/anttp-$1 --listen-address 127.0.0.1:18888 --https-listen-address 127.0.0.1:18889 --grpc-listen-address 127.0.0.1:18887 \
    --download-threads $2 --immutable-disk-cache-size 0 --immutable-memory-cache-size 0 --map-cache-directory $OUT/cache/ \
    --grpc-disabled --mcp-tools-disabled --uploads-disabled > $LOG 2>&1 &
  # ready when the warm-up file is served (AntTP rejects a 0-0 range, #255, so fetch it whole)
  for i in $(seq 1 90); do
    code=$(curl -s -o /dev/null -m 60 -w '%{http_code}' "$BASE/$ARCHIVE/$WARMUP")
    [ "$code" = "200" ] && return 0
    sleep 2
  done
  echo "AntTP $1 -d $2 did not become ready" >&2; return 1
}

net_fetches() { grep -c "from network - storing" $LOG; }

for r in $(seq 1 $ROUNDS); do
  if [ $((r % 2)) -eq 1 ]; then BINS="0.7.1 local"; else BINS="local 0.7.1"; fi
  for t in $THREADS; do
    for bin in $BINS; do
      start $bin $t "r$r-$bin-$t" || continue
      while read -r file test range expected; do
        before=$(net_fetches)
        args=(-s -o $OUT/body.bin -m 900 -w '%{http_code}\t%{time_starttransfer}\t%{time_total}\t%{size_download}')
        [ "$range" != "full" ] && args+=(-r "$range")
        w=$(curl "${args[@]}" "$BASE/$ARCHIVE/$file")
        sleep 1 # let in-flight fetches finish and log
        fetches=$(( $(net_fetches) - before ))
        sha=$(sha256sum $OUT/body.bin | cut -c1-16)
        printf "%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n" $r $bin $t $file $test $range "$w" $expected $fetches $sha | tee -a $RESULTS
      done <<< "$TESTS"
    done
  done
done
pkill -f "$S/bin/anttp-" 2>/dev/null
echo DONE
