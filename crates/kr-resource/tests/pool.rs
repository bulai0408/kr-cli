use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use jiff::Timestamp;
use kr_process::Sample;
use kr_resource::hold::Progress;
use kr_resource::{Free, Holder, Pool, RESERVATION, Resource, Turn, Wants, estimate_waits};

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

/// A waiter from worktree `wt`: one that can leave a reservation behind.
fn from(task: &str, wt: &str) -> Holder {
    Holder {
        worktree: Some(PathBuf::from(wt)),
        ..holder(task)
    }
}

fn tasks(pool: &Pool) -> Vec<String> {
    pool.status(Resource::Build, 1)
        .unwrap()
        .waiters
        .into_iter()
        .map(|w| w.holder.task)
        .collect()
}

/// Makes every ticket file in the build queue look last touched `age` ago.
fn age_queue(root: &Path, age: Duration) {
    for entry in std::fs::read_dir(root.join("build/queue")).unwrap() {
        std::fs::File::options()
            .write(true)
            .open(entry.unwrap().path())
            .unwrap()
            .set_modified(SystemTime::now() - age)
            .unwrap();
    }
}

#[test]
fn an_acquired_slot_shows_its_holder_until_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());

    let slot = pool
        .try_acquire(Resource::Build, 1, &holder("gate default"))
        .unwrap()
        .unwrap();
    assert_eq!(slot.index(), 1);

    let status = pool.status(Resource::Build, 1).unwrap();
    assert_eq!(status.holders.len(), 1);
    assert_eq!(status.holders[0].slot, 1);
    assert_eq!(
        status.holders[0].holder.as_ref().unwrap().task,
        "gate default"
    );
    assert!(pool.is_held(Resource::Build, 1).unwrap());

    drop(slot);
    assert!(pool.status(Resource::Build, 1).unwrap().holders.is_empty());
    assert!(!pool.is_held(Resource::Build, 1).unwrap());
    assert_eq!(pool.holder(Resource::Build, 1).unwrap(), None);
}

#[test]
fn a_record_that_cannot_be_read_is_an_error_and_not_a_free_slot() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let slot = pool.try_acquire(Resource::Build, 1, &holder("a"));
    let slot = slot.unwrap().unwrap();
    let record = dir.path().join("build/slot-1.json");
    // Reading a directory fails, for root too.
    std::fs::remove_file(&record).unwrap();
    std::fs::create_dir(&record).unwrap();
    assert!(pool.is_held(Resource::Build, 1).unwrap(), "by the lock");
    let held = [
        pool.holder(Resource::Build, 1).err(),
        pool.status(Resource::Build, 1).err(),
    ];
    drop(slot);
    let next = pool.try_acquire(Resource::Build, 1, &holder("next")).err();
    let errors = held.into_iter().chain([next]);
    for e in errors {
        let e = format!("{:#}", e.unwrap());
        assert!(e.contains("failed to read") && e.contains("build/slot-1.json"));
    }
}

#[test]
fn a_damaged_record_is_no_holder_unless_somebody_has_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    std::fs::create_dir_all(dir.path().join("build")).unwrap();
    std::fs::write(dir.path().join("build/slot-1.lock"), "").unwrap();
    let record = dir.path().join("build/slot-1.json");
    // What a power failure can leave: nothing, zeros, or the beginning.
    for damaged in ["", "\0\0\0\0", "{\"project\":null,\"ta"] {
        std::fs::write(&record, damaged).unwrap();
        assert!(!pool.is_held(Resource::Build, 1).unwrap());
        assert!(pool.status(Resource::Build, 1).unwrap().holders.is_empty());
        let slot = pool.try_acquire(Resource::Build, 1, &holder("next"));
        let slot = slot.unwrap().unwrap();
        let now = pool.holder(Resource::Build, 1).unwrap().unwrap();
        assert_eq!(now.task, "next");

        std::fs::write(&record, damaged).unwrap();
        assert!(pool.is_held(Resource::Build, 1).unwrap());
        for e in [
            pool.holder(Resource::Build, 1).err(),
            pool.status(Resource::Build, 1).err(),
        ] {
            let e = format!("{:#}", e.unwrap());
            assert!(e.contains("slot-1.json is damaged; delete it"), "{e}");
        }
        drop(slot);
    }
}

