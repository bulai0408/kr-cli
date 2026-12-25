use std::process::ExitCode;
use std::time::Instant;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use kr_config::{DEFAULT_DEVICE, ProjectConfig};
use kr_events::{Event, EventKind, RunId};
use kr_resource::Resource;
use kr_sim::{DeviceLocks, Simctl};
use serde_json::json;

use super::lock::{Finished, parse_held, run_command};
use crate::lease::Request;
use crate::output::BadArguments;
use crate::{Ctx, Loaded, slots};
use kr_resource::hold::Limits;

#[derive(Debug, Args)]
pub struct PoolArgs {
    #[command(subcommand)]
    command: Option<PoolCommand>,
}

#[derive(Debug, Subcommand)]
enum PoolCommand {
    /// Show the pool devices, their state and who leases them (the default).
    Status,
    /// Create the pool devices that do not exist yet. Never deletes or changes others.
    Sync(SyncArgs),
    /// Take a `sim` slot with a pool device, boot it, run a command, then shut it down.
    /// Waiting for a device holds no slot.
    /// The command gets KR_SIM_UDID and KR_SIM_NAME.
    /// With --json, lease notices go to stderr; command stdout and exit code pass through.
    Lease(LeaseArgs),
}

#[derive(Debug, Args)]
struct SyncArgs {
    /// Only this device kind from [simulators.devices]; repeat for more. Other kinds are
    /// neither created nor reported. Default: every kind.
    #[arg(long, value_name = "KIND")]
    kind: Vec<String>,
}

#[derive(Debug, Args)]
struct LeaseArgs {
    /// Device kind from [simulators.devices]: any healthy pool device of it, also beyond
    /// `count`. Default: `default`. Conflicts with --name/--udid.
    #[arg(long, conflicts_with_all = ["name", "udid"])]
    kind: Option<String>,

    /// Lease only this pool device; wait for it when busy. Conflicts with --kind/--udid.
    #[arg(long, conflicts_with = "udid")]
    name: Option<String>,

    /// Lease only this pool UDID; wait for it when busy. Conflicts with --kind/--name.
    #[arg(long)]
    udid: Option<String>,

    /// Task name shown in `kr queue` and `kr pool`. Default: the command line.
    #[arg(long)]
    task: Option<String>,

    /// End the command and give the slot and device back after this long (e.g. 45m,
    /// 2h), or `off`. Default: `[hold.sim] max_hold`, else off. A lease has no stall
    /// limit: the simulator does the work outside kr's process tree (ADR 0030).
    #[arg(long, value_name = "DURATION")]
    max_hold: Option<String>,

    #[arg(last = true, required = true)]
    command: Vec<String>,
}

pub fn run(ctx: &Ctx, args: PoolArgs) -> Result<ExitCode> {
    let loaded = ctx.load()?;
    let project =
        loaded.config.project.as_ref().context(
            "no .kr.toml found from here up to the repo root; run `kr init` in the project root, then read `kr skill --reference config`",
        )?;
    let runner = ctx.runner()?;
    let simctl = Simctl::new(runner.as_ref(), loaded.developer_dir(ctx)?);
    match args.command.unwrap_or(PoolCommand::Status) {
        PoolCommand::Status => status(ctx, &loaded, project, &simctl),
        PoolCommand::Sync(sync_args) => {
            let only = only_kinds(project, &sync_args.kind)?;
            sync(ctx, &only, !sync_args.kind.is_empty(), &simctl)
        }
        PoolCommand::Lease(lease) => {
            lease_and_run(ctx, &loaded, project, &simctl, runner.as_ref(), lease)
        }
    }
}

