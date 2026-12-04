"""Chart of the AntTP integrated benchmark: chunk-streamer 0.7.1 vs 0.7.2.

Usage: python3 chart.py <results.tsv> <out.png>
Throughput counts the requested bytes only (0.7.1 overshoots ranged reads), so the
extra bytes 0.7.1 sent are not credited as throughput.
"""
import csv
import statistics
import sys
from collections import defaultdict

import matplotlib
matplotlib.use("Agg")
import matplotlib.pyplot as plt

src, out = sys.argv[1], sys.argv[2]
rows = list(csv.DictReader(open(src), delimiter="\t"))
THREADS = [4, 8, 16]
BINS = [("0.7.1", "0.7.1", "#f47230"), ("local", "0.7.2", "#257de0")]  # validated pair (slots 2, 1)
TEXT, TEXT2, GRID = "#191919", "#666666", "#e6e6e6"

def sel(**kw):
    return [r for r in rows if all(r[k] == str(v) for k, v in kw.items())]

def median(rs, f):
    return statistics.median(f(r) for r in rs)

mbps = lambda r: int(r["expected"]) * 8 / float(r["total_s"]) / 1e6

def overall_mbps(b, t):
    rs = sel(bin=b, threads=t)
    return sum(int(r["expected"]) for r in rs) * 8 / sum(float(r["total_s"]) for r in rs) / 1e6

def total_time(b, t):
    groups = defaultdict(list)
    for r in sel(bin=b, threads=t):
        groups[(r["file"], r["test"])].append(float(r["total_s"]))
    return sum(statistics.median(v) for v in groups.values())

ST, IM = "st-patrick-monument.mp4", "imim-mobile.mp4"
panels = [
    ("Throughput, all requests", "Mbps", overall_mbps, "{:.0f}"),
    ("Full read throughput, 105 MB file", "Mbps", lambda b, t: median(sel(bin=b, threads=t, file=ST, test="full"), mbps), "{:.0f}"),
    ("Full read throughput, 45 MB file", "Mbps", lambda b, t: median(sel(bin=b, threads=t, file=IM, test="full"), mbps), "{:.0f}"),
    ("Total time, all tests (sum of medians)", "seconds", total_time, "{:.0f}"),
    ("Chunk fetches, 105 MB full read", "fetches", lambda b, t: median(sel(bin=b, threads=t, file=ST, test="full"), lambda r: int(r["net_fetches"])), "{:.0f}"),
    ("Chunk fetches, 45 MB full read", "fetches", lambda b, t: median(sel(bin=b, threads=t, file=IM, test="full"), lambda r: int(r["net_fetches"])), "{:.0f}"),
]

wrong = {b: sum(1 for r in sel(bin=b) if r["bytes"] != r["expected"]) for b, _, _ in BINS}
count = {b: len(sel(bin=b)) for b, _, _ in BINS}
rounds = len({r["round"] for r in rows})

plt.rcParams.update({"font.family": "DejaVu Sans", "font.size": 10, "text.color": TEXT,
                     "axes.labelcolor": TEXT2, "xtick.color": TEXT2, "ytick.color": TEXT2})
fig, axes = plt.subplots(2, 3, figsize=(13, 7.6), dpi=150)
fig.patch.set_facecolor("white")
width = 0.36
for ax, (title, unit, fn, fmt) in zip(axes.flat, panels):
    for i, (b, label, colour) in enumerate(BINS):
        xs = [x + (i - 0.5) * (width + 0.02) for x in range(len(THREADS))]  # small gap between paired bars
        vals = [fn(b, t) for t in THREADS]
        bars = ax.bar(xs, vals, width, color=colour, label=label, zorder=2)
        for bar, v in zip(bars, vals):
            ax.annotate(fmt.format(v), (bar.get_x() + bar.get_width() / 2, v), xytext=(0, 3),
                        textcoords="offset points", ha="center", va="bottom", fontsize=9, color=TEXT)
    ax.set_title(title, loc="left", fontsize=11, color=TEXT, pad=10)
    ax.set_xticks(range(len(THREADS)), [f"{t} threads" for t in THREADS])
    ax.set_ylabel(unit)
    ax.set_ylim(0, ax.get_ylim()[1] * 1.15)
    ax.grid(axis="y", color=GRID, linewidth=0.8, zorder=0)
    ax.tick_params(length=0)
    for side in ("top", "right", "left"):
        ax.spines[side].set_visible(False)
    ax.spines["bottom"].set_color("#bdbdbd")

handles, labels = axes.flat[0].get_legend_handles_labels()
fig.legend(handles, [f"chunk-streamer {l}" for l in labels], loc="upper right", ncol=2, frameon=False,
           bbox_to_anchor=(0.99, 0.985))
fig.suptitle("AntTP downloads: chunk-streamer 0.7.1 vs 0.7.2", x=0.01, y=0.985, ha="left", fontsize=14, color=TEXT)
fig.text(0.01, 0.935,
         f"Live Autonomi network, files from an archive, AntTP and ant-core caches minimised; medians of {rounds} rounds, "
         f"{len(rows)} requests. Throughput counts requested bytes only.\n"
         f"Wrong byte count returned: 0.7.1 {wrong['0.7.1']} of {count['0.7.1']} requests, "
         f"0.7.2 {wrong['local']} of {count['local']}. Lower is better for time and fetches.",
         ha="left", va="top", fontsize=9.5, color=TEXT2)
fig.tight_layout(rect=(0, 0, 1, 0.9), h_pad=2.5, w_pad=2.0)
fig.savefig(out, facecolor="white")
print("wrote", out)
for title, unit, fn, fmt in panels:
    print(f"{title:<42}", "  ".join(f"{t:>2}t {fn('0.7.1', t):7.1f} -> {fn('local', t):7.1f}" for t in THREADS))