#[test]
fn what_kr_0_1_10_wrote_can_still_be_read() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    drop(pool.try_acquire(Resource::Build, 1, &holder("new")));
    // Here this test is that kr. It has only the one lock.
    let lock = std::fs::File::open(dir.path().join("build/slot-1.lock")).unwrap();
    lock.lock().unwrap();
    let record = r#"{"project":"P","task":"old","pid":77,"child_pid":78,"child_started":[1,2],"started":"2026-12-26T00:00:00Z"}"#;
    std::fs::write(dir.path().join("build/slot-1.json"), record).unwrap();
    let held = pool.status(Resource::Build, 1).unwrap().holders.remove(0);
    assert_eq!(held.without_kr, None, "nobody can tell");
    assert_eq!(held.holder.unwrap().task, "old");
    let next = holder("next");
    let take = || pool.try_acquire(Resource::Build, 1, &next).unwrap();
    assert!(take().is_none());
    drop(lock);
    let slot = take().unwrap();
    assert_eq!(slot.left().unwrap().task, "old");
}

#[test]
fn a_ticket_that_cannot_be_read_is_kept_and_a_damaged_one_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let ticket = dir.path().join("build/queue/1-1-0.json");
    std::fs::create_dir_all(&ticket).unwrap();
    let e = pool.status(Resource::Build, 1).unwrap_err();
    assert!(format!("{e:#}").contains("1-1-0.json"), "{e:#}");
    assert!(pool.enqueue(Resource::Build, &from("a", "/wt/1")).is_err());
    assert!(ticket.exists());

    std::fs::remove_dir(&ticket).unwrap();
    std::fs::write(&ticket, "").unwrap();
    assert!(tasks(&pool).is_empty());
    assert!(!ticket.exists());
}

/// Runs `write` over and over while `read` looks from other threads. Returns how often
/// `read` said no. `write` must not panic: the readers would go on for good.
fn misreads(mut write: impl FnMut(usize), read: impl Fn() -> bool + Sync) -> usize {
    let done = AtomicBool::new(false);
    let missed = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    if !read() {
                        missed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }
        (0..3000).for_each(&mut write);
        done.store(true, Ordering::Relaxed);
    });
    missed.into_inner()
}

#[test]
fn the_record_of_a_held_slot_is_whole_whenever_it_is_read() {
    // #150: a nested kr that found no holder queued behind its own ancestor for good.
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let mut slot = pool
        .try_acquire(Resource::Build, 1, &holder("outer"))
        .unwrap()
        .unwrap();
    // The command can run before anything about it is recorded: its kr is known already.
    let pid = |h: Option<Holder>| h.map(|h| h.pid);
    assert_eq!(
        pid(pool.holder(Resource::Build, 1).unwrap()),
        Some(std::process::id())
    );
    let now = Timestamp::now();
    let missed = misreads(
        |i| {
            // Records get longer and shorter as processes come and go.
            let sample = Sample {
                pids: Vec::new(),
                cpu: 0,
                ids: vec![7; if i % 2 == 0 { 1 } else { 2000 }],
            };
            slot.set_progress(Progress { sample, at: now }).unwrap();
        },
        || pid(pool.holder(Resource::Build, 1).unwrap()) == Some(std::process::id()),
    );
    assert_eq!(missed, 0, "reads without a whole record");
}

#[test]
fn looking_at_a_free_slot_does_not_make_it_look_held() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    drop(pool.try_acquire(Resource::Build, 1, &holder("done")));
    let looks_free = || !pool.is_held(Resource::Build, 1).unwrap();
    let missed = misreads(
        |_| {
            looks_free();
        },
        looks_free,
    );
    assert_eq!(missed, 0);
}

