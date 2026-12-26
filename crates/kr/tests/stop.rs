//! What becomes of the simulator when `kr pool lease` is told to stop, or is killed (ADR 0036 §3
//! and §4): real processes and signals, with a script in place of `xcrun`.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use kr_sim::DeviceLocks;

const PROJECT: &str = r#"
[project]
name = "Stop"

[simulators]
runtime = "iOS 18.6"

[simulators.devices.default]
device_type = "iPhone 16 Pro"
count = 2
"#;

const FIRST: &str = "UDID-1";
const SECOND: &str = "UDID-2";

/// `simctl` for devices that are files in $SIMS: one is on while `<udid>.on` is there. While
/// there is `<udid>.shutdown-waits` or `<udid>.boot-waits`, that takes on, for 60 s at most.
const XCRUN: &str = r#"#!/bin/sh
cd "$SIMS" || exit 1
wait_for() {
    n=0
    while [ -e "$1" ] && [ $n -lt 600 ]; do sleep 0.1; n=$((n + 1)); done
}
case "$2 $3" in
"list runtimes") cat runtimes.json ;;
"list devices") cat devices.json ;;
shutdown*)
    echo "shutdown $3" >> calls
    wait_for "$3.shutdown-waits"
    if [ -e "$3.on" ]; then
        rm "$3.on"
        echo "off $3" >> calls
    else
        echo "Unable to shutdown device in current state: Shutdown" >&2
        exit 149
    fi ;;
bootstatus*)
    echo "boot $3" >> calls
    : > "$3.on"
    wait_for "$3.boot-waits" ;;
*) exit 1 ;;
esac
"#;

/// Says that it is there, does not mind SIGTERM, and goes on until `go` is there, for 40 s at
/// most.
const STUBBORN: &str = r#"trap '' TERM; cd "$SIMS"; echo "$KR_SIM_UDID" > "$TASK.has"
    n=0; while [ -d "$SIMS" ] && [ ! -e "$TASK.go" ] && [ $n -lt 400 ]; do sleep 0.1; n=$((n + 1)); done"#;
/// The same, but it ends at SIGTERM.
const PLAIN: &str = r#"cd "$SIMS"; echo "$KR_SIM_UDID" > "$TASK.has"
    n=0; while [ -d "$SIMS" ] && [ ! -e "$TASK.go" ] && [ $n -lt 400 ]; do sleep 0.1; n=$((n + 1)); done"#;

struct Mac(tempfile::TempDir);

struct Kr {
    child: std::process::Child,
    stderr: PathBuf,
}

