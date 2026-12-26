//! The simulator pool (spec §3): devices named `<project>-Verify-<N>` that kr creates,
//! boots, shuts down and leases. kr never touches a device outside the pool.
//!
//! A pool device is identified by name *and* runtime: a device with a pool name on
//! another runtime (e.g. an old `Krill-Verify-3` on iOS 27.0) is not part of the pool.
//!
//! A lease holds `<state>/sims/<udid>.lock`, and so do the commands started for it: the device is
//! freed only when all of them are gone, also if kr is killed ([`kr_process::Lock`], ADR 0036).
//!
//! Next to it, `<udid>.json` is the record of the lease. It is written before kr touches the
//! device and removed once the device is known to be off. So a record without a lock means that
//! nobody shut the device down: [`DeviceLocks::shut_down_left`] does.

mod shutdown;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use kr_config::ProjectConfig;
use kr_exec::{Command, Output, Runner};
use kr_machine::{Runtime, SimDevices, parse_runtimes};
use kr_process::{AtPath, Carrier, Lock, Seen, Uncollected};
use serde::{Deserialize, Serialize};

use crate::shutdown::Switch;

/// How long a boot may take. The longest of 377 took 27 s.
const BOOT_LIMIT: Duration = Duration::from_secs(10 * 60);
/// How long a device that did not shut down is the last choice.
const FAILED_LATELY: Duration = Duration::from_secs(10 * 60);

/// `simctl` through the runner, with the project's Xcode.
#[derive(Clone)]
pub struct Simctl {
    runner: Arc<dyn Runner>,
    developer_dir: Option<PathBuf>,
}

impl Simctl {
    pub fn new(runner: Arc<dyn Runner>, developer_dir: Option<PathBuf>) -> Self {
        Self {
            runner,
            developer_dir,
        }
    }

    pub fn command<I, S>(&self, args: I) -> Command
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut cmd = Command::new("xcrun").arg("simctl").args(args);
        if let Some(dir) = &self.developer_dir {
            cmd = cmd.env("DEVELOPER_DIR", dir.display().to_string());
        }
        cmd
    }

    fn run<I, S>(&self, args: I) -> Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.runner.run(&self.command(args))
    }

    pub fn runtimes(&self) -> Result<Vec<Runtime>> {
        let out = self.run(["list", "runtimes", "-j"])?;
        ensure_ok(&out, "simctl list runtimes")?;
        parse_runtimes(&out.stdout)
    }

    pub fn devices(&self) -> Result<SimDevices> {
        devices_in(&self.run(["list", "devices", "-j"])?)
    }

    fn create(&self, name: &str, device_type: &str, runtime_id: &str) -> Result<String> {
        let out = self.run(["create", name, device_type, runtime_id])?;
        ensure_ok(&out, &format!("simctl create {name}"))?;
        Ok(out.stdout.trim().to_owned())
    }

    /// Boots the device if needed and waits until it has finished booting.
    fn boot(&self, udid: &str) -> Result<()> {
        let boot = self.command(["bootstatus", udid, "-b"]);
        let out = self.runner.run(&boot.timeout(BOOT_LIMIT))?;
        ensure_ok(&out, &format!("simctl bootstatus {udid} -b"))
    }
}

fn devices_in(list: &Output) -> Result<SimDevices> {
    ensure_ok(list, "simctl list devices")?;
    SimDevices::parse(&list.stdout)
}

fn ensure_ok(out: &Output, what: &str) -> Result<()> {
    if out.success() {
        return Ok(());
    }
    let reason = out.stderr.lines().last().unwrap_or("").trim();
    bail!("`{what}` failed (exit {:?}): {reason}", out.status)
}

/// One device the project's pool should have.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PoolDevice {
    pub kind: String,
    pub name: String,
    pub device_type: String,
    /// Runtime name from the config, e.g. "iOS 18.6".
    pub runtime: String,
    /// `None` if the runtime is not installed.
    pub runtime_id: Option<String>,
    /// `None` if the device does not exist yet.
    pub udid: Option<String>,
    pub state: Option<String>,
    /// Why the existing device cannot be used as is.
    pub issue: Option<String>,
}

