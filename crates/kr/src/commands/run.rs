//! `kr run` and `kr gate` (spec §6, ADR 0005): build once, then run each scenario or
//! suite on leased pool simulators, check the results against the enumeration, rerun
//! failures once, and report PASS/FAIL per item.

pub(crate) mod evidence;
pub(crate) mod named;
mod products;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::Args;
use jiff::Timestamp;
use kr_config::{
    DEFAULT_DEVICE, DEFAULT_TIMEOUT, Destination, ProjectConfig, Suite, parse_timeout,
};
use kr_events::{Event, EventKind, RunId};
use kr_exec::{Command, Output, Runner};
use kr_process::{Lock, Uncollected};
use kr_resource::{HELD_VAR, Resource};
use kr_run::decision::{Affects, Decision};
use kr_run::parts::{ItemEnd, OpenItems, PartEnd, PartOf, unaccounted};
use kr_run::rejudge::{self, Saved};
use kr_run::schedule::{self, Action, Done, Executor, LaneId, Order, WallClock};
use kr_run::{Attempt, Final, Verdict, judge, longest_first};
use kr_sim::{DeviceLocks, PoolDevice, Simctl};
use kr_xcode::{
    Enumeration, TestCase, Xcodebuild, only_testing_id, parse_test_results, results_command,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use self::named::Named;
use super::check::{self, BuildJob, Selection, Steps, with_xcode};
use super::decide;
use super::human_duration;
use super::quarantine::Quarantine;
use super::remote;
use crate::lease::{Granted, Leased, Request, Unneeded};
use crate::output::warn;
use crate::slots::End;
use crate::{Ctx, Loaded, slots};

#[derive(Debug, Args)]
#[command(after_help = EXIT_CODES)]
pub struct RunArgs {
    #[command(flatten)]
    selection: crate::selection::SelectionArgs,
    /// Scenarios and suites to run.
    #[arg(required_unless_present_any = ["decide", "changed", "only"])]
    targets: Vec<String>,

    #[command(flatten)]
    named: named::NamedArgs,

    /// Hand back decisions of an earlier run that stopped at decision points, like
    /// `kr decide`: kr gives that run's verdict from its results and runs nothing.
    #[arg(long, value_name = "ID=OPTION", requires = "reason", conflicts_with_all = ["targets", "remote", "device", "changed", "also", "explain"])]
    decide: Vec<String>,

    /// Why, for --decide.
    #[arg(long, requires = "decide")]
    reason: Option<String>,

    /// Run on this remote machine (`[remotes.<name>]` of the machine config) instead:
    /// its kr fetches the pushed branch and runs there; the result comes back here.
    #[arg(long, value_name = "NAME")]
    remote: Option<String>,

    /// Run the scenarios (and simulator test suites) on this real iPhone or iPad
    /// instead of pool simulators: its name, UDID or CoreDevice identifier. Builds once
    /// for iOS devices and reads the signing back before installing; a device lost
    /// during an item leaves the item unverified. With --remote, the device is the one
    /// on that host.
    #[arg(long, value_name = "NAME")]
    device: Option<String>,
}

#[derive(Debug, Args)]
#[command(after_help = EXIT_CODES)]
pub struct GateArgs {
    #[command(flatten)]
    selection: crate::selection::SelectionArgs,
    /// The gate to run. Default: `default`.
    name: Option<String>,

    /// Hand back decisions of an earlier run, like `kr run --decide`.
    #[arg(long, value_name = "ID=OPTION", requires = "reason", conflicts_with_all = ["name", "remote", "changed", "also", "explain"])]
    decide: Vec<String>,

    /// Why, for --decide.
    #[arg(long, requires = "decide")]
    reason: Option<String>,

    /// Run on this remote machine, like `kr run --remote`.
    #[arg(long, value_name = "NAME")]
    remote: Option<String>,
}

const EXIT_CODES: &str = "Exit codes: 0 every item passed; 1 an item failed or is unverified, or kr failed; 2 bad arguments; 4 no verdict yet: the run stopped at decision points (`decisions` in --json), hand them back with `kr decide`; 128 + n stopped by signal n.";

/// Where results go, relative to the repo root; the latest run of each item wins.
const RESULTS: &str = "build/kr/results";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub fn run(ctx: &Ctx, args: RunArgs) -> Result<ExitCode> {
    if let Some(reason) = &args.reason {
        return decide::from_flags(ctx, &args.decide, reason, "kr run --decide");
    }
    let loaded = ctx.load()?;
    let (project, root) = loaded.require_project()?;
    let mut sel = match args
        .named
        .resolve(project, args.device.as_deref(), &ctx.cwd)?
    {
        Some(named) => Selection {
            named: Some(named),
            ..Selection::default()
        },
        None => {
            let mut sel = check::select(project, &args.targets, None)?;
            crate::selection::apply(ctx, &loaded, &mut sel, &args.targets, &args.selection)?;
            sel
        }
    };
    sel.on_device = args.device.is_some();
    if let Some(host) = &args.remote {
        // The host's kr checks the device, reads the signing back and runs.
        let device = args
            .device
            .iter()
            .flat_map(|d| ["--device".to_owned(), d.clone()]);
        let kr_args = std::iter::once("run".to_owned())
            .chain(device)
            .chain(args.named.flags())
            .chain(args.selection.flags())
            .chain(args.targets)
            .collect();
        return remote::execute(ctx, &loaded, project, &root, &sel, host, kr_args);
    }
    remote::check_signing_in_ssh_session(ctx, project, &sel)?;
    if let Some(named) = &sel.named {
        named.check_device(ctx, &loaded, project)?;
    }
    let label = match &args.device {
        Some(name) => format!("run on {name}"),
        None => "run".to_owned(),
    };
    execute(
        ctx,
        &loaded,
        project,
        &root,
        &sel,
        label,
        args.device.as_deref(),
    )
}

pub fn gate(ctx: &Ctx, args: GateArgs) -> Result<ExitCode> {
    if let Some(reason) = &args.reason {
        return decide::from_flags(ctx, &args.decide, reason, "kr gate --decide");
    }
    let loaded = ctx.load()?;
    let (project, root) = loaded.require_project()?;
    let name = args.name.unwrap_or_else(|| "default".to_owned());
    if !project.gates.contains_key(&name) {
        let known: Vec<&str> = project.gates.keys().map(String::as_str).collect();
        bail!("no gate `{name}` in .kr.toml; known: {}", known.join(", "));
    }
    let mut sel = check::select(project, &[], Some(&name))?;
    crate::selection::apply(ctx, &loaded, &mut sel, &[], &args.selection)?;
    if let Some(host) = &args.remote {
        let mut kr_args = vec!["gate".to_owned(), name];
        kr_args.extend(args.selection.flags());
        return remote::execute(ctx, &loaded, project, &root, &sel, host, kr_args);
    }
    remote::check_signing_in_ssh_session(ctx, project, &sel)?;
    execute(
        ctx,
        &loaded,
        project,
        &root,
        &sel,
        format!("gate {name}"),
        None,
    )
}

/// One scenario or suite and how it ended. Saved with a run's decision points, so
/// `kr decide` can give the verdict from it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ItemResult {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) preparation: Vec<super::prepare::Report>,
    kind: String,
    pub(crate) passed: bool,
    #[serde(default)]
    pub(crate) blocking: Option<bool>,
    #[serde(default)]
    pub(crate) quarantined: Vec<String>,
    duration_ms: u64,
    device: Option<String>,
    /// passed / failed / flaky / skipped counts, for test items.
    pub(crate) tests: Option<BTreeMap<String, usize>>,
    pub(crate) flaky: Vec<String>,
    /// At most three lines on failure.
    pub(crate) summary: Vec<String>,
    /// Notes that do not fail the item (e.g. static and real enumeration disagree).
    notes: Vec<String>,
    pub(crate) xcresult: Option<PathBuf>,
    pub(crate) log: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    again_log: Option<PathBuf>,
    #[serde(skip)]
    persistent_failure: Option<serde_json::Value>,
    /// Load and memory pressure when the item started and ended.
    pub(crate) load: Option<serde_json::Value>,
    /// Set when the load was high (above `[load] per_core` × cores) during the item.
    pub(crate) high_load: Option<String>,
    /// The build job of a test item, for its input hash in the events.
    #[serde(skip)]
    job: Option<usize>,
    /// Each test of a test item: outcome, time, failure signature and category, as kr
    /// judged it (a decision does not change them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) cases: Vec<kr_run::Case>,
    /// Why the item is unverified (the device was lost during it, or the agent judged a
    /// failure an environment failure), with the count in `tests.unverified`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) unverified_reason: Option<String>,
    /// Of named tests: where each part of the item ran, in the order of its tests.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) parts: Vec<PartReport>,
    /// Of named tests: what each one's result rests on.
    #[serde(skip)]
    proof: Vec<evidence::Proof>,
    /// Set when kr itself failed while it ran the item, with its error. The item fails,
    /// but that says nothing about its tests: it counts in no statistics of them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kr_error: Option<String>,
    /// Set when the products kr was given changed while a part ran, with what happened. The
    /// item fails, whatever its tests did: kr cannot say which products they ran.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    products_changed: Option<String>,
    /// Why no test of it is known to have started ([`Start::Never`]). It has no result to
    /// count.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    not_run: Option<String>,
    /// Only failed tests fail the item: nothing else (a timeout, missing tests, an
    /// invalid rerun filter, a lost device) does. Then classifying the failures can
    /// change the verdict.
    #[serde(skip)]
    pub(crate) only_test_failures: bool,
    /// IDs of the decision points about this item (ADR 0011).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) decisions: Vec<String>,
}

/// One part of an item of named tests.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PartReport {
    /// From 1.
    part: usize,
    device: Option<String>,
    started: Timestamp,
    ended: Timestamp,
    passed: bool,
    /// How many tests it had.
    tests: usize,
    xcresult: Option<PathBuf>,
    log: Option<PathBuf>,
}

/// Whether an item had started a test, or its command, when it got its result. Every result
/// says so ([`ItemResult::new`]): what never started counts in no statistics (#128).
#[derive(Debug, Clone)]
enum Start {
    Started,
    /// Why not: also the first line of the item's summary.
    Never(String),
}

impl ItemResult {
    /// Tests from `kr run --only`, which have rules of their own (ADR 0035 §5).
    pub(crate) fn is_named(&self) -> bool {
        self.kind == named::KIND
    }

    /// The result of an item that did not pass, until more is known. The only place that makes
    /// one.
    fn new(name: &str, kind: &str, start: Start) -> Self {
        let not_run = match start {
            Start::Started => None,
            Start::Never(why) => Some(why),
        };
        Self {
            name: name.to_owned(),
            preparation: Vec::new(),
            kind: kind.to_owned(),
            passed: false,
            blocking: None,
            quarantined: Vec::new(),
            duration_ms: 0,
            device: None,
            tests: None,
            flaky: Vec::new(),
            summary: not_run.iter().cloned().collect(),
            notes: Vec::new(),
            xcresult: None,
            log: None,
            again_log: None,
            persistent_failure: None,
            load: None,
            high_load: None,
            job: None,
            cases: Vec::new(),
            unverified_reason: None,
            parts: Vec::new(),
            proof: Vec::new(),
            kr_error: None,
            products_changed: None,
            not_run,
            only_test_failures: false,
            decisions: Vec::new(),
        }
    }

    /// The device was lost during the item, so its failures say nothing about the code:
    /// they become unverified (at least one when no test got a result), and so does the
    /// item.
    fn unverified(mut self, why: String) -> Self {
        let tests = self.tests.get_or_insert_with(BTreeMap::new);
        let failed = tests.insert("failed".to_owned(), 0).unwrap_or(0)
            + tests.remove("unverified").unwrap_or(0);
        let total: usize = tests.values().sum();
        let count = if failed == 0 && total > 0 {
            for count in tests.values_mut() {
                *count = 0;
            }
            total
        } else {
            failed.max(1)
        };
        tests.insert("unverified".to_owned(), count);
        self.passed = false;
        self.only_test_failures = false;
        self.summary = std::iter::once(why.clone())
            .chain(self.summary.into_iter().filter(|line| line != &why))
            .take(3)
            .collect();
        self.unverified_reason = Some(why);
        self
    }

    /// The item failed because kr itself did, with `error`, while it ran or recorded it.
    fn kr_failed(mut self, error: &str) -> Self {
        self.summary = vec![format!(
            "kr failed while it ran this item, so it has no result: {}",
            error.lines().next().unwrap_or_default()
        )];
        self.kr_error = Some(error.to_owned());
        self
    }

    /// The result of an item from its parts' (at least one), in their order: it passed if
    /// they all did, and has all their tests. What only one part can tell (where it ran,
    /// its result bundle and log, the load) comes from the first part that did not pass,
    /// or from the first one. An item with preparation has only one part. `took` is the
    /// item's time from its first part's start to its last one's end; parts on several
    /// devices overlap.
    fn merged(mut parts: Vec<Self>, took: Duration) -> Self {
        if parts.len() == 1 {
            return parts.remove(0);
        }
        let telling = parts.iter().position(|p| !p.passed).unwrap_or(0);
        let only_test_failures = parts.iter().all(|p| p.passed || p.only_test_failures);
        let some_ran = parts.iter().any(|p| p.not_run.is_none());
        let mut whole = parts[telling].clone();
        whole.not_run.take_if(|_| some_ran);
        whole.only_test_failures = !whole.passed && only_test_failures;
        whole.duration_ms = took.as_millis() as u64;
        whole.tests = None;
        whole.flaky.clear();
        whole.summary.clear();
        whole.notes.clear();
        whole.cases.clear();
        whole.parts.clear();
        whole.proof.clear();
        for part in parts {
            for (outcome, count) in part.tests.into_iter().flatten() {
                *whole
                    .tests
                    .get_or_insert_default()
                    .entry(outcome)
                    .or_default() += count;
            }
            whole.flaky.extend(part.flaky);
            whole.summary.extend(part.summary);
            whole.notes.extend(part.notes);
            whole.cases.extend(part.cases);
            whole.parts.extend(part.parts);
            whole.proof.extend(part.proof);
            whole.high_load = whole.high_load.or(part.high_load);
            whole.unverified_reason = whole.unverified_reason.or(part.unverified_reason);
            whole.products_changed = whole.products_changed.or(part.products_changed);
        }
        whole.summary.truncate(3);
        whole
    }

    pub(crate) fn blocking(&self) -> bool {
        self.blocking.unwrap_or(!self.passed)
    }

    pub(crate) fn unverified_count(&self) -> usize {
        self.tests
            .as_ref()
            .and_then(|t| t.get("unverified"))
            .copied()
            .unwrap_or(0)
    }
}

