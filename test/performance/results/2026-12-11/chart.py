"""Bar chart of k6 throughput (data received, MB/s) for each archive run.

Usage: uv run --with matplotlib python3 chart.py <results-dir> <out.png>
Reads the k6 --summary-export JSON files written by run-archive-cache-bench.sh.
"""
import json
import os
import sys

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

src, out = sys.argv[1], sys.argv[2]
CONFIGS = [("none", "none\n0 / 0"), ("mem32", "mem32\n32 / 0"),
           ("default", "default\n32 / 1024"), ("large", "large\n128 / 10240")]
SCRIPTS = [("localhost-archive-autonomi-http", "Small images (8 files, 3.5 MB)", "#257de0"),  # slot 1
           ("localhost-archive-large-autonomi-http", "Large videos (2 files, 150 MB)", "#f47230")]  # slot 2
TEXT, TEXT2, GRID, AXIS = "#191919", "#666666", "#e7e7e7", "#c2c2c2"


def mbps(script, config):
    with open(os.path.join(src, f"{script}-{config}.json")) as f:
        return json.load(f)["metrics"]["data_received"]["rate"] / 1e6


plt.rcParams.update({"font.size": 11, "text.color": TEXT, "axes.labelcolor": TEXT2,
                     "xtick.color": TEXT2, "ytick.color": TEXT2})
fig, ax = plt.subplots(figsize=(10, 5.8), dpi=150)
width, gap = 0.38, 0.02
for i, (script, label, color) in enumerate(SCRIPTS):
    offset = (i - 0.5) * (width + gap)
    xs = [c + offset for c in range(len(CONFIGS))]
    values = [mbps(script, config) for config, _ in CONFIGS]
    bars = ax.bar(xs, values, width, color=color, label=label, zorder=2)
    for bar, v in zip(bars, values):
        ax.annotate(f"{v:.1f}" if v < 10 else f"{v:.0f}", (bar.get_x() + bar.get_width() / 2, v),
                    xytext=(0, 3), textcoords="offset points", ha="center", va="bottom",
                    fontsize=10, color=TEXT)

ax.set_xticks(range(len(CONFIGS)), [label for _, label in CONFIGS])
ax.set_xlabel("Cache config (memory slots / disk MB)")
ax.set_ylabel("Throughput, data received (MB/s)")
ax.set_title("AntTP 0.27.2 archive k6 runs, 10 VUs, home office Wi-Fi (2026-12-11)",
             loc="left", fontsize=12, color=TEXT, pad=30)
ax.grid(axis="y", color=GRID, linewidth=0.8, zorder=0)
for side in ("top", "right", "left"):
    ax.spines[side].set_visible(False)
ax.spines["bottom"].set_color(AXIS)
ax.tick_params(axis="both", length=0)
ax.set_ylim(0, ax.get_ylim()[1] * 1.04)  # room for the value labels
ax.legend(frameon=False, loc="lower left", bbox_to_anchor=(0, 1.0), ncol=2, borderaxespad=0.2)
fig.tight_layout()
fig.savefig(out, facecolor="white")