/// The pool devices of `project` and which of them exist.
pub fn plan(
    project: &ProjectConfig,
    runtimes: &[Runtime],
    devices: &SimDevices,
) -> Result<Vec<PoolDevice>> {
    let mut out = Vec::new();
    for (kind_name, kind) in &project.simulators.devices {
        let runtime = kind
            .runtime
            .as_ref()
            .or(project.simulators.runtime.as_ref())
            .with_context(|| format!("simulators.devices.{kind_name} has no runtime"))?;
        let rt = runtimes
            .iter()
            .find(|r| r.is_available && r.matches(runtime));
        let wanted_type = rt.and_then(|rt| {
            rt.supported_device_types
                .iter()
                .find(|t| t.matches(&kind.device_type))
        });
        for name in project.device_names(kind_name) {
            let existing = rt.and_then(|rt| {
                devices
                    .named(&name)
                    .find(|(id, d)| *id == rt.identifier && d.is_available)
                    .map(|(_, d)| d.clone())
            });
            let issue = match (&existing, wanted_type) {
                (Some(d), Some(t)) if d.device_type_identifier != t.identifier => Some(format!(
                    "{name} is a {} but the pool wants {}; delete it (`xcrun simctl delete {}`) and run `kr pool sync`",
                    d.device_type_identifier, t.identifier, d.udid
                )),
                _ => None,
            };
            out.push(PoolDevice {
                kind: kind_name.clone(),
                name,
                device_type: kind.device_type.clone(),
                runtime: runtime.clone(),
                runtime_id: rt.map(|r| r.identifier.clone()),
                udid: existing.as_ref().map(|d| d.udid.clone()),
                state: existing.as_ref().map(|d| d.state.clone()),
                issue,
            });
        }
    }
    Ok(out)
}

/// [`plan`] plus the pool devices beyond `count` that already exist and are what the
/// project wants: same name pattern, runtime and device type. Another worktree with a
/// higher `count` made them, and a lease may use them too (ADR 0034). `count` only says
/// how many [`sync`] creates.
pub fn existing_and_planned(
    project: &ProjectConfig,
    runtimes: &[Runtime],
    devices: &SimDevices,
) -> Result<Vec<PoolDevice>> {
    let mut out = plan(project, runtimes, devices)?;
    for (kind_name, kind) in &project.simulators.devices {
        // The runtime and its ID as planned; `count` is at least 1.
        let Some((runtime, rt)) = out
            .iter()
            .find(|d| d.kind == *kind_name)
            .map(|d| (d.runtime.clone(), d.runtime_id.clone()))
            .and_then(|(name, id)| {
                Some((
                    name,
                    runtimes
                        .iter()
                        .find(|r| Some(&r.identifier) == id.as_ref())?,
                ))
            })
        else {
            continue;
        };
        let mut more: Vec<(u32, PoolDevice)> = devices
            .devices
            .get(&rt.identifier)
            .into_iter()
            .flatten()
            .filter(|d| d.is_available)
            .filter(|d| {
                rt.supported_device_types.iter().any(|t| {
                    t.identifier == d.device_type_identifier && t.matches(&kind.device_type)
                })
            })
            .filter_map(|d| {
                let n = project.device_number(kind_name, &d.name)?;
                (n > kind.count).then(|| {
                    let device = PoolDevice {
                        kind: kind_name.clone(),
                        name: d.name.clone(),
                        device_type: kind.device_type.clone(),
                        runtime: runtime.clone(),
                        runtime_id: Some(rt.identifier.clone()),
                        udid: Some(d.udid.clone()),
                        state: Some(d.state.clone()),
                        issue: None,
                    };
                    (n, device)
                })
            })
            .collect();
        more.sort_by_key(|(n, _)| *n);
        // Of two devices with one name, the first listed counts, as in `plan`: a name
        // must always mean the same device.
        more.dedup_by_key(|(n, _)| *n);
        let after = out
            .iter()
            .rposition(|d| d.kind == *kind_name)
            .map_or(0, |i| i + 1);
        out.splice(after..after, more.into_iter().map(|(_, d)| d));
    }
    Ok(out)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SyncReport {
    pub created: Vec<String>,
    pub existing: Vec<String>,
    /// Devices that could not be created or are wrong; kr leaves them alone.
    pub problems: Vec<String>,
}

/// Creates the pool devices that do not exist. Never deletes or changes others.
pub fn sync(simctl: &Simctl, project: &ProjectConfig) -> Result<SyncReport> {
    let runtimes = simctl.runtimes()?;
    let devices = simctl.devices()?;
    let mut report = SyncReport::default();
    for device in plan(project, &runtimes, &devices)? {
        if let Some(issue) = device.issue {
            report.problems.push(issue);
            continue;
        }
        if device.udid.is_some() {
            report.existing.push(device.name);
            continue;
        }
        let Some(runtime_id) = device.runtime_id else {
            report.problems.push(format!(
                "{}: runtime {} is not installed (see `kr doctor`)",
                device.name, device.runtime
            ));
            continue;
        };
        match simctl.create(&device.name, &device.device_type, &runtime_id) {
            Ok(_) => report.created.push(device.name),
            Err(e) => report.problems.push(format!("{}: {e:#}", device.name)),
        }
    }
    Ok(report)
}

/// Who holds a device, or had it last and did not shut it down: the record of its lease.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseHolder {
    /// The name of the device.
    pub device: String,
    pub project: Option<String>,
    pub task: String,
    pub pid: u32,
    /// Names this lease ([`Lock::hold_id`]).
    pub hold_id: u64,
    pub started: Timestamp,
    /// The Xcode whose `simctl` booted the device, if not the default one: the one to shut it
    /// down with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub developer_dir: Option<PathBuf>,
}

