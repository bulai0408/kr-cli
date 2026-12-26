#!/usr/bin/env python3
"""Round 2 of step 0 against what ADR 0037 says. python3 analyse_round2.py <rows.ndjson> [<sanitised copy>]"""
import collections
import json
import re
import statistics
import sys

HITS, RETURNS, USED_S = 0.67 * 706, 706, 76 * 3600  # the replay of two days of leases, 10 minutes

rows = [json.loads(x) for x in open(sys.argv[1], encoding="utf-8")]
if len(sys.argv) > 2:
    with open(sys.argv[2], "w", encoding="utf-8") as f:
        for r in rows:
            if (r.get("read") or {}).get("pasteboard", "left") != "left":  # the Mac's clipboard, which Device Hub copies into devices
                r["read"]["pasteboard"] = "<other text>"
            f.write(re.sub(r"/Users/[^/\"]+/[^\" ]*", "<path>", json.dumps(r, ensure_ascii=False)) + "\n")
mean = statistics.mean
shares = [r for r in rows if r["kind"] == "share" and not r.get("again")]
tried = [r for r in shares if "reset_s" in r]
how = collections.Counter(r["how"] for r in shares)
late = [r for r in tried if r["how"] == "over the limit"]
valid = [r for r in tried if r["how"] == "reset" and r["made"]]
failed = [r for r in valid if r["real"]["exit"] != 0]
print("shares", len(shares), dict(how), "| mess not made", sum(not r.get("made", True) for r in shares),
      "| cold ones not eligible", sum(r["kind"] == "cold" and r.get("how") == "not eligible" for r in rows))
print(f"eligible {len(tried)}, over the limit {len(late)} ({len(late) / max(1, len(tried)):.1%}); valid {len(valid)}, "
      f"with a mess {sum(r['mess'] != 'none' for r in valid)}, failed {len(failed)}")
print("valid by mess", dict(sorted(collections.Counter(r["mess"] for r in valid).items())))
for name, low, high in (("load <100", 0, 100), ("100-300", 100, 300), (">=300", 300, 1e9)):
    g = [r for r in tried if low <= r["load"] < high]
    n = sum(r["how"] == "over the limit" for r in g)
    print(f"  {name:10} eligible {len(g):4} over {n:3} {n / max(1, len(g)):6.1%}",
          "median reset s", statistics.median(r["reset_s"] for r in g) if g else "-")
print("  by devices in use:", {b: f"{sum(r['how'] == 'over the limit' for r in tried if r['busy'] == b)}/{sum(r['busy'] == b for r in tried)}"
                             for b in sorted({r["busy"] for r in tried})}, "| more than 5 right after:", sum(r["busy_after"] > 5 for r in tried))
if valid:
    took = sorted(r["reset_s"] for r in valid)
    print("reset s: median", statistics.median(took), "p90", took[int(len(took) * .9)], "max", took[-1])
print("not clean:", [(r["id"], r["read"], r["left"]) for r in valid if r["read"] or r["left"]], "alerts:", [r["id"] for r in valid if r.get("probe")],
      "probe without an answer:", [r["id"] for r in valid if r["mess"] == "alert" and r["probe"] is None])
for r in tried:
    if r["how"] in ("apps left", "command failed", "no answer after the reset", "script error"):
        print("SHUT DOWN", r["id"], r["mess"], r["how"], r["did"].get("still"), r["did"].get("codes"))
for r in failed:
    again = collections.defaultdict(list)
    for a in rows:
        if a.get("again") == r["id"] and "real" in a:
            again[a["kind"]].append(a["real"]["exit"])
    print("FAILED", r["id"], r["mess"], r["test"], "load", r["load"], r["real"]["exit"], r["real"]["error"], dict(again))

cold, warm = collections.defaultdict(list), collections.defaultdict(list)
for r in rows:
    if r["kind"] == "cold" and not r.get("again") and "real" in r and r["real"]["exit"] == 0:
        cold[r["test"]].append(r["off_s"] + r["boot_s"] + r["real"]["s"])
for r in valid:
    if r["mess"] == "none" and r["real"]["exit"] == 0:
        warm[r["test"]].append(r["reset_s"] + r["boot_s"] + r["real"]["s"])
both = sorted(set(cold) & set(warm))
bad = [r for r in tried if r["how"] != "reset"]
if len(both) > 1:
    gain = [mean(cold[t]) - mean(warm[t]) for t in both]
    off = mean(r["off_s"] for r in rows if r["kind"] == "cold" and not r.get("again") and "off_s" in r)
    ok = 1 - len(bad) / len(tried)
    d, se = mean(gain), statistics.stdev(gain) / len(gain) ** .5
    good_cost = mean(r["reset_s"] for r in valid) - off
    bad_cost = mean(r["reset_s"] + r["did"].get("off_s", 0) for r in bad) - off if bad else 0

    def share(d):
        return (HITS * ok * d - (RETURNS - HITS) * ok * good_cost - RETURNS * (1 - ok) * bad_cost) / USED_S
    print(f"tests compared {len(both)}, cold {sum(map(len, cold.values()))}, warm {sum(len(warm[t]) for t in both)}; saved each time {d:.1f} s "
          f"(95% {d - 2 * se:.1f} to {d + 2 * se:.1f}); shutdown {off:.1f} s, a reset costs {good_cost:.1f} s more, one that failed {bad_cost:.1f} s more; success {ok:.1%}")
    print(f"net saving {share(d):.2%} of all time in use (95% {share(d - 2 * se):.2%} to {share(d + 2 * se):.2%}); the line is 2.4%")
