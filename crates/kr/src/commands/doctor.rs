use std::process::ExitCode;

use anyhow::Result;
use clap::Args;
use kr_exec::Command;
use kr_machine::{Profile, Severity, SimDevices, diagnose, find_xcode};
use kr_resource::Resource;
use kr_sim::DeviceLocks;
use serde_json::{Value, json};

use super::device;
use crate::{Ctx, compilation_cache};

const GB: f64 = (1u64 << 30) as f64;

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// Also check a paired iPhone or iPad (its name, UDID or CoreDevice identifier):
    /// paired, connected, Developer Mode, and whether this Xcode knows its iOS.
    #[arg(long, value_name = "NAME")]
    device: Option<String>,

    /// Check only this simulator pool kind from [simulators.devices]; repeat for more.
    /// Default: every kind.
    #[arg(long, value_name = "KIND")]
    kind: Vec<String>,
}

pub fn run(ctx: &Ctx, args: DoctorArgs) -> Result<ExitCode> {
    let loaded = ctx.load()?;
    let runner = ctx.runner()?;
    let profile = kr_machine::detect(
        runner.as_ref(),
        &ctx.applications_dir(),
        ctx.env_var("DEVELOPER_DIR").filter(|d| !d.is_empty()),
    )?;
    let only = loaded
        .config
        .project
        .as_ref()
        .map(|p| super::pool::only_kinds(p, &args.kind))
        .transpose()?;
    let project = only.as_ref();
    let list = runner.run(&Command::new("xcrun").args(["simctl", "list", "devices", "-j"]))?;
    let devices = list
        .success()
        .then(|| SimDevices::parse(&list.stdout))
        .transpose()?;
    let locks = DeviceLocks::new(kr_sim::locks_dir(&loaded.state_dir));
    let not_shut_down = devices.as_ref().map(|d| locks.not_shut_down(d));
    let per_core = loaded.config.machine.load.per_core;
    let mut problems = diagnose(&profile, project, devices.as_ref(), per_core);
    let device = args
        .device
        .as_deref()
        .map(|name| device::inspect(ctx, &loaded, runner.as_ref(), name))
        .transpose()?;
    if let Some(d) = &device {
        problems.extend(d.missing.iter().map(|m| kr_machine::Problem {
            severity: if m.warning {
                Severity::Warning
            } else {
                Severity::Error
            },
            code: m.code.to_owned(),
            message: m.message.clone(),
            fix: m.next.clone(),
        }));
    }
    let capacity: Vec<(String, Value)> = Resource::ALL
        .iter()
        .map(|&res| {
            let c = loaded.capacity_detail(res, profile.host.as_deref(), &profile.hardware);
            (res.to_string(), json!(c))
        })
        .collect();
    let required = project.and_then(|p| p.project.xcode.clone());
    let selected = selected_xcode(&profile, required.as_deref());
    let errors = problems
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .count();
    let warnings = problems.len() - errors;
    let cache_limit = compilation_cache::Limit::new(
        &loaded.config.machine,
        compilation_cache::disk_bytes(&loaded.state_dir),
    )?;
    let caches = compilation_cache::usage(&loaded.state_dir);

    if ctx.json {
        let mut out = json!({
            "ok": errors == 0,
            "problems": problems,
            "machine": {
                "host": profile.host,
                "chip": profile.hardware.chip,
                "cores": profile.hardware.cores,
                "performance_cores": profile.hardware.perf_cores,
                "memory_bytes": profile.hardware.memory_bytes,
                "disk_free_bytes": profile.disk_free_bytes,
                "load": profile.hardware.load,
                "load_threshold": profile.hardware.load_threshold(per_core),
                "memory_pressure": profile.hardware.pressure,
                "swap_used_bytes": profile.hardware.swap_used_bytes,
            },
            "xcode": {
                "required": required,
                "selected": selected,
                "installed": profile.xcodes,
                "developer_dir": profile.developer_dir,
            },
            "runtimes": profile.runtimes.iter().filter(|r| r.is_available).map(|r| &r.name).collect::<Vec<_>>(),
            "capacity": capacity.iter().cloned().collect::<serde_json::Map<_, _>>(),
            "suggested_capacity": kr_machine::suggest(&profile.hardware),
            "compilation_cache": {
                "limit_bytes": cache_limit.bytes,
                "limit_source": cache_limit.source,
                "projects": caches,
            },
            "not_shut_down": not_shut_down,
        });
        if let Some(d) = &device {
            out["device"] = d.json()["device"].clone();
        }
        if let Some(p) = project {
            out["pool_kinds"] = json!(p.simulators.devices.keys().collect::<Vec<_>>());
        }
        crate::output::print_json(&out)?;
    } else {
        print_human(
            &profile,
            &problems,
            (errors, warnings),
            &capacity,
            selected.as_ref(),
            &loaded,
            project,
        );
        print_caches(&cache_limit, &caches);
        let lines = super::pool::describe_not_shut_down(&not_shut_down.unwrap_or_default());
        for (i, line) in lines.iter().enumerate() {
            println!("{:<9} {line}", if i == 0 { "unleased" } else { "" });
        }
        if let Some(d) = &device {
            println!("device    {}", d.line());
            println!("          {}", device::Inspected::UI_AUTOMATION_NOTE);
        }
    }
    Ok(if errors == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// The Xcode kr will use: the required one if installed, else the selected one.
fn selected_xcode(profile: &Profile, required: Option<&str>) -> Option<Value> {
    let xcode = match required {
        Some(req) => find_xcode(&profile.xcodes, req),
        None => profile
            .developer_dir
            .as_ref()
            .and_then(|dir| profile.xcodes.iter().find(|x| &x.developer_dir() == dir)),
    }?;
    Some(json!({
        "version": xcode.version,
        "build": xcode.build,
        "path": xcode.path,
        "developer_dir": xcode.developer_dir(),
    }))
}

fn print_human(
    profile: &Profile,
    problems: &[kr_machine::Problem],
    (errors, warnings): (usize, usize),
    capacity: &[(String, Value)],
    selected: Option<&Value>,
    loaded: &crate::Loaded,
    pool: Option<&kr_config::ProjectConfig>,
) {
    let verdict = match (errors, warnings) {
        (0, 0) => "doctor: OK".to_owned(),
        (0, w) => format!("doctor: OK with {w} warning(s)"),
        (e, w) => format!("doctor: {e} error(s), {w} warning(s)"),
    };
    println!("{verdict}");
    for p in problems {
        let tag = match p.severity {
            Severity::Error => "error",
            Severity::Warning => "warning",
        };
        println!("  {tag} {}: {}", p.code, p.message);
        println!("    fix: {}", p.fix);
    }
    println!();
    let hw = &profile.hardware;
    println!(
        "machine   {} · {} · {} cores ({} performance) · {} GB · {:.0} GB free",
        profile.host.as_deref().unwrap_or("?"),
        hw.chip,
        hw.cores,
        hw.perf_cores,
        hw.memory_gb(),
        profile.disk_free_bytes as f64 / GB
    );
    println!(
        "load      {:.2} / {:.2} / {:.2} (high above {:.0}{}) · memory pressure {} · swap {:.1} GB used",
        hw.load.one,
        hw.load.five,
        hw.load.fifteen,
        hw.load_threshold(loaded.config.machine.load.per_core),
        if loaded.config.machine.load.block {
            "; heavy work waits"
        } else {
            "; only marks failures"
        },
        json!(hw.pressure).as_str().unwrap_or("?"),
        hw.swap_used_bytes as f64 / GB
    );
    let xcodes: Vec<String> = profile
        .xcodes
        .iter()
        .map(|x| format!("{} ({}) {}", x.version, x.build, x.path.display()))
        .collect();
    println!(
        "xcode     {}",
        if xcodes.is_empty() {
            "none found".to_owned()
        } else {
            xcodes.join(" · ")
        }
    );
    if let Some(sel) = selected {
        println!(
            "          kr uses DEVELOPER_DIR={}",
            sel["developer_dir"].as_str().unwrap_or("?")
        );
    }
    let runtimes: Vec<&str> = profile
        .runtimes
        .iter()
        .filter(|r| r.is_available)
        .map(|r| r.name.as_str())
        .collect();
    println!("runtimes  {}", runtimes.join(", "));
    let suggested = kr_machine::suggest(hw);
    for (i, (name, c)) in capacity.iter().enumerate() {
        let label = if i == 0 { "capacity" } else { "" };
        let how = match c["formula"].as_str() {
            Some(f) => format!("suggested: {f}"),
            None => c["source"].as_str().unwrap_or("").to_owned(),
        };
        println!("{label:<9} {name:<5} {}  {how}", c["value"]);
        if c["source"] != "suggested" {
            let derived = match name.as_str() {
                "build" => &suggested.build,
                "sim" => &suggested.sim,
                _ => &suggested.light,
            };
            println!(
                "          hardware suggestion: {name}={}  {}",
                derived.value, derived.formula
            );
        }
    }
    if let Some(project) = pool {
        let kinds: Vec<String> = project
            .simulators
            .devices
            .iter()
            .map(|(kind, k)| {
                let runtime = k
                    .runtime
                    .as_deref()
                    .or(project.simulators.runtime.as_deref())
                    .unwrap_or("?");
                format!("{kind}: {} × {} on {runtime}", k.device_type, k.count)
            })
            .collect();
        println!("pool      {}: {}", project.project.name, kinds.join(" · "));
    }
}

fn print_caches(limit: &compilation_cache::Limit, caches: &[compilation_cache::Usage]) {
    let limit_text = match limit.bytes {
        0 => "no limit".to_owned(),
        b => format!("{:.1} GB", b as f64 / GB),
    };
    println!(
        "cache     compilation cache limit {limit_text} per project ({})",
        limit.source
    );
    for c in caches {
        let last = c
            .last_used
            .map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string())
            .unwrap_or_else(|| "never".to_owned());
        println!(
            "          {} {:.1} GB, last used {last}  {}",
            c.project,
            c.bytes as f64 / GB,
            c.dir.display()
        );
    }
}
