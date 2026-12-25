//! Leasing a pool simulator for `kr pool lease` and the lanes of `kr run`: the wait for
//! a free device, told to the user and recorded apart from the boot (#108).

use std::time::Duration;

use anyhow::Result;
use jiff::Timestamp;
use kr_events::{Event, EventKind, RunId};
use kr_sim::{Busy, DeviceLocks, Lease, LeaseHolder, PoolDevice, Simctl};
use serde_json::{Value, json};

use crate::slots::Taken;
use crate::{Ctx, Loaded};

const POLL: Duration = Duration::from_secs(2);

/// What a task asks of the pool: any device of a kind, or one device.
pub struct Request<'a> {
    pub kind: &'a str,
    /// `{by, value}` as `kr pool lease` was called; `None` for a lane of `kr run`.
    pub selection: Option<Value>,
    announced: bool,
}

impl<'a> Request<'a> {
    pub fn new(kind: &'a str, selection: Option<Value>) -> Self {
        Self {
            kind,
            selection,
            announced: false,
        }
    }

    /// True if only one device, given by name or UDID, will do.
    fn is_exact(&self) -> bool {
        self.selection.as_ref().is_some_and(|s| s["by"] != "kind")
    }

    /// Says once that every device that would do is taken, and by whom.
    pub fn announce(&mut self, ctx: &Ctx, busy: &[Busy]) {
        if self.announced {
            return;
        }
        self.announced = true;
        let udid = |d: &PoolDevice| d.udid.clone().unwrap_or_else(|| "missing".to_owned());
        let held_by = |h: &Option<LeaseHolder>| {
            h.as_ref()
                .map_or("unknown".to_owned(), |h| h.task.to_owned())
        };
        if ctx.json {
            let mut notice = json!({
                "waiting": "pool_device", "kind": self.kind, "selection": self.selection,
            });
            if let (true, [(device, holder)]) = (self.is_exact(), busy) {
                notice["device"] = json!(device.name);
                notice["udid"] = json!(udid(device));
                notice["holder"] = json!(holder);
            } else {
                notice["devices"] = busy
                    .iter()
                    .map(|(d, h)| json!({ "device": d.name, "udid": udid(d), "holder": h }))
                    .collect();
            }
            eprintln!("{notice}");
        } else if let (true, [(device, holder)]) = (self.is_exact(), busy) {
            eprintln!(
                "waiting for pool device {} ({}): held by {}; only this device was requested (see `kr queue sim`)",
                device.name,
                udid(device),
                held_by(holder)
            );
        } else {
            let who: Vec<String> = busy
                .iter()
                .map(|(d, h)| format!("{} by {}", d.name, held_by(h)))
                .collect();
            eprintln!(
                "waiting for a `{}` pool device: all {} are taken ({}) (see `kr queue sim`)",
                self.kind,
                busy.len(),
                who.join("; ")
            );
        }
    }
}

/// Leases and boots a device of `pool` for the task that holds `taken`. A wait for the
/// device is announced and written as `device_wait` when it starts; `sim_leased` has
/// how long it took, next to the boot.
#[allow(clippy::too_many_arguments)]
pub fn lease<'a>(
    ctx: &Ctx,
    loaded: &Loaded,
    run_id: RunId,
    simctl: &'a Simctl<'a>,
    locks: &DeviceLocks,
    pool: &[PoolDevice],
    mut request: Request,
    taken: &Taken,
) -> Result<Lease<'a>> {
    let holder = LeaseHolder {
        project: loaded.project().map(str::to_owned),
        task: taken.task.clone(),
        pid: std::process::id(),
        started: Timestamp::now(),
    };
    let log = loaded.events();
    let slot = taken.slot.index();
    let candidates = kr_sim::candidates(pool, request.kind).len();
    let mut waiting = false;
    let kind = request.kind;
    let lease =
        kr_sim::lease_with_wait_notice(simctl, locks, pool, kind, &holder, POLL, None, |busy| {
            if waiting {
                return;
            }
            waiting = true;
            request.announce(ctx, busy);
            let device = busy.first().filter(|_| request.is_exact());
            let event = Event::now(
                run_id,
                loaded.project(),
                EventKind::DeviceWait,
                json!({
                    "resource": "sim", "task": taken.task, "pid": holder.pid, "slot": slot,
                    "kind": kind, "device": device.map(|(d, _)| &d.name),
                    "candidates": candidates,
                }),
            );
            if let Err(e) = log.append(&event) {
                tracing::warn!("cannot record the wait for a device: {e:#}");
            }
        })?;
    let mut fields = json!({
        "device": lease.name(), "udid": lease.udid(), "kind": kind, "task": taken.task,
        "slot": slot, "candidates": candidates,
        "device_wait_ms": lease.waited().as_millis() as u64,
        "boot_ms": lease.boot().as_millis() as u64,
    });
    if let Some(selection) = &request.selection {
        fields["selection"] = selection.clone();
    }
    log.append(&Event::now(
        run_id,
        loaded.project(),
        EventKind::SimLeased,
        fields,
    ))?;
    Ok(lease)
}
