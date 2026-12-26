//! Multi-process tests of `kr lock` / `kr queue`: real processes compete for slots.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Machine {
    dir: tempfile::TempDir,
}

impl Machine {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("work")).unwrap();
        Self { dir }
    }

    fn log(&self) -> PathBuf {
        self.dir.path().join("log")
    }

    fn kr(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kr"));
        cmd.env_clear()
            .env("HOME", self.dir.path())
            .env("PATH", std::env::var("PATH").unwrap())
            .env("KR_STATE_DIR", self.dir.path().join("state"))
            .env("NO_COLOR", "1")
            .current_dir(self.dir.path().join("work"));
        cmd
    }

    /// `kr lock <res> -- sh -c <script>`; the script sees $LOG.
    fn lock(&self, res: &str, capacity: u32, script: &str) -> Child {
        self.kr()
            .args(["lock", res, "--", "sh", "-c", script])
            .env(
                format!("KR_RESOURCES__{}", res.to_uppercase()),
                capacity.to_string(),
            )
            .env("LOG", self.log())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// `kr lock build --task <task>` at capacity 1, from the same worktree every time.
    fn lock_task(&self, task: &str, script: &str) -> Child {
        self.kr()
            .args(["lock", "build", "--task", task, "--", "sh", "-c", script])
            .env("KR_RESOURCES__BUILD", "1")
            .env("LOG", self.log())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    /// Holds the build slot until [`Machine::release`].
    fn hold_build(&self) -> Child {
        let child = self.lock_task(
            "holder",
            "echo start holder >> \"$LOG\"; while [ -e \"$LOG\" ] && [ ! -e \"$LOG.go\" ]; do sleep 0.05; done",
        );
        self.wait_for_line("start holder");
        child
    }

    fn release(&self) {
        std::fs::write(self.dir.path().join("log.go"), "").unwrap();
    }

    fn waiting_tasks(&self) -> Vec<String> {
        self.queue_json()["resources"][0]["waiters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["task"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Starts a waiter and returns once `kr queue` lists `expected`.
    fn queue_task(&self, task: &str, expected: &[&str]) -> Child {
        let child = self.lock_task(task, &format!("echo start {task} >> \"$LOG\""));
        wait_until(Duration::from_secs(10), || self.waiting_tasks() == expected);
        child
    }

    fn starts(&self) -> Vec<String> {
        self.lines()
            .into_iter()
            .filter(|l| l.starts_with("start"))
            .collect()
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    fn wait_for_line(&self, line: &str) {
        wait_until(Duration::from_secs(10), || {
            self.lines().iter().any(|l| l == line)
        });
    }

    fn wait_for_line_with(&self, start: &str) {
        wait_until(Duration::from_secs(10), || {
            self.lines().iter().any(|l| l.starts_with(start))
        });
    }

    fn queue_json(&self) -> serde_json::Value {
        let out = self
            .kr()
            .args(["queue", "--json"])
            // Fixed capacities: unset ones would be suggested from this machine's hardware.
            .env("KR_RESOURCES__BUILD", "1")
            .env("KR_RESOURCES__SIM", "1")
            .env("KR_RESOURCES__LIGHT", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// The holder of resource number `res` in `kr queue`, once kr has recorded its command.
    /// The command itself can be a little ahead of that (#116).
    fn running(&self, res: usize) -> serde_json::Value {
        let mut held = serde_json::Value::Null;
        wait_until(Duration::from_secs(10), || {
            held = self.queue_json()["resources"][res]["holders"][0].clone();
            held["child_pid"].is_i64()
        });
        held
    }

    fn events(&self) -> Vec<serde_json::Value> {
        let dir = self.dir.path().join("state/events");
        let mut all = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            all.extend(text.lines().map(|l| serde_json::from_str(l).unwrap()));
        }
        all
    }
}

fn wait_until(limit: Duration, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < limit, "timed out after {limit:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn finish(mut child: Child, limit: Duration) -> i32 {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status.code().unwrap_or(-1);
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            panic!("kr did not finish within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn step(id: &str, secs: &str) -> String {
    format!("echo start {id} >> \"$LOG\"; sleep {secs}; echo end {id} >> \"$LOG\"")
}

/// Highest number of steps running at the same time, from the start/end log.
fn max_concurrency(lines: &[String]) -> usize {
    let (mut now, mut max) = (0usize, 0usize);
    for line in lines {
        if line.starts_with("start") {
            now += 1;
            max = max.max(now);
        } else if line.starts_with("end") {
            now -= 1;
        }
    }
    max
}

fn kill9(mut child: Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

fn kill_group(pgid: i64) {
    let _ = Command::new("kill")
        .args(["-9", &format!("-{pgid}")])
        .status();
}

/// SIGTERM to kr alone.
fn ask_to_stop(kr: &Child) {
    let kill = Command::new("kill").arg(kr.id().to_string()).status();
    assert!(kill.unwrap().success());
}

fn signal(child: &mut Child, name: &str) {
    assert!(
        Command::new("kill")
            .args([format!("-{name}"), child.id().to_string()])
            .status()
            .unwrap()
            .success()
    );
    child.wait().unwrap();
}

#[test]
fn a_waiter_stopped_by_a_signal_gets_its_place_back_when_it_returns() {
    for sig in ["TERM", "KILL"] {
        let m = Machine::new();
        let holder = m.hold_build();
        let mut a = m.queue_task("a", &["a"]);
        let b = m.queue_task("b", &["a", "b"]);

        signal(&mut a, sig);
        assert_eq!(m.waiting_tasks(), ["b"], "SIG{sig}");
        let a = m.queue_task("a", &["a", "b"]);

        m.release();
        for c in [holder, a, b] {
            assert_eq!(finish(c, Duration::from_secs(20)), 0);
        }
        assert_eq!(
            m.starts(),
            ["start holder", "start a", "start b"],
            "SIG{sig}"
        );
        let resumed: Vec<_> = m
            .events()
            .into_iter()
            .filter(|e| e["type"] == "slot_acquired")
            .map(|e| {
                (
                    e["fields"]["task"].clone(),
                    e["fields"]["resumed_place"].clone(),
                )
            })
            .collect();
        assert!(resumed.contains(&("a".into(), true.into())), "{resumed:?}");
    }
}

#[test]
fn a_waiter_that_returns_after_the_reservation_expired_joins_the_end() {
    let m = Machine::new();
    let holder = m.hold_build();
    let mut a = m.queue_task("a", &["a"]);
    let b = m.queue_task("b", &["a", "b"]);
    signal(&mut a, "KILL");

    let queue = m.dir.path().join("state/resources/build/queue");
    for entry in std::fs::read_dir(queue).unwrap() {
        std::fs::File::options()
            .write(true)
            .open(entry.unwrap().path())
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(11 * 60))
            .unwrap();
    }
    // Waiter b polls twice a second and refreshes its own ticket.
    std::thread::sleep(Duration::from_secs(1));
    let a = m.queue_task("a", &["b", "a"]);

    m.release();
    for c in [holder, a, b] {
        assert_eq!(finish(c, Duration::from_secs(20)), 0);
    }
    assert_eq!(m.starts(), ["start holder", "start b", "start a"]);
}

#[test]
fn a_reservation_at_the_head_does_not_delay_the_next_waiter() {
    let m = Machine::new();
    let holder = m.hold_build();
    let mut a = m.queue_task("a", &["a"]);
    signal(&mut a, "KILL");
    let b = m.queue_task("b", &["b"]);

    let released = Instant::now();
    m.release();
    m.wait_for_line("start b");
    // One poll is 0.5 s; the rest is process start-up.
    assert!(
        released.elapsed() < Duration::from_millis(1500),
        "{:?}",
        released.elapsed()
    );
    for c in [holder, b] {
        assert_eq!(finish(c, Duration::from_secs(20)), 0);
    }
}

#[test]
fn capacity_one_runs_strictly_one_at_a_time() {
    let m = Machine::new();
    let children: Vec<_> = (0..4)
        .map(|i| m.lock("build", 1, &step(&i.to_string(), "0.2")))
        .collect();
    for c in children {
        assert_eq!(finish(c, Duration::from_secs(20)), 0);
    }
    let lines = m.lines();
    assert_eq!(lines.len(), 8);
    assert_eq!(max_concurrency(&lines), 1, "{lines:?}");
}

#[test]
fn capacity_two_runs_at_most_two_at_a_time() {
    let m = Machine::new();
    let children: Vec<_> = (0..5)
        .map(|i| m.lock("sim", 2, &step(&i.to_string(), "0.4")))
        .collect();
    for c in children {
        assert_eq!(finish(c, Duration::from_secs(20)), 0);
    }
    let lines = m.lines();
    assert_eq!(lines.len(), 10);
    assert_eq!(max_concurrency(&lines), 2, "{lines:?}");
}

#[test]
fn waiters_get_the_slot_in_arrival_order() {
    let m = Machine::new();
    let first = m.lock("build", 1, &step("first", "1"));
    m.wait_for_line("start first");
    let mut rest = Vec::new();
    for id in ["b", "c", "d"] {
        rest.push(m.lock("build", 1, &step(id, "0.1")));
        // Make sure each one is queued before the next one arrives.
        let n = rest.len();
        wait_until(Duration::from_secs(5), || {
            m.queue_json()["resources"][0]["waiters"]
                .as_array()
                .unwrap()
                .len()
                == n
        });
    }
    for c in std::iter::once(first).chain(rest) {
        assert_eq!(finish(c, Duration::from_secs(20)), 0);
    }
    let starts: Vec<_> = m
        .lines()
        .into_iter()
        .filter(|l| l.starts_with("start"))
        .collect();
    assert_eq!(starts, ["start first", "start b", "start c", "start d"]);
}

#[test]
fn exit_code_of_the_command_is_passed_through() {
    let m = Machine::new();
    assert_eq!(
        finish(m.lock("light", 1, "exit 7"), Duration::from_secs(10)),
        7
    );
}

#[test]
fn slot_is_free_once_a_killed_holder_and_its_command_are_gone() {
    let m = Machine::new();
    let holder = m.lock("build", 1, "echo started >> \"$LOG\"; sleep 30");
    m.wait_for_line("started");
    let pgid = m.running(0)["child_pid"].as_i64().unwrap();

    kill9(holder);
    kill_group(pgid);

    let start = Instant::now();
    assert_eq!(
        finish(m.lock("build", 1, "true"), Duration::from_secs(5)),
        0
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "took {:?}",
        start.elapsed()
    );
}

#[test]
fn slot_stays_held_while_a_killed_holders_command_still_runs() {
    let m = Machine::new();
    // Two processes that have the lock, the shell and `sleep`, until 30 s should this test fail.
    let script = "echo started >> \"$LOG\"; sleep 30; echo never >> \"$LOG\"";
    let holder = lock_with(&m, "build", "ui test", &[], script);
    m.wait_for_line("started");
    let pgid = m.running(0)["child_pid"].as_i64().unwrap();
    kill9(holder);

    let mut next = lock_with(&m, "build", "next", &[], "echo next >> \"$LOG\"");
    wait_until(Duration::from_secs(10), || {
        !fields_of(&m, "slot_orphaned").is_empty()
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        next.try_wait().unwrap().is_none(),
        "must wait for the orphaned command"
    );
    let held = &m.queue_json()["resources"][0]["holders"][0];
    assert_eq!(held["orphan"], true, "{held}");
    let processes = held["processes"].as_array().unwrap();
    // The other one is named after whatever `sh` is on this Mac.
    assert_eq!(processes.len(), 2, "{held}");
    assert!(processes.iter().any(|p| p["name"] == "sleep"), "{held}");
    assert!(processes.iter().any(|p| p["pid"] == pgid), "{held}");
    // By hand, as `kr queue` says.
    let queue = m.kr().args(["queue", "build"]).output().unwrap();
    let queue = String::from_utf8(queue.stdout).unwrap();
    let kill = queue
        .lines()
        .find_map(|l| l.split("to end it now: ").nth(1));
    let kill = kill.unwrap_or_else(|| panic!("{queue}"));
    let mut pids: Vec<String> = processes.iter().map(|p| p["pid"].to_string()).collect();
    pids.sort();
    let mut said: Vec<&str> = kill.split(' ').skip(1).collect();
    said.sort_unstable();
    assert_eq!(said, pids, "{queue}");

    let killed = Command::new("kill").args(&said).status().unwrap();
    assert!(killed.success());
    let ended = Instant::now();
    let (code, stderr) = finish_with_stderr(next, Duration::from_secs(5));
    assert_eq!(code, 0, "{stderr}");
    assert!(ended.elapsed() < Duration::from_secs(2));
    assert_eq!(m.lines(), ["started", "next"]);
    let told = "build slot 1: the kr of `ui test` is gone, so nobody gets its result, but its command still runs\nto see what it is and how to end it: kr queue build\n";
    assert_eq!(stderr.matches(told).count(), 1, "{stderr}");

    let orphaned = fields_of(&m, "slot_orphaned");
    assert_eq!(orphaned.len(), 1, "{orphaned:?}");
    let left = fields_of(&m, "slot_left");
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0]["hold_id"], orphaned[0]["hold_id"]);
    assert_eq!(orphaned[0]["waiter"], "next");
    for event in [&orphaned[0], &left[0]] {
        assert_eq!(event["resource"], "build");
        assert_eq!(event["slot"], 1);
        assert_eq!(event["task"], "ui test");
    }
    let programs = orphaned[0]["programs"].as_array().unwrap();
    assert!(programs.contains(&"sleep".into()), "{programs:?}");
}

fn fields_of(m: &Machine, kind: &str) -> Vec<serde_json::Value> {
    let of = m.events().into_iter().filter(|e| e["type"] == kind);
    of.map(|e| e["fields"].clone()).collect()
}

#[test]
fn nested_lock_in_the_holders_command_runs_without_queueing() {
    let m = Machine::new();
    let kr = env!("CARGO_BIN_EXE_kr");
    let inner = format!("{kr} lock build -- sh -c 'echo inner >> \"$LOG\"'");
    let outer = m.lock("build", 1, &inner);
    assert_eq!(finish(outer, Duration::from_secs(10)), 0);
    assert_eq!(m.lines(), ["inner"]);
}

#[test]
fn a_nested_lock_knows_its_ancestor_whatever_is_in_the_lock_file() {
    // #150: the record was in the lock file, which was emptied before each rewrite. A
    // nested kr that looked just then queued behind its own ancestor and waited for good.
    let m = Machine::new();
    let kr = env!("CARGO_BIN_EXE_kr");
    let outer = lock_with(
        &m,
        "build",
        "outer",
        &["--max-hold", "10s"],
        &format!(
            ": > \"$KR_STATE_DIR/resources/build/slot-1.lock\"; {kr} lock build -- sh -c 'echo inner >> \"$LOG\"'"
        ),
    );
    let (code, stderr) = finish_with_stderr(outer, Duration::from_secs(30));
    assert_eq!(code, 0, "{stderr}");
    assert_eq!(m.lines(), ["inner"]);
    assert!(m.events().iter().all(|e| e["type"] != "reentry_denied"));
}

#[test]
fn a_nested_lock_that_cannot_read_who_holds_its_slot_fails_and_does_not_queue() {
    // Here this test is the ancestor that holds the slot.
    let m = Machine::new();
    let resources = m.dir.path().join("state/resources");
    let pool = kr_resource::Pool::new(&resources);
    let holder = kr_resource::Holder {
        project: None,
        task: "outer".into(),
        pid: std::process::id(),
        child_pid: None,
        hold_id: None,
        started: jiff::Timestamp::now(),
        worktree: None,
        limits: None,
        progress: None,
        wants: None,
    };
    let slot = pool.try_acquire(kr_resource::Resource::Build, 1, &holder);
    let slot = slot.unwrap().unwrap();
    let nested = || {
        let child = m
            .kr()
            .args(["lock", "build", "--", "true"])
            .env("KR_HELD", format!("build:1:{}", slot.lock().hold_id()))
            .env("KR_RESOURCES__BUILD", "1")
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        finish_with_stderr(child, Duration::from_secs(20))
    };
    let (code, stderr) = nested();
    assert_eq!(code, 0, "{stderr}");

    let record = resources.join("build/slot-1.json");
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    let (code, stderr) = nested();
    assert_eq!(code, 1, "{stderr}");
    assert!(stderr.contains("slot-1.json"), "{stderr}");
}

#[test]
fn a_damaged_record_that_nobody_holds_does_not_stop_the_next_command() {
    let m = Machine::new();
    let build = m.dir.path().join("state/resources/build");
    std::fs::create_dir_all(&build).unwrap();
    std::fs::write(build.join("slot-1.lock"), "").unwrap();
    std::fs::write(build.join("slot-1.json"), "").unwrap();
    let queue = m.queue_json();
    assert_eq!(queue["resources"][0]["holders"], serde_json::json!([]));
    let next = m.lock("build", 1, "echo next >> \"$LOG\"");
    assert_eq!(finish(next, Duration::from_secs(20)), 0);
    assert_eq!(m.lines(), ["next"]);
}

#[test]
fn a_record_that_cannot_be_written_does_not_make_kr_leave_its_command() {
    // On a full disk kr failed and gave the slot to the next one while its command ran.
    let m = Machine::new();
    // Its processes come and go, so kr writes its progress every 5 s. It ends after 60 s
    // should this test fail.
    let mut holder = lock_with(
        &m,
        "light",
        "busy",
        &[],
        "n=0; while [ ! -e \"$LOG.go\" ] && [ $n -lt 300 ]; do sleep 0.2; n=$((n+1)); done; exit 7",
    );
    let command = m.running(2)["child_pid"].clone();
    let light = m.dir.path().join("state/resources/light");
    let record = || std::fs::read_to_string(light.join("slot-1.json")).unwrap();
    // Where kr writes a new record is something that cannot be written to.
    let in_the_way = light.join("slot-1.json.tmp");
    wait_until(Duration::from_secs(5), || {
        std::fs::create_dir(&in_the_way).is_ok()
    });
    let old = record();
    let mut next = m.lock("light", 1, "echo next >> \"$LOG\"");
    std::thread::sleep(Duration::from_secs(12));
    assert!(holder.try_wait().unwrap().is_none(), "kr left its command");
    assert!(next.try_wait().unwrap().is_none(), "two have the slot");
    assert_eq!(m.running(2)["child_pid"], command);
    assert_eq!(record(), old);

    std::fs::remove_dir(&in_the_way).unwrap();
    wait_until(Duration::from_secs(15), || record() != old);
    m.release();
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(20));
    assert_eq!(code, 7, "{stderr}");
    assert_eq!(stderr.matches("warning: ").count(), 1, "{stderr}");
    assert!(stderr.contains("slot-1.json.tmp"), "{stderr}");
    assert_eq!(finish(next, Duration::from_secs(20)), 0);
    assert_eq!(m.lines(), ["next"]);
}

#[test]
fn what_a_command_left_behind_queues_like_anybody_else_once_the_slot_is_given_back() {
    // It has `KR_HELD` in its environment for good.
    let m = Machine::new();
    let held = m.dir.path().join("held");
    let first = m.lock("build", 1, &format!("echo $KR_HELD > '{}'", held.display()));
    assert_eq!(finish(first, Duration::from_secs(10)), 0);
    let held = std::fs::read_to_string(held).unwrap().trim().to_owned();
    assert!(held.starts_with("build:1:"), "{held}");
    let later = |task: &str| {
        m.kr()
            .args(["lock", "build", "--", "sh", "-c", &step(task, "0")])
            .env("KR_RESOURCES__BUILD", "1")
            .env("KR_HELD", &held)
            .env("LOG", m.log())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };

    // Nobody has the slot.
    assert_eq!(finish(later("free"), Duration::from_secs(10)), 0);
    assert_eq!(fields_of(&m, "slot_acquired").len(), 2);
    // Somebody else has it.
    let holder = m.lock("build", 1, &step("holder", "1"));
    m.wait_for_line("start holder");
    assert_eq!(finish(later("taken"), Duration::from_secs(10)), 0);
    assert_eq!(finish(holder, Duration::from_secs(10)), 0);

    let all = ["free", "holder", "taken"];
    let all = all.map(|t| [format!("start {t}"), format!("end {t}")]);
    assert_eq!(m.lines(), all.concat());
    assert_eq!(fields_of(&m, "reentry_denied").len(), 2);
}

#[test]
fn a_command_that_cannot_carry_its_slot_does_not_start() {
    let m = Machine::new();
    let kr = env!("CARGO_BIN_EXE_kr");
    let mut limited = Command::new("sh");
    let script = format!("ulimit -n 100; exec '{kr}' lock light -- touch ran");
    limited.args(["-c", &script]).env_clear();
    let like = m.kr();
    limited.envs(like.get_envs().filter_map(|(k, v)| Some((k, v?))));
    let out = limited.current_dir(m.dir.path().join("work")).output();
    let out = out.unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("raise the limit (`ulimit -n`)"), "{stderr}");
    assert!(!m.dir.path().join("work/ran").exists());
    assert_eq!(
        m.queue_json()["resources"][2]["holders"],
        serde_json::json!([])
    );
}

#[test]
fn a_reclaimed_slot_goes_back_with_its_exit_code_though_nobody_reads_what_kr_says() {
    let m = Machine::new();
    let mut holder = lock_with(&m, "light", "long", &["--max-hold", "10s"], "sleep 40");
    drop(holder.stderr.take());
    assert_eq!(finish(holder, Duration::from_secs(30)), 124);
    assert_eq!(reclaimed(&m).len(), 1);
}

#[test]
fn events_record_queueing_acquiring_and_releasing() {
    let m = Machine::new();
    assert_eq!(
        finish(m.lock("light", 1, "true"), Duration::from_secs(10)),
        0
    );
    let types: Vec<_> = m
        .events()
        .iter()
        .map(|e| e["type"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(types, ["queue_start", "slot_acquired", "slot_released"]);
    let released = &m.events()[2]["fields"];
    assert_eq!(released["resource"], "light");
    assert_eq!(released["exit_code"], 0);
    assert!(released["held_ms"].is_u64());
}

#[test]
fn sigterm_to_kr_is_forwarded_to_the_command_and_the_slot_is_returned() {
    let m = Machine::new();
    let holder = m.lock(
        "build",
        1,
        "trap 'echo got-term >> \"$LOG\"; exit 0' TERM; echo started >> \"$LOG\"; for i in $(seq 300); do sleep 0.1; done",
    );
    m.wait_for_line("started");
    ask_to_stop(&holder);

    assert_eq!(finish(holder, Duration::from_secs(5)), 0);
    assert!(m.lines().contains(&"got-term".to_owned()));
    assert!(
        m.queue_json()["resources"][0]["holders"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn queue_json_lists_holders_and_waiters_with_estimates() {
    let m = Machine::new();
    // History: one earlier build held the slot for about a second.
    assert_eq!(
        finish(m.lock("build", 1, "sleep 1"), Duration::from_secs(10)),
        0
    );
    let holder = m.lock("build", 1, &step("holder", "3"));
    m.wait_for_line("start holder");
    let waiter = m.lock("build", 1, "true");
    wait_until(Duration::from_secs(5), || {
        m.queue_json()["resources"][0]["waiters"]
            .as_array()
            .unwrap()
            .len()
            == 1
    });

    let mut json = m.queue_json();
    let build = &mut json["resources"][0];
    assert!(build["avg_hold_seconds"].as_u64().is_some());
    assert!(build["waiters"][0]["eta_seconds"].as_u64().is_some());
    for key in ["holders", "waiters"] {
        for item in build[key].as_array_mut().unwrap() {
            for field in [
                "pid",
                "child_pid",
                "started",
                "enqueued",
                "held_seconds",
                "waited_seconds",
                "eta_seconds",
                "no_progress_seconds",
            ] {
                if item.get(field).is_some_and(|v| !v.is_null()) {
                    item[field] = serde_json::json!(format!("<{field}>"));
                }
            }
        }
    }
    build["avg_hold_seconds"] = serde_json::json!("<avg>");
    insta::assert_json_snapshot!(json);

    for c in [holder, waiter] {
        assert_eq!(finish(c, Duration::from_secs(10)), 0);
    }
}

/// `kr lock build` that reads the machine load from these sysctl recordings, in order.
fn with_loads(m: &Machine, block: bool, loads: &[&str]) -> Child {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/sysctl");
    let files: Vec<_> = loads
        .iter()
        .map(|name| dir.join(format!("{name}.json")).display().to_string())
        .collect();
    m.kr()
        .args(["lock", "build", "--", "sh", "-c", "echo ran >> \"$LOG\""])
        .env("KR_RESOURCES__BUILD", "1")
        .env("KR_LOAD__BLOCK", block.to_string())
        .env("KR_REPLAY", files.join(":"))
        .env("LOG", m.log())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn load_that_rose_in_the_queue_gives_the_slot_back_when_blocking() {
    let m = Machine::new();
    let kr = with_loads(
        &m,
        true,
        &["m3-imac", "m3-imac-overloaded", "m3-imac", "m3-imac"],
    );
    assert_eq!(finish(kr, Duration::from_secs(10)), 0);
    assert_eq!(m.lines(), ["ran"]);
    let events = m.events();
    let refused = events
        .iter()
        .find(|e| e["type"] == "load_wait" && e["fields"]["after_slot"] == true)
        .expect("the reading after the slot is recorded");
    assert_eq!(refused["fields"]["sample"]["load"]["one"], 99.0);
    assert_eq!(refused["fields"]["sample"]["threshold"], 32.0);
    let acquired: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "slot_acquired")
        .collect();
    assert_eq!(
        acquired.len(),
        1,
        "the slot counts as taken once, after the second queue"
    );
    assert_eq!(acquired[0]["fields"]["load_sample"]["load"]["one"], 3.08);
}

#[test]
fn without_blocking_the_reading_after_the_slot_is_kept_and_work_goes_ahead() {
    let m = Machine::new();
    let kr = with_loads(&m, false, &["m3-imac", "m3-imac-overloaded"]);
    assert_eq!(finish(kr, Duration::from_secs(10)), 0);
    assert_eq!(m.lines(), ["ran"]);
    let events = m.events();
    assert!(!events.iter().any(|e| e["type"] == "load_wait"));
    let acquired = events
        .iter()
        .find(|e| e["type"] == "slot_acquired")
        .unwrap();
    assert_eq!(acquired["fields"]["load_sample"]["load"]["one"], 99.0);
    assert_eq!(acquired["fields"]["load_sample"]["threshold"], 32.0);
}

#[test]
fn a_lock_records_the_commit_and_whether_the_tree_was_dirty_when_it_queued() {
    let m = Machine::new();
    let work = m.dir.path().join("work");
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(["-c", "user.email=kr@test", "-c", "user.name=kr"])
            .args(args)
            .current_dir(&work)
            .env("HOME", m.dir.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "init"]);
    let head = git(&["rev-parse", "HEAD"]);
    assert_eq!(
        finish(m.lock("light", 1, "true"), Duration::from_secs(10)),
        0
    );
    std::fs::write(work.join("new.txt"), "x").unwrap();
    assert_eq!(
        finish(m.lock("light", 1, "true"), Duration::from_secs(10)),
        0
    );

    let recorded: Vec<serde_json::Value> = m
        .events()
        .into_iter()
        .filter(|e| e["type"] == "queue_start")
        .map(|e| e["fields"]["git"].clone())
        .collect();
    assert_eq!(
        recorded,
        [
            serde_json::json!({ "commit": head, "dirty": false }),
            serde_json::json!({ "commit": head, "dirty": true }),
        ]
    );
}

#[test]
fn a_lock_outside_a_repository_records_no_commit_and_still_runs() {
    let m = Machine::new();
    assert_eq!(
        finish(m.lock("light", 1, "true"), Duration::from_secs(10)),
        0
    );
    let starts: Vec<serde_json::Value> = m
        .events()
        .into_iter()
        .filter(|e| e["type"] == "queue_start")
        .collect();
    assert_eq!(starts.len(), 1);
    assert_eq!(starts[0]["fields"]["git"], serde_json::Value::Null);
}

/// A machine whose worktree `work` is a repo with a `.kr.toml`, kept under the target
/// directory: temp dirs are under /var, where kr refuses the compilation cache.
fn project_machine(compilation_cache: bool) -> Machine {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(work.join(".git")).unwrap();
    std::fs::write(
        work.join(".kr.toml"),
        format!("[project]\nname = \"Demo\"\ncompilation_cache = {compilation_cache}\n"),
    )
    .unwrap();
    Machine { dir }
}

/// Runs `kr lock build --compilation-cache -- <command>` with extra environment and
/// returns its stderr; the child writes what it saw to $LOG.
fn lock_with_cache(m: &Machine, command: &[&str], env: &[(&str, &str)]) -> String {
    let out = m
        .kr()
        .args(["lock", "build", "--compilation-cache", "--task", "t", "--"])
        .args(command)
        .env("KR_RESOURCES__BUILD", "1")
        .env("LOG", m.log())
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stderr).into_owned()
}

const SHOW_XCCONFIG: &str = "echo \"var=${XCODE_XCCONFIG_FILE:-unset}\" >> \"$LOG\"; [ -f \"$XCODE_XCCONFIG_FILE\" ] && cat \"$XCODE_XCCONFIG_FILE\" >> \"$LOG\"; true";

fn released_cache_field(m: &Machine) -> serde_json::Value {
    m.events()
        .into_iter()
        .find(|e| e["type"] == "slot_released")
        .unwrap()["fields"]["compilation_cache"]
        .clone()
}

#[test]
fn the_compilation_cache_flag_hands_the_child_an_xcconfig_with_the_cache_settings() {
    let m = project_machine(true);
    lock_with_cache(&m, &["sh", "-c", SHOW_XCCONFIG], &[]);
    let root = m.dir.path().canonicalize().unwrap().join("work");
    let cas = m.dir.path().join("state/cache/Demo/compilation");
    let lines = m.lines();
    assert!(lines[0].starts_with("var=/"), "{lines:?}");
    for expected in [
        "COMPILATION_CACHE_ENABLE_CACHING = YES".to_owned(),
        format!("COMPILATION_CACHE_CAS_PATH = {}", cas.display()),
        "SWIFT_ENABLE_PREFIX_MAPPING = YES".to_owned(),
        "CLANG_ENABLE_PROJECT_PREFIX_MAPPING = YES".to_owned(),
        format!(
            "SWIFT_OTHER_PREFIX_MAPPINGS = {}=/^worktree",
            root.display()
        ),
        format!(
            "CLANG_OTHER_PREFIX_MAPPINGS = {}=/^worktree",
            root.display()
        ),
    ] {
        assert!(lines.contains(&expected), "missing {expected}: {lines:?}");
    }
    let field = released_cache_field(&m);
    assert_eq!(field["enabled"], true);
    assert_eq!(field["dir"], cas.display().to_string());
}

#[test]
fn the_compilation_cache_xcconfig_carries_the_machine_size_limit() {
    let m = project_machine(true);
    lock_with_cache(
        &m,
        &["sh", "-c", SHOW_XCCONFIG],
        &[("KR_COMPILATION_CACHE__LIMIT", "5G")],
    );
    let expected = format!("COMPILATION_CACHE_LIMIT_SIZE = {}", 5u64 << 30);
    assert!(m.lines().contains(&expected), "{:?}", m.lines());
}

#[test]
fn the_compilation_cache_flag_is_ignored_when_the_project_does_not_turn_the_cache_on() {
    let m = project_machine(false);
    let err = lock_with_cache(&m, &["sh", "-c", SHOW_XCCONFIG], &[]);
    assert!(err.contains("compilation_cache = true"), "{err}");
    assert_eq!(m.lines(), ["var=unset"]);
    let field = released_cache_field(&m);
    assert_eq!(field["enabled"], false);
    assert!(field["ignored"].as_str().unwrap().contains(".kr.toml"));
}

#[test]
fn the_compilation_cache_flag_never_replaces_an_xcconfig_the_caller_set() {
    let m = project_machine(true);
    let err = lock_with_cache(
        &m,
        &["sh", "-c", SHOW_XCCONFIG],
        &[("XCODE_XCCONFIG_FILE", "/callers/own.xcconfig")],
    );
    assert!(err.contains("/callers/own.xcconfig"), "{err}");
    assert_eq!(m.lines(), ["var=/callers/own.xcconfig"]);
    assert_eq!(released_cache_field(&m)["enabled"], false);
}

#[test]
fn the_compilation_cache_is_refused_for_a_worktree_under_var() {
    let m = Machine::new();
    let work = m.dir.path().join("work");
    std::fs::create_dir_all(work.join(".git")).unwrap();
    std::fs::write(
        work.join(".kr.toml"),
        "[project]\nname = \"Demo\"\ncompilation_cache = true\n",
    )
    .unwrap();
    let err = lock_with_cache(&m, &["sh", "-c", SHOW_XCCONFIG], &[]);
    assert!(err.contains("/var") && err.contains("/Users"), "{err}");
    assert_eq!(m.lines(), ["var=unset"]);
    assert_eq!(released_cache_field(&m)["enabled"], false);
}

#[test]
fn the_compilation_cache_is_not_used_for_an_archive() {
    let m = project_machine(true);
    let err = lock_with_cache(
        &m,
        &["sh", "-c", SHOW_XCCONFIG, "xcodebuild", "archive"],
        &[],
    );
    assert!(err.contains("archive"), "{err}");
    assert_eq!(m.lines(), ["var=unset"]);
}

#[test]
fn a_lock_without_the_flag_records_no_compilation_cache() {
    let m = project_machine(true);
    assert_eq!(
        finish(m.lock("build", 1, SHOW_XCCONFIG), Duration::from_secs(10)),
        0
    );
    assert_eq!(m.lines(), ["var=unset"]);
    assert!(released_cache_field(&m).is_null());
}

// Hold limits (ADR 0030, #89): kr takes a slot back from a stuck or overlong holder.

/// `kr lock <res> --task <task> <flags> -- sh -c <script>` at capacity 1, stderr kept.
fn lock_with(m: &Machine, res: &str, task: &str, flags: &[&str], script: &str) -> Child {
    m.kr()
        .args(["lock", res, "--task", task])
        .args(flags)
        .args(["--", "sh", "-c", script])
        .env(format!("KR_RESOURCES__{}", res.to_uppercase()), "1")
        .env("LOG", m.log())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn finish_with_stderr(mut child: Child, limit: Duration) -> (i32, String) {
    use std::io::Read;
    let mut pipe = child.stderr.take().unwrap();
    let text = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let read = std::sync::Arc::clone(&text);
    let reader = std::thread::spawn(move || {
        let mut buf = [0; 4096];
        while let Ok(n @ 1..) = pipe.read(&mut buf) {
            read.lock().unwrap().extend(&buf[..n]);
        }
    });
    let code = finish(child, limit);
    // Not until the pipe is closed: std opens it and only then makes it close-on-exec (macOS
    // has no pipe2), so what another test starts at that moment can have it too.
    let exited = Instant::now();
    while !reader.is_finished() && exited.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(10));
    }
    let text = text.lock().unwrap();
    (code, String::from_utf8_lossy(&text).into_owned())
}

fn group_alive(pgid: i64) -> bool {
    Command::new("kill")
        .args(["-0", &format!("-{pgid}")])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn reclaimed(m: &Machine) -> Vec<serde_json::Value> {
    m.events()
        .into_iter()
        .filter(|e| e["type"] == "slot_reclaimed")
        .map(|e| e["fields"].clone())
        .collect()
}

#[test]
fn a_holder_whose_processes_use_no_cpu_is_ended_after_the_configured_stall_limit() {
    let m = Machine::new();
    // The stall limit comes from the machine config, here as a KR_ variable.
    let holder = m
        .kr()
        .args(["lock", "light", "--task", "stuck-test", "--"])
        .args(["sh", "-c", "echo started >> \"$LOG\"; sleep 60"])
        .env("KR_RESOURCES__LIGHT", "1")
        .env("KR_HOLD__LIGHT__STALL_AFTER", "2s")
        .env("LOG", m.log())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    m.wait_for_line("started");
    let held = m.running(2);
    let pgid = held["child_pid"].as_i64().unwrap();
    assert_eq!(held["max_hold_seconds"], 90 * 60, "light's default: {held}");
    let waiter = m.lock("light", 1, "echo next >> \"$LOG\"");

    let start = Instant::now();
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(20));
    assert_eq!(code, 124, "{stderr}");
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "{:?}",
        start.elapsed()
    );
    assert!(
        stderr.contains("kr stopped task `stuck-test` as stalled and took the light slot 1 back")
            && stderr.contains("less than 1s of CPU per 10m for ")
            && stderr.contains("(stall_after 2s)")
            && stderr.contains("--stall-after <duration|off>")
            && stderr.contains("[hold.light]"),
        "{stderr}"
    );
    assert!(!group_alive(pgid), "the stuck command must be gone");
    assert_eq!(finish(waiter, Duration::from_secs(5)), 0);
    assert!(m.lines().contains(&"next".to_owned()));

    let r = reclaimed(&m);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0]["reason"], "stall");
    assert_eq!(r[0]["by"], "holder");
    assert_eq!(r[0]["task"], "stuck-test");
    assert_eq!(r[0]["limit_seconds"], 2);
    assert_eq!(r[0]["processes"], 2, "sh and sleep: {r:?}");
    let released = m
        .events()
        .into_iter()
        .find(|e| e["type"] == "slot_released" && e["fields"]["task"] == "stuck-test")
        .unwrap();
    assert_eq!(released["fields"]["exit_code"], 124);
    assert_eq!(released["fields"]["reclaimed"], "stall");

    let out = m
        .kr()
        .args(["report", "--json", "--since", "1h"])
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let slots = &report["reclaimed_slots"];
    assert_eq!(slots["count"], 1, "{slots}");
    assert_eq!(slots["stall"], 1);
    assert_eq!(slots["max_hold"], 0);
    assert_eq!(slots["slots"][0]["task"], "stuck-test");
}

#[test]
fn a_busy_holder_is_not_taken_for_stuck_but_max_hold_still_ends_it() {
    let m = Machine::new();
    let start = Instant::now();
    let holder = lock_with(
        &m,
        "build",
        "busy",
        &["--stall-after", "1s", "--max-hold", "4s"],
        "echo started >> \"$LOG\"; exec perl -e 'my $end = time + 40; 1 while time < $end'",
    );
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(20));
    assert_eq!(code, 124, "{stderr}");
    assert!(
        start.elapsed() >= Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(
        stderr.contains("kr stopped task `busy` as over its hold limit")
            && stderr.contains("it held the slot for ")
            && stderr.contains("(max_hold 4s)")
            && stderr.contains("--max-hold"),
        "{stderr}"
    );
    let r = reclaimed(&m);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0]["reason"], "max_hold");
}

