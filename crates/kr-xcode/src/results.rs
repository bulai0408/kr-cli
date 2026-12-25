//! What xcodebuild says about tests: `-enumerate-tests` JSON and
//! `xcresulttool get test-results tests` JSON.

use std::path::Path;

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
        self.enabled.iter().any(|id| selects(filter, id))
    }
}

/// True if the `-only-testing` style `filter` names the test `id` or something it is in.
pub fn selects(filter: &str, id: &str) -> bool {
    let (filter, id) = (filter.trim_end_matches("()"), id.trim_end_matches("()"));
    id.strip_prefix(filter)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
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
    /// Why it was skipped, if it was and says so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// The identifier that selects just this test with `-only-testing`.
    pub filter: String,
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
        let message = |of: &str| {
            let node = node.children.iter().find(|c| c.node_type == of);
            node.map(|c| c.name.clone())
        };
        let id = match target {
            Some(t) => format!("{t}/{local}"),
            None => local.to_owned(),
        };
        out.push(TestCase {
            filter: only_testing_id(&id, node.node_identifier_url.as_deref()),
            id,
            outcome,
            duration_s: node.duration_in_seconds.unwrap_or(0.0),
            failure: message("Failure Message"),
            skipped: message("Skip Message"),
        });
        return;
    }
    for child in &node.children {
        walk(child, target, out);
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

pub fn results_command(xcresult: &Path) -> Command {
    Command::new("xcrun").args([
        "xcresulttool".to_owned(),
        "get".to_owned(),
        "test-results".to_owned(),
        "tests".to_owned(),
        "--path".to_owned(),
        xcresult.display().to_string(),
        "--compact".to_owned(),
    ])
}
