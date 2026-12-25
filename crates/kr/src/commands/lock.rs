use std::os::unix::process::ExitStatusExt;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Args;
use jiff::Timestamp;
use kr_events::{Event, EventKind, RunId};
use kr_process::{Ending, Machine, Owner, tree};
use kr_resource::hold::{Limits, Over, Progress, check, observe};
use kr_resource::{Resource, Slot};
use serde_json::json;

use super::resource_parser;
use crate::compilation_cache::ForCommand;
use crate::{Ctx, hold, slots};

#[derive(Debug, Args)]
pub struct LockArgs {
    /// The resource to take a slot of: build, sim or light.
    #[arg(value_parser = resource_parser())]
    resource: Resource,

    /// Task name shown in `kr queue`. Default: the command line.
    #[arg(long)]
    task: Option<String>,

    /// Compile through the project's shared compilation cache (ADR 0028). Needs
    /// `compilation_cache = true` in `.kr.toml`; otherwise kr says why and runs without.
    /// Never for archives.
    #[arg(long)]
    compilation_cache: bool,

    /// Take the slot back and end the command when its whole process tree uses no CPU
    /// for this long (e.g. 10m, 1h30m), or `off`. Default: `[hold.<resource>]
    /// stall_after`, else 10m for build and light and off for sim (ADR 0030).
    #[arg(long, value_name = "DURATION")]
    stall_after: Option<String>,

    /// Take the slot back and end the command after holding it this long, or `off`.
    /// Default: `[hold.<resource>] max_hold`, else off.
    #[arg(long, value_name = "DURATION")]
    max_hold: Option<String>,

    /// The command to run while holding the slot.
    #[arg(last = true, required = true)]
    command: Vec<String>,
}

/// Slots held by ancestors, passed to children as `KR_HELD=build:1,sim:2`.
const HELD_VAR: &str = "KR_HELD";
/// xcodebuild loads this xcconfig for every target, over all other settings.
const XCCONFIG_VAR: &str = "XCODE_XCCONFIG_FILE";

pub fn run(ctx: &Ctx, args: LockArgs) -> Result<ExitCode> {
    kr_exec::catch_stop_signals()?;
    let loaded = ctx.load()?;
    let pool = loaded.pool();
    let log = loaded.events();
    let project = loaded.project();
    let run_id = RunId::new();
    let res = args.resource;
    let task = args.task.clone().unwrap_or_else(|| args.command.join(" "));
    let held = parse_held(ctx.env_var(HELD_VAR).unwrap_or(""));
    let cache = if args.compilation_cache {
        let callers = ctx.env_var(XCCONFIG_VAR).filter(|v| !v.is_empty());
        let cache = ForCommand::decide(&loaded, callers, &args.command, &loaded.run_dir(run_id))?;
        if let ForCommand::Ignored(reason) = &cache {
            if ctx.json {
                eprintln!("{}", json!({ "compilation_cache_ignored": reason }));
            } else {
                eprintln!("--compilation-cache ignored: {reason}");
            }
        }
        Some(cache)
    } else {
        None
    };
    let xcconfig = match &cache {
        Some(ForCommand::On { xcconfig, .. }) => Some(xcconfig.to_string_lossy().into_owned()),
        _ => None,
    };
    let env: Vec<(&str, &str)> = xcconfig
        .iter()
        .map(|x| (XCCONFIG_VAR, x.as_str()))
        .collect();

    if let Some(&(_, index)) = held.iter().find(|(r, _)| *r == res) {
        let owned = pool.is_held(res, index)
            && pool
                .holder(res, index)
                .is_some_and(|h| kr_resource::is_ancestor(h.pid));
        if owned {
            tracing::info!("{res} slot {index} is held by an ancestor; running without queueing");
            // The ancestor's kr watches the whole tree, this command included.
            return run_command(&args.command, None, &held, &env, Limits::default())
                .map(|f| exit_code(f.code));
        }
        log.append(&Event::now(
            run_id,
            project,
            EventKind::ReentryDenied,
            json!({ "resource": res, "slot": index, "task": task }),
        ))?;
    }

    let limits = hold::limits(
        &loaded,
        res,
        &hold::Flags {
            stall_after: args.stall_after.clone(),
            max_hold: args.max_hold.clone(),
        },
    )?;
    let runner = ctx.runner()?;
    let mut taken = slots::take(ctx, &loaded, runner.as_ref(), run_id, res, &task)?;

    let mut child_held: Vec<(Resource, u32)> =
        held.into_iter().filter(|(r, _)| *r != res).collect();
    child_held.push((res, taken.slot.index()));
    let result = run_command(
        &args.command,
        Some(&mut taken.slot),
        &child_held,
        &env,
        limits,
    );
    let mut fields = cache.map_or_else(|| json!({}), |c| json!({ "compilation_cache": c.event() }));
    if let Ok(Finished {
        reclaimed: Some(r), ..
    }) = &result
    {
        fields["reclaimed"] = json!(r.over.reason.as_str());
        let event = hold::fields(
            res,
            taken.slot.index(),
            taken.slot.holder(),
            &r.over,
            r.processes,
            hold::By::Holder,
        );
        hold::report(ctx, &loaded, run_id, event, project)?;
    }
    slots::give_back_with(
        &loaded,
        run_id,
        taken,
        result.as_ref().ok().map(|f| f.code),
        fields,
    )?;
    result.map(|f| exit_code(f.code))
}

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

