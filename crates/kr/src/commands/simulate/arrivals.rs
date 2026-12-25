//! `kr simulate --arrivals` (#117, ADR 0035): everything that took a `sim` slot in the event
//! log, replayed on one virtual Mac at the times it arrived, with runs of named tests spread
//! over up to so many simulators. The lanes are driven by the scheduler of `kr run`
//! ([`kr_run::arrivals`]).
//!
//! What a task did with its simulator is known in one of two ways. The tests of `kr run
//! --only` are in its events. For a script that ran tests in a `kr pool lease`, `--tests`
//! gives them. Everything else holds its simulator as long as it did.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use kr_events::{Event, EventKind, RunId};
use kr_run::arrivals::{Costs, Setting, Task, Test, Went, Work, replay};
use serde::{Deserialize, Serialize};

use super::{SimulateArgs, TARGET, device_kind, minutes, ms, percent};
use crate::Ctx;
use crate::commands::report::parse_time;

const SCHEMA_VERSION: u32 = 1;

/// Measured on one Mac with Krill's products on 2026-12-25, apart from the leases replayed
/// here (docs/research/named-tests-replay.md), so the calibration checks them.
const COSTS: Costs = Costs {
    boot: Duration::from_secs(2),
    list: Duration::from_secs(5),
    call: Duration::from_secs(7),
    first_call: Duration::from_secs(9),
};

#[derive(Debug, Serialize)]
struct Report {
    schema_version: u32,
    since: Timestamp,
    until: Timestamp,
    tasks: Tasks,
    /// Pool devices, by project and kind.
    devices: BTreeMap<String, usize>,
    slowdown: f64,
    calibration: Calibration,
    settings: Vec<Row>,
    /// What the numbers leave out.
    notes: Vec<String>,
}

#[derive(Debug, Serialize)]
struct Tasks {
    count: usize,
    /// Of those, the ones whose tests are known.
    with_tests: usize,
    /// Of those, the ones with two tests or more: only they can be spread.
    several_tests: usize,
    /// Left out: no release in the events (killed, or still running).
    unfinished: usize,
}

#[derive(Debug, Serialize)]
struct Calibration {
    /// Everything held as long as it did, on the recorded capacity: what tasks waited for
    /// their simulator then and in the replay.
    measured_wait_ms: u64,
    replayed_wait_ms: u64,
    /// Tasks with known tests, on as many simulators as they had: how long they held them, in
    /// all, and how long the model says.
    measured_held_ms: u64,
    modelled_held_ms: u64,
    /// (modelled − measured) ÷ measured, of the sum; null without such a task.
    error: Option<f64>,
    /// Mean absolute error of each.
    mape: Option<f64>,
    target: f64,
}

#[derive(Debug, Serialize)]
struct Row {
    sim: usize,
    /// Simulators one run of named tests may use at once.
    max_lanes: usize,
    /// From the arrival to the end, summed over all tasks.
    all_ms: u64,
    /// Of the tasks with two known tests or more.
    several_tests: Stats,
    /// What every task waited for its first simulator.
    first_wait: Stats,
    /// Summed over simulators.
    busy_ms: u64,
    extra_lanes: usize,
    yields: usize,
}

#[derive(Debug, Serialize)]
struct Stats {
    total_ms: u64,
    p50_ms: u64,
    p90_ms: u64,
    p95_ms: u64,
    max_ms: u64,
}

impl Stats {
    fn of(values: impl Iterator<Item = Duration>) -> Self {
        let mut values: Vec<Duration> = values.collect();
        values.sort();
        let at = |p: f64| {
            let index = (p * values.len() as f64).ceil() as usize;
            values.get(index.max(1) - 1).copied().map_or(0, ms)
        };
        Self {
            total_ms: ms(values.iter().sum()),
            p50_ms: at(0.5),
            p90_ms: at(0.9),
            p95_ms: at(0.95),
            max_ms: at(1.0),
        }
    }
}

