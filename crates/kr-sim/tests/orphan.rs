//! A device that the command of a kr that is gone still uses. Alone in its file: it forks.

use std::os::unix::process::CommandExt;

use jiff::Timestamp;
use kr_resource::CommandRecord;
use kr_sim::{DeviceLocks, LeaseHolder, PoolDevice};

#[test]
fn a_device_is_not_free_while_the_command_of_a_kr_that_is_gone_uses_it() {
    let holder = |task: &str| LeaseHolder {
        project: None,
        task: task.into(),
        pid: 999_999,
        started: Timestamp::now(),
    };
    let device = PoolDevice {
        kind: "default".into(),
        name: "Verify-1".into(),
        device_type: String::new(),
        runtime: String::new(),
        runtime_id: None,
        udid: Some("udid-1".into()),
        state: None,
        issue: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let locks = DeviceLocks::new(dir.path());
    let file = dir.path().join("udid-1.lock");
    std::fs::write(&file, "").unwrap();
    let record = CommandRecord::new(&file, &holder("gone")).unwrap();
    let mut command = std::process::Command::new("sleep");
    command.arg("30").process_group(0);
    // SAFETY: it is made for this.
    unsafe {
        command.pre_exec(move || {
            record.note_this_process();
            Ok(())
        });
    }
    let mut command = command.spawn().unwrap();
    assert!(!locks.is_free("udid-1"));
    assert!(locks.try_hold(&device, &holder("next")).unwrap().is_none());
    assert_eq!(locks.holder("udid-1").unwrap().task, "gone");
    command.kill().unwrap();
    command.wait().unwrap();
    assert!(locks.is_free("udid-1"));
    let held = locks.try_hold(&device, &holder("next")).unwrap().unwrap();
    assert!(!locks.is_free("udid-1"));
    drop(held);
    assert!(locks.is_free("udid-1") && locks.holder("udid-1").is_none());
}
