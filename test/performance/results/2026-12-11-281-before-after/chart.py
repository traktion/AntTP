"""Before/after chart for the #281 hybrid cache fix: disk writes, network chunk fetches and throughput.

Usage: uv run --with matplotlib python3 chart.py <results-dir> <out.png>
Reads <results-dir>/{before,after}/<script>-default.{json,txt} written by run-archive-cache-bench.sh.
"""
import json
import os
import re
import sys

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

src, out = sys.argv[1], sys.argv[2]
SCRIPTS = [("localhost-archive-autonomi-http", "Small images"),
           ("localhost-archive-large-autonomi-http", "Large videos")]
BUILDS = [("before", "Before: 0.27.2", "#f47230"),  # validated pair (slots 2, 1)
          ("after", "After: #281 fix", "#257de0")]
TEXT, TEXT2, GRID, AXIS = "#191919", "#666666", "#e7e7e7", "#c2c2c2"


def txt_value(build, script, label):
    with open(os.path.join(src, build, f"{script}-default.txt")) as f:
        return int(re.search(rf"^# anttp {label}: (\d+)", f.read(), re.M).group(1))


def throughput(build, script):
    with open(os.path.join(src, build, f"{script}-default.json")) as f:
        return json.load(f)["metrics"]["data_received"]["rate"] / 1e6


PANELS = [
    ("Disk cache writes (MB)", lambda b, s: txt_value(b, s, "disk write_bytes") / 1e6),
    ("Network chunk fetches", lambda b, s: txt_value(b, s, "chunks fetched from network")),
    ("Throughput (MB/s)", throughput),
]

plt.rcParams.update({"font.size": 11, "text.color": TEXT, "axes.labelcolor": TEXT2,
                     "xtick.color": TEXT2, "ytick.color": TEXT2})
fig, axes = plt.subplots(1, len(PANELS), figsize=(13, 5), dpi=150)
width, gap = 0.38, 0.02
for ax, (title, value) in zip(axes, PANELS):
    for i, (build, label, color) in enumerate(BUILDS):
        offset = (i - 0.5) * (width + gap)
        values = [value(build, script) for script, _ in SCRIPTS]
        bars = ax.bar([c + offset for c in range(len(SCRIPTS))], values, width, color=color, label=label, zorder=2)
        for bar, v in zip(bars, values):
            ax.annotate(f"{v:,.0f}", (bar.get_x() + bar.get_width() / 2, v), xytext=(0, 3),
                        textcoords="offset points", ha="center", va="bottom", fontsize=10, color=TEXT)
    ax.set_title(title, loc="left", fontsize=11, color=TEXT)
    ax.set_xticks(range(len(SCRIPTS)), [label for _, label in SCRIPTS])
    ax.set_ylim(0, ax.get_ylim()[1] * 1.08)  # room for the value labels
    ax.grid(axis="y", color=GRID, linewidth=0.8, zorder=0)
    for side in ("top", "right", "left"):
        ax.spines[side].set_visible(False)
    ax.spines["bottom"].set_color(AXIS)
    ax.tick_params(axis="both", length=0)

fig.suptitle("Hybrid cache fix (#281), default cache (32 memory slots / 1024 MB disk), k6 10 VUs (2026-12-11)",
             x=0.01, ha="left", fontsize=12, color=TEXT)
handles, labels = axes[0].get_legend_handles_labels()
fig.legend(handles, labels, frameon=False, loc="upper left", bbox_to_anchor=(0.005, 0.95), ncol=2)
fig.tight_layout(rect=(0, 0, 1, 0.93))
fig.savefig(out, facecolor="white")
