//! What [`DeviceLocks::shut_down_left`] does about the devices that earlier leases left on. No
//! stop signal and no real processes here; see `crates/kr/tests/stop.rs`.

mod fake;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use fake::{Answer, Fake, LIMIT, UDID, boot, hold, locks_in};
use kr_exec::Runner;
use kr_machine::SimDevices;
use kr_sim::{DeviceLocks, LeaseHolder, Simctl};

const SECOND: Duration = Duration::from_secs(1);

struct Sims {
    dir: tempfile::TempDir,
    locks: DeviceLocks,
    fake: Arc<Fake>,
}

impl Sims {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sims")).unwrap();
        Self {
            locks: locks_in(&dir),
            fake: Fake::new(),
            dir,
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.dir.path().join("sims").join(name)
    }

    /// What there is once the kr that leased `udid` was killed.
    fn killed(&self, udid: &str, xcode: Option<&Path>) {
        let lease = LeaseHolder {
            device: format!("Stop-Verify-{udid}"),
            project: Some("Stop".into()),
            task: "killed".into(),
            pid: std::process::id(),
            hold_id: 7,
            started: jiff::Timestamp::now(),
            developer_dir: xcode.map(Path::to_owned),
        };
        let lease = serde_json::to_vec(&lease).unwrap();
        std::fs::write(self.file(&format!("{udid}.json")), lease).unwrap();
    }

    fn is_on_record(&self, udid: &str) -> bool {
        self.file(&format!("{udid}.json")).exists()
    }

    /// The devices it tried to shut down, and whether that worked.
    fn shut_down(&self) -> Vec<(String, bool)> {
        let runner: Arc<dyn Runner> = self.fake.clone();
        let left = self.locks.shut_down_left(&runner).into_iter();
        let mut left: Vec<_> = left.map(|l| (l.udid, l.shutdown.is_ok())).collect();
        left.sort();
        left
    }
}

fn one(worked: bool) -> Vec<(String, bool)> {
    vec![(UDID.to_owned(), worked)]
}

#[test]
fn a_device_left_on_is_shut_down_once_with_the_xcode_that_booted_it() {
    let sims = Sims::new();
    assert!(sims.shut_down().is_empty());
    let xcode = tempfile::tempdir().unwrap();
    sims.killed(UDID, Some(xcode.path()));
    assert_eq!(sims.shut_down(), one(true));
    assert!(sims.locks.is_free(UDID) && !sims.is_on_record(UDID));
    let commands = sims.fake.commands();
    assert_eq!(sims.fake.calls(), ["shutdown"]);
    let with = |dir: &Path| vec![("DEVELOPER_DIR".to_owned(), dir.display().to_string())];
    assert_eq!(commands[0].env, with(xcode.path()));
    // Unlike the shutdown of a lease of its own, it ends at a stop signal.
    assert_eq!(
        (commands[0].cleanup, commands[0].timeout),
        (false, Some(LIMIT))
    );

    sims.fake.forget();
    assert!(sims.shut_down().is_empty());
    assert!(sims.fake.calls().is_empty(), "nothing is left");

    // That Xcode is gone: any other will do.
    let gone = xcode.path().to_owned();
    drop(xcode);
    sims.killed(UDID, Some(&gone));
    assert_eq!(sims.shut_down(), one(true));
    assert!(sims.fake.commands()[0].env.is_empty());
}

#[test]
fn a_device_that_somebody_has_is_left_alone() {
    let sims = Sims::new();
    let simctl = Simctl::new(sims.fake.clone(), None);
    let lease = boot(&sims.locks, UDID, &simctl).unwrap();
    // Reserved, but still on record as left by the one before.
    sims.killed("HELD", None);
    let held = hold(&sims.locks, "HELD");
    sims.fake.forget();
    assert!(sims.shut_down().is_empty());
    assert!(sims.fake.calls().is_empty());
    assert_eq!(sims.locks.holder(UDID).unwrap().task, "mine");
    drop(held);
    lease.release().shutdown.unwrap();
    assert_eq!(sims.shut_down(), [("HELD".to_owned(), true)]);
}

