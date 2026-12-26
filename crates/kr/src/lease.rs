//! Leasing a pool simulator for `kr pool lease` and the lanes of `kr run`: what is asked
//! of the pool, the wait for a free device (told to the user and recorded apart from the
//! boot, #108), and the boot. [`crate::slots::take_with_device`] gets the device together
//! with its `sim` slot (ADR 0034).

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use kr_events::{Event, EventKind, RunId};
use kr_exec::Runner;
use kr_process::Lock;
use kr_resource::{Free, Resource, Wants};
use kr_sim::{DeviceLocks, HeldDevice, Lease, LeaseHolder, PoolDevice, Released, Simctl};
use serde_json::{Value, json};

use crate::output::warn;
use crate::without_kr::WithoutKr;
use crate::{Ctx, Loaded};

/// The task no longer needs the device it queues for (see [`Request::unneeded`]).
#[derive(Debug)]
pub struct Unneeded;

impl std::fmt::Display for Unneeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the work was done before a simulator was free")
    }
}

impl std::error::Error for Unneeded {}

/// Whether a task can have the device `udid` now. One that lately did not shut down is the last
/// choice (ADR 0036 §3).
pub fn is_free(locks: &DeviceLocks, udid: &str) -> Free {
    match (locks.is_free(udid), locks.failed_lately(udid)) {
        (false, _) => Free::No,
        (true, true) => Free::LastChoice,
        (true, false) => Free::Yes,
    }
}

/// Shuts down the simulators that earlier leases left on, and says so (ADR 0036 §4).
pub fn shut_down_left(
    ctx: &Ctx,
    loaded: &Loaded,
    runner: &Arc<dyn Runner>,
    run_id: RunId,
) -> Result<()> {
    let locks = DeviceLocks::new(kr_sim::locks_dir(&loaded.state_dir));
    for left in locks.shut_down_left(runner) {
        let (device, task) = (&left.lease.device, &left.lease.task);
        match left.shutdown {
            Ok(()) => {
                record_left(loaded, run_id, &left.udid, &left.lease)?;
                let text = match ctx.json {
                    true => json!({ "shut_down_left": {
                        "device": device, "udid": left.udid, "task": task,
                    }})
                    .to_string(),
                    false => format!("shut down {device}, which `{task}` had left on"),
                };
                // Not `eprintln!`: it panics when stderr is gone.
                let _ = writeln!(std::io::stderr(), "{text}");
            }
            // This kr was stopped, which says nothing about the device.
            Err(_) if kr_exec::stop_signal().is_some() => {}
            Err(e) => warn(format!("`{task}` left {device} on, and it stays on: {e:#}")),
        }
    }
    Ok(())
}

/// Records that `left`, the lease that had the device before, did not shut it down.
fn record_left(loaded: &Loaded, run_id: RunId, udid: &str, left: &LeaseHolder) -> Result<()> {
    loaded.events().append(&Event::now(
        run_id,
        loaded.project(),
        EventKind::SlotLeft,
        json!({
            "resource": "sim", "device": left.device, "udid": udid, "hold_id": left.hold_id,
            "project": left.project, "task": left.task, "pid": left.pid,
        }),
    ))
}

/// What a task asks of the pool: any device of a kind, or one device.
pub struct Request<'a> {
    kind: &'a str,
    /// `{by, value}` as `kr pool lease` was called; `None` for a lane of `kr run`.
    selection: Option<Value>,
    locks: &'a DeviceLocks,
    candidates: Vec<&'a PoolDevice>,
    /// Called when the task starts to wait for a device, and so no longer for a slot.
    pub on_wait: Option<Box<dyn Fn() + Send + 'a>>,
    /// Set from outside when the task should stop queueing; it then ends with
    /// [`Unneeded`].
    pub unneeded: Option<&'a AtomicBool>,
    /// The lane of a `kr run` that asks, for the event.
    pub lane: Option<usize>,
    announced: bool,
    recorded: bool,
}

impl<'a> Request<'a> {
    /// Fails if `pool` has no device that would do.
    pub fn new(
        kind: &'a str,
        selection: Option<Value>,
        pool: &'a [PoolDevice],
        locks: &'a DeviceLocks,
    ) -> Result<Self> {
        let candidates = kr_sim::candidates(pool, kind);
        if candidates.is_empty() {
            bail!("the pool has no usable {kind} simulator; run `kr pool sync` and `kr doctor`");
        }
        Ok(Self {
            kind,
            selection,
            locks,
            candidates,
            on_wait: None,
            unneeded: None,
            lane: None,
            announced: false,
            recorded: false,
        })
    }

