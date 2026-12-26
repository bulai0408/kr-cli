#!/usr/bin/env python3
"""Step 0 of ADR 0037: real tests on a device that was reset instead of shut down.

    python3 step0.py plan <dir> screen|control|share    write the jobs
    python3 step0.py lane <dir> <kr-exp device>         do them, one kr lease after the other

Jobs: `cold` shuts down, boots and runs a real test. `control` makes a mess and runs the test with
nothing in between. `share` makes a mess, resets, reads the device back and runs the test. When a
share fails, 10 cold runs of the same test (and 3 more after a reset) go to the front at once.
Every job adds one line to <dir>/rows.ndjson.
"""
import json
import os
import pathlib
import random
import re
import shutil
import signal
import subprocess
import sys
import time

from device import CLEAN, Device
import lane

lane.LIMIT = 150
OWN = "KrExpUITests/"
# Fails on a device left in landscape. (testAVerticalPicture... does not: it passed in a control.)
UPRIGHT = "PlayerControlLayerUITests/testAWidePictureFillsTheWidthAndTheControlsKeepTheirPlaces"
MESSES = ("landscape", "sigterm", "sigkill", "alert", "frozen", "settings")
FOR_LEASE = 8 * 60  # no new job after this; kr ends the lease at 14 minutes


def queue():
    out = subprocess.run(["kr", "queue", "--json"], capture_output=True, text=True, timeout=30).stdout
    sim = next(r for r in json.loads(out)["resources"] if r["resource"] == "sim")
    ours = sum(h.get("project") == "kr-exp" for h in sim["holders"])
    others_wait = [w for k in ("waiters", "device_waiters") for w in sim[k] if w.get("project") != "kr-exp"]
    return len(sim["holders"]) - ours, len(others_wait), len(sim["holders"])


def pressure():
    """1 normal, 2 warning, 4 critical."""
    return int(subprocess.run(["sysctl", "-n", "kern.memorystatus_vm_pressure_level"], capture_output=True, text=True).stdout)


def claim(root):
    """The next job nobody has, the urgent ones first."""
    for path in sorted((root / "urgent").glob("*.json")) + sorted((root / "jobs").glob("*.json")):
        try:
            os.close(os.open(root / "claims" / path.name, os.O_CREAT | os.O_EXCL))
        except FileExistsError:
            continue
        return json.loads(path.read_text())
    return None