#[test]
fn a_holder_whose_cpu_time_only_creeps_is_ended_as_stalled() {
    // #99: a wedged test runner that wakes now and then never sits at exactly zero CPU.
    // This one wakes four times a second, a fraction of a millisecond each time, and
    // stays well under the threshold (5 ms for a 3 s window).
    let m = Machine::new();
    let holder = lock_with(
        &m,
        "light",
        "creeping",
        &["--stall-after", "3s"],
        "echo started >> \"$LOG\"; exec perl -e 'select(undef, undef, undef, 0.25) for 1..200'",
    );
    m.wait_for_line("started");
    let start = Instant::now();
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(40));
    assert_eq!(code, 124, "{stderr}");
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "{:?}",
        start.elapsed()
    );
    assert!(
        stderr.contains("kr stopped task `creeping` as stalled"),
        "{stderr}"
    );
    let r = reclaimed(&m);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[0]["reason"], "stall");
}

/// A script that starts a process in a session of its own and lets it be adopted by
/// launchd: its parent exits after 5 s, so it is no longer a descendant of the command
/// by parent ID. (kr finds it through a parent it sampled, once a second, and later on a
/// busy machine.) It writes
/// `orphan <pid>` to $LOG, then runs `work` (Perl).
fn start_orphan(work: &str) -> String {
    format!(
        "perl -MPOSIX -e 'if (fork) {{ sleep 5; exit 0 }} POSIX::setsid(); \
         open(my $f, \">>\", $ENV{{LOG}}); print $f \"orphan $$\\n\"; close $f; {work}' </dev/null >/dev/null 2>&1"
    )
}

