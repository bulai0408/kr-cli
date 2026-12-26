#!/usr/bin/env python3
"""Sample the CPU seconds and memory of the booted simulators, once a second.

Read-only: it starts no simulator and signals nothing. One JSON line per sample.

For each booted kr-exp device, over `launchd_sim` and all its descendants:
- `cpu`: CPU seconds of this boot. Each process counts with the last value read, also after it
  exited. What a process used after its last reading is missed.
- `cpu_tree`: own CPU of the live processes plus that of children they reaped. This also has the
  processes that lived less than a second, but only those whose parent is still there.
- `gb`: sum of the physical footprints. `top`: CPU seconds by program, the ten largest.
Other booted simulators appear only as a count with their CPU and memory.

It reads processes with libproc, not `ps`: `ps` reads every process's arguments, and on a Mac
that is paging one call took 21 s.
"""

import argparse
import collections
import ctypes
import json
import os
import re
import subprocess
import sys
import time

LIBC = ctypes.CDLL(None)
UDID = re.compile(r"/Devices/([0-9A-F-]{36})/")


class BsdInfo(ctypes.Structure):  # struct proc_bsdinfo, <sys/proc_info.h>
    _fields_ = [(n, ctypes.c_uint32) for n in (
        "flags", "status", "xstatus", "pid", "ppid", "uid", "gid", "ruid", "rgid", "svuid",
        "svgid", "rfu")] + [("comm", ctypes.c_char * 16), ("name", ctypes.c_char * 32)] + [
        (n, ctypes.c_uint32) for n in ("nfiles", "pgid", "pjobc", "tdev", "tpgid")] + [
        ("nice", ctypes.c_int32), ("start_s", ctypes.c_uint64), ("start_us", ctypes.c_uint64)]


class Rusage(ctypes.Structure):  # struct rusage_info_v2, <sys/resource.h>
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [(n, ctypes.c_uint64) for n in (
        "user", "system", "pkg_idle_wkups", "interrupt_wkups", "pageins", "wired", "resident",
        "footprint", "start", "exit", "child_user", "child_system", "child_pkg", "child_int",
        "child_pageins", "child_elapsed", "read", "written")]


class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


BASE = Timebase()
LIBC.mach_timebase_info(ctypes.byref(BASE))
SCALE = BASE.numer / BASE.denom / 1e9
PIDS = (ctypes.c_int32 * 32768)()


def processes():
    """pid -> (ppid, name) of every process that can be read."""
    found = {}
    for pid in PIDS[:LIBC.proc_listallpids(PIDS, ctypes.sizeof(PIDS))]:
        info = BsdInfo()
        size = ctypes.sizeof(info)
        if LIBC.proc_pidinfo(pid, 3, ctypes.c_uint64(0), ctypes.byref(info), size) == size:
            found[pid] = (info.ppid, (info.name or info.comm).decode(errors="replace"))
    return found


def usage(pid):
    info = Rusage()
    if LIBC.proc_pid_rusage(pid, 2, ctypes.byref(info)) != 0:
        return None
    own = (info.user + info.system) * SCALE
    return info.start, own, (info.child_user + info.child_system) * SCALE, info.footprint


def output(*args):
    return subprocess.run(args, capture_output=True, text=True, errors="replace").stdout


def names():
    text = output("xcrun", "simctl", "list", "devices")
    found = re.finditer(r"^\s*(kr-exp-\S+) \(([0-9A-F-]{36})\)", text, re.M)
    return {m[2]: m[1] for m in found}


def system_used_gb():
    text = output("vm_stat")
    page = int(re.search(r"page size of (\d+) bytes", text)[1])
    names = ("Anonymous pages", "Pages wired down", "Pages occupied by compressor")
    return round(page * sum(int(re.search(rf"^{n}:\s+(\d+)", text, re.M)[1]) for n in names) / 2**30, 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", required=True)
    parser.add_argument("--seconds", type=float, default=600)
    parser.add_argument("--interval", type=float, default=1)
    args = parser.parse_args()
    end = time.monotonic() + args.seconds
    # Once, before the clock runs: `simctl` can hang for minutes on a busy Mac.
    known = names()
    devices = {}  # launchd_sim (pid, start) -> device name or "other"
    boots = {}  # launchd_sim (pid, start) -> {(pid, start): (cpu, program)}
    with open(args.out, "a", encoding="utf-8") as out:
        while time.monotonic() < end:
            began = time.monotonic()
            all_of_them = processes()
            children = collections.defaultdict(list)
            for pid, (ppid, _) in all_of_them.items():
                children[ppid].append(pid)
            row = {"ts": round(time.time(), 2), "load": round(os.getloadavg()[0], 1), "sims": {},
                   "others": {"n": 0, "cpu_tree": 0.0, "gb": 0.0}}
            for root in [p for p, (_, name) in all_of_them.items() if name == "launchd_sim"]:
                if not (first := usage(root)):
                    continue
                boot = (root, first[0])
                if boot not in devices:
                    udid = UDID.search(output("ps", "-o", "command=", "-p", str(root)))
                    if not udid:
                        continue
                    devices[boot] = known.get(udid[1], "other")
                live, todo = [], [root]
                while todo:
                    pid = todo.pop()
                    todo += children.get(pid, ())
                    if u := usage(pid):
                        live.append((pid, u))
                gb = sum(u[3] for _, u in live) / 2**30
                tree = sum(u[1] + u[2] for _, u in live)
                if devices[boot] == "other":
                    o = row["others"]
                    o["n"] += 1
                    o["cpu_tree"] = round(o["cpu_tree"] + tree, 1)
                    o["gb"] = round(o["gb"] + gb, 2)
                    continue
                seen = boots.setdefault(boot, {})
                for pid, u in live:
                    seen[(pid, u[0])] = (u[1], all_of_them[pid][1])
                by = collections.Counter()
                for cpu, program in seen.values():
                    by[program] += cpu
                row["sims"][devices[boot]] = {
                    "boot": root, "n": len(live), "cpu": round(sum(by.values()), 2),
                    "cpu_tree": round(tree, 2), "gb": round(gb, 3),
                    "top": {k: round(v, 1) for k, v in by.most_common(10)},
                }
            if int(began) % 5 == 0:
                keys = output("sysctl", "-n", "kern.memorystatus_vm_pressure_level", "vm.swapusage").splitlines()
                row["pressure"] = int(keys[0])
                row["swap"] = keys[1].split("used = ")[1].split()[0]
                row["used_gb"] = system_used_gb()
            out.write(json.dumps(row) + "\n")
            out.flush()
            time.sleep(max(0.0, args.interval - (time.monotonic() - began)))


if __name__ == "__main__":
    sys.exit(main())