/// A task from the log.
struct Recorded {
    task: String,
    arrival: Timestamp,
    waited: Duration,
    held: Duration,
    /// "<project>/<kind>" of its device.
    pool: Option<String>,
    device: Option<String>,
    capacity: usize,
    tests: Vec<Test>,
    /// `kr run --only` listed its tests first.
    listed: bool,
    /// `test-without-building` calls it made.
    calls: u32,
    /// The other simulators a run of named tests had, each with its own times.
    extra: Vec<Recorded>,
    /// When its device had booted, if kr 0.1.8 or older leased it: that held the slot while
    /// it waited for the device, and does not say how long.
    booted_after_unknown_wait: Option<Timestamp>,
}

/// A test in the file of `--tests`, by run ID.
#[derive(Debug, Deserialize)]
struct Given {
    id: String,
    duration_s: f64,
    passed: bool,
}

pub fn run(ctx: &Ctx, args: &SimulateArgs) -> Result<ExitCode> {
    let now = Timestamp::now();
    let since = parse_time(args.since.as_deref().unwrap_or("24h"), now, "--since")?;
    let loaded = ctx.load()?;
    let given = match &args.tests {
        Some(file) => read_tests(&ctx.cwd.join(file))?,
        None => BTreeMap::new(),
    };
    let events = loaded.events().read_since(since)?;
    let (tasks, unfinished) = recorded(&events, &given);
    let (Some(first), Some(last)) = (tasks.first(), events.last()) else {
        bail!(
            "nothing took a `sim` slot since {since} in the events under {}; give an earlier --since",
            loaded.events().dir().display()
        );
    };
    let mut devices = devices(&tasks);
    if let Some(project) = &loaded.config.project {
        for (kind, d) in &project.simulators.devices {
            let pool = format!("{}/{kind}", project.project.name);
            devices.entry(pool).and_modify(|n| *n = d.count as usize);
        }
    }
    for (kind, count) in &args.devices {
        let is = |pool: &String| pool == kind || pool.ends_with(&format!("/{kind}"));
        let mut known = false;
        for (_, n) in devices.iter_mut().filter(|(pool, _)| is(pool)) {
            *n = *count;
            known = true;
        }
        if !known {
            let names: Vec<&String> = devices.keys().collect();
            bail!("--devices {kind}={count}: nothing used such a device; there are {names:?}");
        }
    }

    let origin = first.arrival;
    let recorded_capacity = tasks.iter().map(|t| t.capacity).max().unwrap_or(1);
    let setting = |capacity: usize, cap: usize| Setting {
        capacity,
        devices: devices.clone(),
        costs: COSTS,
        cap,
        slowdown: args.slowdown - 1.0,
    };
    // As it was, every simulator is held on its own, by whoever had it.
    let mut held: Vec<(bool, Task)> = Vec::new();
    for t in &tasks {
        held.push((true, task(t, origin, false)));
        held.extend(t.extra.iter().map(|t| (false, task(t, origin, false))));
    }
    held.sort_by_key(|(_, t)| t.arrival);
    let (first, held): (Vec<bool>, Vec<Task>) = held.into_iter().unzip();
    let as_was = replay(&held, &setting(recorded_capacity, 1));
    let first_waits = as_was.iter().zip(first).filter(|(_, first)| *first);
    let first_waits = first_waits.map(|(w, _)| w.started - w.arrival).sum();
    let modelled: Vec<Task> = tasks.iter().map(|t| task(t, origin, true)).collect();

    let sims: Vec<usize> = match args.sims.as_slice() {
        [] => vec![recorded_capacity],
        sims => sims.iter().map(|n| *n as usize).collect(),
    };
    let mut settings = Vec::new();
    for sim in sims {
        let lanes: Vec<usize> = match args.max_lanes.as_slice() {
            [] => vec![sim.div_ceil(2)],
            lanes => lanes.iter().map(|n| *n as usize).collect(),
        };
        for cap in lanes {
            let went = replay(&modelled, &setting(sim, cap));
            settings.push(row(sim, cap, &tasks, &went));
        }
    }
    let several = tasks.iter().filter(|t| t.tests.len() > 1).count();
    let report = Report {
        schema_version: SCHEMA_VERSION,
        since,
        until: last.ts,
        tasks: Tasks {
            count: tasks.len(),
            with_tests: tasks.iter().filter(|t| !t.tests.is_empty()).count(),
            several_tests: several,
            unfinished,
        },
        devices,
        slowdown: args.slowdown,
        calibration: calibration(&tasks, first_waits),
        settings,
        notes: vec![
            "tasks arrive when they did: with an earlier result an agent would have sent its next one earlier".into(),
            "whether more simulators at once make tests fail or take longer is not in the numbers; --slowdown shows what it would cost".into(),
        ],
    };
    if ctx.json {
        crate::output::print_json(&report)?;
    } else {
        print!("{}", human(&report));
    }
    Ok(ExitCode::SUCCESS)
}

