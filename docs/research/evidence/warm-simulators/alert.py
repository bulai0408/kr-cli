#!/usr/bin/env python3
"""Question 3: a system alert nobody answered. After it: nothing, the cheap reset, or a shutdown.

    kr lock sim -- python3 alert.py <kr-exp device> <out dir>
"""
import json
import pathlib
import re
import sys
import time

import lane
from residue import APP, Device, sim

d, out = Device(sys.argv[1]), pathlib.Path(sys.argv[2])
(out / "logs").mkdir(parents=True, exist_ok=True)


def test(name, label):
    log = out / "logs" / f"{label}-{re.sub('[^A-Za-z]+', '-', name)}.log"
    code, text = lane.run(d.udid, name, log)
    probe, error = re.search(r"KR_EXP_PROBE (.*)", text), re.search(r"error: (.*)", text)
    return {"test": name, "exit": code, "alerts": probe and json.loads(probe[1])["alerts"],
            "error": error and error[1][:200]}


d.boot()
for mode in ("nothing", "reset", "cold"):
    # The system asks only once per installation, and a later test may answer.
    for runner in re.findall(r'CFBundleIdentifier = "?([\w.-]*xctrunner)"?;', sim("listapps", d.udid)):
        sim("uninstall", d.udid, runner)
    made = test("KrExpUITests/testLeaveAlert", f"{mode}-mess")
    began = time.time()
    if mode == "reset":
        sim("terminate", d.udid, APP)
        d.spawn("launchctl", "stop", "com.apple.SpringBoard")
        time.sleep(2)
    elif mode == "cold":
        d.off()
        d.boot()
    took = round(time.time() - began, 1)
    row = {"mode": mode, "between_s": took, "made": made, "probe": test("KrExpUITests/testProbe", f"{mode}-probe"),
           "real": test("WrongPasswordUITests", f"{mode}-real")}
    print(json.dumps(row), flush=True)
    with open(out / "alert.ndjson", "a") as f:
        f.write(json.dumps(row) + "\n")
d.off()
