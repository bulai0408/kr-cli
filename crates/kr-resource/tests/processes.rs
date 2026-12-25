//! Tests that spawn processes. Kept apart from pool.rs, and run one at a time: a
//! process forked by one test thread briefly holds copies of another thread's lock
//! files (with their locks) until it execs.

#![allow(clippy::disallowed_methods, reason = "only what a test started itself")]

use jiff::Timestamp;
use std::sync::Mutex;

use kr_resource::{Holder, Orphans, Pool, Resource};

static SERIAL: Mutex<()> = Mutex::new(());

fn holder(task: &str) -> Holder {
    Holder {
        project: Some("krill".into()),
        task: task.into(),
        pid: std::process::id(),
        command: None,
        started: Timestamp::now(),
        worktree: None,
        limits: None,
        progress: None,
        taking_back: None,
        wants: None,
    }
}

/// Writes a slot record as a crashed kr would leave it: no lock, but a command group.
fn leave_orphan(dir: &std::path::Path, pgid: u32) {
    let mut h = holder("crashed");
    h.pid = 999_999;
    h.command = Some(kr_resource::RunningCommand::of(pgid));
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(
        dir.join("build/slot-1.lock"),
        serde_json::to_vec(&h).unwrap(),
    )
    .unwrap();
}

#[test]
fn a_slot_whose_command_group_still_runs_stays_held() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut orphan = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    leave_orphan(dir.path(), orphan.id());

    let status = pool.status(Resource::Build, 1).unwrap();
    assert_eq!(status.holders.len(), 1);
    assert!(status.holders[0].orphan);
    assert!(pool.is_held(Resource::Build, 1));
    assert!(
        pool.try_acquire(Resource::Build, 1, &holder("next"))
            .unwrap()
            .is_none()
    );

    orphan.kill().unwrap();
    orphan.wait().unwrap();
    assert!(
        pool.try_acquire(Resource::Build, 1, &holder("next"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn a_slot_left_by_a_dead_holder_with_no_command_is_free() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    gone.wait().unwrap();
    leave_orphan(dir.path(), gone.id());

    assert!(pool.status(Resource::Build, 1).unwrap().holders.is_empty());
    assert!(
        pool.try_acquire(Resource::Build, 1, &holder("next"))
            .unwrap()
            .is_some()
    );
}

#[test]
fn the_current_process_parent_is_an_ancestor_and_a_child_is_not() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let parent = std::os::unix::process::parent_id();
    assert!(kr_resource::is_ancestor(parent));
    assert!(kr_resource::is_ancestor(std::process::id()));
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    assert!(!kr_resource::is_ancestor(child.id()));
    child.kill().unwrap();
    child.wait().unwrap();
}

// Waiter-side reclaim (ADR 0030) must only ever end the group kr started. A slot
// record outlives its group after kr is SIGKILLed, and the OS may give the group's
// ID to an unrelated group leader later (#90 review).

/// An unrelated idle group leader, as a reused process group ID would name.
fn unrelated_group() -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let child = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(200));
    child
}

/// A record a SIGKILLed kr left: limits that are long over, the command group `pgid`,
/// and `extra` fields (such as the leader's start time).
fn leave_stale_record(dir: &std::path::Path, pgid: u32, extra: serde_json::Value) {
    let mut record = serde_json::json!({
        "project": "krill",
        "task": "long-gone",
        "pid": 999_999,
        "child_pid": pgid,
        "started": "2026-01-01T00:00:00Z",
        "limits": { "stall_after_secs": 1, "max_hold_secs": 1 },
    });
    record
        .as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    std::fs::create_dir_all(dir.join("light")).unwrap();
    std::fs::write(
        dir.join("light/slot-1.lock"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
}

fn alive(child: &mut std::process::Child) -> bool {
    child.try_wait().unwrap().is_none()
}

/// What a waiter does until all it ends has come to its end.
fn reclaim(pool: &Pool) -> usize {
    let grace = std::time::Duration::from_secs(1);
    let mut orphans = Orphans::new(pool, Resource::Light, &kr_process::Machine, grace);
    orphans.check(Timestamp::now()).unwrap();
    let mut slots = 0;
    for _ in 0..40 {
        slots += orphans.step(Timestamp::now()).unwrap().0.len();
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    slots
}

#[test]
fn a_waiter_never_ends_a_group_that_reused_the_id_of_a_recorded_command() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut other = unrelated_group();
    // The recorded leader started at another time than the process now holding its ID.
    leave_stale_record(
        dir.path(),
        other.id(),
        serde_json::json!({ "child_started": 1 }),
    );

    assert_eq!(reclaim(&pool), 0);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(alive(&mut other), "kr ended a group it never started");
    // The record is stale, so the slot is free.
    assert!(pool.status(Resource::Light, 1).unwrap().holders.is_empty());
    assert!(
        pool.try_acquire(Resource::Light, 1, &holder("next"))
            .unwrap()
            .is_some()
    );
    other.kill().unwrap();
    other.wait().unwrap();
}

#[test]
fn a_record_without_the_leaders_start_time_holds_nothing_and_ends_nobody() {
    // Written by kr 0.1.4 or older: the group cannot be told apart from a reused one, so
    // nothing could ever take the slot back from it.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut other = unrelated_group();
    leave_stale_record(dir.path(), other.id(), serde_json::json!({}));

    assert_eq!(reclaim(&pool), 0);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(alive(&mut other));
    assert!(!pool.is_held(Resource::Light, 1));
    other.kill().unwrap();
    other.wait().unwrap();
}

#[test]
fn a_waiter_ends_the_recorded_command_when_its_leader_is_the_same_process() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut orphan = unrelated_group();
    let started = kr_process::start_time(orphan.id()).unwrap();
    leave_stale_record(
        dir.path(),
        orphan.id(),
        serde_json::json!({ "child_started": started }),
    );

    assert_eq!(reclaim(&pool), 1);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!alive(&mut orphan));
    assert!(!pool.is_held(Resource::Light, 1));
}

