"""The reset that ADR 0037 describes, for the device of a kr lease. Only for kr-exp devices."""
import os
import re
import signal
import subprocess
import sys
import time
import pathlib

sys.path.insert(0, str(pathlib.Path(__file__).parent.parent / "warm-simulators"))

LIMIT = 10
ONESHOT = "com.apple.xpc.launchd.oneshot."  # what `simctl spawn` starts gets such a label
SPRINGBOARD = "user/foreground/com.apple.SpringBoard"
CLEAN = {"appearance": "light", "increase_contrast": "disabled", "content_size": "large", "status_bar": "", "pasteboard": ""}


class TooSlow(Exception):
    pass


class Device:
    def __init__(self):
        self.udid, self.name = os.environ["KR_SIM_UDID"], os.environ["KR_SIM_NAME"]
        assert self.name.startswith("kr-exp-"), self.name
        self.end = None  # the deadline of a reset under way

    def left(self, limit):
        if self.end is None:
            return limit
        left = self.end - time.time()
        if left <= 0:
            raise TooSlow
        return min(limit, left)

    def start(self, *args, text=None):
        child = subprocess.Popen(["xcrun", "simctl", *args], stdin=subprocess.PIPE if text is not None else subprocess.DEVNULL,
                                 stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
        if text is not None:
            child.stdin.write(text)
            child.stdin.close()
            child.stdin = None
        return child

    def finish(self, child, limit=30):
        try:
            return child.communicate(timeout=self.left(limit))[0].strip()
        except (subprocess.TimeoutExpired, TooSlow):
            child.kill()  # our own child, not waited for
            child.communicate()
            raise TooSlow from None

    def sim(self, *args, text=None, limit=30):
        return self.finish(self.start(*args, text=text), limit)

    def together(self, *commands, codes=False):
        """Runs them at the same time; their outputs, or their exit codes."""
        children = [self.start(*c) if isinstance(c, tuple) else self.start(*c["args"], text=c["text"]) for c in commands]
        late, out = False, []
        for c in children:
            try:
                text = self.finish(c)
                out.append(c.returncode if codes else text)
            except TooSlow:
                late = True
        if late:
            raise TooSlow
        return out

    def jobs(self):
        """label -> pid of what the device's launchd runs, without this `launchctl` itself."""
        rows = [x.split("\t") for x in self.sim("spawn", self.udid, "launchctl", "list").splitlines()[1:]]
        return {r[2]: int(r[0]) for r in rows if len(r) == 3 and r[0].isdigit()
                and not (r[2].startswith(ONESHOT) and r[2].endswith(".launchctl"))}

    def below(self):
        """pid -> command of the processes below this device's launchd_sim."""
        out = subprocess.run(["ps", "-axo", "pid=,ppid=,command="], capture_output=True, text=True).stdout
        rows = [x.split(None, 2) for x in out.splitlines()]
        rows = [(int(r[0]), int(r[1]), r[2]) for r in rows if len(r) == 3]
        todo = [p for p, _, c in rows if c.startswith("launchd_sim ") and self.udid in c]
        assert len(todo) == 1, todo
        kids = {}
        while todo:
            at = todo.pop()
            for p, parent, c in rows:
                if parent == at:
                    kids[p] = c
                    todo.append(p)
        return kids

    def reset(self):
        """(seconds, how, what it did). `how` is "reset", or why the device was shut down instead:
        "over the limit", "apps left" or "command failed"."""
        began = time.time()
        self.end, did = began + LIMIT, {}
        mark = lambda name: did.update({name: round(time.time() - began, 2)})
        ours = lambda jobs: [x for x in jobs if x.startswith(("UIKitApplication:", ONESHOT))]
        try:
            jobs = self.jobs()
            old = jobs.get("com.apple.SpringBoard")
            mark("list_s")
            did["ended"] = [x for x in ours(jobs) if not x.startswith("UIKitApplication:com.apple.")]
            # 1. The device's launchd ends the apps. A new SpringBoard would take them over, and the
            # first `simctl terminate` after it goes to the old one and is lost (lost_terminate.py).
            # A job that ended by itself meanwhile makes `kill` fail: step 4 is what counts.
            self.together(*(("spawn", self.udid, "launchctl", "kill", "SIGKILL", f"user/foreground/{x}") for x in ours(jobs)))
            mark("apps_s")
            # 2. A new SpringBoard.
            codes = self.together(("spawn", self.udid, "launchctl", "kickstart", "-k", SPRINGBOARD), codes=True)
            mark("kickstart_s")
            while self.jobs().get("com.apple.SpringBoard", old) == old:
                time.sleep(0.1)
            mark("springboard_s")
            # 3. What a shutdown would not clear, and the status bar.
            codes += self.together(
                ("status_bar", self.udid, "clear"),
                *(("ui", self.udid, k, CLEAN[k]) for k in ("appearance", "increase_contrast", "content_size")),
                {"args": ("pbcopy", self.udid), "text": ""}, codes=True)
            mark("settings_s")
            # 4. Nothing of the task before may still run.
            did["still"] = [x for x in ours(self.jobs()) if not x.startswith("UIKitApplication:com.apple.")]
            did["codes"] = codes
            how = "apps left" if did["still"] else "command failed" if any(codes) else "reset"
        except TooSlow:
            how = "over the limit"
        self.end = None
        took = round(time.time() - began, 2)
        if how != "reset":
            did["off_s"] = self.off()
        return took, how, did

    def off(self):
        """Seconds it took, or about 90 when it did not end by then: kr shuts the device down after the lease anyway."""
        began = time.time()
        try:
            self.sim("shutdown", self.udid, limit=90)
        except TooSlow:
            pass
        return round(time.time() - began, 2)

    def boot(self, limit):
        """Seconds until the device answers, or None when it did not within the limit."""
        began = time.time()
        try:
            self.sim("bootstatus", self.udid, "-b", limit=limit)
        except TooSlow:
            return None
        return round(time.time() - began, 2)

    def read(self):
        """What the host can read back; equal to CLEAN on a clean device."""
        u = self.udid
        got = self.together(*(("ui", u, k) for k in ("appearance", "increase_contrast", "content_size")),
                            ("status_bar", u, "list"), ("pbpaste", u))
        got[3] = "\n".join(got[3].splitlines()[1:]).strip().strip("=").strip()
        return dict(zip(CLEAN, got))

    def leftovers(self):
        """Programs of `simctl spawn`, and processes of installed apps, that still run."""
        return {"spawned": sorted(x.split(".", 6)[-1] for x in self.jobs() if x.startswith(ONESHOT)),
                "of_apps": sorted({c.split("/Containers/")[1].split("/", 3)[-1][:80] for c in self.below().values()
                                   if "/Containers/Bundle/" in c})}

    def freeze(self):
        """Stops SpringBoard with SIGSTOP; returns what `thaw` needs."""
        pid = self.jobs()["com.apple.SpringBoard"]
        assert "/SpringBoard.app/SpringBoard" in self.below()[pid]  # below our own device's launchd_sim
        started = self.born(pid)
        os.kill(pid, signal.SIGSTOP)
        return pid, started

    @staticmethod
    def born(pid):
        return subprocess.run(["ps", "-o", "lstart=,command=", "-p", str(pid)], capture_output=True, text=True).stdout

    def thaw(self, frozen):
        pid, started = frozen
        if started and self.born(pid) == started:
            os.kill(pid, signal.SIGCONT)
