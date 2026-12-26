//! Shutting a leased device down (ADR 0036 §3). A [`crate::Lease`] does that itself, so nobody who
//! runs something on the device has to think of it. What a kr that was killed could not do any
//! more, [`left`] does.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use kr_exec::Output;
use kr_process::{AtPath, Lock, stop};

use crate::{Simctl, devices_in, ensure_ok};

/// How long giving a device back may take, with both requests to shut it down. Also how long the
/// request before a boot may take, and the one for a device that somebody else left on.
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
    /// A signal killed `simctl`, which says nothing about the device.
    killed: bool,
    took: Duration,
}

impl Switch {
    /// From now on the device is shut down soon after a stop signal, whatever kr waits for then.
    pub fn new(simctl: Simctl, udid: String, failed: PathBuf, lock: Lock) -> Result<Self> {
        let device = Arc::new(Device {
            simctl,
            udid,
            failed,
            lock,
            goes_on: true,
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
        self.device.conclude(asked, left)
    }

    /// Shuts the device down for good. All commands that could boot it must be over. A request
    /// made after a stop signal is waited for: were it late, it would shut the device down under
    /// whoever has it next. Its success counts for nothing.
    pub fn off(self) -> Result<()> {
        let early = self.early.finish();
        if self.device.is_anothers() {
            return Ok(());
        }
        let spent = early.as_ref().map_or(Duration::ZERO, |e| e.took);
        let left = LIMIT.saturating_sub(spent);
        if self.gave_up || early.is_some_and(|e| e.timed_out) {
            let error = anyhow!("{} did not shut down in time", self.device.udid);
            let given_up = Asked {
                done: Err(error),
                timed_out: true,
                killed: false,
                took: Duration::ZERO,
            };
            return self.device.conclude(given_up, left);
        }
        let last = self.device.ask(left);
        let left = left.saturating_sub(last.took);
        self.device.conclude(last, left)
    }
}

/// Shuts down the device behind `lock` that its last lease left on. After a stop signal it lets go
/// at once and notes nothing: that is not worth waiting for, and the next one asks again before it
/// boots the device.
pub(crate) fn left(simctl: Simctl, udid: String, failed: PathBuf, lock: Lock) -> Result<()> {
    let device = Device {
        simctl,
        udid,
        failed,
        lock,
        goes_on: false,
    };
    let asked = device.ask(LIMIT);
    let left = LIMIT.saturating_sub(asked.took);
    device.conclude(asked, left)
}

struct Device {
    simctl: Simctl,
    udid: String,
    /// Exists if kr could not shut it down; see [`crate::DeviceLocks::failed_lately`].
    failed: PathBuf,
    lock: Lock,
    /// Whether a stop signal leaves the requests alone: the device is this kr's own to shut down.
    goes_on: bool,
}

impl Device {
    fn simctl<const N: usize>(&self, args: [&str; N], most: Duration) -> Result<Output> {
        let mut command = self.simctl.command(args).timeout(most);
        command.cleanup = self.goes_on;
        self.simctl.runner.run(&command)
    }

    /// Somebody deleted the state directory, and others may have the device since then (#153).
    /// While nobody started a new one, nobody else will shut it down either.
    fn is_anothers(&self) -> bool {
        self.lock.at_path() == AtPath::Another
    }

    /// Asks once more if a signal killed `simctl`: whoever stops kr may send one to all it
    /// started.
    fn ask(&self, most: Duration) -> Asked {
        let first = self.ask_once(most);
        if !first.killed || first.timed_out {
            return first;
        }
        let again = self.ask_once(most.saturating_sub(first.took));
        Asked {
            took: first.took + again.took,
            ..again
        }
    }

    /// One that is shut down already is fine.
    fn ask_once(&self, most: Duration) -> Asked {
        let started = Instant::now();
        let out = self.simctl(["shutdown", &self.udid], most);
        let timed_out = out.as_ref().is_ok_and(|out| out.timed_out);
        let killed = out.as_ref().is_ok_and(|out| out.killed);
        let done = out.and_then(|out| {
            if out.stderr.contains("current state: Shutdown") {
                return Ok(());
            }
            ensure_ok(&out, &format!("simctl shutdown {}", self.udid))
        });
        Asked {
            done,
            timed_out,
            killed,
            took: started.elapsed(),
        }
    }

    /// Notes a device that does not shut down, for whoever looks for one next. `left` is the time
    /// there is to find out more about an error.
    fn conclude(&self, asked: Asked, left: Duration) -> Result<()> {
        let Err(error) = asked.done else {
            self.forget_failure();
            return Ok(());
        };
        let stopped = !self.goes_on && stop::signal().is_some();
        if stopped || asked.killed && !asked.timed_out {
            return Err(error);
        }
        let is_there = || -> Result<bool> {
            let list = self.simctl(["list", "devices", "-j"], left)?;
            Ok(devices_in(&list)?.has(&self.udid))
        };
        match asked.timed_out.then_some(true).or_else(|| is_there().ok()) {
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
                    return (!device.is_anothers()).then(|| device.ask(LIMIT));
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