    /// The one device that will do, if it was given by name or UDID.
    fn exact(&self) -> Option<&'a PoolDevice> {
        let by_kind = self.selection.as_ref().is_none_or(|s| s["by"] == "kind");
        self.candidates.first().copied().filter(|_| !by_kind)
    }

    pub fn kind(&self) -> &str {
        self.kind
    }

    pub fn wants(&self) -> Wants {
        Wants {
            any_of: self
                .candidates
                .iter()
                .filter_map(|d| d.udid.clone())
                .collect(),
            kind: self.kind.to_owned(),
            only: self.exact().map(|d| d.name.clone()),
        }
    }

    /// Looked up each time: a device can turn out to be bad while the task waits.
    pub fn is_free(&self, udid: &str) -> Free {
        is_free(self.locks, udid)
    }

    pub fn is_unneeded(&self) -> bool {
        self.unneeded.is_some_and(|u| u.load(Ordering::Relaxed))
    }

    /// Reserves the device `udid`, one of the candidates, if it is free.
    pub fn try_hold(&self, udid: &str) -> Result<Option<HeldDevice>> {
        let mut candidates = self.candidates.iter();
        match candidates.find(|d| d.udid.as_deref() == Some(udid)) {
            Some(device) => self.locks.try_hold(device),
            None => Ok(None),
        }
    }

    /// The devices this waits for that a command still has whose kr seems to be gone.
    pub fn without_kr(&self) -> Vec<WithoutKr<'_>> {
        let devices = self.candidates.iter().filter_map(|device| {
            let udid = device.udid.as_deref()?;
            let holder = self.locks.without_kr(udid)?;
            Some(WithoutKr {
                hold_id: holder.hold_id,
                task: holder.task,
                name: device.name.clone(),
                resource: Resource::Sim,
                fields: json!({ "device": device.name, "udid": udid }),
                carriers: Box::new(move || self.locks.carriers(udid, holder.hold_id)),
            })
        });
        devices.collect()
    }

    /// The device `held` for this request after waiting `waited` for it.
    pub fn granted(&self, held: HeldDevice, waited: Duration) -> Granted {
        Granted {
            held,
            waited,
            kind: self.kind.to_owned(),
            candidates: self.candidates.len(),
            selection: self.selection.clone(),
        }
    }

    /// Tells the user and the event log, once each, that the task waits for a device
    /// while a slot is free.
    pub fn waits(&mut self, ctx: &Ctx, loaded: &Loaded, run_id: RunId, task: &str) -> Result<()> {
        if self.recorded {
            return Ok(());
        }
        self.recorded = true;
        self.announce(ctx);
        if let Some(on_wait) = &self.on_wait {
            on_wait();
        }
        loaded.events().append(&Event::now(
            run_id,
            loaded.project(),
            EventKind::DeviceWait,
            json!({
                "resource": "sim", "task": task, "pid": std::process::id(),
                "kind": self.kind, "device": self.exact().map(|d| &d.name),
                "candidates": self.candidates.len(),
            }),
        ))
    }

    /// Records that the task left while it waited for a device, because it no longer
    /// needed one, if it had begun to wait.
    pub fn gave_up(&self, loaded: &Loaded, run_id: RunId, task: &str) -> Result<()> {
        if !self.recorded {
            return Ok(());
        }
        let device = self.exact().map(|d| d.name.as_str());
        record_unneeded(loaded, run_id, task, self.kind, device)
    }

    /// Says at once that the one device asked for is taken, before the task queues.
    pub fn announce_if_exact_is_taken(&mut self, ctx: &Ctx) {
        let taken = |d: &PoolDevice| d.udid.as_deref().is_some_and(|u| !self.locks.is_free(u));
        if self.exact().is_some_and(taken) {
            self.announce(ctx);
        }
    }

    /// Says once that no device that would do can be had now, and who has them.
    fn announce(&mut self, ctx: &Ctx) {
        if self.announced {
            return;
        }
        self.announced = true;
        let udid = |d: &PoolDevice| d.udid.clone().unwrap_or_default();
        let holder = |d: &PoolDevice| self.locks.holder(&udid(d));
        // Free but not to be had: an earlier waiter takes it with the next slot.
        let who = |d: &PoolDevice| {
            holder(d).map_or_else(
                || "an earlier waiter".to_owned(),
                |h: LeaseHolder| h.task.clone(),
            )
        };
        if ctx.json {
            let mut notice = json!({
                "waiting": "pool_device", "kind": self.kind, "selection": self.selection,
            });
            if let Some(d) = self.exact() {
                notice["device"] = json!(d.name);
                notice["udid"] = json!(udid(d));
                notice["holder"] = json!(holder(d));
            } else {
                notice["devices"] = self
                    .candidates
                    .iter()
                    .map(|d| json!({ "device": d.name, "udid": udid(d), "holder": holder(d) }))
                    .collect();
            }
            eprintln!("{notice}");
        } else if let Some(d) = self.exact() {
            eprintln!(
                "waiting for pool device {} ({}): held by {}; only this device was requested (see `kr queue sim`)",
                d.name,
                udid(d),
                who(d)
            );
        } else {
            let taken: Vec<String> = self
                .candidates
                .iter()
                .map(|d| format!("{} by {}", d.name, who(d)))
                .collect();
            eprintln!(
                "waiting for a `{}` pool device: all {} are taken ({}) (see `kr queue sim`)",
                self.kind,
                taken.len(),
                taken.join("; ")
            );
        }
    }
}