fn orphan_pid(m: &Machine) -> i32 {
    m.lines()
        .iter()
        .find_map(|l| l.strip_prefix("orphan ")?.parse().ok())
        .unwrap()
}

/// Whether it still runs anything, which is what kr waits for. Not one that ended and waits to be
/// collected: kr leaves the leader so until the rest of its group is gone. Nor one the system is
/// not done with yet, although its start time can still be read.
fn alive(pid: i32) -> bool {
    use kr_process::System;
    kr_process::Machine.identity(pid as u32).is_some()
}

#[test]
fn an_adopted_descendant_in_its_own_session_that_burns_cpu_is_progress() {
    // #104: the test runner's workers can leave the command's group, session and
    // parent chain; their CPU time is still the command's.
    let m = Machine::new();
    let burn = start_orphan("my $t = time + 25; 1 while time < $t");
    let holder = lock_with(
        &m,
        "light",
        "adopted",
        &["--stall-after", "4s"],
        &format!("{burn}; echo started >> \"$LOG\"; exec sleep 10"),
    );
    wait_until(Duration::from_secs(20), || {
        m.lines().contains(&"started".to_owned())
    });
    let orphan = orphan_pid(&m);
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(45));
    // SAFETY: plain kill(2) on the process this test started.
    unsafe { libc::kill(orphan, libc::SIGKILL) };
    assert_eq!(
        code, 0,
        "the leader waited while its descendant worked: {stderr}"
    );
    assert!(reclaimed(&m).is_empty());
}

