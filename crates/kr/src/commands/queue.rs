use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use clap::Args;
use jiff::Timestamp;
use kr_events::{Event, EventKind, EventLog};
use kr_resource::hold::{Probe, SystemProbe, no_progress_for};
use kr_resource::{Resource, Status, estimate_waits};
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
    let device_waits = device_waits(&events);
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
        let status = pool.status(res, loaded.capacity(res, runner.as_ref())?)?;
        let mut v = view(&status, avg_hold(&log, res), now);
        v["device_waiters"] = if res == Resource::Sim {
            device_waits.iter().map(|e| device_waiter(e, now)).collect()
        } else {
            json!([])
        };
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

/// The waits for a pool device that still go on: each `device_wait` until the lease or the
/// end of its task. Lanes of one run share a task name, so waits are counted off.
fn device_waits(events: &[Event]) -> Vec<&Event> {
    let mut pending: BTreeMap<_, Vec<&Event>> = BTreeMap::new();
    for event in events {
        let fields = &event.fields;
        let key = (event.run_id, fields["task"].as_str().unwrap_or_default());
        let ended = match event.kind {
            EventKind::DeviceWait => {
                pending.entry(key).or_default().push(event);
                continue;
            }
            EventKind::SimLeased => fields["device_wait_ms"].as_u64() > Some(0),
            // Given back without having run anything: the lease failed.
            EventKind::SlotReleased => fields["resource"] == "sim" && fields["exit_code"].is_null(),
            _ => false,
        };
        if ended && let Some(waits) = pending.get_mut(&key).filter(|w| !w.is_empty()) {
            waits.remove(0);
        }
    }
    let mut waits: Vec<&Event> = pending
        .into_values()
        .flatten()
        .filter(|e| alive(e))
        .collect();
    waits.sort_by_key(|e| e.ts);
    waits
}

fn device_waiter(wait: &Event, now: Timestamp) -> Value {
    json!({
        "project": wait.project,
        "task": wait.fields["task"],
        "pid": wait.fields["pid"],
        "kind": wait.fields["kind"],
        "device": wait.fields["device"],
        "waited_seconds": since(now, wait.ts).as_secs(),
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
    // SAFETY: signal 0 only tests existence/permission; it sends no signal.
    (unsafe { libc::kill(pid, 0) == 0 })
        || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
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

fn view(status: &Status, avg: Option<Duration>, now: Timestamp) -> Value {
    let holders: Vec<Value> = status
        .holders
        .iter()
        .map(|h| {
            let mut v = json!({ "slot": h.slot, "orphan": h.orphan });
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
                // Judged against a fresh sample: an orphan's record is only updated
                // while someone waits, and a live holder writes at most every 5 s.
                let still = holder.progress.as_ref().map(|p| {
                    let sample = holder
                        .child_pid
                        .and_then(|pgid| SystemProbe.sample(pgid, Some(&p.sample)));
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
            " ORPHAN: kr is gone but its command still runs; kill it if it is stuck"
        } else {
            ""
        };
        let stall = if h["suspected_stall"] == true {
            let limit = if h["stall_after_seconds"].is_null() {
                "no stall limit".to_owned()
            } else {
                format!("taken back at {}", secs(&h["stall_after_seconds"]))
            };
            format!(
                " · SUSPECTED STALL: no CPU progress for {} ({limit})",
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

fn describe(v: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(p) = v["project"].as_str() {
        parts.push(p.to_owned());
    }
    if let Some(t) = v["task"].as_str() {
        parts.push(t.to_owned());
    }
    if let Some(pid) = v["pid"].as_u64() {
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