fn read_tests(file: &Path) -> Result<BTreeMap<RunId, Vec<Given>>> {
    let text = std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
    serde_json::from_slice(&text).with_context(|| {
        format!(
            "{} is not {{\"<run id>\": [{{\"id\", \"duration_s\", \"passed\"}}]}}",
            file.display()
        )
    })
}

/// What took a `sim` slot, in the order it arrived, and how many never gave it back. A run of
/// `kr run --only` is one task, whatever it used; any other lane is one of its own.
fn recorded(events: &[Event], given: &BTreeMap<RunId, Vec<Given>>) -> (Vec<Recorded>, usize) {
    let mut runs: BTreeMap<RunId, Vec<&Event>> = BTreeMap::new();
    for e in events {
        runs.entry(e.run_id).or_default().push(e);
    }
    let mut tasks = Vec::new();
    let mut unfinished = 0;
    for (id, events) in runs {
        let named = named_tests(&events);
        let sim = |e: &&&Event| e.fields["resource"] == "sim";
        let capacity = events
            .iter()
            .filter(sim)
            .find_map(|e| e.fields["capacity"].as_u64());
        let mut open: BTreeMap<u64, Recorded> = BTreeMap::new();
        let mut of_run = Vec::new();
        for e in &events {
            let f = &e.fields;
            // Leases of kr 0.1.8 or older name only their task.
            let of_task = || {
                open.iter()
                    .find(|(_, t)| f["task"] == *t.task)
                    .map(|(s, _)| *s)
            };
            let Some(slot) = f["slot"].as_u64().or_else(of_task) else {
                continue;
            };
            let millis = |key: &str| Duration::from_millis(f[key].as_u64().unwrap_or(0));
            match e.kind {
                EventKind::SlotAcquired if f["resource"] == "sim" => {
                    let waited = millis("waited_ms");
                    let began = jiff::SignedDuration::try_from(waited).unwrap_or_default();
                    let task = Recorded {
                        task: f["task"].as_str().unwrap_or_default().to_owned(),
                        arrival: e.ts - began,
                        waited,
                        held: Duration::ZERO,
                        pool: None,
                        device: None,
                        capacity: capacity.unwrap_or(1) as usize,
                        tests: Vec::new(),
                        listed: false,
                        calls: 1,
                        extra: Vec::new(),
                        booted_after_unknown_wait: None,
                    };
                    open.insert(slot, task);
                }
                EventKind::SimLeased => {
                    if let (Some(task), Some(device)) = (open.get_mut(&slot), f["device"].as_str())
                    {
                        let project = e.project.as_deref().unwrap_or("-");
                        task.pool = Some(format!("{project}/{}", device_kind(device)));
                        task.device = Some(device.to_owned());
                        let unknown = f["device_wait_ms"].is_null();
                        task.booted_after_unknown_wait = unknown.then_some(e.ts);
                    }
                }
                EventKind::SlotReleased if f["resource"] == "sim" => {
                    if let Some(mut task) = open.remove(&slot) {
                        task.held = millis("held_ms");
                        if let Some(booted) = task.booted_after_unknown_wait {
                            let used = Duration::try_from(e.ts.duration_since(booted));
                            let used = used.unwrap_or_default() + COSTS.boot;
                            let waited = task.held.saturating_sub(used);
                            task.waited += waited;
                            task.held -= waited;
                        }
                        of_run.push(task);
                    }
                }
                _ => {}
            }
        }
        unfinished += open.len();
        of_run.sort_by_key(|t| t.arrival);
        if !named.is_empty() && !of_run.is_empty() {
            let mut first = of_run.remove(0);
            first.extra = of_run;
            first.calls = calls(&events);
            first.tests = named;
            first.listed = true;
            tasks.push(first);
            continue;
        }
        if let ([task], Some(tests)) = (of_run.as_mut_slice(), given.get(&id)) {
            let test = |t: &Given| Test {
                id: t.id.clone(),
                took: Duration::try_from_secs_f64(t.duration_s).unwrap_or_default(),
                passed: t.passed,
            };
            task.tests = tests.iter().map(test).collect();
        }
        tasks.extend(of_run);
    }
    tasks.sort_by_key(|t| t.arrival);
    (tasks, unfinished)
}

