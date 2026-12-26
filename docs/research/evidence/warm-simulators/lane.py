#!/usr/bin/env python3
"""Runs test classes one after the other on the device of a kr lease, one xcodebuild each.

    kr pool lease ... -- python3 lane.py <out.ndjson> <label> <Class>...

With WARM_RESET=1 it does the cheap reset between two classes: end the app, clear the status bar,
end SpringBoard and wait for the new one. If that takes over 10 s it shuts the device down and
boots it instead. Only for kr-exp devices.

Writes one JSON line per class: when it started and ended, and how many tests passed.
"""

import json
import os
import pathlib
import re
import shutil
import signal
import subprocess
import sys
import time

ROOT = pathlib.Path(os.environ.get("WARM_ROOT", pathlib.Path.home() / "Library/Caches/kr-exp-warm"))
REPO = ROOT / "krill"
TARGET = "KrillUITests-iOS"
LIMIT = 300


def run(udid, name, log):
    products = REPO / "build/VerifyApp/ios/DerivedData/Build/Products"
    xctestrun = next(products.glob("Krill-iOS_*.xctestrun"))
    results = log.with_suffix(".xcresult")
    shutil.rmtree(results, ignore_errors=True)
    env = os.environ | {"TEST_RUNNER_KRILL_REPO": str(REPO)}
    with open(log, "w", encoding="utf-8") as out:
        child = subprocess.Popen(
            ["xcodebuild", "test-without-building", "-xctestrun", str(xctestrun),
             "-destination", f"id={udid}", "-resultBundlePath", str(results),
             "-collect-test-diagnostics", "never", f"-only-testing:{TARGET}/{name}"],
            stdout=out, stderr=subprocess.STDOUT, env=env, start_new_session=True)
        try:
            code = child.wait(LIMIT)
        except subprocess.TimeoutExpired:
            # Our own child, not waited for yet, so the ID cannot be anyone else's.
            os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(20)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
            code = "timeout"
    return code, log.read_text(encoding="utf-8", errors="replace")


def springboard(udid):
    """launchd's process ID for SpringBoard, or "-" while there is none."""
    out = subprocess.run(["xcrun", "simctl", "spawn", udid, "launchctl", "list"],
                         capture_output=True, text=True, timeout=5).stdout
    return next((x.split("\t")[0] for x in out.splitlines() if x.endswith("\tcom.apple.SpringBoard")), "-")


def reset(udid):
    assert os.environ["KR_SIM_NAME"].startswith("kr-exp-")
    end = time.time() + 10

    def simctl(*args):
        subprocess.run(["xcrun", "simctl", *args], capture_output=True, timeout=max(0.1, end - time.time()))

    try:
        old = springboard(udid)
        simctl("terminate", udid, "com.kami.krill")
        simctl("status_bar", udid, "clear")
        simctl("spawn", udid, "launchctl", "stop", "com.apple.SpringBoard")
        while springboard(udid) in (old, "-"):
            if time.time() > end:
                raise subprocess.TimeoutExpired("reset", 10)
            time.sleep(0.2)
        return "reset"
    except subprocess.TimeoutExpired:
        subprocess.run(["xcrun", "simctl", "shutdown", udid], capture_output=True, timeout=60)
        subprocess.run(["xcrun", "simctl", "bootstatus", udid, "-b"], capture_output=True, timeout=300)
        return "shut down instead"


def main():
    out, label, classes = sys.argv[1], sys.argv[2], sys.argv[3:]
    logs = pathlib.Path(out).parent / "logs"
    logs.mkdir(parents=True, exist_ok=True)
    failed = 0
    for i, name in enumerate(classes):
        began, how = time.time(), None
        if i and os.environ.get("WARM_RESET") == "1":
            how = reset(os.environ["KR_SIM_UDID"])
        reset_s = round(time.time() - began, 1)
        started = time.time()
        log = logs / f"{label}-{i}-{name.replace('/', '.')}-{int(started)}.log"
        code, text = run(os.environ["KR_SIM_UDID"], name, log)
        cases = re.findall(r"Test Case '-\[(\S+ \S+)\]' (passed|failed|skipped) \(([\d.]+) seconds\)", text)
        first = re.search(r"Test Suite '.*' started at (\S+ \S+?)\.?$", text, re.M)
        row = {
            "label": label, "i": i, "class": name, "device": os.environ["KR_SIM_NAME"],
            "start": round(started, 2), "end": round(time.time(), 2), "exit": code, "reset": how, "reset_s": reset_s,
            "first_suite": first and first.group(1), "log": log.name,
            "passed": sum(c[1] == "passed" for c in cases),
            "failed": [c[0].split(" ")[-1] for c in cases if c[1] == "failed"],
            "case_s": {c[0].split(" ")[-1]: float(c[2]) for c in cases},
        }
        failed += code != 0
        with open(out, "a", encoding="utf-8") as f:
            f.write(json.dumps(row) + "\n")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
