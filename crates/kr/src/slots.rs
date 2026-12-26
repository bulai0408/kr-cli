//! Taking and giving back resource slots, with queue events, a wait notice and the
//! load check. Every command that needs a slot goes through here.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use jiff::Timestamp;
use kr_events::{Event, EventKind, RunId};
use kr_exec::{Command, Runner};
use kr_resource::{Free, HELD_VAR, Held, Holder, Resource, Slot, Ticket, Turn};
use kr_sim::HeldDevice;
use serde_json::json;

use crate::commands::lock::Finished;
use crate::commands::{human_duration, queue};
use crate::hold::Reclaim;
use crate::lease::{self, Granted, Leased, Request, Unneeded};
use crate::output::warn;
use crate::without_kr::{self, Watch};
use crate::{Ctx, Loaded};

/// How long whoever waits for a slot or a device sleeps between two looks.
pub const POLL: Duration = Duration::from_millis(500);
const LOAD_POLL: Duration = Duration::from_secs(15);
/// From this estimated wait on, a waiter is told about a declared remote machine.
const REMOTE_HINT_AFTER: Duration = Duration::from_secs(5 * 60);

/// A slot taken for a task.
pub struct Taken {
    pub slot: Slot,
    /// This slot and those around this kr, for the commands that run under it.
    pub held: Held,
    pub task: String,
    pub started: Instant,
}

impl Taken {
    /// `cmd` as one that uses this slot.
    pub fn start_under(&self, cmd: Command) -> Command {
        let cmd = cmd.env(HELD_VAR, self.held.to_string());
        cmd.holding(std::slice::from_ref(self.slot.lock()))
    }
}

/// The slots this kr itself was started under.
pub fn around(ctx: &Ctx) -> Held {
    Held::parse(ctx.env_var(HELD_VAR).unwrap_or(""))
}

/// Queues for a slot of `res`, then (for `build` and `sim`) waits for the load to be
/// acceptable. Records queue_start, slot_acquired and load events.
pub fn take(
    ctx: &Ctx,
    loaded: &Loaded,
    runner: &Arc<dyn Runner>,
    run_id: RunId,
    res: Resource,
    task: &str,
) -> Result<Taken> {
    let capacity = loaded.capacity(res, runner.as_ref())?;
    take_in(
        ctx,
        loaded,
        runner,
        run_id,
        &loaded.pool(),
        res,
        capacity,
        task,
        None,
    )
    .map(|(taken, _)| taken)
}

/// Queues for a `sim` slot and a pool device that `request` would do with, and takes both
/// at once. While no such device is to be had, the task holds nothing and nobody waits
/// behind it; it keeps its place in the queue (ADR 0034).
pub fn take_with_device(
    ctx: &Ctx,
    loaded: &Loaded,
    runner: &Arc<dyn Runner>,
    run_id: RunId,
    task: &str,
    request: &mut Request<'_>,
) -> Result<(Taken, Granted)> {
    let capacity = loaded.capacity(Resource::Sim, runner.as_ref())?;
    let taken = take_in(
        ctx,
        loaded,
        runner,
        run_id,
        &loaded.pool(),
        Resource::Sim,
        capacity,
        task,
        Some(&mut *request),
    );
    if taken.as_ref().is_err_and(|e| e.is::<Unneeded>()) {
        request.gave_up(loaded, run_id, task)?;
    }
    let (taken, device) = taken?;
    Ok((taken, device.expect("a request gets its device")))
}

/// Takes a `sim` slot and a device that `request` would do with if both are spare: free,
/// with nobody queueing for a slot, nobody waiting for that device, and no load to wait for.
/// Never waits and never queues, and holds nothing when it returns `None` (ADR 0035 §3).
/// `lane` of the run is an extra one.
pub fn take_spare(
    ctx: &Ctx,
    loaded: &Loaded,
    runner: &Arc<dyn Runner>,
    run_id: RunId,
    task: &str,
    request: &Request<'_>,
    lane: usize,
) -> Result<Option<(Taken, Granted)>> {
    let res = Resource::Sim;
    let pool = loaded.pool();
    let capacity = loaded.capacity(res, runner.as_ref())?;
    if spare_device(&pool, capacity, request)?.is_none() {
        return Ok(None);
    }
    let policy = &loaded.config.machine.load;
    let Some(hw) = calm(runner.as_ref(), policy) else {
        return Ok(None);
    };
    let project = loaded.project();
    let holder = holder(ctx, loaded, task);
    let Some((slot, device)) = grab_spare(&pool, capacity, &holder, request, |_| {})? else {
        return Ok(None);
    };
    without_kr::record_left(loaded, run_id, &slot)?;
    loaded.events().append(&Event::now(
        run_id,
        project,
        EventKind::SlotAcquired,
        json!({
            "resource": res, "slot": slot.index(), "task": task, "waited_ms": 0,
            "load_sample": {
                "load": hw.load, "pressure": hw.pressure,
                "threshold": hw.load_threshold(policy.per_core),
            },
            "resumed_place": false, "device_wait_ms": 0,
            "kind": request.kind(), "lane": lane, "extra": true,
        }),
    ))?;
    let taken = Taken {
        held: around(ctx).and(&slot),
        slot,
        task: task.to_owned(),
        started: Instant::now(),
    };
    Ok(Some((taken, request.granted(device, Duration::ZERO))))
}

