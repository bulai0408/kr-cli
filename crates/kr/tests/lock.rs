//! Multi-process tests of `kr lock` / `kr queue`: real processes compete for slots.

#![allow(clippy::disallowed_methods, reason = "only what a test started itself")]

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
            "echo start holder >> \"$LOG\"; while [ ! -e \"$LOG.go\" ]; do sleep 0.05; done",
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
    let pgid = m.queue_json()["resources"][0]["holders"][0]["child_pid"]
        .as_i64()
        .unwrap();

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
    let holder = m.lock("build", 1, "echo started >> \"$LOG\"; sleep 30");
    m.wait_for_line("started");
    let pgid = m.queue_json()["resources"][0]["holders"][0]["child_pid"]
        .as_i64()
        .unwrap();
    kill9(holder);

    let mut next = m.lock("build", 1, "echo next >> \"$LOG\"");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        next.try_wait().unwrap().is_none(),
        "must wait for the orphaned command"
    );
    let held = &m.queue_json()["resources"][0]["holders"][0];
    assert_eq!(held["orphan"], true, "{held}");

    kill_group(pgid);
    assert_eq!(finish(next, Duration::from_secs(5)), 0);
    assert!(m.lines().contains(&"next".to_owned()));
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
fn a_held_variable_from_a_non_ancestor_is_not_trusted() {
    let m = Machine::new();
    let holder = m.lock("build", 1, &step("holder", "1"));
    m.wait_for_line("start holder");

    let intruder = m
        .kr()
        .args([
            "lock",
            "build",
            "--",
            "sh",
            "-c",
            "echo start intruder >> \"$LOG\"",
        ])
        .env("KR_RESOURCES__BUILD", "1")
        .env("KR_HELD", "build:1")
        .env("LOG", m.log())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert_eq!(finish(intruder, Duration::from_secs(10)), 0);
    assert_eq!(finish(holder, Duration::from_secs(10)), 0);

    assert_eq!(m.lines(), ["start holder", "end holder", "start intruder"]);
    assert!(m.events().iter().any(|e| e["type"] == "reentry_denied"));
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
        "trap 'echo got-term >> \"$LOG\"; exit 0' TERM; echo started >> \"$LOG\"; while true; do sleep 0.1; done",
    );
    m.wait_for_line("started");
    assert!(
        Command::new("kill")
            .args(["-TERM", &holder.id().to_string()])
            .status()
            .unwrap()
            .success()
    );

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