/// How often a `kr run --only` started xcodebuild to run tests: once per part.
fn calls(events: &[&Event]) -> u32 {
    let ends = events
        .iter()
        .filter(|e| e.kind == EventKind::ItemEnd && e.fields["kind"] == "tests");
    let parts = ends.map(|e| e.fields["parts"].as_array().map_or(0, Vec::len));
    parts.sum::<usize>().max(1) as u32
}

/// The tests of a `kr run --only`, with how long they took.
fn named_tests(events: &[&Event]) -> Vec<Test> {
    let ends = events
        .iter()
        .filter(|e| e.kind == EventKind::ItemEnd && e.fields["kind"] == "tests");
    let cases = ends.flat_map(|e| e.fields["cases"].as_array().into_iter().flatten());
    let test = |c: &serde_json::Value| {
        Some(Test {
            id: c["id"].as_str()?.to_owned(),
            took: Duration::try_from_secs_f64(c["duration_s"].as_f64()?).ok()?,
            passed: c["outcome"] == "passed",
        })
    };
    cases.filter_map(test).collect()
}

/// The devices each pool was seen to have.
fn devices(tasks: &[Recorded]) -> BTreeMap<String, usize> {
    let mut seen: BTreeMap<String, BTreeSet<&String>> = BTreeMap::new();
    for t in tasks
        .iter()
        .flat_map(|t| std::iter::once(t).chain(&t.extra))
    {
        if let (Some(pool), Some(device)) = (&t.pool, &t.device) {
            seen.entry(pool.clone()).or_default().insert(device);
        }
    }
    seen.into_iter().map(|(pool, d)| (pool, d.len())).collect()
}

/// `modelled`: by its tests, if they are known, and not by how long it took.
fn task(t: &Recorded, origin: Timestamp, modelled: bool) -> Task {
    Task {
        arrival: Duration::try_from(t.arrival.duration_since(origin)).unwrap_or_default(),
        kind: t.pool.clone(),
        work: if modelled && !t.tests.is_empty() {
            Work::Tests(t.tests.clone())
        } else {
            Work::Hold(t.held)
        },
    }
}