/// The state of the machine if it is known and no reason to wait.
fn calm(runner: &dyn Runner, policy: &kr_config::LoadCheck) -> Option<kr_machine::Hardware> {
    let hw = kr_machine::read_hardware(runner).ok()?;
    let waits = hw.must_wait(policy.block, policy.per_core).is_some();
    (!waits).then_some(hw)
}

/// A device that `request` would do with, free and claimed by nobody, while a slot is free
/// and nobody queues for one.
fn spare_device(
    pool: &kr_resource::Pool,
    capacity: u32,
    request: &Request<'_>,
) -> Result<Option<String>> {
    let status = pool.status(Resource::Sim, capacity)?;
    if status.holders.len() >= capacity as usize {
        return Ok(None);
    }
    let wants = request.wants().any_of.into_iter();
    let free = wants.map(|udid| (request.is_free(&udid), udid));
    let mut free: Vec<_> = free.filter(|(free, _)| *free != Free::No).collect();
    free.sort_by_key(|(free, _)| *free);
    for (_, udid) in free {
        if is_unclaimed(pool, capacity, &udid)? {
            return Ok(Some(udid));
        }
    }
    Ok(None)
}

/// What [`grab_spare`] has got; others can come in between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    HasDevice,
    HasBoth,
}

/// Whether nobody queues for a slot, and nobody who waits for a device would do with this one.
fn is_unclaimed(pool: &kr_resource::Pool, capacity: u32, udid: &str) -> Result<bool> {
    let claims = |w: &kr_resource::Waiter| {
        let wants = w.holder.wants.as_ref();
        wants.is_some_and(|wants| wants.any_of.iter().any(|other| other == udid))
    };
    Ok(pool.status(Resource::Sim, capacity)?.waiters.is_empty()
        && !pool.aside(Resource::Sim)?.iter().any(claims))
}

/// Takes a spare device and a slot, or neither. `at` hears of each step.
fn grab_spare(
    pool: &kr_resource::Pool,
    capacity: u32,
    holder: &Holder,
    request: &Request<'_>,
    mut at: impl FnMut(Step),
) -> Result<Option<(Slot, HeldDevice)>> {
    let Some(udid) = spare_device(pool, capacity, request)? else {
        return Ok(None);
    };
    let Some(device) = request.try_hold(&udid)? else {
        return Ok(None);
    };
    at(Step::HasDevice);
    let Some(slot) = pool.try_acquire(Resource::Sim, capacity, holder)? else {
        return Ok(None); // `device` is freed here
    };
    at(Step::HasBoth);
    // Whoever came since found less than there is, and waits: it goes first.
    Ok(is_unclaimed(pool, capacity, &udid)?.then_some((slot, device)))
}

/// Who asks for a slot for `task`.
fn holder(ctx: &Ctx, loaded: &Loaded, task: &str) -> Holder {
    Holder {
        project: loaded.project().map(str::to_owned),
        task: task.to_owned(),
        pid: std::process::id(),
        child_pid: None,
        hold_id: None,
        started: Timestamp::now(),
        worktree: Some(
            loaded
                .project_file
                .as_deref()
                .and_then(std::path::Path::parent)
                .map_or_else(|| ctx.cwd.clone(), std::path::Path::to_owned),
        ),
        limits: None,
        progress: None,
        wants: None,
    }
}

/// Queues for the one slot of the real device `udid`, like [`take`]: a test run on a
/// device is heavy work, so it also waits for the load.
pub fn take_device(
    ctx: &Ctx,
    loaded: &Loaded,
    runner: &Arc<dyn Runner>,
    run_id: RunId,
    udid: &str,
    task: &str,
) -> Result<Taken> {
    let pool = loaded.pool().device(udid);
    take_in(
        ctx,
        loaded,
        runner,
        run_id,
        &pool,
        Resource::Device,
        1,
        task,
        None,
    )
    .map(|(taken, _)| taken)
}

