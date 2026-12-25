//! What a run of named tests leaves behind (ADR 0035 §6): a directory per run with the
//! result bundle, the log and the attachments of each part, and `result.json`, the index
//! that says for every test how it ended, why, and where to look.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use kr_events::RunId;
use kr_run::parts::PartOf;
use kr_run::{Final, Verdict};
use kr_xcode::{Attachment, attachments_command, parse_attachments};
use serde::Serialize;
use serde_json::{Value, json};

use super::{ItemResult, XctestRun, with_xcode};

/// Relative to the repo root. kr never cleans it: how long evidence stays is the project's
/// to decide.
const DIR: &str = "build/kr/evidence";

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
    test: String,
    /// False for a test that was to run and has no result.
    #[serde(skip)]
    ran: bool,
    /// Why it did not pass.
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
            failure: t.failure.clone().filter(|_| t.outcome != Final::Passed),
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

/// Adds the tests in `listed` that have no result, with the item's reason.
pub(super) fn account_for(r: &mut ItemResult, listed: &[String]) {
    let why = r.summary.first();
    let why = why.map_or("it did not run", String::as_str).to_owned();
    for test in listed {
        if r.proof.iter().all(|p| p.test != *test) {
            r.proof.push(Proof {
                test: test.clone(),
                ran: false,
                failure: Some(why.clone()),
                part: None,
                device: r.device.clone(),
                xcresult: None,
                log: None,
                attachments: Vec::new(),
            });
        }
    }
}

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
                cases.push(json!({ "id": proof.test, "outcome": "not_run", "duration_s": 0.0 }));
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
    /// index cannot be written keeps its verdict.
    pub(super) fn write(&self, result: &Value) {
        let file = self.dir.join("result.json");
        let write = || -> Result<()> {
            std::fs::create_dir_all(&self.dir)?;
            Ok(std::fs::write(&file, serde_json::to_vec_pretty(result)?)?)
        };
        if let Err(e) = write() {
            eprintln!("warning: cannot write {}: {e:#}", file.display());
        }
    }

    /// Under a failed item: how many of its tests the report leaves out, and where the
    /// evidence of the parts that did not pass is.
    pub(super) fn print_under(&self, r: &ItemResult) {
        let shown = |p: &&super::evidence::Proof| {
            let named = |line: &String| line.starts_with(&p.test);
            r.summary.iter().take(3).any(named)
        };
        let failed = r.proof.iter().filter(|p| p.ran && p.failure.is_some());
        let more = failed.filter(|p| !shown(p)).count();
        if more > 0 {
            println!(
                "  and {more} more that did not pass: see {}",
                self.dir.join("result.json").display()
            );
        }
        for part in r.parts.iter().filter(|p| !p.passed) {
            if let Some(dir) = part.log.as_deref().and_then(Path::parent) {
                println!("  evidence: {}", dir.display());
            }
        }
    }

    pub(super) fn print_after(&self) {
        if !self.disabled.is_empty() {
            println!(
                "not run, disabled in the scheme or test plan: {}",
                self.disabled.join(", ")
            );
        }
        println!("evidence: {}", self.dir.display());
    }
}
