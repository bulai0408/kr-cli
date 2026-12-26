//! Tests that spawn processes. Kept apart from pool.rs and the unit tests, and run one at
//! a time: a process forked by one test thread briefly holds copies of another thread's
//! lock files (with their locks) until it execs.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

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

// A slot record outlives its group after kr is SIGKILLed, and the OS may give the group's
// ID to an unrelated group leader later (#90 review).

/// A command that has a slot with `record` fields (such as the leader's start time) in its
/// record, and whether the slot counts as held.
fn held_by_sleep(record: impl Fn(u32) -> Option<u64>) -> (bool, bool) {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut command = std::process::Command::new("sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    let mut h = holder("long-gone");
    h.pid = 999_999;
    h.child_pid = Some(command.id());
    h.child_started = record(command.id());
    std::fs::create_dir_all(dir.path().join("light")).unwrap();
    std::fs::write(dir.path().join("light/slot-1.lock"), "").unwrap();
    let json = serde_json::to_vec(&h).unwrap();
    std::fs::write(dir.path().join("light/slot-1.json"), json).unwrap();
    let held = || pool.is_held(Resource::Light, 1).unwrap();
    let while_it_runs = held();
    assert!(
        command.try_wait().unwrap().is_none(),
        "looking ends nothing"
    );
    command.kill().unwrap();
    command.wait().unwrap();
    (while_it_runs, held())
}

#[test]
fn a_record_holds_its_slot_only_for_the_command_it_names() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    assert_eq!(held_by_sleep(kr_process::start_time), (true, false));
    // The recorded leader started at another time than the process now holding its ID.
    assert_eq!(held_by_sleep(|_| Some(1)), (false, false));
    // Nobody can tell (kr 0.1.4 or older), so it counts.
    assert_eq!(held_by_sleep(|_| None), (true, false));
}

/// The same rule for whoever gives the slot back: kr itself, by name or by dropping it.
#[test]
fn a_slot_goes_back_with_its_record_only_once_its_command_is_collected() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let take = || pool.try_acquire(Resource::Sim, 1, &holder("a")).unwrap();
    let start = |slot: &kr_resource::Slot| {
        let mut command = std::process::Command::new("sleep");
        let locks = std::slice::from_ref(slot.lock());
        let grace = std::time::Duration::from_secs(5);
        kr_process::OwnChild::spawn(&kr_process::Machine, command.arg("30"), locks, grace).unwrap()
    };
    let slot = take().unwrap();
    let child = start(&slot);
    drop(child);
    slot.give_back().unwrap();
    assert!(!pool.is_held(Resource::Sim, 1).unwrap());

    for by_name in [true, false] {
        let slot = take().unwrap();
        let child = start(&slot);
        match by_name {
            true => assert!(slot.give_back().is_err()),
            false => drop(slot),
        }
        assert!(pool.holder(Resource::Sim, 1).unwrap().is_some());
        assert!(pool.is_held(Resource::Sim, 1).unwrap());
        assert!(take().is_none());
        // The last user of the lock lets it go. The record it leaves is a dead kr's.
        drop(child);
        assert!(!pool.is_held(Resource::Sim, 1).unwrap());
    }
}
