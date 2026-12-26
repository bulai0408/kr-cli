#!/usr/bin/env python3
"""Question 2: what a booted simulator costs while nobody uses it, fresh and after some tests.

    kr lock sim -- python3 idle.py <kr-exp device> <out dir> <idle s> <rounds> <rest s> <Class>...

Boots, leaves the device alone for <idle s>, then <rounds> times: all classes, then <rest s> of
nothing. Marks each phase in idle.ndjson; sample.py runs beside it. Stops if memory gets critical.
"""

import json
import pathlib
import subprocess
import sys
import time

import lane
from residue import APP, Device, sim


def main():
    d, out = Device(sys.argv[1]), pathlib.Path(sys.argv[2])
    idle, rounds, rest, classes = int(sys.argv[3]), int(sys.argv[4]), int(sys.argv[5]), sys.argv[6:]
    (out / "logs").mkdir(parents=True, exist_ok=True)

    def mark(phase, **row):
        line = json.dumps({"ts": round(time.time(), 2), "phase": phase, **row})
        print(line, flush=True)
        with open(out / "idle.ndjson", "a", encoding="utf-8") as f:
            f.write(line + "\n")

    def leave_alone(seconds):
        end = time.time() + seconds
        while time.time() < end:
            level = subprocess.run(["sysctl", "-n", "kern.memorystatus_vm_pressure_level"],
                                   capture_output=True, text=True).stdout.strip()
            if level == "4":
                mark("critical memory pressure, stopping")
                d.off()
                sys.exit(3)
            time.sleep(2)

    # The first boot of a new device moves data around; that is not what a lease costs.
    mark("first boot", s=d.boot())
    leave_alone(45)
    mark("first shutdown", s=d.off())
    began = time.time()
    mark("boot", s=d.boot(), since=round(began, 2))
    mark("idle begins")
    leave_alone(idle)
    mark("idle ends")
    for n in range(rounds):
        for name in classes:
            log = out / "logs" / f"idle-{n}-{name.replace('/', '.')}.log"
            code, _ = lane.run(d.udid, name, log)
            mark("test", round=n, test=name, exit=code)
        sim("terminate", d.udid, APP)
        mark("rest begins", round=n)
        leave_alone(rest)
        mark("rest ends", round=n)
    mark("shutdown", s=d.off())


if __name__ == "__main__":
    main()
