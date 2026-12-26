#!/usr/bin/env python3
"""Question 4: the same jobs on four devices, with 1, 2 or 4 of them booting at once.

    python3 stagger.py <out dir> <order, e.g. 4,1,2,R,...> <jobs> <Class>...

Four lanes, each with its own kr-exp device, take jobs from one queue (`<jobs>` in all, the
classes in turn). A number: every job has its own `kr pool lease`, and a lease only starts while
fewer than that many others boot; a boot is over when kr reports `sim_leased`. W: one lease per
lane for all its jobs, so four boots in all, not held back. R: the same with the cheap reset of
lane.py between two jobs.
Before each round it waits until nobody queues for a `sim` slot. One JSON line per round.
"""

import json
import os
import pathlib
import subprocess
import sys
import threading
import time

HERE = pathlib.Path(__file__).resolve().parent
DEVICES = [f"kr-exp-Verify-{n}" for n in range(1, 5)]


def queue():
    text = subprocess.run(["kr", "queue", "--json"], capture_output=True, text=True).stdout
    return json.loads(text)


def others_wait(status):
    sim = next(r for r in status["resources"] if r["resource"] == "sim")
    return bool(sim.get("waiters") or sim.get("device_waiters"))


def lease(out, device, label, classes, booted, env):
    """Runs one lease; calls `booted` once its device is up, or when it failed before that."""
    began, up = time.time(), None
    child = subprocess.Popen(
        ["kr", "pool", "lease", "--json", "--name", device, "--task", f"kr-exp {label}",
         "--max-hold", "15m", "--", "python3", str(HERE / "lane.py"), str(out / "lane.ndjson"), label,
         *classes], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True, env=env)
    for line in child.stderr:
        if up is None and '"sim_leased"' in line:
            up = time.time()
            booted()
    code = child.wait()
    if up is None:
        booted()
    return {"device": device, "start": round(began, 2), "up": up and round(up, 2),
            "end": round(time.time(), 2), "exit": code}


def main():
    out, order = pathlib.Path(sys.argv[1]), sys.argv[2].split(",")
    count, classes = int(sys.argv[3]), sys.argv[4:]
    assert count % 4 == 0
    out.mkdir(parents=True, exist_ok=True)
    jobs = [classes[i % len(classes)] for i in range(count)]
    for i, mode in enumerate(order):
        held_up = time.time()
        while others_wait(status := queue()):
            time.sleep(5)
        label = f"s{i}-{mode}"
        row = {"round": label, "waited_for_others_s": round(time.time() - held_up, 1),
               "held": {r["resource"]: len(r["holders"]) for r in status["resources"]},
               "load_before": round(os.getloadavg()[0], 1), "leases": []}
        gate = threading.Semaphore(4 if mode in "WR" else int(mode))
        lock, left = threading.Lock(), list(jobs)

        def lane(n):
            while True:
                with lock:
                    # Warm lanes take their whole share at once, each with other classes.
                    mine = [jobs[k * 4 + (n + k) % 4] for k in range(count // 4)] if mode in "WR" else left[:1]
                    if mode not in "WR":
                        del left[:1]
                if not mine:
                    return
                gate.acquire()
                done = lease(out, DEVICES[n], f"{label}-{n}", mine, gate.release,
                             os.environ | {"WARM_RESET": "1" if mode == "R" else "0"})
                with lock:
                    row["leases"].append(done)
                if mode in "WR":
                    return

        began = time.time()
        lanes = [threading.Thread(target=lane, args=(n,)) for n in range(4)]
        for t in lanes:
            t.start()
        for t in lanes:
            t.join()
        row |= {"start": round(began, 2), "total_s": round(time.time() - began, 1),
                "load_after": round(os.getloadavg()[0], 1)}
        with open(out / "rounds.ndjson", "a", encoding="utf-8") as f:
            f.write(json.dumps(row) + "\n")
        print(row["round"], row["total_s"], [x["exit"] for x in row["leases"]], flush=True)


if __name__ == "__main__":
    main()
