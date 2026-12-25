//! With real processes, all of them started here.
#![cfg(target_os = "macos")]

use std::os::unix::process::CommandExt;
use std::process::Command;
use std::time::{Duration, Instant};

use kr_process::{
    Ending, Machine, OwnChild, Owner, RunningCommand, Sent, System, start_time, tree,
};

fn sleep() -> OwnChild {
    OwnChild::spawn(Command::new("sleep").arg("60")).unwrap()
}

fn soon(what: &str, is: impl Fn() -> bool) {
    let begun = Instant::now();
    while !is() {
        assert!(begun.elapsed() < Duration::from_secs(5), "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn the_system_signals_only_the_version_it_is_asked_for() {
    let child = sleep();
    let now = Machine.identity(child.id()).unwrap();
    let send = |version| Machine.signal(child.id(), version, libc::SIGTERM);
    assert_eq!(send(now.version.wrapping_add(1)), Sent::NotThere);
    assert_eq!(send(now.version.wrapping_sub(1)), Sent::NotThere);
    std::thread::sleep(Duration::from_millis(100));
    assert!(!child.has_exited().unwrap());
    assert_eq!(send(now.version), Sent::Yes);
    soon("it ends", || child.has_exited().unwrap());
    // Neither does a process nobody has reaped yet count.
    assert_eq!(Machine.identity(child.id()), None);
    assert_eq!(start_time(child.id()), None);
    assert!(!child.reap().unwrap().success());
}

#[test]
fn becoming_another_program_changes_the_version_and_not_the_unique_id() {
    let dir = std::env::temp_dir().join(format!("kr-process-{}", std::process::id()));
    let script = r#"while [ ! -e "$0" ]; do sleep 0.02; done; exec sleep 60"#;
    let args = ["-c", script, dir.to_str().unwrap()];
    let child = OwnChild::spawn(Command::new("sh").args(args)).unwrap();
    let before = Machine.identity(child.id()).unwrap();
    std::fs::write(&dir, "").unwrap();
    let now = || Machine.identity(child.id()).unwrap();
    soon("exec", || now().version != before.version);
    std::fs::remove_file(&dir).unwrap();
    assert_eq!(now().unique, before.unique);
    let old = Machine.signal(child.id(), before.version, libc::SIGKILL);
    assert_eq!(old, Sent::NotThere);
    child.signal_group(libc::SIGKILL);
    child.reap().unwrap();
}

#[test]
fn an_ended_child_keeps_its_id_and_its_group_until_it_is_reaped() {
    let mut command = Command::new("sh");
    command.args(["-c", "sleep 60 & exit 3"]);
    let child = OwnChild::spawn(&mut command).unwrap();
    soon("it ends", || child.has_exited().unwrap());
    assert!(child.has_exited().unwrap(), "asking does not reap it");
    // Nobody else can have the ID, so what is left of the group is the child's.
    assert!(child.group_runs());
    child.signal_group(libc::SIGKILL);
    soon("the group ends", || !child.group_runs());
    assert_eq!(child.reap().unwrap().code(), Some(3));
}

#[test]
fn a_command_is_ended_by_its_record_and_its_neighbour_is_not() {
    // By the record alone, as whoever finds it after its kr was killed.
    let script = "trap '' TERM; sleep 61 & sleep 62";
    let child = OwnChild::spawn(Command::new("sh").args(["-c", script])).unwrap();
    let neighbour = sleep();
    let record = serde_json::to_string(child.command()).unwrap();
    let record: RunningCommand = serde_json::from_str(&record).unwrap();
    assert_eq!(&record, child.command());
    let owner = Owner::Record(&record);
    let read = || tree(&Machine, owner, None).unwrap();
    soon("three processes", || read().sample.pids.len() == 3);
    let mut ending = Ending::begin(&Machine, owner, read());
    std::thread::sleep(Duration::from_millis(100));
    assert!(ending.look(&Machine, owner) && record.runs());
    ending.kill(&Machine, owner);
    soon("all are gone", || !record.runs() && !child.group_runs());
    assert!(!neighbour.has_exited().unwrap());
    neighbour.signal_group(libc::SIGKILL);
    neighbour.reap().unwrap();
    child.reap().unwrap();
}

#[test]
fn a_still_tree_reads_the_same_and_is_gone_after_it() {
    let child = sleep();
    let owner = Owner::Record(child.command());
    // The first moments still cost it some CPU time.
    std::thread::sleep(Duration::from_millis(300));
    let first = tree(&Machine, owner, None).unwrap().sample;
    assert_eq!(first.pids, [child.id()]);
    std::thread::sleep(Duration::from_millis(300));
    let again = tree(&Machine, owner, Some(&first)).unwrap().sample;
    assert_eq!(again, first);
    child.signal_group(libc::SIGKILL);
    let command = child.command().clone();
    child.reap().unwrap();
    assert!(tree(&Machine, Owner::Record(&command), Some(&first)).is_none());
}

/// Records of older kr have the value `proc_pidinfo` gives.
#[test]
fn the_start_time_is_the_one_older_records_have() {
    let me = std::process::id();
    // SAFETY: plain data; all zeros is a valid value.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let buffer = (&mut info as *mut libc::proc_bsdinfo).cast();
    // SAFETY: the buffer is a properly sized, writable proc_bsdinfo.
    let n = unsafe { libc::proc_pidinfo(me as i32, libc::PROC_PIDTBSDINFO, 0, buffer, size) };
    assert_eq!(n, size);
    let old = info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec;
    assert_eq!(start_time(me), Some(old));
    assert_eq!(start_time(99_999), None);
    // A child without a group of its own is as well known.
    let mut plain = Command::new("sleep")
        .arg("60")
        .process_group(0)
        .spawn()
        .unwrap();
    assert!(RunningCommand::of(plain.id()).runs());
    plain.kill().unwrap();
    plain.wait().unwrap();
}
