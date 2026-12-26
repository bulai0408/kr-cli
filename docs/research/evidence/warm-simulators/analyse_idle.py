#!/usr/bin/env python3
"""Question 2's numbers. python3 analyse_idle.py <out dir> <device>"""
import gzip
import json
import pathlib
import sys

out, device = pathlib.Path(sys.argv[1]), sys.argv[2]
def rows(name):
    """The samples are gzipped in the repository, plain right after a run."""
    path = out / name
    text = path.read_text() if path.exists() else gzip.decompress((out / f"{name}.gz").read_bytes()).decode()
    return [json.loads(line) for line in text.splitlines()]


marks, samples = rows("idle.ndjson"), rows("samples.ndjson")
mine = [(s["ts"], s["sims"][device]) for s in samples if device in s["sims"]]


def window(start, end):
    return [(t, d) for t, d in mine if start <= t <= end]


def cores(w):
    return (w[-1][1]["cpu"] - w[0][1]["cpu"]) / (w[-1][0] - w[0][0]) if len(w) > 1 else None


at = lambda phase, n=None: next(m["ts"] for m in marks if m["phase"] == phase and (n is None or m.get("round") == n))
begin, end = at("idle begins"), at("idle ends")
print("idle after a boot: s | cores | GB")
for a in range(0, int(end - begin), 30):
    w = window(begin + a, begin + a + 30)
    print(f"  {a}-{a + 30} | {cores(w):.2f} | {w[-1][1]['gb']:.1f}")
for limit in (0.2, 0.5, 1.0):
    quiet = next((t for t, _ in window(begin, end - 20) if (c := cores(window(t, t + 20))) is not None and c < limit), None)
    print(f"first 20 s below {limit} cores:", quiet and round(quiet - begin), "s after the boot")
print("round | rest: cores in the last 30 s | GB at its end | processes")
for n in sorted({m["round"] for m in marks if "round" in m}):
    e = at("rest ends", n)
    w = window(e - 30, e)
    print(f"  {n} | {cores(w):.2f} | {w[-1][1]['gb']:.1f} | {w[-1][1]['n']}")
print("largest GB", max(d["gb"] for _, d in mine))
print("tests", [(m["round"], m["exit"]) for m in marks if m["phase"] == "test"])
gaps = [b["ts"] - a["ts"] for a, b in zip(samples, samples[1:])]
print("longest sampling gap", round(max(gaps), 1), "s")