/// A device that its last lease did not shut down, and what came of doing that now.
#[derive(Debug)]
pub struct Left {
    pub udid: String,
    pub lease: LeaseHolder,
    pub shutdown: Result<()>,
}

/// A simulator that nobody has leased, and that is on, or did not shut down when kr asked it to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotShutDown {
    pub name: String,
    pub udid: String,
    pub runtime_id: String,
    pub state: String,
    /// The lease that left it on. `None` if kr knows of none: somebody booted it without kr.
    pub left_by: Option<LeaseHolder>,
    /// When kr could not shut it down.
    pub shutdown_failed: Option<Timestamp>,
}

/// Per-device lock files, and next to them what kr has to remember of a device.
#[derive(Debug, Clone)]
pub struct DeviceLocks {
    dir: PathBuf,
}

impl DeviceLocks {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn path(&self, udid: &str) -> PathBuf {
        self.dir.join(format!("{udid}.lock"))
    }

    fn failed_path(&self, udid: &str) -> PathBuf {
        self.dir.join(format!("{udid}.failed"))
    }

    /// True if the device did not shut down when kr last asked it to, within the last 10
    /// minutes. It is the last one to take: with one that hangs, one lease after the other would
    /// fail (ADR 0036 §3).
    pub fn failed_lately(&self, udid: &str) -> bool {
        let ago = self.failed_at(udid).and_then(|noted| noted.elapsed().ok());
        ago.is_some_and(|ago| ago < FAILED_LATELY)
    }

    fn failed_at(&self, udid: &str) -> Option<SystemTime> {
        let noted = std::fs::metadata(self.failed_path(udid)).ok()?;
        noted.modified().ok()
    }

    /// Reserves `device`, which must exist, if nobody else has it. Never waits. Nothing is on
    /// record before [`HeldDevice::boot`]: until then what is there is the record of the last
    /// lease, if that did not shut the device down.
    pub fn try_hold(&self, device: &PoolDevice) -> Result<Option<HeldDevice>> {
        let udid = device
            .udid
            .clone()
            .with_context(|| format!("{} does not exist; run `kr pool sync`", device.name))?;
        std::fs::create_dir_all(&self.dir)?;
        let path = self.path(&udid);
        let lock = Lock::try_take(&path);
        let lock = lock.with_context(|| format!("failed to lock {}", path.display()))?;
        Ok(lock.map(|lock| HeldDevice {
            device: device.clone(),
            left: self.record(&udid),
            failed: self.failed_path(&udid),
            udid,
            lock,
        }))
    }

