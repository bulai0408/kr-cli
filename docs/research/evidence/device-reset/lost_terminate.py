#!/usr/bin/env python3
"""Why share-144 failed: the first `simctl terminate` after a new SpringBoard is lost. And what works.

    kr pool lease --name kr-exp-Verify-1 -- python3 lost_terminate.py
"""
import re
import subprocess
import time

from device import SPRINGBOARD, Device

d = Device()
u, app = d.udid, "com.kami.krill"


def running():
    return [x for x in d.jobs() if x.startswith(f"UIKitApplication:{app}[")]


def renew():
    old = d.jobs()["com.apple.SpringBoard"]
    d.sim("spawn", u, "launchctl", "kickstart", "-k", SPRINGBOARD)
    while d.jobs().get("com.apple.SpringBoard", old) == old:
        time.sleep(0.1)


def terminate():
    r = subprocess.run(["xcrun", "simctl", "terminate", u, app], capture_output=True, text=True, timeout=30)
    return r.returncode, " ".join(re.sub(r"\(SpringBoard:\d+\)", "", r.stderr).split())[:230]


time.sleep(15)
for i in range(4):
    d.sim("launch", u, app)
    time.sleep(3)
    before = bool(running())
    renew()
    print("SpringBoard first:", {"ran": before, "still runs": bool(running()), "1st": terminate(), "runs after 1st": bool(running()),
                                  "2nd": terminate(), "runs after 2nd": bool(running())}, flush=True)
for frozen in (False, False, True, True):
    d.sim("launch", u, app)
    time.sleep(3)
    before, stopped = running(), d.freeze() if frozen else None
    try:
        began = time.time()
        out = [d.sim("spawn", u, "launchctl", "kill", "SIGKILL", f"user/foreground/{x}") for x in before]
        took = round(time.time() - began, 2)
        gone = not running()
        renew()
        time.sleep(3)
        print("launchctl kill first:", {"frozen": frozen, "ran": bool(before), "out": out, "s": took, "gone": gone,
                                         "back after SpringBoard": bool(running())}, flush=True)
    finally:
        if stopped:
            d.thaw(stopped)