fn status(
    ctx: &Ctx,
    loaded: &Loaded,
    project: &ProjectConfig,
    simctl: &Simctl<'_>,
) -> Result<ExitCode> {
    let devices = kr_sim::existing_and_planned(project, &simctl.runtimes()?, &simctl.devices()?)?;
    let locks = DeviceLocks::new(kr_sim::locks_dir(&loaded.state_dir));
    let rows: Vec<serde_json::Value> = devices
        .iter()
        .map(|d| {
            let holder = d.udid.as_deref().and_then(|u| locks.holder(u));
            json!({
                "name": d.name,
                "kind": d.kind,
                "device_type": d.device_type,
                "runtime": d.runtime,
                "udid": d.udid,
                "state": d.state.as_deref().unwrap_or("missing"),
                "leased_by": holder,
                "issue": d.issue,
            })
        })
        .collect();
    if ctx.json {
        crate::output::print_json(&json!({ "devices": rows }))?;
        return Ok(ExitCode::SUCCESS);
    }
    let missing = devices.iter().filter(|d| d.udid.is_none()).count();
    if missing == 0 {
        println!("pool {}: {} devices", project.project.name, devices.len());
    } else {
        println!(
            "pool {}: {missing} of {} devices missing; run `kr pool sync`",
            project.project.name,
            devices.len()
        );
    }
    for row in &rows {
        let leased = match row["leased_by"].as_object() {
            Some(h) => format!(
                " · leased by pid {} ({})",
                h["pid"],
                h["task"].as_str().unwrap_or("")
            ),
            None => String::new(),
        };
        println!(
            "  {:<24} {:<8} {} · {}{leased}",
            row["name"].as_str().unwrap_or(""),
            row["state"].as_str().unwrap_or(""),
            row["device_type"].as_str().unwrap_or(""),
            row["runtime"].as_str().unwrap_or("")
        );
        if let Some(issue) = row["issue"].as_str() {
            println!("    problem: {issue}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn unknown_kind(project: &ProjectConfig, kind: &str) -> BadArguments {
    let known: Vec<&str> = project
        .simulators
        .devices
        .keys()
        .map(String::as_str)
        .collect();
    BadArguments(format!(
        "no simulator kind `{kind}` in .kr.toml; known kinds: {}",
        known.join(", ")
    ))
}

/// No pool device has this `by` ("name" or "udid").
pub(crate) fn no_such_device(by: &str, value: &str) -> BadArguments {
    BadArguments(format!(
        "no pool device with {by} `{value}` in this project; run `kr pool status` to see pool devices"
    ))
}

/// `project` with only the device `kinds` (every kind when empty). An unknown kind is a
/// bad argument that names the known ones.
pub(crate) fn only_kinds(project: &ProjectConfig, kinds: &[String]) -> Result<ProjectConfig> {
    let devices = &project.simulators.devices;
    if let Some(unknown) = kinds.iter().find(|k| !devices.contains_key(*k)) {
        return Err(unknown_kind(project, unknown).into());
    }
    let mut only = project.clone();
    if !kinds.is_empty() {
        only.simulators.devices.retain(|k, _| kinds.contains(k));
    }
    Ok(only)
}

fn sync(
    ctx: &Ctx,
    project: &ProjectConfig,
    limited: bool,
    simctl: &Simctl<'_>,
) -> Result<ExitCode> {
    let report = kr_sim::sync(simctl, project)?;
    let kinds: Vec<&String> = project.simulators.devices.keys().collect();
    if ctx.json {
        let mut out = serde_json::to_value(&report)?;
        out["kinds"] = json!(kinds);
        crate::output::print_json(&out)?;
    } else {
        let pool = if limited {
            let kinds: Vec<&str> = kinds.iter().map(|k| k.as_str()).collect();
            format!("{} ({})", project.project.name, kinds.join(", "))
        } else {
            project.project.name.clone()
        };
        if report.problems.is_empty() {
            println!(
                "pool {pool}: {} created, {} already there",
                report.created.len(),
                report.existing.len()
            );
        } else {
            println!(
                "pool {pool}: {} problem(s), {} created, {} already there",
                report.problems.len(),
                report.created.len(),
                report.existing.len()
            );
        }
        for name in &report.created {
            println!("  created {name}");
        }
        for p in &report.problems {
            println!("  problem: {p}");
        }
    }
    Ok(if report.problems.is_empty() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

fn lease_and_run(
    ctx: &Ctx,
    loaded: &Loaded,
    project: &ProjectConfig,
    simctl: &Simctl<'_>,
    runner: &dyn kr_exec::Runner,
    args: LeaseArgs,
) -> Result<ExitCode> {
    let kind = args.kind.as_deref().unwrap_or(DEFAULT_DEVICE);
    if args.name.is_none() && args.udid.is_none() && !project.simulators.devices.contains_key(kind)
    {
        return Err(unknown_kind(project, kind).into());
    }
    let mut task = args.task.clone().unwrap_or_else(|| args.command.join(" "));
    let run_id = RunId::new();
    let mut devices =
        kr_sim::existing_and_planned(project, &simctl.runtimes()?, &simctl.devices()?)?;
    let (by, value) = if let Some(name) = args.name.as_deref() {
        ("name", name)
    } else if let Some(udid) = args.udid.as_deref() {
        ("udid", udid)
    } else {
        ("kind", kind)
    };
    let selection = json!({ "by": by, "value": value });
    if by != "kind" {
        devices.retain(|d| {
            if by == "name" {
                d.name == value
            } else {
                d.udid.as_deref() == Some(value)
            }
        });
        if devices.is_empty() {
            return Err(no_such_device(by, value).into());
        }
        let device = &devices[0];
        task.push_str(&format!(
            " [{by}={value}; device={} udid={}]",
            device.name,
            device.udid.as_deref().unwrap_or("missing")
        ));
    }
    let kind = devices
        .first()
        .filter(|_| by != "kind")
        .map_or(kind, |d| d.kind.as_str());
    let locks = DeviceLocks::new(kr_sim::locks_dir(&loaded.state_dir));
    let mut request = Request::new(kind, Some(selection.clone()), &devices, &locks)?;
    request.announce_if_exact_is_taken(ctx);
    let limits = Limits {
        stall_after_secs: None,
        ..crate::hold::limits(
            loaded,
            Resource::Sim,
            &crate::hold::Flags {
                stall_after: None,
                max_hold: args.max_hold.clone(),
            },
        )?
    };
    let (mut taken, device) =
        slots::take_with_device(ctx, loaded, runner, run_id, &task, &mut request)?;
    let lease = match device.boot(loaded, run_id, simctl, &task, taken.slot.index()) {
        Ok(lease) => lease,
        Err(e) => {
            slots::give_back(loaded, run_id, taken, None)?;
            return Err(e);
        }
    };
    let log = loaded.events();
    if ctx.json {
        eprintln!(
            "{}",
            json!({
                "schema_version": crate::output::SCHEMA_VERSION,
                "type": "sim_leased", "device": lease.name(), "udid": lease.udid(),
                "selection": selection,
            })
        );
    }
    let held_since = Instant::now();
    let mut held = parse_held(ctx.env_var("KR_HELD").unwrap_or(""));
    held.retain(|(r, _)| *r != Resource::Sim);
    held.push((Resource::Sim, taken.slot.index()));
    let (name, udid) = (lease.name().to_owned(), lease.udid().to_owned());
    // Not the command's CPU progress: a UI test does its work in the simulator (ADR 0030).
    taken.slot.set_limits(limits)?;
    let records = vec![taken.slot.command_record()?, lease.command_record()];
    let recording = slots::recording(records);
    let result = run_command(
        &args.command,
        None,
        &held,
        &[
            ("KR_SIM_UDID", udid.as_str()),
            ("KR_SIM_NAME", name.as_str()),
        ],
        limits,
    );
    drop(recording);
    let released = lease.release();
    log.append(&Event::now(
        run_id,
        loaded.project(),
        EventKind::SimReleased,
        json!({ "device": name, "udid": udid, "selection": selection, "held_ms": held_since.elapsed().as_millis() as u64 }),
    ))?;
    let mut fields = json!({});
    if let Ok(Finished {
        reclaimed: Some(r), ..
    }) = &result
    {
        fields["reclaimed"] = json!(r.over.reason.as_str());
        let event = crate::hold::fields(
            Resource::Sim,
            taken.slot.index(),
            taken.slot.holder(),
            &r.over,
            r.processes,
            crate::hold::By::Holder,
        );
        crate::hold::report(ctx, loaded, run_id, event, loaded.project())?;
    }
    slots::give_back_with(
        loaded,
        run_id,
        taken,
        result.as_ref().ok().map(|f| f.code),
        fields,
    )?;
    released?;
    result.map(|f| ExitCode::from(u8::try_from(f.code).unwrap_or(1)))
}
