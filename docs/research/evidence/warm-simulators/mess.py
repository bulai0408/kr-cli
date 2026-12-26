#!/usr/bin/env python3
"""Question 3: what a test leaves behind that only another test can see.

    kr lock sim -- python3 mess.py <kr-exp device> <out dir>

Makes a mess with a test of KrExpUITests.swift, looks (testProbe), runs a real test, then does
one of: nothing, the cheap reset, a shutdown and boot; and looks again. One JSON line per step.
"""

import json
import os
import pathlib
import re
import signal
import subprocess
import sys
import time

import lane
from residue import APP, Device, sim

REAL = "WrongPasswordUITests"
# Fails if the device is on its side: it checks where the controls are in portrait.
REAL_PORTRAIT = "PlayerControlLayerUITests/testAWidePictureFillsTheWidthAndTheControlsKeepTheirPlaces"


def main():
    d, out = Device(sys.argv[1]), pathlib.Path(sys.argv[2])
    (out / "logs").mkdir(parents=True, exist_ok=True)
    count = 0

    def note(step, **row):
        line = json.dumps({"t": round(time.time(), 1), "step": step, **row}, ensure_ascii=False)
        print(line, flush=True)
        with open(out / "mess.ndjson", "a", encoding="utf-8") as f:
            f.write(line + "\n")

    def test(name, why):
        nonlocal count
        count += 1
        began = time.time()
        log = out / "logs" / f"{count:02}-{re.sub('[^A-Za-z]+', '-', name)}.log"
        code, text = lane.run(d.udid, name, log)
        probe = re.search(r"KR_EXP_PROBE (.*)", text)
        errors = re.findall(r"error: (.*)", text)
        note(why, test=name.split("/")[-1], exit=code, s=round(time.time() - began, 1),
             **({"probe": json.loads(probe[1])} if probe else {}),
             **({"error": errors[0][:200]} if errors else {}))
        return code

    def look(why):
        test("KrExpUITests/testProbe", why)

    def cold():
        note("shutdown and boot", off_s=d.off(), boot_s=d.boot())

    def cheap():
        """The cheap reset: end the app, end SpringBoard (launchd starts it again)."""
        began = time.time()
        sim("terminate", d.udid, APP)
        stopped = d.spawn("launchctl", "stop", "com.apple.SpringBoard")
        note("cheap reset", s=round(time.time() - began, 1), stop=stopped,
             booted=sim("bootstatus", d.udid, limit=60)[-60:])

    def hang(sig):
        """Starts a test that never ends and ends its xcodebuild midway: what a stop does."""
        products = lane.REPO / "build/VerifyApp/ios/DerivedData/Build/Products"
        log = out / "logs" / f"hang-{sig.name}.log"
        env = os.environ | {"TEST_RUNNER_KRILL_REPO": str(lane.REPO)}
        with open(log, "w") as f:
            child = subprocess.Popen(
                ["xcodebuild", "test-without-building", "-xctestrun", str(next(products.glob("*.xctestrun"))),
                 "-destination", f"id={d.udid}", "-collect-test-diagnostics", "never",
                 "-only-testing:KrillUITests-iOS/KrExpUITests/testHangInLandscape"],
                stdout=f, stderr=subprocess.STDOUT, env=env, start_new_session=True)
        began = time.time()
        while "KR_EXP_HANGS" not in log.read_text(errors="replace") and time.time() - began < 180 and child.poll() is None:
            time.sleep(0.5)
        # Our own child, not waited for yet, so the ID is still its own.
        alive = child.poll() is None
        if alive:
            os.killpg(child.pid, sig)
        began = time.time()
        try:
            child.wait(20)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()
        time.sleep(2)
        note(f"stopped midway with {sig.name}", was_running=alive, ended_s=round(time.time() - began - 2, 1),
             left=[p.rsplit("/", 1)[-1] for p in d.processes(r"Krill\.app/Krill|UITests-iOS-Runner$|UITests-iOS-Runner |testmanagerd")])

    note("boot", s=d.boot())
    look("clean")
    test("KrExpUITests/testLeaveLandscape", "mess: landscape")
    look("landscape, nothing done")
    test(REAL_PORTRAIT, "landscape, nothing done")
    test("KrExpUITests/testLeaveLandscape", "mess: landscape")
    cheap()
    look("landscape, cheap reset")
    test("KrExpUITests/testLeaveLandscape", "mess: landscape")
    cold()
    look("landscape, cold")
    test("KrExpUITests/testLeaveAlert", "mess: alert")
    look("alert, nothing done")
    test(REAL, "alert, nothing done")
    test("KrExpUITests/testLeaveAlert", "mess: alert")
    cheap()
    look("alert, cheap reset")
    for sig in (signal.SIGTERM, signal.SIGKILL):
        hang(sig)
        look(f"{sig.name}, nothing done")
        test(REAL_PORTRAIT, f"{sig.name}, nothing done")
    d.off()
    note("end")


if __name__ == "__main__":
    main()