    /// Shuts down every device that its last lease left on: its kr was killed, or could not
    /// (#97). Leaves alone what somebody has, also a command whose kr is gone, and what did not
    /// shut down within the last 10 minutes. All at once, so it takes no longer than one may, and
    /// asks `simctl` nothing if there is none (ADR 0036 §4).
    pub fn shut_down_left(&self, runner: &Arc<dyn Runner>) -> Vec<Left> {
        let files = std::fs::read_dir(&self.dir).into_iter().flatten().flatten();
        let records = files.map(|f| f.path());
        let records = records.filter(|p| p.extension().is_some_and(|e| e == "json"));
        let udids = records.filter_map(|p| Some(p.file_stem()?.to_str()?.to_owned()));
        let left: Vec<_> = udids
            .filter_map(|udid| {
                self.hold_left(&udid)
                    .map(|(lock, lease)| (udid, lock, lease))
            })
            .collect();
        std::thread::scope(|scope| {
            let shut_down = |(udid, lock, lease): (String, Lock, LeaseHolder)| {
                // It can be deleted since then. Every Xcode can shut the device down.
                let xcode = lease.developer_dir.clone().filter(|dir| dir.is_dir());
                let simctl = Simctl::new(Arc::clone(runner), xcode);
                let failed = self.failed_path(&udid);
                let shutdown = shutdown::left(simctl, udid.clone(), failed, lock.clone());
                if shutdown.is_ok() {
                    lock.remove_record();
                }
                Left {
                    udid,
                    lease,
                    shutdown,
                }
            };
            let threads: Vec<_> = left
                .into_iter()
                .map(|one| scope.spawn(move || shut_down(one)))
                .collect();
            let done = threads.into_iter().filter_map(|t| t.join().ok());
            done.collect()
        })
    }

    /// Reserves a device whose last lease did not shut it down, if nobody has it and there is a
    /// point in trying now.
    fn hold_left(&self, udid: &str) -> Option<(Lock, LeaseHolder)> {
        let lock = Lock::try_take(&self.path(udid)).ok()??;
        // Only now: until then somebody else could have the device, or shut it down.
        let lease = self.record(udid)?;
        // Once that is certain, the record is not one of somebody who started over (#153).
        let is_mine = lock.at_path() == AtPath::Mine;
        (is_mine && !self.failed_lately(udid)).then_some((lock, lease))
    }

    /// Those of `devices` that nobody has leased, and that are on or did not shut down.
    pub fn not_shut_down(&self, devices: &SimDevices) -> Vec<NotShutDown> {
        let all = devices.devices.iter();
        let all = all.flat_map(|(runtime, devices)| devices.iter().map(move |d| (runtime, d)));
        let found = all.filter_map(|(runtime, device)| {
            let failed = self.failed_at(&device.udid);
            if device.state == "Shutdown" && failed.is_none() {
                return None;
            }
            let left_by = self.record(&device.udid);
            self.is_free(&device.udid).then(|| NotShutDown {
                name: device.name.clone(),
                udid: device.udid.clone(),
                runtime_id: runtime.clone(),
                state: device.state.clone(),
                left_by,
                shutdown_failed: failed.and_then(|at| Timestamp::try_from(at).ok()),
            })
        });
        found.collect()
    }

    /// True if nobody has the device now.
    pub fn is_free(&self, udid: &str) -> bool {
        self.look(udid) == Seen::Free
    }

    /// A lock file that cannot be read keeps nobody from trying to take the device, which says
    /// what is wrong.
    fn look(&self, udid: &str) -> Seen {
        kr_process::look(&self.path(udid)).unwrap_or(Seen::Free)
    }

    /// `None` also for one that cannot be read: what is wrong with it shows when it is replaced.
    fn record(&self, udid: &str) -> Option<LeaseHolder> {
        let record = std::fs::read(kr_process::record_of(&self.path(udid))).ok()?;
        serde_json::from_slice(&record).ok()
    }

    /// The current holder of a device, if it is leased.
    pub fn holder(&self, udid: &str) -> Option<LeaseHolder> {
        let holder = self.record(udid);
        holder.filter(|_| !self.is_free(udid))
    }

    /// The holder of a device whose kr seems to be gone, while a command of it still runs.
    /// Certain once two looks say so ([`kr_process::Looks`]).
    pub fn without_kr(&self, udid: &str) -> Option<LeaseHolder> {
        // Before the look, see there.
        let holder = self.record(udid);
        holder.filter(|_| self.look(udid) == Seen::WithoutKr)
    }

