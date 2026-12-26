//! Event records: one JSON line per step of a run (spec §7).
//!
//! Events go to `<state dir>/events/<UTC date>.ndjson`. Every line is written while the
//! file holds an exclusive lock, so lines from concurrent kr processes never interleave.

use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Identifies one run. UUID v7, so IDs sort by creation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(Uuid);

impl RunId {
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for RunId {
    type Err = uuid::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Uuid::parse_str(s).map(Self)
    }
}

/// What happened. New kinds are added as later commands start writing events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    /// A task joined the queue of a resource. Fields: resource, task, capacity, git
    /// (`{commit, dirty}` of the working directory's repository; null outside one).
    QueueStart,
    /// A task got a slot. Fields include `waited_ms`, all the time since it asked. If it
    /// took a pool device with it, `device_wait_ms` is the part it waited for the device
    /// while a slot was free.
    ///
    /// With a pool device also `kind`, the device kind it asked for. A lane of `kr run` adds
    /// `lane` (from 0) and `extra`: true for one that did not queue but took a slot and a
    /// device nobody waited for (ADR 0035 §3).
    SlotAcquired,
    /// A task gave a slot back. Fields include `held_ms`. `kr lock --compilation-cache`
    /// adds `compilation_cache` (ADR 0028): enabled, and dir and xcconfig when on, or
    /// the reason it was ignored. `yielded` (true) is there when a lane gave its slot and
    /// device back before its run was done, because somebody waited.
    SlotReleased,
    /// kr took a slot back from a holder that went over a limit and ended its command
    /// (ADR 0030). Fields: resource, slot, task, reason (`stall` or `max_hold`),
    /// `limit_seconds`, `held_seconds`, `no_progress_seconds`, processes (how many were
    /// ended), by (`holder`; kr 0.1.9 and older also had `waiter`, when the holder's kr was
    /// gone, ADR 0036), pid and `child_pid` of the holder. Written after its `slot_released`.
    SlotReclaimed,
    /// A nested `kr lock` was started under a slot that has been given back since.
    ReentryDenied,
    /// Whoever waits found that the kr of a slot or a pool device is gone while its command
    /// still runs (ADR 0036 §5). Fields: resource, slot, or device and udid; `hold_id` (names
    /// that hold; several waiters can each write one of these), task, programs (names of the
    /// processes that have it; empty if the system did not say), waiter (the task that waits).
    SlotOrphaned,
    /// A kr took a slot, or leased a pool device or shut it down, and found the record of the one
    /// before, who did not give it back: that kr was killed. Fields: resource, slot, or device and udid;
    /// `hold_id`, project, task and pid of the one before. For a device it means that nobody
    /// shut it down until now.
    SlotLeft,
    /// Heavy work is waiting because the machine is too busy. Fields include resource,
    /// task, pid, threshold, max_wait_seconds (budget at this event), reason, and
    /// load/pressure (or sample after giving a slot back).
    LoadWait,
    /// The load check passed. Fields: resource, task, `waited_ms`, `checks`, `timed_out`.
    LoadOk,
    /// The old machine-wide lock was taken (ADR 0009). No longer written; the logs of kr
    /// 0.1.9 and older have it. Fields: resource and task it was taken for (not from kr
    /// 0.1.8 or older), `waited_ms`, owner it waited for. A task that gave it back before
    /// it got a slot (ADR 0025, 0034) wrote it again.
    MachineLock,
    /// A build was skipped: its inputs match its last successful build. Fields: job, hash.
    BuildCacheHit,
    /// A step of a command finished. Fields: command, step, ok, `duration_ms`. Build
    /// steps also have `compilation_cache` (ADR 0013): enabled, and when it is on, clean
    /// (the build used an empty cache), hits and misses (null if Xcode wrote no activity
    /// log).
    StepEnd,
    /// A scenario or suite started. Fields: item, kind, device, concurrency (what held
    /// the machine then: `build` and `sim` slots held by anyone, this run included; kr
    /// 0.1.9 and older also wrote `legacy_holder`, the holder of the old machine-wide lock).
    ItemStart,
    /// A dependency preparation began; fields include step, shared, scenarios and logs.
    PreparationStart,
    /// A dependency was cleaned up; same fields plus status, reason, cleanup and duration.
    PreparationEnd,
    /// A scenario or suite finished. Fields: item, kind, passed, `duration_ms`, device,
    /// tests (counts per outcome), flaky.
    ///
    /// The outcome "unverified" (the device or host was lost during the run) is written
    /// as an `unverified` count in `tests`, next to passed / failed / flaky / skipped,
    /// with the reason in `unverified_reason` (a string, may be missing). An item with
    /// unverified tests does not count as passed. `kr deliver` reads this.
    ///
    /// `kr_error` (a string) is there when kr itself failed while it ran the item (#125): the
    /// item failed and has no tests, and statistics of tests leave it out.
    ///
    /// `products_changed` (a string, what happened) is there when the products given with
    /// `--xctestrun` changed while a part of the item ran (ADR 0035 §4): the item failed, its
    /// tests say only what xcodebuild did, and statistics leave it out.
    ///
    /// `not_run` (a string, why) is there when no test of it is known to have started: its
    /// device or its products were not there, its preparation failed, xcodebuild could not list
    /// its tests or ended without the result of any. Statistics leave it out.
    ///
    /// An item of `kr run --only` (kind "tests") is a test class. It has `parts`: each part's
    /// number, device, started, ended, passed, tests (how many), xcresult and log. What it
    /// ran was picked by hand, often while being written: it counts in no statistics by item
    /// ([`Event::is_item_sample`]).
    ///
    /// Since #29 also (ADR 0010): xcresult (the bundle the verdict came from); cases
    /// (each test: id, outcome, `duration_s`, and for failed or flaky tests signature and
    /// category); identity (`input_hash`, tree, xcode {version, build}, runtime,
    /// `device_type`, `kr_version`, `config_hash`; a value kr could not find is null).
    ItemEnd,
    /// A failed test was run again on its own. Fields: item, test, passed, filter
    /// (`-only-testing:…`), `filter_invalid` (the filter selected no test, so it did not
    /// run), attempt (2: the first run was 1), xcresult (null if it did not run).
    /// A whole item run again after a failure under high load: item, `whole_item`,
    /// reason, attempt, xcresult.
    Rerun,
    /// A filter passed the static check but selected nothing on the device.
    FilterMismatch,
    /// A slot was free for a task, but no pool device that would do was: it lets others
    /// have the slot and waits (ADR 0034). Written once, when the wait starts, so a waiter
    /// that is killed leaves a trace too. Fields: resource (`sim`), task, pid, kind (device
    /// kind), device (the one device asked for by name or UDID, else null), candidates
    /// (how many devices would do).
    DeviceWait,
    /// The wait a [`EventKind::DeviceWait`] began ended without a lease, because other
    /// lanes of the run had done the work. Fields: resource, task, pid, kind, device.
    DeviceUnneeded,
    /// A pool simulator was leased and booted. Fields: device, udid, kind, task, slot,
    /// candidates and `device_wait_ms` (0 if a device was free at once), `boot_ms` (the
    /// shutdown and boot alone); `kr pool lease` adds selection {by, value}.
    ///
    /// Events without `device_wait_ms` are from kr 0.1.8 or older: their `boot_ms` also
    /// contains the wait for a device ([`Event::boot_ms`]).
    SimLeased,
    /// A leased simulator was shut down and freed. Fields: device, udid, `held_ms`.
    SimReleased,
    /// A run (`kr run` / `kr gate`) ended without being aborted, also when kr itself
    /// failed. Fields: label, ok, passed, total, `duration_ms`, `build_failed` (if the
    /// build failed), error (if kr failed), `decisions_pending` (if it ended without a
    /// verdict: the number of decision points; ok is false until [`EventKind::RunDecided`]).
    RunEnd,
    /// A run stopped on SIGINT, SIGTERM or SIGHUP. Fields: signal ("SIGTERM"),
    /// interrupted (items stopped midway), `not_started`, finished.
    RunAborted,
    /// The test products of an item were gone when it was about to start. Fields: item,
    /// products (directory).
    ProductsMissing,
    /// The run rebuilt missing test products (once per build). Fields: item, ok.
    ProductsRebuilt,
    /// A run started. Fields: label, targets, requester {agent (`KR_REQUESTER`, else
    /// `AI_AGENT`), worktree (repo root), `parent_pid`}, previous (the last run from the
    /// same worktree: `run_id`, `ended_ms_ago`, null if it has not ended; null if none).
    RunStart,
    /// The machine load during a run, every 15 s from its start. Fields: load {one, five,
    /// fifteen}, pressure.
    LoadSample,
    /// The device listed the tests and kr picked those of `kr run --only` and split them
    /// (ADR 0035). Fields: tests (how many were picked), lanes (how many devices the run may
    /// use at once, which they were split for), parts (each: item, part of parts, tests,
    /// `estimate_ms`), missing (filters that selected none),
    /// disabled (named tests that the scheme or test plan leaves out).
    PartsPlanned,
    /// The scheduler gave a simulator lane its next item. Fields: lane, kind (device
    /// kind), item, `estimate_ms` (null without history), candidates (the kind's queue
    /// before the pick: item, `estimate_ms`), rule ("longest_first").
    ScheduleDecision,
    /// A build failed with the shared compilation cache in a way the cache may cause,
    /// and was built once more with a clean cache (ADR 0013). Fields: step, reason,
    /// `first_ok` (false), `first_log`, ok, log, `cache_caused` (the clean build passed).
    CompilationCacheRetry,
    /// A run reached a point its rules do not cover and left it to the calling agent
    /// (ADR 0011, ADR 0015). Fields: the decision as `--json` shows it: id, kind,
    /// affects ("conclusion": the run ended without a verdict, exit 4; "efficiency"),
    /// question, item, test, options [{name, means}], evidence, default {option, reason}.
    DecisionPoint,
    /// A decision point was decided. Fields: id, kind, item, test, choice, reason,
    /// via ("kr decide", "kr run --decide", "kr gate --decide"; "default" for an
    /// efficiency decision kr took itself, with `review: "pending"`), by {agent,
    /// worktree, `parent_pid`}, evidence (what the decision point showed). Written with
    /// the run ID of the run it decides.
    Decision,
    /// Every decision point of a run is decided, and the run has its verdict now,
    /// from the results it had (nothing ran again). Fields: label, ok, passed, total,
    /// decisions (IDs).
    RunDecided,
    /// A decision set against what happened later (ADR 0011 §4): a later run of the
    /// same test on the same build inputs. Fields: id, `decided_run`, kind, item, test,
    /// choice, later {`run_id`, outcome}, `input_hash`, supported (the outcome agrees
    /// with the choice), rule.
    Reconciliation,
    /// One kr call, in the invocation log (`<state dir>/invocations/`), not the event
    /// log (ADR 0016). Fields: command (the subcommand; when parsing failed, the first
    /// argument not starting with `-`, may be null), args (all but the program name),
    /// `exit_code`, `duration_ms`, error (the first line of the error, if it failed),
    /// requester {agent, worktree, `parent_pid`}. `--help` and `--version` are not logged.
    Invocation,
    /// Repository quarantine entries observed on this worktree (ADR 0021).
    QuarantineObserved,
    /// An entry entered the observed repository list.
    QuarantineEnter,
    /// An entry left the observed repository list.
    QuarantineExit,
    /// A kind written by a newer kr.
    #[serde(other)]
    Other,
}

