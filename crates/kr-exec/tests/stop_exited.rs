//! A stop signal and the leader's own exit at once. Its own test binary: the signal goes to the
//! whole process.

use kr_exec::{Command, RealRunner, Runner};

#[test]
fn a_leader_that_exits_as_the_stop_signal_comes_does_not_leave_its_group_behind() {
    let dir = tempfile::tempdir().unwrap();
    let done = dir.path().join("done");
    // As when all of the tree is told to stop: this process gets the signal, and the leader is
    // gone with an ordinary exit code before kr looks. The other one goes on for 3 s.
    let script = format!(
        "(trap '' TERM; for i in $(seq 30); do sleep 0.1; done; touch '{}') & sleep 0.3; kill -TERM $PPID; exit 143",
        done.display()
    );
    // Another one runs meanwhile, which has to end too.
    let other = std::thread::spawn(|| {
        let command = Command::new("sh").args(["-c", "echo begun; exec sleep 30"]);
        RealRunner.run(&command)
    });
    let command = Command::new("sh").args(["-c", &script]);
    let err = RealRunner.run_logged(&command, &dir.path().join("t.log"));
    assert!(format!("{:#}", err.unwrap_err()).contains("signal 15"));
    assert!(done.exists(), "it was not waited for");
    let started = std::time::Instant::now();
    let err = format!("{:#}", other.join().unwrap().unwrap_err());
    assert!(err.contains("interrupted (signal 15)"), "{err}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}
