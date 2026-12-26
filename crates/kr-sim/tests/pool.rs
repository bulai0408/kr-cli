use std::path::{Path, PathBuf};
use std::sync::Arc;

use kr_config::ProjectConfig;
use kr_exec::{Recording, ReplayRunner};
use kr_machine::{SimDevices, parse_runtimes};
use kr_sim::{
    DeviceLocks, Lease, LeaseHolder, PoolDevice, Simctl, candidates, existing_and_planned, plan,
    sync,
};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

fn rec(rel: &str) -> Recording {
    kr_exec::read_recording(&fixture(rel)).unwrap()
}

/// A real recording with the device it was made on swapped for another UDID or name.
fn rec_for(rel: &str, from: &str, to: &str) -> Recording {
    let mut r = rec(rel);
    for a in &mut r.args {
        *a = a.replace(from, to);
    }
    r.stdout = r.stdout.replace(from, to);
    r
}

const RECORDED_UDID: &str = "2A3B86EB-E206-4C43-9C35-0F8124258FB6";
const KRILL_1: &str = "6BFDF46B-1778-4C7E-B901-4E825CB78C4D";
const KRILL_2: &str = "DF280713-8C80-4056-8737-4E3B90B6B933";

fn runtimes() -> Vec<kr_machine::Runtime> {
    parse_runtimes(&rec("simctl/list-runtimes.json").stdout).unwrap()
}

fn devices() -> SimDevices {
    SimDevices::parse(&rec("simctl/list-devices.json").stdout).unwrap()
}

fn krill(count: u32) -> ProjectConfig {
    toml::from_str(&format!(
        r#"
[project]
name = "Krill"

[simulators]
runtime = "iOS 18.6"

[simulators.devices.default]
device_type = "iPhone 16 Pro"
count = {count}

[simulators.devices.iPad]
device_type = "iPad Pro 13-inch (M4) (16GB)"
"#
    ))
    .unwrap()
}

fn holder(task: &str) -> LeaseHolder {
    LeaseHolder {
        project: Some("Krill".into()),
        task: task.into(),
        pid: std::process::id(),
        started: jiff::Timestamp::now(),
    }
}

fn replay(recordings: Vec<Recording>) -> Arc<ReplayRunner> {
    Arc::new(ReplayRunner::new(recordings))
}

/// Leases the first free device, as a task that is next in line does.
fn lease(simctl: &Simctl, locks: &DeviceLocks, pool: &[PoolDevice], task: &str) -> Option<Lease> {
    let held = candidates(pool, "default")
        .into_iter()
        .find_map(|d| locks.try_hold(d, &holder(task)).unwrap())?;
    Some(held.boot(simctl).unwrap())
}

#[test]
fn plan_finds_existing_pool_devices_by_name_and_runtime() {
    let devices = plan(&krill(3), &runtimes(), &devices()).unwrap();
    let found: Vec<_> = devices
        .iter()
        .map(|d| (d.name.as_str(), d.udid.is_some()))
        .collect();
    // Krill-Verify-3 exists, but on iOS 27.0: not this pool's device.
    assert_eq!(
        found,
        [
            ("Krill-Verify-1", true),
            ("Krill-Verify-2", true),
            ("Krill-Verify-3", false),
            ("Krill-Verify-iPad-1", true)
        ]
    );
    assert_eq!(devices[0].udid.as_deref(), Some(KRILL_1));
    assert_eq!(devices[3].kind, "iPad");
}

#[test]
fn plan_flags_a_pool_name_with_the_wrong_device_type() {
    let json = rec("simctl/list-devices.json").stdout.replacen(
        "com.apple.CoreSimulator.SimDeviceType.iPhone-16-Pro",
        "com.apple.CoreSimulator.SimDeviceType.iPhone-16e",
        3,
    );
    let devices = plan(&krill(2), &runtimes(), &SimDevices::parse(&json).unwrap()).unwrap();
    let issues: Vec<_> = devices.iter().filter_map(|d| d.issue.as_deref()).collect();
    assert!(
        issues.iter().any(|i| i.contains("iPhone-16e")),
        "{issues:?}"
    );
}

#[test]
fn sync_creates_only_missing_pool_devices() {
    let runner = replay(vec![
        rec("simctl/list-runtimes.json"),
        rec("simctl/list-devices.json"),
        rec_for("simctl/create.json", "KrTest-Verify-2", "Krill-Verify-3"),
    ]);
    let report = sync(&Simctl::new(runner.clone(), None), &krill(3)).unwrap();

    assert_eq!(report.created, ["Krill-Verify-3"]);
    assert_eq!(report.existing.len(), 3);
    assert!(report.problems.is_empty());
    assert_eq!(
        runner.calls()[2],
        "xcrun simctl create Krill-Verify-3 iPhone 16 Pro com.apple.CoreSimulator.SimRuntime.iOS-18-6"
    );
}

