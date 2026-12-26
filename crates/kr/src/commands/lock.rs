use std::os::unix::process::ExitStatusExt;
use std::process::{ExitCode, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args;
use jiff::Timestamp;
use kr_events::{Event, EventKind, RunId};
use kr_process::{Lock, Look, Machine, OwnChild, System};
use kr_resource::hold::{self as tree, Limits, Progress};
use kr_resource::{Resource, Slot};
use serde_json::json;

use super::resource_parser;
use crate::compilation_cache::ForCommand;
use crate::hold::Reclaim;
use crate::output::warn;
use crate::slots::End;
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
pub(crate) const HELD_VAR: &str = "KR_HELD";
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
            // The ancestor's kr watches the whole tree, this command included, and has the
            // slot that this command uses.
            let command = &args.command;
            let ended = run_command(command, None, &[], &held, &env, Limits::default())?;
            if !ended.left.is_empty() {
                bail!("processes {:?} are still there after SIGKILL", ended.left);
            }
            return Ok(exit_code(ended.code));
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
    let locks = [taken.slot.lock().clone()];
    let result = run_command(
        &args.command,
        Some(&mut taken.slot),
        &locks,
        &child_held,
        &env,
        limits,
    );
    let mut end = End::of(&result);
    if let Some(cache) = cache {
        end = end.with("compilation_cache", cache.event());
    }
    slots::give_back(ctx, &loaded, run_id, taken, None, end)?;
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
    /// Its processes that outlived SIGKILL. The locks it was started with stay held.
    pub left: Vec<u32>,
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
            warn(format!(
                "{e:#}; the command goes on and keeps its slot, and kr tries again every {}s. Until then `kr queue` shows old data for it",
                RECORD_EVERY.as_secs()
            ));
        }
    }
}

/// Runs the command in its own process group and returns how it ended. SIGINT, SIGTERM
/// and SIGHUP sent to kr are passed on to all of it. Every second kr samples the
/// command's process tree; past a limit it asks the tree to stop (ADR 0030). Whatever is
/// left [`kr_process::grace`] after either gets SIGKILL. With a slot, the limits and the last
/// progress go into the slot record, for `kr queue`. Once the command runs, nothing but its
/// end makes this return, and `locks` are not given back before (ADR 0036).
pub(crate) fn run_command(
    command: &[String],
    slot: Option<&mut Slot>,
    locks: &[Lock],
    held: &[(Resource, u32)],
    extra_env: &[(&str, &str)],
    limits: Limits,
) -> Result<Finished> {
    run_command_on(&Machine, command, slot, locks, held, extra_env, limits)
}

