//! Tests that spawn processes. Kept apart from pool.rs and the unit tests, and run one at
//! a time: a process forked by one test thread briefly holds copies of another thread's
//! lock files (with their locks) until it execs.

use jiff::Timestamp;
use std::sync::Mutex;

use kr_resource::{Holder, Pool, Resource};

static SERIAL: Mutex<()> = Mutex::new(());

fn holder(task: &str) -> Holder {
    Holder {
        project: Some("krill".into()),
        task: task.into(),
        pid: std::process::id(),
        child_pid: None,
        child_started: None,
        started: Timestamp::now(),
        worktree: None,
        limits: None,
        progress: None,
        wants: None,
    }
}

/// Writes a slot record as a crashed kr would leave it: no lock, but a command group.
fn leave_orphan(dir: &std::path::Path, pgid: u32) {
    let mut h = holder("crashed");
    h.pid = 999_999;
    h.child_pid = Some(pgid);
    std::fs::create_dir_all(dir.join("build")).unwrap();
    std::fs::write(dir.join("build/slot-1.lock"), "").unwrap();
    std::fs::write(
        dir.join("build/slot-1.json"),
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
    assert!(pool.is_held(Resource::Build, 1).unwrap());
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
    std::fs::write(dir.join("light/slot-1.lock"), "").unwrap();
    std::fs::write(
        dir.join("light/slot-1.json"),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
}

fn alive(child: &mut std::process::Child) -> bool {
    child.try_wait().unwrap().is_none()
}

fn reclaim(pool: &Pool) -> usize {
    pool.reclaim_orphans(
        Resource::Light,
        &kr_resource::hold::SystemProbe,
        std::time::Duration::from_secs(1),
    )
    .unwrap()
    .len()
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
fn a_record_without_the_leaders_start_time_is_never_ended_by_a_waiter() {
    // Written by kr 0.1.4 or older: the group cannot be told apart from a reused one.
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut other = unrelated_group();
    leave_stale_record(dir.path(), other.id(), serde_json::json!({}));

    assert_eq!(reclaim(&pool), 0);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(alive(&mut other));
    // As before this change: held while the group lives, free once it is gone.
    assert!(pool.is_held(Resource::Light, 1).unwrap());
    other.kill().unwrap();
    other.wait().unwrap();
    assert!(!pool.is_held(Resource::Light, 1).unwrap());
}

#[test]
fn a_waiter_ends_the_recorded_command_when_its_leader_is_the_same_process() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut orphan = unrelated_group();
    let started = kr_resource::hold::start_time(orphan.id()).unwrap();
    leave_stale_record(
        dir.path(),
        orphan.id(),
        serde_json::json!({ "child_started": started }),
    );

    assert_eq!(reclaim(&pool), 1);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!alive(&mut orphan));
    assert!(!pool.is_held(Resource::Light, 1).unwrap());
}

#[test]
fn the_system_probe_sees_a_sleeping_child_still_and_its_group_gone_after_it_exits() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    use kr_resource::hold::{Probe, SystemProbe};
    use std::os::unix::process::CommandExt;
    let mut child = std::process::Command::new("sleep")
        .arg("5")
        .process_group(0)
        .spawn()
        .unwrap();
    let pgid = child.id();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let first = SystemProbe.sample(pgid, None).unwrap();
    assert_eq!(first.pids, vec![pgid]);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(SystemProbe.sample(pgid, Some(&first)).unwrap(), first);
    child.kill().unwrap();
    child.wait().unwrap();
    assert_eq!(SystemProbe.sample(pgid, Some(&first)), None);
}
