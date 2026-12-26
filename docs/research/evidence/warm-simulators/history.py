#!/usr/bin/env python3
"""Question 5: what kr's events say about more simulators at once.

    python3 history.py <events file>...

For each part or item of a named Krill run that passed whole: how long its tests took compared with the median of
the same tests, against how many `sim` slots were held on average meanwhile, and how many tests
failed. `rate` = simulators held / slowdown: work done per second, in simulators that run alone.
"""
import bisect
import collections
import json
import statistics
import sys
from datetime import datetime

at = lambda s: datetime.fromisoformat(s[:19] + "+00:00").timestamp()
events = []
for name in sys.argv[1:]:
    for line in open(name):
        try:
            events.append(json.loads(line))
        except ValueError:
            pass
events.sort(key=lambda e: e["ts"])
held, times, counts, builds, waits = {}, [0], [0], [0], collections.defaultdict(list)
for e in events:
    x = e["fields"]
    if e["type"] == "slot_acquired":
        held[(x["resource"], x["slot"])] = 1
        waits[x["resource"]].append((x.get("waited_ms") or 0) / 1000)
    elif e["type"] == "slot_released":
        held.pop((x.get("resource"), x.get("slot")), None)
    else:
        continue
    times.append(at(e["ts"]))
    counts.append(sum(r == "sim" for r, _ in held))
    builds.append(sum(r == "build" for r, _ in held))


def mean(values, start, end):
    total, t, i = 0.0, start, bisect.bisect(times, start) - 1
    while t < end:
        until = min(end, times[i + 1] if i + 1 < len(times) else end)
        total += values[i] * (until - t)
        t, i = until, i + 1
    return total / max(end - start, 1e-9)


items, normal = [], collections.defaultdict(list)
for e in events:
    x = e["fields"]
    if e["type"] == "item_end" and e.get("project") == "Krill" and x.get("cases"):
        end = at(e["ts"])
        start = end - x["duration_ms"] / 1000
        items.append((mean(counts, start, end), mean(builds, start, end), x))
        for c in x["cases"]:
            if c["outcome"] == "passed" and c["duration_s"] > 3:
                normal[c["id"]].append(c["duration_s"])
rows = collections.defaultdict(lambda: [[], 0, 0])
for sims, _, x in items:
    b = rows[min(8, max(1, round(sims)))]
    for c in x["cases"]:
        b[1] += c["outcome"] == "failed"
        b[2] += c["outcome"] in ("passed", "failed")
        if c["outcome"] == "passed" and len(normal[c["id"]]) >= 3:
            b[0].append(c["duration_s"] / statistics.median(normal[c["id"]]))
print("sims held | tests passed with history | median slowdown | failed/run")
for n, (slow, failed, ran) in sorted(rows.items()):
    m = statistics.median(slow) if slow else None
    print(n, len(slow), m and round(m, 2), f"{failed}/{ran}", sep=" | ")
for r, w in waits.items():
    w.sort()
    print(r, "taken", len(w), "waited over 5 s", sum(x > 5 for x in w), "hours", round(sum(w) / 3600, 1))