#[test]
fn a_stall_ends_descendants_that_left_the_group_and_the_parent_chain() {
    let m = Machine::new();
    let idle = start_orphan("sleep 60");
    let holder = lock_with(
        &m,
        "light",
        "adopted-stuck",
        // More than its parent lives, whose end counts as progress.
        &["--stall-after", "9s"],
        &format!("{idle}; echo started >> \"$LOG\"; exec sleep 60"),
    );
    wait_until(Duration::from_secs(20), || {
        m.lines().contains(&"started".to_owned())
    });
    let orphan = orphan_pid(&m);
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(45));
    let left = alive(orphan);
    if left {
        // SAFETY: plain kill(2) on the process this test started.
        unsafe { libc::kill(orphan, libc::SIGKILL) };
    }
    assert_eq!(code, 124, "{stderr}");
    assert!(
        !left,
        "the adopted descendant must be ended with its command"
    );
    let r = reclaimed(&m);
    assert_eq!(r[0]["processes"], 2, "sleep and the orphan: {r:?}");
}

#[test]
fn a_holder_that_works_within_its_limits_keeps_its_exit_code() {
    let m = Machine::new();
    let holder = lock_with(
        &m,
        "build",
        "quick",
        &["--stall-after", "1s"],
        "sleep 0.3; exit 3",
    );
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(10));
    assert_eq!(code, 3, "{stderr}");
    assert!(reclaimed(&m).is_empty());
}