/// A scenario or test suite to run on a simulator (or on this Mac).
#[derive(Debug, Clone)]
pub(crate) struct WorkItem {
    pub(crate) name: String,
    pub(crate) kind: &'static str,
    /// Pool device kind; `None` runs on this Mac.
    pub(crate) device: Option<String>,
    job: usize,
    only: Vec<String>,
    skip: Vec<String>,
    timeout: Duration,
    /// For a class of named tests: its tests as the device listed them.
    tests: Option<Vec<String>>,
    /// Why it has no tests to run although it was asked for: it fails.
    missing: Option<String>,
}

impl WorkItem {
    /// The result of the item from what its parts came to.
    fn concluded(&self, mut r: ItemResult, named: Option<&Named>) -> ItemResult {
        if let Some(tests) = &self.tests {
            r = named::all_listed_ran(r, tests);
        }
        if let Some(named) = named {
            named.advise(&mut r);
        }
        r
    }
}

/// What a lane does with its device.
#[derive(Debug, Clone)]
enum Work {
    /// Find out which tests were named, and split them into parts.
    List(Named),
    Part(Part),
}

impl Work {
    /// Device kind; `None` runs on this Mac.
    fn device(&self) -> Option<&String> {
        match self {
            Self::List(named) => Some(&named.kind),
            Self::Part(part) => part.item.device.as_ref(),
        }
    }

    /// The parts that stand for it when it never runs.
    fn parts(self) -> Vec<Part> {
        match self {
            Self::List(named) => named.unlisted(),
            Self::Part(part) => vec![part],
        }
    }
}

/// What a lane runs: some of an item's tests, in one `test-without-building` call on one
/// device (ADR 0035).
#[derive(Debug, Clone)]
struct Part {
    item: WorkItem,
    of: PartOf,
    /// `-only-testing` identifiers of its tests; none for every test of the item.
    only: Vec<String>,
    /// How long its tests should take; `None` goes by the item's own history.
    estimate: Option<Duration>,
}

impl Part {
    /// The only part of the run's `n`-th item: a scenario or suite is never split.
    fn whole((n, item): (usize, WorkItem)) -> Self {
        Self {
            only: item.only.clone(),
            of: PartOf::whole(n),
            estimate: None,
            item,
        }
    }
}

struct Shared<'a> {
    quarantine: &'a Quarantine,
    preparation: super::prepare::SharedInstances<'a>,
    ctx: &'a Ctx,
    loaded: &'a Loaded,
    project: &'a ProjectConfig,
    root: &'a Path,
    jobs: &'a [BuildJob],
    /// Input hash of each job, recorded again after a rebuild.
    hashes: &'a [Option<String>],
    runner: &'a Arc<dyn Runner>,
    simctl: Simctl,
    developer_dir: Option<&'a Path>,
    run_id: RunId,
    /// What the run's items ran with, without the item's own part (see [`identity_of`]).
    identity: serde_json::Value,
    /// The pool, once the simulator phase has read it.
    pool: OnceLock<Vec<PoolDevice>>,
    /// Jobs whose missing test products this run has rebuilt (once each).
    rebuilt: Mutex<BTreeSet<usize>>,
    /// How the parts of the items still running ended so far.
    open_items: Mutex<OpenItems<ItemResult>>,
    /// Items a stop signal ended midway.
    interrupted: Mutex<Vec<String>>,
    /// Items a stop signal kept from starting.
    not_started: Mutex<Vec<String>>,
    /// Items a lane was running when it failed, with the lane's error.
    lane_errors: Mutex<BTreeMap<String, String>>,
    /// The parts, by item and number, whose tests or command were started.
    started: Mutex<BTreeSet<(String, usize)>>,
    /// The tests the run was asked for by name.
    named: Option<&'a Named>,
    /// What they turned out to be, once a device has listed them.
    listed: OnceLock<named::Listed>,
    /// The products it runs, if kr did not build them.
    given: Option<products::Given>,
    /// The real device the run's items run on (`kr run --device`).
    device: Option<kr_device::Device>,
}

/// Runs, and if a stop signal (SIGINT, SIGTERM, SIGHUP) ends it, records that, reports
/// what finished and exits with 128 + the signal number.
fn execute(
    ctx: &Ctx,
    loaded: &Loaded,
    project: &ProjectConfig,
    root: &Path,
    sel: &Selection,
    label: String,
    device: Option<&str>,
) -> Result<ExitCode> {
    let quarantine = Quarantine::load(root)?;
    kr_exec::catch_stop_signals()?;
    let run_id = RunId::new();
    quarantine.observe(loaded, root, run_id)?;
    let mut sel = sel.clone();
    if let Some(selection) = &mut sel.selection {
        for (i, decision) in selection.decisions.iter_mut().enumerate() {
            decision.id = format!("{run_id}-{}", i + 1);
        }
    }
    let result = execute_run(
        ctx,
        loaded,
        project,
        root,
        &sel,
        &label,
        run_id,
        device,
        &quarantine,
    );
    match (result, kr_exec::stop_signal()) {
        // Stopped before any item ran, e.g. while building.
        (Err(e), Some(signal)) => {
            tracing::info!("stopped: {e:#}");
            let stop = Stopped {
                signal,
                interrupted: Vec::new(),
                not_started: sel.names(),
            };
            stop.record(loaded, run_id, &[])?;
            stop.report(ctx, &label, &[])?;
            Ok(stop.exit_code())
        }
        (Err(e), None) => {
            run_end(
                loaded,
                run_id,
                &label,
                &json!({ "ok": false, "error": format!("{e:#}") }),
            )?;
            Err(e)
        }
        (Ok(code), _) => Ok(code),
    }
}

/// Every run that is not aborted ends with this event, also when kr itself fails, so a
/// run that did not finish is visible.
fn run_end(loaded: &Loaded, run_id: RunId, label: &str, fields: &serde_json::Value) -> Result<()> {
    let mut fields = fields.clone();
    fields["label"] = json!(label);
    loaded.events().append(&Event::now(
        run_id,
        loaded.project(),
        EventKind::RunEnd,
        fields,
    ))
}

/// The first event of a run: what it runs and who asked for it (ADR 0010). `previous`
/// is the last run from the same worktree, to tell whether this request waited for
/// that one's result.
pub(crate) fn run_start(
    ctx: &Ctx,
    loaded: &Loaded,
    root: &Path,
    sel: &Selection,
    label: &str,
    run_id: RunId,
) -> Result<()> {
    let worktree = root.display().to_string();
    let events = loaded
        .events()
        .read_since(Timestamp::now() - jiff::SignedDuration::from_hours(24))
        .unwrap_or_default();
    let previous = events
        .iter()
        .rfind(|e| {
            e.kind == EventKind::RunStart && e.fields["requester"]["worktree"] == *worktree
        })
        .map(|start| {
            let ended = events.iter().find(|e| {
                e.run_id == start.run_id
                    && matches!(e.kind, EventKind::RunEnd | EventKind::RunAborted)
            });
            json!({
                "run_id": start.run_id,
                "ended_ms_ago": ended.map(|e| Timestamp::now().duration_since(e.ts).as_millis().max(0) as u64),
            })
        });
    loaded.events().append(&Event::now(
        run_id,
        loaded.project(),
        EventKind::RunStart,
        json!({
            "label": label,
            "targets": sel.names(),
            "requester": {
                "agent": ctx.env_var("KR_REQUESTER").or_else(|| ctx.env_var("AI_AGENT")),
                "worktree": worktree,
                // SAFETY: getppid has no preconditions.
                "parent_pid": unsafe { libc::getppid() },
            },
            "previous": previous,
            "selection": sel.selection,
        }),
    ))
}

/// What every item of the run ran with (ADR 0010): the code (git tree), Xcode, kr and
/// the effective configuration. A value kr cannot find is null.
fn identity(
    ctx: &Ctx,
    loaded: &Loaded,
    root: &Path,
    runner: &dyn Runner,
    developer_dir: Option<&Path>,
) -> serde_json::Value {
    let tree = runner
        .run(
            &Command::new("git")
                .args(["rev-parse", "HEAD^{tree}"])
                .current_dir(root),
        )
        .ok()
        .filter(|o| o.success())
        .map(|o| o.stdout.trim().to_owned());
    let xcode = developer_dir.and_then(|dir| {
        kr_machine::find_xcodes(&ctx.applications_dir())
            .into_iter()
            .find(|x| x.developer_dir() == dir)
            .map(|x| json!({ "version": x.version, "build": x.build }))
    });
    let config_hash = serde_json::to_vec(&loaded.config)
        .ok()
        .map(|c| blake3::hash(&c).to_hex().to_string());
    json!({
        "tree": tree,
        "xcode": xcode,
        "kr_version": env!("CARGO_PKG_VERSION"),
        "config_hash": config_hash,
    })
}

const LOAD_SAMPLE: Duration = Duration::from_secs(15);