/// `kr lock` with the old machine-lock bridge pointed at this test's temp dir.
fn bridged(m: &Machine, res: &str, script: &str) -> Child {
    m.kr()
        .args(["lock", res, "--", "sh", "-c", script])
        .env(format!("KR_RESOURCES__{}", res.to_uppercase()), "1")
        .env(
            "KR_LEGACY__MACHINE_LOCK",
            m.dir.path().join("native-build.lock"),
        )
        .env("KR_LEGACY__QUEUE", m.dir.path().join("native-build.queue"))
        .env("KR_LEGACY__POLL", "1s")
        .env(
            "KR_REPLAY",
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../tests/fixtures/sysctl/m3-imac.json"),
        )
        .env("LOG", m.log())
        .env("KR", env!("CARGO_BIN_EXE_kr"))
        .env("LOCK", m.dir.path().join("native-build.lock"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn with_the_bridge_on_an_old_script_cannot_take_the_machine_lock_while_kr_builds() {
    let m = Machine::new();
    let kr = bridged(
        &m,
        "build",
        "mkdir \"$LOCK\" 2>/dev/null && echo took >> \"$LOG\" || echo blocked >> \"$LOG\"",
    );
    assert_eq!(finish(kr, Duration::from_secs(10)), 0);
    assert_eq!(m.lines(), ["blocked"]);
    assert!(
        !m.dir.path().join("native-build.lock").exists(),
        "released afterwards"
    );
}

#[test]
fn with_the_bridge_on_kr_waits_for_an_old_script() {
    let m = Machine::new();
    let lock = m.dir.path().join("native-build.lock");
    let mut script = Command::new("sleep").arg("30").spawn().unwrap();
    std::fs::create_dir(&lock).unwrap();
    std::fs::write(
        lock.join("owner"),
        format!("krill-e2e-smoke s {} 2026-10-14T00:00:00Z\n", script.id()),
    )
    .unwrap();

    let mut kr = bridged(&m, "sim", "echo ran >> \"$LOG\"");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        kr.try_wait().unwrap().is_none(),
        "kr must wait for the old script"
    );
    assert!(m.lines().is_empty());

    std::fs::remove_file(lock.join("owner")).unwrap();
    std::fs::remove_dir(&lock).unwrap();
    assert_eq!(finish(kr, Duration::from_secs(10)), 0);
    assert_eq!(m.lines(), ["ran"]);
    assert!(m.events().iter().any(|e| {
        e["type"] == "machine_lock"
            && e["fields"]["waited_for"]
                .as_str()
                .unwrap()
                .contains("krill-e2e-smoke")
    }));
    script.kill().unwrap();
    script.wait().unwrap();
}

#[test]
fn replay_outer_legacy_holder_can_enter_kr_while_another_kr_waits() {
    use std::os::unix::process::CommandExt;
    let m = Machine::new();
    let lock = m.dir.path().join("native-build.lock");
    let go = m.dir.path().join("go");
    let fixture =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/sysctl/m3-imac.json");
    let mut outer = m.kr();
    // Replay #36: old script owns the machine lock, a competing kr arrives, then
    // the script calls kr. Neither may hold a slot while waiting for the old lock.
    outer
        .args([
            "lock",
            "light",
            "--",
            "sh",
            "-c",
            r#"
mkdir "$LOCK"
echo "krill-e2e outer $$ 2026-10-16T00:00:00Z" > "$LOCK/owner"
echo outer-ready >> "$LOG"
while [ ! -f "$GO" ]; do sleep 0.05; done
"$KR" lock build -- sh -c 'echo inner >> "$LOG"'
status=$?
rm "$LOCK/owner"; rmdir "$LOCK"
exit "$status"
"#,
        ])
        .env("KR_RESOURCES__BUILD", "1")
        .env("KR_RESOURCES__LIGHT", "1")
        .env("KR_LEGACY__MACHINE_LOCK", &lock)
        .env("KR_LEGACY__QUEUE", m.dir.path().join("native-build.queue"))
        .env("KR_LEGACY__POLL", "1s")
        .env("KR_REPLAY", &fixture)
        .env("LOCK", &lock)
        .env("GO", &go)
        .env("LOG", m.log())
        .env("KR", env!("CARGO_BIN_EXE_kr"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let mut outer = outer.spawn().unwrap();
    m.wait_for_line("outer-ready");
    let mut contender = bridged(&m, "build", "echo contender >> \"$LOG\"");
    wait_until(Duration::from_secs(5), || {
        std::fs::read_dir(m.dir.path().join("native-build.queue"))
            .is_ok_and(|entries| entries.count() > 0)
    });
    std::fs::write(&go, "").unwrap();
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if m.lines().contains(&"contender".to_owned()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let progressed =
        m.lines().contains(&"inner".to_owned()) && m.lines().contains(&"contender".to_owned());
    if !progressed {
        let _ = contender.kill();
        // The script runs in its own group (kr lock), and the nested kr has not
        // started work in the deadlock, so stop that group as well as the wrapper.
        if let Some(pid) = m.queue_json()["resources"][2]["holders"][0]["child_pid"].as_i64() {
            kill_group(pid);
        }
        let _ = outer.kill();
    }
    let _ = contender.wait();
    let _ = outer.wait();
    assert!(progressed, "lock-order deadlock: {:?}", m.lines());
    assert_eq!(m.lines(), ["outer-ready", "inner", "contender"]);
}

#[test]
fn sigterm_while_waiting_for_the_bridge_removes_its_ticket_without_starting_work() {
    let m = Machine::new();
    let lock = m.dir.path().join("native-build.lock");
    let mut old_script = Command::new("sleep").arg("30").spawn().unwrap();
    std::fs::create_dir(&lock).unwrap();
    std::fs::write(
        lock.join("owner"),
        format!("conflux-build shell {} now\n", old_script.id()),
    )
    .unwrap();
    let kr = bridged(&m, "build", "echo unexpected >> \"$LOG\"");
    let queue = m.dir.path().join("native-build.queue");
    wait_until(Duration::from_secs(5), || {
        std::fs::read_dir(&queue).is_ok_and(|e| e.count() > 0)
    });
    Command::new("kill")
        .args(["-TERM", &kr.id().to_string()])
        .status()
        .unwrap();
    let code = finish(kr, Duration::from_secs(3));
    let tickets = std::fs::read_dir(&queue).unwrap().count();
    old_script.kill().unwrap();
    old_script.wait().unwrap();
    assert_eq!(code, 1, "cancelling a queued command is a kr error");
    assert_eq!(tickets, 0, "cancelled waiters must leave the legacy queue");
    assert!(lock.exists(), "must not release another script's lock");
    assert!(m.lines().is_empty());
}

#[test]
fn with_the_bridge_on_a_killed_kr_leaves_a_stale_lock_the_next_kr_takes_over() {
    let m = Machine::new();
    let holder = bridged(&m, "build", "echo started >> \"$LOG\"; sleep 30");
    m.wait_for_line("started");
    let pgid = m.queue_json()["resources"][0]["holders"][0]["child_pid"]
        .as_i64()
        .unwrap();
    kill9(holder);
    kill_group(pgid);
    assert!(
        m.dir.path().join("native-build.lock/owner").exists(),
        "kill -9 cannot clean up"
    );

    assert_eq!(
        finish(
            bridged(&m, "build", "echo next >> \"$LOG\""),
            Duration::from_secs(10)
        ),
        0
    );
    assert!(m.lines().contains(&"next".to_owned()));
}

#[test]
fn with_the_bridge_on_nested_kr_under_a_holder_does_not_wait_for_itself() {
    let m = Machine::new();
    let kr = bridged(
        &m,
        "build",
        "\"$KR\" lock sim -- sh -c 'echo inner >> \"$LOG\"'",
    );
    assert_eq!(finish(kr, Duration::from_secs(10)), 0);
    assert_eq!(m.lines(), ["inner"]);
    let by_ancestor: Vec<bool> = m
        .events()
        .iter()
        .filter(|e| e["type"] == "machine_lock")
        .map(|e| e["fields"]["held_by_ancestor"].as_bool().unwrap())
        .collect();
    assert_eq!(by_ancestor.len(), 2);
    assert!(
        by_ancestor.contains(&true),
        "the nested kr relies on its parent's lock"
    );
}

#[test]
fn with_the_bridge_on_the_owner_names_the_running_command_so_a_killed_kr_is_not_stale() {
    let m = Machine::new();
    let lock = m.dir.path().join("native-build.lock");
    let holder = bridged(&m, "build", "echo started >> \"$LOG\"; sleep 30");
    m.wait_for_line("started");
    let pgid = m.queue_json()["resources"][0]["holders"][0]["child_pid"]
        .as_i64()
        .unwrap();
    let owner_pid = |lock: &std::path::Path| -> i64 {
        std::fs::read_to_string(lock.join("owner"))
            .unwrap()
            .split_whitespace()
            .nth(2)
            .unwrap()
            .parse()
            .unwrap()
    };
    assert_eq!(owner_pid(&lock), pgid, "the owner is the command, not kr");

    kill9(holder);
    // The command still runs: an old script (and kr) must still see the lock as taken.
    let mut next = bridged(&m, "build", "echo next >> \"$LOG\"");
    std::thread::sleep(Duration::from_millis(2500));
    assert!(
        next.try_wait().unwrap().is_none(),
        "the lock is not stale while the command runs"
    );
    assert!(lock.join("owner").exists());

    kill_group(pgid);
    assert_eq!(finish(next, Duration::from_secs(10)), 0);
    assert!(m.lines().contains(&"next".to_owned()));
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

fn finish_with_stderr(child: Child, limit: Duration) -> (i32, String) {
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let out = rx
        .recv_timeout(limit)
        .unwrap_or_else(|_| {
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            panic!("kr did not finish within {limit:?}")
        })
        .unwrap();
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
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
    let held = m.queue_json()["resources"][2]["holders"][0].clone();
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
            && stderr.contains("less than 1s of CPU per 10m for 2s (stall_after 2s)")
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
    let holder = lock_with(
        &m,
        "build",
        "busy",
        &["--stall-after", "1s", "--max-hold", "4s"],
        "echo started >> \"$LOG\"; while :; do :; done",
    );
    let start = Instant::now();
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(20));
    assert_eq!(code, 124, "{stderr}");
    assert!(
        start.elapsed() >= Duration::from_secs(4),
        "{:?}",
        start.elapsed()
    );
    assert!(
        stderr.contains("kr stopped task `busy` as over its hold limit")
            && stderr.contains("it held the slot for 4s (max_hold 4s)")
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
        "echo started >> \"$LOG\"; exec perl -e 'select(undef, undef, undef, 0.25) while 1'",
    );
    m.wait_for_line("started");
    let start = Instant::now();
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(30));
    assert_eq!(code, 124, "{stderr}");
    assert!(
        start.elapsed() < Duration::from_secs(15),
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
/// launchd: its parent exits after 2 s, so it is no longer a descendant of the command
/// by parent ID. (kr finds it through a parent it sampled, once a second.) It writes
/// `orphan <pid>` to $LOG, then runs `work` (Perl).
fn start_orphan(work: &str) -> String {
    format!(
        "perl -MPOSIX -e 'if (fork) {{ sleep 2; exit 0 }} POSIX::setsid(); \
         open(my $f, \">>\", $ENV{{LOG}}); print $f \"orphan $$\\n\"; close $f; {work}' </dev/null >/dev/null 2>&1"
    )
}

fn orphan_pid(m: &Machine) -> i32 {
    m.lines()
        .iter()
        .find_map(|l| l.strip_prefix("orphan ")?.parse().ok())
        .unwrap()
}

fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn an_adopted_descendant_in_its_own_session_that_burns_cpu_is_progress() {
    // #104: the test runner's workers can leave the command's group, session and
    // parent chain; their CPU time is still the command's.
    let m = Machine::new();
    let burn = start_orphan("my $t = time + 12; 1 while time < $t");
    let holder = lock_with(
        &m,
        "light",
        "adopted",
        &["--stall-after", "2s"],
        &format!("{burn}; echo started >> \"$LOG\"; exec sleep 6"),
    );
    m.wait_for_line("started");
    let orphan = orphan_pid(&m);
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(30));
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
        &["--stall-after", "2s"],
        &format!("{idle}; echo started >> \"$LOG\"; exec sleep 60"),
    );
    m.wait_for_line("started");
    let orphan = orphan_pid(&m);
    let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(30));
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
fn a_waiter_ends_a_stuck_orphan_whose_kr_is_gone_and_takes_the_slot() {
    let m = Machine::new();
    let holder = lock_with(
        &m,
        "build",
        "orphaned",
        &["--stall-after", "2s"],
        "echo started >> \"$LOG\"; sleep 60",
    );
    m.wait_for_line("started");
    let held = m.queue_json()["resources"][0]["holders"][0].clone();
    let pgid = held["child_pid"].as_i64().unwrap();
    kill9(holder);
    assert!(group_alive(pgid));

    let waiter = lock_with(&m, "build", "next", &[], "echo next >> \"$LOG\"");
    let (code, stderr) = finish_with_stderr(waiter, Duration::from_secs(20));
    assert_eq!(code, 0, "{stderr}");
    assert!(
        stderr.contains("kr stopped task `orphaned` as stalled")
            && stderr.contains("orphaned command"),
        "{stderr}"
    );
    assert!(!group_alive(pgid));
    let r = reclaimed(&m);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(
        (&r[0]["by"], &r[0]["reason"]),
        (&"waiter".into(), &"stall".into())
    );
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

    // One in the configuration is said to be where it is.
    let limited = |more: &dyn Fn(&mut Command)| {
        let mut kr = m.kr();
        more(kr.args(["lock", "light", "--", "true"]));
        let out = kr.output().unwrap();
        assert_eq!(out.status.code(), Some(1));
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let stderr = limited(&|kr| {
        kr.env("KR_HOLD__LIGHT__STALL_AFTER", "ten");
    });
    assert!(
        stderr.contains("KR_HOLD__LIGHT__STALL_AFTER") && stderr.contains("`ten` is not a dur"),
        "{stderr}"
    );
    assert!(!stderr.contains("config.toml"), "{stderr}");
    let file = m.dir.path().join(".config/kr/config.toml");
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "[hold.light]\nmax_hold = \"soon\"\n").unwrap();
    let stderr = limited(&|_| {});
    assert!(
        stderr.contains("config.toml:2:") && stderr.contains("`soon` is not a duration"),
        "{stderr}"
    );
}

#[test]
fn a_waiter_leaves_alone_a_group_that_got_the_id_of_a_dead_orphan() {
    // #90 review: kr is SIGKILLed, its command exits, and the OS gives the group's ID
    // to an unrelated group. Stood in for by pointing the record at such a group.
    use std::os::unix::process::CommandExt;
    let m = Machine::new();
    let holder = lock_with(
        &m,
        "light",
        "stale",
        &["--stall-after", "1s", "--max-hold", "1s"],
        "echo started >> \"$LOG\"; sleep 60",
    );
    m.wait_for_line("started");
    std::thread::sleep(Duration::from_millis(300));
    let pgid = m.queue_json()["resources"][2]["holders"][0]["child_pid"]
        .as_i64()
        .unwrap();
    kill9(holder);
    kill_group(pgid);
    let mut unrelated = Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let slot = m.dir.path().join("state/resources/light/slot-1.lock");
    let mut record: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&slot).unwrap()).unwrap();
    assert!(record["child_started"].is_u64(), "{record}");
    record["child_pid"] = unrelated.id().into();
    std::fs::write(&slot, serde_json::to_vec(&record).unwrap()).unwrap();
    let out = m.kr().args(["queue", "light"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains(" 0/") && !text.contains("kill --"),
        "nobody is to end what is not kr's: {text}"
    );

    let start = Instant::now();
    let (code, stderr) = finish_with_stderr(
        lock_with(&m, "light", "next", &[], "echo next >> \"$LOG\""),
        Duration::from_secs(10),
    );
    assert_eq!(code, 0, "{stderr}");
    assert!(
        start.elapsed() < Duration::from_secs(3),
        "{:?}",
        start.elapsed()
    );
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        unrelated.try_wait().unwrap().is_none(),
        "kr ended a group it never started"
    );
    assert!(reclaimed(&m).is_empty(), "{:?}", reclaimed(&m));
    unrelated.kill().unwrap();
    unrelated.wait().unwrap();
}

/// `kr queue light` for people.
fn queue_text(m: &Machine) -> String {
    let out = m.kr().args(["queue", "light"]).output().unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn what_kr_queue_says_ends_an_orphan_does_so_also_without_its_leader() {
    let m = Machine::new();
    let go = m.dir.path().join("go");
    let script = format!(
        "sleep 61 >/dev/null 2>&1 & echo started >> \"$LOG\"; while [ ! -e '{}' ]; do sleep 0.05; done",
        go.display()
    );
    let holder = lock_with(&m, "light", "left", &[], &script);
    m.wait_for_line("started");
    let held = |m: &Machine| m.queue_json()["resources"][2]["holders"][0].clone();
    assert!(held(&m)["end_command"].is_null(), "its kr is there");
    kill9(holder);
    let leader = held(&m)["child_pid"].as_u64().unwrap() as u32;
    std::fs::write(&go, "").unwrap();
    wait_until(Duration::from_secs(5), || {
        kr_process::start_time(leader).is_none()
    });
    let held = held(&m);
    let end = held["end_command"].as_str().unwrap();
    assert_eq!(end, format!("kill -- -{leader}"), "{held}");
    assert_eq!(held["not_ended"], false);
    let text = queue_text(&m);
    assert!(text.contains(&format!("end it with `{end}`")), "{text}");
    assert!(
        Command::new("sh")
            .args(["-c", end])
            .status()
            .unwrap()
            .success()
    );
    wait_until(Duration::from_secs(5), || queue_text(&m).contains(" 0/"));
}

#[test]
fn a_waiter_that_ends_an_orphan_hears_its_own_stop_signal_at_once() {
    let m = Machine::new();
    let holder = lock_with(
        &m,
        "light",
        "stubborn",
        &["--max-hold", "1s"],
        // The kr that holds it would end it as well, so it goes first.
        "trap '' TERM; echo started >> \"$LOG\"; while :; do sleep 0.2; done",
    );
    m.wait_for_line("started");
    let group = m.queue_json()["resources"][2]["holders"][0]["child_pid"]
        .as_i64()
        .unwrap();
    kill9(holder);
    let waiter = lock_with(&m, "light", "waiter", &[], "echo waiter >> \"$LOG\"");
    let slot = m.dir.path().join("state/resources/light/slot-1.lock");
    wait_until(Duration::from_secs(8), || {
        std::fs::read_to_string(&slot).is_ok_and(|text| text.contains("taking_back"))
    });
    // It is an orphan still while somebody ends it.
    assert!(queue_text(&m).contains("ORPHAN"), "{}", queue_text(&m));
    let begun = Instant::now();
    let stop = Command::new("kill").arg(waiter.id().to_string()).status();
    assert!(stop.unwrap().success());
    let (code, stderr) = finish_with_stderr(waiter, Duration::from_secs(5));
    assert_ne!(code, 0, "{stderr}");
    assert!(
        begun.elapsed() < Duration::from_secs(2),
        "{:?}",
        begun.elapsed()
    );
    assert!(group_alive(group), "it was too early for SIGKILL");

    // The next one does the rest.
    let next = lock_with(&m, "light", "next", &[], "echo next >> \"$LOG\"");
    let (code, stderr) = finish_with_stderr(next, Duration::from_secs(20));
    assert_eq!(code, 0, "{stderr}");
    assert!(!group_alive(group));
    assert_eq!(reclaimed(&m).len(), 1);
    assert!(!m.lines().contains(&"waiter".to_owned()));
}

#[test]
fn a_command_over_its_limit_goes_with_all_it_started_however_stubborn() {
    // The command minds SIGTERM or not; what it started, in its group and in one of its own,
    // does not.
    for minds in [true, false] {
        let m = Machine::new();
        let stubborn = "$SIG{TERM} = 'IGNORE'; open(my $f, '>>', $ENV{LOG}); print $f \"pid $$\\n\"; close $f; sleep 60";
        let trap = if minds { "" } else { "trap '' TERM; " };
        let script = format!(
            "{trap}perl -e '{0}' & perl -e 'setpgrp(0, 0); {0}' & while :; do sleep 0.1; done",
            stubborn.replace('\'', "\"")
        );
        let begun = Instant::now();
        let holder = lock_with(&m, "build", "t", &["--max-hold", "2s"], &script);
        let (code, stderr) = finish_with_stderr(holder, Duration::from_secs(20));
        assert_eq!(code, 124, "{stderr}");
        // One that does not mind has the grace, after the 2 seconds.
        let took = begun.elapsed();
        assert!(minds || took >= Duration::from_secs(7), "{took:?}");
        let lines = m.lines();
        let pids = lines.iter().filter_map(|l| l.strip_prefix("pid "));
        let pids: Vec<u32> = pids.map(|p| p.parse().unwrap()).collect();
        assert_eq!(pids.len(), 2, "{lines:?}");
        wait_until(Duration::from_secs(2), || {
            pids.iter().all(|p| kr_process::start_time(*p).is_none())
        });
    }
}