#[test]
fn nobody_ends_the_command_of_a_kr_that_is_gone_however_long_it_takes() {
    // ADR 0036: a waiter knows it only by a record. Whoever sees `kr queue` ends it.
    let m = Machine::new();
    let holder = lock_with(
        &m,
        "build",
        "orphaned",
        &["--stall-after", "10s", "--max-hold", "10s"],
        "echo started >> \"$LOG\"; sleep 30",
    );
    m.wait_for_line("started");
    let pgid = m.running(0)["child_pid"].as_i64().unwrap();
    // Nobody writes its record after this, so not while it still changes.
    wait_until(Duration::from_secs(9), || {
        m.running(0)["no_progress_seconds"].as_u64() >= Some(3)
    });
    kill9(holder);

    let mut waiter = m.lock("build", 1, "echo next >> \"$LOG\"");
    std::thread::sleep(Duration::from_secs(8));
    assert!(group_alive(pgid));
    assert!(waiter.try_wait().unwrap().is_none());
    let queue = m
        .kr()
        .args(["queue", "build"])
        .env("KR_RESOURCES__BUILD", "1")
        .output();
    let queue = String::from_utf8(queue.unwrap().stdout).unwrap();
    assert!(queue.contains(" · ORPHAN\n"), "{queue}");
    assert!(queue.contains("SUSPECTED STALL"), "{queue}");
    assert!(!queue.contains("ends it at"), "nobody does: {queue}");
    kill_group(pgid);
    assert_eq!(finish(waiter, Duration::from_secs(5)), 0);
    assert!(reclaimed(&m).is_empty());
}