/// `replayed`: what tasks waited for their first simulator when everything was held as it was.
fn calibration(tasks: &[Recorded], replayed: Duration) -> Calibration {
    let known: Vec<(f64, f64)> = tasks
        .iter()
        .filter(|t| !t.tests.is_empty())
        .map(|t| {
            let list = if t.listed { COSTS.list } else { Duration::ZERO };
            let tests: Duration = t.tests.iter().map(|t| t.took).sum();
            let lanes = 1 + t.extra.len() as u32;
            let model =
                (COSTS.boot + COSTS.first_call) * lanes + list + COSTS.call * t.calls + tests;
            let held = t.held + t.extra.iter().map(|t| t.held).sum::<Duration>();
            (held.as_secs_f64(), model.as_secs_f64())
        })
        .collect();
    let measured: f64 = known.iter().map(|k| k.0).sum();
    let modelled: f64 = known.iter().map(|k| k.1).sum();
    let errors = known
        .iter()
        .map(|(held, model)| (model - held).abs() / held);
    let some = !known.is_empty();
    Calibration {
        measured_wait_ms: ms(tasks.iter().map(|t| t.waited).sum()),
        replayed_wait_ms: ms(replayed),
        measured_held_ms: (measured * 1000.0) as u64,
        modelled_held_ms: (modelled * 1000.0) as u64,
        error: some.then(|| (modelled - measured) / measured),
        mape: some.then(|| errors.sum::<f64>() / known.len() as f64),
        target: TARGET,
    }
}

fn row(sim: usize, max_lanes: usize, tasks: &[Recorded], went: &[Went]) -> Row {
    let took = |w: &Went| w.ended - w.arrival;
    let several = tasks.iter().zip(went).filter(|(t, _)| t.tests.len() > 1);
    Row {
        sim,
        max_lanes,
        all_ms: ms(went.iter().map(took).sum()),
        several_tests: Stats::of(several.map(|(_, w)| took(w))),
        first_wait: Stats::of(went.iter().map(|w| w.started - w.arrival)),
        busy_ms: ms(went.iter().map(|w| w.held).sum()),
        extra_lanes: went.iter().map(|w| w.extra_lanes).sum(),
        yields: went.iter().map(|w| w.yields).sum(),
    }
}

fn hours(ms: u64) -> String {
    format!("{:.1} h", ms as f64 / 3_600_000.0)
}

fn seconds(ms: u64) -> String {
    format!("{:.0} s", ms as f64 / 1000.0)
}

fn human(r: &Report) -> String {
    let t = &r.tasks;
    let c = &r.calibration;
    let mut out = format!(
        "{} tasks took a `sim` slot since {}; the tests of {} are known, {} had several{}\n",
        t.count,
        r.since.strftime("%Y-%m-%d %H:%M UTC"),
        t.with_tests,
        t.several_tests,
        match t.unfinished {
            0 => String::new(),
            n => format!("; {n} without an end left out"),
        }
    );
    let pools: Vec<String> = r.devices.iter().map(|(k, n)| format!("{k} {n}")).collect();
    out += &format!("devices: {}\n", pools.join(", "));
    if let (Some(error), Some(mape)) = (c.error, c.mape) {
        out += &format!(
            "calibration: simulators held for known tests {} modelled, {} measured ({}), MAPE {:.1}% (target ≤ {:.0}%)\n",
            hours(c.modelled_held_ms),
            hours(c.measured_held_ms),
            percent(error),
            mape * 100.0,
            c.target * 100.0,
        );
    }
    out += &format!(
        "  waits, everything held as long as it was: {} replayed, {} measured\n",
        minutes(c.replayed_wait_ms),
        minutes(c.measured_wait_ms),
    );
    for s in &r.settings {
        let (n, w) = (&s.several_tests, &s.first_wait);
        out += &format!(
            "  sim={} max-lanes={}: all {} · several tests {} (p50 {}, p90 {}) · first simulator after p50 {}, p95 {}, max {} · busy {} · {} extra lanes, {} yielded\n",
            s.sim,
            s.max_lanes,
            hours(s.all_ms),
            hours(n.total_ms),
            minutes(n.p50_ms),
            minutes(n.p90_ms),
            seconds(w.p50_ms),
            seconds(w.p95_ms),
            seconds(w.max_ms),
            hours(s.busy_ms),
            s.extra_lanes,
            s.yields,
        );
    }
    for note in &r.notes {
        out += &format!("note: {note}\n");
    }
    out
}
