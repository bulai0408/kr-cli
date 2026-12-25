use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{Identity, OwnChild, RunningCommand, Sent, System};

/// One reading of a process tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sample {
    /// The tree's processes, sorted. To show and to compare.
    pub pids: Vec<u32>,
    /// Their CPU time added up, in nanoseconds. (Before ADR 0031 it was the system's
    /// own unit, Mach ticks on Apple silicon; a record from then and a sample now
    /// differ, which only counts as one progress.)
    pub cpu: u64,
    /// Their unique IDs, sorted: the kernel's 64-bit process IDs that are never
    /// reused while the system runs. The next sample uses them to find processes
    /// launchd adopted from the tree. Empty in records of kr before #104.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ids: Vec<u64>,
}

impl Sample {
    /// Whether this sample shows progress over `since`: other processes, or at least
    /// `min_cpu` more CPU time. A total that only creeps up is not progress.
    pub fn moved_from(&self, since: &Sample, min_cpu: Duration) -> bool {
        let min = u64::try_from(min_cpu.as_nanos()).unwrap_or(u64::MAX);
        self.pids != since.pids || self.cpu.saturating_sub(since.cpu) >= min.max(1)
    }

    fn knows(&self, unique: u64) -> bool {
        // Never launchd (1), from whom everything descends, whatever a record says.
        unique > 1 && self.ids.binary_search(&unique).is_ok()
    }
}

/// A process that belongs to a command, which stays true as long as it lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub(crate) pid: u32,
    pub(crate) unique: u64,
}

/// The right to send one signal to one process: its identity as read a moment ago. Should the
/// process be gone when the signal goes out, the system finds nobody. Used up by sending.
struct Target {
    pid: u32,
    version: i32,
}

impl Target {
    fn send(self, system: &dyn System, signal: i32) -> Sent {
        system.signal(self.pid, self.version, signal)
    }
}

impl Member {
    fn is(&self, identity: &Identity) -> bool {
        self.unique == identity.unique
    }

    fn target(&self, system: &dyn System) -> Option<Target> {
        let now = system.identity(self.pid).filter(|i| self.is(i))?;
        (self.pid > 1).then_some(Target {
            pid: self.pid,
            version: now.version,
        })
    }

    fn is_there(&self, system: &dyn System) -> bool {
        system.identity(self.pid).is_some_and(|i| self.is(&i))
    }

    /// Signals this process, or nobody if it is gone.
    fn signal(&self, system: &dyn System, signal: i32) -> Sent {
        // It is still the same process when it becomes another program in between, but the
        // system then asks for its new version.
        for _ in 0..5 {
            let Some(target) = self.target(system) else {
                return Sent::NotThere;
            };
            match target.send(system, signal) {
                Sent::NotThere => {}
                other => return other,
            }
        }
        Sent::NotThere
    }
}

/// The processes in group `pgid` with the unique IDs of who forked them. The group is listed
/// again after they were looked at: had an ID gone to a process elsewhere in between, it would
/// no longer be in the group.
pub(crate) fn listed(system: &dyn System, pgid: u32) -> Vec<(Member, u64)> {
    let look = |pid| {
        let i = system.identity(pid)?;
        let unique = i.unique;
        Some((Member { pid, unique }, i.parent))
    };
    let mut members: Vec<_> = system.group(pgid).into_iter().filter_map(look).collect();
    let now = system.group(pgid);
    members.retain(|(m, _)| now.contains(&m.pid));
    members
}

/// Who says which group is the command's.
#[derive(Debug, Clone, Copy)]
pub enum Owner<'a> {
    /// kr itself, which started it and has not reaped it.
    Child(&'a OwnChild),
    /// A record somebody else left.
    Record(&'a RunningCommand),
}

impl Owner<'_> {
    fn group(&self, system: &dyn System) -> Option<Vec<Member>> {
        match self {
            Owner::Child(child) => {
                let members = listed(system, child.id()).into_iter();
                Some(members.map(|(m, _)| m).collect())
            }
            Owner::Record(command) => command.group(system),
        }
    }
}

/// A command's processes: its group, all that descend from it, and those of `last` that
/// launchd adopted, with their descendants.
#[derive(Debug)]
pub struct Tree {
    pub sample: Sample,
    members: Vec<Member>,
}