#[test]
fn queue_marks_a_holder_without_cpu_progress_as_a_suspected_stall() {
    let m = Machine::new();
    let holder = lock_with(
        &m,
        "build",
        "quiet",
        &["--stall-after", "8s"],
        "echo started >> \"$LOG\"; sleep 60",
    );
    m.wait_for_line("started");
    let fresh = m.queue_json()["resources"][0]["holders"][0].clone();
    assert_eq!(fresh["suspected_stall"], false, "{fresh}");
    assert_eq!(fresh["stall_after_seconds"], 8);
    assert_eq!(fresh["max_hold_seconds"], serde_json::Value::Null);

    // Past halfway to the limit; the stall clock starts at the first still sample.
    std::thread::sleep(Duration::from_millis(5500));
    let still = m.queue_json()["resources"][0]["holders"][0].clone();
    assert_eq!(still["suspected_stall"], true, "{still}");
    assert!(
        still["no_progress_seconds"].as_u64().unwrap() >= 4,
        "{still}"
    );
    let human = m
        .kr()
        .args(["queue", "build"])
        .env("KR_RESOURCES__BUILD", "1")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&human.stdout);
    assert!(
        text.contains("SUSPECTED STALL: no CPU progress for"),
        "{text}"
    );
    kill9(holder);
    kill_group(still["child_pid"].as_i64().unwrap());
}