    /// The processes that have the device since it was leased as `hold_id`. Empty if the system
    /// does not say.
    pub fn carriers(&self, udid: &str, hold_id: u64) -> Vec<Carrier> {
        kr_process::carriers(&self.path(udid), hold_id)
    }
}

/// A pool device reserved for one task and not touched yet. Dropping it frees the device.
#[derive(Debug)]
pub struct HeldDevice {
    device: PoolDevice,
    udid: String,
    left: Option<LeaseHolder>,
    failed: PathBuf,
    lock: Lock,
}

impl HeldDevice {
    pub fn udid(&self) -> &str {
        &self.udid
    }

    /// Whoever had it last, if that one did not shut it down.
    pub fn left(&self) -> Option<&LeaseHolder> {
        self.left.as_ref()
    }

    /// Shuts the device down (a crashed holder may have left it running), then boots it for
    /// `task`. If that fails, the device is shut down and freed. After a stop signal it is only
    /// freed.
    pub fn boot(self, simctl: &Simctl, project: Option<&str>, task: &str) -> Result<Lease> {
        if let Some(signal) = kr_exec::stop_signal() {
            bail!(
                "stopped by signal {signal} before {} was booted",
                self.device.name
            );
        }
        let booting = Instant::now();
        let holder = LeaseHolder {
            device: self.device.name.clone(),
            project: project.map(str::to_owned),
            task: task.to_owned(),
            pid: std::process::id(),
            hold_id: self.lock.hold_id(),
            started: Timestamp::now(),
            developer_dir: simctl.developer_dir.clone(),
        };
        self.lock.write_record(&serde_json::to_vec(&holder)?)?;
        let lock = self.lock.clone();
        let switch = Switch::new(simctl.clone(), self.udid.clone(), self.failed, lock)?;
        let mut lease = Lease {
            device: self.device,
            udid: self.udid,
            switch: Some(switch),
            lock: self.lock,
            boot: Duration::ZERO,
        };
        lease.switch.as_mut().expect("just set").reset()?;
        simctl.boot(&lease.udid)?;
        lease.boot = booting.elapsed();
        Ok(lease)
    }
}

/// A booted pool device reserved for one task. Shut down and freed on release or drop, and shut
/// down before that once kr gets a stop signal (ADR 0036 §3).
pub struct Lease {
    device: PoolDevice,
    udid: String,
    /// Until it is released.
    switch: Option<Switch>,
    lock: Lock,
    boot: Duration,
}

/// What came of giving a device back. One can fail without the other.
#[derive(Debug)]
pub struct Released {
    /// Whether the device is shut down, as far as kr asked after the last command was over.
    pub shutdown: Result<()>,
    /// When the device was freed. It stays held until this kr ends if a command started for
    /// it is not collected.
    pub freed: Result<Timestamp, Uncollected>,
}

impl Lease {
    /// How long the shutdown and the boot took, without any wait.
    pub fn boot(&self) -> Duration {
        self.boot
    }

    pub fn udid(&self) -> &str {
        &self.udid
    }

    pub fn name(&self) -> &str {
        &self.device.name
    }

    pub fn kind(&self) -> &str {
        &self.device.kind
    }

    /// To start commands with that use this device.
    pub fn lock(&self) -> &Lock {
        &self.lock
    }

    /// Shuts the device down and frees it.
    pub fn release(mut self) -> Released {
        let switch = self.switch.take().expect("released once");
        self.shut_down_and_free(switch)
    }

    fn shut_down_and_free(&self, switch: Switch) -> Released {
        let shutdown = switch.off();
        let freed = self.lock.release(|| {
            if shutdown.is_ok() {
                self.lock.remove_record();
            }
            Timestamp::now()
        });
        Released {
            shutdown,
            freed: freed.map(|at| at.expect("freed once")),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(switch) = self.switch.take() {
            self.shut_down_and_free(switch);
        }
    }
}

/// The devices of `pool` a lease of `kind` can take.
pub fn candidates<'p>(pool: &'p [PoolDevice], kind: &str) -> Vec<&'p PoolDevice> {
    pool.iter()
        .filter(|d| d.kind == kind && d.udid.is_some() && d.issue.is_none())
        .collect()
}

/// `<state>/sims`.
pub fn locks_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("sims")
}