/// Reads the tree of a command, `last` as last sampled. `None` if it has no processes left, or
/// if its group is gone or may be another's: then nothing here starts from the group's ID.
///
/// A process that left the group, and the parent chain too when its parent exited
/// (`swift test` workers, daemons that call `setsid`), is still found through
/// launchd: it belongs to the tree when it, or the parent it was forked from, was
/// in the last sample. Not found: a process whose parent forked it and exited between two
/// samples, a second apart, since kr never saw that parent; and one that became another
/// program (exec) after its parent was gone, before a sample.
pub fn tree(system: &dyn System, owner: Owner<'_>, last: Option<&Sample>) -> Option<Tree> {
    let mut members = owner.group(system)?;
    if let Some(last) = last.filter(|l| !l.ids.is_empty()) {
        for pid in system.children(1) {
            if let Some(i) = system.identity(pid)
                && (last.knows(i.unique) || last.knows(i.parent))
            {
                let unique = i.unique;
                add(&mut members, Member { pid, unique });
            }
        }
    }
    let mut at = 0;
    while let Some(parent) = members.get(at).cloned() {
        for pid in system.children(parent.pid) {
            // By who forked it, not by whose ID that is now.
            if let Some(i) = system.identity(pid)
                && i.parent == parent.unique
            {
                let unique = i.unique;
                add(&mut members, Member { pid, unique });
            }
        }
        at += 1;
    }
    if members.is_empty() {
        return None;
    }
    let cpu = members.iter().filter_map(|m| system.cpu(m.pid)).sum();
    let mut pids: Vec<u32> = members.iter().map(|m| m.pid).collect();
    let mut ids: Vec<u64> = members.iter().map(|m| m.unique).collect();
    pids.sort_unstable();
    ids.sort_unstable();
    Some(Tree {
        sample: Sample { pids, cpu, ids },
        members,
    })
}

fn add(members: &mut Vec<Member>, new: Member) {
    if !members.contains(&new) {
        members.push(new);
    }
}

/// The end of a command that went over a limit: SIGTERM to its tree at first, SIGKILL
/// later to what is left. Whoever has it decides when, and never has to wait in here.
#[derive(Debug)]
pub struct Ending {
    last: Sample,
    /// All processes of the command seen so far.
    members: Vec<Member>,
}

impl Ending {
    /// Sends SIGTERM.
    pub fn begin(system: &dyn System, owner: Owner<'_>, tree: Tree) -> Self {
        let ending = Self {
            last: tree.sample,
            members: tree.members,
        };
        ending.signal(system, owner, libc::SIGTERM);
        ending
    }

    /// True if a process of the command is left. Notes those that came since, as long as the
    /// group is the command's; after that only those seen before count.
    pub fn look(&mut self, system: &dyn System, owner: Owner<'_>) -> bool {
        if let Some(tree) = tree(system, owner, Some(&self.last)) {
            for member in tree.members {
                add(&mut self.members, member);
            }
            self.last = tree.sample;
        }
        self.members.iter().any(|m| m.is_there(system))
    }

    /// Sends SIGKILL to what is left.
    pub fn kill(&mut self, system: &dyn System, owner: Owner<'_>) {
        self.look(system, owner);
        self.signal(system, owner, libc::SIGKILL);
    }

    fn signal(&self, system: &dyn System, owner: Owner<'_>, signal: i32) {
        let mut rest: Vec<&Member> = self.members.iter().collect();
        if let Owner::Child(child) = owner {
            // All at once, so nobody forks away; then those that left the group. A second
            // SIGKILL does no harm, and one may have left just now.
            let group = system.group(child.id());
            child.signal_group(signal);
            rest.retain(|m| signal == libc::SIGKILL || !group.contains(&m.pid));
        }
        for member in rest {
            member.signal(system, signal);
        }
    }
}

#[cfg(test)]
mod tests {
    use libc::{SIGKILL, SIGTERM};

    use super::*;
    use crate::fake::Kernel;

    fn begin(kernel: &Kernel, command: &RunningCommand) -> Ending {
        let owner = Owner::Record(command);
        let tree = tree(kernel, owner, None).unwrap();
        Ending::begin(kernel, owner, tree)
    }

    /// What a stranger who got the command's ID has: a group with a process in it, and one
    /// outside.
    fn stranger(kernel: &Kernel, pid: u32) -> Vec<u64> {
        let leader = kernel.command(pid);
        let member = kernel.fork(leader, pid + 50);
        let outside = kernel.fork(leader, pid + 51);
        kernel.move_to_group(outside, pid + 51);
        vec![leader, member, outside]
    }

