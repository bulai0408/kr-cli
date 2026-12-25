use std::io::Write;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::Args;
use jiff::Timestamp;
use kr_events::{Event, EventKind, RunId};
use kr_resource::hold::{self as tree, Limits, Over, Probe, Progress, Sample, SystemProbe};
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
        let owned = pool.is_held(res, index)?
            && pool
                .holder(res, index)?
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

/// A limit was reached: what was over, the tree then (each process with its start
/// time) and how many processes it had, and when SIGTERM went.
struct Ending {
    over: Over,
    /// The tree when kr sent SIGTERM.
    term_sample: Sample,
    snapshot: Vec<(u32, u64)>,
    processes: usize,
    since: Instant,
}

/// How often kr samples the command's process tree.
const SAMPLE_EVERY: Duration = Duration::from_secs(1);
/// How often the progress of a busy tree is written to the slot record.
const RECORD_EVERY: Duration = Duration::from_secs(5);

/// How writing the slot record goes while the command runs. The record only tells others
/// about the command, so a failure (a full disk, say) never makes kr leave the command.
#[derive(Default)]
struct Recording {
    /// The last try, if it failed: what others read is out of date.
    failed: Option<Instant>,
    warned: bool,
}

impl Recording {
    fn tried(&mut self, written: Result<()>) {
        self.failed = written.is_err().then(Instant::now);
        if let Err(e) = written
            && !self.warned
        {
            self.warned = true;
            // Not `eprintln!`: it panics when stderr goes to a file on the same full disk.
            let _ = writeln!(
                std::io::stderr(),
                "warning: {e:#}; the command goes on and keeps its slot, and kr tries again every {}s. Until then `kr queue` shows old data for it",
                RECORD_EVERY.as_secs()
            );
        }
    }
}

