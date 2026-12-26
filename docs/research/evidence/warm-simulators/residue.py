#!/usr/bin/env python3
"""Question 3: what a shutdown clears on a simulator, and what else would clear it.

    kr lock sim -- python3 residue.py <kr-exp device name> <out.json>

Only for a kr-exp device: it boots and shuts it down itself. For each kind of leftover:
put it there, read it back, then read it again
- `later`: some seconds later, nothing done (what the next task on a warm device finds),
- `reset`: after the cheap command that should clear it (put there again first if needed),
- `cold`: after `simctl shutdown` and a boot, which is what kr does between two tasks today.
"""

import json
import re
import subprocess
import sys
import time

APP = "com.kami.krill"


def sh(*args, text=None, limit=60):
    try:
        r = subprocess.run(args, capture_output=True, text=True, input=text, timeout=limit)
    except subprocess.TimeoutExpired:
        return f"TIMEOUT {limit}s"
    return (r.stdout + ("" if r.returncode == 0 else f" [exit {r.returncode}] {r.stderr}")).strip()


def sim(*args, **kw):
    return sh("xcrun", "simctl", *args, **kw)


class Device:
    def __init__(self, name):
        assert name.startswith("kr-exp-"), name
        found = re.search(rf"^\s*{re.escape(name)} \(([0-9A-F-]{{36}})\)", sim("list", "devices"), re.M)
        self.udid = found[1]
        self.sleepers = []

    def boot(self):
        began = time.time()
        sim("bootstatus", self.udid, "-b", limit=300)
        return round(time.time() - began, 1)

    def off(self):
        began = time.time()
        sim("shutdown", self.udid)
        return round(time.time() - began, 1)

    def spawn(self, *args, **kw):
        return sim("spawn", self.udid, *args, **kw)

    def jobs(self, pattern):
        out = self.spawn("launchctl", "list")
        return sorted(re.sub(r"\[.*", "", x.split("\t")[-1]) for x in out.splitlines()
                      if re.search(pattern, x) and not x.startswith("-"))

    def processes(self, pattern):
        """Processes of this device by command: only those below its launchd_sim."""
        rows = [x.split(None, 2) for x in sh("ps", "-axo", "pid=,ppid=,command=").splitlines()]
        rows = [r for r in rows if len(r) == 3]
        root = [r[0] for r in rows if "launchd_sim" in r[2] and self.udid in r[2]]
        kids, todo = [], list(root)
        while todo:
            pid = todo.pop()
            new = [r for r in rows if r[1] == pid]
            kids += new
            todo += [r[0] for r in new]
        return [r[2][-60:] for r in kids if re.search(pattern, r[2])]


def main():
    d = Device(sys.argv[1])
    u = d.udid
    report = {"boot_s": [d.boot()], "shutdown_s": []}

    def spawn_left():
        # `log stream` in the device, left running by a script that did not end it.
        d.sleepers.append(subprocess.Popen(
            ["xcrun", "simctl", "spawn", u, "log", "stream", "--level", "error"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))
        time.sleep(2)

    def spawn_reset():
        # Our own children, still unwaited, so their IDs are theirs.
        for child in d.sleepers:
            if child.poll() is None:
                child.terminate()
                child.wait(10)
        d.sleepers.clear()

    def ui(option, value):
        return lambda: sim("ui", u, option, value)

    items = {
        "app still running": (
            lambda: sim("launch", u, APP),
            lambda: d.jobs(r"UIKitApplication:com\.kami"),
            lambda: sim("terminate", u, APP)),
        "simctl spawn process": (
            spawn_left, lambda: d.processes(r"log stream"), spawn_reset),
        "status bar override": (
            lambda: sim("status_bar", u, "override", "--time", "9:41", "--batteryLevel", "7"),
            lambda: sim("status_bar", u, "list").splitlines()[1:],
            lambda: sim("status_bar", u, "clear")),
        "appearance": (ui("appearance", "dark"), lambda: sim("ui", u, "appearance"), ui("appearance", "light")),
        "increase contrast": (ui("increase_contrast", "enabled"), lambda: sim("ui", u, "increase_contrast"),
                              ui("increase_contrast", "disabled")),
        "text size": (ui("content_size", "accessibility-large"), lambda: sim("ui", u, "content_size"),
                      ui("content_size", "large")),
        "pasteboard": (
            lambda: sim("pbcopy", u, text="left by the task before"),
            lambda: sim("pbpaste", u),
            lambda: sim("pbcopy", u, text="")),
        "launchd environment": (
            lambda: d.spawn("launchctl", "setenv", "KR_EXP_LEFT", "1"),
            lambda: d.spawn("launchctl", "getenv", "KR_EXP_LEFT"),
            lambda: d.spawn("launchctl", "unsetenv", "KR_EXP_LEFT")),
        "global defaults": (
            lambda: d.spawn("defaults", "write", "-g", "KrExpLeft", "1"),
            lambda: d.spawn("defaults", "read", "-g", "KrExpLeft")[:80],
            lambda: d.spawn("defaults", "delete", "-g", "KrExpLeft")),
        "app defaults": (
            lambda: d.spawn("defaults", "write", APP, "KrExpLeft", "1"),
            lambda: d.spawn("defaults", "read", APP, "KrExpLeft")[:80],
            lambda: d.spawn("defaults", "delete", APP, "KrExpLeft")),
        "installed app": (
            lambda: "installed by the tests before",
            lambda: "Krill" in sim("listapps", u), None),
    }
    rows = {}
    for name, (put, read, reset) in items.items():
        rows[name] = {"clean": read()}
        put()
        time.sleep(1)
        rows[name]["put"] = read()
    time.sleep(10)
    for name, (_, read, _) in items.items():
        rows[name]["later"] = read()
    for name, (_, read, reset) in items.items():
        if reset:
            began = time.time()
            reset()
            rows[name]["reset_s"] = round(time.time() - began, 2)
            rows[name]["reset"] = read()
    for put, _, _ in items.values():
        put()
    time.sleep(1)
    report["shutdown_s"].append(d.off())
    report["boot_s"].append(d.boot())
    for name, (_, read, _) in items.items():
        rows[name]["cold"] = read()
    spawn_reset()
    for name, (_, _, reset) in items.items():
        if reset:
            reset()
    # Alternatives to a shutdown.
    began = time.time()
    sim("reboot", u, limit=120)
    d.boot()
    report["simctl_reboot_s"] = round(time.time() - began, 1)
    report["springboard_before"] = d.processes(r"SpringBoard\.app/SpringBoard")
    began = time.time()
    report["respring"] = d.spawn("launchctl", "kickstart", "-k", "system/com.apple.SpringBoard")
    if "exit" in report["respring"]:
        report["respring"] += " | " + d.spawn("launchctl", "stop", "com.apple.SpringBoard")
    time.sleep(1)
    report["respring_s"] = round(time.time() - began, 1)
    report["springboard_after"] = d.processes(r"SpringBoard\.app/SpringBoard")
    report["springboard_label"] = [x for x in d.spawn("launchctl", "list").splitlines() if "pringBoard" in x]
    report["shutdown_s"].append(d.off())
    report["items"] = rows
    with open(sys.argv[2], "w", encoding="utf-8") as f:
        json.dump(report, f, indent=1, ensure_ascii=False)
    for name, row in rows.items():
        print(f"{name:22}", {k: v for k, v in row.items()})
    print({k: v for k, v in report.items() if k != "items"})


if __name__ == "__main__":
    main()
