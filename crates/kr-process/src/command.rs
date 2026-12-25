use serde::{Deserialize, Serialize};

use crate::tree::{Member, listed};
use crate::{Machine, System};

/// A process ID is not given out again before this many forks. XNU hands them out in turn
/// from 100 to 99,998 and skips only those that a process, a group or a session has, and
/// numbers the forks one by one (`forkproc` in `bsd/kern/kern_fork.c`). With 16,000
/// processes (`kern.maxproc`) of three IDs each, 51,899 are left.
const FORKS_BEFORE_REUSE: u64 = 50_000;

/// A command kr started, as it is recorded in the lock file of a slot or a device, and what
/// tells it from any other, now or later. [`Self::runs`] is the only answer to "is it still
/// there": what counts as held by it can be taken back, and nothing else is sent a signal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningCommand {
    /// It leads its own process group, so this is also the group's ID.
    #[serde(rename = "child_pid")]
    pid: u32,
    /// When its leader started ([`crate::start_time`]).
    #[serde(rename = "child_started", default)]
    started: Option<u64>,
    /// The unique ID of its leader. Missing in records of kr 0.1.9 and older, as is the next.
    #[serde(rename = "child_id", default, skip_serializing_if = "Option::is_none")]
    id: Option<u64>,
    /// Since which start of the system `id` counts.
    #[serde(
        rename = "child_boot",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    boot: Option<String>,
}

impl RunningCommand {
    /// The names of its fields in a record.
    pub const FIELDS: [&str; 4] = ["child_pid", "child_started", "child_id", "child_boot"];

    /// The one led by process `pid`, which runs now.
    pub fn of(pid: u32) -> Self {
        Self::on(&Machine, pid)
    }

    pub fn on(system: &dyn System, pid: u32) -> Self {
        Self {
            pid,
            started: system.start_time(pid),
            id: system.identity(pid).map(|i| i.unique),
            boot: system.boot(),
        }
    }

    /// The ID of its leader and its group, to show. By the time somebody uses it, it may be
    /// another's: never signal it.
    pub fn shown_pid(&self) -> u32 {
        self.pid
    }

    /// What a person can type to end it. Also right once its leader is gone.
    pub fn how_to_end(&self) -> String {
        format!("kill -- -{}", self.pid)
    }

    /// True if the command still has processes in its group, as far as that can be proven.
    pub fn runs(&self) -> bool {
        self.runs_on(&Machine)
    }

    pub fn runs_on(&self, system: &dyn System) -> bool {
        self.group(system).is_some()
    }

    /// The processes of its group, or `None` if the group is gone or may be another's.
    ///
    /// A group's ID is given to no process while the group lives. So if its leader's ID now
    /// belongs to another process, the group is gone; and if one process of the group is
    /// the command's, all are.
    pub(crate) fn group(&self, system: &dyn System) -> Option<Vec<Member>> {
        // Everything descends from launchd: whoever ends its tree ends all the user has open.
        if self.pid <= 1 {
            return None;
        }
        // Again if one ended while kr looked: what it started may have been missed.
        (0..3).find_map(|_| {
            let members = listed(system, self.pid);
            // After the list: a leader that is there now was there when the list was made.
            let ours = match system.start_time(self.pid) {
                Some(now) => {
                    self.started == Some(now) && members.iter().any(|(m, _)| m.pid == self.pid)
                }
                None => {
                    self.boot.is_some()
                        && self.boot == system.boot()
                        && members
                            .iter()
                            .any(|(m, parent)| self.started_before_reuse(m.unique, *parent))
                }
            };
            ours.then(|| members.into_iter().map(|(m, _)| m).collect())
        })
    }

    /// True if a process of the group with these unique IDs, its own and that of the process
    /// that forked it, was there before another group could get the ID: the leader forked
    /// it, or it came so soon after the leader.
    fn started_before_reuse(&self, id: u64, parent: u64) -> bool {
        self.id.is_some_and(|leader| {
            parent == leader || (leader..leader + FORKS_BEFORE_REUSE).contains(&id)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake::Kernel;

    #[test]
    fn a_process_is_the_commands_if_its_leader_forked_it_or_it_came_before_the_id_could_return() {
        let command = RunningCommand {
            pid: 500,
            started: Some(1),
            id: Some(1_000_000),
            boot: None,
        };
        for (id, parent, is) in [
            (1_000_001, 1_000_000, true),
            (1_049_999, 7, true),
            (1_050_000, 7, false),
            (9_000_000, 1_000_000, true),
            (999_999, 7, false),
        ] {
            assert_eq!(
                command.started_before_reuse(id, parent),
                is,
                "{id} {parent}"
            );
        }
        let old = RunningCommand {
            id: None,
            ..command
        };
        assert!(!old.started_before_reuse(1_000_001, 1_000_000));
    }

    #[test]
    fn a_leader_that_left_its_group_is_not_the_command_kr_can_end() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let command = RunningCommand::on(&kernel, 500);
        assert!(command.runs_on(&kernel));
        kernel.move_to_group(leader, 700);
        assert!(!command.runs_on(&kernel));
    }

    #[test]
    fn a_member_that_ends_while_kr_looks_does_not_hide_what_it_started() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let command = RunningCommand::on(&kernel, 500);
        let first = kernel.fork(leader, 501);
        kernel.exit(leader);
        // It hands over to another just after kr listed the group.
        kernel.after_next_list(move |kernel| {
            kernel.fork(first, 502);
            kernel.exit(first);
        });
        assert!(command.runs_on(&kernel));
    }

    /// Asks only: nothing here could send a signal.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_record_whose_id_a_process_of_another_user_has_now_does_not_run() {
        let others = Machine.children(1);
        // SAFETY: getuid has no preconditions.
        let me = unsafe { libc::getuid() };
        let theirs = |pid: &u32| crate::sys::user(*pid).is_some_and(|user| user != me);
        let pid = others.into_iter().find(theirs).expect("a daemon");
        assert!(crate::start_time(pid).is_some() && crate::unique_id(pid).is_some());
        for (started, id) in [(Some(1), None), (Some(1), Some(7)), (None, None)] {
            let command = RunningCommand {
                pid,
                started,
                id,
                boot: crate::boot(),
            };
            assert!(!command.runs(), "{command:?}");
        }
    }
}
