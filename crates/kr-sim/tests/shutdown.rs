//! What a lease asks of `simctl` to shut its device down, and what it makes of the answers. No
//! stop signal here; see `stopped.rs`.

mod fake;

use std::path::PathBuf;
use std::time::Duration;

use fake::{Answer, Fake, LIMIT, UDID, boot, hold, locks_in};
use kr_sim::Simctl;

#[test]
fn a_device_that_does_not_shut_down_is_noted_until_it_does() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let simctl = Simctl::new(fake.clone(), None);
    let lease = boot(&locks, UDID, &simctl).unwrap();
    assert!(!locks.failed_lately(UDID));
    fake.answers(&[Answer::Late]);
    let released = lease.release();
    released.freed.unwrap();
    let error = format!("{:#}", released.shutdown.unwrap_err());
    assert!(error.contains("timed out after 30s"), "{error}");
    assert!(locks.failed_lately(UDID) && locks.is_free(UDID));
    assert_eq!(fake.calls(), ["shutdown", "bootstatus", "shutdown"]);

    // It does not boot either. That took all the time already, so it is not asked again.
    fake.forget();
    fake.answers(&[Answer::Late]);
    assert!(boot(&locks, UDID, &simctl).is_err());
    assert_eq!(fake.calls(), ["shutdown"]);
    assert!(locks.failed_lately(UDID) && locks.is_free(UDID));

    let lease = boot(&locks, UDID, &simctl).unwrap();
    assert!(!locks.failed_lately(UDID));
    // An error counts too, if the device is there.
    fake.answers(&[Answer::Fails]);
    assert!(lease.release().shutdown.is_err());
    assert!(locks.failed_lately(UDID));
}

#[test]
fn a_shutdown_that_fails_says_nothing_about_a_device_nobody_can_see() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let simctl = Simctl::new(fake.clone(), None);
    // CoreSimulator cannot be reached.
    let lease = boot(&locks, UDID, &simctl).unwrap();
    fake.answers(&[Answer::Fails, Answer::Fails]);
    assert!(lease.release().shutdown.is_err());
    assert!(!locks.failed_lately(UDID));
    // The device was deleted: it is off for good.
    let lease = boot(&locks, "DELETED", &simctl).unwrap();
    fake.answers_for("DELETED", &[Answer::Fails]);
    lease.release().shutdown.unwrap();
    assert!(!locks.failed_lately("DELETED"));
    assert_eq!(fake.calls().last().unwrap(), "list");
}

#[test]
fn all_that_shuts_a_device_down_goes_on_after_a_stop_signal_and_has_a_limit() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let simctl = Simctl::new(fake.clone(), None);
    let lease = boot(&locks, UDID, &simctl).unwrap();
    fake.answers(&[Answer::FailsAfter(Duration::from_secs(1))]);
    assert!(lease.release().shutdown.is_err());
    let commands = fake.commands();
    let seen: Vec<_> = commands
        .iter()
        .map(|c| (c.args[1].as_str(), c.cleanup))
        .collect();
    let all = [
        ("shutdown", true),
        ("bootstatus", false),
        ("shutdown", true),
        ("list", true),
    ];
    assert_eq!(seen, all);
    assert_eq!(commands[0].timeout, Some(LIMIT));
    assert_eq!(commands[2].timeout, Some(LIMIT));
    // Finding out more is within the same 30 s.
    let left = commands[3].timeout.unwrap();
    assert!(
        left <= LIMIT - Duration::from_secs(1) && left > LIMIT / 2,
        "{left:?}"
    );
}

#[test]
fn a_request_that_a_signal_ends_is_made_again_and_says_nothing_about_the_device() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let simctl = Simctl::new(fake.clone(), None);
    let first = boot(&locks, UDID, &simctl).unwrap();
    fake.forget();
    fake.answers(&[Answer::Killed]);
    first.release().shutdown.unwrap();
    assert_eq!(fake.calls(), ["shutdown", "shutdown"]);

    // Again, and that is enough.
    let second = boot(&locks, UDID, &simctl).unwrap();
    fake.forget();
    fake.answers(&[Answer::Killed, Answer::Killed]);
    assert!(second.release().shutdown.is_err());
    assert_eq!(fake.calls(), ["shutdown", "shutdown"]);
    assert!(!locks.failed_lately(UDID));
}

#[test]
fn a_lease_stays_on_record_until_its_device_is_known_to_be_off() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let xcode = PathBuf::from("/Applications/Xcode-old.app");
    let simctl = Simctl::new(fake.clone(), Some(xcode.clone()));
    let record = dir.path().join("sims").join(format!("{UDID}.json"));
    let held = hold(&locks, UDID);
    assert_eq!(held.left(), None);
    assert!(!record.exists() && locks.holder(UDID).is_none());
    drop(held);
    // It did not go off: that stays to be seen, with the Xcode it was booted by.
    let lease = boot(&locks, UDID, &simctl).unwrap();
    let id = lease.lock().hold_id();
    assert_eq!(locks.holder(UDID).unwrap().hold_id, id);
    fake.answers(&[Answer::Late]);
    lease.release().freed.unwrap();
    assert!(locks.is_free(UDID) && locks.holder(UDID).is_none());
    let left = || hold(&locks, UDID).left().unwrap().clone();
    assert_eq!((left().hold_id, left().developer_dir), (id, Some(xcode)));
    // Somebody who takes it and lets it go again untouched leaves it so. A lease ends it.
    drop(hold(&locks, UDID));
    assert_eq!(left().task, "mine");
    let next = hold(&locks, UDID).boot(&simctl, None, "next").unwrap();
    assert_eq!(locks.holder(UDID).unwrap().task, "next");
    next.release().shutdown.unwrap();
    assert!(!record.exists());
}

#[test]
fn what_kr_0_1_10_left_in_a_lock_file_means_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let sims = dir.path().join("sims");
    std::fs::create_dir_all(&sims).unwrap();
    let old = r#"{"project":"P","task":"old","pid":77,"started":"2026-12-26T00:00:00Z"}"#;
    std::fs::write(sims.join(format!("{UDID}.lock")), old).unwrap();
    assert!(locks.is_free(UDID) && locks.holder(UDID).is_none());
    // That one has the device, and nobody can tell more about it.
    let lock = std::fs::File::open(sims.join(format!("{UDID}.lock"))).unwrap();
    lock.lock().unwrap();
    assert!(!locks.is_free(UDID) && locks.without_kr(UDID).is_none());
    drop(lock);
    assert_eq!(hold(&locks, UDID).left(), None);
}

#[test]
fn a_lease_whose_state_directory_was_deleted_leaves_the_next_holder_alone() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let simctl = Simctl::new(fake.clone(), None);
    let one = boot(&locks, UDID, &simctl).unwrap();
    std::fs::remove_dir_all(dir.path().join("sims")).unwrap();
    let two = hold(&locks, UDID).boot(&simctl, None, "two").unwrap();
    fake.forget();
    one.release().shutdown.unwrap();
    assert!(fake.calls().is_empty(), "somebody else uses it");
    assert_eq!(locks.holder(UDID).unwrap().task, "two");
    // Nobody else came: then nobody else shuts it down.
    std::fs::remove_dir_all(dir.path().join("sims")).unwrap();
    two.release().shutdown.unwrap();
    assert_eq!(fake.calls(), ["shutdown"]);
    assert!(!dir.path().join("sims").exists());
}