#[test]
fn a_bad_hold_limit_names_the_flag_or_the_config_key() {
    let m = Machine::new();
    let (code, stderr) = finish_with_stderr(
        lock_with(&m, "build", "t", &["--max-hold", "soon"], "true"),
        Duration::from_secs(10),
    );
    assert_eq!(code, 2, "{stderr}");
    assert!(
        stderr.contains("--max-hold `soon` is not a duration"),
        "{stderr}"
    );

    let out = m
        .kr()
        .args(["lock", "light", "--", "true"])
        .env("KR_RESOURCES__LIGHT", "1")
        .env("KR_HOLD__LIGHT__STALL_AFTER", "ten")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("hold.light.stall_after = \"ten\""),
        "{stderr}"
    );
}

// When a slot goes back (ADR 0036): once every command that had it is collected.

/// `kr lock light -- sh -c <script>`, in another kr or not.
fn lock_light(m: &Machine, is_inner: bool, script: &str) -> Child {
    m.kr()
        .envs(is_inner.then_some(("KR_INNER", "1")))
        .args(["lock", "light", "--task", "mine", "--", "sh", "-c", script])
        .env("KR_RESOURCES__LIGHT", "1")
        .env("LOG", m.log())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn light_record(m: &Machine) -> PathBuf {
    m.dir.path().join("state/resources/light/slot-1.json")
}

/// The number behind `name` in $LOG.
fn number(m: &Machine, name: &str) -> i32 {
    m.wait_for_line_with(name);
    let lines = m.lines();
    let line = lines.iter().find_map(|l| l.strip_prefix(name));
    line.unwrap().trim().parse().unwrap()
}

/// Leaves a process in the group that ignores SIGTERM, for 40 s at most.
const STUBBORN: &str = "(trap '' TERM; echo ready >> \"$LOG\"; for i in $(seq 400); do sleep 0.1; done) & \
     echo \"stubborn $!\" >> \"$LOG\"";

#[test]
fn a_stopped_command_keeps_the_slot_until_the_last_of_its_group_is_gone() {
    // Its leader goes at once; kr gave the slot back then, while the rest went on.
    for (is_inner, least, most) in [(false, 15, 25), (true, 5, 12)] {
        let m = Machine::new();
        let holder = lock_light(&m, is_inner, &format!("{STUBBORN}; wait"));
        let stubborn = number(&m, "stubborn ");
        m.wait_for_line("ready");
        let leader = m.running(2)["child_pid"].as_i64().unwrap();
        let stopped = Instant::now();
        ask_to_stop(&holder);
        wait_until(Duration::from_secs(3), || !alive(leader as i32));
        std::thread::sleep(Duration::from_secs(1));
        assert!(alive(stubborn));
        assert_eq!(m.running(2)["child_pid"], leader, "it still has the slot");
        let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(most));
        assert_eq!(code, 128 + libc::SIGTERM, "{stderr}");
        assert!(!alive(stubborn));
        // Then it got SIGKILL: later in the outermost kr, so that an inner one is done first.
        assert!(stopped.elapsed() >= Duration::from_secs(least));
        assert!(!light_record(&m).exists());
    }
}