#[test]
fn the_ticket_of_a_waiter_is_whole_while_it_takes_its_place_back() {
    // A waiter whose ticket cannot be read is left out, and later ones go first.
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let a = from("a", "/wt/1");
    let mut ticket = Some(pool.enqueue(Resource::Build, &a).unwrap());
    let queue = dir.path().join("build/queue");
    let file = std::fs::read_dir(queue).unwrap().next().unwrap();
    let file = file.unwrap().path();
    let missed = misreads(
        |_| {
            if let Some(ticket) = ticket.take() {
                ticket.leave_reservation();
            }
            ticket = pool.enqueue(Resource::Build, &a).ok();
        },
        || std::fs::read(&file).is_ok_and(|b| serde_json::from_slice::<Holder>(&b).is_ok()),
    );
    assert!(ticket.unwrap().resumed());
    assert_eq!(missed, 0, "reads without a whole ticket");
}

#[test]
fn capacity_limits_concurrent_slots() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());

    let a = pool.try_acquire(Resource::Sim, 2, &holder("a")).unwrap();
    let b = pool.try_acquire(Resource::Sim, 2, &holder("b")).unwrap();
    let c = pool.try_acquire(Resource::Sim, 2, &holder("c")).unwrap();

    assert_eq!((a.unwrap().index(), b.unwrap().index()), (1, 2));
    assert!(c.is_none());
}

#[test]
fn waiters_are_listed_in_arrival_order_and_leave_when_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let _held = pool
        .try_acquire(Resource::Build, 1, &holder("holder"))
        .unwrap()
        .unwrap();

    let first = pool.enqueue(Resource::Build, &holder("first")).unwrap();
    let second = pool.enqueue(Resource::Build, &holder("second")).unwrap();

    let tasks = |pool: &Pool| -> Vec<String> {
        pool.status(Resource::Build, 1)
            .unwrap()
            .waiters
            .into_iter()
            .map(|w| w.holder.task)
            .collect()
    };
    assert_eq!(tasks(&pool), ["first", "second"]);
    assert_eq!(first.position(1).unwrap(), 0);
    assert_eq!(second.position(1).unwrap(), 1);

    drop(first);
    assert_eq!(tasks(&pool), ["second"]);
}

#[test]
fn only_the_first_waiter_may_take_a_freed_slot() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let held = pool
        .try_acquire(Resource::Build, 1, &holder("holder"))
        .unwrap()
        .unwrap();
    let first = pool.enqueue(Resource::Build, &holder("first")).unwrap();
    let second = pool.enqueue(Resource::Build, &holder("second")).unwrap();

    assert!(first.try_acquire(1).unwrap().is_none());
    drop(held);

    assert!(
        second.try_acquire(1).unwrap().is_none(),
        "second must not jump the queue"
    );
    let slot = first.try_acquire(1).unwrap().unwrap();
    assert_eq!(slot.index(), 1);
}

#[test]
fn a_ticket_left_by_a_dead_waiter_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let queue = dir.path().join("build/queue");
    std::fs::create_dir_all(&queue).unwrap();
    // Nobody holds a lock on this ticket: its owner is gone.
    std::fs::write(
        queue.join("1-99999.json"),
        serde_json::to_string(&holder("ghost")).unwrap(),
    )
    .unwrap();

    assert!(pool.status(Resource::Build, 1).unwrap().waiters.is_empty());
    assert!(!queue.join("1-99999.json").exists());
}

#[test]
fn estimates_simulate_slots_freeing_up_in_order() {
    let min = |m: u64| Duration::from_secs(m * 60);
    // Two slots, held for 2 and 9 minutes; average hold 10 minutes; three waiters.
    let waits = estimate_waits(min(10), 2, &[min(2), min(9)], 3);
    assert_eq!(waits, vec![min(1), min(8), min(11)]);
}

#[test]
fn an_overdue_holder_is_expected_to_finish_now() {
    let waits = estimate_waits(Duration::from_secs(60), 1, &[Duration::from_secs(300)], 1);
    assert_eq!(waits, vec![Duration::ZERO]);
}

#[test]
fn free_slots_mean_no_wait() {
    let waits = estimate_waits(Duration::from_secs(60), 2, &[], 2);
    assert_eq!(waits, vec![Duration::ZERO, Duration::ZERO]);
}

