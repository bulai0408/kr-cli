use std::collections::BTreeSet;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{Identity, Machine, Sent, System};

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
}

/// A process that belongs to a command, which stays true as long as it lives.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Member {
    pid: u32,
    unique: u64,
}

impl Member {
    /// Its identity now, unless it is gone and somebody else has the ID.
    fn now(&self, system: &dyn System) -> Option<Identity> {
        let now = system.identity(self.pid)?;
        (now.unique == self.unique).then_some(now)
    }

    /// Signals this process, or nobody if it is gone.
    fn signal(&self, system: &dyn System, signal: i32) {
        // It is still the same process when it becomes another program between the look and the
        // signal, but the system then asks for its new version.
        for _ in 0..5 {
            let Some(now) = self.now(system).filter(|_| self.pid > 1) else {
                return;
            };
            if system.signal(self.pid, now.version, signal) != Sent::NotThere {
                return;
            }
        }
    }
}

/// The processes in group `pgid`. The group is listed again after they were looked at: had an ID
/// gone to a process elsewhere in between, it would no longer be in the group.
fn listed(system: &dyn System, pgid: u32) -> Vec<Member> {
    let look = |pid| {
        let unique = system.identity(pid)?.unique;
        Some(Member { pid, unique })
    };
    let mut members: Vec<_> = system.group(pgid).into_iter().filter_map(look).collect();
    let now = system.group(pgid);
    members.retain(|m| now.contains(&m.pid));
    members
}

/// Reads the processes of the command whose group is `pgid`: the group, all that descend from
/// it, and those of `last` that launchd adopted, with their descendants. `None` if there are
/// none. Nobody signals by this, so whoever only looks may use it on any group.
///
/// A process that left the group, and the parent chain too when its parent exited
/// (`swift test` workers, daemons that call `setsid`), is still found through
/// launchd: it belongs to the tree when it, or the parent it was forked from, was
/// in the last sample. Not found: a process whose parent forked it and exited between two
/// samples, a second apart, since kr never saw that parent; and one that became another
/// program (exec) after its parent was gone, before a sample.
pub fn sample(pgid: u32, last: Option<&Sample>) -> Option<Sample> {
    let known = last.map(|l| l.ids.iter().copied().collect());
    tree(&Machine, pgid, &known.unwrap_or_default()).map(|(sample, _)| sample)
}