#[test]
fn a_device_that_does_not_shut_down_is_tried_again_after_10_minutes() {
    let sims = Sims::new();
    sims.killed(UDID, None);
    sims.fake.answers(&[Answer::Late]);
    assert_eq!(sims.shut_down(), one(false));
    assert!(sims.locks.is_free(UDID) && sims.locks.failed_lately(UDID));
    assert!(sims.is_on_record(UDID));
    sims.fake.forget();
    assert!(sims.shut_down().is_empty());
    assert!(sims.fake.calls().is_empty());

    let failed = std::fs::File::options()
        .write(true)
        .open(sims.file(&format!("{UDID}.failed")))
        .unwrap();
    let ago = SystemTime::now() - 601 * SECOND;
    failed.set_modified(ago).unwrap();
    assert_eq!(sims.shut_down(), one(true));
    assert!(!sims.is_on_record(UDID) && !sims.file(&format!("{UDID}.failed")).exists());
}

#[test]
fn a_deleted_device_is_forgotten_but_not_one_that_nobody_can_see() {
    let sims = Sims::new();
    sims.killed("DELETED", None);
    sims.fake.answers_for("DELETED", &[Answer::Fails]);
    assert_eq!(sims.shut_down(), [("DELETED".to_owned(), true)]);
    assert!(!sims.is_on_record("DELETED"));
    // CoreSimulator cannot be reached, e.g. from a sandbox.
    sims.killed(UDID, None);
    sims.fake.answers(&[Answer::Fails, Answer::Fails]);
    assert_eq!(sims.shut_down(), one(false));
    assert!(sims.is_on_record(UDID) && !sims.locks.failed_lately(UDID));
}

#[test]
fn several_devices_take_no_longer_than_one() {
    let sims = Sims::new();
    for udid in ["A", "B", "C"] {
        sims.killed(udid, None);
        let after = Answer::WorksAfter(2 * SECOND);
        sims.fake.answers_for(udid, &[after]);
    }
    let started = Instant::now();
    assert_eq!(sims.shut_down().len(), 3);
    assert!(started.elapsed() < 4 * SECOND, "{:?}", started.elapsed());
}

#[test]
fn of_many_that_come_at_once_only_one_shuts_it_down() {
    let sims = Sims::new();
    sims.killed(UDID, None);
    sims.fake.answers(&[Answer::WorksAfter(SECOND)]);
    let all = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..20)
            .map(|i| {
                let sims = &sims;
                scope.spawn(move || {
                    // Some before, some during, and some after it.
                    std::thread::sleep(SECOND * i / 10);
                    let started = Instant::now();
                    (sims.shut_down(), started.elapsed())
                })
            })
            .collect();
        let done = threads.into_iter().map(|t| t.join().unwrap());
        done.collect::<Vec<_>>()
    });
    assert_eq!(all.iter().flat_map(|(left, _)| left).count(), 1);
    assert_eq!(sims.fake.calls(), ["shutdown"]);
    let waited = all.iter().filter(|(_, took)| *took >= SECOND / 2);
    assert_eq!(waited.count(), 1, "nobody else waits for it");
}

#[test]
fn what_nobody_has_leased_and_is_on_or_did_not_shut_down_is_listed() {
    let sims = Sims::new();
    let device = |udid: &str, state: &str| serde_json::json!({ "name": format!("Name {udid}"), "udid": udid, "state": state });
    let list = serde_json::json!({ "devices": {
        "SimRuntime.iOS-18-6": [
            device("LEASED", "Booted"), device("LEFT", "Booted"), device("OFF", "Shutdown"),
            device("FAILED", "Shutdown"),
        ],
        "SimRuntime.iOS-27-3": [device("BY-HAND", "Booted")],
    }});
    let list = SimDevices::parse(&list.to_string()).unwrap();
    let simctl = Simctl::new(sims.fake.clone(), None);
    let _lease = boot(&sims.locks, "LEASED", &simctl).unwrap();
    sims.killed("LEFT", None);
    std::fs::write(sims.file("FAILED.failed"), "").unwrap();
    let found = sims.locks.not_shut_down(&list);
    let found: Vec<_> = found
        .iter()
        .map(|d| {
            let by = d.left_by.as_ref().map(|l| l.task.as_str());
            (d.udid.as_str(), by, d.shutdown_failed.is_some())
        })
        .collect();
    let expected = [
        ("LEFT", Some("killed"), false),
        ("FAILED", None, true),
        ("BY-HAND", None, false),
    ];
    assert_eq!(found, expected);
    assert_eq!(
        sims.fake.calls().len(),
        2,
        "only the lease asked for something"
    );
}
