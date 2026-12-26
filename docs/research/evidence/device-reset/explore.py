#!/usr/bin/env python3
"""One device, by hand: what runs in it after a boot, after real tests and a reset, and after a
left `simctl spawn`; and how fast a frozen SpringBoard can be ended.

    kr pool lease --name kr-exp-Verify-1 -- python3 explore.py <out.json> <test>...

Prints only what is more or less than 20 s after the boot.
"""
import collections
import json
import os
import pathlib
import re
import signal
import subprocess
import sys
import time

sys.path.insert(0, str(pathlib.Path(__file__).parent.parent / "warm-simulators"))
import lane

U = os.environ["KR_SIM_UDID"]
assert os.environ["KR_SIM_NAME"].startswith("kr-exp-")
report = {}


def sim(*args, limit=30):
    began = time.time()
    try:
        r = subprocess.run(["xcrun", "simctl", *args], capture_output=True, text=True, timeout=limit)
        out = r.stdout + (f"[exit {r.returncode}] {r.stderr}" if r.returncode else "")
    except subprocess.TimeoutExpired:
        out = f"TIMEOUT {limit}s"
    return out, round(time.time() - began, 2)


def table():
    """pid -> (ppid, command) of the processes below this device's launchd_sim, and its pid."""
    out = subprocess.run(["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True).stdout
    rows = [x.split(None, 2) for x in out.splitlines()]
    rows = {int(r[0]): (int(r[1]), r[2]) for r in rows if len(r) == 3}
    root = next(p for p, (_, c) in rows.items() if c.startswith("launchd_sim ") and U in c)
    kids, todo = {}, [root]
    while todo:
        at = todo.pop()
        for p, (parent, c) in rows.items():
            if parent == at:
                kids[p] = (parent, c)
                todo.append(p)
    return root, kids


def short(command):
    """The path inside the runtime (or the app bundle) and the arguments, without the long prefix."""
    c = command.split("/RuntimeRoot/")[-1]
    return re.sub(r"[0-9A-F]{8}-[0-9A-F-]{27}", "<uuid>", c.split("/Containers/")[-1])[:110]


def labels():
    out, took = sim("spawn", U, "launchctl", "list")
    rows = [x.split("\t") for x in out.splitlines()[1:]]
    return {r[2]: r[0] for r in rows if len(r) == 3 and r[0] != "-"}, took


def plain(label):
    return re.sub(r"\[.*|\.[0-9A-F]{8}-[0-9A-F-]{27}.*|\.\d+$", "", label)


def look(what, base=None):
    _, kids = table()
    known, took = labels()
    now = {"processes": collections.Counter(short(c) for _, c in kids.values()),
           "jobs": collections.Counter(plain(x) for x in known)}
    line = {"at": what, "processes": len(kids), "jobs": len(known), "list_s": took}
    if base:
        for kind in now:
            line[f"more_{kind}"] = dict(now[kind] - base[kind])
            line[f"fewer_{kind}"] = len(list((base[kind] - now[kind]).elements()))
    report[what] = line
    print(json.dumps(line, indent=1, ensure_ascii=False), flush=True)
    return now


def springboard():
    return labels()[0].get("com.apple.SpringBoard", "-")


def new_springboard(old, limit=30):
    began = time.time()
    while time.time() - began < limit:
        if springboard() not in (old, "-"):
            return round(time.time() - began, 2)
        time.sleep(0.2)
    return f"none after {limit}s"


time.sleep(20)
base = look("20 s after the boot")
time.sleep(25)
look("45 s after the boot, nothing done", base)

for how in (signal.SIGTERM, signal.SIGKILL):
    child = subprocess.Popen(["xcrun", "simctl", "spawn", U, "log", "stream", "--level", "error"],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
    time.sleep(2)
    if how == signal.SIGTERM:
        look("`simctl spawn log stream` runs", base)
    os.killpg(child.pid, how)  # our own child, not waited for
    child.wait()
    time.sleep(2)
    look(f"its host process ended with {how.name}", base)

for name in sys.argv[2:]:
    code, _ = lane.run(U, name, pathlib.Path(sys.argv[1]).parent / f"explore-{re.sub('[^A-Za-z]+', '-', name)}.log")
    print(name, code, flush=True)
look("after the tests", base)
apps = [x for x in labels()[0] if x.startswith("UIKitApplication:")]
print("apps", apps)
began = time.time()
going = [subprocess.Popen(["xcrun", "simctl", "terminate", U, re.sub(r"^UIKitApplication:|\[.*", "", a)],
                          stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) for a in apps]
for c in going:
    c.wait(30)
print("terminate all at once", round(time.time() - began, 2))
old = springboard()
print("stop", sim("spawn", U, "launchctl", "stop", "com.apple.SpringBoard"), "new after", new_springboard(old))
time.sleep(10)
look("10 s after the reset", base)

for how in ("kill SIGKILL user/foreground/com.apple.SpringBoard", "kickstart -k user/foreground/com.apple.SpringBoard"):
    old = springboard()
    _, kids = table()
    assert "/SpringBoard.app/SpringBoard" in kids[int(old)][1]  # in our own device
    os.kill(int(old), signal.SIGSTOP)
    time.sleep(1)
    print("frozen,", how, sim("spawn", U, "launchctl", *how.split()), "new after", new_springboard(old), flush=True)
    time.sleep(5)
json.dump(report, open(sys.argv[1], "w"), indent=1, ensure_ascii=False)