/// One line of the event log. Timestamps are always UTC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub ts: Timestamp,
    pub run_id: RunId,
    pub project: Option<String>,
    #[serde(rename = "type")]
    pub kind: EventKind,
    pub fields: serde_json::Value,
}

impl Event {
    pub fn now(
        run_id: RunId,
        project: Option<&str>,
        kind: EventKind,
        fields: serde_json::Value,
    ) -> Self {
        Self::at(Timestamp::now(), run_id, project, kind, fields)
    }

    pub fn at(
        ts: Timestamp,
        run_id: RunId,
        project: Option<&str>,
        kind: EventKind,
        fields: serde_json::Value,
    ) -> Self {
        Self {
            ts,
            run_id,
            project: project.map(str::to_owned),
            kind,
            fields,
        }
    }

    /// Whether this is the end of an item that says how a registered scenario or suite does.
    /// Everything that counts by item goes through here. It leaves out:
    /// - an item kr itself failed on (`kr_error`, #125): that says nothing about its tests;
    /// - an item whose products changed while it ran (`products_changed`);
    /// - an item that never started its tests (`not_run`), or that kr has no time and no test
    ///   of: kr 0.1.9 and older wrote only that when it never started, and still does when an
    ///   error or a lost connection took the result (#128);
    /// - tests of `kr run --only` (kind "tests"): often still being written, so their
    ///   failures are none kr "has seen" (ADR 0035 §5), and a class can have the name of a
    ///   scenario.
    pub fn is_item_sample(&self) -> bool {
        let f = &self.fields;
        let no_result = f["passed"] == false
            && f["duration_ms"] == 0
            && f["cases"].as_array().is_none_or(Vec::is_empty);
        self.kind == EventKind::ItemEnd
            && !f["kr_error"].is_string()
            && !f["products_changed"].is_string()
            && !f["not_run"].is_string()
            && !no_result
            && f["kind"] != "tests"
    }