/// The fields of a record that say which command it was.
fn fields(command: &kr_resource::RunningCommand) -> serde_json::Value {
    serde_json::to_value(command).unwrap()
}

/// A command whose leader is gone while `sleep`s in its group go on: one the leader
/// started, or one a process started that is gone as well.
fn left_behind(by_leader: bool) -> (kr_resource::RunningCommand, Vec<u32>) {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::CommandExt;
    let script = match by_leader {
        true => "sleep 30 >&- & echo $!; read go",
        false => "(sleep 30 >&- & echo $!); read go",
    };
    let mut leader = std::process::Command::new("sh")
        .args(["-c", script])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut out = BufReader::new(leader.stdout.take().unwrap());
    out.read_line(&mut line).unwrap();
    let command = kr_resource::RunningCommand::of(leader.id());
    assert!(command.runs());
    leader.stdin.take().unwrap().write_all(b"\n").unwrap();
    leader.wait().unwrap();
    (command, vec![line.trim().parse().unwrap()])
}

fn there(pids: &[u32]) -> bool {
    pids.iter().all(|p| kr_process::start_time(*p).is_some())
}

fn end(pids: &[u32]) {
    for pid in pids {
        // SAFETY: plain kill(2) on a process this test started.
        unsafe { libc::kill(*pid as libc::pid_t, libc::SIGKILL) };
    }
}

#[test]
fn what_is_left_of_a_command_without_its_leader_holds_the_slot_and_can_be_ended() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    for by_leader in [true, false] {
        for limited in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let pool = Pool::new(dir.path());
            let mut other = unrelated_group();
            let (command, left) = left_behind(by_leader);
            let mut extra = fields(&command);
            if !limited {
                extra["limits"] = serde_json::json!({});
            }
            leave_stale_record(dir.path(), command.shown_pid(), extra);
            assert!(pool.is_held(Resource::Light, 1));

            // Held is what can be taken back, and only by its limit.
            assert_eq!(reclaim(&pool), usize::from(limited));
            assert_eq!(pool.is_held(Resource::Light, 1), !limited);
            assert_eq!(there(&left), !limited);
            end(&left);
            let begun = std::time::Instant::now();
            while pool.is_held(Resource::Light, 1) {
                assert!(begun.elapsed() < std::time::Duration::from_secs(5));
            }
            assert!(alive(&mut other), "kr ended a group it never started");
            other.kill().unwrap();
            other.wait().unwrap();
        }
    }
}

#[test]
fn a_group_without_a_leader_that_may_not_be_the_recorded_one_holds_nothing_and_is_left_alone() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let (command, left) = left_behind(false);
    let known = fields(&command);
    let id = known["child_id"].as_u64().unwrap();
    let with = |field: &str, value: serde_json::Value| {
        let mut record = known.clone();
        record[field] = value;
        record
    };
    for (what, extra) in [
        (
            "long after the command",
            with("child_id", (id - 60_000).into()),
        ),
        ("before the command", with("child_id", (id + 60_000).into())),
        (
            "another start of the system",
            with("child_boot", "other".into()),
        ),
        (
            "no such field (0.1.9)",
            with("child_boot", serde_json::Value::Null),
        ),
        (
            "no such field (0.1.9)",
            with("child_id", serde_json::Value::Null),
        ),
    ] {
        leave_stale_record(dir.path(), command.shown_pid(), extra);
        assert!(!pool.is_held(Resource::Light, 1), "{what}");
        assert_eq!(reclaim(&pool), 0, "{what}");
        assert!(there(&left), "{what}: kr ended what may not be its own");
    }
    end(&left);
}