/// Records the machine load every [`LOAD_SAMPLE`] from its start until dropped, so
/// failures can be set against the load while they happened (ADR 0010).
struct LoadSampler {
    stop: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LoadSampler {
    fn start(loaded: &Loaded, run_id: RunId) -> Self {
        let events = loaded.events();
        let project = loaded.project().map(str::to_owned);
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            loop {
                if let Some((load, pressure)) = kr_machine::sample_load() {
                    let _ = events.append(&Event::now(
                        run_id,
                        project.as_deref(),
                        EventKind::LoadSample,
                        json!({ "load": load, "pressure": pressure }),
                    ));
                }
                if stopped.recv_timeout(LOAD_SAMPLE) != Err(mpsc::RecvTimeoutError::Timeout) {
                    break;
                }
            }
        });
        Self {
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for LoadSampler {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// How a stop signal left the run.
pub(crate) struct Stopped {
    signal: i32,
    interrupted: Vec<String>,
    not_started: Vec<String>,
}

impl Stopped {
    fn name(&self) -> String {
        match self.signal {
            libc::SIGINT => "SIGINT".to_owned(),
            libc::SIGTERM => "SIGTERM".to_owned(),
            libc::SIGHUP => "SIGHUP".to_owned(),
            n => format!("signal {n}"),
        }
    }

    fn exit_code(&self) -> ExitCode {
        ExitCode::from(u8::try_from(128 + self.signal).unwrap_or(1))
    }

    fn record(&self, loaded: &Loaded, run_id: RunId, finished: &[ItemResult]) -> Result<()> {
        loaded.events().append(&Event::now(
            run_id,
            loaded.project(),
            EventKind::RunAborted,
            json!({
                "signal": self.name(),
                "interrupted": self.interrupted,
                "not_started": self.not_started,
                "finished": finished.iter().map(|r| &r.name).collect::<Vec<_>>(),
            }),
        ))
    }

    fn json(&self) -> serde_json::Value {
        json!({
            "signal": self.name(),
            "interrupted": self.interrupted,
            "not_started": self.not_started,
        })
    }

    /// For the human report: `ABORTED: <label> (SIGTERM) · interrupted: … · not started: …`.
    fn line(&self, label: &str) -> String {
        let mut line = format!("ABORTED: {label} ({})", self.name());
        if !self.interrupted.is_empty() {
            line += &format!(" · interrupted: {}", self.interrupted.join(", "));
        }
        if !self.not_started.is_empty() {
            line += &format!(" · not started: {}", self.not_started.join(", "));
        }
        line
    }

    /// The report when nothing finished.
    fn report(&self, ctx: &Ctx, label: &str, results: &[ItemResult]) -> Result<()> {
        if ctx.json {
            crate::output::print_json(&json!({
                "ok": false,
                "label": label,
                "items": results,
                "aborted": self.json(),
            }))?;
        } else {
            println!("{}", self.line(label));
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_run(
    ctx: &Ctx,
    loaded: &Loaded,
    project: &ProjectConfig,
    root: &Path,
    sel: &Selection,
    label: &str,
    run_id: RunId,
    device: Option<&str>,
    quarantine: &Quarantine,
) -> Result<ExitCode> {
    let started = Instant::now();
    let runner = ctx.runner()?;
    run_start(ctx, loaded, root, sel, label, run_id)?;
    if let Some(selection) = &sel.selection {
        for d in &selection.decisions {
            decide::record_default(ctx, loaded, run_id, d)?;
        }
    }
    // Before building: a device that cannot run tests fails the run at once.
    let mut sel = sel.clone();
    let device = match device {
        Some(name) => {
            let inspected = super::device::inspect(ctx, loaded, runner.as_ref(), name)?;
            inspected.require()?;
            for m in inspected.missing.iter().filter(|m| m.warning) {
                eprintln!("warning: {}; {}", m.message, m.next);
            }
            sel.device = inspected.device.udid.clone();
            Some(inspected.device)
        }
        None => None,
    };
    let sel = &sel;
    let _sampler = LoadSampler::start(loaded, run_id);
    let developer_dir = loaded.developer_dir(ctx)?;
    let mut identity = identity(ctx, loaded, root, runner.as_ref(), developer_dir.as_deref());
    let jobs = check::build_jobs(project, sel)?;
    let mut steps = Steps {
        loaded,
        run_id,
        command: "run",
        results: Vec::new(),
        cached: Vec::new(),
    };

    // Build once: only what changed, holding a build slot only while building.
    let hashes = check::job_hashes(
        project,
        root,
        &jobs,
        runner.as_ref(),
        developer_dir.as_deref(),
    );
    let given = sel.named.as_ref().and_then(|n| n.xctestrun.as_deref());
    let given = given.map(products::Given::read).transpose()?;
    if let Some(given) = &given {
        identity["products_hash"] = json!(given.hash);
    }
    let mut built = true;
    if !check::stale(&jobs, &hashes, root, &mut steps).is_empty() {
        let task = sel.named.as_ref().map_or(label, |named| &named.task);
        let task = format!("{task} build");
        let taken = slots::take(ctx, loaded, &runner, run_id, Resource::Build, &task)?;
        // Someone may have built the same inputs while this run waited.
        let todo = check::stale(&jobs, &hashes, root, &mut steps);
        let result = check::build(
            project,
            root,
            &todo,
            runner.as_ref(),
            developer_dir.as_deref(),
            &taken,
            &mut steps,
        );
        let end = End::ok(matches!(result, Ok(true)));
        slots::give_back(ctx, loaded, run_id, taken, None, end)?;
        built = result?;
    }
    if built {
        built = check::verify(
            project,
            root,
            &jobs,
            runner.as_ref(),
            developer_dir.as_deref(),
            loaded,
            &mut steps,
        )?;
    }
    if !built {
        run_end(
            loaded,
            run_id,
            label,
            &json!({ "ok": false, "passed": 0, "total": 0, "build_failed": true, "duration_ms": started.elapsed().as_millis() as u64 }),
        )?;
        report_build_failure(ctx, label, &steps.results, sel.selection.as_ref())?;
        return Ok(ExitCode::FAILURE);
    }

    let shared = Shared {
        quarantine,
        preparation: super::prepare::SharedInstances::new(project, &sel.scenarios),
        ctx,
        loaded,
        project,
        root,
        jobs: &jobs,
        hashes: &hashes,
        runner: &runner,
        simctl: Simctl::new(Arc::clone(&runner), developer_dir.clone()),
        developer_dir: developer_dir.as_deref(),
        run_id,
        identity,
        pool: OnceLock::new(),
        rebuilt: Mutex::new(BTreeSet::new()),
        open_items: Mutex::default(),
        interrupted: Mutex::default(),
        not_started: Mutex::default(),
        lane_errors: Mutex::default(),
        started: Mutex::default(),
        named: sel.named.as_ref(),
        listed: OnceLock::new(),
        given,
        device,
    };
    let mut results: Vec<ItemResult> = Vec::new();
    // Build suites passed when their build did.
    for name in &sel.suites {
        if let Suite::Build { .. } = &project.suites[name] {
            // Its build did.
            let mut r = ItemResult::new(name, "suite", Start::Started);
            r.passed = true;
            results.push(r);
        }
    }
    for name in &sel.suites {
        if let Suite::Command { run, dir, timeout } = &project.suites[name] {
            if kr_exec::stop_signal().is_some() {
                shared.not_started.lock().unwrap().push(name.clone());
                continue;
            }
            match run_command_suite(&shared, name, run, dir.as_deref(), timeout.as_deref()) {
                Ok(r) => results.push(r),
                Err(_) if kr_exec::stop_signal().is_some() => {
                    shared.interrupted.lock().unwrap().push(name.clone());
                }
                Err(e) => {
                    let r = failed(&shared, name, "suite", PartOf::whole(0), None, &e);
                    item_event(&shared, &r)?;
                    results.push(r);
                }
            }
        }
    }
    let work = match &sel.named {
        Some(named) => vec![Work::List(named.clone())],
        None => scheduled(&shared, work_items(project, sel, &jobs)?),
    };
    results.extend(run_work(&shared, work)?);
    shared.preparation.finish();
    for r in &mut results {
        for report in &mut r.preparation {
            if let Some(key) = &report.shared
                && let Some(mut final_report) = shared.preparation.report(key)
            {
                final_report.step = report.step;
                *report = final_report;
            }
        }
        if let Some(why) = r.preparation.iter().find_map(|p| p.reason.clone()) {
            *r = r.clone().unverified(why);
        }
        quarantine.apply(r);
        if !r.preparation.is_empty() {
            item_event(&shared, r)?;
        }
    }

    fail_unaccounted(&shared, sel, &mut results)?;
    let evidence = sel.named.as_ref().map(|_| evidence::Evidence {
        dir: root.join(evidence::run_dir(run_id)),
        disabled: shared
            .listed
            .get()
            .map(|listed| listed.disabled.clone())
            .unwrap_or_default(),
    });

    // Report in the order of the selection.
    let order = selected(&shared, sel);
    results.sort_by_key(|r| {
        order
            .iter()
            .position(|n| *n == r.name)
            .unwrap_or(order.len())
    });
    if let Some(signal) = kr_exec::stop_signal() {
        let stop = Stopped {
            signal,
            interrupted: shared.interrupted.into_inner().unwrap(),
            not_started: shared.not_started.into_inner().unwrap(),
        };
        stop.record(loaded, run_id, &results)?;
        let (build, build_text) = build_summary(&steps, shared.given.as_ref());
        report(
            ctx,
            &Summary {
                evidence: evidence.as_ref(),
                selection: sel.selection.as_ref(),
                label,
                build: &build,
                build_text: &build_text,
                elapsed: started.elapsed(),
            },
            &results,
            false,
            Some(&stop),
            &[],
        )?;
        return Ok(stop.exit_code());
    }
    // Where kr's rules end: failures it has not seen wait for the agent (ADR 0011).
    for r in &mut results {
        quarantine.apply(r);
    }
    let history = decide::history(loaded);
    let mut decisions = sel
        .selection
        .as_ref()
        .map(|s| s.decisions.clone())
        .unwrap_or_default();
    decisions.extend(decide::raise(
        &history,
        run_id,
        &mut results,
        decisions.len(),
    ));
    if let Some(selection) = &sel.selection
        && selection.explain
    {
        for r in &mut results {
            r.notes.extend(
                selection
                    .reasons
                    .get(&r.name)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
    }
    let quarantine_history = super::report::history(loaded)?;
    let suggestions = quarantine.suggestions(
        &quarantine_history,
        loaded.project(),
        run_id,
        &results,
        decisions.len(),
    );
    for d in &suggestions {
        decide::record_default(ctx, loaded, run_id, d)?;
    }
    decisions.extend(suggestions);
    decide::reconcile(loaded, run_id, &history)?;
    super::quarantine::reconcile(loaded, run_id, &quarantine_history)?;
    let pending: Vec<&Decision> = decisions
        .iter()
        .filter(|d| d.affects == Affects::Conclusion)
        .collect();
    let ok = pending.is_empty() && results.iter().all(|r| !r.blocking());
    let mut end = json!({
        "ok": ok,
        "passed": results.iter().filter(|r| r.passed).count(),
        "total": results.len(),
        "quarantined": results.iter().map(|r| r.quarantined.len()).sum::<usize>(),
        "duration_ms": started.elapsed().as_millis() as u64,
    });
    if !pending.is_empty() {
        end["decisions_pending"] = json!(pending.len());
    }
    let (build, build_text) = build_summary(&steps, shared.given.as_ref());
    let summary = Summary {
        evidence: evidence.as_ref(),
        selection: sel.selection.as_ref(),
        label,
        build: &build,
        build_text: &build_text,
        elapsed: started.elapsed(),
    };
    decide::record(loaded, run_id, &summary, &results, &decisions)?;
    run_end(loaded, run_id, label, &end)?;
    report(
        ctx,
        &summary,
        &results,
        ok,
        None,
        &decisions.iter().collect::<Vec<_>>(),
    )?;
    Ok(if !pending.is_empty() {
        ExitCode::from(crate::output::DECISIONS_PENDING)
    } else if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(crate) fn work_items(
    project: &ProjectConfig,
    sel: &Selection,
    jobs: &[BuildJob],
) -> Result<Vec<WorkItem>> {
    let job_of = |dir: &Path, scheme: &str| {
        jobs.iter()
            .position(|j| j.dir == dir && j.scheme == scheme && j.action == "build-for-testing")
            .context("internal: no build for this item")
    };
    let mut items = Vec::new();
    for name in &sel.scenarios {
        let s = &project.scenarios[name];
        let scheme = project.project.scheme.as_deref().unwrap_or("");
        items.push(WorkItem {
            name: name.clone(),
            kind: "scenario",
            device: Some(
                s.device
                    .clone()
                    .unwrap_or_else(|| DEFAULT_DEVICE.to_owned()),
            ),
            job: job_of(Path::new(""), scheme)?,
            only: s.only.clone(),
            skip: s.skip.clone(),
            timeout: s
                .timeout
                .as_deref()
                .and_then(parse_timeout)
                .unwrap_or(DEFAULT_TIMEOUT),
            tests: None,
            missing: None,
        });
    }
    for name in &sel.suites {
        if let Suite::Test {
            dir,
            scheme,
            only,
            skip,
            destination,
            device,
            timeout,
        } = &project.suites[name]
        {
            items.push(WorkItem {
                name: name.clone(),
                kind: "suite",
                device: match destination {
                    Destination::Simulator => {
                        Some(device.clone().unwrap_or_else(|| DEFAULT_DEVICE.to_owned()))
                    }
                    Destination::Macos => None,
                },
                job: job_of(dir.as_deref().unwrap_or(Path::new("")), scheme)?,
                only: only.clone(),
                skip: skip.clone(),
                timeout: timeout
                    .as_deref()
                    .and_then(parse_timeout)
                    .unwrap_or(DEFAULT_TIMEOUT),
                tests: None,
                missing: None,
            });
        }
    }
    Ok(items)
}

/// A command suite, with the same high-load treatment as test items.
fn run_command_suite(
    s: &Shared<'_>,
    name: &str,
    run: &str,
    dir: Option<&Path>,
    timeout: Option<&str>,
) -> Result<ItemResult> {
    let started = Instant::now();
    let per_core = s.loaded.config.machine.load.per_core;
    let sample = || kr_machine::read_hardware(s.runner.as_ref()).ok();
    let before = sample();
    let mut r = run_command_suite_once(s, name, run, dir, timeout, false)?;
    let after = sample();
    r.high_load = [&before, &after]
        .into_iter()
        .flatten()
        .find_map(|hw| hw.overloaded(per_core));
    if let (false, Some(reason)) = (r.passed, r.high_load.clone()) {
        let again = run_command_suite_once(s, name, run, dir, timeout, true)?;
        s.loaded.events().append(&Event::now(
            s.run_id,
            s.loaded.project(),
            EventKind::Rerun,
            json!({
                "item": name, "whole_item": true, "attempt": 2,
                "reason": format!("failed during high load ({reason})"),
                "passed": again.passed, "log": r.log, "again_log": again.log,
            }),
        ))?;
        r.again_log = again.log.clone();
        if again.passed {
            r.passed = true;
            r.summary.clear();
            r.flaky.push(format!(
                "{name} (failed during high load ({reason}); passed when run again)"
            ));
        } else {
            r.notes.push(format!(
                "failed during high load ({reason}); failed again when run again"
            ));
        }
    }
    r.duration_ms = started.elapsed().as_millis() as u64;
    item_event(s, &r)?;
    Ok(r)
}

fn run_command_suite_once(
    s: &Shared<'_>,
    name: &str,
    run: &str,
    dir: Option<&Path>,
    timeout: Option<&str>,
    again: bool,
) -> Result<ItemResult> {
    let started = Instant::now();
    let suffix = if again { ".again" } else { "" };
    let log = s
        .loaded
        .run_dir(s.run_id)
        .join(format!("{name}{suffix}.log"));
    let cmd = Command::new("sh")
        .args(["-c", run])
        .current_dir(s.root.join(dir.unwrap_or(Path::new(""))))
        .timeout(timeout.and_then(parse_timeout).unwrap_or(COMMAND_TIMEOUT));
    let out = s.starting(name, PartOf::whole(0), || s.runner.run_logged(&cmd, &log))?;
    let mut r = ItemResult::new(name, "suite", Start::Started);
    r.passed = out.success();
    r.duration_ms = started.elapsed().as_millis() as u64;
    r.log = Some(log);
    if !r.passed {
        r.summary = if out.timed_out {
            vec!["timed out".to_owned()]
        } else {
            kr_xcode::error_summary(&format!("{}{}", out.stdout, out.stderr))
        };
    }
    Ok(r)
}

/// The items the run was asked for. Of named tests: their classes, once they are listed.
fn selected(s: &Shared<'_>, sel: &Selection) -> Vec<String> {
    let listed = s.listed.get().map(|listed| listed.items.clone());
    listed.unwrap_or_else(|| sel.names())
}

/// Fails every selected item that has no result although no stop signal kept it from one:
/// kr itself failed while it ran the item, and without this the run would pass without it
/// (#125). The only place that looks for them, whatever lost them.
fn fail_unaccounted(s: &Shared<'_>, sel: &Selection, results: &mut Vec<ItemResult>) -> Result<()> {
    let lost: Vec<String> = {
        let interrupted = s.interrupted.lock().unwrap();
        let not_started = s.not_started.lock().unwrap();
        let ended = results.iter().map(|r| &r.name);
        let selected = selected(s, sel);
        unaccounted(
            selected.iter().map(String::as_str),
            ended
                .chain(interrupted.iter())
                .chain(not_started.iter())
                .map(String::as_str),
        )
        .into_iter()
        .map(str::to_owned)
        .collect()
    };
    for name in lost {
        let kind = if sel.named.is_some() {
            named::KIND
        } else if sel.scenarios.contains(&name) {
            "scenario"
        } else {
            "suite"
        };
        let error = s.lane_errors.lock().unwrap().get(&name).cloned();
        let error = error.unwrap_or_else(|| "no lane reported an error".to_owned());
        let start = s.start_of(&name, None, &error);
        let mut r = ItemResult::new(&name, kind, start).kr_failed(&error);
        without_results(s, &mut r);
        s.quarantine.apply(&mut r);
        item_event(s, &r)?;
        results.push(r);
    }
    Ok(())
}

/// The parts of the items, longest first by their recent runs.
fn scheduled(s: &Shared<'_>, items: Vec<WorkItem>) -> Vec<Work> {
    let history = durations(s.loaded);
    longest_first(items, |i| history.get(&i.name).copied())
        .into_iter()
        .enumerate()
        .map(Part::whole)
        .map(Work::Part)
        .collect()
}

/// Runs simulator work in lanes (one leased device each, at most `sim` capacity at
/// once), in its order; work on this Mac one after another. An item that errors fails on
/// its own; a lane that errors fails the items it could not run. After a stop signal
/// nothing starts. Returns the results of the items that have one.
fn run_work(s: &Shared<'_>, work: Vec<Work>) -> Result<Vec<ItemResult>> {
    let (mac, sim): (Vec<Work>, Vec<Work>) = work.into_iter().partition(|w| w.device().is_none());
    let mut results = Vec::new();
    for part in mac.into_iter().flat_map(Work::parts) {
        let result = if kr_exec::stop_signal().is_some() {
            end_part(s, &part, PartEnd::NotStarted)?
        } else {
            run_part_or_fail(s, &part, None)?
        };
        results.extend(result);
    }
    if sim.is_empty() {
        return Ok(results);
    }
    if kr_exec::stop_signal().is_some() {
        for part in sim.into_iter().flat_map(Work::parts) {
            results.extend(end_part(s, &part, PartEnd::NotStarted)?);
        }
        return Ok(results);
    }
    if let Some(device) = &s.device {
        run_on_device(s, device, sim, &mut results)?;
        return Ok(results);
    }
    // Also the devices beyond this worktree's `count` that the pool has (ADR 0034).
    let simctl = &s.simctl;
    let mut pool =
        kr_sim::existing_and_planned(s.project, &simctl.runtimes()?, &simctl.devices()?)?;
    let one = s.named.and_then(|named| named.device.as_ref());
    if let Some(one) = one {
        pool.retain(|d| d.name == *one);
    }
    let pool = s.pool.get_or_init(|| pool);
    let capacity = s.loaded.capacity(Resource::Sim, s.runner.as_ref())? as usize;
    let mut collected = Vec::new();
    // Kinds without devices fail right away.
    let mut nowhere = Vec::new();
    let mut devices = BTreeMap::new();
    let mut queues = schedule::queues(sim, |w| w.device().cloned().unwrap_or_default());
    queues.retain(|kind, queue| {
        let count = kr_sim::candidates(pool, kind).len();
        if count == 0 {
            let what = one.map_or_else(|| format!("`{kind}` simulator"), |n| format!("`{n}`"));
            let why = format!("no usable {what} in the pool; run `kr pool sync` and `kr doctor`");
            let parts = queue.drain(..).flat_map(Work::parts);
            nowhere.extend(parts.map(|part| (part, why.clone())));
        }
        devices.insert(kind.clone(), count);
        count > 0
    });
    for (part, why) in nowhere {
        let r = ItemResult::new(&part.item.name, part.item.kind, Start::Never(why));
        collected.extend(end_part(s, &part, PartEnd::Done(r))?);
    }
    let lanes = schedule::lanes(queues, &devices, capacity, Order::IpadFirst, |kind| {
        is_ipad(s.project, kind)
    });
    let locks = DeviceLocks::new(kr_sim::locks_dir(&s.loaded.state_dir));
    let outcome = std::thread::scope(|scope| {
        let (tx, rx) = mpsc::channel();
        let mut exec = RealLanes {
            s,
            pool,
            locks: &locks,
            estimates: durations(s.loaded),
            scope,
            kinds: lanes.order.clone(),
            unneeded: lanes.order.iter().map(|_| Arc::default()).collect(),
            capacity: capacity as u32,
            held: lanes.order.iter().map(|_| Held::default()).collect(),
            yielding: BTreeMap::new(),
            tx,
            rx,
        };
        schedule::drive(lanes, &mut exec, &WallClock::start())
    });
    collected.extend(outcome.done);
    for (kind, left) in outcome.left {
        let left: Vec<Part> = left.into_iter().flat_map(Work::parts).collect();
        if kr_exec::stop_signal().is_some() {
            for part in &left {
                collected.extend(end_part(s, part, PartEnd::NotStarted)?);
            }
            continue;
        }
        // Every lane of this kind failed before the queue was empty.
        let why = outcome
            .errors
            .iter()
            .find(|(k, _)| *k == kind)
            .map_or_else(|| "no lane ran it".to_owned(), |(_, e)| format!("{e:#}"));
        for part in &left {
            let why = Start::Never(format!("not run: the `{kind}` lane failed: {why}"));
            let r = ItemResult::new(&part.item.name, part.item.kind, why);
            collected.extend(end_part(s, part, PartEnd::Done(r))?);
        }
    }
    for (kind, e) in &outcome.errors {
        if kr_exec::stop_signal().is_none() {
            eprintln!("warning: a `{kind}` lane failed: {e:#}");
        }
    }
    results.extend(collected);
    Ok(results)
}

/// Runs the items one after another on the run's real device, holding its one slot.
/// Before each item, kr connects to the device; an item it cannot reach is unverified.
fn run_on_device(
    s: &Shared<'_>,
    device: &kr_device::Device,
    work: Vec<Work>,
    results: &mut Vec<ItemResult>,
) -> Result<()> {
    let udid = device.udid.as_deref().unwrap_or(&device.identifier);
    let task = match s.named {
        Some(named) => named.task.clone(),
        None => format!("run on {}", device.name),
    };
    let taken = slots::take_device(s.ctx, s.loaded, s.runner, s.run_id, udid, &task)?;
    let on = On {
        name: &device.name,
        udid,
        locks: std::slice::from_ref(taken.slot.lock()),
        held: &taken.held,
    };
    let ok = run_all_on_device(s, on, work, results);
    let end = match &ok {
        Ok(ok) => End::ok(*ok),
        Err(_) => End::exit(None),
    };
    // As for a lane: what it kept from running has failed already.
    if let Err(e) = slots::give_back(s.ctx, s.loaded, s.run_id, taken, None, end) {
        warn(format!("{e:#}"));
    }
    ok.map(|_| ())
}

/// Whether all passed.
fn run_all_on_device(
    s: &Shared<'_>,
    device: On<'_>,
    work: Vec<Work>,
    results: &mut Vec<ItemResult>,
) -> Result<bool> {
    let mut ok = true;
    let mut parts = Vec::new();
    for work in work {
        parts.extend(match work {
            Work::List(named) if kr_exec::stop_signal().is_none() && device_lost(s)?.is_none() => {
                named::plan(s, &named, device)?.0
            }
            other => other.parts(),
        });
    }
    for part in &parts {
        let not_run = |why: String| {
            let start = Start::Never(why);
            let mut r = ItemResult::new(&part.item.name, part.item.kind, start);
            r.device = Some(device.name.to_owned());
            r.job = Some(part.item.job);
            r
        };
        let result = if kr_exec::stop_signal().is_some() {
            end_part(s, part, PartEnd::NotStarted)?
        } else if let Err(why) = device.check() {
            let r = not_run(format!("not run: {} cannot be used: {why}", device.name));
            end_part(s, part, PartEnd::Done(r))?
        } else if let Some(why) = device_lost(s)? {
            let why = format!("{why}; the item did not start");
            let r = not_run(why.clone()).unverified(why);
            end_part(s, part, PartEnd::Done(r))?
        } else {
            run_part_or_fail(s, part, Some(device))?
        };
        if let Some(r) = result {
            ok &= r.passed;
            results.push(r);
        }
    }
    Ok(ok)
}

/// Where a part runs, and what it uses there: the slot and, of a lane, its simulator. The
/// commands of the part are started with these locks (ADR 0036).
#[derive(Clone, Copy)]
struct On<'a> {
    name: &'a str,
    udid: &'a str,
    locks: &'a [Lock],
    /// The slots around those commands.
    held: &'a kr_resource::Held,
}

impl On<'_> {
    /// Fails if something that ran there could not be ended: nothing more may run there.
    fn check(&self) -> Result<(), Uncollected> {
        self.locks.iter().try_for_each(Lock::check)
    }
}

/// For a run on a real device: why the device cannot be reached now, or `None` if it
/// can (or the run is not on a device).
fn device_lost(s: &Shared<'_>) -> Result<Option<String>> {
    let Some(device) = &s.device else {
        return Ok(None);
    };
    Ok(match super::device::reach(s.runner.as_ref(), device)? {
        kr_device::Reach::Unreachable(why) => Some(format!(
            "lost {}: {}",
            device.name,
            why.trim_end_matches('.')
        )),
        kr_device::Reach::Locked => Some(format!("{} locked itself", device.name)),
        // Over another transport than at the start (e.g. Wi-Fi after the cable was
        // pulled), the test runner's connection broke even though devicectl reaches it.
        kr_device::Reach::Unlocked => {
            let now = super::device::transport(s.runner.as_ref(), device)?;
            match (&device.transport, now) {
                (Some(start), Some(now)) if *start != now => Some(format!(
                    "lost {}: it was connected over {start} when the run started and is now on {now}",
                    device.name
                )),
                _ => None,
            }
        }
    })
}

/// iPad kinds' lanes queue first (ADR 0010).
pub(crate) fn is_ipad(project: &ProjectConfig, kind: &str) -> bool {
    project
        .simulators
        .devices
        .get(kind)
        .is_some_and(|k| k.device_type.contains("iPad"))
}

/// The real lanes: `sim` slots and pool simulators taken together, and
/// [`run_part_or_fail`]. Actions that wait run on their own thread and report back.
struct RealLanes<'scope, 'env, 'data> {
    s: &'env Shared<'data>,
    pool: &'env [PoolDevice],
    locks: &'env DeviceLocks,
    /// Expected duration of each item, from history.
    estimates: BTreeMap<String, Duration>,
    scope: &'scope std::thread::Scope<'scope, 'env>,
    /// Per lane; extra lanes are added as they come.
    kinds: Vec<String>,
    /// Per lane, set when it should stop queueing.
    unneeded: Vec<Arc<AtomicBool>>,
    /// Of `sim`.
    capacity: u32,
    held: Vec<Held>,
    /// The devices lanes are giving back because somebody waits.
    yielding: BTreeMap<LaneId, String>,
    tx: mpsc::Sender<Report>,
    rx: mpsc::Receiver<Report>,
}

impl<'scope, 'env, 'data> RealLanes<'scope, 'env, 'data> {
    /// Makes room for `lane`, which the run did not have from the start: one more of the
    /// kind of its first lane.
    fn add_lanes_to(&mut self, lane: LaneId) {
        while self.held.len() <= lane {
            self.kinds.push(self.kinds[0].clone());
            self.unneeded.push(Arc::default());
            self.held.push(Held::default());
        }
    }

    /// Runs `f` on its own thread and reports its end; a panic fails the lane instead
    /// of leaving the scheduler waiting.
    fn spawn(&self, lane: LaneId, f: impl FnOnce() -> Report + Send + 'scope) {
        let tx = self.tx.clone();
        self.scope.spawn(move || {
            let report =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|panic| {
                    let why = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("no message");
                    Report::done(Done::Failed(
                        lane,
                        anyhow::anyhow!("internal: the lane's thread panicked: {why}"),
                    ))
                });
            let _ = tx.send(report);
        });
    }
}

/// What a lane holds between its actions.
#[derive(Default)]
struct Held {
    /// Before the slot, as it goes back first, should this be dropped.
    leased: Option<Leased>,
    /// Taken with the slot, not booted yet.
    device: Option<Granted>,
    taken: Option<slots::Taken>,
    /// The items it is running or listing.
    items: Vec<String>,
}

impl Held {
    /// What a lane that runs something has.
    fn of_its_own(&self) -> (&Leased, &slots::Taken) {
        let both = self.leased.as_ref().zip(self.taken.as_ref());
        both.expect("a lane runs leased")
    }
}

/// An action's end, with what the lane now holds.
struct Report {
    done: Done<Work, ItemResult>,
    leased: Option<Leased>,
    /// Taken with the slot, not booted yet.
    device: Option<Granted>,
    taken: Option<slots::Taken>,
}

impl Report {
    fn done(done: Done<Work, ItemResult>) -> Self {
        Self {
            done,
            leased: None,
            device: None,
            taken: None,
        }
    }
}

impl<'scope, 'env, 'data> Executor for RealLanes<'scope, 'env, 'data> {
    type Item = Work;
    type Output = ItemResult;

    fn start(&mut self, action: Action<Work>) {
        let s = self.s;
        match action {
            Action::Take(lane) => {
                self.add_lanes_to(lane);
                let task = match s.named {
                    Some(named) => named.task.clone(),
                    None => format!("run {} lane", self.kinds[lane]),
                };
                let one = s.named.and_then(|named| named.device.as_ref());
                let selection = one.map(|name| json!({ "by": "name", "value": name }));
                let (locks, pool, tx) = (self.locks, self.pool, self.tx.clone());
                let (kind, unneeded) = (self.kinds[lane].clone(), self.unneeded[lane].clone());
                self.spawn(lane, move || {
                    let taken =
                        Request::new(&kind, selection, pool, locks).and_then(|mut request| {
                            request.announce_if_exact_is_taken(s.ctx);
                            request.unneeded = Some(&unneeded);
                            request.lane = Some(lane);
                            request.on_wait = Some(Box::new(move || {
                                let _ = tx.send(Report::done(Done::SteppedAside(lane)));
                            }));
                            slots::take_with_device(
                                s.ctx,
                                s.loaded,
                                s.runner,
                                s.run_id,
                                &task,
                                &mut request,
                            )
                        });
                    match taken {
                        Ok((taken, device)) => Report {
                            taken: Some(taken),
                            device: Some(device),
                            ..Report::done(Done::Taken(lane))
                        },
                        Err(e) if e.is::<Unneeded>() => Report::done(Done::GaveUp(lane)),
                        Err(e) => Report::done(Done::Failed(lane, e)),
                    }
                });
            }
            Action::TakeSpare(lane) => {
                self.add_lanes_to(lane);
                let named = s.named.expect("only runs of named tests get extra lanes");
                let task = format!("{} (extra lane {})", named.task, lane + 1);
                let (locks, pool) = (self.locks, self.pool);
                let (kind, unneeded) = (self.kinds[lane].clone(), self.unneeded[lane].clone());
                self.spawn(lane, move || {
                    let look = || -> Result<Report> {
                        let request = Request::new(&kind, None, pool, locks)?;
                        loop {
                            // Also set after a stop signal.
                            if unneeded.load(Ordering::Relaxed) {
                                return Ok(Report::done(Done::GaveUp(lane)));
                            }
                            let taken = slots::take_spare(
                                s.ctx, s.loaded, s.runner, s.run_id, &task, &request, lane,
                            )?;
                            if let Some((taken, device)) = taken {
                                return Ok(Report {
                                    taken: Some(taken),
                                    device: Some(device),
                                    ..Report::done(Done::Taken(lane))
                                });
                            }
                            std::thread::sleep(slots::POLL);
                        }
                    };
                    look().unwrap_or_else(|e| Report::done(Done::Failed(lane, e)))
                });
            }
            Action::Lease(lane) => {
                let held = std::mem::take(&mut self.held[lane]);
                let (taken, device) = held.taken.zip(held.device).expect("a lane took both");
                self.spawn(lane, move || boot(s, lane, taken, device));
            }
            Action::Run(lane, work) => {
                let (leased, taken) = self.held[lane].of_its_own();
                let (name, udid) = (leased.name().to_owned(), leased.udid().to_owned());
                let locks = [taken.slot.lock().clone(), leased.lock().clone()];
                let held = taken.held.clone();
                let items = work.clone().parts();
                self.held[lane].items = items.into_iter().map(|p| p.item.name).collect();
                self.spawn(lane, move || {
                    let device = On {
                        name: &name,
                        udid: &udid,
                        locks: &locks,
                        held: &held,
                    };
                    let done = match &work {
                        Work::List(named) => {
                            named::plan(s, named, device).map(|(parts, lanes)| Done::Found {
                                lane,
                                items: parts.into_iter().map(Work::Part).collect(),
                                lanes,
                            })
                        }
                        Work::Part(part) => {
                            run_part_or_fail(s, part, Some(device)).map(|r| Done::Ran(lane, r))
                        }
                    };
                    Report::done(done.unwrap_or_else(|e| Done::Failed(lane, e)))
                });
            }
            Action::Release(lane, ok) => {
                let held = std::mem::take(&mut self.held[lane]);
                let why = if ok { Why::Done } else { Why::Failed };
                self.spawn(lane, move || Report::done(release(s, lane, held, why)));
            }
            Action::Yield(lane) => {
                let held = std::mem::take(&mut self.held[lane]);
                let device = held.leased.as_ref().map(|l| l.udid().to_owned());
                self.yielding.extend(device.map(|udid| (lane, udid)));
                self.spawn(lane, move || {
                    Report::done(release(s, lane, held, Why::Yielded))
                });
            }
            Action::GiveBack(lane) => {
                let held = std::mem::take(&mut self.held[lane]);
                let taken = held.taken.expect("a lane gives back a slot");
                let device = held.device.map_or(Ok(()), |device| {
                    device.give_back(s.loaded, s.run_id, &taken.task)
                });
                let end = End::ok(true);
                let back = slots::give_back(s.ctx, s.loaded, s.run_id, taken, None, end);
                let done = match device.and(back) {
                    Ok(()) => Done::Released(lane),
                    Err(e) => Done::Failed(lane, e),
                };
                let _ = self.tx.send(Report::done(done));
            }
        }
    }

    fn wait(&mut self) -> Done<Work, ItemResult> {
        let report = self.rx.recv().expect("lane threads report back");
        let lane = match &report.done {
            Done::Taken(l) | Done::SteppedAside(l) | Done::GaveUp(l) => *l,
            Done::Leased(l) | Done::Ran(l, _) | Done::Released(l) => *l,
            Done::Found { lane, .. } | Done::Failed(lane, _) => *lane,
        };
        if matches!(report.done, Done::Released(_) | Done::Failed(..)) {
            self.yielding.remove(&lane);
        }
        let items = std::mem::take(&mut self.held[lane].items);
        if let Done::Failed(_, e) = &report.done {
            let mut errors = self.s.lane_errors.lock().unwrap();
            for item in items {
                errors.entry(item).or_insert_with(|| format!("{e:#}"));
            }
        }
        if report.taken.is_some() {
            self.held[lane].taken = report.taken;
        }
        if report.device.is_some() {
            self.held[lane].device = report.device;
        }
        if report.leased.is_some() {
            self.held[lane].leased = report.leased;
        }
        report.done
    }

    fn stopped(&self) -> bool {
        kr_exec::stop_signal().is_some()
    }

    fn unneeded(&mut self, lane: LaneId) {
        self.unneeded[lane].store(true, Ordering::Relaxed);
    }

    fn check(&self, lane: LaneId) -> Result<()> {
        let (leased, taken) = self.held[lane].of_its_own();
        leased.lock().check()?;
        Ok(taken.slot.lock().check()?)
    }

    fn wanted(&mut self, lane: LaneId) -> bool {
        let Some(leased) = &self.held[lane].leased else {
            return false;
        };
        let coming: Vec<String> = self.yielding.values().cloned().collect();
        let pool = self.s.loaded.pool();
        let look = || {
            let is_free = |udid: &str| crate::lease::is_free(self.locks, udid);
            let (sim, capacity) = (Resource::Sim, self.capacity);
            let wanted = pool.is_wanted(sim, capacity, leased.udid(), &coming, is_free);
            wanted.unwrap_or_else(|e| {
                tracing::warn!("cannot tell whether anybody waits for a simulator: {e:#}");
                false
            })
        };
        // Whoever has just got a device leaves the queue a moment later: look twice.
        look() && {
            std::thread::sleep(Duration::from_millis(100));
            look()
        }
    }

    fn chose(&mut self, lane: LaneId, queue: &VecDeque<Work>) {
        let parts = || {
            queue.iter().filter_map(|work| match work {
                Work::Part(part) => Some(part),
                Work::List(_) => None,
            })
        };
        // Listing the tests is no choice between items.
        let Some(first) = parts().next() else {
            return;
        };
        let estimate = |part: &Part| {
            let estimate = part.estimate.as_ref();
            estimate
                .or_else(|| self.estimates.get(&part.item.name))
                .map(|d| d.as_millis() as u64)
        };
        let _ = self.s.loaded.events().append(&Event::now(
            self.s.run_id,
            self.s.loaded.project(),
            EventKind::ScheduleDecision,
            json!({
                "lane": lane,
                "kind": self.kinds[lane],
                "item": first.item.name,
                "estimate_ms": estimate(first),
                "candidates": parts()
                    .map(|p| json!({ "item": p.item.name, "estimate_ms": estimate(p) }))
                    .collect::<Vec<_>>(),
                "rule": "longest_first",
            }),
        ));
    }
}

/// Boots the device a lane took with its slot; gives both back if that fails.
fn boot(s: &Shared<'_>, lane: LaneId, taken: slots::Taken, device: Granted) -> Report {
    let leased = device.boot(
        s.loaded,
        s.run_id,
        &s.simctl,
        &taken.task,
        taken.slot.index(),
    );
    match leased {
        Ok(leased) => Report {
            done: Done::Leased(lane),
            leased: Some(leased),
            device: None,
            taken: Some(taken),
        },
        Err(e) => {
            let back = slots::give_back(s.ctx, s.loaded, s.run_id, taken, None, End::exit(None));
            Report::done(Done::Failed(lane, back.err().unwrap_or(e)))
        }
    }
}

/// Why a lane gives its device back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Done,
    Failed,
    /// Somebody else waits.
    Yielded,
}

/// Shuts the lane's device down and gives it and the slot back.
fn release(s: &Shared<'_>, lane: LaneId, held: Held, why: Why) -> Done<Work, ItemResult> {
    let end = match why {
        Why::Done | Why::Failed => End::ok(why == Why::Done),
        Why::Yielded => End::ok(true).with("yielded", json!(true)),
    };
    let taken = held.taken.expect("a lane gives back a slot");
    match slots::give_back(s.ctx, s.loaded, s.run_id, taken, held.leased, end) {
        Ok(()) => Done::Released(lane),
        Err(e) => Done::Failed(lane, e),
    }
}

/// Mean duration of each item's recent runs, from events of the past 14 days.
pub(crate) fn durations(loaded: &Loaded) -> BTreeMap<String, Duration> {
    let since = Timestamp::now() - jiff::SignedDuration::from_hours(24 * 14);
    let mut all: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for e in loaded.events().read_since(since).unwrap_or_default() {
        if e.is_item_sample()
            && let (Some(name), Some(ms)) =
                (e.fields["item"].as_str(), e.fields["duration_ms"].as_u64())
        {
            all.entry(name.to_owned()).or_default().push(ms);
        }
    }
    all.into_iter()
        .map(|(k, v)| {
            let recent = &v[v.len().saturating_sub(5)..];
            (
                k,
                Duration::from_millis(recent.iter().sum::<u64>() / recent.len() as u64),
            )
        })
        .collect()
}

/// Records the end of an item: its quarantine state with its saved verdict, and the event.
fn item_event(s: &Shared<'_>, r: &ItemResult) -> Result<()> {
    super::quarantine::save_state(r)?;
    item_end(s, r)
}

fn item_end(s: &Shared<'_>, r: &ItemResult) -> Result<()> {
    s.loaded.events().append(&Event::now(
        s.run_id,
        s.loaded.project(),
        EventKind::ItemEnd,
        {
            let mut fields = json!({
                "item": r.name,
                "kind": r.kind,
                "passed": r.passed,
                "blocking": r.blocking(),
                "quarantined": r.quarantined,
                "duration_ms": r.duration_ms,
                "device": r.device,
                "tests": r.tests,
                "flaky": r.flaky,
                "load": r.load,
                "high_load": r.high_load,
                "xcresult": r.xcresult,
                "log": r.log,
                "again_log": r.again_log,
                "cases": r.cases,
                "identity": identity_of(s, r),
            });
            if let Some(why) = &r.unverified_reason {
                fields["unverified_reason"] = json!(why);
            }
            if let Some(error) = &r.kr_error {
                fields["kr_error"] = json!(error);
            }
            if let Some(what) = &r.products_changed {
                fields["products_changed"] = json!(what);
            }
            if let Some(why) = &r.not_run {
                fields["not_run"] = json!(why);
            }
            if !r.parts.is_empty() {
                fields["parts"] = json!(r.parts);
            }
            if !r.preparation.is_empty() {
                fields["preparation"] = json!(r.preparation);
            }
            fields
        },
    ))
}

/// The run's identity with the item's part: its build inputs and its simulator, or
/// the real device's OS and model.
fn identity_of(s: &Shared<'_>, r: &ItemResult) -> serde_json::Value {
    let device = s
        .pool
        .get()
        .and_then(|pool| pool.iter().find(|d| Some(&d.name) == r.device.as_ref()));
    let mut identity = s.identity.clone();
    identity["input_hash"] = json!(r.job.and_then(|j| s.hashes[j].clone()));
    identity["runtime"] = json!(device.map(|d| &d.runtime));
    identity["device_type"] = json!(device.map(|d| &d.device_type));
    if let Some(real) = s
        .device
        .as_ref()
        .filter(|d| Some(&d.name) == r.device.as_ref())
    {
        identity["runtime"] = json!(
            real.os_version
                .as_ref()
                .map(|v| format!("{} {v}", real.platform))
        );
        identity["device_type"] = json!(real.model.as_ref().unwrap_or(&real.device_type));
    }
    identity
}

fn results_dir(item: &str) -> PathBuf {
    Path::new(RESULTS).join(item)
}

impl Shared<'_> {
    /// Does `run`, which starts the tests of a part or the command of a suite.
    fn starting<T>(&self, item: &str, of: PartOf, run: impl FnOnce() -> Result<T>) -> Result<T> {
        let part = (item.to_owned(), of.index);
        // Before: kr may crash while they run.
        let first = self.started.lock().unwrap().insert(part.clone());
        run().inspect_err(|_| {
            // It could not be started.
            if first {
                self.started.lock().unwrap().remove(&part);
            }
        })
    }

    /// Whether the part, or any part, of an item had started when `why` ended it.
    fn start_of(&self, item: &str, part: Option<usize>, why: &str) -> Start {
        let started = self.started.lock().unwrap();
        let this = |(name, index): &(String, usize)| {
            name == item && part.is_none_or(|part| part == *index)
        };
        if started.iter().any(this) {
            Start::Started
        } else {
            Start::Never(why.to_owned())
        }
    }
}

/// Runs one part; an error fails just its item (Krill #125: one error lost every
/// verdict of a finished run). Returns the item's result if this was its last part.
fn run_part_or_fail(
    s: &Shared<'_>,
    part: &Part,
    device: Option<On<'_>>,
) -> Result<Option<ItemResult>> {
    let end = match run_part(s, part, device) {
        Ok(r) => PartEnd::Done(r),
        Err(e) => end_on_error(s, part, device.map(|d| d.name), &e)?,
    };
    end_part(s, part, end)
}

/// How a part ends that an error kept from finishing.
fn end_on_error(
    s: &Shared<'_>,
    part: &Part,
    device: Option<&str>,
    error: &anyhow::Error,
) -> Result<PartEnd<ItemResult>> {
    if kr_exec::stop_signal().is_some() {
        return Ok(PartEnd::Interrupted);
    }
    let item = &part.item;
    let r = failed(s, &item.name, item.kind, part.of, device, error);
    Ok(PartEnd::Done(match device_lost(s)? {
        Some(why) => ItemResult {
            job: Some(item.job),
            ..r
        }
        .unverified(format!("{why}; the item did not finish")),
        None => r,
    }))
}

/// Records how a part ended. If it was the last of its item, records the item's end and
/// returns its result, unless a stop signal left it without one. An end kr cannot record
/// fails just this item, wherever it ran.
fn end_part(s: &Shared<'_>, part: &Part, end: PartEnd<ItemResult>) -> Result<Option<ItemResult>> {
    let stopped = |items: &Mutex<Vec<String>>| {
        items.lock().unwrap().push(part.item.name.clone());
        Ok(None)
    };
    let end = match end {
        PartEnd::Done(mut r) if part.item.tests.is_some() => {
            let dir = evidence::part_dir(s.run_id, &part.item.name, part.of);
            evidence::account_for(&mut r, &s.root.join(dir), part.of, &part.only);
            PartEnd::Done(r)
        }
        end => end,
    };
    let end = s.open_items.lock().unwrap().end(part.of, end);
    let mut r = match end {
        None => return Ok(None),
        Some(ItemEnd::Interrupted) => return stopped(&s.interrupted),
        Some(ItemEnd::NotStarted) => return stopped(&s.not_started),
        Some(ItemEnd::Done(parts, took)) => part
            .item
            .concluded(ItemResult::merged(parts, took), s.named),
    };
    s.quarantine.apply(&mut r);
    // One with preparation ends after the cleanup of what it shares.
    if !r.preparation.is_empty() {
        return Ok(Some(r));
    }
    let Err(e) = item_event(s, &r) else {
        return Ok(Some(r));
    };
    let PartEnd::Done(mut r) = end_on_error(s, part, r.device.as_deref(), &e)? else {
        return stopped(&s.interrupted);
    };
    if r.unverified_reason.is_none() {
        r = r.kr_failed(&format!("{e:#}"));
    }
    without_results(s, &mut r);
    s.quarantine.apply(&mut r);
    // The saved verdict may be what could not be written; the event says enough.
    let _ = super::quarantine::save_state(&r);
    item_end(s, &r)?;
    Ok(Some(r))
}

/// Adds the tests of every part of an item of named tests to its result, which has lost
/// what they came to.
fn without_results(s: &Shared<'_>, r: &mut ItemResult) {
    let Some(listed) = s.listed.get().filter(|_| r.is_named()) else {
        return;
    };
    for (of, tests) in &listed.parts {
        if listed.items[of.item] == r.name {
            let dir = evidence::part_dir(s.run_id, &r.name, *of);
            evidence::account_for(r, &s.root.join(dir), *of, tests);
        }
    }
}

/// The failed result of an item for an error that kept it from finishing.
fn failed(
    s: &Shared<'_>,
    name: &str,
    kind: &'static str,
    of: PartOf,
    device: Option<&str>,
    error: &anyhow::Error,
) -> ItemResult {
    let error = format!("{error:#}");
    let mut r = ItemResult::new(name, kind, s.start_of(name, Some(of.index), &error));
    r.device = device.map(str::to_owned);
    r.summary = vec![error];
    r.log = if kind == named::KIND {
        let dir = s.root.join(evidence::part_dir(s.run_id, name, of));
        Some(dir.join(evidence::LOG)).filter(|log| log.exists())
    } else {
        Some(s.loaded.run_dir(s.run_id).join(name))
    };
    r
}

/// Test products can disappear while a run waits (Krill: a workspace deleted midway).
/// Before each item: if they are gone, rebuild them once under a `build` slot.
/// `Ok(Some(note))` after a rebuild; `Err` says why the item cannot run and what to do.
/// Products kr was given are not kr's to build: they must be the same as at the start.
fn ensure_products(
    s: &Shared<'_>,
    item: &WorkItem,
    on: Option<On<'_>>,
) -> Result<Option<String>, String> {
    if let Some(given) = &s.given {
        let changed = |what| format!("the test products changed during the run: {what}");
        return given.check().map(|()| None).map_err(changed);
    }
    let job = &s.jobs[item.job];
    let products = job.products(s.root);
    let present = || job.xctestrun(s.root).is_ok();
    if present() {
        return Ok(None);
    }
    let rebuilt_note = "test products were missing before the item started; rebuilt them";
    // One lane rebuilds; the others wait here and find the products back.
    let mut rebuilt = s.rebuilt.lock().unwrap();
    if present() {
        return Ok(Some(rebuilt_note.to_owned()));
    }
    let still_missing = format!(
        "test products are still missing after rebuilding them once ({}); something deletes them during the run: stop it, run `kr check`, then run again",
        products.display()
    );
    if !rebuilt.insert(item.job) {
        return Err(still_missing);
    }
    let event = |kind, fields| {
        s.loaded
            .events()
            .append(&Event::now(s.run_id, s.loaded.project(), kind, fields))
            .map_err(|e| format!("{e:#}"))
    };
    event(
        EventKind::ProductsMissing,
        json!({ "item": item.name, "products": products }),
    )?;
    let mut steps = Steps {
        loaded: s.loaded,
        run_id: s.run_id,
        command: "run",
        results: Vec::new(),
        cached: Vec::new(),
    };
    let built = (|| -> Result<bool> {
        let task = format!("run rebuild {}", job.scheme);
        let mut taken = slots::take(s.ctx, s.loaded, s.runner, s.run_id, Resource::Build, &task)?;
        // It carries only the slot it builds in, but is started by a lane that has more.
        if let Some(on) = on {
            taken.held = on.held.and(&taken.slot);
        }
        let todo = [(job, s.hashes[item.job].clone())];
        let result = check::build(
            s.project,
            s.root,
            &todo,
            s.runner.as_ref(),
            s.developer_dir,
            &taken,
            &mut steps,
        );
        let end = End::ok(matches!(result, Ok(true)));
        slots::give_back(s.ctx, s.loaded, s.run_id, taken, None, end)?;
        result
    })();
    let ok = matches!(built, Ok(true)) && present();
    event(
        EventKind::ProductsRebuilt,
        json!({ "item": item.name, "ok": ok }),
    )?;
    match built {
        Err(e) => Err(format!(
            "test products were missing ({}) and rebuilding them failed: {e:#}; run `kr check`, then run again",
            products.display()
        )),
        Ok(false) => {
            let failed = steps.results.iter().find(|r| !r.ok);
            let log = failed
                .and_then(|r| r.log.as_ref())
                .map(|l| format!(" (log: {})", l.display()))
                .unwrap_or_default();
            Err(format!(
                "test products were missing ({}) and rebuilding them failed{log}; fix the build with `kr check`, then run again",
                products.display()
            ))
        }
        Ok(true) if ok => Ok(Some(rebuilt_note.to_owned())),
        Ok(true) => Err(still_missing),
    }
}

/// Runs one part, with its item's preparation around it, and samples the machine load
/// before and after. A failure during high load (`[load] per_core`) is marked as such and
/// the whole item runs once more; if it passes then, the item counts as flaky. A solo
/// rerun that failed with normal load measured before and after it already proves a
/// persistent failure (ADR 0003).
fn run_part(s: &Shared<'_>, part: &Part, device: Option<On<'_>>) -> Result<ItemResult> {
    let started = Instant::now();
    let item = &part.item;
    let first = s.open_items.lock().unwrap().start(part.of);
    if first {
        s.loaded.events().append(&Event::now(
            s.run_id,
            s.loaded.project(),
            EventKind::ItemStart,
            json!({
                "item": item.name,
                "kind": item.kind,
                "device": device.map(|d| d.name),
                "concurrency": slots::concurrency(s.loaded),
            }),
        ))?;
    }
    if let Some(why) = &item.missing {
        let mut r = ItemResult::new(&item.name, item.kind, Start::Never(why.clone()));
        r.device = device.map(|d| d.name.to_owned());
        r.log = Some(
            s.root
                .join(evidence::run_dir(s.run_id))
                .join("enumerate.log"),
        )
        .filter(|log| log.exists());
        return Ok(r);
    }
    let began = Timestamp::now();
    let steps = s
        .project
        .scenarios
        .get(&item.name)
        .filter(|_| item.kind == "scenario")
        .map(|scenario| scenario.prepare.as_slice())
        .unwrap_or_default();
    let dir = s.loaded.run_dir(s.run_id).join(&item.name);
    let mut instances = Vec::new();
    let mut reports = Vec::new();
    for (index, step) in steps.iter().enumerate() {
        let shared = step.shared.is_some();
        let mut env = vec![
            ("KR_RUN_ID".into(), s.run_id.to_string()),
            ("KR_PROJECT".into(), s.project.project.name.clone()),
            (
                "KR_SCENARIO".into(),
                if shared {
                    String::new()
                } else {
                    item.name.clone()
                },
            ),
            (
                "KR_DEVICE_UDID".into(),
                if shared {
                    ""
                } else {
                    device.map(|d| d.udid).unwrap_or("")
                }
                .into(),
            ),
            (
                "KR_RUN_DIR".into(),
                s.loaded.run_dir(s.run_id).display().to_string(),
            ),
        ];
        // It does not carry their locks: a service would keep them. But a `kr lock` in it must
        // not wait for the slot its own lane has. What several scenarios share is told those of
        // the lane that starts it; once that gave them back, they count for nothing.
        env.extend(device.map(|on| (HELD_VAR.into(), on.held.to_string())));
        let start = |users| {
            super::prepare::Instance::start(
                super::prepare::Context {
                    runner: s.runner.as_ref(),
                    root: s.root,
                    events: s.loaded.events(),
                    run_id: s.run_id,
                    project: s.project.project.name.clone(),
                },
                step,
                &dir,
                index,
                env,
                users,
            )
        };
        let mut report = if let Some(key) = &step.shared {
            s.preparation.acquire(key, &item.name, start)
        } else {
            instances.push(start(vec![item.name.clone()]));
            instances.last().unwrap().report.clone()
        };
        report.step = index;
        let failed = report.reason.is_some();
        reports.push(report);
        if failed {
            break;
        }
    }
    let failed = reports.iter().find_map(|i| i.reason.clone());
    let result = match failed {
        Some(why) => {
            let start = Start::Never(why.clone());
            Ok(ItemResult::new(&item.name, item.kind, start).unverified(why))
        }
        None => run_part_tests(s, part, device),
    };
    for (index, step) in steps.iter().enumerate().rev() {
        if let Some(key) = &step.shared {
            s.preparation.release_step(key, &item.name);
        } else if let Some(instance) = instances.iter_mut().find(|i| i.report.step == index) {
            instance.finish();
        }
    }
    s.preparation.release(&item.name);
    let mut r = match result {
        Ok(r) => r,
        Err(e) if !reports.is_empty() => {
            if kr_exec::stop_signal().is_some() {
                s.interrupted.lock().unwrap().push(item.name.clone());
            }
            let start = s.start_of(&item.name, Some(part.of.index), &format!("{e:#}"));
            let mut failed = ItemResult::new(&item.name, item.kind, start);
            failed.summary = vec![format!("{e:#}")];
            failed.log = Some(dir.clone());
            if kr_exec::stop_signal().is_some() {
                failed.unverified(format!("scenario interrupted: {e:#}"))
            } else if let Some(why) = device_lost(s)? {
                failed.unverified(format!("{why}; the item did not finish"))
            } else {
                failed
            }
        }
        Err(e) => return Err(e),
    };
    for instance in &instances {
        reports[instance.report.step] = instance.report.clone();
    }
    r.preparation = reports;
    if !steps.is_empty() {
        r.job = Some(item.job);
        r.device = device.map(|d| d.name.to_owned());
    }
    if let Some(why) = r.preparation.iter().find_map(|p| p.reason.clone()) {
        r.log = r.preparation.first().map(|p| p.log.clone());
        r = r.unverified(why);
    }
    if kr_exec::stop_signal().is_some() && !steps.is_empty() {
        let mut interrupted = s.interrupted.lock().unwrap();
        if !interrupted.contains(&item.name) {
            interrupted.push(item.name.clone());
        }
    }
    r.duration_ms = started.elapsed().as_millis() as u64;
    if item.tests.is_some() {
        r.parts = vec![PartReport {
            part: part.of.index + 1,
            device: r.device.clone(),
            started: began,
            ended: Timestamp::now(),
            passed: r.passed,
            tests: part.only.len(),
            xcresult: r.xcresult.clone(),
            log: r.log.clone(),
        }];
    }
    Ok(r)
}

fn run_part_tests(s: &Shared<'_>, part: &Part, device: Option<On<'_>>) -> Result<ItemResult> {
    let started = Instant::now();
    let item = &part.item;
    let rebuilt = match ensure_products(s, item, device) {
        Ok(note) => note,
        Err(why) => {
            let mut r = ItemResult::new(&item.name, item.kind, Start::Never(why));
            r.device = device.map(|d| d.name.to_owned());
            r.job = Some(item.job);
            r.duration_ms = started.elapsed().as_millis() as u64;
            return Ok(r);
        }
    };
    let per_core = s.loaded.config.machine.load.per_core;
    let sample = || kr_machine::read_hardware(s.runner.as_ref()).ok();
    let before = sample();
    let mut r = run_part_once(s, part, device, "")?;
    if !r.passed
        && let Some(why) = device_lost(s)?
    {
        r.notes.extend(rebuilt);
        r.duration_ms = started.elapsed().as_millis() as u64;
        let r = r.unverified(format!("{why}; the item did not finish"));
        return Ok(r);
    }
    if !r.passed && s.device.is_some() && mentions_ui_automation(&r) {
        r.notes.push(
            "on a device, kAXError usually means UI Automation is off: on the device, Settings > Developer > Enable UI Automation, then run again"
                .to_owned(),
        );
    }
    if let Some(device) = s.device.as_ref().filter(|_| !r.passed)
        && let Some(note) = not_in_profile(s.project, device, &r)
    {
        r.notes.push(note);
    }
    let after = sample();
    let high = [&before, &after]
        .into_iter()
        .flatten()
        .find_map(|hw| hw.overloaded(per_core));
    let state = |hw: &Option<kr_machine::Hardware>| {
        hw.as_ref()
            .map(|h| json!({ "load": h.load, "pressure": h.pressure }))
    };
    r.load = Some(json!({ "start": state(&before), "end": state(&after) }));
    if let (false, Some(reason)) = (r.passed || r.is_named(), &high) {
        if let Some(evidence) = &r.persistent_failure {
            s.loaded.events().append(&Event::now(
                s.run_id,
                s.loaded.project(),
                EventKind::Rerun,
                json!({
                    "item": item.name,
                    "whole_item": true,
                    "skipped": true,
                    "reason": "persistent test failure after individual rerun under normal load",
                    "solo_rerun": evidence,
                }),
            ))?;
        } else {
            let note = format!("failed during high load ({reason})");
            s.loaded.events().append(&Event::now(
                s.run_id,
                s.loaded.project(),
                EventKind::Rerun,
                json!({
                    "item": item.name,
                    "whole_item": true,
                    "reason": note,
                    "attempt": 2,
                    "xcresult": s.root.join(&s.jobs[item.job].dir)
                        .join(results_dir(&format!("{}-again", item.name)))
                        .join("run.xcresult"),
                }),
            ))?;
            let mut again = run_part_once(s, part, device, "again")?;
            if again.passed {
                again.flaky.push(format!(
                    "{} (whole item: {note}; passed when run again)",
                    item.name
                ));
                again.load = r.load.take();
                r = again;
            } else {
                r.not_run.take_if(|_| again.not_run.is_none());
                r.notes.push(format!("{note}; failed again when run again"));
            }
        }
    }
    r.high_load = high;
    r.notes.extend(rebuilt);
    r.duration_ms = started.elapsed().as_millis() as u64;
    Ok(r)
}

/// True if a failed item's summary or run log has kAXError: UI tests could not drive the
/// app (pitfalls P1).
fn mentions_ui_automation(r: &ItemResult) -> bool {
    let log = r
        .log
        .as_ref()
        .map(|l| {
            if r.is_named() {
                l.clone()
            } else {
                l.join("run.log")
            }
        })
        .and_then(|l| std::fs::read_to_string(l).ok())
        .unwrap_or_default();
    r.summary.iter().any(|l| l.contains("kAXError")) || log.contains("kAXError")
}

/// What to do when the device refused a profile that does not include it (0xe8008012,
/// seen on the UI test runner): register the device, or let xcodebuild do it.
fn not_in_profile(
    project: &ProjectConfig,
    device: &kr_device::Device,
    r: &ItemResult,
) -> Option<String> {
    let refused = r.summary.iter().any(|l| l.contains("0xe8008012"));
    (refused && !project.signing.register_devices).then(|| {
        format!(
            "the provisioning profile does not include {}: register it in team {} (Xcode > Window > Devices and Simulators), or set [signing] register_devices = true in .kr.toml to let xcodebuild register it, then run again",
            device.name,
            project.signing.team.as_deref().unwrap_or("the app's team")
        )
    })
}

/// How `xcodebuild` runs the tests of a build on one device, or on this Mac.
struct XctestRun<'s, 'data> {
    s: &'s Shared<'data>,
    cwd: PathBuf,
    xctestrun: PathBuf,
    destination: String,
    /// What it uses there.
    locks: Vec<Lock>,
    held: Option<kr_resource::Held>,
    timeout: Duration,
}

impl<'s, 'data> XctestRun<'s, 'data> {
    fn new(
        s: &'s Shared<'data>,
        job: &BuildJob,
        device: Option<On<'_>>,
        timeout: Duration,
    ) -> Result<Self> {
        // Paths relative to the job's directory keep command lines independent of where
        // the repo lives.
        let xctestrun = job.xctestrun(s.root)?;
        let products = Path::new(check::DERIVED_DATA).join("Build/Products");
        let xctestrun = match &job.given {
            Some(file) => file.strip_prefix(s.root).unwrap_or(file).to_owned(),
            None => products.join(xctestrun.file_name().unwrap_or_default()),
        };
        Ok(Self {
            s,
            cwd: s.root.join(&job.dir),
            xctestrun,
            destination: match device {
                Some(on) => format!("id={}", on.udid),
                None => "platform=macOS".to_owned(),
            },
            locks: device.map_or_else(Vec::new, |on| on.locks.to_vec()),
            held: device.map(|on| on.held.clone()),
            timeout,
        })
    }

    fn xcodebuild(&self) -> Xcodebuild {
        Xcodebuild::new("test-without-building")
            .xctestrun(&self.xctestrun)
            .destination(&self.destination)
    }

    /// Runs `xcodebuild` there.
    fn run(&self, xcodebuild: Xcodebuild, log: &Path) -> Result<Output> {
        let cmd = with_xcode(xcodebuild.command(), self.s.developer_dir)
            .current_dir(&self.cwd)
            .timeout(self.timeout)
            .holding(&self.locks);
        let cmd = match &self.held {
            Some(held) => cmd.env(HELD_VAR, held.to_string()),
            None => cmd,
        };
        self.s.runner.run_logged(&cmd, log)
    }

    /// The tests `filters` select there, and how xcodebuild ended.
    fn enumerate(&self, filters: &[String], log: &Path) -> Result<(Enumeration, Output)> {
        let cmd = self
            .xcodebuild()
            .args([
                "-enumerate-tests",
                "-test-enumeration-style",
                "flat",
                "-test-enumeration-format",
                "json",
            ])
            .args(filters.iter().cloned());
        let out = self.run(cmd, log)?;
        // The whole log: the JSON of a big project is larger than the in-memory tail.
        let text = std::fs::read_to_string(log).unwrap_or_default();
        let enumeration = json_tail(&text)
            .and_then(|j| Enumeration::parse(j).ok())
            .unwrap_or_default();
        Ok((enumeration, out))
    }
}

/// One pass of a part on a device (or this Mac): enumerate, run, read results, rerun
/// failed tests one by one, judge. `round` names a repeat ("again").
fn run_part_once(
    s: &Shared<'_>,
    part: &Part,
    device: Option<On<'_>>,
    round: &str,
) -> Result<ItemResult> {
    let started = Instant::now();
    let item = &part.item;
    let mut notes = Vec::new();
    let mut persistent_failure = None;
    let run = XctestRun::new(s, &s.jobs[item.job], device, item.timeout)?;
    let cwd = &run.cwd;
    let name = match (&item.tests, round) {
        (Some(_), _) => format!("{}.part-{}", item.name.replace('/', "."), part.of.index + 1),
        (None, "") => item.name.clone(),
        (None, _) => format!("{}-{round}", item.name),
    };
    let dir = match &item.tests {
        Some(_) => evidence::part_dir(s.run_id, &item.name, part.of),
        None => results_dir(&name),
    };
    let _ = std::fs::remove_dir_all(cwd.join(&dir));
    std::fs::create_dir_all(cwd.join(&dir))?;
    let logs = s.loaded.run_dir(s.run_id).join(&name);
    let run_log = |attempt: &str| match &item.tests {
        Some(_) => cwd.join(&dir).join(evidence::LOG),
        None => logs.join(format!("{attempt}.log")),
    };
    let filters: Vec<String> = part
        .only
        .iter()
        .map(|t| format!("-only-testing:{t}"))
        .chain(item.skip.iter().map(|t| format!("-skip-testing:{t}")))
        .collect();
    // What will run: the real enumeration on this device is the authority. Named tests
    // come from one already.
    let (enumeration, enum_timed_out) = match &item.tests {
        Some(_) => {
            let enabled = part.only.clone();
            let known = Enumeration {
                enabled,
                ..Enumeration::default()
            };
            (known, false)
        }
        None => {
            let (listed, out) = run.enumerate(&filters, &logs.join("enumerate.log"))?;
            (listed, out.timed_out)
        }
    };
    // An enumeration that failed (e.g. the runner was not installed) says nothing about filters.
    for f in part.only.iter().filter(|_| enumeration.errors.is_empty()) {
        if !enumeration.hits(f) {
            let note = format!("`{f}` passed the static check but selects no test on the device");
            s.loaded.events().append(&Event::now(
                s.run_id,
                s.loaded.project(),
                EventKind::FilterMismatch,
                json!({ "item": item.name, "filter": f }),
            ))?;
            notes.push(note);
        }
    }

    let attempt = |name: &str, extra: Vec<String>| -> Result<(Attempt, PathBuf)> {
        let bundle = dir.join(format!("{name}.xcresult"));
        let cmd = run
            .xcodebuild()
            .args(extra)
            .args(["-resultBundlePath".to_owned(), bundle.display().to_string()]);
        // Whoever judges the bundle alone later must not take it for one of a clean exit.
        let write_status = |status: &rejudge::Status| {
            let file = rejudge::Status::path(&cwd.join(&bundle));
            std::fs::write(&file, serde_json::to_vec(status)?)
                .with_context(|| format!("failed to write {}", file.display()))
        };
        write_status(&rejudge::Status::default())?;
        let start = || run.run(cmd, &run_log(name));
        let out = s.starting(&item.name, part.of, start)?;
        let changed = s.given.as_ref().and_then(|given| given.check().err());
        let changed =
            changed.map(|what| format!("the test products changed while this part ran: {what}"));
        write_status(&rejudge::Status {
            exit: out.status,
            timed_out: out.timed_out,
            products_changed: changed.clone(),
        })?;
        let read = s
            .runner
            .run(&with_xcode(results_command(&bundle), s.developer_dir).current_dir(cwd))?;
        let results = read
            .success()
            .then(|| parse_test_results(&read.stdout).ok())
            .flatten();
        Ok((
            Attempt {
                exit: out.status,
                timed_out: out.timed_out,
                results,
                bundle: Some(cwd.join(&bundle)),
                products_changed: changed,
            },
            bundle,
        ))
    };

    let mut invalid: Vec<String> = Vec::new();
    let saved = if enumeration.enabled.is_empty() || !enumeration.errors.is_empty() {
        let first = Attempt {
            exit: Some(0),
            timed_out: enum_timed_out,
            results: Some(Vec::new()),
            bundle: None,
            products_changed: None,
        };
        save(&logs, &name, item, &enumeration, first, Vec::new())?
    } else {
        let (first, _) = attempt("run", filters.clone())?;
        let mut reruns = Vec::new();
        let to_rerun = Verdict::to_rerun(&first);
        // A failed test that was named has failed: whoever named it decides what is next.
        // On a real device that is gone, reruns would only fail again.
        let to_rerun =
            if item.tests.is_some() || (!to_rerun.is_empty() && device_lost(s)?.is_some()) {
                Vec::new()
            } else {
                to_rerun
            };
        for (n, test) in to_rerun.iter().enumerate() {
            let name = format!("rerun-{}", n + 1);
            // The filter follows the test's framework (Swift Testing keeps "()").
            let id = first
                .results
                .iter()
                .flatten()
                .find(|c| &c.id == test)
                .map_or_else(|| only_testing_id(test, None), |c| c.filter.clone());
            let filter = format!("-only-testing:{id}");
            // A filter that selects nothing would "rerun" zero tests (Krill #125).
            let (selected, _) = run.enumerate(
                std::slice::from_ref(&filter),
                &logs.join(format!("{name}-enumerate.log")),
            )?;
            if selected.enabled.is_empty() {
                invalid.push(format!(
                    "rerun filter invalid: `{filter}` selects 0 tests; {test} was not run again"
                ));
                s.loaded.events().append(&Event::now(
                    s.run_id,
                    s.loaded.project(),
                    EventKind::Rerun,
                    json!({ "item": item.name, "test": test, "passed": false, "filter": filter, "filter_invalid": true, "attempt": 2, "xcresult": null }),
                ))?;
                reruns.push(None);
                continue;
            }
            let per_core = s.loaded.config.machine.load.per_core;
            let before = kr_machine::read_hardware(s.runner.as_ref()).ok();
            let (again, bundle) = attempt(&name, vec![filter.clone()])?;
            let after = kr_machine::read_hardware(s.runner.as_ref()).ok();
            let load_state = if [&before, &after]
                .into_iter()
                .flatten()
                .any(|hw| hw.overloaded(per_core).is_some())
            {
                "high"
            } else if before.is_some() && after.is_some() {
                "normal"
            } else {
                "unknown"
            };
            let state = |hw: &Option<kr_machine::Hardware>| {
                hw.as_ref()
                    .map(|h| json!({ "load": h.load, "pressure": h.pressure }))
            };
            let load = json!({ "start": state(&before), "end": state(&after) });
            if load_state == "normal"
                && again
                    .results
                    .iter()
                    .flatten()
                    .any(|c| &c.id == test && c.outcome == kr_xcode::TestOutcome::Failed)
            {
                persistent_failure =
                    Some(json!({ "test": test, "load": load, "load_state": load_state }));
            }
            let has_passed =
                |c: &TestCase| &c.id == test && c.outcome != kr_xcode::TestOutcome::Failed;
            let passed =
                again.problem().is_none() && again.results.iter().flatten().any(has_passed);
            s.loaded.events().append(&Event::now(
                s.run_id,
                s.loaded.project(),
                EventKind::Rerun,
                json!({ "item": item.name, "test": test, "passed": passed, "filter": filter, "filter_invalid": false, "attempt": 2, "xcresult": cwd.join(bundle), "load": load, "load_state": load_state }),
            ))?;
            reruns.push(Some(again));
        }
        save(&logs, &name, item, &enumeration, first, reruns)?
    };
    let verdict = &saved.verdict;

    let first = &saved.first;
    let start = if first.results.iter().flatten().next().is_some()
        || (first.timed_out && first.bundle.is_some())
    {
        Start::Started
    } else {
        // Nothing was listed, or xcodebuild ended without the result of any test.
        let why = verdict.reasons.first().cloned();
        Start::Never(why.unwrap_or_else(|| "no test has a result".to_owned()))
    };
    let mut r = ItemResult::new(&item.name, item.kind, start);
    r.device = device.map(|d| d.name.to_owned());
    r.job = Some(item.job);
    r.notes = notes;
    r.persistent_failure = persistent_failure;
    r.xcresult = first.bundle.clone();
    r.passed = verdict.passed();
    r.products_changed = saved.first.products_changed.clone();
    r.only_test_failures = !r.passed
        && verdict.reasons.is_empty()
        && invalid.is_empty()
        && super::quarantine::complete_reruns(&saved);
    r.cases = kr_run::cases(verdict, saved.first.timed_out);
    r.summary = if r.passed {
        Vec::new()
    } else {
        invalid
            .into_iter()
            .chain(verdict.summary())
            .take(3)
            .collect()
    };
    r.flaky = verdict
        .tests
        .iter()
        .filter(|t| t.outcome == Final::Flaky)
        .map(|t| t.id.clone())
        .collect();
    r.tests = Some(
        [
            ("passed", verdict.count(Final::Passed)),
            ("failed", verdict.count(Final::Failed)),
            ("flaky", verdict.count(Final::Flaky)),
            ("skipped", verdict.count(Final::Skipped)),
        ]
        .into_iter()
        .map(|(k, n)| (k.to_owned(), n))
        .collect(),
    );
    r.log = Some(match &item.tests {
        Some(_) => run_log("run"),
        None => logs,
    });
    if item.tests.is_some() {
        let mut attached = BTreeMap::new();
        if saved.first.results.is_some() {
            let bundle = dir.join(evidence::BUNDLE);
            let files = dir.join("attachments");
            match evidence::export(&run, &bundle, &files) {
                Ok(all) => {
                    let known = |id: &String| verdict.tests.iter().any(|t| t.id == *id);
                    let stray: Vec<&str> = all
                        .keys()
                        .filter(|id| !known(id))
                        .map(String::as_str)
                        .collect();
                    if !stray.is_empty() {
                        r.notes.push(format!(
                            "attachments of what kr knows no test of: {}; they are in {}",
                            stray.join(", "),
                            cwd.join(&files).display()
                        ));
                    }
                    attached = all;
                }
                Err(e) => r
                    .notes
                    .push(format!("its attachments were not exported: {e:#}")),
            }
        }
        r.xcresult.take_if(|bundle| !bundle.exists());
        r.proof = evidence::proofs(&r, part.of, verdict, attached);
    }
    r.duration_ms = started.elapsed().as_millis() as u64;
    Ok(r)
}

/// Judges one pass and saves the verdict with what it came from as `<logs>/verdict.json`, small
/// enough to keep for every run, so `kr rejudge` can judge it again (ADR 0010).
fn save(
    logs: &Path,
    name: &str,
    item: &WorkItem,
    enumeration: &Enumeration,
    first: Attempt,
    reruns: Vec<Option<Attempt>>,
) -> Result<Saved> {
    let mut saved = Saved {
        quarantine: None,
        schema_version: rejudge::SCHEMA_VERSION,
        item: if item.tests.is_some() {
            item.name.clone()
        } else {
            name.to_owned()
        },
        verdict: Verdict::default(),
        named: item.tests.is_some(),
        enumeration: enumeration.clone(),
        first,
        reruns,
    };
    saved.verdict = saved.judge(&judge);
    std::fs::create_dir_all(logs)?;
    let file = logs.join("verdict.json");
    std::fs::write(&file, serde_json::to_vec(&saved)?)
        .with_context(|| format!("failed to write {}", file.display()))?;
    Ok(saved)
}

/// The JSON document at the end of xcodebuild's enumeration output. Lines before it may
/// also start with "{": on a device, the "multiple matching destinations" warning lists
/// `{ platform:iOS, … }` and a property list follows.
fn json_tail(text: &str) -> Option<&str> {
    let starts = text
        .starts_with('{')
        .then_some(0)
        .into_iter()
        .chain(text.match_indices("\n{").map(|(i, _)| i + 1));
    starts
        .map(|i| &text[i..])
        .find(|t| serde_json::from_str::<serde::de::IgnoredAny>(t).is_ok())
}

fn report_build_failure(
    ctx: &Ctx,
    label: &str,
    steps: &[check::StepResult],
    selection: Option<&crate::selection::SelectionReport>,
) -> Result<()> {
    if ctx.json {
        crate::output::print_json(
            &json!({ "ok": false, "label": label, "build": steps, "items": [], "selection": selection, "decisions": selection.map(|s| &s.decisions).into_iter().flatten().collect::<Vec<_>>() }),
        )?;
        return Ok(());
    }
    let failed = steps
        .iter()
        .find(|s| !s.ok)
        .context("a build step failed")?;
    println!("FAIL: {label} · {} failed; nothing ran", failed.step);
    for line in &failed.summary {
        println!("  {line}");
    }
    if let Some(log) = &failed.log {
        println!("  log: {}", log.display());
    }
    Ok(())
}

/// The build part of a report: `{steps, cached}` for `--json` and the human words.
fn build_summary(
    steps: &Steps<'_>,
    given: Option<&products::Given>,
) -> (serde_json::Value, String) {
    if let Some(given) = given {
        return (
            json!({
                "steps": steps.results, "cached": steps.cached,
                "xctestrun": given.file, "products_hash": given.hash,
            }),
            format!("tests of {}", given.file.display()),
        );
    }
    let text = if steps.results.iter().any(|s| s.step.starts_with("build")) {
        let ms: u64 = steps
            .results
            .iter()
            .filter(|s| s.step.starts_with("build"))
            .map(|s| s.duration_ms)
            .sum();
        format!("built in {}", human_duration(Duration::from_millis(ms)))
    } else {
        "build cached".to_owned()
    };
    (
        json!({ "steps": steps.results, "cached": steps.cached }),
        text,
    )
}

/// What a run report says besides its items.
pub(crate) struct Summary<'a> {
    /// Of a run of named tests.
    pub(crate) evidence: Option<&'a evidence::Evidence>,
    pub(crate) selection: Option<&'a crate::selection::SelectionReport>,
    pub(crate) label: &'a str,
    /// `{steps, cached}`.
    pub(crate) build: &'a serde_json::Value,
    /// "built in 2m" or "build cached".
    pub(crate) build_text: &'a str,
    pub(crate) elapsed: Duration,
}

/// The report of a run, also of one that `kr decide` gives its verdict. `pending`: the
/// decision points still to decide; with any, the run has no verdict.
pub(crate) fn report(
    ctx: &Ctx,
    summary: &Summary<'_>,
    results: &[ItemResult],
    ok: bool,
    stopped: Option<&Stopped>,
    pending: &[&Decision],
) -> Result<()> {
    let conclusions: Vec<_> = pending
        .iter()
        .copied()
        .filter(|d| d.affects == Affects::Conclusion)
        .collect();
    let pending_conclusions = !conclusions.is_empty();
    let label = summary.label;
    let elapsed = summary.elapsed;
    let passed = results.iter().filter(|r| r.passed).count();
    // Of named tests: what `--json` prints, which is also what a person is told.
    let mut document = None;
    if ctx.json || summary.evidence.is_some() {
        let items = match summary.evidence {
            Some(_) => {
                let items = results.iter().map(evidence::item_json);
                items.collect::<Result<serde_json::Value>>()?
            }
            None => json!(results),
        };
        let mut out = json!({
            "ok": ok,
            "label": label,
            "passed": passed,
            "total": results.len(),
            "quarantined": results.iter().map(|r| r.quarantined.len()).sum::<usize>(),
            "build": summary.build,
            "items": items,
            "duration_ms": elapsed.as_millis() as u64,
            "aborted": stopped.map(Stopped::json),
            "concluded": !pending_conclusions && stopped.is_none(),
            "decisions": pending,
            "selection": summary.selection,
        });
        if let Some(evidence) = summary.evidence {
            out["evidence"] = json!(evidence.dir);
            out["disabled"] = json!(evidence.disabled);
            out = crate::output::document(&out)?;
            evidence.write(&mut out);
        }
        if ctx.json {
            crate::output::print_json(&out)?;
            return Ok(());
        }
        evidence::print_items(&out, None);
        document = Some(out);
    }
    let undecided = |r: &ItemResult| conclusions.iter().any(|d| r.decisions.contains(&d.id));
    for r in results.iter().filter(|_| document.is_none()) {
        let dur = human_duration(Duration::from_millis(r.duration_ms));
        let counts = r.tests.as_ref().map(|t| {
            let mut parts = vec![format!("{} tests", t.values().sum::<usize>())];
            for k in ["flaky", "skipped", "unverified"] {
                if t.get(k).copied().unwrap_or(0) > 0 {
                    parts.push(format!("{} {k}", t[k]));
                }
            }
            parts.join(", ")
        });
        let detail = match (&counts, r.device.as_deref()) {
            (Some(c), Some(d)) => format!("{c}, {d}, {dur}"),
            (Some(c), None) => format!("{c}, {dur}"),
            (None, _) => dur,
        };
        if undecided(r) {
            println!("UNDECIDED: {} ({detail})", r.name);
            for line in r.summary.iter().take(3) {
                println!("  {line}");
            }
            if let Some(x) = &r.xcresult {
                println!("  xcresult: {}", x.display());
            }
        } else if r.unverified_count() > 0 {
            println!("UNVERIFIED: {} ({detail})", r.name);
            for line in r.summary.iter().take(3) {
                println!("  {line}");
            }
            if let Some(x) = &r.xcresult {
                println!("  xcresult: {}", x.display());
            } else if let Some(log) = &r.log {
                println!("  log: {}", log.display());
            }
        } else if !r.blocking() && !r.quarantined.is_empty() {
            println!(
                "QUARANTINED: {} ({detail}; failures recorded, gate not blocked)",
                r.name
            );
            for test in &r.quarantined {
                println!("  quarantined failure: {test}");
            }
            for line in &r.summary {
                println!("  {line}");
            }
        } else if r.passed {
            println!("PASS: {} ({detail})", r.name);
            if let Some(h) = &r.high_load {
                println!("  high load: {h}");
            }
            for f in &r.flaky {
                println!("  flaky: {f}");
            }
            if r.again_log.is_some()
                && let Some(log) = &r.log
            {
                println!("  log: {}", log.display());
            }
        } else {
            println!("FAIL: {} ({detail})", r.name);
            for line in r.summary.iter().take(3) {
                println!("  {line}");
            }
            if let Some(x) = &r.xcresult {
                println!("  xcresult: {}", x.display());
            } else if let Some(log) = &r.log {
                println!("  log: {}", log.display());
            }
        }
        for note in &r.notes {
            println!("  note: {note}");
        }
    }
    if let Some(stop) = stopped {
        println!("{}", stop.line(label));
        if let Some(document) = &document {
            evidence::print_after(document, None);
        }
        return Ok(());
    }
    if let Some(selection) = summary.selection.filter(|s| s.explain) {
        for (file, reason) in &selection.ignored {
            println!("  {file}: {reason}");
        }
    }
    for d in pending.iter().filter(|d| d.affects == Affects::Efficiency) {
        println!(
            "REVIEW: {}: {} (default: {}, pending review)",
            d.kind, d.question, d.default.option
        );
        if d.kind.starts_with("quarantine_") {
            println!("  evidence and exact edit: {}", d.evidence);
            println!(
                "  review: kr decide {} <keep|{}> --reason \"...\"",
                d.id,
                d.kind.trim_start_matches("quarantine_")
            );
        }
    }
    if pending_conclusions {
        decide::print_pending(&conclusions);
        println!(
            "{label}: no verdict yet: {} · {} · {}",
            match conclusions.len() {
                1 => "1 decision pending".to_owned(),
                n => format!("{n} decisions pending"),
            },
            summary.build_text,
            human_duration(elapsed)
        );
        return Ok(());
    }
    let unverified = results.iter().filter(|r| r.unverified_count() > 0).count();
    let unverified = if unverified > 0 {
        format!(", {unverified} unverified")
    } else {
        String::new()
    };
    let quarantined = results.iter().map(|r| r.quarantined.len()).sum::<usize>();
    let quarantine_note = if quarantined > 0 {
        format!(", {quarantined} quarantined failures (not passes)")
    } else {
        String::new()
    };
    println!(
        "{label}: {passed}/{} PASS{unverified}{quarantine_note} · {} · {}",
        results.len(),
        summary.build_text,
        human_duration(elapsed)
    );
    if let Some(document) = &document {
        evidence::print_after(document, None);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kr_run::Case;

    /// A part's result as [`run_part_once`] leaves it, with one test per name; the names
    /// in `failed` failed.
    fn part(device: &str, tests: &[&str], failed: &[&str]) -> ItemResult {
        let mut r = ItemResult::new("UITests/Login", "tests", Start::Started);
        r.passed = failed.is_empty();
        r.only_test_failures = !r.passed;
        r.device = Some(device.to_owned());
        r.xcresult = Some(PathBuf::from(format!("{device}.xcresult")));
        r.log = Some(PathBuf::from(format!("{device}.log")));
        r.duration_ms = 60_000;
        r.cases = tests
            .iter()
            .map(|id| Case {
                id: (*id).to_owned(),
                outcome: if failed.contains(id) {
                    Final::Failed
                } else {
                    Final::Passed
                },
                duration_s: 1.0,
                signature: None,
                category: None,
            })
            .collect();
        r.tests = Some(BTreeMap::from([
            ("failed".to_owned(), failed.len()),
            ("passed".to_owned(), tests.len() - failed.len()),
        ]));
        r.summary = failed.iter().map(|id| format!("{id}: no")).collect();
        r
    }

    fn json(r: &ItemResult) -> serde_json::Value {
        serde_json::to_value(r).unwrap()
    }

    const TOOK: Duration = Duration::from_secs(90);

    #[test]
    fn an_item_with_one_part_has_that_parts_result() {
        for one in [part("A", &["a"], &[]), part("A", &["a", "b"], &["b"])] {
            let whole = ItemResult::merged(vec![one.clone()], TOOK);
            assert_eq!(json(&whole), json(&one));
            assert_eq!(whole.only_test_failures, one.only_test_failures);
        }
    }

    #[test]
    fn an_item_whose_parts_all_pass_passes_with_all_their_tests() {
        let mut second = part("B", &["c"], &[]);
        second.high_load = Some("load 200".to_owned());
        second.notes = vec!["noted".to_owned()];
        let whole = ItemResult::merged(vec![part("A", &["a", "b"], &[]), second], TOOK);
        assert!(whole.passed && !whole.only_test_failures);
        assert_eq!(whole.tests.unwrap()["passed"], 3);
        let ids: Vec<&str> = whole.cases.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(whole.device.as_deref(), Some("A"));
        assert_eq!(whole.duration_ms, 90_000, "parts overlap: not their sum");
        assert_eq!(whole.high_load.as_deref(), Some("load 200"));
        assert_eq!(whole.notes, ["noted"]);
    }

    #[test]
    fn an_item_has_the_flaky_tests_of_all_its_parts() {
        let mut parts = [part("A", &["a"], &[]), part("B", &["b"], &[])];
        for (part, test) in parts.iter_mut().zip(["a", "b"]) {
            part.flaky = vec![test.to_owned()];
            part.tests = Some(BTreeMap::from([("flaky".to_owned(), 1)]));
        }
        let whole = ItemResult::merged(parts.to_vec(), TOOK);
        assert!(whole.passed);
        assert_eq!(whole.flaky, ["a", "b"]);
        assert_eq!(whole.tests.unwrap()["flaky"], 2);
    }

    #[test]
    fn an_item_says_that_products_changed_also_when_another_part_failed_before() {
        let mut changed = part("B", &["b"], &[]);
        changed.passed = false;
        changed.products_changed = Some("App was written again".to_owned());
        let whole = ItemResult::merged(vec![part("A", &["a"], &["a"]), changed], TOOK);
        assert!(whole.products_changed.is_some());
    }

    #[test]
    fn an_item_did_not_run_only_if_none_of_its_parts_did() {
        let never = ItemResult::new("A", "tests", Start::Never("no lane".to_owned()));
        let whole = ItemResult::merged(vec![never.clone(), never.clone()], TOOK);
        assert_eq!(whole.not_run.as_deref(), Some("no lane"));
        let whole = ItemResult::merged(vec![never, part("A", &["a"], &[])], TOOK);
        assert!(!whole.passed);
        assert_eq!(whole.not_run, None);
    }

    #[test]
    fn an_item_says_why_a_part_is_unverified_also_when_another_part_failed() {
        let lost = part("B", &["b"], &["b"]).unverified("lost B".to_owned());
        for parts in [
            vec![part("A", &["a"], &["a"]), lost.clone()],
            vec![lost, part("A", &["a"], &[])],
        ] {
            let whole = ItemResult::merged(parts, TOOK);
            assert!(!whole.passed && !whole.only_test_failures);
            assert_eq!(whole.unverified_reason.as_deref(), Some("lost B"));
            assert_eq!(whole.unverified_count(), 1);
        }
    }

    #[test]
    fn one_failed_part_fails_the_item_and_tells_where_to_look() {
        let whole = ItemResult::merged(
            vec![
                part("A", &["a"], &[]),
                part("B", &["b", "c", "d", "e"], &["b", "c", "d"]),
                part("C", &["f"], &["f"]),
            ],
            TOOK,
        );
        assert!(!whole.passed && whole.only_test_failures);
        let tests = whole.tests.unwrap();
        assert_eq!((tests["passed"], tests["failed"]), (2, 4));
        assert_eq!(whole.device.as_deref(), Some("B"));
        assert_eq!(whole.xcresult, Some(PathBuf::from("B.xcresult")));
        assert_eq!(whole.log, Some(PathBuf::from("B.log")));
        assert_eq!(whole.summary, ["b: no", "c: no", "d: no"], "three lines");
    }

    #[test]
    fn a_part_without_results_fails_the_item_for_more_than_its_tests() {
        let mut crashed = ItemResult::new("UITests/Login", "tests", Start::Started);
        crashed.summary = vec!["no test results".to_owned()];
        for parts in [
            vec![part("A", &["a"], &["a"]), crashed.clone()],
            vec![crashed, part("A", &["a"], &["a"])],
        ] {
            let whole = ItemResult::merged(parts, TOOK);
            assert!(!whole.passed && !whole.only_test_failures);
            assert_eq!(whole.tests.unwrap()["failed"], 1);
        }
    }

    /// The class `UITests/Login` of named tests, of which the device listed `listed`.
    fn listed(listed: &[&str]) -> WorkItem {
        let tests: Vec<String> = listed.iter().map(|t| (*t).to_owned()).collect();
        WorkItem {
            name: "UITests/Login".to_owned(),
            kind: named::KIND,
            device: Some(DEFAULT_DEVICE.to_owned()),
            job: 0,
            only: tests.clone(),
            skip: Vec::new(),
            timeout: DEFAULT_TIMEOUT,
            tests: Some(tests),
            missing: None,
        }
    }

    #[test]
    fn parts_that_pass_but_do_not_add_up_to_what_was_listed_fail_the_class() {
        let conclude = |parts: Vec<ItemResult>| {
            listed(&["a", "b", "c"]).concluded(ItemResult::merged(parts, TOOK), None)
        };
        let whole = conclude(vec![part("A", &["a", "b"], &[]), part("B", &["c"], &[])]);
        assert!(whole.passed, "{:?}", whole.summary);

        let short = conclude(vec![part("A", &["a"], &[]), part("B", &["c"], &[])]);
        assert!(!short.passed);
        assert_eq!(
            short.summary,
            ["the parts did not add up to the 3 listed tests; not run: b"]
        );
        let twice = conclude(vec![
            part("A", &["a", "b"], &[]),
            part("B", &["b", "c"], &[]),
        ]);
        assert!(!twice.passed);
        assert_eq!(
            twice.summary,
            ["the parts did not add up to the 3 listed tests; run twice or not listed: b"]
        );
        // What already failed keeps its own reason.
        let failed = conclude(vec![part("A", &["a"], &["a"])]);
        assert_eq!(failed.summary, ["a: no"]);
    }
}
