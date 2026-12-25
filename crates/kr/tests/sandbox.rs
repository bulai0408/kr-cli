//! Tests cannot send a signal to anything they did not start: `scripts/check.sh` runs them
//! in a sandbox. kr ends processes, and a mutated check in it once ended all the programs
//! of whoever ran the tests.

#![cfg(target_os = "macos")]

use std::process::Command;

fn signal(pid: i32, signal: libc::c_int) -> Result<(), Option<i32>> {
    // SAFETY: plain kill(2).
    match unsafe { libc::kill(pid, signal) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error().raw_os_error()),
    }
}

#[test]
fn a_signal_reaches_what_a_test_started_and_nothing_outside_the_sandbox() {
    // A `sleep` the script started before it entered the sandbox, for this alone.
    let outside = std::env::var("CHECK_SH_OUTSIDE")
        .expect("run the tests with scripts/check.sh, never with cargo test");
    let outside: i32 = outside.parse().unwrap();
    // Signal 0 first: were it allowed, the next would end the process.
    for s in [0, libc::SIGTERM, libc::SIGKILL] {
        assert_eq!(signal(outside, s), Err(Some(libc::EPERM)), "signal {s}");
    }

    let mut own = Command::new("sleep").arg("60").spawn().unwrap();
    assert_eq!(signal(own.id() as i32, libc::SIGTERM), Ok(()));
    assert!(!own.wait().unwrap().success());
}
