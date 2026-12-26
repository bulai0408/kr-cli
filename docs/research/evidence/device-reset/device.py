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

    def together(self, *commands):
        children = [self.start(*c) if isinstance(c, tuple) else self.start(*c["args"], text=c["text"]) for c in commands]
        late, out = False, []
        for c in children:
            try:
                out.append(self.finish(c))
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
        """(seconds, "reset" or "shut down instead", what it ended)"""
        began = time.time()
        self.end, ended = began + LIMIT, {}
        try:
            jobs = self.jobs()
            old = jobs.get("com.apple.SpringBoard")
            ended["list_s"] = round(time.time() - began, 2)
            ended["left"] = sorted(x.split(".", 6)[-1] for x in jobs if x.startswith(ONESHOT))
            # First SpringBoard: while it does not answer, `simctl terminate` and `ui` do not either.
            self.sim("spawn", self.udid, "launchctl", "kickstart", "-k", SPRINGBOARD)
            ended["kickstart_s"] = round(time.time() - began, 2)
            while True:
                jobs = self.jobs()
                ended["now"] = [old, jobs.get("com.apple.SpringBoard")]
                if jobs.get("com.apple.SpringBoard", old) != old:
                    break
                time.sleep(0.1)
            ended["springboard_s"] = round(time.time() - began, 2)
            u = self.udid
            apps = [re.sub(r"^UIKitApplication:|\[.*", "", x) for x in jobs if x.startswith("UIKitApplication:")]
            ended["apps"] = [a for a in apps if not a.startswith("com.apple.")]
            self.together(
                *(("terminate", u, a) for a in apps),
                *(("spawn", u, "launchctl", "kill", "SIGKILL", f"user/foreground/{x}") for x in jobs if x.startswith(ONESHOT)),
                ("status_bar", u, "clear"),
                *(("ui", u, k, CLEAN[k]) for k in ("appearance", "increase_contrast", "content_size")),
                {"args": ("pbcopy", u), "text": ""})
            how = "reset"
        except TooSlow:
            how = "shut down instead"
        self.end = None
        took = round(time.time() - began, 2)
        if how != "reset":
            self.off()
            self.boot(300)
        return took, how, ended

    def off(self):
        self.sim("shutdown", self.udid, limit=90)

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
