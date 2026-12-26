#!/usr/bin/env python3
"""Question 1's numbers. python3 analyse_q1.py <out dir> <kr events file>..."""
import collections
import gzip
import json
import pathlib
import sys
from datetime import datetime

out = pathlib.Path(sys.argv[1])


def rows(name):
    """The samples are gzipped in the repository, plain right after a run."""
    path = out / name
    text = path.read_text() if path.exists() else gzip.decompress((out / f"{name}.gz").read_bytes()).decode()
    return [json.loads(line) for line in text.splitlines()]

samples, lanes, batches = rows("samples.ndjson"), rows("lane.ndjson"), rows("batches.ndjson")
events = [json.loads(l) for f in sys.argv[2:] for l in open(f) if '"kr-exp"' in l]
at = lambda s: datetime.fromisoformat(s[:19] + "+00:00").timestamp() + float("0" + s[19:].rstrip("Z"))


def cpu(start, end, key):
    """CPU seconds in a window, each boot from zero (its first reading counts in full)."""
    total = 0
    boots = collections.defaultdict(list)
    for s in samples:
        for d in s["sims"].values():
            boots[d["boot"]].append((s["ts"], d[key]))
    for values in boots.values():
        inside = [v for t, v in values if start - 1 <= t <= end + 1]
        before = [v for t, v in values if t < start - 1]
        if inside:
            total += max(inside) - (before[-1] if before else 0)
    return total


def gap(start, end):
    seen = [start] + [s["ts"] for s in samples if start <= s["ts"] <= end] + [end]
    return max(b - a for a, b in zip(seen, seen[1:]))


for b in batches:
    start, end = b["leases"][0]["start"], b["leases"][-1]["end"]
    mine = [e for e in events if start - 1 <= at(e["ts"]) <= end + 1]
    boots = [e["fields"]["boot_ms"] / 1000 for e in mine if e["type"] == "sim_leased"]
    waited = [e["fields"]["waited_ms"] / 1000 for e in mine if e["type"] == "slot_acquired"]
    done = [x for x in lanes if x["label"] == b["batch"]]
    print(json.dumps({
        "batch": b["batch"], "total_s": round(end - start, 1), "queued_s": round(sum(waited), 1),
        "boot_s": [round(x, 1) for x in boots], "exit": [x["exit"] for x in b["leases"]],
        "xcodebuild_s": [round(x["end"] - x["start"], 1) for x in done],
        "case_s": [round(sum(x["case_s"].values()), 1) for x in done],
        "passed": sum(x["passed"] for x in done), "failed": sum((x["failed"] for x in done), []),
        "cpu_s": round(cpu(start, end, "cpu")), "cpu_tree_s": round(cpu(start, end, "cpu_tree")),
        "sampling_gap_s": round(gap(start, end), 1),
        "load": [b["load_before"], b["load_after"]],
    }))