/// What [`try_take`] got.
enum Got {
    All(Box<(Slot, Option<HeldDevice>)>),
    /// It is the task's turn, but none of the devices that would do is to be had.
    NoDevice,
    NotYet,
}

/// Takes a slot, and with a `request` a device too, or nothing at all. Never waits.
fn try_take(
    pool: &kr_resource::Pool,
    ticket: &Ticket,
    capacity: u32,
    holder: &Holder,
    request: Option<&Request<'_>>,
) -> Result<Got> {
    let Some(request) = request else {
        return Ok(ticket
            .try_acquire(capacity)?
            .map_or(Got::NotYet, |slot| Got::All(Box::new((slot, None)))));
    };
    let udid = match ticket.turn(capacity, |udid| request.is_free(udid))? {
        Turn::Take(udid) => udid,
        Turn::NothingFree => return Ok(Got::NoDevice),
        Turn::NotYet => return Ok(Got::NotYet),
    };
    let Some(device) = request.try_hold(&udid)? else {
        return Ok(Got::NotYet); // taken a moment ago; look again
    };
    Ok(match pool.try_acquire(Resource::Sim, capacity, holder)? {
        Some(slot) => Got::All(Box::new((slot, Some(device)))),
        None => Got::NotYet, // `device` is freed here
    })
}

/// The ticket of a task, from its first look at the queue until it has its slot. After a
/// stop signal the place stays reserved, however the wait ends: the usual sender is an
/// agent's tool timeout, and the agent asks again soon (ADR 0027).
struct Place(Option<Ticket>);

impl Drop for Place {
    fn drop(&mut self) {
        if kr_exec::stop_signal().is_some()
            && let Some(ticket) = self.0.take()
        {
            ticket.leave_reservation();
        }
    }
}

/// Slots this kr could not give back ([`give_back`]). They stay taken until it ends, so waiting
/// for one of them here would never end either.
static KEPT: Mutex<Vec<(Resource, u32)>> = Mutex::new(Vec::new());

/// Fails if a waiter should leave the queue: a stop signal, its work is done, or this kr itself
/// has all the slots for good.
pub(crate) fn check_still_waiting(
    res: Resource,
    capacity: u32,
    request: Option<&Request<'_>>,
) -> Result<()> {
    if let Some(signal) = kr_exec::stop_signal() {
        bail!("stopped by signal {signal} while waiting for {res}");
    }
    let kept = KEPT.lock().unwrap().iter().filter(|k| k.0 == res).count();
    if kept >= capacity as usize {
        bail!("no {res} slot is left: earlier commands of this kr that used them cannot be ended");
    }
    if request.is_some_and(Request::is_unneeded) {
        return Err(Unneeded.into());
    }
    Ok(())
}

/// Whether this kr has shut down what others left on.
static CLEANED_UP: AtomicBool = AtomicBool::new(false);