#[test]
fn lanes_of_one_process_joining_the_queue_at_once_each_get_a_ticket() {
    // Krill #125: two lanes of one `kr run` joined the sim queue in the same
    // microsecond; the second ticket's rename failed with "No such file or directory".
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    for _ in 0..20 {
        let barrier = std::sync::Barrier::new(8);
        let results: Vec<Result<(), String>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..8)
                .map(|i| {
                    let (pool, barrier) = (&pool, &barrier);
                    scope.spawn(move || {
                        barrier.wait();
                        pool.enqueue(Resource::Sim, &holder(&format!("lane {i}")))
                            .map(drop)
                            .map_err(|e| format!("{e:#}"))
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for r in results {
            r.unwrap();
        }
    }
}

#[test]
fn a_reserved_place_goes_back_to_the_same_task_and_worktree() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let _held = pool.try_acquire(Resource::Build, 1, &holder("holder"));
    let first = pool.enqueue(Resource::Build, &from("a", "/wt/1")).unwrap();
    let _second = pool.enqueue(Resource::Build, &from("b", "/wt/2")).unwrap();

    first.leave_reservation();
    assert_eq!(tasks(&pool), ["b"], "a reservation is not a waiter");

    let back = pool.enqueue(Resource::Build, &from("a", "/wt/1")).unwrap();
    assert!(back.resumed());
    assert_eq!(tasks(&pool), ["a", "b"]);
    assert_eq!(back.position(1).unwrap(), 0);
}

#[test]
fn another_task_or_worktree_does_not_take_a_reserved_place() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let _held = pool.try_acquire(Resource::Build, 1, &holder("holder"));
    pool.enqueue(Resource::Build, &from("a", "/wt/1"))
        .unwrap()
        .leave_reservation();
    let _b = pool.enqueue(Resource::Build, &from("b", "/wt/2")).unwrap();

    let other_tree = pool.enqueue(Resource::Build, &from("a", "/wt/3")).unwrap();
    let other_task = pool.enqueue(Resource::Build, &from("c", "/wt/1")).unwrap();
    assert!(!other_tree.resumed() && !other_task.resumed());
    assert_eq!(tasks(&pool), ["b", "a", "c"]);
}

#[test]
fn an_expired_reservation_is_removed_and_the_waiter_joins_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let _held = pool.try_acquire(Resource::Build, 1, &holder("holder"));
    pool.enqueue(Resource::Build, &from("a", "/wt/1"))
        .unwrap()
        .leave_reservation();
    age_queue(dir.path(), RESERVATION + Duration::from_secs(1));
    let _b = pool.enqueue(Resource::Build, &from("b", "/wt/2")).unwrap();

    let back = pool.enqueue(Resource::Build, &from("a", "/wt/1")).unwrap();
    assert!(!back.resumed());
    assert_eq!(tasks(&pool), ["b", "a"]);
    let files = std::fs::read_dir(dir.path().join("build/queue")).unwrap();
    assert_eq!(files.count(), 2, "the expired reservation is gone");
}

#[test]
fn a_waiting_ticket_counts_as_alive_while_it_polls() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let _held = pool.try_acquire(Resource::Build, 1, &holder("holder"));
    let first = pool.enqueue(Resource::Build, &from("a", "/wt/1")).unwrap();
    age_queue(dir.path(), RESERVATION + Duration::from_secs(1));

    assert!(first.try_acquire(1).unwrap().is_none());
    first.leave_reservation();
    let back = pool.enqueue(Resource::Build, &from("a", "/wt/1")).unwrap();
    assert!(back.resumed(), "polling refreshed the reservation's start");
}

#[test]
fn a_reservation_at_the_head_does_not_hold_back_a_freed_slot() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let held = pool.try_acquire(Resource::Build, 1, &holder("holder"));
    pool.enqueue(Resource::Build, &from("a", "/wt/1"))
        .unwrap()
        .leave_reservation();
    let second = pool.enqueue(Resource::Build, &from("b", "/wt/2")).unwrap();
    drop(held);

    assert!(second.try_acquire(1).unwrap().is_some());
}

fn wanting(task: &str, any_of: &[&str]) -> Holder {
    Holder {
        wants: Some(Wants {
            any_of: any_of.iter().map(|s| s.to_string()).collect(),
            kind: "default".into(),
            only: None,
        }),
        ..from(task, &format!("/wt/{task}"))
    }
}

