//! Limits on holding a slot and taking it back (ADR 0030): which limits apply, the
//! `slot_reclaimed` event, and what kr tells the user. Only the kr that has the slot takes it
//! back, from the command it started (ADR 0036).

use std::io::Write;
use std::time::Duration;

use anyhow::Result;
use kr_resource::hold::{Limits, Over};
use kr_resource::{Holder, Resource};
use serde_json::{Value, json};

use crate::Loaded;
use crate::commands::human_duration;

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
    let pick = |flag: &Option<String>,
                flag_name: &str,
                set: Option<&String>,
                key: &str,
                default: Option<Duration>|
     -> Result<Option<Duration>> {
        if let Some(text) = flag {
            return kr_config::parse_limit(text).ok_or_else(|| {
                crate::output::BadArguments(format!(
                    "{flag_name} `{text}` is not a duration: use e.g. 90s, 10m, 1h30m, or off"
                ))
                .into()
            });
        }
        let Some(text) = set else {
            return Ok(default);
        };
        kr_config::parse_limit(text).ok_or_else(|| {
            anyhow::anyhow!(
                "hold.{res}.{key} = \"{text}\" in the machine config (~/.config/kr/config.toml) is not a duration: use e.g. \"10m\", \"1h30m\", or \"off\""
            )
        })
    };
    let stall = pick(
        &flags.stall_after,
        "--stall-after",
        configured.and_then(|c| c.stall_after.as_ref()),
        "stall_after",
        default_stall,
    )?;
    let max = pick(
        &flags.max_hold,
        "--max-hold",
        configured.and_then(|c| c.max_hold.as_ref()),
        "max_hold",
        default_max,
    )?;
    Ok(Limits {
        stall_after_secs: stall.map(|d| d.as_secs()),
        max_hold_secs: max.map(|d| d.as_secs()),
    })
}

/// kr ended its command because it went over a limit.
#[derive(Debug, Clone, Copy)]
pub struct Reclaim {
    pub over: Over,
    /// How many the command had then.
    pub processes: usize,
}

/// The fields of a `slot_reclaimed` event, also printed with `--json`.
pub fn fields(
    res: Resource,
    slot: u32,
    holder: &Holder,
    Reclaim { over, processes }: &Reclaim,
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
        // Always now. kr 0.1.9 and older also had "waiter".
        "by": "holder",
        "pid": holder.pid,
        "child_pid": holder.child_pid,
    })
}

/// Tells the user.
pub fn tell(ctx: &crate::Ctx, fields: Value) {
    let text = match ctx.json {
        true => json!({ "reclaimed": fields }).to_string(),
        false => message(&fields),
    };
    // Not `eprintln!`: it panics when stderr is gone, and kr would exit with another code.
    let _ = writeln!(std::io::stderr(), "{text}");
}

/// One paragraph: what was taken back, why, and how to change the limit.
pub fn message(f: &Value) -> String {
    let secs = |key: &str| human_duration(Duration::from_secs(f[key].as_u64().unwrap_or(0)));
    let res = f["resource"].as_str().unwrap_or("?");
    let task = f["task"].as_str().unwrap_or("?");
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
        "kr stopped task `{task}` {verdict} and took the {res} slot {} back: {why}. kr ended the command ({} processes) and gave the slot to the next waiter. If the task was still working, raise the limit with `kr lock {res} {flag} <duration|off>` or `{key}` under [hold.{res}] in ~/.config/kr/config.toml.",
        f["slot"], f["processes"]
    )
}