#[allow(clippy::too_many_arguments)]
fn take_in(
    ctx: &Ctx,
    loaded: &Loaded,
    runner: &Arc<dyn Runner>,
    run_id: RunId,
    pool: &kr_resource::Pool,
    res: Resource,
    capacity: u32,
    task: &str,
    mut request: Option<&mut Request<'_>>,
) -> Result<(Taken, Option<Granted>)> {
    // Before there is anything to give back.
    kr_exec::catch_stop_signals()?;
    // Before it queues, never while it does: one that hangs would keep a free slot from whoever
    // is first. Only once, so that a later step of this kr does not wait for it either.
    if !CLEANED_UP.swap(true, Ordering::Relaxed) {
        lease::shut_down_left(ctx, loaded, runner, run_id)?;
    }
    let runner = runner.as_ref();
    let log = loaded.events();
    let project = loaded.project();
    let holder = Holder {
        wants: request.as_deref().map(Request::wants),
        ..holder(ctx, loaded, task)
    };
    log.append(&Event::now(
        run_id,
        project,
        EventKind::QueueStart,
        json!({ "resource": res, "task": task, "capacity": capacity, "git": crate::git_head::state(runner) }),
    ))?;
    let queued = Instant::now();
    let heavy = matches!(res, Resource::Build | Resource::Sim | Resource::Device);
    let policy = &loaded.config.machine.load;
    let max_wait = policy.max_wait.get();
    let mut resumed = false;
    let mut announced = false;
    let mut device_wait = Duration::ZERO;
    // Kept while the task waits for a device.
    let mut place = Place(None);
    let (slot, device, sample) = loop {
        // While the load is too high, hold no slot and claim no device: others may be
        // able to use them.
        if heavy {
            let mut held_up = || {
                if let Some(ticket) = &mut place.0 {
                    ticket.stop_claiming()?;
                }
                check_still_waiting(res, capacity, request.as_deref())
            };
            wait_for_load(ctx, loaded, runner, run_id, res, task, &mut held_up)?;
        }
        let ticket = match &mut place.0 {
            Some(ticket) => ticket,
            none => none.insert(pool.enqueue(res, &holder)?),
        };
        ticket.rejoin()?;
        resumed |= ticket.resumed();
        let mut watch = Watch::default();
        let got = loop {
            check_still_waiting(res, capacity, request.as_deref())?;
            match try_take(pool, ticket, capacity, &holder, request.as_deref())? {
                Got::NotYet => {}
                got => break got,
            }
            if !announced {
                announced = true;
                announce_wait(ctx, loaded, pool, res, capacity)?;
            }
            watch.look(
                ctx,
                loaded,
                run_id,
                task,
                without_kr::slots(pool, res, capacity)?,
            )?;
            std::thread::sleep(POLL);
        };
        let Got::All(taken) = got else {
            // Hold no slot while waiting for the device, so whoever has the device can
            // always finish.
            let since = Instant::now();
            let request = request
                .as_deref_mut()
                .expect("only a request needs a device");
            ticket.step_aside()?;
            request.waits(ctx, loaded, run_id, task)?;
            let mut watch = Watch::default();
            loop {
                check_still_waiting(res, capacity, Some(request))?;
                if ticket.pick(|udid| request.is_free(udid))?.is_some() {
                    break;
                }
                watch.look(ctx, loaded, run_id, task, request.without_kr())?;
                std::thread::sleep(POLL);
            }
            // At least what the events can show, so the lease is known to have waited.
            device_wait += since.elapsed().max(Duration::from_millis(1));
            continue;
        };
        place.0 = None;
        let (slot, device) = *taken;
        without_kr::record_left(loaded, run_id, &slot)?;
        if !heavy {
            break (slot, device, None);
        }
        // The load can rise while the task waits in the queue. Read it again now and
        // keep the reading this decision used, so a refusal can be checked later.
        let Ok(hw) = kr_machine::read_hardware(runner) else {
            break (slot, device, None);
        };
        let sample = json!({
            "load": hw.load,
            "pressure": hw.pressure,
            "threshold": hw.load_threshold(policy.per_core),
        });
        let Some(reason) = hw.must_wait(policy.block, policy.per_core) else {
            break (slot, device, Some(sample));
        };
        if queued.elapsed() >= max_wait {
            eprintln!("{reason} after the wait for {res}; going ahead");
            break (slot, device, Some(sample));
        }
        // Give the slot back instead of holding it while the load falls, then queue again.
        log.append(&Event::now(
            run_id,
            project,
            EventKind::LoadWait,
            json!({
                "resource": res, "after_slot": true, "sample": sample, "reason": reason,
                "task": task, "pid": holder.pid, "threshold": hw.load_threshold(policy.per_core),
                "max_wait_seconds": max_wait.saturating_sub(queued.elapsed()).as_secs(),
            }),
        ))?;
        if ctx.json {
            eprintln!(
                "{}",
                json!({ "load_wait": res, "after_slot": true, "reason": reason })
            );
        } else {
            eprintln!("{reason} after the wait for {res}; giving the slot back and queueing again");
        }
        suggest_remote(ctx, loaded);
        drop(device);
        drop(slot);
    };
    let mut fields = json!({ "resource": res, "slot": slot.index(), "task": task, "waited_ms": queued.elapsed().as_millis() as u64, "load_sample": sample, "resumed_place": resumed });
    if let Some(request) = &request {
        fields["kind"] = json!(request.kind());
        if let Some(lane) = request.lane {
            fields["lane"] = json!(lane);
            fields["extra"] = json!(false);
        }
    }
    let granted = request
        .zip(device)
        .map(|(request, held)| request.granted(held, device_wait));
    if granted.is_some() {
        fields["device_wait_ms"] = json!(device_wait.as_millis() as u64);
    }
    log.append(&Event::now(
        run_id,
        project,
        EventKind::SlotAcquired,
        fields,
    ))?;
    let taken = Taken {
        held: around(ctx).and(&slot),
        slot,
        task: task.to_owned(),
        started: Instant::now(),
    };
    Ok((taken, granted))
}

/// How the use of a slot ended, for its events.
pub struct End {
    exit_code: Option<i32>,
    /// More for the `slot_released` event (an object).
    more: serde_json::Value,
    reclaimed: Option<Reclaim>,
}

impl End {
    pub fn exit(code: Option<i32>) -> Self {
        Self {
            exit_code: code,
            more: json!({}),
            reclaimed: None,
        }
    }