#[test]
fn sync_reports_a_failed_create_with_simctls_reason() {
    // The recorded refusal ("Invalid device type"), answered for the pool's create call.
    let mut refused = rec("simctl/create-bad-type.json");
    refused.args = [
        "simctl",
        "create",
        "Krill-Verify-3",
        "iPhone 16 Pro",
        "com.apple.CoreSimulator.SimRuntime.iOS-18-6",
    ]
    .map(String::from)
    .to_vec();
    let runner = replay(vec![
        rec("simctl/list-runtimes.json"),
        rec("simctl/list-devices.json"),
        refused,
    ]);

    let report = sync(&Simctl::new(runner.clone(), None), &krill(3)).unwrap();

    assert!(report.created.is_empty());
    assert!(
        report.problems[0].contains("Invalid device type"),
        "{:?}",
        report.problems
    );
}

#[test]
fn sync_never_touches_devices_outside_the_pool() {
    let runner = replay(vec![
        rec("simctl/list-runtimes.json"),
        rec("simctl/list-devices.json"),
    ]);
    sync(&Simctl::new(runner.clone(), None), &krill(2)).unwrap();
    assert_eq!(
        runner.calls(),
        [
            "xcrun simctl list runtimes -j",
            "xcrun simctl list devices -j"
        ]
    );
}

