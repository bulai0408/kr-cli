//! What a run of named tests leaves behind (ADR 0035 §6): a directory per run with the
//! result bundle, the log and the attachments of each part, and `result.json`, the index
//! that says for every test how it ended, why, and where to look.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use kr_events::RunId;
use kr_run::Verdict;
use kr_run::parts::PartOf;
use kr_xcode::{Attachment, attachments_command, parse_attachments};
use serde::Serialize;
use serde_json::{Value, json};

use super::{ItemResult, XctestRun, with_xcode};
use crate::commands::human_duration;

/// Relative to the repo root. kr never cleans it: how long evidence stays is the project's
/// to decide.
const DIR: &str = "build/kr/evidence";

/// What each part has in its directory, besides `attachments/`.
pub(super) const BUNDLE: &str = "run.xcresult";
pub(super) const LOG: &str = "xcodebuild.log";

/// `build/kr/evidence/<run id>`, relative to the repo root.
pub(super) fn run_dir(run_id: RunId) -> PathBuf {
    Path::new(DIR).join(run_id.to_string())
}

/// `build/kr/evidence/<run id>/<Target.Class>/part-<n>`, relative to the repo root.
pub(super) fn part_dir(run_id: RunId, item: &str, of: PartOf) -> PathBuf {
    run_dir(run_id)
        .join(item.replace('/', "."))
        .join(format!("part-{}", of.index + 1))
}

/// How one test ended and where that shows. `--json` and `result.json` have it with the
/// test; events do not, they are read again and again.
#[derive(Debug, Clone, Serialize)]
pub(super) struct Proof {
    #[serde(skip)]
    pub(super) test: String,
    /// False for a test that was to run and has no result.
    #[serde(skip)]
    pub(super) ran: bool,
    /// Why it did not pass, or why its pass does not count.
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
    part: Option<usize>,
    device: Option<String>,
    xcresult: Option<PathBuf>,
    log: Option<PathBuf>,
    attachments: Vec<Attachment>,
}

/// The proof of each test of a part, from its verdict and what the bundle has attached.
pub(super) fn proofs(
    r: &ItemResult,
    of: PartOf,
    verdict: &Verdict,
    mut attached: BTreeMap<String, Vec<Attachment>>,
) -> Vec<Proof> {
    verdict
        .tests
        .iter()
        .map(|t| Proof {
            test: t.id.clone(),
            ran: true,
            failure: t.failure.clone().or_else(|| r.products_changed.clone()),
            part: Some(of.index + 1),
            device: r.device.clone(),
            xcresult: r.xcresult.clone(),
            log: r.log.clone(),
            attachments: attached.remove(&t.id).unwrap_or_default(),
        })
        .collect()
}

/// Exports the attachments of `bundle` to `dir`, both as in the command line, and returns
/// them by test.
pub(super) fn export(
    run: &XctestRun<'_, '_>,
    bundle: &Path,
    dir: &Path,
) -> Result<BTreeMap<String, Vec<Attachment>>> {
    let cmd = with_xcode(attachments_command(bundle, dir), run.s.developer_dir);
    let out = run.s.runner.run(&cmd.current_dir(&run.cwd))?;
    anyhow::ensure!(
        out.success(),
        "{}",
        out.stderr.lines().next().unwrap_or("xcresulttool failed")
    );
    let dir = run.cwd.join(dir);
    let manifest = dir.join("manifest.json");
    let text = std::fs::read_to_string(&manifest)
        .with_context(|| format!("cannot read {}", manifest.display()))?;
    let mut attached = parse_attachments(&text)?;
    for attachment in attached.values_mut().flatten() {
        attachment.file = dir.join(&attachment.file);
    }
    Ok(attached)
}

/// Adds the `tests` of a part that have no result, with the reason of `r`. What the part
/// left in `dir` before it ended is still where to look.
pub(super) fn account_for(r: &mut ItemResult, dir: &Path, of: PartOf, tests: &[String]) {
    let why = r.summary.first();
    let why = why.map_or("it did not run", String::as_str).to_owned();
    let left = |name: &str| Some(dir.join(name)).filter(|path| path.exists());
    for test in tests {
        if r.proof.iter().all(|p| p.test != *test) {
            r.proof.push(Proof {
                test: test.clone(),
                ran: false,
                failure: Some(why.clone()),
                part: dir.is_dir().then_some(of.index + 1),
                device: r.device.clone(),
                xcresult: left(BUNDLE),
                log: left(LOG),
                attachments: Vec::new(),
            });
        }
    }
}

/// The outcome of a test that was to run and has no result.
const NOT_RUN: &str = "not_run";

/// The item for `--json` and `result.json`: each case with its proof, and the tests without
/// a result as cases with the outcome "not_run".
pub(super) fn item_json(r: &ItemResult) -> Result<Value> {
    let mut item = serde_json::to_value(r)?;
    let mut cases = match item["cases"].take() {
        Value::Array(cases) => cases,
        _ => Vec::new(),
    };
    for proof in &r.proof {
        let more = serde_json::to_value(proof)?;
        let known = cases.iter_mut().find(|c| c["id"] == *proof.test);
        let case = match known {
            Some(case) => case,
            None if !proof.ran => {
                cases.push(json!({ "id": proof.test, "outcome": NOT_RUN, "duration_s": 0.0 }));
                cases.last_mut().expect("just added")
            }
            None => continue,
        };
        if let (Some(case), Value::Object(more)) = (case.as_object_mut(), more) {
            case.extend(more);
        }
    }
    item["cases"] = Value::Array(cases);
    Ok(item)
}

