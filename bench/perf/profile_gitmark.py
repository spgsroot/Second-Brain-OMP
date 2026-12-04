#!/usr/bin/env python3
"""Profile the pinned GitMark cmd_search path without publishing query text.

Input: pinned gitmark.py, private corpus root, labels JSON with only {query}, output path.
Output: aggregate function timings and unprofiled per-call latency. The corpus is synthetic.
"""
import cProfile
import importlib.util
import json
import math
import pstats
import statistics
import sys
import time
from pathlib import Path

script, root, labels_path, out_path = sys.argv[1:5]
labels = json.loads(Path(labels_path).read_text("utf-8"))
queries = [item["query"] for item in labels]

spec = importlib.util.spec_from_file_location("gitmark_profile", script)
module = importlib.util.module_from_spec(spec)
import_start = time.perf_counter()
spec.loader.exec_module(module)
import_ms = (time.perf_counter() - import_start) * 1000
root_path = Path(root)

# One untimed pass so lazy module state is not charged to the profile.
for query in queries:
    module.cmd_search(root_path, query, 5)

wall = []
for _ in range(3):
    for query in queries:
        start = time.perf_counter()
        module.cmd_search(root_path, query, 5)
        wall.append((time.perf_counter() - start) * 1000)

profile = cProfile.Profile()
profile.enable()
for _ in range(2):
    for query in queries:
        module.cmd_search(root_path, query, 5)
profile.disable()
stats = pstats.Stats(profile)
rows = []
for func, (cc, nc, tottime, cumtime, _callers) in stats.stats.items():
    filename, line, name = func
    rows.append(
        {
            "function": f"{Path(filename).name}:{line}:{name}",
            "calls": nc,
            "tottimeMs": round(tottime * 1000, 3),
            "cumtimeMs": round(cumtime * 1000, 3),
        }
    )
rows.sort(key=lambda row: row["cumtimeMs"], reverse=True)


def pct(values, p):
    ordered = sorted(values)
    return ordered[max(0, math.ceil(len(ordered) * p) - 1)]


result = {
    "importMs": round(import_ms, 3),
    "searches": len(queries),
    "unprofiled": {
        "n": len(wall),
        "p50Ms": round(pct(wall, 0.5), 3),
        "p95Ms": round(pct(wall, 0.95), 3),
        "meanMs": round(statistics.fmean(wall), 3),
    },
    "profile": {
        "passes": 2,
        "totalTottimeMs": round(sum(row["tottimeMs"] for row in rows), 3),
        "top": rows[:15],
    },
}
Path(out_path).write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
print(json.dumps({"searches": len(queries), "p50Ms": result["unprofiled"]["p50Ms"]}))
