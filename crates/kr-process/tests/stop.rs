//! How commands follow the stop signals to kr. Its own test program with one test: the signals go
//! to the whole process, and there is only one first signal.
#![cfg(target_os = "macos")]
#![allow(clippy::disallowed_methods, reason = "a test may signal itself")]

use std::process::Command;
use std::time::{Duration, Instant};

use kr_process::{Look, Machine, OwnChild, stop};

const LONG: Duration = Duration::from_secs(60);

fn start(script: &str) -> OwnChild {
    let mut command = Command::new("sh");
    OwnChild::spawn(&Machine, command.args(["-c", script]), &[], LONG).unwrap()
}

/// Ignores what asks it to stop, and ends by itself after 40 s.
const STUBBORN: &str = "trap '' INT TERM; for i in $(seq 400); do sleep 0.1; done";

fn signal_me(signal: i32) -> Instant {
    // SAFETY: plain kill(2) to this process.
    unsafe { libc::kill(libc::getpid(), signal) };
    Instant::now()
}

fn wait(most: Duration, mut is: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !is() {
        assert!(begun.elapsed() < most);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_stop_signal_reaches_all_commands_once_and_a_second_one_ends_them() {
    let mut stubborn = start(STUBBORN);
    let mut plain = start("sleep 40");
    // As if it needed 2 s to clean up.
    let mut service = start(
        "trap 'sleep 2; exit 6' TERM; while :; do sleep 0.1; [ $((n+=1)) -lt 400 ] || exit; done",
    )
    .outlasting_stop_signals();
    // Is stopping already, for another reason.
    let mut stopping = start(STUBBORN);
    std::thread::sleep(Duration::from_millis(500));
    assert!(stopping.stop(libc::SIGTERM).unwrap());
    assert_eq!((stop::signal(), stop::since()), (None, None));

    let first = signal_me(libc::SIGINT);
    // Any thread may get it, so not necessarily at once.
    wait(Duration::from_secs(5), || {
        stop::signal() == Some(libc::SIGINT)
    });
    let mut ended = None;
    wait(Duration::from_secs(10), || {
        assert_eq!(stubborn.look().unwrap(), Look::Stopping);
        assert_eq!(stopping.look().unwrap(), Look::Stopping);
        if let Look::Over(over) = plain.look().unwrap() {
            ended = Some(over);
        }
        ended.is_some()
    });
    let ended = ended.unwrap();
    assert_eq!(ended.stopped_by, Some(libc::SIGINT), "and not by itself");
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        ended.status.unwrap().signal(),
        Some(libc::SIGINT),
        "as it came"
    );

    // The caller and an outer kr both tell it: that is one signal, and it stays the first.
    while first.elapsed() < Duration::from_millis(600) {
        std::thread::sleep(Duration::from_millis(10));
    }
    signal_me(libc::SIGTERM);
    let quiet = Instant::now();
    while quiet.elapsed() < Duration::from_secs(1) {
        assert_eq!(stubborn.look().unwrap(), Look::Stopping);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(stop::signal(), Some(libc::SIGINT));

    // One that starts now never saw the signal come, and is told all the same: nothing that kr
    // looked at before it started the command can be out of date.
    let mut late = start("sleep 40");
    wait(
        Duration::from_secs(10),
        || matches!(late.look().unwrap(), Look::Over(over) if over.stopped_by == Some(libc::SIGINT)),
    );

    let second = signal_me(libc::SIGTERM);
    for child in [&mut stubborn, &mut stopping] {
        wait(Duration::from_secs(10), || {
            matches!(child.look().unwrap(), Look::Over(_))
        });
    }
    assert!(
        second.elapsed() < Duration::from_secs(5),
        "long before their time is over"
    );
    assert_eq!(service.look().unwrap(), Look::Runs, "kr still needs it");
    let ended = service.end().unwrap();
    assert_eq!(ended.stopped_by, None);
    let code = ended.status.unwrap().code();
    assert_eq!(code, Some(6), "kr ends it in its turn, and it has its time");
}
