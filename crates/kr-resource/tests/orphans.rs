//! Taking a slot back from a command whose kr is gone, with a stand-in for the system's
//! processes: nothing here can signal a real one.

use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use kr_process::RunningCommand;
use kr_process::fake::Kernel;
use kr_resource::hold::Limits;
use kr_resource::{Holder, Orphans, Pool, Resource};
use libc::{SIGKILL, SIGTERM};

const GRACE: Duration = Duration::from_secs(5);

fn at(seconds: f64) -> Timestamp {
    Timestamp::from_second(1_800_000_000).unwrap() + SignedDuration::from_secs_f64(seconds)
}

struct Left {
    dir: tempfile::TempDir,
    pool: Pool,
    kernel: Kernel,
    /// Unique ID.
    leader: u64,
}

/// Group 500 leads a command that is over its limit, and its kr is gone.
fn left() -> Left {
    let dir = tempfile::tempdir().unwrap();
    let kernel = Kernel::new();
    let leader = kernel.command(500);
    let holder = Holder {
        project: None,
        task: "left".into(),
        pid: 999_999,
        command: Some(RunningCommand::on(&kernel, 500)),
        started: at(-100.0),
        worktree: None,
        limits: Some(Limits {
            stall_after_secs: None,
            max_hold_secs: Some(60),
        }),
        progress: None,
        taking_back: None,
        wants: None,
    };
    std::fs::create_dir_all(dir.path().join("sim")).unwrap();
    let left = Left {
        pool: Pool::new(dir.path()),
        dir,
        kernel,
        leader,
    };
    std::fs::write(left.file(), serde_json::to_vec(&holder).unwrap()).unwrap();
    left
}

impl Left {
    fn file(&self) -> std::path::PathBuf {
        self.dir.path().join("sim/slot-1.lock")
    }

    fn orphans(&self) -> Orphans<'_> {
        Orphans::new(&self.pool, Resource::Sim, &self.kernel, GRACE)
    }

    fn record(&self) -> Option<Holder> {
        self.pool.holder(Resource::Sim, 1)
    }

    /// As `kr queue` sees it while somebody ends the command.
    fn is_shown_as_orphan(&self) -> bool {
        let holders = self.pool.status(Resource::Sim, 1).unwrap().holders;
        holders.iter().any(|h| h.orphan)
    }
}

#[test]
fn a_command_that_minds_sigterm_gives_the_slot_back_at_the_next_look() {
    let left = left();
    let mut orphans = left.orphans();
    orphans.check(at(0.0)).unwrap();
    let (reclaimed, unended) = orphans.step(at(0.1)).unwrap();
    assert_eq!((reclaimed.len(), unended.len()), (1, 0));
    assert_eq!(reclaimed[0].holder.task, "left");
    assert_eq!(left.kernel.sent(), [(left.leader, SIGTERM)]);
    assert!(left.record().is_none());
}

#[test]
fn a_group_that_gets_the_id_during_the_grace_is_sent_nothing() {
    let left = left();
    let stubborn = left.kernel.fork(left.leader, 501);
    left.kernel.move_to_group(stubborn, 501);
    left.kernel.ignore_term(stubborn);
    let mut orphans = left.orphans();
    orphans.check(at(0.0)).unwrap();
    assert!(!left.kernel.is_there(left.leader));
    left.kernel.others_fork(60_000);
    let stranger = left.kernel.command(500);
    let its_child = left.kernel.fork(stranger, 502);
    // The command is gone, and what is left of it gets no more time.
    assert_eq!(orphans.step(at(1.0)).unwrap().0.len(), 1);
    let expected = [
        (left.leader, SIGTERM),
        (stubborn, SIGTERM),
        (stubborn, SIGKILL),
    ];
    assert_eq!(left.kernel.sent(), expected);
    assert!(left.kernel.is_there(stranger) && left.kernel.is_there(its_child));
}

#[test]
fn a_command_kr_may_not_end_keeps_its_slot_and_is_tried_again_only_after_a_while() {
    let left = left();
    left.kernel.give_to_another_user(left.leader);
    let mut orphans = left.orphans();
    orphans.check(at(0.0)).unwrap();
    // The lock is held meanwhile, but not by whoever has the slot.
    assert!(left.is_shown_as_orphan());
    let mut ended = Vec::new();
    for tenth in 1..80 {
        let (reclaimed, unended) = orphans.step(at(f64::from(tenth) / 10.0)).unwrap();
        assert!(reclaimed.is_empty(), "it was not taken back");
        ended.extend(unended);
    }
    assert_eq!(ended.len(), 1, "said once");
    assert!(left.kernel.is_there(left.leader));
    assert!(left.record().unwrap().taking_back.unwrap().failed);

    // Nobody touches it for now, neither this waiter nor another.
    for seconds in [10.0, 300.0, 600.0] {
        for mut orphans in [left.orphans(), left.orphans()] {
            orphans.check(at(seconds)).unwrap();
            assert!(left.record().unwrap().taking_back.unwrap().failed);
        }
    }
    let mut orphans = left.orphans();
    orphans.check(at(620.0)).unwrap();
    assert!(!left.record().unwrap().taking_back.unwrap().failed);
}

#[test]
fn a_waiter_that_goes_leaves_the_rest_to_the_next() {
    let left = left();
    left.kernel.ignore_term(left.leader);
    let mut first = left.orphans();
    first.check(at(0.0)).unwrap();
    // While one ends it, others keep off.
    let mut second = left.orphans();
    second.check(at(1.0)).unwrap();
    assert_eq!(left.kernel.sent().len(), 1);
    drop(first);
    second.check(at(2.0)).unwrap();
    second.step(at(7.0)).unwrap();
    assert_eq!(second.step(at(7.5)).unwrap().0.len(), 1);
    let signals: Vec<i32> = left.kernel.sent().iter().map(|s| s.1).collect();
    assert_eq!(signals, [SIGTERM, SIGTERM, SIGKILL]);
}

#[test]
fn a_record_of_a_command_that_is_gone_is_cleared() {
    // kr 0.1.9 looks at the group alone, and would wait for whoever has its ID.
    let left = left();
    left.kernel.exit(left.leader);
    let stranger = left.kernel.command(500);
    let mut orphans = left.orphans();
    orphans.check(at(0.0)).unwrap();
    assert_eq!(std::fs::read(left.file()).unwrap(), b"");
    assert!(orphans.step(at(9.0)).unwrap().0.is_empty());
    assert!(left.kernel.is_there(stranger) && left.kernel.sent().is_empty());
}