    pub fn ok(ok: bool) -> Self {
        Self::exit(Some(i32::from(!ok)))
    }

    /// As the command ended, if kr could run it.
    pub fn of(command: &Result<Finished>) -> Self {
        let ended = command.as_ref().ok();
        Self {
            reclaimed: ended.and_then(|f| f.reclaimed),
            ..Self::exit(ended.map(|f| f.code))
        }
    }

    pub fn with(mut self, field: &str, value: serde_json::Value) -> Self {
        self.more[field] = value;
        self
    }
}

/// Gives back what a task has: its device, if it leased one, and then its slot. Whatever fails
/// does not keep the rest from being done (ADR 0036 §2):
///
/// 1. The device is shut down and freed. That it could not be shut down is an error.
/// 2. The slot is given back.
/// 3. The events are recorded, with the times just before others could have the device and the
///    slot. If that fails, kr only says so.
///
/// Neither goes back while a command that used it is not collected. That is an error too, and
/// there is no event for what did not happen.
pub fn give_back(
    ctx: &Ctx,
    loaded: &Loaded,
    run_id: RunId,
    taken: Taken,
    leased: Option<Leased>,
    end: End,
) -> Result<()> {
    let (res, index) = (taken.slot.resource(), taken.slot.index());
    let holder = taken.slot.holder().clone();

    let device = leased.map(Leased::release);
    let slot = taken.slot.give_back();

    let event = |at, kind, fields| Event::at(at, run_id, loaded.project(), kind, fields);
    let record = |event: Event| {
        if let Err(e) = loaded.events().append(&event) {
            warn(format!("{e:#}; {:?} is not on record", event.kind));
        }
    };
    let mut kept = Vec::new();
    let mut shutdown = Ok(());
    if let Some((released, mut fields, since)) = device {
        shutdown = released.shutdown;
        match released.freed {
            Ok(at) => {
                fields["held_ms"] = json!(held_ms(since, at));
                record(event(at, EventKind::SimReleased, fields));
            }
            Err(why) => kept.push((fields["device"].as_str().unwrap_or("").to_owned(), why)),
        }
    }
    match slot {
        Ok(at) => {
            let mut fields = end.more;
            fields["resource"] = json!(res);
            fields["slot"] = json!(index);
            fields["task"] = json!(taken.task);
            fields["held_ms"] = json!(held_ms(taken.started, at));
            fields["exit_code"] = json!(end.exit_code);
            if let Some(r) = &end.reclaimed {
                fields["reclaimed"] = json!(r.over.reason.as_str());
            }
            record(event(at, EventKind::SlotReleased, fields));
            if let Some(r) = &end.reclaimed {
                let fields = crate::hold::fields(res, index, &holder, r);
                record(event(
                    Timestamp::now(),
                    EventKind::SlotReclaimed,
                    fields.clone(),
                ));
                crate::hold::tell(ctx, fields);
            }
        }
        Err(why) => {
            KEPT.lock().unwrap().push((res, index));
            kept.push((format!("{res} slot {index}"), why));
        }
    }
    if let Some((_, why)) = kept.last() {
        let what: Vec<&str> = kept.iter().map(|k| k.0.as_str()).collect();
        bail!(
            "kr cannot give {} back while it runs: {why}",
            what.join(" and ")
        );
    }
    shutdown
}

/// How long something was held that was taken at `since` and went back at `at`, a moment ago.
fn held_ms(since: Instant, at: Timestamp) -> u64 {
    let ago = Timestamp::now().duration_since(at).unsigned_abs();
    since.elapsed().saturating_sub(ago).as_millis() as u64
}

/// What holds the machine now (ADR 0010): `build` and `sim` slots held by any project.
pub fn concurrency(loaded: &Loaded) -> serde_json::Value {
    let pool = loaded.pool();
    let held = |res| pool.status(res, 0).map_or(0, |s| s.holders.len());
    json!({
        "build": held(Resource::Build),
        "sim": held(Resource::Sim),
    })
}

