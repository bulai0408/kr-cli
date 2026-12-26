//! Tests that spawn processes. Kept apart from pool.rs and the unit tests, and run one at
//! a time: a process forked by one test thread briefly holds copies of another thread's
//! lock files (with their locks) until it execs.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use jiff::Timestamp;
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use kr_process::Looks;
use kr_resource::{Held, Holder, Pool, Resource};

const LIGHT: Resource = Resource::Light;

static SERIAL: Mutex<()> = Mutex::new(());

fn holder(task: &str) -> Holder {
    Holder {
        project: Some("krill".into()),
        task: task.into(),
        pid: std::process::id(),
        child_pid: None,
        hold_id: None,
        started: Timestamp::now(),
        worktree: None,
        limits: None,
        progress: None,
        wants: None,
    }
}

/// Takes slot 1 of `light` in directory $ARGV[0] the way kr does, as hold $ARGV[1], and is then
/// killed like a kr. With $ARGV[2] above 0, it leaves a command that has the slot for so many
/// seconds, or until the directory is gone. $ARGV[3]: which of the two files gets the lower
/// number, and so is closed last.
const VANISHING_KR: &str = r#"
    use Fcntl qw(:DEFAULT :flock :seek);
    my ($dir, $id, $stays, $first) = @ARGV;
    my %file;
    for my $of ($first eq "kr" ? qw(kr lock) : qw(lock kr)) {
        sysopen($file{$of}, "$dir/slot-1.$of", O_RDONLY | O_CREAT) or die "$of: $!";
    }
    flock($file{kr}, LOCK_EX | LOCK_NB) or exit 3;
    flock($file{lock}, LOCK_EX | LOCK_NB) or exit 3;
    sysseek($file{lock}, $id, SEEK_SET);
    open(my $record, ">", "$dir/slot-1.tmp") or die;
    print $record qq({"project":null,"task":"gone","pid":$$,"hold_id":$id,"child_pid":null,"started":"2026-12-26T00:00:00Z"});
    close $record;
    rename "$dir/slot-1.tmp", "$dir/slot-1.json" or die;
    if ($stays > 0 && !fork) {
        close $file{kr};
        for (1 .. $stays * 20) { last unless -d $dir; select undef, undef, undef, 0.05 }
        exit 0;
    }
    kill 9, $$;
"#;

fn vanishing_kr(dir: &Path, id: u64, stays: u32, first: &str) {
    let mut perl = std::process::Command::new("perl");
    perl.args(["-e", VANISHING_KR]).arg(dir.join("light"));
    let args = [&id.to_string(), &stays.to_string(), first];
    perl.args(args).status().unwrap();
}

/// The holds without a kr, by one look.
fn without_kr(pool: &Pool) -> BTreeSet<u64> {
    let holders = pool.status(LIGHT, 1).unwrap().holders;
    holders.iter().filter_map(|h| h.without_kr).collect()
}

#[test]
fn a_slot_stays_held_after_its_kr_until_its_command_is_gone() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let light = dir.path().join("light");
    std::fs::create_dir(&light).unwrap();
    let pool = Pool::new(dir.path());
    let next = || pool.try_acquire(LIGHT, 1, &holder("next")).unwrap();
    vanishing_kr(dir.path(), 77, 3, "kr");
    let begun = Instant::now();
    let mut looks = Looks::default();
    assert!(
        looks.again(without_kr(&pool)).is_empty(),
        "once is no proof"
    );
    assert_eq!(looks.again(without_kr(&pool)), BTreeSet::from([77]));
    assert!(pool.is_held(LIGHT, 1).unwrap() && next().is_none());
    assert_eq!(pool.carriers(LIGHT, 1, 77).len(), 1);
    // Nobody can tell without the file, so nobody says it.
    std::fs::rename(light.join("slot-1.kr"), light.join("away")).unwrap();
    assert!(without_kr(&pool).is_empty() && pool.is_held(LIGHT, 1).unwrap());
    std::fs::rename(light.join("away"), light.join("slot-1.kr")).unwrap();
    let slot = loop {
        if let Some(slot) = next() {
            break slot;
        }
        assert!(begun.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    };
    assert!(begun.elapsed() > Duration::from_secs(2));
    // Whoever takes it knows that the last one did not give it back.
    assert_eq!(slot.left().unwrap().hold_id, Some(77));
    assert_eq!(slot.holder().hold_id, Some(slot.lock().hold_id()));
    drop(slot);
    assert_eq!(next().unwrap().left(), None);
}