fn run_command_on(
    system: &'static (dyn System + Sync),
    command: &[String],
    mut slot: Option<&mut Slot>,
    locks: &[Lock],
    held: &[(Resource, u32)],
    extra_env: &[(&str, &str)],
    limits: Limits,
) -> Result<Finished> {
    if let Some(signal) = kr_exec::stop_signal() {
        return Ok(Finished {
            code: 128 + signal,
            reclaimed: None,
            left: Vec::new(),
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
    let mut to_start = std::process::Command::new(program);
    to_start
        .args(args)
        .env(HELD_VAR, format_held(held))
        .envs(extra_env.iter().copied());
    let mut child = OwnChild::spawn(system, &mut to_start, locks, kr_process::grace())
        .with_context(|| format!("failed to start `{}`", command.join(" ")))?;
    #[cfg(test)]
    tests::started();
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
    let mut progress: Option<Progress> = None;
    let mut sampled = Instant::now();
    let mut recorded: Option<Instant> = None;
    let mut dirty = false;
    let mut stopping = false;
    let mut reclaimed = None;
    loop {
        // Fails only when the command is gone and something else collected it. Nothing in kr
        // does; on Linux the system does if kr was started with SIGCHLD ignored.
        let look = child.look()?;
        if let Look::Over(ended) = look {
            let code = |status: ExitStatus| {
                let signal = || 128 + status.signal().unwrap_or(0);
                status.code().unwrap_or_else(signal)
            };
            let code = ended.status.map_or(128 + libc::SIGKILL, code);
            return Ok(Finished {
                code: reclaimed.map_or(code, |_| hold::EXIT_RECLAIMED),
                reclaimed,
                left: ended.left,
            });
        }
        let signal = pending.swap(0, Ordering::SeqCst);
        if signal != 0 {
            child.stop(signal as i32)?;
            stopping = true;
        }
        // If it exited, what it left may still be over a limit.
        let exited = look == Look::Exited;
        if !stopping && (exited || progress.is_none() || sampled.elapsed() >= SAMPLE_EVERY) {
            sampled = Instant::now();
            let mut moving = false;
            if let Some(sample) = child.sample() {
                let now = Timestamp::now();
                let next = tree::observe(progress.as_ref(), sample, now, limits.min_cpu());
                moving = progress.as_ref() != Some(&next);
                dirty |= moving;
                if let Some(over) = tree::check(&limits, started, &next, now) {
                    stopping = true;
                    let processes = next.sample.pids.len();
                    reclaimed = child
                        .stop(libc::SIGTERM)?
                        .then_some(Reclaim { over, processes });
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
        if exited && !stopping {
            child.leave()?;
            continue;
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
    }

    /// [`run_command`] calls this at that moment.
    pub(super) fn started() {
        if let Some(act) = WHEN_STARTED.take() {
            act();
        }
    }

    fn take_slot(pool: &Pool, res: Resource) -> Slot {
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
        pool.try_acquire(res, 1, &holder).unwrap().unwrap()
    }

    #[test]
    fn a_command_that_just_started_finds_its_kr_and_its_limits_on_record() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let mut slot = take_slot(&pool, LIGHT);
        let seen = Rc::new(RefCell::new(None));
        let record = Rc::clone(&seen);
        when_started(move || *record.borrow_mut() = pool.holder(LIGHT, 1).unwrap());
        run_command(&["true".into()], Some(&mut slot), &[], &[], &[], LIMITS).unwrap();
        let seen = seen.take().unwrap();
        assert_eq!((seen.pid, seen.child_pid), (std::process::id(), None));
        assert_eq!(seen.limits, Some(LIMITS));
    }

    #[test]
    fn a_command_that_could_not_be_recorded_is_once_that_is_possible() {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(dir.path());
        let mut slot = take_slot(&pool, LIGHT);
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
        let ended = run_command(&command, Some(&mut slot), &[], &[], &[], LIMITS).unwrap();
        assert_eq!(ended.code, 7);
        let (before, after) = watcher.take().unwrap().join().unwrap();
        assert_eq!(before, None);
        assert!(after.is_some());
        assert_eq!(after, slot.holder().child_pid);
    }

    #[test]
    fn what_a_leader_left_is_ended_if_the_slot_is_over_its_limit_by_then() {
        let dir = tempfile::tempdir().unwrap();
        let mut slot = take_slot(&Pool::new(dir.path()), LIGHT);
        let limits = Limits {
            stall_after_secs: None,
            max_hold_secs: Some(1),
        };
        // The limit comes 0.5 s after the command started, and the leader exits before kr looks
        // at limits the next time, 1 s after the first.
        std::thread::sleep(Duration::from_millis(500));
        let pid = dir.path().join("pid");
        let script = format!("sleep 30 & echo $! > '{}'; sleep 0.7", pid.display());
        let command = ["sh", "-c", &script].map(str::to_owned);
        let ended = run_command(&command, Some(&mut slot), &[], &[], &[], limits).unwrap();
        assert_eq!(ended.code, hold::EXIT_RECLAIMED);
        let left = std::fs::read_to_string(&pid).unwrap().trim().parse();
        assert_eq!(kr_process::start_time(left.unwrap()), None);
    }

    #[test]
    fn a_slot_whose_command_cannot_be_ended_is_not_given_back_and_not_waited_for() {
        // No other test here takes this one: it stays taken until the program ends.
        const RES: Resource = Resource::Device;
        let home = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            cwd: home.path().to_owned(),
            env: vec![("HOME".into(), home.path().display().to_string())],
            json: false,
        };
        let loaded = ctx.load().unwrap();
        let mut taken = slots::Taken {
            slot: take_slot(&loaded.pool(), RES),
            started: Instant::now(),
            task: "outer".into(),
        };
        let limits = Limits {
            stall_after_secs: None,
            max_hold_secs: Some(1),
        };
        let command = ["sleep", "40"].map(str::to_owned);
        let locks = [taken.slot.lock().clone()];
        let slot = Some(&mut taken.slot);
        let system = &kr_process::OneStays;
        let ended = run_command_on(system, &command, slot, &locks, &[], &[], limits).unwrap();
        assert_eq!(ended.code, hold::EXIT_RECLAIMED);
        assert_eq!(ended.left.len(), 1);

        assert!(slots::check_still_waiting(RES, 1, None).is_ok());
        let end = End::of(&Ok(ended));
        let kept = slots::give_back(&ctx, &loaded, RunId::new(), taken, None, end).unwrap_err();
        let kept = format!("{kept:#}");
        assert!(kept.contains("cannot give device slot 1 back while it runs"));
        assert!(kept.contains("still there after SIGKILL"), "{kept}");

        // Its record is still there, no event says that it went back, and nobody gets it.
        assert!(loaded.pool().holder(RES, 1).unwrap().is_some());
        assert!(!loaded.state_dir.join("events").exists());
        assert!(slots::check_still_waiting(RES, 1, None).is_err());
        assert!(slots::check_still_waiting(RES, 2, None).is_ok());
    }
}