/// Waits before taking locks while the machine is overloaded, and records it. Calls
/// `held_up` over and over while it has to wait; an error from it ends the wait.
#[allow(clippy::too_many_arguments)]
fn wait_for_load(
    ctx: &Ctx,
    loaded: &Loaded,
    runner: &dyn Runner,
    run_id: RunId,
    res: Resource,
    task: &str,
    held_up: &mut dyn FnMut() -> Result<()>,
) -> Result<()> {
    let log = loaded.events();
    let project = loaded.project();
    let max_wait = loaded.config.machine.load.max_wait.get();
    let (mut first, mut gave_up) = (true, false);
    let policy = &loaded.config.machine.load;
    let per_core = policy.per_core;
    let wait = kr_machine::wait_for_load(
        runner,
        policy.block,
        per_core,
        LOAD_POLL,
        max_wait,
        |hw| {
            if !first {
                return;
            }
            first = false;
            let reason = hw.must_wait(policy.block, per_core).unwrap_or_default();
            let _ = log.append(&Event::now(
                run_id,
                project,
                EventKind::LoadWait,
                json!({
                    "resource": res, "load": hw.load, "pressure": hw.pressure, "reason": reason,
                    "after_slot": false, "task": task, "pid": std::process::id(),
                    "threshold": hw.load_threshold(per_core), "max_wait_seconds": max_wait.as_secs(),
                }),
            ));
            if ctx.json {
                eprintln!("{}", json!({ "load_wait": res, "reason": reason }));
            } else {
                eprintln!("waiting before {res} work: {reason}");
            }
            suggest_remote(ctx, loaded);
        },
        || {
            let go_on = held_up();
            gave_up = go_on.is_err();
            go_on
        },
    );
    let wait = match wait {
        Ok(wait) => wait,
        Err(e) if gave_up => return Err(e),
        // Not knowing the load is no reason to hold work back.
        Err(e) => {
            tracing::warn!("cannot read the machine load ({e:#}); going ahead");
            return Ok(());
        }
    };
    if wait.checks > 1 {
        log.append(&Event::now(
            run_id,
            project,
            EventKind::LoadOk,
            json!({ "resource": res, "task": task, "waited_ms": wait.waited.as_millis() as u64, "checks": wait.checks, "timed_out": wait.timed_out }),
        ))?;
        if wait.timed_out {
            eprintln!(
                "load still high after {}; going ahead",
                human_duration(wait.waited)
            );
        }
    }
    Ok(())
}

fn remote_hint(loaded: &Loaded) -> Option<String> {
    let name = loaded.config.machine.remotes.keys().next()?;
    Some(format!(
        "consider running on a remote machine: kr run --remote {name}"
    ))
}

fn suggest_remote(ctx: &Ctx, loaded: &Loaded) {
    if let Some(hint) = remote_hint(loaded) {
        if ctx.json {
            eprintln!("{}", json!({ "hint": hint }));
        } else {
            eprintln!("{hint}");
        }
    }
}