#[test]
fn a_kr_that_is_just_vanishing_is_never_taken_for_a_command_without_one() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("light")).unwrap();
    let pool = Pool::new(dir.path());
    let until = Instant::now() + Duration::from_secs(4);
    std::thread::scope(|scope| {
        for n in 0..4 {
            let dir = dir.path();
            scope.spawn(move || {
                for id in 1.. {
                    let first = ["kr", "lock"][id as usize % 2];
                    vanishing_kr(dir, id * 4 + n, 0, first);
                    if Instant::now() > until {
                        break;
                    }
                }
            });
        }
        let (mut looks, mut once) = (Looks::default(), 0);
        while Instant::now() < until {
            let now = without_kr(&pool);
            once += now.len();
            let twice = looks.again(now);
            assert!(twice.is_empty(), "{twice:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        println!("one look alone was wrong {once} times");
    });
}

#[test]
fn a_command_knows_its_slot_only_as_long_as_that_hold_lasts() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let take = || pool.try_acquire(LIGHT, 1, &holder("a")).unwrap().unwrap();
    let slot = take();
    let held = Held::default().and(&slot);
    assert_eq!(Held::parse(&held.to_string()), held);
    assert!(held.is_in(&pool, LIGHT).unwrap());
    assert!(!held.is_in(&pool, Resource::Build).unwrap());
    drop(slot);
    assert!(!held.is_in(&pool, LIGHT).unwrap(), "it is free");
    let next = take();
    assert!(!held.is_in(&pool, LIGHT).unwrap(), "somebody else has it");
    let other = pool.try_acquire(Resource::Sim, 1, &holder("b")).unwrap();
    let both = held.and(&other.unwrap()).and(&next);
    assert!(both.is_in(&pool, LIGHT).unwrap());
    assert_eq!(
        (both.slot(LIGHT), both.slot(Resource::Sim)),
        (Some(1), Some(1))
    );
    // Its record without its lock: a kr that was killed, and nothing of it is left.
    drop(next);
    vanishing_kr(dir.path(), 5, 0, "kr");
    assert!(pool.holder(LIGHT, 1).unwrap().is_some());
    assert!(!Held::parse("light:1:5").is_in(&pool, LIGHT).unwrap());
}

#[test]
fn a_slot_whose_state_directory_was_deleted_leaves_the_next_holders_record_alone() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let take = |task| pool.try_acquire(LIGHT, 1, &holder(task)).unwrap().unwrap();
    let mut one = take("one");
    std::fs::remove_dir_all(dir.path().join("light")).unwrap();
    // Nobody is there yet: it writes nothing either.
    one.set_child_pid(std::process::id()).unwrap();
    assert!(!dir.path().join("light").exists());
    let two = take("two");
    one.set_child_pid(std::process::id()).unwrap();
    assert_eq!(pool.holder(LIGHT, 1).unwrap().unwrap().task, "two");
    one.give_back().unwrap();
    assert_eq!(pool.holder(LIGHT, 1).unwrap().as_ref(), Some(two.holder()));
}

/// The same rule for whoever gives the slot back: kr itself, by name or by dropping it.
#[test]
fn a_slot_goes_back_with_its_record_only_once_its_command_is_collected() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let take = || pool.try_acquire(Resource::Sim, 1, &holder("a")).unwrap();
    let start = |slot: &kr_resource::Slot| {
        let mut command = std::process::Command::new("sleep");
        let locks = std::slice::from_ref(slot.lock());
        let grace = std::time::Duration::from_secs(5);
        kr_process::OwnChild::spawn(&kr_process::Machine, command.arg("30"), locks, grace).unwrap()
    };
    let slot = take().unwrap();
    let child = start(&slot);
    drop(child);
    slot.give_back().unwrap();
    assert!(!pool.is_held(Resource::Sim, 1).unwrap());

    for by_name in [true, false] {
        let slot = take().unwrap();
        let child = start(&slot);
        match by_name {
            true => assert!(slot.give_back().is_err()),
            false => drop(slot),
        }
        assert!(pool.holder(Resource::Sim, 1).unwrap().is_some());
        assert!(pool.is_held(Resource::Sim, 1).unwrap());
        assert!(take().is_none());
        // The last user of the lock lets it go. The record it leaves is a dead kr's.
        drop(child);
        assert!(!pool.is_held(Resource::Sim, 1).unwrap());
    }
}