class Batch:
    def __init__(self, root):
        self.root, self.d = root, Device()

    def test(self, name, job):
        log = self.root / "logs" / f"{job}-{re.sub('[^A-Za-z]+', '-', name)}.log"
        began = time.time()
        code, text = lane.run(self.d.udid, name, log)
        error, probe = re.search(r"error: (.*)", text), re.search(r"KR_EXP_PROBE (.*)", text)
        if code == 0:
            shutil.rmtree(log.with_suffix(".xcresult"), ignore_errors=True)
        ran = len(re.findall(r"Test Case '.*' (?:passed|failed) \(", text))
        row = {"test": name, "exit": code, "ran": ran, "s": round(time.time() - began, 1), "error": error and error[1][:240]}
        return row | ({"probe": json.loads(probe[1])} if probe else {})

    def hang(self, sig, job):
        log = self.root / "logs" / f"{job}-hang.log"
        products = lane.REPO / "build/VerifyApp/ios/DerivedData/Build/Products"
        with open(log, "w") as f:
            child = subprocess.Popen(
                ["xcodebuild", "test-without-building", "-xctestrun", str(next(products.glob("*.xctestrun"))),
                 "-destination", f"id={self.d.udid}", "-collect-test-diagnostics", "never",
                 "-only-testing:KrillUITests-iOS/KrExpUITests/testHangInLandscape"],
                stdout=f, stderr=subprocess.STDOUT, start_new_session=True,
                env=os.environ | {"TEST_RUNNER_KRILL_REPO": str(lane.REPO)})
        end = time.time() + 120
        while "KR_EXP_HANGS" not in log.read_text(errors="replace") and time.time() < end and child.poll() is None:
            time.sleep(0.5)
        hung = child.poll() is None and "KR_EXP_HANGS" in log.read_text(errors="replace")
        if child.poll() is None:  # our own child, not waited for: the ID is still its own
            os.killpg(child.pid, sig)
        try:
            child.wait(20)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()
        return hung

    def make(self, mess, job):
        """Makes the mess; whether it is really there. Returns (made, what `thaw` needs)."""
        u, d = self.d.udid, self.d
        if mess == "landscape":
            return self.test(OWN + "testLeaveLandscape", job)["exit"] == 0, None
        if mess in ("sigterm", "sigkill"):
            return self.hang(getattr(signal, mess.upper()), job), None
        if mess == "alert":  # the system asks only once per installation of the runner
            for runner in re.findall(r'CFBundleIdentifier = "?([\w.-]*xctrunner)"?;', d.sim("listapps", u)):
                d.sim("uninstall", u, runner)
            return self.test(OWN + "testLeaveAlert", job)["exit"] == 0, None
        if mess == "frozen":
            return True, d.freeze()
        if mess == "settings":
            for args in (("ui", u, "appearance", "dark"), ("ui", u, "increase_contrast", "enabled"),
                         ("ui", u, "content_size", "accessibility-large"),
                         ("status_bar", u, "override", "--time", "9:41", "--batteryLevel", "7")):
                d.sim(*args)
            d.sim("pbcopy", u, text="left")
            got = d.read()
            return all(got[k] != CLEAN[k] for k in CLEAN), None
        return True, None

    def do(self, job):
        d, kind, mess = self.d, job["kind"], job.get("mess", "none")
        row = dict(job) | {"t": round(time.time()), "device": d.name, "load": round(os.getloadavg()[0]), "others": queue()[0], "busy": queue()[2]}
        if kind in ("cold", "control"):
            d.off()
            row["boot_s"] = d.boot(300)
        if kind != "cold":
            row["made"], frozen = self.make(mess, job["id"])
            try:
                if kind == "share":
                    row["pressure"] = pressure()
                    row["reset_s"], row["how"], row["ended"] = d.reset()
                    row["boot_s"] = d.boot(10)
                    if row["boot_s"] is None:
                        row["how"] = "no answer after the reset"
                        d.off()
                        d.boot(300)
                if not (frozen and kind == "control"):
                    row["read"] = {k: v for k, v in d.read().items() if v != CLEAN[k]}
                    row["left"] = {k: v for k, v in d.leftovers().items() if v}
                if mess == "alert":
                    row["probe"] = self.test(OWN + "testProbe", job["id"] + "-probe").get("probe", {}).get("alerts")
                row["real"] = self.test(job["test"], job["id"])
            finally:
                if frozen:
                    d.thaw(frozen)
        else:
            row["real"] = self.test(job["test"], job["id"])
        with open(self.root / "rows.ndjson", "a", encoding="utf-8") as f:
            f.write(json.dumps(row, ensure_ascii=False) + "\n")
        if kind == "share" and row["real"]["exit"] != 0 and not job.get("again"):
            for i in range(13):
                again = {"id": f"{job['id']}-{'cold' if i < 10 else 'again'}{i:02}", "test": job["test"], "again": job["id"],
                         "kind": "cold" if i < 10 else "share"} | ({} if i < 10 else {"mess": mess})
                (self.root / "urgent" / f"{again['id']}.json").write_text(json.dumps(again))

    def run(self):
        began, first = time.time(), True
        while time.time() - began < FOR_LEASE and queue()[1] == 0:
            job = claim(self.root)
            if job is None:
                return
            if first and job["kind"] == "share":  # so that no share follows a cold boot directly
                self.test(OWN + "testProbe", job["id"] + "-first")
            first = False
            self.do(job)


def left(root):
    return any(not (root / "claims" / p.name).exists() for k in ("urgent", "jobs") for p in (root / k).glob("*.json"))


def plan(root, what):
    for x in ("jobs", "urgent", "claims", "logs"):
        (root / x).mkdir(parents=True, exist_ok=True)
    tests = (pathlib.Path(__file__).parent / "tests.txt").read_text().split()
    if what == "screen":
        jobs = [{"kind": "cold", "test": t} for _ in range(2) for t in [UPRIGHT, *tests]]
    elif what == "control":
        jobs = [{"kind": k, "mess": m, "test": UPRIGHT if m in MESSES[:3] else tests[i]}
                for k in ("control", "share") for i, m in enumerate(MESSES)]
    else:
        messes = [m for m in MESSES for _ in range(29)] + ["none"] * 146
        jobs = [{"kind": "share", "mess": m, "test": UPRIGHT if m in MESSES[:3] else tests[i % len(tests)]}
                for i, m in enumerate(messes)]
        random.Random(37).shuffle(jobs)
    for i, job in enumerate(jobs):
        job = {"id": f"{what}-{i:03}"} | job
        (root / "jobs" / f"{job['id']}.json").write_text(json.dumps(job))
    print(len(jobs), "jobs")


def main():
    what, root = sys.argv[1], pathlib.Path(sys.argv[2])
    if what == "plan":
        plan(root, sys.argv[3])
    elif what == "batch":
        Batch(root).run()
    elif what == "lane":
        pool = lane.ROOT / "pool"
        while left(root):
            if queue()[1]:  # somebody waits for a simulator
                print(time.strftime("%H:%M:%S"), "others wait", flush=True)
                time.sleep(60)
                continue
            code = subprocess.run(["kr", "pool", "lease", "--name", sys.argv[3], "--task", "kr-exp step 0", "--max-hold", "14m", "--",
                                   sys.executable, "-B", __file__, "batch", str(root)], cwd=pool).returncode
            print(time.strftime("%H:%M:%S"), "lease ended", code, flush=True)
            if code:
                return code
            time.sleep(3)


if __name__ == "__main__":
    sys.exit(main())