fn announce_wait(
    ctx: &Ctx,
    loaded: &Loaded,
    pool: &kr_resource::Pool,
    res: Resource,
    capacity: u32,
) -> Result<()> {
    let status = pool.status(res, capacity)?;
    let me = std::process::id();
    let position = status
        .waiters
        .iter()
        .position(|w| w.holder.pid == me)
        .unwrap_or(0);
    let eta = queue::estimates(
        &status,
        queue::avg_hold(&loaded.events(), res),
        Timestamp::now(),
    )
    .get(position)
    .copied()
    .flatten();
    let hint = eta
        .filter(|d| *d >= REMOTE_HINT_AFTER)
        .and_then(|_| remote_hint(loaded));
    if ctx.json {
        let mut notice = json!({ "waiting": res, "ahead": position, "holders": status.holders.len(), "eta_seconds": eta.map(|d| d.as_secs()) });
        if let Some(hint) = hint {
            notice["hint"] = json!(hint);
        }
        eprintln!("{notice}");
    } else {
        let eta = eta.map_or_else(
            || "unknown".to_owned(),
            |d| format!("~{}", human_duration(d)),
        );
        eprintln!(
            "waiting for {res}: {}/{capacity} busy, {position} ahead, eta {eta} (see `kr queue {res}`){}",
            status.holders.len(),
            hint.map(|h| format!("\n{h}")).unwrap_or_default()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use kr_resource::{Pool, Wants};
    use kr_sim::{DeviceLocks, PoolDevice};

    use super::*;

    fn device(n: usize) -> PoolDevice {
        PoolDevice {
            kind: "default".into(),
            name: format!("Verify-{n}"),
            device_type: String::new(),
            runtime: String::new(),
            runtime_id: None,
            udid: Some(format!("udid-{n}")),
            state: None,
            issue: None,
        }
    }

    fn holder(task: &str, wants: &[&str]) -> Holder {
        let any_of: Vec<String> = wants.iter().map(|u| (*u).to_owned()).collect();
        Holder {
            project: None,
            task: task.into(),
            pid: std::process::id(),
            child_pid: None,
            hold_id: None,
            started: Timestamp::now(),
            worktree: None,
            limits: None,
            progress: None,
            wants: (!any_of.is_empty()).then(|| Wants {
                any_of,
                kind: "default".into(),
                only: None,
            }),
        }
    }

    #[test]
    fn a_kr_cleans_up_only_before_its_first_slot() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("repo/.git")).unwrap();
        let ctx = Ctx {
            cwd: home.path().join("repo"),
            env: [
                ("HOME", home.path().to_str().unwrap()),
                ("KR_RESOURCES__LIGHT", "1"),
                ("KR_RESOURCES__BUILD", "1"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .to_vec(),
            json: false,
        };
        let loaded = ctx.load().unwrap();
        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let shutdown = fixtures.join("simctl/shutdown.json");
        let mut shutdown = kr_exec::read_recording(&shutdown).unwrap();
        *shutdown.args.last_mut().unwrap() = "udid-1".into();
        let runner: Arc<dyn Runner> = Arc::new(kr_exec::ReplayRunner::new(vec![shutdown]));
        let take = |res| take(&ctx, &loaded, &runner, RunId::new(), res, "mine").unwrap();
        drop(take(Resource::Light));
        // One of its next steps would have to wait for this.
        let sims = kr_sim::locks_dir(&loaded.state_dir);
        std::fs::create_dir_all(&sims).unwrap();
        let left = r#"{"device":"Verify-1","project":null,"task":"left","pid":1000000,
            "hold_id":7,"started":"2026-12-26T00:00:00Z"}"#;
        std::fs::write(sims.join("udid-1.json"), left).unwrap();
        drop(take(Resource::Light));
        drop(take(Resource::Build));
        assert!(sims.join("udid-1.json").exists());
        // It could have.
        lease::shut_down_left(&ctx, &loaded, &runner, RunId::new()).unwrap();
        assert!(!sims.join("udid-1.json").exists());
    }

    /// Two devices and `capacity` slots. Says which device is grabbed while `others` do what
    /// they do: before, and `meanwhile` at the step `when`.
    fn grabbed(
        capacity: u32,
        before: impl FnOnce(&Pool, &DeviceLocks) -> Box<dyn std::any::Any>,
        when: Step,
        meanwhile: impl Fn(&Pool) -> Box<dyn std::any::Any>,
    ) -> Option<String> {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path().join("resources"));
        let locks = DeviceLocks::new(dir.path().join("devices"));
        let devices = [device(1), device(2)];
        let _others = before(&pool, &locks);
        let udids = ["udid-1", "udid-2"];
        let was_free = udids.map(|u| locks.is_free(u));
        let request = Request::new("default", None, &devices, &locks).unwrap();
        let mut late = None;
        let me = holder("run (extra lane 2)", &[]);
        let got = grab_spare(&pool, capacity, &me, &request, |step| {
            if step == when {
                late = Some(meanwhile(&pool));
            }
        });
        let got = got.unwrap().map(|(_slot, device)| device.udid().to_owned());
        if got.is_none() {
            // Nothing is left held.
            let mine = pool.status(Resource::Sim, capacity).unwrap().holders;
            let mine = mine.iter().filter_map(|h| h.holder.as_ref());
            assert!(!mine.into_iter().any(|h| h.task == me.task));
            assert_eq!(udids.map(|u| locks.is_free(u)), was_free);
        }
        got
    }

    fn nobody(_: &Pool) -> Box<dyn std::any::Any> {
        Box::new(())
    }

    #[test]
    fn an_extra_lane_takes_only_what_nobody_wants() {
        let sim = Resource::Sim;
        let first = |pool: &Pool, _: &DeviceLocks| nobody(pool);
        assert_eq!(
            grabbed(2, first, Step::HasBoth, nobody).as_deref(),
            Some("udid-1")
        );
        // A device in use is not free, and one that somebody waits for is not spare.
        let taken = |_: &Pool, locks: &DeviceLocks| -> Box<dyn std::any::Any> {
            Box::new(locks.try_hold(&device(1)).unwrap().unwrap())
        };
        assert_eq!(
            grabbed(2, taken, Step::HasBoth, nobody).as_deref(),
            Some("udid-2")
        );
        let claimed = |any_of: &'static [&'static str]| {
            move |pool: &Pool, _: &DeviceLocks| -> Box<dyn std::any::Any> {
                let mut ticket = pool.enqueue(sim, &holder("waits", any_of)).unwrap();
                ticket.step_aside().unwrap();
                Box::new(ticket)
            }
        };
        assert_eq!(
            grabbed(2, claimed(&["udid-1"]), Step::HasBoth, nobody).as_deref(),
            Some("udid-2")
        );
        assert_eq!(
            grabbed(2, claimed(&["udid-1", "udid-2"]), Step::HasBoth, nobody),
            None
        );
        // Somebody queues for a slot, though one is free; or none is.
        let queues = |pool: &Pool, _: &DeviceLocks| -> Box<dyn std::any::Any> {
            Box::new(pool.enqueue(sim, &holder("queues", &[])).unwrap())
        };
        assert_eq!(grabbed(2, queues, Step::HasBoth, nobody), None);
        let full = |pool: &Pool, _: &DeviceLocks| -> Box<dyn std::any::Any> {
            Box::new(pool.try_acquire(sim, 1, &holder("other", &[])).unwrap())
        };
        assert_eq!(grabbed(1, full, Step::HasBoth, nobody), None);
    }

    #[test]
    fn a_lane_is_wanted_until_enough_is_being_given_back() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let sim = Resource::Sim;
        let lanes: Vec<Slot> = (0..3)
            .map(|_| {
                let slot = pool.try_acquire(sim, 3, &holder("run", &[]));
                slot.unwrap().unwrap()
            })
            .collect();
        let wanted = |capacity, coming: &[&str], free: &[&str]| {
            let coming: Vec<String> = coming.iter().map(|u| (*u).to_owned()).collect();
            let is_free = |u: &str| match free.contains(&u) {
                true => Free::Yes,
                false => Free::No,
            };
            let wanted = pool.is_wanted(sim, capacity, "udid-1", &coming, is_free);
            wanted.unwrap()
        };
        assert!(!wanted(3, &[], &[]), "nobody waits");
        let ticket = pool.enqueue(sim, &holder("queues", &[])).unwrap();
        assert!(wanted(3, &[], &[]), "no slot is free");
        assert!(!wanted(4, &[], &[]), "it takes the other slot");
        assert!(!wanted(3, &["udid-2"], &[]), "one is on its way");
        let second = pool.enqueue(sim, &holder("queues too", &[])).unwrap();
        assert!(wanted(3, &["udid-2"], &[]), "not for both");
        drop((ticket, second));
        // One that waits for a device, though slots are free.
        let mut ticket = pool
            .enqueue(sim, &holder("waits", &["udid-1", "udid-2"]))
            .unwrap();
        ticket.step_aside().unwrap();
        assert!(wanted(8, &[], &[]));
        assert!(!wanted(8, &[], &["udid-2"]), "it takes the other device");
        assert!(!wanted(8, &["udid-2"], &[]), "it is on its way");
        assert!(wanted(8, &["udid-3"], &[]), "that is of no use to it");
        ticket.stop_claiming().unwrap();
        assert!(!wanted(8, &[], &[]), "something else holds it up");
        drop(lanes);
    }

    #[test]
    fn an_extra_lane_starts_only_on_a_machine_that_is_known_to_be_calm() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures");
        let calm_one = kr_exec::read_recording(&root.join("run/gate-default/002-sysctl.json"));
        let calm_one = calm_one.unwrap();
        let mut critical = calm_one.clone();
        critical.stdout = calm_one
            .stdout
            .replace("pressure_level: 1", "pressure_level: 4");
        assert_ne!(critical.stdout, calm_one.stdout);
        let is_calm = |recs: Vec<kr_exec::Recording>| {
            let runner = kr_exec::ReplayRunner::new(recs);
            calm(&runner, &kr_config::LoadCheck::default()).is_some()
        };
        assert!(is_calm(vec![calm_one]));
        assert!(!is_calm(vec![critical]));
        assert!(!is_calm(Vec::new()), "nobody can say");
    }

    #[test]
    fn an_extra_lane_gives_back_at_once_what_somebody_came_for_meanwhile() {
        let first = |pool: &Pool, _: &DeviceLocks| nobody(pool);
        let queues = |pool: &Pool| -> Box<dyn std::any::Any> {
            Box::new(pool.enqueue(Resource::Sim, &holder("came", &[])).unwrap())
        };
        assert_eq!(grabbed(1, first, Step::HasBoth, queues), None);
        let claims = |pool: &Pool| -> Box<dyn std::any::Any> {
            let mut ticket = pool
                .enqueue(Resource::Sim, &holder("came", &["udid-1"]))
                .unwrap();
            ticket.step_aside().unwrap();
            Box::new(ticket)
        };
        assert_eq!(grabbed(2, first, Step::HasBoth, claims), None);
        // The last slot goes to somebody else once it has the device.
        let takes = |pool: &Pool| -> Box<dyn std::any::Any> {
            let slot = pool.try_acquire(Resource::Sim, 1, &holder("other", &[]));
            Box::new(slot.unwrap().unwrap())
        };
        assert_eq!(grabbed(1, first, Step::HasDevice, takes), None);
    }
}
