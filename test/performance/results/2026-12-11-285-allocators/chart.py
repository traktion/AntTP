"""Allocator comparison (#285): throughput, AntTP CPU per GB served and peak RSS, fully cached reads.

Usage: uv run --with matplotlib python3 chart.py <results-dir> <out.png>
Reads <results-dir>/<script>-<build>-r<round>.{json,txt} written by run-allocator-bench.sh.
Bars are the median over the rounds; whiskers show the min and max. Also prints markdown tables.
"""
import glob
import json
import os
import re
import statistics
import sys

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

src, out = sys.argv[1], sys.argv[2]
SCRIPTS = [("localhost-archive-large-autonomi-http", "Large videos"),
           ("localhost-archive-autonomi-http", "Small images")]
BUILDS = [("musl", "musl (current)", "#257de0"),  # validated categorical slots 1-4
          ("mimalloc", "musl + mimalloc", "#f47230"),
          ("jemalloc", "musl + jemalloc", "#00b894"),
          ("glibc", "glibc (reference)", "#f2a600")]
TEXT, TEXT2, GRID, AXIS = "#191919", "#666666", "#e7e7e7", "#c2c2c2"


def runs(script, build):
    result = []
    for txt in sorted(glob.glob(os.path.join(src, f"{script}-{build}-r*.txt"))):
        with open(txt) as f:
            t = f.read()
        with open(txt[:-4] + ".json") as f:
            m = json.load(f)["metrics"]
        received_gb = m["data_received"]["count"] / 1e9
        cpu = float(re.search(r"^# anttp cpu seconds \(measured run\): ([\d.]+)", t, re.M).group(1))
        result.append({
            "round": re.search(r"-r(\d+)\.txt$", txt).group(1),
            "throughput": m["data_received"]["rate"] / 1e6,
            "cpu_per_gb": cpu / received_gb,
            "rss": int(re.search(r"^# anttp peak RSS: (\d+) kB", t, re.M).group(1)) / 1024,
            "med": m["http_req_duration"]["med"],
            "p95": m["http_req_duration"]["p(95)"],
            "reqs": m["http_reqs"]["count"],
            "failed": m["http_req_failed"]["value"],
            "load": float(re.search(r"^# load:\s+([\d.]+)", t, re.M).group(1)),
            "net": int(re.search(r"^# anttp chunks fetched from network \(measured run\): (-?\d+)", t, re.M).group(1)),
            "errors": int(re.search(r"^# anttp log ERROR lines: (\d+)", t, re.M).group(1)),
        })
    return result


DATA = {(s, b): runs(s, b) for s, _ in SCRIPTS for b, _, _ in BUILDS}


def ms(v):
    return f"{v / 1000:.2f}s" if v >= 1000 else f"{v:.0f}ms"


for script, title in SCRIPTS:
    print(f"\n### {title}: `{script}.js`\n")
    print("| Build | Throughput | CPU s/GB | Peak RSS | req median | req p95 | Requests |")
    print("|---|---:|---:|---:|---:|---:|---:|")
    for build, label, _ in BUILDS:
        r = DATA[(script, build)]
        if not r:
            continue
        med = {k: statistics.median(x[k] for x in r) for k in ("throughput", "cpu_per_gb", "rss", "med", "p95", "reqs")}
        print(f"| {label} | {med['throughput']:.0f} MB/s | {med['cpu_per_gb']:.2f} | {med['rss']:.0f} MB "
              f"| {ms(med['med'])} | {ms(med['p95'])} | {med['reqs']:.0f} |")
    print("\nPer run (round: throughput MB/s, CPU s/GB, peak RSS MB, start load, network fetches, failed, ERROR lines):\n")
    for build, label, _ in BUILDS:
        cells = [f"r{x['round']}: {x['throughput']:.0f}, {x['cpu_per_gb']:.2f}, {x['rss']:.0f}, {x['load']:.2f}, "
                 f"{x['net']}, {x['failed']:.0%}, {x['errors']}" for x in DATA[(script, build)]]
        print(f"- {label}: " + "; ".join(cells))

PANELS = [("Throughput (MB/s, higher is better)", "throughput", "{:,.0f}"),
          ("AntTP CPU seconds per GB served (lower is better)", "cpu_per_gb", "{:.2f}"),
          ("AntTP peak RSS (MB, lower is better)", "rss", "{:,.0f}")]

plt.rcParams.update({"font.size": 11, "text.color": TEXT, "axes.labelcolor": TEXT2,
                     "xtick.color": TEXT2, "ytick.color": TEXT2})
fig, axes = plt.subplots(1, len(PANELS), figsize=(16, 5.5), dpi=150)
n = len(BUILDS)
width, gap = 0.19, 0.02
for ax, (title, key, fmt) in zip(axes, PANELS):
    for i, (build, label, color) in enumerate(BUILDS):
        offset = (i - (n - 1) / 2) * (width + gap)
        xs, meds, lo, hi = [], [], [], []
        for c, (script, _) in enumerate(SCRIPTS):
            vals = [x[key] for x in DATA[(script, build)]]
            if not vals:
                continue
            m = statistics.median(vals)
            xs.append(c + offset); meds.append(m); lo.append(m - min(vals)); hi.append(max(vals) - m)
        bars = ax.bar(xs, meds, width, color=color, label=label, zorder=2)
        ax.errorbar(xs, meds, yerr=[lo, hi], fmt="none", ecolor=TEXT2, elinewidth=1, capsize=2, zorder=3)
        for bar, v, h in zip(bars, meds, hi):
            ax.annotate(fmt.format(v), (bar.get_x() + bar.get_width() / 2, v + h), xytext=(0, 3),
                        textcoords="offset points", ha="center", va="bottom", fontsize=8.5, color=TEXT)
    ax.set_title(title, loc="left", fontsize=11, color=TEXT)
    ax.set_xticks(range(len(SCRIPTS)), [label for _, label in SCRIPTS])
    ax.set_ylim(0, ax.get_ylim()[1] * 1.08)  # room for the value labels
    ax.grid(axis="y", color=GRID, linewidth=0.8, zorder=0)
    for side in ("top", "right", "left"):
        ax.spines[side].set_visible(False)
    ax.spines["bottom"].set_color(AXIS)
    ax.tick_params(axis="both", length=0)

fig.suptitle("Global allocator comparison (#285): fully cached reads, memory-only cache, k6 10 VUs for 60s, "
             "median of 3 runs (whiskers: min/max)", x=0.01, ha="left", fontsize=12, color=TEXT)
handles, labels = axes[0].get_legend_handles_labels()
fig.legend(handles, labels, frameon=False, loc="upper left", bbox_to_anchor=(0.005, 0.95), ncol=n)
fig.tight_layout(rect=(0, 0, 1, 0.91))
fig.savefig(out, facecolor="white")
