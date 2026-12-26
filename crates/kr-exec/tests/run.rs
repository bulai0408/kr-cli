//! [`Runner::run`] with real commands: what they print is kept, and none can keep kr waiting.

use std::time::{Duration, Instant};

use kr_exec::{Command, RealRunner, Runner};

fn sh(script: &str) -> Command {
    Command::new("sh").args(["-c", script])
}

#[test]
fn all_that_a_command_prints_is_kept_apart() {
    // More than a pipe holds, on both at once.
    let script =
        "for i in $(seq 20000); do echo out $i; echo err $i >&2; done; printf last; exit 3";
    let out = RealRunner.run(&sh(script)).unwrap();
    let all = |name: &str| {
        (1..=20000)
            .map(|i| format!("{name} {i}\n"))
            .collect::<String>()
    };
    assert_eq!((out.status, out.timed_out), (Some(3), false));
    assert!(out.stdout == all("out") + "last");
    assert!(out.stderr == all("err"));
}

#[test]
fn what_a_command_leaves_in_the_background_is_not_waited_for() {
    // It holds both pipes, for 20 s.
    let started = Instant::now();
    let out = RealRunner.run(&sh("sleep 20 & echo done")).unwrap();
    assert!(out.success());
    assert_eq!(out.stdout, "done\n");
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[test]
fn a_command_that_closes_its_output_is_still_waited_for() {
    let out = RealRunner.run(&sh("exec >&- 2>&-; sleep 0.5; exit 4"));
    assert_eq!(out.unwrap().status, Some(4));
}

#[test]
fn a_command_past_its_timeout_is_ended_and_no_success_whatever_it_exits_with() {
    let script = "trap 'exit 0' TERM; echo begun; while :; do sleep 0.1; done";
    let command = sh(script).timeout(Duration::from_secs(1));
    let out = RealRunner.run(&command).unwrap();
    assert_eq!((out.status, out.timed_out), (Some(0), true));
    assert!(!out.success());
    assert_eq!(out.stdout, "begun\n");
    assert_eq!(out.stderr.lines().last(), Some("timed out after 1s"));
}

#[test]
fn a_command_that_a_signal_ends_has_the_exit_code_a_shell_gives_it() {
    let out = RealRunner.run(&sh("kill -KILL $$")).unwrap();
    assert_eq!((out.status, out.timed_out), (Some(137), false));
}