pub(crate) fn parse_held(value: &str) -> Vec<(Resource, u32)> {
    value
        .split(',')
        .filter_map(|item| {
            let (res, slot) = item.split_once(':')?;
            Some((res.parse().ok()?, slot.parse().ok()?))
        })
        .collect()
}

fn format_held(held: &[(Resource, u32)]) -> String {
    held.iter()
        .map(|(r, i)| format!("{r}:{i}"))
        .collect::<Vec<_>>()
        .join(",")
}

/// How the command under a slot ended.
pub(crate) struct Finished {
    /// Its exit code, 128 + signal number if it was killed, or [`hold::EXIT_RECLAIMED`]
    /// if kr took the slot back.
    pub code: i32,
    pub reclaimed: Option<Reclaim>,
}

/// kr ended the command because it went over a limit.
pub(crate) struct Reclaim {
    pub over: Over,
    pub processes: usize,
}

/// A limit was reached: what was over, how many processes the tree had, and when SIGTERM went.
struct TakenBack {
    over: Over,
    processes: usize,
    ending: Ending,
    since: Instant,
}

/// How often kr samples the command's process tree.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// How often the progress of a busy tree is written to the slot file.
const RECORD_EVERY: Duration = Duration::from_secs(5);

/// Runs the command in its own process group and returns how it ended. SIGINT, SIGTERM
/// and SIGHUP sent to kr are forwarded to the whole group. Every second kr samples the
/// command's process tree; past a limit it ends the tree, SIGTERM then SIGKILL after
/// [`hold::GRACE`] (ADR 0030). With a slot, the limits and the last progress go into
/// the slot file, for `kr queue` and for waiters should kr die.
pub(crate) fn run_command(
    command: &[String],
    mut slot: Option<&mut Slot>,
    held: &[(Resource, u32)],
    extra_env: &[(&str, &str)],
    limits: Limits,
) -> Result<Finished> {
    if let Some(signal) = kr_exec::stop_signal() {
        return Ok(Finished {
            code: 128 + signal,
            reclaimed: None,
        });
    }
    let (program, args) = command.split_first().context("missing command")?;
    let pending = Arc::new(AtomicUsize::new(0));
    for signal in [
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGHUP,
    ] {
        signal_hook::flag::register_usize(signal, Arc::clone(&pending), signal as usize)?;
    }
    let mut started = std::process::Command::new(program);
    started
        .args(args)
        .env(HELD_VAR, format_held(held))
        .envs(extra_env.iter().copied());
    let child = kr_exec::spawn(&mut started)
        .with_context(|| format!("failed to start `{}`", command.join(" ")))?;
    // Record the command's process group right away, so the slot counts as held
    // ("orphan") if kr dies. The signal handlers above keep SIGINT/TERM/HUP from
    // killing kr in between; only a SIGKILL during the microseconds between spawn and
    // this write leaves the command unrecorded.
    let started = match slot.as_deref_mut() {
        Some(slot) => {
            slot.set_command(child.command())?;
            slot.set_limits(limits)?;
            slot.holder().started
        }
        None => Timestamp::now(),
    };
    let mut progress: Option<Progress> = None;
    let mut sampled = Instant::now();
    let mut recorded: Option<Instant> = None;
    let mut dirty = false;
    let mut taken_back: Option<TakenBack> = None;
    let mut killed = false;
    loop {
        if child.has_exited()? {
            if let Some(t) = &mut taken_back {
                // End what is left of its tree before the leader is reaped, as long as the
                // group is certainly its own.
                t.ending.kill(&Machine, Owner::Child(&child));
            }
            let pid = child.id();
            let status = child.reap()?;
            kr_exec::notify_spawn(kr_exec::Spawn::Finished(pid));
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            return Ok(match taken_back {
                None => Finished {
                    code,
                    reclaimed: None,
                },
                Some(TakenBack {
                    over, processes, ..
                }) => Finished {
                    code: hold::EXIT_RECLAIMED,
                    reclaimed: Some(Reclaim { over, processes }),
                },
            });
        }
        let signal = pending.swap(0, Ordering::SeqCst);
        if signal != 0 {
            child.signal_group(signal as i32);
        }
        if let Some(t) = &mut taken_back {
            if !killed && t.since.elapsed() >= hold::GRACE {
                killed = true;
                t.ending.kill(&Machine, Owner::Child(&child));
            }
        } else if progress.is_none() || sampled.elapsed() >= SAMPLE_EVERY {
            sampled = Instant::now();
            let mut moving = false;
            let owner = Owner::Child(&child);
            if let Some(tree) = tree(&Machine, owner, progress.as_ref().map(|p| &p.sample)) {
                let now = Timestamp::now();
                let sample = tree.sample.clone();
                let next = observe(progress.as_ref(), sample, now, limits.min_cpu());
                moving = progress.as_ref() != Some(&next);
                dirty |= moving;
                if let Some(over) = check(&limits, started, &next, now) {
                    taken_back = Some(TakenBack {
                        over,
                        processes: next.sample.pids.len(),
                        ending: Ending::begin(&Machine, owner, tree),
                        since: Instant::now(),
                    });
                }
                progress = Some(next);
            }
            if let (Some(slot), Some(p)) = (slot.as_deref_mut(), &progress)
                && dirty
                // A busy tree is written every few seconds; one that just went still
                // right away, so the record shows when it stopped.
                && (!moving || recorded.is_none_or(|t| t.elapsed() >= RECORD_EVERY))
            {
                slot.set_progress(p.clone())?;
                recorded = Some(Instant::now());
                dirty = false;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
