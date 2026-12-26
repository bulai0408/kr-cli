#!/usr/bin/env python3
"""Question 2: how often a device that was left on would have been used again.

    python3 keep.py <project> <events file>...
    KEEP_ONLY=Krill-Verify python3 keep.py ...   leave only devices of this kind on

Replays the recorded leases by kind of device, in the order they started and as long as they
were held. A lease takes a device that is on if there is one (the one given back last), else it
boots one. A device given back stays on for up to T minutes, and at most K stay on, or as many as
fit into `room` with those in use: the one given back first goes. Leases do not get shorter here,
so the hits are a little too few.
"""
import collections
import json
import os
import re
import sys
from datetime import datetime

project, ONLY = sys.argv[1], os.environ.get("KEEP_ONLY")
at = lambda s: datetime.fromisoformat(s[:19] + "+00:00").timestamp()
open_, leases = {}, []
for name in sys.argv[2:]:
    for line in open(name):
        try:
            e = json.loads(line)
        except ValueError:
            continue
        if e.get("project") != project:
            continue
        x = e["fields"]
        if e["type"] == "sim_leased":
            open_[x["udid"]] = (at(e["ts"]) - (x.get("boot_ms") or 0) / 1000, x["device"])
        elif e["type"] == "sim_released" and x["udid"] in open_:
            start, device = open_.pop(x["udid"])
            kind = re.sub(r"-?\d+$", "", device)
            leases.append((start, at(e["ts"]), kind))
leases.sort()
length = sorted(b - a for a, b, _ in leases)
print("leases", len(leases), "median s", round(length[len(length) // 2]))
events = sorted([(a, 1, k) for a, _, k in leases] + [(b, 0, k) for _, b, k in leases])
active_s = sum(min(1800, b[0] - a[0]) for a, b in zip(events, events[1:]))
print("T min | K | room | hits | % | mean devices left on (while any lease ran within 30 min) | most at once")


def replay(minutes, most, room):
    """`room`: devices in use and devices left on together, or None for no such limit."""
    on, busy, hits, idle_s, peak = [], 0, 0, 0.0, 0  # on: (since, kind), first given back first
    for t, begins, kind in events:
        while on and on[0][0] + minutes * 60 <= t:
            on.pop(0)
            idle_s += minutes * 60
        if begins:
            busy += 1
            same = [d for d in on if d[1] == kind]
            if same:
                on.remove(same[-1])
                idle_s += t - same[-1][0]
                hits += 1
        else:
            busy -= 1
            if ONLY in (None, kind):
                on.append((t, kind))
        while on and (len(on) > most or (room is not None and busy + len(on) > room)):
            idle_s += t - on.pop(0)[0]
        peak = max(peak, len(on))
    print(minutes, most, room or "-", hits, f"{100 * hits / len(leases):.0f}%", round(idle_s / active_s, 2), peak, sep=" | ")


for minutes in (2, 5, 10, 15, 30):
    for most in (1, 2, 4, 8):
        replay(minutes, most, None)
for minutes in (5, 10):
    for room in (1, 2, 5, 6, 8):
        replay(minutes, 8, room)
        replay(minutes, 2, room)