/// `known` are unique IDs of processes seen before.
fn tree(system: &dyn System, pgid: u32, known: &BTreeSet<u64>) -> Option<(Sample, Vec<Member>)> {
    let mut members = listed(system, pgid);
    if !known.is_empty() {
        // Never launchd (1), from whom everything descends, whatever a record says.
        let knows = |unique: u64| unique > 1 && known.contains(&unique);
        for pid in system.children(1) {
            if let Some(i) = system.identity(pid)
                && (knows(i.unique) || knows(i.parent))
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
    Some((Sample { pids, cpu, ids }, members))
}

fn add(members: &mut Vec<Member>, new: Member) {
    if !members.contains(&new) {
        members.push(new);
    }
}

/// The processes of a command this process started. Only [`crate::OwnChild`] has one, as only
/// it knows that the group is still the command's.
pub(crate) struct Family {
    group: u32,
    /// All processes of the command seen so far, not just those of the last look: while a
    /// process exits, the system says nothing about it, and its children are not launchd's yet,
    /// so a look at that moment misses them.
    members: Vec<Member>,
}

impl Family {
    /// Of a child that leads group `leader` and is not reaped.
    pub fn of(system: &dyn System, leader: u32) -> Self {
        // So that what it starts is found even if it exits before the first look.
        let member = |i: Identity| Member {
            pid: leader,
            unique: i.unique,
        };
        Self {
            group: leader,
            members: system.identity(leader).map(member).into_iter().collect(),
        }
    }

    /// Notes those that came since the last look.
    pub fn look(&mut self, system: &dyn System) -> Option<Sample> {
        let known = self.members.iter().map(|m| m.unique).collect();
        let (sample, members) = tree(system, self.group, &known)?;
        for member in members {
            add(&mut self.members, member);
        }
        Some(sample)
    }

    /// Those seen so far that are still there, to show.
    pub fn left(&self, system: &dyn System) -> Vec<u32> {
        let left = self.members.iter().filter(|m| m.now(system).is_some());
        left.map(|m| m.pid).collect()
    }

    /// Signals those seen so far. `to_group` signals the whole group at once, so nobody in it
    /// forks away, and tells whether it could.
    pub fn signal(&self, system: &dyn System, signal: i32, to_group: &dyn Fn() -> bool) {
        let group = system.group(self.group);
        let done = to_group();
        for member in &self.members {
            // A second SIGKILL does no harm, and one may have left the group just now.
            let has_it = done && group.contains(&member.pid);
            if signal == libc::SIGKILL || !has_it {
                member.signal(system, signal);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use libc::{SIGKILL, SIGTERM};

    use super::*;
    use crate::fake::Kernel;

    /// What `OwnChild` does with the signal. Its leader is never reaped here, so the group
    /// stays the command's.
    fn send(kernel: &Kernel, family: &mut Family, signal: i32) {
        family.look(kernel);
        let group = family.group;
        family.signal(kernel, signal, &|| kernel.signal_group(group, signal));
    }

    /// A process with a child, neither of them the command's.
    fn stranger(kernel: &Kernel, pid: u32) -> Vec<u64> {
        let leader = kernel.command(pid);
        vec![leader, kernel.fork(leader, pid + 50)]
    }

    /// A command that leads group 500, and its child 501, which left the group and does not
    /// mind SIGTERM.
    fn with_a_stubborn_child(kernel: &Kernel) -> (u64, u64, Family) {
        let leader = kernel.command(500);
        let family = Family::of(kernel, 500);
        let stubborn = kernel.fork(leader, 501);
        kernel.move_to_group(stubborn, 501);
        kernel.ignore_term(stubborn);
        (leader, stubborn, family)
    }

    #[test]
    fn a_process_that_got_the_id_of_one_kr_knew_is_sent_nothing() {
        // While kr waited, and in the moment between kr's look and its signal.
        for at_the_last_moment in [false, true] {
            let kernel = Kernel::new();
            let (leader, stubborn, mut family) = with_a_stubborn_child(&kernel);
            send(&kernel, &mut family, SIGTERM);
            assert_eq!(kernel.sent(), [(leader, SIGTERM), (stubborn, SIGTERM)]);
            let change = move |kernel: &Kernel| {
                kernel.exit(stubborn);
                kernel.others_fork(60_000);
                stranger(kernel, 501);
            };
            if at_the_last_moment {
                kernel.before_next_signal(change);
            } else {
                change(&kernel);
            }
            send(&kernel, &mut family, SIGKILL);
            assert_eq!(kernel.sent().len(), 2, "{at_the_last_moment}");
            assert_eq!(family.left(&kernel), []);
        }
    }

    #[test]
    fn whoever_gets_an_id_while_kr_reads_the_tree_is_not_in_it() {
        // Just after the group was listed, and just before the children are.
        for later in [false, true] {
            let kernel = Kernel::new();
            let leader = kernel.command(500);
            let mut family = Family::of(&kernel, 500);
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
            send(&kernel, &mut family, SIGTERM);
            assert_eq!(kernel.sent(), [(leader, SIGTERM)], "{later}");
        }
    }

    #[test]
    fn a_process_that_becomes_another_program_meanwhile_still_gets_its_signal() {
        let kernel = Kernel::new();
        let (leader, stubborn, mut family) = with_a_stubborn_child(&kernel);
        kernel.before_next_signal(move |kernel| kernel.exec(stubborn));
        send(&kernel, &mut family, SIGTERM);
        assert_eq!(kernel.sent(), [(leader, SIGTERM), (stubborn, SIGTERM)]);
    }

    #[test]
    fn what_the_command_starts_while_kr_waits_is_ended_too() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let mut family = Family::of(&kernel, 500);
        kernel.ignore_term(leader);
        send(&kernel, &mut family, SIGTERM);
        let late = kernel.fork(leader, 502);
        let outside = kernel.fork(leader, 503);
        kernel.move_to_group(outside, 503);
        assert_eq!(family.left(&kernel), [500]);
        send(&kernel, &mut family, SIGKILL);
        assert!([leader, late, outside].iter().all(|p| !kernel.is_there(*p)));
        assert_eq!(family.left(&kernel), []);
    }

    #[test]
    fn a_process_launchd_adopted_is_found_by_the_last_sample() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let mut family = Family::of(&kernel, 500);
        let between = kernel.fork(leader, 501);
        family.look(&kernel).unwrap();
        let daemon = kernel.fork(between, 502);
        kernel.move_to_group(daemon, 502);
        kernel.exit(between);
        let unrelated = kernel.command(600);
        let now = family.look(&kernel).unwrap();
        assert_eq!(now.pids, [500, 502]);
        assert_eq!(now.ids, [leader, daemon]);
        // Not even a record that names launchd makes all its children the command's.
        let bad = BTreeSet::from([1, leader]);
        let (found, _) = tree(&kernel, 500, &bad).unwrap();
        assert!(!found.ids.contains(&unrelated) && !found.ids.contains(&1));
    }

    #[test]
    fn a_look_while_the_parent_exits_does_not_lose_its_child() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let mut family = Family::of(&kernel, 500);
        let between = kernel.fork(leader, 501);
        let daemon = kernel.fork(between, 502);
        kernel.move_to_group(daemon, 502);
        assert_eq!(family.look(&kernel).unwrap().pids, [500, 501, 502]);
        kernel.begin_exit(between);
        assert_eq!(family.look(&kernel).unwrap().pids, [500]);
        assert_eq!(family.left(&kernel), [500, 502], "kr still waits for it");
        kernel.exit(between);
        assert_eq!(family.look(&kernel).unwrap().pids, [500, 502]);
    }

    #[test]
    fn a_child_of_a_leader_that_was_gone_before_the_first_look_is_found() {
        let kernel = Kernel::new();
        let leader = kernel.command(500);
        let mut family = Family::of(&kernel, 500);
        let daemon = kernel.fork(leader, 501);
        kernel.move_to_group(daemon, 501);
        kernel.exit(leader);
        send(&kernel, &mut family, SIGTERM);
        assert_eq!(kernel.sent(), [(daemon, SIGTERM)]);
    }
}
