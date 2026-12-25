#!/usr/bin/env python3
"""Sample the memory and CPU of booted simulators and xcodebuild runs (#109).

Read-only: it starts no build, boots no simulator and signals no process, so it may run
beside other work without a kr slot. It reads `ps`, `sysctl` and `proc_pid_rusage`.

- Simulator: the `launchd_sim` of a device and every descendant (system daemons, the app,
  the test runner).
- xcodebuild: that process and every descendant (SWBBuildService, swift-frontend).
- Memory is the sum of `ri_phys_footprint`, the figure `footprint` and Activity Monitor
  show per process. Processes of other users are not readable and are not counted.
- `system_used_gb` is the whole Mac: anonymous + wired + compressor pages. The per-process
  sum counts memory shared between processes more than once; this figure does not.

Output: one JSON line per sample. UDIDs, paths and arguments are not written: a device is
its pool name, or "other".
"""

import argparse
import ctypes
import json
import re
import subprocess
import sys
import time

POOL_NAME = re.compile(r"^(?P<name>.+-Verify-.+) \((?P<udid>[0-9A-F-]{36})\)")
UDID = re.compile(r"/Devices/([0-9A-F-]{36})/")


class RusageInfoV2(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [
        (name, ctypes.c_uint64)
        for name in (
            "user_time", "system_time", "pkg_idle_wkups", "interrupt_wkups", "pageins",
            "wired_size", "resident_size", "phys_footprint", "proc_start_abstime",
            "proc_exit_abstime", "child_user_time", "child_system_time",
            "child_pkg_idle_wkups", "child_interrupt_wkups", "child_pageins",
            "child_elapsed_abstime", "diskio_bytesread", "diskio_byteswritten",
        )
    ]


class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


LIBC = ctypes.CDLL(None)


def usage(pid):
    """(footprint bytes, CPU seconds so far), or None if the process is gone or not ours."""
    info = RusageInfoV2()
    if LIBC.proc_pid_rusage(pid, 2, ctypes.byref(info)) != 0:
        return None
    base = Timebase()
    LIBC.mach_timebase_info(ctypes.byref(base))
    ticks = info.user_time + info.system_time
    return info.phys_footprint, ticks * base.numer / base.denom / 1e9


def output(*args):
    return subprocess.run(args, capture_output=True, text=True, check=False).stdout


def descendants(root, children):
    found, todo = [], [root]
    while todo:
        pid = todo.pop()
        found.append(pid)
        todo.extend(children.get(pid, ()))
    return found


def parse_ps(text):
    """`ps -axo pid=,ppid=,command=` → (children by parent, launchd_sim roots, xcodebuild roots)."""
    children, sims, builds, commands = {}, {}, {}, {}
    for line in text.splitlines():
        pid, ppid, command = line.split(None, 2)
        pid, ppid = int(pid), int(ppid)
        children.setdefault(ppid, []).append(pid)
        commands[pid] = (ppid, command)
    for pid, (ppid, command) in commands.items():
        program = command.split()[0].rsplit("/", 1)[-1]
        if program == "launchd_sim":
            udid = UDID.search(command)
            sims[pid] = udid.group(1) if udid else ""
        elif program == "xcodebuild" and "xcodebuild" not in commands.get(ppid, (0, ""))[1]:
            words = command.split()
            action = next(
                (a for a in ("test-without-building", "build-for-testing", "test", "archive", "build")
                 if a in words),
                "other",
            )
            builds[pid] = action
    return children, sims, builds


def group(root, children, last, now):
    memory = cpu = 0
    pids = descendants(root, children)
    counted = 0
    for pid in pids:
        used = usage(pid)
        if used is None:
            continue
        counted += 1
        memory += used[0]
        before = last.get(pid)
        # A process seen for the first time gives no rate yet.
        if before and used[1] >= before[1] and now > before[0]:
            cpu += (used[1] - before[1]) / (now - before[0])
        last[pid] = (now, used[1])
    return {
        "processes": counted,
        "unreadable": len(pids) - counted,
        "footprint_gb": round(memory / 2**30, 3),
        "cpu_cores": round(cpu, 2),
    }


def sample(names, last):
    now = time.monotonic()
    children, sims, builds = parse_ps(output("ps", "-axo", "pid=,ppid=,command="))
    if any(udid not in names for udid in sims.values()):
        names.update(pool_names(output("xcrun", "simctl", "list", "devices")))
        for udid in sims.values():
            names.setdefault(udid, "other")
    keys = output(
        "sysctl", "-n", "kern.memorystatus_vm_pressure_level", "kern.memorystatus_level",
        "vm.swapusage", "vm.loadavg",
    ).splitlines()
    return {
        "ts": round(time.time(), 1),
        "pressure": int(keys[0]),
        "free_percent": int(keys[1]),
        "system_used_gb": system_used_gb(output("vm_stat")),
        "swap": keys[2].split("used = ")[1].split()[0],
        "load": float(keys[3].split()[1]),
        "sims": [
            {"device": names[udid], **group(pid, children, last, now)}
            for pid, udid in sorted(sims.items())
        ],
        "xcodebuild": [
            {"action": action, **group(pid, children, last, now)}
            for pid, action in sorted(builds.items())
        ],
    }


def system_used_gb(vm_stat):
    """Memory that cannot be dropped: anonymous + wired + what the compressor occupies."""
    page = int(re.search(r"page size of (\d+) bytes", vm_stat).group(1))
    pages = sum(
        int(re.search(rf"^{name}:\s+(\d+)", vm_stat, re.M).group(1))
        for name in ("Anonymous pages", "Pages wired down", "Pages occupied by compressor")
    )
    return round(pages * page / 2**30, 3)


def pool_names(text):
    return {
        m["udid"]: m["name"]
        for m in (POOL_NAME.match(line.strip()) for line in text.splitlines())
        if m
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", required=True, help="NDJSON file to append to")
    parser.add_argument("--seconds", type=float, default=600)
    parser.add_argument("--interval", type=float, default=3)
    args = parser.parse_args()
    end = time.monotonic() + args.seconds
    names, last = {}, {}
    with open(args.out, "a", encoding="utf-8") as out:
        while time.monotonic() < end:
            row = sample(names, last)
            if row["sims"] or row["xcodebuild"]:
                out.write(json.dumps(row) + "\n")
                out.flush()
            time.sleep(args.interval)


if __name__ == "__main__":
    sys.exit(main())
