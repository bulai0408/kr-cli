//! What a lease does about its device after a stop signal. Its own test program: the signal goes
//! to the whole process, and there is only one first signal.
#![allow(clippy::disallowed_methods, reason = "a test may signal itself")]

mod fake;

use std::time::{Duration, Instant};

use fake::{Answer, Fake, LIMIT, boot, hold, locks_in};
use kr_sim::Simctl;

const SECOND: Duration = Duration::from_secs(1);

#[test]
fn a_stop_signal_shuts_every_leased_device_down_early_and_again_at_the_end() {
    kr_exec::catch_stop_signals().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let locks = locks_in(&dir);
    let fake = Fake::new();
    let simctl = Simctl::new(fake.clone(), None);
    let [works, slow, late, fails] =
        ["WORKS", "SLOW", "UDID-1", "FAILS"].map(|udid| boot(&locks, udid, &simctl).unwrap());
    let untouched = hold(&locks, "UNTOUCHED");
    fake.forget();
    fake.answers_for("SLOW", &[Answer::WorksAfter(2 * SECOND)]);
    fake.answers_for("UDID-1", &[Answer::Late]);
    fake.answers_for("FAILS", &[Answer::Fails]);
    let asked = |udid: &str| fake.commands_for(udid).len();

    let stopped = Instant::now();
    // SAFETY: plain kill(2) to this process.
    unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    // Nobody has given a device back yet, and nobody has to.
    let all = ["WORKS", "SLOW", "UDID-1", "FAILS"];
    while all.iter().any(|udid| asked(udid) == 0) {
        assert!(stopped.elapsed() < 10 * SECOND);
        std::thread::sleep(SECOND / 100);
    }
    assert!(stopped.elapsed() >= Duration::from_millis(300));
    std::thread::sleep(SECOND / 2);
    assert!(all.iter().all(|udid| asked(udid) == 1), "once each");
    assert!(all.iter().all(|udid| !locks.is_free(udid)));

    // That it worked early does not count: a command could have booted the device since.
    works.release().shutdown.unwrap();
    let commands = fake.commands_for("WORKS");
    assert_eq!(commands.len(), 2);
    assert!(
        commands
            .iter()
            .all(|c| c.cleanup && c.args[1] == "shutdown")
    );
    assert_eq!(commands[0].timeout, Some(LIMIT));

    // The last request waits for the early one, and both have 30 s together.
    slow.release().shutdown.unwrap();
    assert!(stopped.elapsed() >= 2 * SECOND);
    let left = fake.commands_for("SLOW")[1].timeout.unwrap();
    assert!(left <= LIMIT - 2 * SECOND && left > LIMIT / 2, "{left:?}");

    // One that took all of the time is not followed by another.
    let released = late.release();
    let error = format!("{:#}", released.shutdown.unwrap_err());
    assert_eq!(error, "UDID-1 did not shut down in time");
    assert!(released.freed.is_ok() && locks.failed_lately("UDID-1"));
    assert_eq!(asked("UDID-1"), 1);

    // One that failed is.
    fails.release().shutdown.unwrap();
    assert_eq!(asked("FAILS"), 2);
    assert!(!locks.failed_lately("FAILS"));

    // What was never touched stays so, and is given back.
    let error = untouched
        .boot(&simctl, None, "mine")
        .err()
        .unwrap()
        .to_string();
    let expected = "stopped by signal 15 before Stop-Verify-UNTOUCHED was booted";
    assert_eq!(error, expected);
    assert_eq!(asked("UNTOUCHED"), 0);
    assert!(locks.is_free("UNTOUCHED"));
}
