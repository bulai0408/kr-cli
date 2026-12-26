//! What xcodebuild says about tests: `-enumerate-tests` JSON and
//! `xcresulttool get test-results tests` JSON.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use kr_exec::Command;
use serde::{Deserialize, Serialize};

/// The tests a filter selects, from `-test-enumeration-format json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Enumeration {
    /// Full identifiers, e.g. "KrSampleUITests/LaunchUITests/testShowsGreeting()".
    pub enabled: Vec<String>,
    pub disabled: Vec<String>,
    pub errors: Vec<String>,
}

impl Enumeration {
    pub fn parse(json: &str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Id {
            identifier: String,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Value {
            #[serde(default)]
            enabled_tests: Vec<Id>,
            #[serde(default)]
            disabled_tests: Vec<Id>,
        }
        #[derive(Deserialize)]
        struct Root {
            #[serde(default)]
            errors: Vec<String>,
            #[serde(default)]
            values: Vec<Value>,
        }
        let root: Root = serde_json::from_str(json).context("cannot read the test enumeration")?;
        let mut out = Self {
            errors: root.errors,
            ..Self::default()
        };
        for v in root.values {
            out.enabled
                .extend(v.enabled_tests.into_iter().map(|i| i.identifier));
            out.disabled
                .extend(v.disabled_tests.into_iter().map(|i| i.identifier));
        }
        Ok(out)
    }

    /// True if the `-only-testing` style filter selects at least one enabled test.
    pub fn hits(&self, filter: &str) -> bool {
        let filter = filter.trim_end_matches("()");
        self.enabled.iter().any(|id| {
            let id = id.trim_end_matches("()");
            id == filter || id.starts_with(&format!("{filter}/"))
        })
    }
}

/// True if `filter` names the test `id`, as the enumeration gives it, or something it is
/// in: "T", "T/Class", "T/Outer/Inner", "T/Class/test". The test's parentheses and argument
/// labels may be left out: "T/Suite/fails" names "T/Suite/fails(n:)".
pub fn selects(filter: &str, id: &str) -> bool {
    let under = |rest: &str| rest.is_empty() || rest.starts_with('/');
    let bare = |id: &str| match id.rsplit_once('/') {
        Some((suite, test)) => {
            let name = test.split('(').next().unwrap_or(test);
            format!("{suite}/{name}")
        }
        None => id.to_owned(),
    };
    id.strip_prefix(filter).is_some_and(under) || filter == bare(id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TestOutcome {
    Passed,
    Failed,
    Skipped,
    /// Anything else xcresulttool reports (e.g. "Expected Failure"); counts as passed.
    Other,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestCase {
    /// "Target/Class/method()", the same form as the enumeration.
    pub id: String,
    pub outcome: TestOutcome,
    pub duration_s: f64,
    /// The first failure message, if it failed.
    pub failure: Option<String>,
    /// Every result of it that is not "Passed", at the lowest level that says so. A test
    /// plan's configurations, repetitions and a test's arguments each have a result of
    /// their own, and `outcome` can be a pass although one of them is not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub not_passed: Vec<NotPassed>,
    /// The identifier that selects just this test with `-only-testing`.
    pub filter: String,
}

/// A result of a test, or of one run of it, that is not "Passed".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotPassed {
    /// Which run: the test plan configuration, repetition or arguments, outermost first.
    /// Empty for the test as a whole.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub run: Vec<String>,
    /// As xcresulttool names it; `None` if it gives none.
    pub result: Option<String>,
    /// The failure, skip or known issue message, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

impl std::fmt::Display for NotPassed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.result.as_deref() {
            Some("Failed") => write!(f, "failed")?,
            Some("Skipped") => write!(f, "skipped")?,
            Some("Expected Failure") => write!(f, "failed as expected, which is no pass")?,
            Some(other) => write!(f, "ended as `{other}`")?,
            None => write!(f, "has no result")?,
        }
        if !self.run.is_empty() {
            write!(f, " in {}", self.run.join(", "))?;
        }
        match &self.why {
            Some(why) => write!(f, ": {}", why.lines().next().unwrap_or_default()),
            None => Ok(()),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    #[serde(default)]
    name: String,
    #[serde(default)]
    node_type: String,
    node_identifier: Option<String>,
    #[serde(rename = "nodeIdentifierURL")]
    node_identifier_url: Option<String>,
    result: Option<String>,
    duration_in_seconds: Option<f64>,
    #[serde(default)]
    children: Vec<Node>,
}

/// Every test case in `xcresulttool get test-results tests --compact` output.
pub fn parse_test_results(json: &str) -> Result<Vec<TestCase>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Root {
        test_nodes: Vec<Node>,
    }
    let root: Root = serde_json::from_str(json).context("cannot read the xcresult test results")?;
    let mut out = Vec::new();
    for node in &root.test_nodes {
        walk(node, None, &mut out);
    }
    Ok(out)
}

fn walk(node: &Node, target: Option<&str>, out: &mut Vec<TestCase>) {
    let target = if node.node_type.ends_with("bundle") {
        Some(node.name.as_str())
    } else {
        target
    };
    if node.node_type == "Test Case" {
        let local = node.node_identifier.as_deref().unwrap_or(&node.name);
        let outcome = match node.result.as_deref() {
            Some("Passed") => TestOutcome::Passed,
            Some("Failed") => TestOutcome::Failed,
            Some("Skipped") => TestOutcome::Skipped,
            _ => TestOutcome::Other,
        };
        let failure = node
            .children
            .iter()
            .find(|c| c.node_type == "Failure Message")
            .map(|c| c.name.clone());
        let mut not_passed = Vec::new();
        runs_not_passed(node, &mut Vec::new(), &mut not_passed);
        let id = match target {
            Some(t) => format!("{t}/{local}"),
            None => local.to_owned(),
        };
        out.push(TestCase {
            filter: only_testing_id(&id, node.node_identifier_url.as_deref()),
            id,
            outcome,
            duration_s: node.duration_in_seconds.unwrap_or(0.0),
            failure,
            not_passed,
        });
        return;
    }
    for child in &node.children {
        walk(child, target, out);
    }
}

/// Collects the results under (and of) `node` that are not "Passed", without those that a
/// lower level explains.
fn runs_not_passed(node: &Node, run: &mut Vec<String>, out: &mut Vec<NotPassed>) {
    let before = out.len();
    for child in &node.children {
        let is_run = matches!(
            child.node_type.as_str(),
            "Test Plan Configuration" | "Repetition" | "Arguments" | "Test Case Run" | "Device"
        );
        // Messages, attachments and the like have no result; a kind kr does not know counts
        // if it has one.
        if is_run || child.result.is_some() {
            run.push(child.name.clone());
            runs_not_passed(child, run, out);
            run.pop();
        }
    }
    if out.len() == before && node.result.as_deref() != Some("Passed") {
        let message = node.children.iter().find(|c| {
            matches!(
                c.node_type.as_str(),
                "Failure Message" | "Skip Message" | "Expected Failure"
            )
        });
        out.push(NotPassed {
            run: run.clone(),
            result: node.result.clone(),
            why: message.map(|c| c.name.clone()),
        });
    }
}

/// The identifier to pass to `-only-testing` for one test (`id` as in the
/// enumeration). XCTest methods are given without "()"; Swift Testing functions keep
/// their parentheses and argument labels, e.g. `greets(name:)`. The framework shows in
/// the xcresult `url`: only a Swift Testing URL ends with ")". Without a URL, methods
/// named `test…` count as XCTest.
pub fn only_testing_id(id: &str, url: Option<&str>) -> String {
    let method = id.rsplit('/').next().unwrap_or(id);
    let xctest = match url {
        Some(url) => !url.ends_with(')'),
        None => method.starts_with("test"),
    };
    if xctest {
        id.trim_end_matches("()").to_owned()
    } else {
        id.to_owned()
    }
}

/// Bundles with many recordings are large.
const READ_LIMIT: Duration = Duration::from_secs(10 * 60);

pub fn results_command(xcresult: &Path) -> Command {
    Command::new("xcrun")
        .args([
            "xcresulttool".to_owned(),
            "get".to_owned(),
            "test-results".to_owned(),
            "tests".to_owned(),
            "--path".to_owned(),
            xcresult.display().to_string(),
            "--compact".to_owned(),
        ])
        .timeout(READ_LIMIT)
}

/// A file a test attached to its results: a screenshot, a recording of a failed UI test.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attachment {
    /// What the test called it, as far as xcresulttool still knows.
    pub name: String,
    /// The exported file.
    pub file: PathBuf,
}

/// Exports the attachments of a result bundle to a directory, with a `manifest.json`.
pub fn attachments_command(xcresult: &Path, dir: &Path) -> Command {
    Command::new("xcrun")
        .args([
            "xcresulttool".to_owned(),
            "export".to_owned(),
            "attachments".to_owned(),
            "--path".to_owned(),
            xcresult.display().to_string(),
            "--output-path".to_owned(),
            dir.display().to_string(),
        ])
        .timeout(READ_LIMIT)
}

/// `text` of a URL as it was before it was put there. What is no valid escape stays.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| text.get(at + 1..at + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        out.push(escaped.unwrap_or(bytes[at]));
        at += if escaped.is_some() { 3 } else { 1 };
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// The attachments of each test ("Target/Class/method()") in the `manifest.json` that
/// [`attachments_command`] writes, with file names as they are there.
pub fn parse_attachments(manifest: &str) -> Result<BTreeMap<String, Vec<Attachment>>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Of {
        test_identifier: String,
        #[serde(rename = "testIdentifierURL")]
        test_identifier_url: Option<String>,
        #[serde(default)]
        attachments: Vec<Exported>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Exported {
        exported_file_name: PathBuf,
        suggested_human_readable_name: Option<String>,
    }
    let all: Vec<Of> =
        serde_json::from_str(manifest).context("cannot read the attachments manifest")?;
    let mut out: BTreeMap<String, Vec<Attachment>> = BTreeMap::new();
    for of in all {
        // "test://com.apple.xcode/<project>/<target>/<class>/<method>"
        let target = of
            .test_identifier_url
            .as_deref()
            .and_then(|url| url.strip_prefix("test://"))
            .and_then(|url| url.split('/').nth(2));
        let id = match target {
            Some(target) => format!("{}/{}", percent_decoded(target), of.test_identifier),
            None => of.test_identifier,
        };
        let files = of.attachments.into_iter().map(|a| Attachment {
            name: a.suggested_human_readable_name.unwrap_or_default(),
            file: a.exported_file_name,
        });
        out.entry(id).or_default().extend(files);
    }
    Ok(out)
}