#[test]
fn a_waiter_that_steps_aside_frees_the_turn_and_comes_back_to_its_place() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let res = Resource::Sim;
    let mut first = pool.enqueue(res, &wanting("first", &["a"])).unwrap();
    let second = pool.enqueue(res, &wanting("second", &["b"])).unwrap();
    assert_eq!(second.turn(1, |_| Free::Yes).unwrap(), Turn::NotYet);
    first.step_aside().unwrap();
    let turn = second
        .turn(1, |t| if t == "a" { Free::No } else { Free::Yes })
        .unwrap();
    assert_eq!(turn, Turn::Take("b".into()), "nobody waits behind it");
    assert_eq!(second.turn(1, |_| Free::No).unwrap(), Turn::NothingFree);
    // What it waits for is free again: it is about to come back, so the slot is its.
    assert_eq!(second.turn(1, |_| Free::Yes).unwrap(), Turn::NotYet);
    assert_eq!(
        second.turn(2, |_| Free::Yes).unwrap(),
        Turn::Take("b".into())
    );
    assert_eq!(pool.aside(res).unwrap()[0].holder.task, "first");
    first.rejoin().unwrap();
    assert_eq!(
        first.turn(1, |_| Free::Yes).unwrap(),
        Turn::Take("a".into())
    );
    assert_eq!(
        second
            .turn(1, |t| if t == "a" { Free::No } else { Free::Yes })
            .unwrap(),
        Turn::NotYet
    );
    let slot = first.try_acquire(1).unwrap().unwrap();
    assert!(slot.holder().wants.is_none());
    first.step_aside().unwrap();
    drop(first);
    assert!(pool.aside(res).unwrap().is_empty());
}

#[test]
fn an_earlier_waiter_claims_a_thing_in_the_queue_and_aside_but_not_while_held_up() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let res = Resource::Sim;
    let mut first = pool.enqueue(res, &wanting("first", &["a"])).unwrap();
    let mut second = pool.enqueue(res, &wanting("second", &["a"])).unwrap();
    // Someone who needs only a slot claims nothing.
    let _lock = pool.enqueue(res, &holder("lock")).unwrap();
    second.step_aside().unwrap();
    let free = |_: &str| Free::Yes;
    assert_eq!(second.pick(free).unwrap(), None);
    first.step_aside().unwrap();
    assert_eq!(second.pick(free).unwrap(), None);
    assert_eq!(first.pick(free).unwrap().as_deref(), Some("a"));
    assert_eq!(first.pick(|_| Free::No).unwrap(), None);
    first.stop_claiming().unwrap();
    assert_eq!(second.pick(free).unwrap().as_deref(), Some("a"));
    assert_eq!(pool.aside(res).unwrap().len(), 1);
}

#[test]
fn a_waiter_killed_while_aside_claims_nothing_and_gets_its_place_back() {
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::new(dir.path());
    let res = Resource::Sim;
    let mut first = pool.enqueue(res, &wanting("first", &["a"])).unwrap();
    first.step_aside().unwrap();
    let second = pool.enqueue(res, &wanting("second", &["a"])).unwrap();
    first.leave_reservation();
    assert_eq!(second.pick(|_| Free::Yes).unwrap().as_deref(), Some("a"));
    let mut back = pool.enqueue(res, &wanting("first", &["a"])).unwrap();
    assert!(back.resumed());
    back.rejoin().unwrap();
    assert_eq!(back.turn(1, |_| Free::Yes).unwrap(), Turn::Take("a".into()));
    assert_eq!(second.turn(1, |_| Free::Yes).unwrap(), Turn::NotYet);
    // Without a return, the ticket goes when its reservation ends.
    back.step_aside().unwrap();
    back.leave_reservation();
    let aside = dir.path().join("sim/aside");
    for e in std::fs::read_dir(&aside).unwrap() {
        let file = std::fs::File::options()
            .write(true)
            .open(e.unwrap().path())
            .unwrap();
        file.set_modified(std::time::SystemTime::now() - Duration::from_secs(11 * 60))
            .unwrap();
    }
    assert!(pool.aside(res).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(&aside).unwrap().count(), 0);
}
