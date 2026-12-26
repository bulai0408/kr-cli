//! What a lease asks of `simctl` to shut its device down, and what it makes of the answers. No
//! stop signal here; see `stopped.rs`.

mod fake;

use std::time::Duration;

use fake::{Answer, Fake, LIMIT, UDID, hold, locks_in};
use kr_sim::Simctl;

#[test]
fn a_device_that_does_not_shut_down_is_noted_until_it_does() {
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let simctl = Simctl::new(fake.clone(), None);
    let lease = hold(&locks, UDID).boot(&simctl).unwrap();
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
    assert!(hold(&locks, UDID).boot(&simctl).is_err());
    assert_eq!(fake.calls(), ["shutdown"]);
    assert!(locks.failed_lately(UDID) && locks.is_free(UDID));

    let lease = hold(&locks, UDID).boot(&simctl).unwrap();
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
    let lease = hold(&locks, UDID).boot(&simctl).unwrap();
    fake.answers(&[Answer::Fails, Answer::Fails]);
    assert!(lease.release().shutdown.is_err());
    assert!(!locks.failed_lately(UDID));
    // The device was deleted: it is off for good.
    let lease = hold(&locks, "DELETED").boot(&simctl).unwrap();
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
    let lease = hold(&locks, UDID).boot(&simctl).unwrap();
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
