#!/usr/bin/env python3
"""Question 3: real tests after a mess, with the cheap reset or with a shutdown and boot between.

    kr lock sim -- python3 control.py <kr-exp device> <out dir> <reset|cold>...

For each mode, one pass: a mess, then the reset or the shutdown, then a real test that must pass.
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
from residue import APP, Device, sh, sim

LANDSCAPE_SENSITIVE = [
    "PlayerControlLayerUITests/testAWidePictureFillsTheWidthAndTheControlsKeepTheirPlaces",
    "PlayerControlLayerUITests/testAVerticalPictureIsCentredAndTheControlsKeepTheirPlaces",
]
REAL = LANDSCAPE_SENSITIVE + [
    "WrongPasswordUITests",
    "SearchUITests/testMoviesAndLibraryMusicShareTheResults",
    "PluginViewsUITests/testPlayAndPauseWorkWithThePanelOpen",
    "PlayerControlLayerUITests/testTheStatusBarNeverShowsNotEvenWithTheControls",
]


def main():
    d, out = Device(sys.argv[1]), pathlib.Path(sys.argv[2])
    (out / "logs").mkdir(parents=True, exist_ok=True)
    count = 0

    def note(**row):
        line = json.dumps({"t": round(time.time(), 1), **row}, ensure_ascii=False)
        print(line, flush=True)
        with open(out / "control.ndjson", "a", encoding="utf-8") as f:
            f.write(line + "\n")

    def test(name):
        nonlocal count
        count += 1
        log = out / "logs" / f"{sys.argv[3]}-{count:02}-{re.sub('[^A-Za-z]+', '-', name)}-{int(time.time())}.log"
        began = time.time()
        code, text = lane.run(d.udid, name, log)
        error = re.search(r"error: (.*)", text)
        return {"test": name, "exit": code, "s": round(time.time() - began, 1), "error": error and error[1][:220]}

    def springboard():
        """The SpringBoard of our own device: (pid, start time), found below its launchd_sim."""
        rows = [x.split(None, 2) for x in sh("ps", "-axo", "pid=,ppid=,command=").splitlines()]
        rows = [r for r in rows if len(r) == 3]
        root = [r[0] for r in rows if r[2].startswith("launchd_sim ") and d.udid in r[2]]
        assert len(root) == 1, root
        found = [r[0] for r in rows if r[1] == root[0] and "/SpringBoard.app/SpringBoard" in r[2]]
        assert len(found) == 1, found
        return int(found[0]), sh("ps", "-o", "lstart=", "-p", found[0])

    def freeze():
        pid, started = springboard()
        assert sh("ps", "-o", "lstart=", "-p", str(pid)) == started
        os.kill(pid, signal.SIGSTOP)
        return {"test": "SpringBoard stopped answering (SIGSTOP)", "exit": 0}

    def hang(sig):
        log = out / "logs" / f"hang-{sig.name}-{int(time.time())}.log"
        products = lane.REPO / "build/VerifyApp/ios/DerivedData/Build/Products"
        with open(log, "w") as f:
            child = subprocess.Popen(
                ["xcodebuild", "test-without-building", "-xctestrun", str(next(products.glob("*.xctestrun"))),
                 "-destination", f"id={d.udid}", "-collect-test-diagnostics", "never",
                 "-only-testing:KrillUITests-iOS/KrExpUITests/testHangInLandscape"],
                stdout=f, stderr=subprocess.STDOUT, start_new_session=True,
                env=os.environ | {"TEST_RUNNER_KRILL_REPO": str(lane.REPO)})
        end = time.time() + 180
        while "KR_EXP_HANGS" not in log.read_text(errors="replace") and time.time() < end and child.poll() is None:
            time.sleep(0.5)
        running = child.poll() is None
        if running:  # Our own child, not waited for yet: the ID is still its own.
            os.killpg(child.pid, sig)
        try:
            child.wait(20)
        except subprocess.TimeoutExpired:
            os.killpg(child.pid, signal.SIGKILL)
            child.wait()
        return {"test": f"stopped midway with {sig.name}", "exit": 0 if running else "ended before"}

    def between(mode):
        began = time.time()
        if mode == "cold":
            d.off()
            d.boot()
        else:
            old = springboard()
            sim("terminate", d.udid, APP)
            sim("status_bar", d.udid, "clear")
            d.spawn("launchctl", "kickstart", "-k", "user/foreground/com.apple.SpringBoard")
            if springboard() == old:
                d.spawn("launchctl", "stop", "com.apple.SpringBoard")
            end = time.time() + 60
            while time.time() < end:
                try:
                    if springboard() != old:
                        break
                except AssertionError:
                    pass
                time.sleep(0.2)
        return round(time.time() - began, 1)

    messes = [
        lambda: {"test": "none", "exit": 0},
        lambda: test("KrExpUITests/testLeaveLandscape"),
        lambda: hang(signal.SIGTERM),
        lambda: hang(signal.SIGKILL),
        lambda: test("KrExpUITests/testLeaveAlert"),
        freeze,
    ]
    order = [2, 0, 1, 3, 4, 5]  # which real test follows which mess
    note(step="boot", s=d.boot())
    for turn, mode in enumerate(sys.argv[3:]):
        for mess, real in zip(messes, order):
            made = mess()
            took = between(mode)
            probe = test("KrExpUITests/testProbe") if made["test"].endswith("LeaveAlert") else None
            note(turn=turn, mode=mode, mess=made["test"], mess_exit=made["exit"], mess_error=made.get("error"),
                 between_s=took, probe=probe and probe["exit"], real=test(REAL[real]))
    note(step="end", s=d.off())


if __name__ == "__main__":
    main()