    /// The boot time of a [`EventKind::SimLeased`], or `None` when an older kr mixed the
    /// wait for the device into it.
    pub fn boot_ms(&self) -> Option<u64> {
        self.fields["device_wait_ms"].as_u64()?;
        self.fields["boot_ms"].as_u64()
    }
}

/// Appends events to day files in one directory.
#[derive(Debug, Clone)]
pub struct EventLog {
    dir: PathBuf,
}

impl EventLog {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn append(&self, event: &Event) -> Result<()> {
        let day = event.ts.to_zoned(jiff::tz::TimeZone::UTC).date();
        let path = self.dir.join(format!("{day}.ndjson"));
        let mut line = serde_json::to_vec(event)?;
        line.push(b'\n');

        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("failed to create {}", self.dir.display()))?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        file.lock()
            .with_context(|| format!("failed to lock {}", path.display()))?;
        file.write_all(&line)
            .with_context(|| format!("failed to write {}", path.display()))?;
        // The lock is released when `file` is closed.
        Ok(())
    }

    /// Events at or after `since`, oldest file first. Lines that do not parse are skipped.
    pub fn read_since(&self, since: Timestamp) -> Result<Vec<Event>> {
        let first_day = since.to_zoned(jiff::tz::TimeZone::UTC).date().to_string();
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Ok(Vec::new());
        };
        let mut files: Vec<PathBuf> = entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.extension().is_some_and(|x| x == "ndjson")
                    && p.file_stem()
                        .and_then(|s| s.to_str())
                        .is_some_and(|day| day >= first_day.as_str())
            })
            .collect();
        files.sort();
        let mut events = Vec::new();
        for path in files {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("failed to read {}", path.display()))?;
            events.extend(
                text.lines()
                    .filter_map(|l| serde_json::from_str::<Event>(l).ok())
                    .filter(|e| e.ts >= since),
            );
        }
        Ok(events)
    }
}
