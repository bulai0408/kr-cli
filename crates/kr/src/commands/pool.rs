use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Args, Subcommand};
use kr_config::{DEFAULT_DEVICE, ProjectConfig};
use kr_events::RunId;
use kr_exec::Runner;
use kr_process::{Machine, System};
use kr_resource::Resource;
use kr_sim::{DeviceLocks, NotShutDown, Simctl};
use serde_json::json;

use super::lock::run_command_on;
use crate::lease::Request;
use crate::output::BadArguments;
use crate::slots::End;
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
    let simctl = Simctl::new(runner.clone(), loaded.developer_dir(ctx)?);
    match args.command.unwrap_or(PoolCommand::Status) {
        PoolCommand::Status => status(ctx, &loaded, project, &simctl),
        PoolCommand::Sync(sync_args) => {
            let only = only_kinds(project, &sync_args.kind)?;
            sync(ctx, &only, !sync_args.kind.is_empty(), &simctl)
        }
        PoolCommand::Lease(lease) => lease_and_run(ctx, &loaded, project, &simctl, &runner, lease),
    }
}

fn status(
    ctx: &Ctx,
    loaded: &Loaded,
    project: &ProjectConfig,
    simctl: &Simctl,
) -> Result<ExitCode> {
    let (runtimes, all) = (simctl.runtimes()?, simctl.devices()?);
    let devices = kr_sim::existing_and_planned(project, &runtimes, &all)?;
    let locks = DeviceLocks::new(kr_sim::locks_dir(&loaded.state_dir));
    let not_shut_down = locks.not_shut_down(&all);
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
        crate::output::print_json(&json!({
            "devices": rows, "not_shut_down": not_shut_down,
        }))?;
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
    if !not_shut_down.is_empty() {
        println!("not leased, but not shut down:");
        for line in describe_not_shut_down(&not_shut_down) {
            println!("  {line}");
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// One line for each, with what kr knows about it. No command to shut it down: by the time an
/// agent runs that, the device may be leased.
pub(crate) fn describe_not_shut_down(found: &[NotShutDown]) -> Vec<String> {
    let line = |d: &NotShutDown| {
        let runtime = d.runtime_id.rsplit('.').next().unwrap_or("");
        let by = d.left_by.as_ref().map(|lease| {
            let project = lease.project.as_deref().unwrap_or("no project");
            format!("left on by `{}` ({project})", lease.task)
        });
        let why = match (by, d.shutdown_failed) {
            (None, None) => "not started by kr, which leaves it alone".to_owned(),
            (Some(by), None) => {
                format!("{by}; the next kr command that takes a slot shuts it down")
            }
            (by, Some(at)) => {
                let by = by.map(|by| format!("{by}; ")).unwrap_or_default();
                let at = at.strftime("%Y-%m-%d %H:%M UTC");
                format!("{by}did not shut down when kr asked it to at {at}")
            }
        };
        format!("{} ({runtime}, {}) · {}: {why}", d.name, d.udid, d.state)
    };
    found.iter().map(line).collect()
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

fn sync(ctx: &Ctx, project: &ProjectConfig, limited: bool, simctl: &Simctl) -> Result<ExitCode> {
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
    simctl: &Simctl,
    runner: &Arc<dyn Runner>,
    args: LeaseArgs,
) -> Result<ExitCode> {
    lease_and_run_on(&Machine, ctx, loaded, project, simctl, runner, args)
}

fn lease_and_run_on(
    system: &'static (dyn System + Sync),
    ctx: &Ctx,
    loaded: &Loaded,
    project: &ProjectConfig,
    simctl: &Simctl,
    runner: &Arc<dyn Runner>,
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
    let (taken, device) =
        slots::take_with_device(ctx, loaded, runner, run_id, &task, &mut request)?;
    let leased = match device.boot(loaded, run_id, simctl, &task, taken.slot.index()) {
        Ok(leased) => leased,
        Err(e) => {
            slots::give_back(ctx, loaded, run_id, taken, None, End::exit(None))?;
            return Err(e);
        }
    };
    if ctx.json {
        eprintln!(
            "{}",
            json!({
                "schema_version": crate::output::SCHEMA_VERSION,
                "type": "sim_leased", "device": leased.name(), "udid": leased.udid(),
                "selection": selection,
            })
        );
    }
    let locks = [taken.slot.lock().clone(), leased.lock().clone()];
    let result = run_command_on(
        system,
        &args.command,
        None,
        &locks,
        &taken.held,
        &[
            ("KR_SIM_UDID", leased.udid()),
            ("KR_SIM_NAME", leased.name()),
        ],
        limits,
    );
    slots::give_back(ctx, loaded, run_id, taken, Some(leased), End::of(&result))?;
    result.map(|f| ExitCode::from(u8::try_from(f.code).unwrap_or(1)))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use kr_exec::{Recording, ReplayRunner};
    use kr_process::OneStays;

    use super::*;

    const CONFIG: &str = r#"
[project]
name = "Krill"

[simulators]
runtime = "iOS 18.6"

[simulators.devices.default]
device_type = "iPhone 16 Pro"
"#;
    /// The device that is in the recorded list, and the one the other calls were recorded with.
    const DEVICE: &str = "6BFDF46B-1778-4C7E-B901-4E825CB78C4D";
    const RECORDED: &str = "2A3B86EB-E206-4C43-9C35-0F8124258FB6";

    fn recording(name: &str) -> Recording {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/simctl");
        let mut recording = kr_exec::read_recording(&dir.join(name)).unwrap();
        for arg in &mut recording.args {
            *arg = arg.replace(RECORDED, DEVICE);
        }
        recording
    }

    #[test]
    fn a_lease_whose_command_cannot_be_ended_gives_neither_device_nor_slot_back() {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".kr.toml"), CONFIG).unwrap();
        let env = [
            ("HOME", home.path().to_str().unwrap()),
            // Nobody else in this test program takes one: it stays taken until that ends.
            ("KR_RESOURCES__SIM", "1"),
        ];
        let ctx = Ctx {
            cwd: repo,
            env: env.map(|(k, v)| (k.to_owned(), v.to_owned())).to_vec(),
            json: false,
        };
        let loaded = ctx.load().unwrap();
        let replay = Arc::new(ReplayRunner::new(
            [
                "list-runtimes.json",
                "list-devices.json",
                "shutdown-already-shutdown.json",
                "bootstatus.json",
                "shutdown.json",
            ]
            .map(recording)
            .to_vec(),
        ));
        let runner: Arc<dyn Runner> = replay.clone();
        let simctl = Simctl::new(runner.clone(), None);
        let args = LeaseArgs {
            kind: None,
            name: None,
            udid: None,
            task: Some("mine".into()),
            max_hold: Some("1s".into()),
            command: ["sleep", "40"].map(str::to_owned).to_vec(),
        };
        let project = loaded.config.project.as_ref().unwrap();
        let kept = lease_and_run_on(&OneStays, &ctx, &loaded, project, &simctl, &runner, args);
        let kept = format!("{:#}", kept.unwrap_err());
        assert!(
            kept.contains("cannot give Krill-Verify-1 and sim slot 1 back while it runs"),
            "{kept}"
        );
        assert!(kept.contains("still there after SIGKILL"), "{kept}");

        let locks = DeviceLocks::new(kr_sim::locks_dir(&loaded.state_dir));
        assert!(!locks.is_free(DEVICE));
        assert_eq!(locks.holder(DEVICE).unwrap().task, "mine");
        let status = loaded.pool().status(Resource::Sim, 1).unwrap();
        assert_eq!(status.holders.len(), 1);
        // It is shut down as far as kr can, but no event says that anything went back.
        let last = replay.calls().pop().unwrap();
        assert_eq!(last, format!("xcrun simctl shutdown {DEVICE}"));
        let files = std::fs::read_dir(loaded.state_dir.join("events")).unwrap();
        let events: String = files
            .map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap())
            .collect();
        assert!(events.contains("sim_leased"), "{events}");
        assert!(!events.contains("released"), "{events}");
    }
}