/// Runs the command in its own process group and returns how it ended. SIGINT, SIGTERM
/// and SIGHUP sent to kr are forwarded to the whole group. Every second kr samples the
/// command's process tree; past a limit it ends the tree, SIGTERM then SIGKILL after
/// [`hold::GRACE`] (ADR 0030). With a slot, the limits and the last progress go into
/// the slot record, for `kr queue` and for waiters should kr die. Once the command runs,
/// nothing but its end makes this return.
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
    // Before the command runs, so that whoever sees the command knows its limits.
    if let Some(slot) = slot.as_deref_mut() {
        slot.set_limits(limits)?;
    }
    let mut child = std::process::Command::new(program)
        .args(args)
        .env(HELD_VAR, format_held(held))
        .envs(extra_env.iter().copied())
        .process_group(0)
        .spawn()
        .with_context(|| format!("failed to start `{}`", command.join(" ")))?;
    kr_exec::notify_spawn(kr_exec::Spawn::Started(child.id()));
    // Record the command's process group right away, so the slot counts as held
    // ("orphan") if kr dies. The signal handlers above keep SIGINT/TERM/HUP from
    // killing kr in between; only a SIGKILL during the microseconds between spawn and
    // this write, or a write that fails, leaves the command unrecorded.
    let mut recording = Recording::default();
    let started = match slot.as_deref_mut() {
        Some(slot) => {
            recording.tried(slot.set_child_pid(child.id()));
            slot.holder().started
        }
        None => Timestamp::now(),
    };
    let pgid = libc::pid_t::try_from(child.id()).expect("it was a pid_t");
    let probe = SystemProbe;
    let mut progress: Option<Progress> = None;
    let mut sampled = Instant::now();
    let mut recorded: Option<Instant> = None;
    let mut dirty = false;
    let mut ending: Option<Ending> = None;
    let mut killed = false;
    loop {
        // Fails only when the command is gone and something else collected it. Nothing in kr
        // does; on Linux the system does if kr was started with SIGCHLD ignored.
        if let Some(status) = child.try_wait()? {
            kr_exec::notify_spawn(kr_exec::Spawn::Finished(child.id()));
            let code = status
                .code()
                .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            let Some(Ending {
                over,
                term_sample,
                snapshot,
                processes,
                ..
            }) = ending
            else {
                return Ok(Finished {
                    code,
                    reclaimed: None,
                });
            };
            // The leader is gone; end what is left of its tree.
            tree::kill_rest(&probe, child.id(), &term_sample, &snapshot);
            return Ok(Finished {
                code: hold::EXIT_RECLAIMED,
                reclaimed: Some(Reclaim { over, processes }),
            });
        }
        let signal = pending.swap(0, Ordering::SeqCst);
        if signal != 0 {
            // SAFETY: plain kill(2) on the child's process group.
            unsafe { libc::kill(-pgid, signal as libc::c_int) };
        }
        if let Some(Ending {
            term_sample,
            snapshot,
            since,
            ..
        }) = &ending
        {
            if !killed && since.elapsed() >= hold::GRACE {
                killed = true;
                // Sampled again: a process from the SIGTERM sample may be gone and its
                // ID given to another.
                tree::kill_rest(&probe, child.id(), term_sample, snapshot);
            }
        } else if progress.is_none() || sampled.elapsed() >= SAMPLE_EVERY {
            sampled = Instant::now();
            let mut moving = false;
            if let Some(sample) = probe.sample(child.id(), progress.as_ref().map(|p| &p.sample)) {
                let now = Timestamp::now();
                let next = tree::observe(progress.as_ref(), sample, now, limits.min_cpu());
                moving = progress.as_ref() != Some(&next);
                dirty |= moving;
                if let Some(over) = tree::check(&limits, started, &next, now) {
                    let snapshot = tree::snapshot(&next.sample.pids);
                    // The leader is kr's own unreaped child, so the group is still ours.
                    tree::signal_tree(Some(child.id()), &next.sample.pids, libc::SIGTERM);
                    ending = Some(Ending {
                        over,
                        term_sample: next.sample.clone(),
                        snapshot,
                        processes: next.sample.pids.len(),
                        since: Instant::now(),
                    });
                }
                progress = Some(next);
            }
            if let (Some(slot), Some(p)) = (slot.as_deref_mut(), &progress)
                && match recording.failed {
                    // The write brings along whatever is missing, so also without progress.
                    Some(tried) => tried.elapsed() >= RECORD_EVERY,
                    // A busy tree is written every few seconds; one that just went still
                    // right away, so the record shows when it stopped.
                    None => {
                        let due = recorded.is_none_or(|t| t.elapsed() >= RECORD_EVERY);
                        dirty && (!moving || due)
                    }
                }
            {
                recording.tried(slot.set_progress(p.clone()));
                recorded = Some(Instant::now());
                dirty = false;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use kr_resource::{Holder, Pool};

    use super::*;

    const LIGHT: Resource = Resource::Light;
    const LIMITS: Limits = Limits {
        stall_after_secs: Some(600),
        max_hold_secs: None,
    };

    thread_local! {
        static WHEN_STARTED: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    }

    /// Does `act` once the next command of this thread has started, before kr records it.
    /// Other tests of this program start commands too.
    fn when_started(act: impl FnOnce() + 'static) {
        WHEN_STARTED.set(Some(Box::new(act)));
        kr_exec::set_spawn_observer(|event| {
            if matches!(event, kr_exec::Spawn::Started(_))
                && let Some(act) = WHEN_STARTED.take()
            {
                act();
            }
        });
    }

    fn take_slot(pool: &Pool) -> Slot {
        let holder = Holder {
            project: None,
            task: "outer".into(),
            pid: std::process::id(),
            child_pid: None,
            child_started: None,
            started: Timestamp::now(),
            worktree: None,
            limits: None,
            progress: None,
            wants: None,
        };
        pool.try_acquire(LIGHT, 1, &holder).unwrap().unwrap()
    }

    #[test]
    fn a_command_that_just_started_finds_its_kr_and_its_limits_on_record() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let mut slot = take_slot(&pool);
        let seen = Rc::new(RefCell::new(None));
        let record = Rc::clone(&seen);
        when_started(move || *record.borrow_mut() = pool.holder(LIGHT, 1).unwrap());
        run_command(&["true".into()], Some(&mut slot), &[], &[], LIMITS).unwrap();
        let seen = seen.take().unwrap();
        assert_eq!((seen.pid, seen.child_pid), (std::process::id(), None));
        assert_eq!(seen.limits, Some(LIMITS));
    }

    #[test]
    fn a_command_that_could_not_be_recorded_is_once_that_is_possible() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let mut slot = take_slot(&pool);
        // Where kr writes a new record is something that cannot be written to.
        let in_the_way = dir.path().join("light/slot-1.json.tmp");
        let done = dir.path().join("done");
        let watcher = Rc::new(RefCell::new(None));
        let (watch, done_too) = (Rc::clone(&watcher), done.clone());
        when_started(move || {
            std::fs::create_dir(&in_the_way).unwrap();
            *watch.borrow_mut() = Some(std::thread::spawn(move || {
                let recorded = || pool.holder(LIGHT, 1).unwrap().unwrap().child_pid;
                // Long enough for a second try to fail.
                std::thread::sleep(RECORD_EVERY + Duration::from_millis(1500));
                let before = recorded();
                std::fs::remove_dir(&in_the_way).unwrap();
                let start = Instant::now();
                while recorded().is_none() && start.elapsed() < 3 * RECORD_EVERY {
                    std::thread::sleep(Duration::from_millis(50));
                }
                let after = recorded();
                std::fs::write(&done_too, "").unwrap();
                (before, after)
            }));
        });
        // One process that does next to nothing: no progress makes kr write again. It ends
        // after 40 s should this test fail.
        let wait = "for (1..400) { last if -e $ARGV[0]; select undef, undef, undef, 0.1 } exit 7";
        let command = ["perl", "-e", wait, done.to_str().unwrap()].map(str::to_owned);
        let ended = run_command(&command, Some(&mut slot), &[], &[], LIMITS).unwrap();
        assert_eq!(ended.code, 7);
        let (before, after) = watcher.take().unwrap().join().unwrap();
        assert_eq!(before, None);
        assert!(after.is_some());
        assert_eq!(after, slot.holder().child_pid);
    }
}
