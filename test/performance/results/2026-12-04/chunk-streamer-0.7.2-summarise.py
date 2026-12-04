"""Summarise bench/results.tsv: medians per (file, test, threads, bin), plus correctness."""
import csv
import statistics
import sys
from collections import defaultdict

path = sys.argv[1]
rows = list(csv.DictReader(open(path), delimiter="\t"))
groups = defaultdict(list)
wrong = defaultdict(int)
for r in rows:
    key = (r["file"].split(".")[0].replace("-monument", "").replace("-mobile", ""), r["test"], int(r["threads"]), r["bin"])
    groups[key].append(r)
    if r["bytes"] != r["expected"]:
        wrong[r["bin"]] += 1

def med(rs, k):
    return statistics.median(float(r[k]) for r in rs)

print(f"rows: {len(rows)}; wrong byte counts: " + ", ".join(f"{b}={wrong[b]}" for b in ("0.7.1", "local")))
print(f"{'file':<12}{'test':<12}{'thr':>4} | {'0.7.1 total':>11} {'local total':>11} {'change':>7} | {'0.7.1 ttfb':>10} {'local ttfb':>10} | {'fetch 0.7.1':>11} {'fetch local':>11} | {'bytes 0.7.1':>11} {'local':>9} | n")
keys = sorted({k[:3] for k in groups}, key=lambda k: (k[0], ["full", "2chunks", "1M-6M", "mid40M", "tail1M", "small", "full-repeat"].index(k[1]), k[2]))
totals = defaultdict(lambda: [0.0, 0.0])
for f, t, th in keys:
    a, b = groups.get((f, t, th, "0.7.1"), []), groups.get((f, t, th, "local"), [])
    if not a or not b:
        continue
    ta, tb = med(a, "total_s"), med(b, "total_s")
    totals[th][0] += ta
    totals[th][1] += tb
    print(f"{f:<12}{t:<12}{th:>4} | {ta:>10.2f}s {tb:>10.2f}s {(tb - ta) / ta * 100:>+6.0f}% | {med(a, 'ttfb_s'):>9.2f}s {med(b, 'ttfb_s'):>9.2f}s | "
          f"{med(a, 'net_fetches'):>11.0f} {med(b, 'net_fetches'):>11.0f} | {int(med(a, 'bytes')):>11} {int(med(b, 'bytes')):>9} | {len(a)}/{len(b)}")
print()
for th, (ta, tb) in sorted(totals.items()):
    print(f"sum of median totals, {th:>2} threads: 0.7.1 {ta:7.1f}s  local {tb:7.1f}s  ({(tb - ta) / ta * 100:+.0f}%)")