impl Drop for Kr {
    /// Should the test fail.
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Kr {
    fn signal(&self, signal: i32) {
        // SAFETY: plain kill(2) on the kr this test started, which is not reaped yet.
        unsafe { libc::kill(self.child.id() as i32, signal) };
    }

    fn is_over(&mut self) -> bool {
        self.child.try_wait().unwrap().is_some()
    }

    /// Its exit code, and what it said.
    fn ends_within(&mut self, most: Duration) -> (Option<i32>, String) {
        until(most, "kr ends", || self.is_over());
        let code = self.child.wait().unwrap().code();
        (code, std::fs::read_to_string(&self.stderr).unwrap())
    }
}

#[track_caller]
fn until(most: Duration, what: &str, mut is: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !is() {
        assert!(begun.elapsed() < most, "{what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

const SOON: Duration = Duration::from_secs(15);

impl Mac {
    fn new() -> Self {
        let mac = Self(tempfile::tempdir().unwrap());
        for dir in ["home", "repo/.git", "bin", "sims"] {
            std::fs::create_dir_all(mac.0.path().join(dir)).unwrap();
        }
        let fixture = |name: &str| {
            let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
            kr_exec::read_recording(&dir.join(name)).unwrap().stdout
        };
        let device = |name: &str, udid: &str| {
            serde_json::json!({
                "name": name, "udid": udid, "state": "Shutdown", "isAvailable": true,
                "deviceTypeIdentifier": "com.apple.CoreSimulator.SimDeviceType.iPhone-16-Pro",
            })
        };
        let devices = serde_json::json!({ "devices": {
            "com.apple.CoreSimulator.SimRuntime.iOS-18-6":
                [device("Stop-Verify-1", FIRST), device("Stop-Verify-2", SECOND)],
        }});
        let sysctl = format!(
            "#!/bin/sh\ncat <<'END'\n{}END\n",
            fixture("run/gate-default/002-sysctl.json")
        );
        for (file, text) in [
            ("repo/.kr.toml", PROJECT),
            ("sims/runtimes.json", &fixture("simctl/list-runtimes.json")),
            ("sims/devices.json", &devices.to_string()),
            ("sims/calls", ""),
            ("bin/xcrun", XCRUN),
            ("bin/sysctl", &sysctl),
        ] {
            let file = mac.0.path().join(file);
            std::fs::write(&file, text).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&file, mode).unwrap();
        }
        mac
    }

    fn sims(&self, name: &str) -> PathBuf {
        self.0.path().join("sims").join(name)
    }

    fn touch(&self, name: &str) {
        std::fs::write(self.sims(name), "").unwrap();
    }

    fn forget(&self, name: &str) {
        std::fs::remove_file(self.sims(name)).unwrap();
    }

    fn is_on(&self, udid: &str) -> bool {
        self.sims(&format!("{udid}.on")).exists()
    }

    /// What `simctl` was asked, and `off <udid>` each time that ended with a device off.
    fn calls(&self) -> Vec<String> {
        let calls = std::fs::read_to_string(self.sims("calls")).unwrap();
        calls.lines().map(str::to_owned).collect()
    }

    fn locks(&self) -> DeviceLocks {
        DeviceLocks::new(kr_sim::locks_dir(&self.0.path().join("state")))
    }

    fn kr(&self, task: &str, slots: u32) -> Command {
        let path = format!("{}:/usr/bin:/bin", self.0.path().join("bin").display());
        let mut command = Command::new(env!("CARGO_BIN_EXE_kr"));
        command
            .env_clear()
            .env("HOME", self.0.path().join("home"))
            .env("KR_STATE_DIR", self.0.path().join("state"))
            .env("PATH", path)
            .env("SIMS", self.0.path().join("sims"))
            .env("TASK", task)
            .env("KR_RESOURCES__SIM", slots.to_string())
            .env("KR_RESOURCES__LIGHT", slots.to_string())
            .env("NO_COLOR", "1")
            .current_dir(self.0.path().join("repo"));
        command
    }

    fn start(&self, mut command: Command) -> Kr {
        let stderr = tempfile::NamedTempFile::new_in(self.0.path()).unwrap();
        let (file, stderr) = stderr.keep().unwrap();
        let child = command.stderr(file).spawn().unwrap();
        Kr { child, stderr }
    }

    /// `kr pool lease <which> --task <task>` where `slots` is how many there are.
    fn lease(&self, task: &str, slots: u32, which: &[&str], script: &str) -> Kr {
        let mut command = self.kr(task, slots);
        command
            .args(["pool", "lease", "--task", task])
            .args(which)
            .args(["--", "sh", "-c", script]);
        self.start(command)
    }

    /// The device a task has got, once its command runs.
    fn device_of(&self, task: &str) -> String {
        let file = self.sims(&format!("{task}.has"));
        let read = || std::fs::read_to_string(&file).unwrap_or_default();
        until(SOON, "the command starts", || read().ends_with('\n'));
        read().trim().to_owned()
    }

    /// `kr lock light` for a command that does nothing; what it said.
    fn passes_by(&self) -> String {
        let mut command = self.kr("passes by", 2);
        command.args(["lock", "light", "--", "true"]);
        let (code, said) = self.start(command).ends_within(SOON);
        assert_eq!(code, Some(0), "{said}");
        said
    }

    /// Its kr is killed and its command ends, so [`FIRST`] stays on.
    fn leave_the_first_on(&self) {
        let mut kr = self.lease("killed", 1, &["--udid", FIRST], PLAIN);
        assert_eq!(self.device_of("killed"), FIRST);
        kr.signal(libc::SIGKILL);
        assert_eq!(kr.ends_within(SOON).0, None);
        self.touch("killed.go");
        until(SOON, "its command ends", || self.locks().is_free(FIRST));
        assert!(self.is_on(FIRST));
    }

    fn events(&self, kind: &str) -> usize {
        let dir = std::fs::read_dir(self.0.path().join("state/events")).into_iter();
        let files = dir.flatten().map(|f| f.unwrap().path());
        let text: String = files.map(|f| std::fs::read_to_string(f).unwrap()).collect();
        let events = text.lines().map(|l| serde_json::from_str(l).unwrap());
        events
            .filter(|e: &serde_json::Value| e["type"] == kind)
            .count()
    }
}

#[test]
fn a_stop_while_it_waits_for_a_slot_or_a_device_ends_it_at_once() {
    for (slots, waits_for) in [(1, "waiting for sim"), (2, "waiting for pool device")] {
        let mac = Mac::new();
        let mut holder = mac.lease("holder", slots, &[], PLAIN);
        assert_eq!(mac.device_of("holder"), FIRST);
        let mut waiter = mac.lease("waiter", slots, &["--udid", FIRST], PLAIN);
        let said = || std::fs::read_to_string(&waiter.stderr).unwrap();
        until(SOON, waits_for, || said().contains(waits_for));
        if slots == 2 {
            until(SOON, "it steps aside", || mac.events("device_wait") == 1);
        }
        let calls = mac.calls();
        let stopped = Instant::now();
        waiter.signal(libc::SIGTERM);
        let (code, said) = waiter.ends_within(Duration::from_secs(5));
        assert!(stopped.elapsed() < Duration::from_secs(3));
        assert_eq!(code, Some(128 + libc::SIGTERM), "{said}");
        assert!(
            said.contains("stopped by signal 15 while waiting"),
            "{said}"
        );
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(mac.calls(), calls, "it has no device to shut down");
        assert!(mac.is_on(FIRST) && !mac.locks().is_free(FIRST));
        mac.touch("holder.go");
        assert_eq!(holder.ends_within(SOON).0, Some(0));
        assert!(!mac.is_on(FIRST) && mac.locks().is_free(FIRST));
    }
}

#[test]
fn a_stop_during_the_boot_leaves_the_device_off_and_free() {
    let mac = Mac::new();
    mac.touch("UDID-1.boot-waits");
    let mut kr = mac.lease("mine", 1, &[], PLAIN);
    until(SOON, "it boots", || mac.is_on(FIRST));
    std::thread::sleep(Duration::from_millis(500));
    let stopped = Instant::now();
    kr.signal(libc::SIGTERM);
    let (code, said) = kr.ends_within(SOON);
    assert!(stopped.elapsed() < Duration::from_secs(10));
    assert_eq!(code, Some(128 + libc::SIGTERM), "{said}");
    assert!(!mac.is_on(FIRST) && mac.locks().is_free(FIRST));
    assert!(!mac.sims("mine.has").exists(), "nothing runs on it");
    assert_eq!(
        (mac.events("sim_leased"), mac.events("slot_released")),
        (0, 1)
    );
}

#[test]
fn a_stop_shuts_the_device_down_without_waiting_for_the_command() {
    let mac = Mac::new();
    let mut kr = mac.lease("mine", 1, &[], STUBBORN);
    assert_eq!(mac.device_of("mine"), FIRST);
    let stopped = Instant::now();
    kr.signal(libc::SIGTERM);
    until(SOON, "it is shut down", || !mac.is_on(FIRST));
    assert!(stopped.elapsed() >= Duration::from_millis(300));
    assert!(
        !kr.is_over() && !mac.locks().is_free(FIRST),
        "it still runs"
    );
    // What was asked for so early proves nothing: the command can boot the device again.
    mac.touch("UDID-1.on");
    std::thread::sleep(Duration::from_millis(500));
    assert!(mac.is_on(FIRST) && !mac.locks().is_free(FIRST));
    mac.touch("mine.go");
    let (code, said) = kr.ends_within(SOON);
    assert_eq!(code, Some(0), "its own: {said}");
    assert!(!mac.is_on(FIRST) && mac.locks().is_free(FIRST));
    let asked = ["shutdown UDID-1", "off UDID-1"];
    assert_eq!(
        mac.calls(),
        [&["shutdown UDID-1", "boot UDID-1"][..], &asked, &asked].concat()
    );
}

#[test]
fn a_kr_that_is_killed_soon_after_the_stop_has_shut_the_device_down() {
    // As Claude Code does it: SIGKILL 1.4 s after SIGTERM. The shutdown takes 3 s.
    let mac = Mac::new();
    let mut kr = mac.lease("mine", 1, &[], STUBBORN);
    assert_eq!(mac.device_of("mine"), FIRST);
    mac.touch("UDID-1.shutdown-waits");
    kr.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(1400));
    kr.signal(libc::SIGKILL);
    assert_eq!(kr.ends_within(SOON).0, None);
    let before = ["shutdown UDID-1", "boot UDID-1", "shutdown UDID-1"];
    assert_eq!(mac.calls(), before, "that was asked for in time");
    std::thread::sleep(Duration::from_millis(1600));
    assert!(mac.is_on(FIRST));
    mac.forget("UDID-1.shutdown-waits");
    until(SOON, "it is off", || !mac.is_on(FIRST));
    mac.touch("mine.go");
}

#[test]
fn a_device_is_not_free_before_the_early_request_is_over() {
    // Were it to come late, it would shut the device down under the next one.
    let mac = Mac::new();
    let mut kr = mac.lease("mine", 1, &["--name", "Stop-Verify-1"], STUBBORN);
    assert_eq!(mac.device_of("mine"), FIRST);
    mac.touch("UDID-1.shutdown-waits");
    kr.signal(libc::SIGTERM);
    until(SOON, "the early request", || mac.calls().len() == 3);
    mac.touch("mine.go");
    let mut next = mac.lease("next", 1, &["--name", "Stop-Verify-1"], PLAIN);
    std::thread::sleep(Duration::from_secs(3));
    assert!(!kr.is_over() && !mac.locks().is_free(FIRST));
    assert_eq!(mac.calls().len(), 3, "nor does anybody else touch it");
    mac.forget("UDID-1.shutdown-waits");
    assert_eq!(kr.ends_within(SOON).0, Some(0));
    assert_eq!(mac.device_of("next"), FIRST);
    std::thread::sleep(Duration::from_millis(500));
    assert!(mac.is_on(FIRST));
    mac.touch("next.go");
    assert_eq!(next.ends_within(SOON).0, Some(0));
}

#[test]
fn a_device_that_does_not_shut_down_costs_30_s_once_and_the_next_ones_take_another() {
    let mac = Mac::new();
    let mut bad = mac.lease("bad", 1, &[], STUBBORN);
    assert_eq!(mac.device_of("bad"), FIRST);
    // Already waits for the slot when that happens.
    let mut queued = mac.lease("queued", 1, &[], PLAIN);
    let said = || std::fs::read_to_string(&queued.stderr).unwrap();
    until(SOON, "it queues", || said().contains("waiting for sim"));
    mac.touch("UDID-1.shutdown-waits");
    let stopped = Instant::now();
    bad.signal(libc::SIGTERM);
    // The early request is what hangs; no other one is made after it.
    until(SOON, "the early request", || mac.calls().len() == 3);
    mac.touch("bad.go");
    let (code, said) = bad.ends_within(Duration::from_secs(40));
    let took = stopped.elapsed().as_secs_f64();
    assert!((30.0..36.0).contains(&took), "{took} s");
    assert_eq!(code, Some(128 + libc::SIGTERM), "{said}");
    assert!(said.contains("UDID-1 did not shut down in time"), "{said}");
    assert!(mac.locks().is_free(FIRST) && mac.locks().failed_lately(FIRST));
    let asked = |calls: &[String]| calls.iter().filter(|c| *c == "shutdown UDID-1").count();
    assert_eq!(
        asked(&mac.calls()),
        2,
        "before the boot, and once after the signal"
    );
    assert_eq!(mac.device_of("queued"), SECOND);
    mac.touch("queued.go");
    assert_eq!(queued.ends_within(SOON).0, Some(0));
    let mut next = mac.lease("next", 1, &[], PLAIN);
    assert_eq!(mac.device_of("next"), SECOND);
    // Better than nothing; and once it shuts down, all is well again.
    mac.forget("UDID-1.shutdown-waits");
    let mut last = mac.lease("last", 2, &[], PLAIN);
    assert_eq!(mac.device_of("last"), FIRST);
    assert!(!mac.locks().failed_lately(FIRST));
    for (kr, task) in [(&mut next, "next"), (&mut last, "last")] {
        mac.touch(&format!("{task}.go"));
        assert_eq!(kr.ends_within(SOON).0, Some(0));
    }
}

#[test]
fn a_second_stop_signal_ends_the_command_at_once_but_one_right_after_the_first_does_not() {
    let mac = Mac::new();
    let mut command = mac.kr("mine", 1);
    command.args(["lock", "light", "--", "sh", "-c", STUBBORN]);
    let mut kr = mac.start(command);
    mac.device_of("mine");
    let first = Instant::now();
    kr.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(300));
    kr.signal(libc::SIGINT);
    std::thread::sleep(Duration::from_millis(2000));
    assert!(!kr.is_over(), "that was the same one again");
    kr.signal(libc::SIGTERM);
    let (code, said) = kr.ends_within(SOON);
    // By itself that comes 15 s after the first.
    assert!(first.elapsed() < Duration::from_secs(8), "{said}");
    assert_eq!(code, Some(128 + libc::SIGKILL), "{said}");
}

#[test]
fn a_device_that_a_killed_kr_left_on_is_shut_down_by_the_next_one_once_nobody_uses_it() {
    let mac = Mac::new();
    let mut kr = mac.lease("mine", 2, &[], STUBBORN);
    assert_eq!(mac.device_of("mine"), FIRST);
    let mut other = mac.lease("other", 2, &[], PLAIN);
    assert_eq!(mac.device_of("other"), SECOND);
    kr.signal(libc::SIGKILL);
    assert_eq!(kr.ends_within(SOON).0, None);
    // Its command goes on, and still uses the device.
    let before = mac.calls();
    assert_eq!(mac.passes_by(), "");
    assert_eq!(mac.calls(), before);
    assert!(mac.is_on(FIRST) && mac.is_on(SECOND));

    mac.touch("mine.go");
    until(SOON, "its command ends", || mac.locks().is_free(FIRST));
    assert!(mac.is_on(FIRST));
    let said = mac.passes_by();
    assert_eq!(said, "shut down Stop-Verify-1, which `mine` had left on\n");
    assert!(!mac.is_on(FIRST) && mac.is_on(SECOND));
    let asked = ["shutdown UDID-1", "off UDID-1"].map(str::to_owned);
    assert_eq!(mac.calls(), [&before[..], &asked].concat());
    // The slot of that lease, and its device.
    assert_eq!(mac.events("slot_left"), 1);

    let before = mac.calls();
    assert_eq!(mac.passes_by(), "");
    assert_eq!(mac.calls(), before, "nothing is left to do");
    mac.touch("other.go");
    assert_eq!(other.ends_within(SOON).0, Some(0));
}

#[test]
fn a_kr_killed_before_it_asked_again_leaves_that_to_the_next_one() {
    let mac = Mac::new();
    let mut kr = mac.lease("mine", 1, &[], STUBBORN);
    assert_eq!(mac.device_of("mine"), FIRST);
    kr.signal(libc::SIGTERM);
    until(SOON, "it is shut down", || !mac.is_on(FIRST));
    // The command boots it again.
    mac.touch("UDID-1.on");
    kr.signal(libc::SIGKILL);
    assert_eq!(kr.ends_within(SOON).0, None);
    mac.touch("mine.go");
    until(SOON, "its command ends", || mac.locks().is_free(FIRST));
    assert!(mac.is_on(FIRST));
    mac.passes_by();
    assert!(!mac.is_on(FIRST));
}

#[test]
fn a_clean_up_that_hangs_delays_nobody_who_queues_and_lets_go_when_it_is_stopped() {
    let mac = Mac::new();
    let light = |task: &str| {
        let mut command = mac.kr(task, 1);
        command.args(["lock", "light", "--", "sh", "-c", PLAIN]);
        mac.start(command)
    };
    let mut holder = light("holder");
    mac.device_of("holder");
    let mut queued = light("queued");
    let said = || std::fs::read_to_string(&queued.stderr).unwrap();
    until(SOON, "it queues", || said().contains("waiting for light"));
    mac.leave_the_first_on();
    mac.touch("UDID-1.shutdown-waits");
    let before = mac.calls().len();
    let mut cleaner = light("cleaner");
    until(SOON, "it cleans up", || mac.calls().len() > before);

    mac.touch("holder.go");
    let freed = Instant::now();
    mac.device_of("queued");
    assert!(freed.elapsed() < Duration::from_secs(5));
    assert_eq!(holder.ends_within(SOON).0, Some(0));
    // Whoever wants the device waits for it as if it were leased.
    let mut wants = mac.lease("wants", 1, &["--udid", FIRST], PLAIN);
    until(SOON, "it waits for the device", || {
        mac.events("device_wait") == 1
    });
    assert!(!mac.locks().is_free(FIRST) && !cleaner.is_over());

    let stopped = Instant::now();
    cleaner.signal(libc::SIGTERM);
    let (code, said) = cleaner.ends_within(SOON);
    assert!(stopped.elapsed() < Duration::from_secs(5));
    assert_eq!(code, Some(128 + libc::SIGTERM), "{said}");
    assert!(!said.contains("Stop-Verify-1"), "{said}");
    assert!(!mac.locks().failed_lately(FIRST), "that says nothing");
    until(SOON, "it is asked before it boots", || {
        mac.calls().len() > before + 1
    });
    mac.forget("UDID-1.shutdown-waits");
    assert_eq!(mac.device_of("wants"), FIRST);
    std::thread::sleep(Duration::from_millis(500));
    assert!(mac.is_on(FIRST), "nothing of the clean-up comes late");
    for (kr, task) in [(&mut wants, "wants"), (&mut queued, "queued")] {
        mac.touch(&format!("{task}.go"));
        assert_eq!(kr.ends_within(SOON).0, Some(0));
    }
    assert!(!mac.is_on(FIRST));
}
