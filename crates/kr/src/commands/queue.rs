use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use clap::Args;
use jiff::Timestamp;
use kr_events::{Event, EventKind, EventLog};
use kr_process::{Carrier, Looks};
use kr_resource::hold::no_progress_for;
use kr_resource::{Holder, Pool, Resource, Status, estimate_waits};
use serde_json::{Value, json};

use super::{human_duration, resource_parser};
use crate::Ctx;
use crate::hold::SUSPECT_AFTER;

#[derive(Debug, Args)]
pub struct QueueArgs {
    /// Resources to show (build, sim, light). Default: all.
    #[arg(value_parser = resource_parser())]
    resources: Vec<Resource>,
}

/// How many recent releases the average hold time is taken from.
const HISTORY: usize = 20;
/// Between two looks at a slot that seems to have lost its kr ([`Looks`]).
const LOOK_AGAIN: Duration = Duration::from_millis(100);

pub fn run(ctx: &Ctx, args: QueueArgs) -> Result<ExitCode> {
    let loaded = ctx.load()?;
    let pool = loaded.pool();
    let log = loaded.events();
    let resources = if args.resources.is_empty() {
        Resource::ALL.to_vec()
    } else {
        args.resources
    };
    let now = Timestamp::now();
    let runner = ctx.runner()?;
    let events = log.read_since(Timestamp::UNIX_EPOCH)?;
    let load_waits = load_waits(&events);
    let hardware = if load_waits.iter().any(|e| {
        resources
            .iter()
            .any(|res| e.fields["resource"] == res.as_str())
    }) {
        kr_machine::read_hardware(runner.as_ref()).ok()
    } else {
        None
    };
    let mut views = Vec::new();
    for res in resources {
        let capacity = loaded.capacity(res, runner.as_ref())?;
        let (status, orphans) = status_and_orphans(&pool, res, capacity)?;
        let mut v = view(&status, &orphans, avg_hold(&log, res), now);
        v["device_waiters"] = pool
            .aside(res)?
            .iter()
            .map(|w| device_waiter(&w.holder, now))
            .collect();
        v["load_waiters"] = json!(
            load_waits
                .iter()
                .filter(|e| e.fields["resource"] == res.as_str())
                .map(|e| {
                    let waited = since(now, e.ts).as_secs();
                    json!({
                        "project": e.project,
                        "task": e.fields["task"],
                        "pid": e.fields["pid"],
                        "waited_seconds": waited,
                        "load": hardware.as_ref().map(|hw| hw.load),
                        "pressure": hardware.as_ref().map(|hw| hw.pressure),
                        "threshold": e.fields["threshold"],
                        "max_wait_remaining_seconds": e.fields["max_wait_seconds"]
                            .as_u64().map(|limit| limit.saturating_sub(waited)),
                    })
                })
                .collect::<Vec<_>>()
        );
        views.push(v);
    }

    if ctx.json {
        crate::output::print_json(&json!({ "resources": views }))?;
    } else {
        for v in &views {
            print_human(v);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The slots whose kr is gone while a command still has them, and which processes that are.
type Orphans = BTreeMap<u32, Vec<Carrier>>;

fn status_and_orphans(pool: &Pool, res: Resource, capacity: u32) -> Result<(Status, Orphans)> {
    let look = |looks: &mut Looks| -> Result<_> {
        let status = pool.status(res, capacity)?;
        let without_kr = status.holders.iter().filter_map(|h| h.without_kr).collect();
        let certain = looks.again(without_kr);
        Ok((status, certain))
    };
    let mut looks = Looks::default();
    let (mut status, mut certain) = look(&mut looks)?;
    if status.holders.iter().any(|h| h.without_kr.is_some()) {
        std::thread::sleep(LOOK_AGAIN);
        (status, certain) = look(&mut looks)?;
    }
    let orphans = status.holders.iter().filter_map(|h| {
        let hold_id = h.without_kr.filter(|id| certain.contains(id))?;
        Some((h.slot, pool.carriers(res, h.slot, hold_id)))
    });
    let orphans = orphans.collect();
    Ok((status, orphans))
}

/// Replay transitions per task; another lane's slot must not hide a waiting task.
fn load_waits(events: &[Event]) -> Vec<&Event> {
    let mut pending = BTreeMap::new();
    for event in events {
        if matches!(event.kind, EventKind::RunEnd | EventKind::RunAborted) {
            pending.retain(|(run, _, _), _| *run != event.run_id);
            continue;
        }
        let Some(resource) = event.fields["resource"].as_str() else {
            continue;
        };
        let key = (
            event.run_id,
            resource,
            event.fields["task"].as_str().unwrap_or_default(),
        );
        match event.kind {
            EventKind::LoadWait => {
                pending.insert(key, event);
            }
            EventKind::QueueStart | EventKind::LoadOk | EventKind::SlotAcquired => {
                pending.remove(&key);
            }
            _ => {}
        }
    }
    let mut waits: Vec<_> = pending.into_values().filter(|e| alive(e)).collect();
    waits.sort_by_key(|e| e.ts);
    waits
}

/// A task that waits for a device and no longer for a slot (ADR 0034).
fn device_waiter(holder: &Holder, now: Timestamp) -> Value {
    let wants = holder.wants.as_ref();
    json!({
        "project": holder.project,
        "task": holder.task,
        "pid": holder.pid,
        "kind": wants.map(|w| &w.kind),
        "device": wants.and_then(|w| w.only.as_ref()),
        "waited_seconds": since(now, holder.started).as_secs(),
    })
}

/// Whether the kr that wrote `event` (its `pid`) still runs.
fn alive(event: &Event) -> bool {
    let Some(pid) = event.fields["pid"]
        .as_u64()
        .and_then(|pid| libc::pid_t::try_from(pid).ok())
        .filter(|pid| *pid > 0)
    else {
        return false;
    };
    // SAFETY: plain kill(2).
    #[expect(
        clippy::disallowed_methods,
        reason = "signal 0 only tests existence/permission; it sends no signal"
    )]
    let is_there = unsafe { libc::kill(pid, 0) == 0 };
    is_there || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Mean hold time of the last releases of `res` in the past 7 days.
pub fn avg_hold(log: &EventLog, res: Resource) -> Option<Duration> {
    let since = Timestamp::now() - jiff::SignedDuration::from_hours(24 * 7);
    let events = log.read_since(since).ok()?;
    let held: Vec<u64> = events
        .iter()
        .filter(|e| e.kind == EventKind::SlotReleased && e.fields["resource"] == res.as_str())
        .filter_map(|e| e.fields["held_ms"].as_u64())
        .collect();
    let recent = &held[held.len().saturating_sub(HISTORY)..];
    if recent.is_empty() {
        return None;
    }
    Some(Duration::from_millis(
        recent.iter().sum::<u64>() / recent.len() as u64,
    ))
}

fn since(now: Timestamp, then: Timestamp) -> Duration {
    Duration::try_from(now.duration_since(then)).unwrap_or_default()
}

/// Expected waits for the waiters of `status`, if there is history.
pub fn estimates(status: &Status, avg: Option<Duration>, now: Timestamp) -> Vec<Option<Duration>> {
    let Some(avg) = avg else {
        return vec![None; status.waiters.len()];
    };
    let held_for: Vec<Duration> = status
        .holders
        .iter()
        .map(|h| {
            h.holder
                .as_ref()
                .map_or(Duration::ZERO, |h| since(now, h.started))
        })
        .collect();
    estimate_waits(avg, status.capacity, &held_for, status.waiters.len())
        .into_iter()
        .map(Some)
        .collect()
}

fn view(status: &Status, orphans: &Orphans, avg: Option<Duration>, now: Timestamp) -> Value {
    let holders: Vec<Value> = status
        .holders
        .iter()
        .map(|h| {
            let orphan = orphans.get(&h.slot);
            let mut v = json!({ "slot": h.slot, "orphan": orphan.is_some() });
            if let Some(processes) = orphan {
                let processes = processes.iter();
                v["processes"] = processes
                    .map(|p| json!({ "pid": p.pid(), "name": p.name() }))
                    .collect();
            }
            if let Some(holder) = &h.holder {
                v["project"] = json!(holder.project);
                v["task"] = json!(holder.task);
                v["pid"] = json!(holder.pid);
                v["child_pid"] = json!(holder.child_pid);
                v["started"] = json!(holder.started);
                v["held_seconds"] = json!(since(now, holder.started).as_secs());
                let limits = holder.limits.unwrap_or_default();
                v["stall_after_seconds"] = json!(limits.stall_after_secs);
                v["max_hold_seconds"] = json!(limits.max_hold_secs);
                // Judged against a fresh sample: a holder writes at most every 5 s, and
                // nobody writes the record of an orphan. The ID of its command may be somebody
                // else's by now, unless that still has the slot.
                let is_its = |pid: &u32| orphan.is_none_or(|o| o.iter().any(|p| p.pid() == *pid));
                let still = holder.progress.as_ref().map(|p| {
                    let sample = holder
                        .child_pid
                        .filter(is_its)
                        .and_then(|pgid| kr_process::sample(pgid, Some(&p.sample)));
                    no_progress_for(p, sample.as_ref(), now, limits.min_cpu())
                });
                v["no_progress_seconds"] = json!(still.map(|d| d.as_secs()));
                v["suspected_stall"] = json!(still.is_some_and(|d| suspected(d, &limits)));
            }
            v
        })
        .collect();
    let waiters: Vec<Value> = status
        .waiters
        .iter()
        .zip(estimates(status, avg, now))
        .map(|(w, eta)| {
            json!({
                "project": w.holder.project,
                "task": w.holder.task,
                "pid": w.holder.pid,
                "enqueued": w.holder.started,
                "waited_seconds": since(now, w.holder.started).as_secs(),
                "eta_seconds": eta.map(|d| d.as_secs()),
            })
        })
        .collect();
    json!({
        "resource": status.resource,
        "capacity": status.capacity,
        "avg_hold_seconds": avg.map(|d| d.as_secs()),
        "holders": holders,
        "waiters": waiters,
    })
}

/// Still for [`SUSPECT_AFTER`], or for half the stall limit when that is shorter.
fn suspected(still: Duration, limits: &kr_resource::hold::Limits) -> bool {
    let half = limits
        .stall_after_secs
        .map_or(SUSPECT_AFTER, |s| Duration::from_secs(s) / 2);
    still >= SUSPECT_AFTER.min(half)
}

fn print_human(v: &Value) {
    let holders = v["holders"].as_array().map_or(&[][..], Vec::as_slice);
    let waiters = v["waiters"].as_array().map_or(&[][..], Vec::as_slice);
    let secs = |x: &Value| human_duration(Duration::from_secs(x.as_u64().unwrap_or(0)));
    let mut line = format!(
        "{:<6} {}/{} busy",
        v["resource"].as_str().unwrap_or("?"),
        holders.len(),
        v["capacity"]
    );
    if !waiters.is_empty() {
        line += &format!(", {} waiting", waiters.len());
    }
    let device_waiters = v["device_waiters"].as_array().map_or(0, Vec::len);
    if device_waiters > 0 {
        line += &format!(", {device_waiters} waiting for a device");
    }
    if !v["avg_hold_seconds"].is_null() {
        line += &format!(", avg hold {}", secs(&v["avg_hold_seconds"]));
    }
    println!("{line}");
    for h in holders {
        let who = describe(h);
        let orphan = if h["orphan"] == true {
            " · ORPHAN"
        } else {
            ""
        };
        let stall = if h["suspected_stall"] == true {
            let limit = if h["stall_after_seconds"].is_null() {
                " (no stall limit)".to_owned()
            } else if h["orphan"] == true {
                String::new()
            } else {
                format!(" (its kr ends it at {})", secs(&h["stall_after_seconds"]))
            };
            format!(
                " · SUSPECTED STALL: no CPU progress for {}{limit}",
                secs(&h["no_progress_seconds"])
            )
        } else {
            String::new()
        };
        println!(
            "  slot {}  {who} · {}{stall}{orphan}",
            h["slot"],
            secs(&h["held_seconds"])
        );
        if h["orphan"] == true {
            print_orphan(h);
        }
    }
    for (i, w) in waiters.iter().enumerate() {
        let eta = if w["eta_seconds"].is_null() {
            "eta unknown".to_owned()
        } else {
            format!("eta ~{}", secs(&w["eta_seconds"]))
        };
        println!(
            "  {}. {} · waited {} · {eta}",
            i + 1,
            describe(w),
            secs(&w["waited_seconds"])
        );
    }
    for w in v["device_waiters"].as_array().into_iter().flatten() {
        let what = w["device"].as_str().map_or_else(
            || format!("any `{}` device", w["kind"].as_str().unwrap_or("?")),
            |name| format!("{name} only"),
        );
        println!(
            "  waiting for a device: {} · waited {} · {what}",
            describe(w),
            secs(&w["waited_seconds"])
        );
    }
    for w in v["load_waiters"].as_array().into_iter().flatten() {
        let load = w["load"]["one"]
            .as_f64()
            .map_or_else(|| "unknown".to_owned(), |load| format!("{load:.2}"));
        let remaining = if w["max_wait_remaining_seconds"].is_null() {
            "unknown".to_owned()
        } else {
            secs(&w["max_wait_remaining_seconds"])
        };
        println!(
            "  waiting for load: {} · waited {} · load {load} / threshold {} · pressure {} · max_wait remaining {remaining}",
            describe(w),
            secs(&w["waited_seconds"]),
            w["threshold"],
            w["pressure"].as_str().unwrap_or("unknown"),
        );
    }
}

/// What still has the slot, and how to end it. Only here: kr has just looked, and somebody reads
/// it now.
fn print_orphan(holder: &Value) {
    println!("    its kr is gone, so nobody gets its result, but its command still runs");
    let processes = holder["processes"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    if processes.is_empty() {
        println!("    the system does not say which processes that are");
        return;
    }
    for p in processes {
        println!("    {} {}", p["pid"], p["name"].as_str().unwrap_or("?"));
    }
    let pids: Vec<String> = processes.iter().map(|p| p["pid"].to_string()).collect();
    println!("    to end it now: kill {}", pids.join(" "));
}

fn describe(v: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(p) = v["project"].as_str() {
        parts.push(p.to_owned());
    }
    if let Some(t) = v["task"].as_str() {
        parts.push(t.to_owned());
    }
    // Those of an orphan's kr and command may be somebody else's by now.
    if let Some(pid) = v["pid"].as_u64().filter(|_| v["orphan"] != true) {
        match v["child_pid"].as_u64() {
            Some(child) => parts.push(format!("pid {pid} (command {child})")),
            None => parts.push(format!("pid {pid}")),
        }
    }
    if parts.is_empty() {
        "unknown holder".to_owned()
    } else {
        parts.join(" · ")
    }
}
