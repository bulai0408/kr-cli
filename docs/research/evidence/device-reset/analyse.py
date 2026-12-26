#!/usr/bin/env python3
"""Step 0 against its criteria. python3 analyse.py <rows.ndjson> [<sanitised copy>]"""
import collections
import json
import re
import statistics
import sys

rows = [json.loads(x) for x in open(sys.argv[1], encoding="utf-8")]
if len(sys.argv) > 2:  # no paths, no error texts longer than needed
    with open(sys.argv[2], "w", encoding="utf-8") as f:
        for r in rows:
            f.write(re.sub(r"/Users/[^/\"]+/[^\" ]*", "<path>", json.dumps(r, ensure_ascii=False)) + "\n")

shares = [r for r in rows if r["kind"] == "share" and not r.get("again")]
late = [r for r in shares if r["how"] != "reset"]
bad_mess = [r for r in shares if not r["made"]]
counted = [r for r in shares if r["how"] == "reset" and r["made"] and r["real"]["ran"] == 1]
failed = [r for r in counted if r["real"]["exit"] != 0]
print(f"shares {len(shares)}, over the limit {len(late)} ({len(late) / max(1, len(shares)):.1%}), mess not made {len(bad_mess)}, "
      f"test did not run {sum(r['real']['ran'] != 1 for r in shares)}, counted {len(counted)}, of these failed {len(failed)}")
print(f"{'mess':10} counted failed over  reset s: median max")
for mess, n in sorted(collections.Counter(r["mess"] for r in counted).items()):
    took = [r["reset_s"] for r in counted if r["mess"] == mess]
    print(f"{mess:10} {n:7} {sum(r['mess'] == mess for r in failed):6} {sum(r['mess'] == mess for r in late):4} "
          f"{statistics.median(took):16} {max(took):4}")
took = sorted(r["reset_s"] for r in counted)
boot = sorted(r["boot_s"] for r in counted)
if took:
    print("reset s: median", statistics.median(took), "p90", took[int(len(took) * .9)], "max", took[-1],
          "| bootstatus s: median", statistics.median(boot), "max", boot[-1])
    load = sorted(r["load"] for r in counted)
    print("load: min", load[0], "median", statistics.median(load), "max", load[-1], "| tests:", len({r["test"] for r in counted}))
print("not clean when read back:", [(r["id"], r["read"]) for r in counted if r["read"]])
print("programs left:", [(r["id"], r["left"]) for r in counted if r["left"]])
print("alerts left:", [r["id"] for r in counted if r.get("probe")], "| probes without an answer:",
      [r["id"] for r in counted if r["mess"] == "alert" and r["probe"] is None])
for r in shares:
    if r["real"]["exit"] == 0:
        continue
    again = collections.defaultdict(list)
    for a in rows:
        if a.get("again") == r["id"]:
            again[a["kind"]].append(a["real"]["exit"])
    print("FAILED", r["id"], r["mess"], r["test"], "load", r["load"], r["real"]["exit"], r["real"]["error"])
    print("   cold", again["cold"], "after a reset", again["share"])