    #[test]
    fn a_group_that_got_the_id_while_kr_waited_is_sent_nothing() {
        for its_leader_is_gone in [false, true] {
            let kernel = Kernel::new();
            let leader = kernel.command(500);
            let command = RunningCommand::on(&kernel, 500);
            // It left the group and does not mind SIGTERM.
            let stubborn = kernel.fork(leader, 501);
            kernel.move_to_group(stubborn, 501);
            kernel.ignore_term(stubborn);
            let mut ending = begin(&kernel, &command);
            assert_eq!(kernel.sent(), [(leader, SIGTERM), (stubborn, SIGTERM)]);
            assert!(!kernel.is_there(leader));

            // Meanwhile the IDs go around.
            kernel.others_fork(60_000);
            let mut strangers = stranger(&kernel, 500);
            if its_leader_is_gone {
                kernel.exit(strangers.remove(0));
            }
            assert!(ending.look(&kernel, Owner::Record(&command)));
            ending.kill(&kernel, Owner::Record(&command));
            assert_eq!(kernel.sent()[2..], [(stubborn, SIGKILL)]);
            assert!(strangers.iter().all(|s| kernel.is_there(*s)));
            assert!(!ending.look(&kernel, Owner::Record(&command)));
        }
    }

    #[test]
    fn a_process_that_got_the_id_of_one_kr_knew_is_sent_nothing() {
        // While kr waited, and in the moment between kr's look and its signal.
        for at_the_last_moment in [false, true] {
            let kernel = Kernel::new();
            let leader = kernel.command(500);
            let command = RunningCommand::on(&kernel, 500);
            let stubborn = kernel.fork(leader, 501);
            kernel.move_to_group(stubborn, 501);
            kernel.ignore_term(stubborn);
            let mut ending = begin(&kernel, &command);
            let change = move |kernel: &Kernel| {
                kernel.exit(stubborn);
                stranger(kernel, 501);
            };
            if at_the_last_moment {
                kernel.before_next_signal(change);
            } else {
                change(&kernel);
            }
            ending.kill(&kernel, Owner::Record(&command));
            assert_eq!(kernel.sent(), [(leader, SIGTERM), (stubborn, SIGTERM)]);
        }
    }

    #[test]
    fn the_id_of_the_leader_changing_hands_before_sigterm_harms_nobody() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let command = RunningCommand::on(&kernel, 500);
        kernel.before_next_signal(move |kernel| {
            kernel.exit(leader);
            kernel.others_fork(60_000);
            stranger(kernel, 500);
        });
        let mut ending = begin(&kernel, &command);
        ending.kill(&kernel, Owner::Record(&command));
        assert_eq!(kernel.sent(), []);
    }

    #[test]
    fn whoever_gets_an_id_while_kr_reads_the_tree_is_not_in_it() {
        // Just after the group was listed, and just before the children are.
        for later in [false, true] {
            let kernel = Kernel::new();
            let leader = kernel.command(500);
            let command = RunningCommand::on(&kernel, 500);
            let member = kernel.fork(leader, 501);
            let change = move |kernel: &Kernel| {
                kernel.exit(member);
                stranger(kernel, 501);
            };
            if later {
                kernel.before_next_children(change);
            } else {
                kernel.after_next_list(change);
            }
            let owner = Owner::Record(&command);
            let tree = tree(&kernel, owner, None).unwrap();
            Ending::begin(&kernel, owner, tree);
            assert_eq!(kernel.sent(), [(leader, SIGTERM)], "{later}");
        }
    }

    #[test]
    fn a_process_that_becomes_another_program_meanwhile_still_gets_its_signal() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let command = RunningCommand::on(&kernel, 500);
        kernel.before_next_signal(move |kernel| kernel.exec(leader));
        begin(&kernel, &command);
        assert_eq!(kernel.sent(), [(leader, SIGTERM)]);
    }

    #[test]
    fn what_the_command_starts_while_kr_waits_is_ended_too() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let command = RunningCommand::on(&kernel, 500);
        kernel.ignore_term(leader);
        let mut ending = begin(&kernel, &command);
        let late = kernel.fork(leader, 502);
        let outside = kernel.fork(leader, 503);
        kernel.move_to_group(outside, 503);
        ending.kill(&kernel, Owner::Record(&command));
        assert!([leader, late, outside].iter().all(|p| !kernel.is_there(*p)));
    }

    #[test]
    fn a_process_launchd_adopted_is_found_by_the_last_sample() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let command = RunningCommand::on(&kernel, 500);
        let owner = Owner::Record(&command);
        let between = kernel.fork(leader, 501);
        let first = tree(&kernel, owner, None).unwrap().sample;
        let daemon = kernel.fork(between, 502);
        kernel.move_to_group(daemon, 502);
        kernel.exit(between);
        let unrelated = kernel.command(600);
        let now = tree(&kernel, owner, Some(&first)).unwrap().sample;
        assert_eq!(now.pids, [500, 502]);
        assert_eq!(now.ids, [leader, daemon]);
        // Not even a record that names launchd makes all its children the command's.
        let ids = vec![1, leader];
        let bad = Sample { ids, ..first };
        let found = tree(&kernel, owner, Some(&bad)).unwrap().sample;
        assert!(!found.ids.contains(&unrelated) && !found.ids.contains(&1));
    }
}