/// What the report of a run of named tests says besides its items.
pub(crate) struct Evidence {
    /// Absolute.
    pub(super) dir: PathBuf,
    /// Tests that were named with their class or target, but that the scheme or test plan
    /// leaves out.
    pub(super) disabled: Vec<String>,
}

impl Evidence {
    /// Writes `result`, the document `--json` prints, next to the evidence. A run whose
    /// index cannot be written keeps its verdict; the document then names no evidence.
    pub(super) fn write(&self, result: &mut Value) {
        let file = self.dir.join(INDEX);
        let write = || -> Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            // Whoever finds the file finds all of it.
            let partial = self.dir.join(format!("{INDEX}.tmp"));
            std::fs::write(&partial, serde_json::to_vec_pretty(result)?)?;
            Ok(std::fs::rename(&partial, &file)?)
        };
        if let Err(e) = write() {
            eprintln!("warning: cannot write {}: {e:#}", file.display());
            result["evidence"] = Value::Null;
        }
    }
}

const INDEX: &str = "result.json";

/// The items of a run of named tests for a person, from the document `--json` prints: the
/// only place that words them, for a run here and for one on `host`. Every test that did
/// not pass or has no result is in what it prints, by name or as one of a number.
pub(crate) fn print_items(result: &Value, host: Option<&str>) {
    let on = host.map(|host| format!(" on {host}")).unwrap_or_default();
    let see = match result["evidence"].as_str() {
        Some(dir) => format!(": see {dir}/{INDEX}{on}"),
        None => String::new(),
    };
    for r in list(&result["items"]) {
        let passed = r["passed"] == true;
        let verdict = match r["tests"]["unverified"].as_u64() {
            _ if passed => "PASS",
            Some(1..) => "UNVERIFIED",
            _ => "FAIL",
        };
        println!("{verdict}: {} ({})", text(&r["name"]), detail(r));
        if passed {
            if let Some(high) = r["high_load"].as_str() {
                println!("  high load: {high}");
            }
        } else {
            let lines: Vec<&str> = list(&r["summary"]).take(3).map(text).collect();
            for line in &lines {
                println!("  {line}");
            }
            let ended = |how: fn(&str) -> bool| {
                let cases = list(&r["cases"]).filter(move |c| how(text(&c["outcome"])));
                cases.map(|c| text(&c["id"]))
            };
            let failed = ended(|outcome| !["passed", NOT_RUN].contains(&outcome));
            let more = failed.filter(|id| !lines.iter().any(|l| l.starts_with(id)));
            let more = more.count();
            if more > 0 {
                println!("  and {more} more that did not pass{see}");
            }
            let lost = ended(|outcome| outcome == NOT_RUN);
            let lost = lost.filter(|id| !lines.iter().any(|l| l.contains(id)));
            let lost = lost.count();
            if lost > 0 {
                println!("  {lost} of its tests did not run or finish{see}");
            }
            let parts = list(&r["parts"]).filter(|p| p["passed"] != true);
            let dirs = parts.filter_map(|p| Path::new(p["log"].as_str()?).parent());
            for dir in dirs {
                println!("  evidence{on}: {}", dir.display());
            }
            if list(&r["parts"]).next().is_none()
                && let Some(log) = r["log"].as_str()
            {
                println!("  log{on}: {log}");
            }
        }
        for note in list(&r["notes"]).map(text) {
            // The host's kr does not know that it was asked from here.
            let note = match host {
                Some(host) => note.replacen(AGAIN, &format!("{AGAIN}--remote {host} "), 1),
                None => note.to_owned(),
            };
            println!("  note: {note}");
        }
    }
}

/// Before the arguments that run something again.
pub(super) const AGAIN: &str = "run it again: kr run ";

/// What a person needs to know after the items: which tests were left out, and where
/// everything is.
pub(crate) fn print_after(result: &Value, host: Option<&str>) {
    let on = host.map(|host| format!(" on {host}")).unwrap_or_default();
    let disabled: Vec<&str> = list(&result["disabled"]).map(text).collect();
    if !disabled.is_empty() {
        println!(
            "not run, disabled in the scheme or test plan: {}",
            disabled.join(", ")
        );
    }
    if let Some(dir) = result["evidence"].as_str() {
        println!("evidence{on}: {dir}");
    }
}

/// "2 tests, 1 skipped, KrSample-Verify-1, 3s" for an item of a `--json` document.
pub(crate) fn detail(item: &Value) -> String {
    let counts = item["tests"].as_object().map(|tests| {
        let n = |outcome: &str| tests.get(outcome).and_then(Value::as_u64).unwrap_or(0);
        let total: u64 = tests.values().filter_map(Value::as_u64).sum();
        let some = ["flaky", "skipped", "unverified"]
            .into_iter()
            .filter(|outcome| n(outcome) > 0)
            .map(|outcome| format!("{} {outcome}", n(outcome)));
        let parts = std::iter::once(format!("{total} tests")).chain(some);
        parts.collect::<Vec<_>>().join(", ")
    });
    let took = Duration::from_millis(item["duration_ms"].as_u64().unwrap_or(0));
    [
        counts,
        item["device"].as_str().map(str::to_owned),
        Some(human_duration(took)),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(", ")
}

fn list(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}
