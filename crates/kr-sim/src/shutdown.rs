//! Shutting a leased device down (ADR 0036 §3). A [`crate::Lease`] is the only one that does, so
//! nobody who runs something on the device has to think of it.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use kr_process::stop;

use crate::{Simctl, devices_in, ensure_ok};

/// How long giving a device back may take, with both requests to shut it down. Also how long the
/// request before a boot may take.
const LIMIT: Duration = Duration::from_secs(30);
/// How long after a stop signal the first request goes out. Whoever sent the signal may kill kr
/// a second later, while a shutdown takes several. Once the request runs this long, CoreSimulator
/// goes through with it even if `simctl` is killed too.
const EARLY: Duration = Duration::from_millis(300);
const POLL: Duration = Duration::from_millis(50);

/// The power switch of a leased device, from before kr touches it until it is given back.
pub(crate) struct Switch {
    device: Arc<Device>,
    early: Early,
    /// A request took too long, so another one is not worth the wait.
    gave_up: bool,
}

/// What came of asking for a shutdown.
struct Asked {
    /// Not that the device stays shut down: a command that is still there can boot it again.
    done: Result<()>,
    timed_out: bool,
    took: Duration,
}

impl Switch {
    /// From now on the device is shut down soon after a stop signal, whatever kr waits for then.
    pub fn new(simctl: Simctl, udid: String, failed: PathBuf) -> Result<Self> {
        let device = Arc::new(Device {
            simctl,
            udid,
            failed,
        });
        Ok(Self {
            early: Early::watch(Arc::clone(&device))?,
            device,
            gave_up: false,
        })
    }

    /// Shuts the device down before a boot: whoever had it last may have left it on.
    pub fn reset(&mut self) -> Result<()> {
        let asked = self.device.ask(LIMIT);
        self.gave_up = asked.timed_out;
        let left = LIMIT.saturating_sub(asked.took);
        self.device.conclude(asked.done, asked.timed_out, left)
    }

    /// Shuts the device down for good. All commands that could boot it must be over. A request
    /// made after a stop signal is waited for: were it late, it would shut the device down under
    /// whoever has it next. Its success counts for nothing.
    pub fn off(self) -> Result<()> {
        let early = self.early.finish();
        let spent = early.as_ref().map_or(Duration::ZERO, |e| e.took);
        let left = LIMIT.saturating_sub(spent);
        if self.gave_up || early.is_some_and(|e| e.timed_out) {
            let error = anyhow!("{} did not shut down in time", self.device.udid);
            return self.device.conclude(Err(error), true, left);
        }
        let last = self.device.ask(left);
        let left = left.saturating_sub(last.took);
        self.device.conclude(last.done, last.timed_out, left)
    }
}

struct Device {
    simctl: Simctl,
    udid: String,
    /// Exists if kr could not shut it down; see [`crate::DeviceLocks::failed_lately`].
    failed: PathBuf,
}

impl Device {
    /// One that is shut down already is fine.
    fn ask(&self, most: Duration) -> Asked {
        let started = Instant::now();
        let out = self.simctl.clean_up(["shutdown", &self.udid], most);
        let timed_out = out.as_ref().is_ok_and(|out| out.timed_out);
        let done = out.and_then(|out| {
            if out.stderr.contains("current state: Shutdown") {
                return Ok(());
            }
            ensure_ok(&out, &format!("simctl shutdown {}", self.udid))
        });
        Asked {
            done,
            timed_out,
            took: started.elapsed(),
        }
    }

    /// Notes a device that does not shut down, for whoever looks for one next. `left` is the time
    /// there is to find out more about an error.
    fn conclude(&self, done: Result<()>, timed_out: bool, left: Duration) -> Result<()> {
        let Err(error) = done else {
            self.forget_failure();
            return Ok(());
        };
        let is_there = || -> Result<bool> {
            let list = self.simctl.clean_up(["list", "devices", "-j"], left)?;
            Ok(devices_in(&list)?.has(&self.udid))
        };
        match timed_out.then_some(true).or_else(|| is_there().ok()) {
            Some(true) => {
                let _ = std::fs::write(&self.failed, format!("{error:#}\n"));
                Err(error)
            }
            // It was deleted.
            Some(false) => {
                self.forget_failure();
                Ok(())
            }
            // `simctl` cannot reach CoreSimulator, e.g. in a sandbox. That says nothing about the
            // device.
            None => Err(error),
        }
    }

    fn forget_failure(&self) {
        let _ = std::fs::remove_file(&self.failed);
    }
}

/// Waits for a stop signal, and then asks for the shutdown without waiting for the command.
struct Early {
    /// Closed when the device is given back.
    leased: mpsc::Sender<()>,
    thread: JoinHandle<Option<Asked>>,
}

impl Early {
    fn watch(device: Arc<Device>) -> Result<Self> {
        let (leased, is_leased) = mpsc::channel();
        let watch = move || {
            while is_leased.recv_timeout(POLL) == Err(RecvTimeoutError::Timeout) {
                if stop::since().is_some_and(|since| since >= EARLY) {
                    return Some(device.ask(LIMIT));
                }
            }
            None
        };
        let thread = std::thread::Builder::new().spawn(watch);
        let thread = thread.context("cannot watch for stop signals")?;
        Ok(Self { leased, thread })
    }

    /// What it asked for, if it did, once that is over.
    fn finish(self) -> Option<Asked> {
        drop(self.leased);
        self.thread.join().ok().flatten()
    }
}
