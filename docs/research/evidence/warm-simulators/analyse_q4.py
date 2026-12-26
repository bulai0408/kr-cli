#!/usr/bin/env python3
"""Question 4's numbers. python3 analyse_q4.py <out dir>"""
import collections
import gzip
import json
import pathlib
import statistics
import sys
from datetime import datetime

out = pathlib.Path(sys.argv[1])


def rows(name):
    """The samples are gzipped in the repository, plain right after a run."""
    path = out / name
    text = path.read_text() if path.exists() else gzip.decompress((out / f"{name}.gz").read_bytes()).decode()
    return [json.loads(line) for line in text.splitlines()]

samples, lanes, rounds = rows("samples.ndjson"), rows("lane.ndjson"), rows("rounds.ndjson")
by = collections.defaultdict(list)
for r in rounds:
    start, end = r["start"], r["start"] + r["total_s"]
    last = {}
    for s in samples:
        if start - 1 <= s["ts"] <= end + 5:
            for d in s["sims"].values():
                last[d["boot"]] = d["cpu"]
    inside = [s for s in samples if start <= s["ts"] <= end]
    mine = [x for x in lanes if x["label"].rsplit("-", 1)[0] == r["round"]]
    before = [datetime.fromisoformat(x["first_suite"]).timestamp() - x["start"] for x in mine if x["first_suite"]]
    lane_end = [x["end"] for x in r["leases"]]
    row = {
        "round": r["round"], "total_s": r["total_s"], "jobs": len(mine),
        "failed": sum(x["exit"] != 0 for x in mine), "boots": len(r["leases"]),
        "cpu_s": round(sum(last.values())),
        "before_first_test_s": round(statistics.median(before)), "longest": round(max(before)),
        "tests_s": round(sum(sum(x["case_s"].values()) for x in mine)),
        "reset_s": [x["reset_s"] for x in mine if x["reset"]],
        "shut_down_instead": sum(x["reset"] == "shut down instead" for x in mine),
        "others_mean": round(statistics.mean(s["others"]["n"] for s in inside), 1) if inside else None,
        "load": [r["load_before"], r["load_after"]],
        "swap_max": max((float(s["swap"].rstrip("M")) for s in inside if s.get("swap")), default=None),
        "warn": f"{sum(s.get('pressure') == 2 for s in inside)}/{sum('pressure' in s for s in inside)}",
        "gap_s": round(max((b["ts"] - a["ts"] for a, b in zip(inside, inside[1:])), default=0), 1),
        "peak_gb": round(max((sum(d["gb"] for d in s["sims"].values()) for s in inside), default=0), 1),
    }
    print(json.dumps(row))
    by[r["round"].split("-")[1]].append(row)
for mode, group in sorted(by.items()):
    t = [g["total_s"] for g in group]
    print(mode, "total", t, "mean", round(statistics.mean(t)), "cpu", [g["cpu_s"] for g in group],
          "failed", sum(g["failed"] for g in group), "of", sum(g["jobs"] for g in group))
