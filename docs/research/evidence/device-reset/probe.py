#!/usr/bin/env python3
"""One device: does a program of `simctl spawn` outlive its host process, does the reset end it, and
what answers while SpringBoard is frozen.

    kr pool lease --name kr-exp-Verify-1 -- python3 probe.py <nap built for the simulator>
"""
import os
import signal
import subprocess
import sys
import time

from device import Device, TooSlow

d = Device()
u = d.udid
time.sleep(5)
print("clean", d.read(), d.leftovers(), flush=True)


def nap():
    child = subprocess.Popen(["xcrun", "simctl", "spawn", u, sys.argv[1]], stdin=subprocess.DEVNULL,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(1.5)
    return child


for how in (signal.SIGTERM, signal.SIGKILL):
    child = nap()
    print("spawned", d.leftovers()["spawned"], flush=True)
    os.killpg(child.pid, how)  # our own child, not waited for
    child.wait()
    time.sleep(2)
    print(f"host ended with {how.name}", d.leftovers()["spawned"], flush=True)
    print("reset", d.reset(), "boot", d.boot(10), d.leftovers()["spawned"], flush=True)
child = nap()
print("host still there; reset", d.reset(), d.leftovers()["spawned"], "host", child.poll(), flush=True)
if child.poll() is None:
    os.killpg(child.pid, signal.SIGKILL)
child.wait()

frozen = d.freeze()
try:
    for args in (("ui", u, "appearance", "light"), ("ui", u, "content_size", "large"), ("status_bar", u, "clear"),
                 ("terminate", u, "com.apple.mobilecal"), ("pbcopy", u)):
        began = time.time()
        try:
            out = d.sim(*args, text="" if args[0] == "pbcopy" else None, limit=8)
        except TooSlow:
            out = "no answer in 8 s"
        print("frozen:", args[0], args[2:], round(time.time() - began, 2), out[:100], flush=True)
finally:
    d.thaw(frozen)
time.sleep(1)
for i in range(3):
    frozen = d.freeze()
    try:
        print("frozen; reset", d.reset(), "boot", d.boot(10), flush=True)
    finally:
        d.thaw(frozen)
for i in range(3):
    for args in (("ui", u, "appearance", "dark"), ("ui", u, "increase_contrast", "enabled"),
                 ("ui", u, "content_size", "accessibility-large"),
                 ("status_bar", u, "override", "--time", "9:41", "--batteryLevel", "7")):
        d.sim(*args)
    d.sim("pbcopy", u, text="left")
    print("dirty", d.read(), flush=True)
    print("settings; reset", d.reset(), "boot", d.boot(10), d.read(), flush=True)
