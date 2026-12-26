#!/usr/bin/env python3
"""Question 1: the same test classes on one device, booted for each class or once for all.

    python3 batch.py <out dir> <device> <sequence, e.g. CWWCCW> <Class>...

C (cold): one `kr pool lease` per class. W (warm): one lease for all of them.
Run it in the folder of the experiment pool's `.kr.toml`. One JSON line per batch.
"""

import json
import os
import pathlib
import subprocess
import sys
import time

HERE = pathlib.Path(__file__).resolve().parent


def lease(out, device, label, classes):
    started = time.time()
    code = subprocess.run(
        ["kr", "pool", "lease", "--json", "--name", device, "--task", f"kr-exp {label}",
         "--max-hold", "15m", "--", "python3", str(HERE / "lane.py"), str(out / "lane.ndjson"), label,
         *classes], stdout=subprocess.DEVNULL, stderr=open(out / f"{label}.err", "a"),
    ).returncode
    return {"start": round(started, 2), "end": round(time.time(), 2), "exit": code}


def main():
    out, device, sequence, classes = pathlib.Path(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4:]
    out.mkdir(parents=True, exist_ok=True)
    for i, mode in enumerate(sequence):
        label = f"b{i}{mode}"
        queue = subprocess.run(["kr", "queue"], capture_output=True, text=True).stdout
        row = {"batch": label, "device": device, "load_before": round(os.getloadavg()[0], 1), "queue": queue}
        groups = [[c] for c in classes] if mode == "C" else [classes]
        row["leases"] = [lease(out, device, label, group) for group in groups]
        row["load_after"] = round(os.getloadavg()[0], 1)
        with open(out / "batches.ndjson", "a", encoding="utf-8") as f:
            f.write(json.dumps(row) + "\n")


if __name__ == "__main__":
    main()
