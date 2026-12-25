//! Limits on holding a slot and taking it back (ADR 0030): which limits apply, the
//! `slot_reclaimed` event, and what kr tells the user.

use std::time::Duration;

use anyhow::Result;
use kr_events::{Event, EventKind, RunId};
use kr_resource::hold::{Limits, Over};
use kr_resource::{Holder, Resource, Unended};
use serde_json::{Value, json};

use crate::Loaded;
use crate::commands::human_duration;

/// How long the tree gets to exit after SIGTERM before SIGKILL.
pub const GRACE: Duration = Duration::from_secs(5);
/// Exit code of `kr lock` and `kr pool lease` when kr took the slot back.
pub const EXIT_RECLAIMED: i32 = 124;
/// `kr queue` calls a holder a suspected stall after this long without CPU progress, or
/// after half its stall limit when that is shorter.
pub const SUSPECT_AFTER: Duration = Duration::from_secs(2 * 60);

/// kr's defaults. A stuck build or light test uses (almost) no CPU, while a working one
/// always does. A UI test can wait on the simulator, whose processes are not in kr's
/// tree, so `sim` has no stall limit. `light` also has a hold limit as a backstop for a
/// stuck tree the stall limit misses: 90 minutes, over twice the longest full package
/// test run measured under load (about 40 minutes, ADR 0031). `build` has none: build
/// times differ too much between projects.
fn default_limits(res: Resource) -> (Option<Duration>, Option<Duration>) {
    let ten_minutes = Some(Duration::from_secs(10 * 60));
    let ninety_minutes = Some(Duration::from_secs(90 * 60));
    match res {
        Resource::Build => (ten_minutes, None),
        Resource::Light => (ten_minutes, ninety_minutes),
        Resource::Sim | Resource::Device => (None, None),
    }
}

/// `--stall-after` and `--max-hold` as given on the command line.
#[derive(Debug, Default, Clone)]
pub struct Flags {
    pub stall_after: Option<String>,
    pub max_hold: Option<String>,
}

/// The limits of a hold of `res`: the flags, else `[hold.<res>]`, else kr's defaults.
pub fn limits(loaded: &Loaded, res: Resource, flags: &Flags) -> Result<Limits> {
    let config = &loaded.config.machine.hold;
    let configured = match res {
        Resource::Build => Some(&config.build),
        Resource::Sim => Some(&config.sim),
        Resource::Light => Some(&config.light),
        Resource::Device => None,
    };
    let (default_stall, default_max) = default_limits(res);
    // What is configured was checked where it was read.
    let pick = |flag: &Option<String>,
                flag_name: &str,
                set: Option<&kr_config::Limit>,
                default: Option<Duration>|
     -> Result<Option<Duration>> {
        let Some(text) = flag else {
            return Ok(set.map_or(default, kr_config::Limit::get));
        };
        kr_config::parse_limit(text).ok_or_else(|| {
            crate::output::BadArguments(format!(
                "{flag_name} `{text}` is not a duration: use e.g. 90s, 10m, 1h30m, or off"
            ))
            .into()
        })
    };
    let stall = pick(
        &flags.stall_after,
        "--stall-after",
        configured.and_then(|c| c.stall_after.as_ref()),
        default_stall,
    )?;
    let max = pick(
        &flags.max_hold,
        "--max-hold",
        configured.and_then(|c| c.max_hold.as_ref()),
        default_max,
    )?;
    Ok(Limits {
        stall_after_secs: stall.map(|d| d.as_secs()),
        max_hold_secs: max.map(|d| d.as_secs()),
    })
}

/// Who took the slot back.
#[derive(Debug, Clone, Copy)]
pub enum By {
    /// The kr that held the slot, from its own command.
    Holder,
    /// A waiter, from a command whose kr was gone.
    Waiter,
}

/// The fields of a `slot_reclaimed` event, also printed with `--json`.
pub fn fields(
    res: Resource,
    slot: u32,
    holder: &Holder,
    over: &Over,
    processes: usize,
    by: By,
) -> Value {
    json!({
        "resource": res,
        "slot": slot,
        "task": holder.task,
        "reason": over.reason.as_str(),
        "limit_seconds": over.limit.as_secs(),
        "held_seconds": over.held.as_secs(),
        "no_progress_seconds": over.no_progress.as_secs(),
        "processes": processes,
        "by": match by { By::Holder => "holder", By::Waiter => "waiter" },
        "pid": holder.pid,
        "child_pid": holder.command.as_ref().map(|c| c.shown_pid()),
    })
}

/// Records the event and tells the user.
pub fn report(
    ctx: &crate::Ctx,
    loaded: &Loaded,
    run_id: RunId,
    fields: Value,
    project: Option<&str>,
) -> Result<()> {
    loaded.events().append(&Event::now(
        run_id,
        project,
        EventKind::SlotReclaimed,
        fields.clone(),
    ))?;
    if ctx.json {
        eprintln!("{}", json!({ "reclaimed": fields }));
    } else {
        eprintln!("{}", message(&fields));
    }
    Ok(())
}

/// Tells the user of a command kr could not end, and what they can do.
pub fn say_unended(ctx: &crate::Ctx, u: &Unended) {
    let how = u.holder.command.as_ref().map(|c| c.how_to_end());
    let how = how.unwrap_or_default();
    if ctx.json {
        let not_ended = json!({
            "slot": u.slot, "task": u.holder.task, "reason": u.over.reason.as_str(),
            "end_command": format!("sudo {how}"), "retry_seconds": u.retry_in.as_secs(),
        });
        eprintln!("{}", json!({ "not_ended": not_ended }));
    } else {
        eprintln!(
            "kr could not end the orphaned command of task `{}`, which is over its limit (another user may run it). It keeps slot {}; end it with `sudo {how}`. kr tries again in {}",
            u.holder.task,
            u.slot,
            human_duration(u.retry_in)
        );
    }
}

/// One paragraph: what was taken back, why, and how to change the limit.
pub fn message(f: &Value) -> String {
    let secs = |key: &str| human_duration(Duration::from_secs(f[key].as_u64().unwrap_or(0)));
    let res = f["resource"].as_str().unwrap_or("?");
    let task = f["task"].as_str().unwrap_or("?");
    let whose = if f["by"] == "waiter" {
        "an orphaned command (its kr is gone)"
    } else {
        "the command"
    };
    let (verdict, why, flag, key) = if f["reason"] == "max_hold" {
        (
            "as over its hold limit",
            format!(
                "it held the slot for {} (max_hold {})",
                secs("held_seconds"),
                secs("limit_seconds")
            ),
            "--max-hold",
            "max_hold",
        )
    } else {
        (
            "as stalled",
            format!(
                "its processes used less than 1s of CPU per 10m for {} (stall_after {}), held {} in all",
                secs("no_progress_seconds"),
                secs("limit_seconds"),
                secs("held_seconds")
            ),
            "--stall-after",
            "stall_after",
        )
    };
    format!(
        "kr stopped task `{task}` {verdict} and took the {res} slot {} back: {why}. kr ended {whose} ({} processes) and gave the slot to the next waiter. If the task was still working, raise the limit with `kr lock {res} {flag} <duration|off>` or `{key}` under [hold.{res}] in ~/.config/kr/config.toml.",
        f["slot"], f["processes"]
    )
}