#[test]
fn a_leader_that_exits_as_the_stop_signal_comes_does_not_free_the_slot() {
    // As when all of the tree is told to stop: kr gets the signal, and the leader is gone with
    // an ordinary exit code before kr looks.
    let m = Machine::new();
    let script = format!(
        "{STUBBORN}; while ! grep -q ready \"$LOG\"; do sleep 0.1; done; kill -TERM $PPID; exit 143"
    );
    let holder = lock_light(&m, true, &script);
    let stubborn = number(&m, "stubborn ");
    m.wait_for_line("ready");
    std::thread::sleep(Duration::from_secs(2));
    assert!(alive(stubborn));
    assert!(light_record(&m).exists(), "it still has the slot");
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(15));
    assert_eq!(code, 143, "{stderr}");
    assert!(!alive(stubborn));
    assert!(!light_record(&m).exists());
}

#[test]
fn a_stopped_command_keeps_the_slot_until_a_descendant_in_its_own_session_is_gone() {
    let m = Machine::new();
    // It ignores SIGTERM, for 40 s at most.
    let script = "perl -MPOSIX -e 'if (fork) { wait; exit } POSIX::setsid(); $SIG{TERM} = \"IGNORE\"; \
                  open(my $f, \">>\", $ENV{LOG}); print $f \"stubborn $$\\n\"; close $f; \
                  select(undef, undef, undef, 0.1) for 1..400'";
    let holder = lock_light(&m, true, script);
    let stubborn = number(&m, "stubborn ");
    ask_to_stop(&holder);
    std::thread::sleep(Duration::from_secs(2));
    assert!(alive(stubborn));
    assert!(light_record(&m).exists(), "it still has the slot");
    let (_, stderr) = finish_with_stderr(holder, Duration::from_secs(15));
    wait_until(Duration::from_secs(5), || !alive(stubborn));
    assert!(!light_record(&m).exists(), "{stderr}");
}

#[test]
fn a_kr_in_a_command_of_another_is_done_before_that_ones_time_is_over() {
    // In `kr lock`, and in a command suite of `kr run`, which has no slot itself (ADR 0036).
    let kr = env!("CARGO_BIN_EXE_kr");
    for outer in [
        &["lock", "build", "--", "sh", "inner.sh"][..],
        &["run", "inner"],
    ] {
        let m = Machine::new();
        let work = m.dir.path().join("work");
        std::fs::create_dir(work.join(".git")).unwrap();
        let config = "[project]\nname = \"Nested\"\n[suites.inner]\ntype = \"command\"\nrun = \"sh inner.sh\"\n";
        std::fs::write(work.join(".kr.toml"), config).unwrap();
        std::fs::write(work.join("stubborn.sh"), format!("{STUBBORN}; wait")).unwrap();
        let inner = format!("exec {kr} lock light --task inner -- sh stubborn.sh");
        std::fs::write(work.join("inner.sh"), inner).unwrap();
        let holder = m
            .kr()
            .args(outer)
            .env("KR_RESOURCES__BUILD", "1")
            .env("KR_RESOURCES__LIGHT", "1")
            .env("LOG", m.log())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stubborn = number(&m, "stubborn ");
        m.wait_for_line("ready");
        let stopped = Instant::now();
        ask_to_stop(&holder);
        let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(25));
        assert_eq!(code, 143, "{stderr}");
        assert!(stopped.elapsed() >= Duration::from_secs(5));
        assert!(!alive(stubborn));
        // The inner one was not killed: it gave its slot back itself.
        let gave_back =
            |e: &serde_json::Value| e["type"] == "slot_released" && e["fields"]["task"] == "inner";
        assert!(m.events().iter().any(gave_back), "{outer:?}: {stderr}");
        assert!(!light_record(&m).exists());
    }
}

#[test]
fn what_a_command_leaves_when_it_exits_by_itself_does_not_keep_the_slot() {
    let m = Machine::new();
    let script = "sleep 15 >/dev/null 2>&1 & echo \"left $!\" >> \"$LOG\"; exit 3";
    let started = Instant::now();
    let (code, stderr) = finish_with_stderr(lock_light(&m, false, script), Duration::from_secs(10));
    assert_eq!(code, 3, "{stderr}");
    let left = number(&m, "left ");
    assert!(alive(left) || started.elapsed() > Duration::from_secs(15));
    assert!(!light_record(&m).exists());
    assert_eq!(released(&m)["exit_code"], 3);
    // SAFETY: plain kill(2) on the process this test started.
    unsafe { libc::kill(left, libc::SIGKILL) };
}

#[test]
fn a_leader_killed_by_a_signal_leaves_nothing_behind() {
    let m = Machine::new();
    let script = "sleep 30 >/dev/null 2>&1 & echo \"left $!\" >> \"$LOG\"; kill -9 $$";
    let (code, stderr) = finish_with_stderr(lock_light(&m, false, script), Duration::from_secs(10));
    assert_eq!(code, 128 + libc::SIGKILL, "{stderr}");
    let left = number(&m, "left ");
    // By itself it would stay for 30 s. On a busy machine it may take a moment to exit.
    wait_until(Duration::from_secs(5), || !alive(left));
    assert!(!light_record(&m).exists());
}

fn released(m: &Machine) -> serde_json::Value {
    let events = m.events().into_iter();
    let mut released = events.filter(|e| e["type"] == "slot_released");
    let event = released.next().expect("the slot went back");
    assert!(released.next().is_none(), "once");
    event["fields"].clone()
}

#[test]
fn the_slot_goes_back_although_that_cannot_be_recorded() {
    let m = Machine::new();
    // The command puts a file where the events go.
    let script = "rm -rf \"$KR_STATE_DIR/events\"; echo > \"$KR_STATE_DIR/events\"; exit 3";
    let (code, stderr) = finish_with_stderr(lock_light(&m, false, script), Duration::from_secs(10));
    assert_eq!(code, 3, "that is no failure of the command: {stderr}");
    assert!(stderr.contains("warning: ") && stderr.contains("events"));
    assert!(!light_record(&m).exists());
}

#[test]
fn the_slot_goes_back_when_the_command_cannot_be_started() {
    let m = Machine::new();
    let out = m
        .kr()
        .args(["lock", "light", "--", "/nonexistent/program"])
        .env("KR_RESOURCES__LIGHT", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(!light_record(&m).exists());
    assert!(released(&m)["exit_code"].is_null());
}

#[test]
fn events_say_when_the_slot_went_back_before_the_next_one_has_it() {
    let m = Machine::new();
    let all: Vec<Child> = (0..6).map(|_| m.lock("light", 1, "true")).collect();
    for child in all {
        assert_eq!(finish(child, Duration::from_secs(30)), 0);
    }
    let mut uses: Vec<(jiff::Timestamp, i32)> = m
        .events()
        .iter()
        .filter_map(|e| {
            let change = match e["type"].as_str().unwrap() {
                "slot_acquired" => 1,
                "slot_released" => -1,
                _ => return None,
            };
            Some((e["ts"].as_str().unwrap().parse().unwrap(), change))
        })
        .collect();
    uses.sort();
    let mut held = 0;
    for (_, change) in &uses {
        held += change;
        assert!((0..=1).contains(&held), "{uses:?}");
    }
    assert_eq!(uses.len(), 12);
}
