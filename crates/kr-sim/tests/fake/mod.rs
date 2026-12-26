//! A `simctl` that answers as a test says, and remembers what it was asked.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use kr_exec::{Command, Output, Runner};
use kr_sim::{DeviceLocks, HeldDevice, Lease, PoolDevice, Simctl};

pub const UDID: &str = "UDID-1";
/// All that giving a device back may take for shutting it down.
pub const LIMIT: Duration = Duration::from_secs(30);

/// What comes of a call. Without one it works.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code, reason = "not every test program needs all")]
pub enum Answer {
    Fails,
    FailsAfter(Duration),
    WorksAfter(Duration),
    /// A signal kills it, e.g. one to all that kr started.
    Killed,
    /// It takes longer than it may. Nobody waits for that here.
    Late,
}

#[derive(Default)]
pub struct Fake {
    commands: Mutex<Vec<Command>>,
    answers: Mutex<Vec<(String, VecDeque<Answer>)>>,
}

#[allow(dead_code, reason = "not every test program needs all")]
impl Fake {
    pub fn new() -> Arc<Self> {
        Arc::default()
    }

    /// What comes of the next calls about [`UDID`], one after the other.
    pub fn answers(&self, answers: &[Answer]) {
        self.answers_for(UDID, answers);
    }

    /// Calls that name no device count for the first one that has answers.
    pub fn answers_for(&self, udid: &str, answers: &[Answer]) {
        let answers = answers.iter().copied().collect();
        self.answers
            .lock()
            .unwrap()
            .push((udid.to_owned(), answers));
    }

    pub fn commands(&self) -> Vec<Command> {
        self.commands.lock().unwrap().clone()
    }

    pub fn commands_for(&self, udid: &str) -> Vec<Command> {
        let mut commands = self.commands();
        commands.retain(|c| c.args[2] == udid);
        commands
    }

    pub fn calls(&self) -> Vec<String> {
        let commands = self.commands();
        commands.iter().map(|c| c.args[1].clone()).collect()
    }

    pub fn forget(&self) {
        self.commands.lock().unwrap().clear();
    }

    fn next_answer(&self, about: &str) -> Option<Answer> {
        let mut answers = self.answers.lock().unwrap();
        answers.retain(|(_, answers)| !answers.is_empty());
        let mut fitting = answers.iter_mut();
        let found = fitting.find(|(udid, _)| about == "devices" || about == udid);
        found?.1.pop_front()
    }
}

impl Runner for Fake {
    fn run(&self, cmd: &Command) -> Result<Output> {
        self.commands.lock().unwrap().push(cmd.clone());
        let mut out = Output {
            status: Some(0),
            killed: false,
            stdout: String::new(),
            stderr: String::new(),
            timed_out: false,
        };
        if cmd.args[1] == "list" {
            out.stdout = format!(
                r#"{{"devices": {{"iOS": [{{"name": "one", "udid": "{UDID}", "state": "Booted",
                    "isAvailable": true, "deviceTypeIdentifier": "iPhone"}}]}}}}"#
            );
        }
        let answer = self.next_answer(&cmd.args[2]);
        if let Some(Answer::FailsAfter(time) | Answer::WorksAfter(time)) = answer {
            std::thread::sleep(time);
        }
        match answer {
            Some(Answer::Fails | Answer::FailsAfter(_)) => {
                out.status = Some(1);
                out.stderr = "it does not work".into();
            }
            Some(Answer::Killed) => (out.status, out.killed) = (Some(143), true),
            Some(Answer::Late) => {
                (out.status, out.killed) = (Some(143), true);
                out.timed_out = true;
                let limit = cmd.timeout.expect("nothing takes forever");
                out.stderr = format!("timed out after {}s", limit.as_secs());
            }
            Some(Answer::WorksAfter(_)) | None => {}
        }
        Ok(out)
    }
}

pub fn locks_in(dir: &tempfile::TempDir) -> DeviceLocks {
    DeviceLocks::new(dir.path().join("sims"))
}

pub fn hold(locks: &DeviceLocks, udid: &str) -> HeldDevice {
    let device = PoolDevice {
        kind: "default".into(),
        name: format!("Stop-Verify-{udid}"),
        device_type: String::new(),
        runtime: String::new(),
        runtime_id: None,
        udid: Some(udid.to_owned()),
        state: None,
        issue: None,
    };
    locks.try_hold(&device).unwrap().unwrap()
}

/// [`hold`], and boots it for "mine".
#[allow(dead_code, reason = "not every test program needs all")]
pub fn boot(locks: &DeviceLocks, udid: &str, simctl: &Simctl) -> Result<Lease> {
    hold(locks, udid).boot(simctl, None, "mine")
}