fn record_unneeded(
    loaded: &Loaded,
    run_id: RunId,
    task: &str,
    kind: &str,
    device: Option<&str>,
) -> Result<()> {
    loaded.events().append(&Event::now(
        run_id,
        loaded.project(),
        EventKind::DeviceUnneeded,
        json!({
            "resource": "sim", "task": task, "pid": std::process::id(),
            "kind": kind, "device": device,
        }),
    ))
}

/// A device reserved together with a `sim` slot, not booted yet. Dropping it frees the
/// device untouched.
#[derive(Debug)]
pub struct Granted {
    held: HeldDevice,
    waited: Duration,
    kind: String,
    candidates: usize,
    selection: Option<Value>,
}

impl Granted {
    /// Frees the device untouched: the work of `task`, a lane of `kr run`, was done
    /// before it could start.
    pub fn give_back(self, loaded: &Loaded, run_id: RunId, task: &str) -> Result<()> {
        if self.waited.is_zero() {
            return Ok(());
        }
        record_unneeded(loaded, run_id, task, &self.kind, None)
    }

    /// Boots the device for `task` in `slot` and records the lease.
    pub fn boot(
        self,
        loaded: &Loaded,
        run_id: RunId,
        simctl: &Simctl,
        task: &str,
        slot: u32,
    ) -> Result<Leased> {
        let left = self.held.left().cloned();
        let lease = self.held.boot(simctl, loaded.project(), task)?;
        if let Some(left) = left {
            record_left(loaded, run_id, lease.udid(), &left)?;
        }
        let mut fields = json!({
            "device": lease.name(), "udid": lease.udid(), "kind": self.kind, "task": task,
            "slot": slot, "candidates": self.candidates,
            "device_wait_ms": self.waited.as_millis() as u64,
            "boot_ms": lease.boot().as_millis() as u64,
        });
        if let Some(selection) = &self.selection {
            fields["selection"] = selection.clone();
        }
        loaded.events().append(&Event::now(
            run_id,
            loaded.project(),
            EventKind::SimLeased,
            fields,
        ))?;
        Ok(Leased {
            lease,
            since: Instant::now(),
            selection: self.selection,
        })
    }
}

/// A booted device of a task, until [`crate::slots::give_back`]. Dropping it shuts the device
/// down and frees it.
pub struct Leased {
    lease: Lease,
    since: Instant,
    selection: Option<Value>,
}

impl Leased {
    pub fn name(&self) -> &str {
        self.lease.name()
    }

    pub fn udid(&self) -> &str {
        self.lease.udid()
    }

    pub fn lock(&self) -> &Lock {
        self.lease.lock()
    }

    /// Shuts the device down and frees it. Also returns what the `sim_released` event says
    /// about it, and since when it was leased.
    pub(crate) fn release(self) -> (Released, Value, Instant) {
        let mut fields = json!({ "device": self.name(), "udid": self.udid() });
        if let Some(selection) = self.selection {
            fields["selection"] = selection;
        }
        (self.lease.release(), fields, self.since)
    }
}