#[test]
fn a_lease_boots_the_first_free_device_and_shuts_it_down_on_release() {
    let dir = tempfile::tempdir().unwrap();
    let locks = DeviceLocks::new(dir.path());
    let pool = plan(&krill(2), &runtimes(), &devices()).unwrap();
    let runner = replay(vec![
        rec_for(
            "simctl/shutdown-already-shutdown.json",
            RECORDED_UDID,
            KRILL_1,
        ),
        rec_for("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
        rec_for("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
    ]);
    let simctl = Simctl::new(runner.clone(), None);

    let lease = lease(&simctl, &locks, &pool, "ratings").unwrap();
    assert_eq!((lease.name(), lease.udid()), ("Krill-Verify-1", KRILL_1));
    assert_eq!(locks.holder(KRILL_1).unwrap().task, "ratings");
    let released = lease.release();
    released.shutdown.unwrap();
    released.freed.unwrap();

    assert!(locks.holder(KRILL_1).is_none());
    assert_eq!(
        runner.calls(),
        [
            format!("xcrun simctl shutdown {KRILL_1}"),
            format!("xcrun simctl bootstatus {KRILL_1} -b"),
            format!("xcrun simctl shutdown {KRILL_1}"),
        ]
    );
}

#[test]
fn a_second_lease_gets_the_next_device_and_a_third_gets_none() {
    let dir = tempfile::tempdir().unwrap();
    let locks = DeviceLocks::new(dir.path());
    let pool = plan(&krill(2), &runtimes(), &devices()).unwrap();
    let runner = replay(vec![
        rec_for(
            "simctl/shutdown-already-shutdown.json",
            RECORDED_UDID,
            KRILL_1,
        ),
        rec_for("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
        rec_for(
            "simctl/shutdown-already-shutdown.json",
            RECORDED_UDID,
            KRILL_2,
        ),
        rec_for("simctl/bootstatus.json", RECORDED_UDID, KRILL_2),
        rec_for("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
        rec_for("simctl/shutdown.json", RECORDED_UDID, KRILL_2),
    ]);
    let simctl = Simctl::new(runner.clone(), None);
    let a = lease(&simctl, &locks, &pool, "a").unwrap();
    let b = lease(&simctl, &locks, &pool, "b").unwrap();
    assert_eq!(b.name(), "Krill-Verify-2");
    assert!(!locks.is_free(KRILL_1) && !locks.is_free(KRILL_2));
    let c = lease(&simctl, &locks, &pool, "c");
    assert!(c.is_none(), "all devices are leased");
    drop(a);
    drop(b);
}

#[test]
fn a_device_left_booted_by_a_crashed_holder_is_shut_down_before_reuse() {
    let dir = tempfile::tempdir().unwrap();
    let locks = DeviceLocks::new(dir.path());
    let pool = plan(&krill(2), &runtimes(), &devices()).unwrap();
    // The previous holder died: its lock is gone, the device still runs.
    let runner = replay(vec![
        rec_for("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
        rec_for("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
        rec_for("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
    ]);
    let simctl = Simctl::new(runner.clone(), None);
    let lease = lease(&simctl, &locks, &pool, "x").unwrap();
    let released = lease.release();
    released.shutdown.unwrap();
    released.freed.unwrap();
    assert_eq!(runner.calls().len(), 3);
}

/// Whatever goes wrong with one half of giving a device back, the other half is done.
#[test]
fn a_device_is_shut_down_and_freed_as_far_as_each_is_possible() {
    let dir = tempfile::tempdir().unwrap();
    let locks = DeviceLocks::new(dir.path());
    let pool = plan(&krill(2), &runtimes(), &devices()).unwrap();
    let down = || rec_for("simctl/shutdown.json", RECORDED_UDID, KRILL_1);
    let boot = || rec_for("simctl/bootstatus.json", RECORDED_UDID, KRILL_1);
    let mut stuck = down();
    (stuck.status, stuck.stderr) = (Some(1), "cannot shut down".into());
    let runner = replay(vec![down(), boot(), stuck, down(), boot(), down()]);
    let simctl = Simctl::new(runner.clone(), None);

    let released = lease(&simctl, &locks, &pool, "a").unwrap().release();
    assert!(released.shutdown.is_err() && released.freed.is_ok());
    assert!(locks.is_free(KRILL_1));

    let lease = lease(&simctl, &locks, &pool, "b").unwrap();
    let mut command = std::process::Command::new("sleep");
    let grace = std::time::Duration::from_secs(5);
    let using = std::slice::from_ref(lease.lock());
    let child =
        kr_process::OwnChild::spawn(&kr_process::Machine, command.arg("30"), using, grace).unwrap();
    let released = lease.release();
    assert!(released.shutdown.is_ok() && released.freed.is_err());
    assert_eq!(locks.holder(KRILL_1).unwrap().task, "b");
    drop(child);
    assert!(locks.is_free(KRILL_1));
    assert_eq!(runner.calls().len(), 6, "and it is shut down once only");
}

#[test]
fn simctl_runs_with_the_projects_developer_dir() {
    let runner = replay(vec![]);
    let simctl = Simctl::new(
        runner,
        Some(PathBuf::from(
            "/Applications/Xcode_26.6.app/Contents/Developer",
        )),
    );
    let cmd = simctl.command(["list", "devices", "-j"]);
    assert_eq!(
        cmd.env,
        [(
            "DEVELOPER_DIR".to_owned(),
            "/Applications/Xcode_26.6.app/Contents/Developer".to_owned()
        )]
    );
}

#[test]
fn a_device_held_but_not_booted_is_freed_without_touching_it() {
    let dir = tempfile::tempdir().unwrap();
    let locks = DeviceLocks::new(dir.path());
    let pool = plan(&krill(1), &runtimes(), &devices()).unwrap();
    assert!(locks.is_free(KRILL_1), "never leased");
    let held = locks.try_hold(&pool[0], &holder("a")).unwrap().unwrap();
    assert!(!locks.is_free(KRILL_1));
    assert!(locks.try_hold(&pool[0], &holder("b")).unwrap().is_none());
    assert_eq!(locks.holder(KRILL_1).unwrap().task, "a");
    drop(held);
    assert!(locks.is_free(KRILL_1) && locks.holder(KRILL_1).is_none());
}

#[test]
fn a_lease_may_use_matching_devices_beyond_the_count_but_sync_does_not_change() {
    const IOS_18_6: &str = "com.apple.CoreSimulator.SimRuntime.iOS-18-6";
    let mut devices = devices();
    let of_runtime = devices.devices.get_mut(IOS_18_6).unwrap();
    let second = of_runtime
        .iter()
        .find(|d| d.name == "Krill-Verify-2")
        .unwrap()
        .clone();
    let ipad = of_runtime
        .iter()
        .find(|d| d.name == "Krill-Verify-iPad-1")
        .unwrap()
        .device_type_identifier
        .clone();
    let mut add = |name: &str, edit: &dyn Fn(&mut kr_machine::SimDevice)| {
        let mut d = second.clone();
        d.name = name.to_owned();
        d.udid = format!("UDID-{name}");
        edit(&mut d);
        of_runtime.push(d);
    };
    add("Krill-Verify-10", &|_| {});
    add("Krill-Verify-4", &|_| {});
    add("Krill-Verify-4", &|d| {
        d.udid = "same name, listed later".into()
    });
    // Not usable, or not of this kind.
    add("Krill-Verify-5", &|d| d.is_available = false);
    add("Krill-Verify-6", &|d| {
        d.device_type_identifier = ipad.clone()
    });
    add("Krill-Verify-07", &|_| {});
    add("Krill-Verify-iPhone-8", &|_| {});
    add("Krill2-Verify-9", &|_| {});

    let project = krill(1);
    let found = existing_and_planned(&project, &runtimes(), &devices).unwrap();
    let names = |kind| {
        candidates(&found, kind)
            .iter()
            .map(|d| d.name.clone())
            .collect::<Vec<_>>()
    };
    // Krill-Verify-3 is on another runtime.
    assert_eq!(
        names("default"),
        [
            "Krill-Verify-1",
            "Krill-Verify-2",
            "Krill-Verify-4",
            "Krill-Verify-10"
        ]
    );
    let fourth = found.iter().find(|d| d.name == "Krill-Verify-4").unwrap();
    assert_eq!(fourth.udid.as_deref(), Some("UDID-Krill-Verify-4"));
    assert_eq!(names("iPad"), ["Krill-Verify-iPad-1"]);
    let planned = plan(&project, &runtimes(), &devices).unwrap();
    let planned: Vec<&str> = planned.iter().map(|d| d.name.as_str()).collect();
    assert_eq!(planned, ["Krill-Verify-1", "Krill-Verify-iPad-1"]);
}
