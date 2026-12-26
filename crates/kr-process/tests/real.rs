//! With real processes, all of them started here.
#![cfg(target_os = "macos")]

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use kr_process::{Lock, Look, Machine, OneStays, OwnChild, Seen, System, carriers, look};

const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(300);

/// Every command here ends by itself after a while, should kr fail to end it.
fn sh(script: &str) -> Command {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    command
}

fn start(command: &mut Command, grace: Duration) -> OwnChild {
    OwnChild::spawn(&Machine, command, &[], grace).unwrap()
}

fn sleep() -> OwnChild {
    start(Command::new("sleep").arg("30"), LONG)
}

fn soon(what: &str, mut is: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !is() {
        assert!(begun.elapsed() < Duration::from_secs(10), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn is_there(id: u64, pid: u32) -> bool {
    Machine.identity(pid).is_some_and(|i| i.unique == id)
}

struct Temp(PathBuf);

impl Temp {
    fn new(name: &str) -> Self {
        let name = format!("kr-process-{}-{name}", std::process::id());
        Self(std::env::temp_dir().join(name))
    }

    /// The process ID the command wrote here.
    fn pid(&self) -> u32 {
        let read = || std::fs::read_to_string(&self.0).unwrap_or_default();
        soon("the command writes an ID", || read().ends_with('\n'));
        read().trim().parse().unwrap()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A lock, and whether it is free.
fn locked(name: &str) -> (Lock, impl Fn() -> bool + use<>) {
    let path = Temp::new(&format!("{name}.lock"));
    let kr = Temp(path.0.with_extension("kr"));
    let lock = Lock::try_take(&path.0).unwrap().unwrap();
    let is_free = move || {
        let _keep = &kr;
        look(&path.0).unwrap() == Seen::Free
    };
    (lock, is_free)
}

#[test]
fn the_system_signals_only_the_version_it_is_asked_for() {
    let mut child = sleep();
    let now = Machine.identity(child.id()).unwrap();
    let send = |version| Machine.signal(child.id(), version, libc::SIGTERM);
    assert!(!send(now.version.wrapping_add(1)));
    assert!(!send(now.version.wrapping_sub(1)));
    std::thread::sleep(Duration::from_millis(100));
    assert!(!child.has_exited().unwrap());
    assert!(send(now.version));
    soon("it ends", || child.has_exited().unwrap());
    // Neither does a process nobody has reaped yet count.
    assert_eq!(Machine.identity(child.id()), None);
    assert!(!child.end().unwrap().status.unwrap().success());
}

#[test]
fn becoming_another_program_changes_the_version_and_not_the_unique_id() {
    let go = Temp::new("exec");
    let script = r#"for i in $(seq 500); do
            [ -e "$0" ] && exec sleep 30; sleep 0.02; done"#;
    let mut child = start(sh(script).arg(&go.0), LONG);
    let before = Machine.identity(child.id()).unwrap();
    std::fs::write(&go.0, "").unwrap();
    let now = || Machine.identity(child.id()).unwrap();
    soon("exec", || now().version != before.version);
    assert_eq!(now().unique, before.unique);
    let old = Machine.signal(child.id(), before.version, libc::SIGKILL);
    assert!(!old);
    child.end().unwrap();
}

#[test]
fn a_command_that_exits_by_itself_is_over_and_what_it_left_goes_on() {
    let pid = Temp::new("background");
    let (lock, is_free) = locked("background-lock");
    let mut command = sh(r#"sleep 5 & echo $! > "$0"; exit 3"#);
    let locks = [lock];
    let mut child = OwnChild::spawn(&Machine, command.arg(&pid.0), &locks, LONG).unwrap();
    let [lock] = locks;
    let background = pid.pid();
    let id = Machine.identity(background).unwrap().unique;
    assert!(lock.check().is_err());
    soon("it ends", || child.has_exited().unwrap());
    assert!(child.has_exited().unwrap(), "asking does not reap it");
    assert!(lock.check().is_err());
    assert_eq!(child.look().unwrap(), Look::Exited);
    assert!(lock.check().is_err(), "nobody said that it may");
    child.leave().unwrap();
    let Look::Over(ended) = child.look().unwrap() else {
        panic!("it was left");
    };
    assert_eq!(ended.status.unwrap().code(), Some(3));
    assert!(ended.left.is_empty());
    lock.release(|| {}).unwrap();
    assert!(is_free());
    // Too late to stop it, and dropping it does nothing either.
    child.stop(libc::SIGTERM).unwrap();
    drop(child);
    assert!(is_there(id, background));
}

#[test]
fn what_a_leader_left_is_ended_if_there_was_a_reason_to_stop() {
    let pid = Temp::new("reason");
    let mut child = start(
        sh(r#"sleep 30 & echo $! > "$0"; exit 143"#).arg(&pid.0),
        LONG,
    );
    let member = pid.pid();
    soon("it exits", || child.look().unwrap() == Look::Exited);
    assert!(child.stop(libc::SIGTERM).unwrap());
    let ended = child.end().unwrap();
    assert_eq!(ended.status.unwrap().code(), Some(143));
    assert_eq!(Machine.identity(member), None);

    // Or nothing is left to stop.
    let mut child = start(&mut sh("exit 0"), LONG);
    soon("it exits", || child.look().unwrap() == Look::Exited);
    assert!(!child.stop(libc::SIGTERM).unwrap());
    assert!(matches!(child.look().unwrap(), Look::Over(_)));
}

#[test]
fn a_stopped_command_is_over_only_when_its_whole_group_is_gone() {
    let pid = Temp::new("member");
    let (lock, is_free) = locked("member-lock");
    // The leader goes at once, the other one does not mind SIGTERM.
    let script = r#"(trap '' TERM; echo ready > "$0.ready"; sleep 30) & echo $! > "$0"; wait"#;
    let ready = Temp(PathBuf::from(format!("{}.ready", pid.0.display())));
    let locks = [lock];
    let mut child = OwnChild::spawn(&Machine, sh(script).arg(&pid.0), &locks, SHORT).unwrap();
    let [lock] = locks;
    let member = pid.pid();
    let id = Machine.identity(member).unwrap().unique;
    soon("it ignores SIGTERM", || ready.0.exists());
    child.stop(libc::SIGTERM).unwrap();
    soon("the leader goes", || child.has_exited().unwrap());
    assert_eq!(child.look().unwrap(), Look::Stopping);
    assert!(is_there(id, member));
    assert!(lock.release(|| {}).is_err() && !is_free());
    let ended = child.end().unwrap();
    assert!(ended.left.is_empty() && !is_there(id, member));
    lock.release(|| {}).unwrap();
}

#[test]
fn a_leader_killed_by_a_signal_takes_the_rest_with_it() {
    let pid = Temp::new("killed");
    let script = r#"sleep 30 & echo $! > "$0"; kill -9 $$"#;
    let mut child = start(sh(script).arg(&pid.0), LONG);
    let member = pid.pid();
    soon("all of it ends", || {
        matches!(child.look().unwrap(), Look::Over(_))
    });
    assert_eq!(Machine.identity(member), None);
}

#[test]
fn a_suspended_leader_is_still_there() {
    let mut child = start(&mut sh("kill -STOP $$; exit 5"), LONG);
    let is_suspended = || {
        // SAFETY: a zeroed siginfo_t is a valid one, and waitid only writes there. WNOWAIT
        // leaves the child as it is.
        unsafe {
            let mut info: libc::siginfo_t = std::mem::zeroed();
            let options = libc::WSTOPPED | libc::WNOHANG | libc::WNOWAIT;
            assert_eq!(libc::waitid(libc::P_PID, child.id(), &mut info, options), 0);
            info.si_pid() != 0 && info.si_code == libc::CLD_STOPPED
        }
    };
    soon("it is suspended", is_suspended);
    for _ in 0..20 {
        assert_eq!(child.look().unwrap(), Look::Runs);
        assert!(!child.has_exited().unwrap());
    }
    let version = Machine.identity(child.id()).unwrap().version;
    assert!(Machine.signal(child.id(), version, libc::SIGCONT));
    soon("it exits", || child.look().unwrap() == Look::Exited);
    assert_eq!(child.end().unwrap().status.unwrap().code(), Some(5));
}

#[test]
fn a_descendant_in_a_group_of_its_own_is_ended_too() {
    let pid = Temp::new("descendant");
    // `set -m` gives background commands a group of their own.
    let script = r#"set -m; sleep 30 & echo $! > "$0"; wait"#;
    let mut child = start(sh(script).arg(&pid.0), LONG);
    let outside = pid.pid();
    let id = Machine.identity(outside).unwrap().unique;
    assert!(child.end().unwrap().left.is_empty());
    assert!(!is_there(id, outside));
}

#[test]
fn dropping_a_running_command_ends_it_before_its_lock_can_go() {
    let (lock, _) = locked("dropped");
    let child = OwnChild::spawn(
        &Machine,
        Command::new("sleep").arg("30"),
        std::slice::from_ref(&lock),
        LONG,
    );
    let pid = child.as_ref().unwrap().id();
    assert!(lock.check().is_err());
    drop(child);
    assert_eq!(Machine.identity(pid), None);
    lock.release(|| {}).unwrap();
}

#[test]
fn a_command_that_does_not_start_holds_up_nothing() {
    let (lock, _) = locked("no-start");
    let mut command = Command::new("/nonexistent/program");
    assert!(OwnChild::spawn(&Machine, &mut command, std::slice::from_ref(&lock), LONG).is_err());
    lock.release(|| {}).unwrap();
}

#[test]
fn a_command_with_a_process_that_outlives_sigkill_is_never_collected() {
    let (lock, is_free) = locked("undying");
    let locks = std::slice::from_ref(&lock);
    let mut command = sh("trap '' TERM; exec sleep 30");
    let mut child = OwnChild::spawn(&OneStays, &mut command, locks, SHORT).unwrap();
    let begun = Instant::now();
    let ended = child.end().unwrap();
    assert!(begun.elapsed() >= SHORT + kr_process::KILL_CONFIRM);
    assert_eq!(ended.left, [OneStays::PID]);
    assert_eq!(Machine.identity(child.id()), None, "SIGKILL went out");
    assert_eq!(child.look().unwrap(), Look::Over(ended));
    assert_eq!(lock.release(|| {}).unwrap_err().left, [OneStays::PID]);
    let more = OwnChild::spawn(&Machine, Command::new("sleep").arg("30"), locks, SHORT);
    assert!(more.is_err(), "nothing else is started for this lock");
    drop(child);
    drop(lock);
    assert!(!is_free());
}

#[test]
fn a_still_tree_reads_the_same_and_is_gone_after_it() {
    let mut child = sleep();
    let pgid = child.id();
    // The first moments still cost it some CPU time.
    std::thread::sleep(Duration::from_millis(300));
    let first = kr_process::sample(pgid, None).unwrap();
    assert_eq!(first.pids, [pgid]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(kr_process::sample(pgid, Some(&first)).unwrap(), first);
    assert_eq!(child.sample().unwrap(), first);
    child.end().unwrap();
    assert_eq!(kr_process::sample(pgid, Some(&first)), None);
}

#[test]
fn asking_again_gives_a_command_no_more_time() {
    let ready = Temp::new("again");
    let script = r#"trap '' TERM; echo > "$0"; for i in $(seq 100); do sleep 0.1; done"#;
    let grace = Duration::from_secs(2);
    let mut child = start(sh(script).arg(&ready.0), grace);
    soon("it ignores SIGTERM", || ready.0.exists());
    let begun = Instant::now();
    assert!(child.stop(libc::SIGTERM).unwrap());
    while begun.elapsed() < grace * 3 / 4 {
        assert_eq!(child.look().unwrap(), Look::Stopping);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !child.stop(libc::SIGTERM).unwrap(),
        "it is stopping already"
    );
    child.end().unwrap();
    assert!(begun.elapsed() >= grace);
    // With all of its time again it would be 3.5 s.
    assert!(begun.elapsed() < grace * 3 / 2, "{:?}", begun.elapsed());
}

/// Prints "<inode>:<position>" of each file it has from number 100 on.
const LIST_CARRIED: &str = r#"for (100 .. 400) { open(my $f, "<&=", $_) or next;
    printf("%d:%d\n", (stat $f)[1], sysseek($f, 0, 1)) }"#;

#[test]
fn each_command_carries_its_own_locks_and_no_others_also_when_many_start_at_once() {
    std::thread::scope(|scope| {
        for thread in 0..8 {
            scope.spawn(move || {
                for n in 0..20 {
                    let locks: Vec<_> = ["slot", "device"]
                        .map(|what| locked(&format!("many-{thread}-{n}-{what}")))
                        .into_iter()
                        .collect();
                    let listed = Temp::new(&format!("many-{thread}-{n}"));
                    let mut command = Command::new("perl");
                    command.args(["-e", LIST_CARRIED]);
                    command.stdout(std::fs::File::create(&listed.0).unwrap());
                    let carried: Vec<Lock> = locks.iter().map(|l| l.0.clone()).collect();
                    let mut child =
                        OwnChild::spawn(&Machine, &mut command, &carried, LONG).unwrap();
                    soon("it ends", || child.look().unwrap() == Look::Exited);
                    child.leave().unwrap();
                    let listed = std::fs::read_to_string(&listed.0).unwrap();
                    let ids: Vec<String> =
                        carried.iter().map(|l| l.hold_id().to_string()).collect();
                    let seen: Vec<&str> = listed
                        .lines()
                        .map(|l| l.split_once(':').unwrap().1)
                        .collect();
                    assert_eq!(seen, ids, "{listed}");
                }
            });
        }
    });
}

#[test]
fn who_carries_a_lock_can_be_seen_and_not_who_looks_or_carried_it_before() {
    let path = Temp::new("carriers.lock");
    let _kr = Temp(path.0.with_extension("kr"));
    let pid = Temp::new("carriers");
    let lock = Lock::try_take(&path.0).unwrap().unwrap();
    // The leader goes, and what it left carries the lock for a while longer.
    let mut command = sh(r#"sleep 20 & echo $! > "$0""#);
    let locks = [lock];
    let mut child = OwnChild::spawn(&Machine, command.arg(&pid.0), &locks, LONG).unwrap();
    let [lock] = locks;
    let left = pid.pid();
    soon("it ends", || child.look().unwrap() == Look::Exited);
    // Not at once: what another test starts has all files of this process until it is exec'd.
    let carried_by = |id, pids: &[u32]| {
        let is_it = || {
            let now: BTreeSet<u32> = carriers(&path.0, id).iter().map(|c| c.pid()).collect();
            now == pids.iter().copied().collect()
        };
        soon("only these carry it", is_it);
    };
    let me = std::process::id();
    carried_by(lock.hold_id(), &[me, left]);
    let names = carriers(&path.0, lock.hold_id());
    assert!(names.iter().any(|c| c.pid() == left && c.name() == "sleep"));
    child.leave().unwrap();
    let before = lock.hold_id();
    // Given back just by dropping it, although what the command left still carries it.
    drop(lock);
    let next = Lock::try_take(&path.0).unwrap().unwrap();
    let _looks = std::fs::File::open(&path.0).unwrap();
    carried_by(next.hold_id(), &[me]);
    carried_by(before, &[left]);
}
