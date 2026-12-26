//! `kr run --only` (ADR 0035): tests named on the command line. The recordings under
//! `tests/fixtures/run/named` are a real run of the sample project (Xcode 27.3, iOS 18.6),
//! with the simulator's UDID and the `.xctestrun` name of the other fixtures.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use kr_exec::{Recording, read_recording};
use serde_json::{Value, json};

const UDID_1: &str = "31038384-DFE3-45BC-8984-78A3857E5A5F";
const UDID_2: &str = "16704C23-1F75-488E-B084-76C5E1460276";
const LAUNCH: &str = "KrSampleUITests/LaunchUITests";
const SETTINGS: &str = "KrSampleUITests/SettingsUITests";
const SKIPPED: &str = "KrSampleUITests/SkippedUITests";
const CRASH: &str = "KrSampleUITests/CrashUITests";
const GREETING: &str = "KrSampleTests/GreetingTests";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

fn recordings(dir: &str) -> Vec<Recording> {
    let dir = root().join("tests/fixtures/run").join(dir);
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    files.sort();
    files.iter().map(|f| read_recording(f).unwrap()).collect()
}

fn is_test(r: &Recording) -> bool {
    let has = |arg: &str| r.args.iter().any(|a| a == arg);
    has("test-without-building") || has("xcresulttool")
}

fn lists(r: &Recording) -> bool {
    r.args.iter().any(|a| a == "-enumerate-tests")
}

fn runs(r: &Recording) -> bool {
    r.program == "xcodebuild" && is_test(r) && !lists(r)
}

/// Everything around the tests as the gate was recorded, with the test bundle's symbols
/// as they are now, and the recorded tests `case`.
fn named(case: &str) -> Vec<Recording> {
    let mut recs: Vec<Recording> = recordings("gate-default")
        .into_iter()
        .filter(|r| !is_test(r) && !r.args.iter().any(|a| a.starts_with("nm -U")))
        .collect();
    recs.extend(recordings("named/symbols"));
    recs.extend(recordings(&format!("named/{case}")));
    // xcodebuild leaves the bundle, which was not recorded.
    for r in recs.iter_mut().filter(|r| runs(r)) {
        r.writes.push(kr_exec::Written {
            into: "-resultBundlePath".to_owned(),
            name: "Info.plist".to_owned(),
            text: String::new(),
        });
    }
    recs
}

/// `named("skip")`, asked for tests of the UI test target alone.
fn skip() -> Vec<Recording> {
    edited(named("skip"), lists, |r| {
        r.args.retain(|a| a != "-only-testing:KrSampleTests");
    })
}

fn edited(
    mut recs: Vec<Recording>,
    which: fn(&Recording) -> bool,
    edit: impl Fn(&mut Recording),
) -> Vec<Recording> {
    let found: Vec<&mut Recording> = recs.iter_mut().filter(|r| which(r)).collect();
    assert!(!found.is_empty());
    found.into_iter().for_each(edit);
    recs
}

struct Sample {
    home: tempfile::TempDir,
}

struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap_or_else(|e| panic!("{e}: {}{}", self.out, self.err))
    }

    /// `PASS: <name> (…)` and the lines under it.
    fn item(&self, name: &str) -> String {
        let mut lines = self
            .out
            .lines()
            .skip_while(|l| !l.contains(&format!(": {name} (")));
        let first = lines
            .next()
            .unwrap_or_else(|| panic!("no {name}: {}", self.out));
        let under = lines.take_while(|l| l.starts_with("  "));
        std::iter::once(first)
            .chain(under)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

impl Sample {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::copy(root().join("tests/sample/.kr.toml"), repo.join(".kr.toml")).unwrap();
        copy_dir(
            &root().join("tests/fixtures/xcode/products"),
            &repo.join("build/kr/DerivedData/Build/Products"),
        );
        Self { home }
    }

    fn command(&self, recordings: &[Recording], args: &[&str]) -> std::process::Command {
        let dir = tempfile::tempdir_in(self.home.path()).unwrap().keep();
        let files: Vec<String> = recordings
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let p = dir.join(format!("{i:03}.json"));
                std::fs::write(&p, serde_json::to_string(r).unwrap()).unwrap();
                p.display().to_string()
            })
            .collect();
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("kr"));
        cmd.env_clear()
            .env("HOME", self.home.path())
            .env("KR_STATE_DIR", self.state())
            .env("NO_COLOR", "1")
            .env("KR_REPLAY", files.join(":"))
            .env("KR_APPLICATIONS", root().join("tests/fixtures/xcode/apps"))
            .env("KR_RESOURCES__BUILD", "1")
            .env("KR_RESOURCES__SIM", "2")
            .current_dir(self.home.path().join("repo"))
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd
    }

    fn state(&self) -> PathBuf {
        self.home.path().join("state")
    }

    fn kr(&self, recordings: &[Recording], args: &[&str]) -> Ran {
        finish(self.command(recordings, args).spawn().unwrap())
    }

    /// Stops kr with SIGTERM a moment after an event `kind` that `when` accepts.
    fn stopped(
        &self,
        recordings: &[Recording],
        args: &[&str],
        when: impl Fn(&Value) -> bool,
    ) -> Ran {
        let child = self.command(recordings, args).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !self.events().iter().any(&when) {
            assert!(Instant::now() < deadline, "the event did not come");
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        // SAFETY: plain kill(2) to the kr child.
        unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGTERM) };
        finish(child)
    }

    fn events(&self) -> Vec<Value> {
        let mut all = Vec::new();
        for e in std::fs::read_dir(self.state().join("events"))
            .into_iter()
            .flatten()
        {
            let text = std::fs::read_to_string(e.unwrap().path()).unwrap();
            // The last line may still be being written.
            all.extend(text.lines().filter_map(|l| serde_json::from_str(l).ok()));
        }
        all
    }

    /// The fields of the events of `kind`.
    fn of(&self, kind: &str) -> Vec<Value> {
        let events = self.events().into_iter();
        events
            .filter(|e| e["type"] == kind)
            .map(|e| e["fields"].clone())
            .collect()
    }

    /// Names and outcomes of the ended items.
    fn ended(&self) -> Vec<(String, bool)> {
        let name = |f: &Value| f["item"].as_str().unwrap().to_owned();
        let ends = self.of("item_end");
        ends.iter()
            .map(|f| (name(f), f["passed"] == true))
            .collect()
    }
}

fn finish(child: std::process::Child) -> Ran {
    let out = child.wait_with_output().unwrap();
    Ran {
        code: out.status.code(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    }
}

const PASS: [&str; 7] = [
    "run",
    "--only",
    LAUNCH,
    "--only",
    "KrSampleUITests/SettingsUITests/testFailsOnRequest",
    "--only",
    GREETING,
];

#[test]
fn named_tests_are_listed_once_and_reported_by_class_in_the_order_given() {
    let s = Sample::new();
    // Each recording answers once: a second listing or a rerun would find none.
    let ran = s.kr(&named("pass"), &PASS);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    let items: Vec<&str> = ran
        .out
        .lines()
        .filter_map(|l| l.strip_prefix("PASS: "))
        .collect();
    let starts = [
        format!("{LAUNCH} (2 tests, KrSample-Verify-1"),
        format!("{SETTINGS} (1 tests"),
        format!("{GREETING} (2 tests"),
    ];
    assert_eq!(items.len(), 3, "{}", ran.out);
    for (item, start) in items.iter().zip(&starts) {
        assert!(item.starts_with(start.as_str()), "{item}");
    }
    assert!(ran.out.contains("run: 3/3 PASS"), "{}", ran.out);

    let planned = s.of("parts_planned");
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0]["tests"], 5);
    assert_eq!(planned[0]["lanes"], 1);
    assert_eq!(planned[0]["missing"], json!([]));
    let mut tests: Vec<&str> = Vec::new();
    for part in planned[0]["parts"].as_array().unwrap() {
        assert_eq!((&part["part"], &part["parts"]), (&json!(1), &json!(1)));
        tests.extend(
            part["tests"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t.as_str().unwrap()),
        );
    }
    assert_eq!(tests.len(), 5);

    let ends = s.of("item_end");
    assert_eq!(ends.len(), 3);
    for end in &ends {
        assert_eq!(end["kind"], "tests");
        let part = &end["parts"][0];
        assert_eq!(part["device"], "KrSample-Verify-1");
        assert_eq!(part["passed"], true);
        assert!(part["started"].as_str().unwrap() <= part["ended"].as_str().unwrap());
        assert!(part["xcresult"].as_str().unwrap().ends_with(".xcresult"));
    }
    assert_eq!(s.of("item_start").len(), 3);
    assert_eq!(s.of("sim_leased").len(), 1, "one lane");
    assert_eq!(s.of("run_start")[0]["targets"].as_array().unwrap().len(), 3);
}

#[test]
fn a_failed_named_test_is_not_run_again_and_leaves_nothing_to_decide() {
    let s = Sample::new();
    let recs = named("fail");
    let ran = s.kr(&recs, &["--json", "run", "--only", SETTINGS]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let out = ran.json();
    assert_eq!(out["concluded"], true);
    assert_eq!(out["decisions"], json!([]));
    let item = &out["items"][0];
    assert_eq!(item["name"], SETTINGS);
    assert_eq!(item["tests"]["failed"], 1);
    assert_eq!(item["tests"]["passed"], 1);
    assert_eq!(item["flaky"], json!([]));
    assert_eq!(s.of("rerun").len(), 0);
    assert_eq!(s.of("decision_point").len(), 0);
    let notes = item["notes"].as_array().unwrap();
    let again = format!("run it again: kr run --only '{SETTINGS}/testFailsOnRequest()'");
    assert_eq!(notes.last().unwrap(), &json!(again));
}

#[test]
fn the_failure_of_a_named_test_is_none_kr_has_seen() {
    // Somebody writes a test and it fails; then it fails in a scenario. Still a decision.
    let s = Sample::new();
    s.kr(&named("fail"), &["run", "--only", SETTINGS]);
    let mut recs: Vec<Recording> = recordings("gate-default");
    recs.retain(|r| !is_test(r));
    recs.extend(recordings("broken"));
    let ran = s.kr(&recs, &["run", "broken"]);
    assert_eq!(ran.code, Some(4), "{}{}", ran.out, ran.err);
    let point = &s.of("decision_point")[0];
    assert_eq!(point["evidence"]["history"]["runs"], 0);
}

#[test]
fn a_failure_under_high_load_is_not_run_again_but_says_so() {
    let sysctl = read_recording(&root().join("tests/fixtures/sysctl/m3-imac.json")).unwrap();
    let start = sysctl.stdout.find("vm.loadavg:").unwrap();
    let end = start + sysctl.stdout[start..].find('\n').unwrap();
    let with_load = |load: &str, times: usize| {
        let line = format!("vm.loadavg: {{ {load} {load} {load} }}");
        let mut r = sysctl.clone();
        r.stdout.replace_range(start..end, &line);
        vec![r; times]
    };
    let mut without: Vec<Recording> = named("fail");
    without.retain(|r| r.program != "sysctl");
    for (load, note) in [
        (
            "99.00",
            "the load was high while it ran (1-minute load 99.00",
        ),
        ("1.00", "the load was not high while it ran"),
    ] {
        let s = Sample::new();
        let mut recs = without.clone();
        recs.extend(with_load(load, 8));
        let ran = s.kr(&recs, &["run", "--only", SETTINGS]);
        assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
        assert!(ran.item(SETTINGS).contains(note), "{}", ran.out);
        assert_eq!(s.of("rerun").len(), 0);
    }
}

#[test]
fn a_skipped_test_fails_its_class_with_the_reason() {
    let s = Sample::new();
    let ran = s.kr(
        &skip(),
        &[
            "run",
            "--only",
            SKIPPED,
            "--only",
            "KrSampleUITests/LaunchUITests/testFlakyOnce",
        ],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item(SKIPPED);
    assert!(item.starts_with("FAIL: "), "{item}");
    assert!(
        item.contains(&format!(
            "{SKIPPED}/testOnlyOnIPad() was skipped: Test skipped - only on an iPad"
        )),
        "{item}"
    );
    assert!(!item.contains("note:"), "nothing to run again: {item}");
    assert!(ran.item(LAUNCH).starts_with("PASS: "));
    assert!(ran.out.contains("run: 1/2 PASS"), "{}", ran.out);
    // The index has the reason with the test.
    let result = read_json(&evidence(&s).join("result.json"));
    let skipped = case(&result, &format!("{SKIPPED}/testOnlyOnIPad()"));
    assert_eq!(skipped["outcome"], "skipped");
    assert_eq!(
        skipped["failure"],
        "skipped: Test skipped - only on an iPad"
    );

    // Judged again later, it is still what it was.
    let again = s.kr(&[], &["--json", "rejudge"]).json();
    assert_eq!(again["items"], 2, "{again:#}");
    assert_eq!(again["changed"], 0, "{again:#}");
    assert_eq!(again["decision_points"], json!([]));
}

#[test]
fn a_crash_fails_the_class_though_the_other_test_ran() {
    let s = Sample::new();
    let ran = s.kr(&named("crash"), &["run", "--only", CRASH]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item(CRASH);
    assert!(
        item.starts_with(&format!("FAIL: {CRASH} (2 tests")),
        "{item}"
    );
    assert!(
        item.contains("testACrash(): Crash: KrSampleUITests-Runner at _XCTRunnerRunTests"),
        "{item}"
    );
}

#[test]
fn a_run_without_results_or_with_too_few_fails() {
    // The bundle is there, but a listed test is not in it.
    let s = Sample::new();
    let half = edited(
        named("crash"),
        |r| r.args[0] == "xcresulttool",
        |r| {
            r.stdout = r.stdout.replace("testACrash()", "gone").replace(
                r#""nodeType":"Test Case","result":"Failed""#,
                r#""nodeType":"Lost""#,
            );
        },
    );
    let ran = s.kr(&half, &["run", "--only", CRASH]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item(CRASH);
    let why = format!("ran 1 of 2 selected tests; not run: {CRASH}/testACrash()");
    assert!(item.contains(&why), "{item}");
    assert!(
        item.contains(&format!("run it again: kr run --only {CRASH}")),
        "{item}"
    );

    // No readable bundle at all.
    let s = Sample::new();
    let none = edited(
        named("crash"),
        |r| r.args[0] == "xcresulttool",
        |r| {
            r.status = Some(1);
            r.stdout.clear();
        },
    );
    let ran = s.kr(&none, &["run", "--only", CRASH]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.item(CRASH).contains("no test results: "), "{}", ran.out);

    // Not even a bundle: nothing points to one.
    let s = Sample::new();
    let none = edited(none, runs, |r| r.writes.clear());
    s.kr(&none, &["run", "--only", CRASH]);
    let result = read_json(&evidence(&s).join("result.json"));
    let item = &result["items"][0];
    assert_eq!(item["xcresult"], Value::Null);
    assert_eq!(item["parts"][0]["xcresult"], Value::Null);
    assert!(Path::new(item["log"].as_str().unwrap()).is_file());
}

#[test]
fn a_name_the_bundle_cannot_have_is_reported_before_queueing_for_a_simulator() {
    let s = Sample::new();
    let misspelt = "KrSampleUITests/LaunchUITestz";
    let ran = s.kr(
        &named("pass"),
        &[
            "run", "--only", LAUNCH, "--only", misspelt, "--only", "Nope/A",
        ],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    for line in [
        "FAIL: run · filters failed; nothing ran",
        "  `KrSampleUITests/LaunchUITestz` matches no test: no class, suite or function of that name is in the test bundle (from --only)",
        "  `Nope/A` names test target `Nope`, which scheme KrSample does not build",
    ] {
        assert!(ran.out.contains(line), "{line}: {}", ran.out);
    }
    assert!(s.of("queue_start").iter().all(|f| f["resource"] != "sim"));
}

#[test]
fn whatever_the_device_has_can_be_named() {
    // Real, each hard to see in the symbols or refused by xcodebuild while listing: a class
    // with only inherited methods, a nested suite, a test with arguments, a free function,
    // a Swift Testing function without its parentheses.
    let s = Sample::new();
    let names = [
        "KrSampleUITests/ChildUITests",
        "KrSampleTests/Outer/Inner",
        "KrSampleTests/FailParam/fails",
        "KrSampleTests/freeFunction",
        "KrSampleTests/GreetingTests/greetsByName",
    ];
    let mut args = vec!["run"];
    args.extend(names.iter().flat_map(|n| ["--only", n]));
    let ran = s.kr(&named("odd"), &args);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    let classes = [
        "KrSampleUITests/ChildUITests",
        "KrSampleTests/Outer/Inner",
        "KrSampleTests/FailParam",
        "KrSampleTests",
        GREETING,
    ];
    for class in classes {
        assert!(ran.item(class).contains("(1 tests"), "{}", ran.out);
    }
}

/// The arguments of the `kr run …` commands printed as "run it again", as a shell reads
/// them, joined into one command.
fn run_again(ran: &Ran) -> Vec<String> {
    let commands = ran.out.lines();
    let commands = commands.filter_map(|l| l.split_once("run it again: kr run "));
    let all: Vec<&str> = commands.map(|(_, args)| args).collect();
    assert!(!all.is_empty(), "{}", ran.out);
    let out = std::process::Command::new("sh")
        .args(["-c", &format!("printf '%s\\n' run {}", all.join(" "))])
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    text.lines().map(str::to_owned).collect()
}

#[test]
fn the_command_to_run_failures_again_is_one_kr_takes() {
    let s = Sample::new();
    let ran = s.kr(
        &named("fail-odd"),
        &[
            "run",
            "--only",
            "KrSampleUITests/ChildUITests",
            "--only",
            "KrSampleTests/FailParam",
        ],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let args = run_again(&ran);
    assert_eq!(
        args,
        [
            "run",
            "--only",
            "KrSampleUITests/ChildUITests/testFailsWhenAsked()",
            "--only",
            "KrSampleTests/FailParam/fails(n:)",
        ]
    );
    // Recorded with just these arguments: both tests ran again, and failed again.
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let again = s.kr(&named("fail-again"), &args);
    assert_eq!(again.code, Some(1), "{}{}", again.out, again.err);
    assert!(again.out.contains("run: 0/2 PASS"), "{}", again.out);
    assert!(
        again
            .item("KrSampleTests/FailParam")
            .contains("fails(n:): failed in 2: Expectation failed: n != 2 || !failAlways"),
        "{}",
        again.out
    );
    assert_eq!(run_again(&again), args);
}

#[test]
fn a_pass_with_anything_else_below_it_is_no_pass() {
    // Real test plans: two languages; failed tests run again. And known issues.
    let plan = "KrSampleUITests/PlanUITests";
    for (case, names, says) in [
        (
            "languages",
            vec![plan],
            vec![
                "testSkipsInFrench() was skipped in French: Test skipped - not translated yet",
                "testFailsInFrench(): failed in French: failed - mauvais",
            ],
        ),
        (
            "retry",
            vec![plan],
            vec!["testFailsTheFirstTime(): failed in First Run: failed - first run"],
        ),
        (
            "expected",
            vec![
                "KrSampleUITests/ExpectedUITests",
                "KrSampleTests/KnownIssueTests",
            ],
            vec![
                "testFailsAsExpected(): failed as expected, which is no pass: a known bug",
                "hasAKnownIssue(): failed as expected, which is no pass: a known bug",
            ],
        ),
    ] {
        let s = Sample::new();
        let mut args = vec!["run"];
        args.extend(names.iter().flat_map(|n| ["--only", n]));
        let ran = s.kr(&named(case), &args);
        // Not 4 either: there is nothing to decide.
        assert_eq!(ran.code, Some(1), "{case}: {}{}", ran.out, ran.err);
        for line in says {
            assert!(ran.out.contains(line), "{case}: {line}: {}", ran.out);
        }
        assert!(
            ran.out.contains(&format!("run: 0/{} PASS", names.len())),
            "{}",
            ran.out
        );
        assert_eq!(s.of("decision_point").len(), 0, "{case}");
        let again = s.kr(&[], &["--json", "rejudge"]).json();
        assert_eq!(again["changed"], 0, "{case}: {again:#}");
        assert_eq!(again["decision_points"], json!([]), "{case}");
    }
}

#[test]
fn a_name_the_device_does_not_list_fails_and_the_others_run() {
    // The class is there, so only the device can tell that the method is not.
    let s = Sample::new();
    let missing = "KrSampleUITests/LaunchUITests/testShowsGreting";
    let flaky = "KrSampleUITests/LaunchUITests/testFlakyOnce";
    let ran = s.kr(
        &skip(),
        &["run", "--only", missing, "--only", flaky, "--only", SKIPPED],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item(missing);
    assert!(item.starts_with("FAIL: "), "{item}");
    assert!(
        item.contains(&format!(
            "`{missing}` selects no test on the device; did you mean `{LAUNCH}/testShowsGreeting()`?"
        )),
        "{item}"
    );
    assert!(ran.item(LAUNCH).starts_with("PASS: "));
    assert_eq!(s.of("parts_planned")[0]["missing"], json!([missing]));
    assert!(s.ended().contains(&(missing.to_owned(), false)));
    for end in s.of("item_end") {
        let why = end["not_run"].as_str().unwrap_or_default();
        let selects_none = why.contains("selects no test on the device");
        assert_eq!(selects_none, end["item"] == missing, "{end:#}");
    }
}

#[test]
fn a_test_that_two_test_plans_list_runs_once() {
    let s = Sample::new();
    let recs = edited(named("pass"), lists, |r| {
        let start = r.stdout.find("\n{").unwrap_or(0);
        let mut list: Value = serde_json::from_str(&r.stdout[start..]).unwrap();
        let plans = list["values"].as_array_mut().unwrap();
        plans.push(plans[0].clone());
        r.stdout = list.to_string();
    });
    let ran = s.kr(&recs, &PASS);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert_eq!(s.of("parts_planned")[0]["tests"], 5);
}

#[test]
fn a_disabled_test_fails_and_says_so() {
    let s = Sample::new();
    let off = "KrSampleUITests/LaunchUITests/testFlakyOnce()";
    let recs = edited(skip(), lists, |r| {
        let start = r.stdout.find("\n{").unwrap_or(0);
        let mut list: Value = serde_json::from_str(&r.stdout[start..]).unwrap();
        let plan = &mut list["values"][0];
        let enabled = plan["enabledTests"].as_array_mut().unwrap();
        enabled.retain(|t| t["identifier"] != off);
        plan["disabledTests"] = json!([{ "identifier": off }]);
        r.stdout = list.to_string();
    });
    let ran = s.kr(&recs, &["run", "--only", SKIPPED, "--only", off]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(
        ran.item(off)
            .contains(&format!("`{off}` is disabled in the scheme or test plan")),
        "{}",
        ran.out
    );
}

#[test]
fn a_device_that_cannot_list_the_tests_fails_every_name() {
    type Break = fn(&mut Recording);
    let ways: [(Break, &str); 4] = [
        (
            |r| r.stdout = r#"{"errors":["no runner"],"values":[]}"#.to_owned(),
            "xcodebuild could not list the tests: no runner",
        ),
        (
            |r| r.stdout = "garbage".to_owned(),
            "xcodebuild listed no tests at all (log: ",
        ),
        // The list is whole, but xcodebuild did not end well.
        (
            |r| r.status = Some(70),
            "xcodebuild could not list the tests: it exited 70 (log: ",
        ),
        (
            |r| {
                r.status = None;
                r.timed_out = true;
            },
            "xcodebuild did not list the tests in time (log: ",
        ),
    ];
    let flaky = "KrSampleUITests/LaunchUITests/testFlakyOnce";
    for (broken, why) in ways {
        let s = Sample::new();
        let recs = edited(skip(), lists, broken);
        let ran = s.kr(&recs, &["run", "--only", SKIPPED, "--only", flaky]);
        assert_eq!(ran.code, Some(1), "{why}: {}{}", ran.out, ran.err);
        for name in [SKIPPED, flaky] {
            assert!(ran.item(name).contains(why), "{why}: {}", ran.out);
        }
        assert!(ran.out.contains("run: 0/2 PASS"), "{}", ran.out);
    }
}

#[test]
fn a_crash_of_kr_while_listing_fails_every_name() {
    let s = Sample::new();
    let recs = edited(named("pass"), lists, |r| r.panics = true);
    let ran = s.kr(&recs, &PASS);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 0/3 PASS"), "{}", ran.out);
    for end in s.of("item_end") {
        assert_eq!(end["kind"], "tests");
        assert!(
            end["kr_error"].as_str().unwrap().contains("panicked"),
            "{end}"
        );
    }
    assert_eq!(s.of("item_end").len(), 3);
}

#[test]
fn a_stop_while_a_class_runs_leaves_it_interrupted_and_the_rest_not_started() {
    let s = Sample::new();
    let slow = edited(named("pass"), runs, |r| r.duration_ms = Some(20_000));
    let ran = s.stopped(&slow, &PASS, |e| e["type"] == "item_start");
    assert_eq!(ran.code, Some(143), "{}{}", ran.out, ran.err);
    let aborted = &s.of("run_aborted")[0];
    assert_eq!(aborted["interrupted"].as_array().unwrap().len(), 1);
    assert_eq!(aborted["not_started"].as_array().unwrap().len(), 2);
    assert!(s.ended().is_empty(), "no item has a result");
    assert!(!ran.out.contains("FAIL"), "{}", ran.out);
}

#[test]
fn a_stop_while_listing_leaves_every_name_interrupted() {
    let s = Sample::new();
    let slow = edited(named("pass"), lists, |r| r.duration_ms = Some(20_000));
    let ran = s.stopped(&slow, &PASS, |e| e["type"] == "sim_leased");
    assert_eq!(ran.code, Some(143), "{}{}", ran.out, ran.err);
    let aborted = &s.of("run_aborted")[0];
    let names = json!([LAUNCH, format!("{SETTINGS}/testFailsOnRequest"), GREETING]);
    assert_eq!(aborted["interrupted"], names);
    assert_eq!(aborted["not_started"], json!([]));
    assert!(s.ended().is_empty());
}

#[test]
fn tests_run_on_the_named_device_under_the_given_task() {
    let s = Sample::new();
    let recs: Vec<Recording> = named("fail")
        .into_iter()
        .map(|mut r| {
            for a in r.args.iter_mut().filter(|a| a.contains(UDID_1)) {
                *a = a.replace(UDID_1, UDID_2);
            }
            r
        })
        .collect();
    let args = [
        "run",
        "--only",
        SETTINGS,
        "--name",
        "KrSample-Verify-2",
        "--task",
        "verify settings",
    ];
    let ran = s.kr(&recs, &args);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let leased = &s.of("sim_leased")[0];
    assert_eq!(leased["device"], "KrSample-Verify-2");
    assert_eq!(
        leased["selection"],
        json!({ "by": "name", "value": "KrSample-Verify-2" })
    );
    let tasks: Vec<Value> = s
        .of("queue_start")
        .iter()
        .map(|f| f["task"].clone())
        .collect();
    assert_eq!(tasks, ["verify settings build", "verify settings"]);
    assert!(
        ran.item(SETTINGS)
            .ends_with("testFailsOnRequest()' --name KrSample-Verify-2"),
        "{}",
        ran.out
    );
}

#[test]
fn the_task_is_named_after_the_first_test() {
    let s = Sample::new();
    s.kr(&named("pass"), &PASS);
    let tasks: Vec<Value> = s
        .of("queue_start")
        .iter()
        .map(|f| f["task"].clone())
        .collect();
    let task = format!("run --only {LAUNCH} +2");
    assert_eq!(tasks, [format!("{task} build"), task]);
}

#[test]
fn a_test_is_expected_to_take_as_long_as_it_did_there() {
    let s = Sample::new();
    s.kr(&named("pass"), &PASS);
    s.kr(&named("pass"), &PASS);
    let plans = s.of("parts_planned");
    let estimate = |plan: &Value, item: &str| {
        let parts = plan["parts"].as_array().unwrap().iter();
        let part = parts.clone().find(|p| p["item"] == item).unwrap();
        part["estimate_ms"].as_u64().unwrap()
    };
    // Without history, half a minute each.
    assert_eq!(estimate(&plans[0], LAUNCH), 60_000);
    assert_eq!(estimate(&plans[0], GREETING), 60_000);
    let mut took: Vec<(String, f64)> = Vec::new();
    for end in s.of("item_end").iter().take(3) {
        for case in end["cases"].as_array().unwrap() {
            let id = case["id"].as_str().unwrap().to_owned();
            took.push((id, case["duration_s"].as_f64().unwrap()));
        }
    }
    let of = |name: &str| -> Vec<f64> {
        let some = took.iter().filter(|(id, _)| id.starts_with(name));
        some.map(|(_, s)| *s).collect()
    };
    let near = |ms: u64, s: f64| assert!(ms.abs_diff((s * 1000.0) as u64) <= 1, "{ms} ms, {s} s");
    near(estimate(&plans[1], LAUNCH), of(LAUNCH).iter().sum());

    // A UI test without history takes as long as UI tests do, not as the unit tests, which
    // take no time at all.
    s.kr(&named("fail"), &["run", "--only", SETTINGS]);
    let mut ui = of("KrSampleUITests/");
    ui.sort_by(f64::total_cmp);
    assert_eq!((ui.len(), of("KrSampleTests/").len()), (3, 2));
    let known = of("KrSampleUITests/SettingsUITests/testFailsOnRequest()")[0];
    near(estimate(&s.of("parts_planned")[2], SETTINGS), known + ui[1]);
}

#[test]
fn only_passes_on_devices_of_the_same_kind_say_how_long_a_test_takes() {
    let end = |device: &str, outcome: &str, seconds: f64| {
        let id = "KrSampleUITests/CrashUITests/testACrash()";
        let case = json!({ "id": id, "outcome": outcome, "duration_s": seconds });
        json!({
            "ts": jiff::Timestamp::now(), "run_id": "019f0000-0000-7000-8000-000000000001",
            "project": "KrSample", "type": "item_end",
            "fields": { "item": "x", "device": device, "cases": [case] },
        })
    };
    let s = Sample::new();
    let events = s.state().join("events");
    std::fs::create_dir_all(&events).unwrap();
    let day = jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();
    // Of other products than the run was given, maybe.
    let mut changed = end("KrSample-Verify-1", "passed", 300.0);
    changed["fields"]["products_changed"] = json!("App was written again");
    let lines = [
        end("KrSample-Verify-2", "passed", 80.0), // the other device of the kind
        end("KrSample-Verify-1", "failed", 600.0),
        end("KrSample-Verify-iPad-1", "passed", 300.0),
        end("somebody's iPhone", "passed", 300.0),
        changed,
    ];
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    std::fs::write(events.join(format!("{day}.ndjson")), text).unwrap();
    s.kr(&named("crash"), &["run", "--only", CRASH]);
    // The other test of the class is taken to last as long.
    assert_eq!(s.of("parts_planned")[0]["parts"][0]["estimate_ms"], 160_000);
}

#[test]
fn the_quarantine_excuses_no_named_test() {
    let s = Sample::new();
    let list = json!({
        "schema_version": 1, "limit": 1, "basis": "test",
        "tests": [{
            "item": SETTINGS, "test": format!("{SETTINGS}/testFailsOnRequest()"),
            "reason": "flaky", "added": "2026-12-25",
        }],
    });
    let dir = s.home.path().join("repo/.kr");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("quarantine.json"), list.to_string()).unwrap();
    let ran = s.kr(&named("fail"), &["run", "--only", SETTINGS]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.item(SETTINGS).starts_with("FAIL: "), "{}", ran.out);
    assert_eq!(s.of("item_end")[0]["quarantined"], json!([]));
}

#[test]
fn rejudging_a_named_test_does_not_use_the_quarantine_either() {
    let s = Sample::new();
    let plan = "KrSampleUITests/PlanUITests";
    s.kr(&named("retry"), &["run", "--only", plan]);
    let dir = s.home.path().join("repo/.kr");
    std::fs::create_dir_all(&dir).unwrap();
    let list = json!({
        "schema_version": 1, "limit": 1, "basis": "test",
        "tests": [{
            "item": plan, "test": format!("{plan}/testFailsTheFirstTime()"),
            "reason": "flaky", "added": "2026-12-25",
        }],
    });
    std::fs::write(dir.join("quarantine.json"), list.to_string()).unwrap();
    let again = s.kr(&[], &["--json", "rejudge"]).json();
    assert_eq!(
        (&again["items"], &again["changed"]),
        (&json!(1), &json!(0)),
        "{again:#}"
    );
}

/// The products of another build, outside of where kr builds, and their `.xctestrun`.
fn given_products(s: &Sample) -> (PathBuf, PathBuf) {
    let repo = s.home.path().join("repo");
    let dir = repo.join("build/Mine/Products");
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::rename(repo.join("build/kr/DerivedData/Build/Products"), &dir).unwrap();
    // Not recorded: the executables.
    std::fs::create_dir_all(dir.join("Debug-iphonesimulator/KrSampleUITests-Runner.app")).unwrap();
    std::fs::write(app(&dir), "built once").unwrap();
    // As an XCFramework that is linked and not embedded: only dyld is told of it.
    let extra = dir.join("Debug-iphonesimulator/Extra.framework");
    std::fs::create_dir(&extra).unwrap();
    std::fs::write(extra.join("Extra"), "built once").unwrap();
    let file = dir.join("KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun");
    (dir, file)
}

fn app(products: &Path) -> PathBuf {
    let app = products.join("Debug-iphonesimulator/KrSample.app");
    std::fs::create_dir_all(&app).unwrap();
    app.join("KrSample")
}

const GIVEN: &str = "build/Mine/Products/KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun";

/// `recs` as recorded with the given products, and without anything that builds.
fn with_given(recs: Vec<Recording>) -> Vec<Recording> {
    let mut recs = recs;
    recs.retain(|r| {
        let builds = r.args.iter().any(|a| a == "build-for-testing");
        !builds && !r.args.iter().any(|a| a.starts_with("xcodegen"))
    });
    for a in recs.iter_mut().flat_map(|r| &mut r.args) {
        *a = a.replace("build/kr/DerivedData/Build/Products", "build/Mine/Products");
    }
    recs
}

#[test]
fn given_products_are_run_and_not_built() {
    let s = Sample::new();
    given_products(&s);
    let args = [&["--json"], &PASS[..], &["--xctestrun", GIVEN]].concat();
    let ran = s.kr(&with_given(named("pass")), &args);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    // Nothing was built and no build slot asked for.
    let resources: Vec<Value> = s
        .of("queue_start")
        .iter()
        .map(|f| f["resource"].clone())
        .collect();
    assert_eq!(resources, ["sim"]);
    assert!(s.of("build_cache_hit").is_empty());
    let build = &ran.json()["build"];
    assert!(
        build["xctestrun"].as_str().unwrap().ends_with(GIVEN),
        "{build}"
    );
    let hash = build["products_hash"].as_str().unwrap();
    assert_eq!(hash.len(), 64);
    for end in s.of("item_end") {
        assert_eq!(end["identity"]["products_hash"], hash);
        assert_eq!(end["identity"]["input_hash"], Value::Null);
    }
    // Another run of the same products says so too; a person sees which they were.
    let ran = s.kr(&with_given(named("pass")), &args[1..]);
    assert!(
        ran.out.contains("run: 3/3 PASS · tests of /"),
        "{}",
        ran.out
    );
    assert_eq!(
        s.of("item_end").last().unwrap()["identity"]["products_hash"],
        hash
    );
}

/// What somebody does to the products in a directory.
type Change = fn(&Path);

/// Runs [`PASS`] with given products and does `change` to them while the `nth` class runs.
/// Returns the classes in the order they ran, too.
fn changed_during(s: &Sample, nth: usize, change: Change) -> (Ran, Vec<String>) {
    let (dir, _) = given_products(s);
    let recs = edited(with_given(named("pass")), runs, |r| {
        r.duration_ms = Some(1500)
    });
    let args = [&PASS[..], &["--xctestrun", GIVEN]].concat();
    let child = s.command(&recs, &args).spawn().unwrap();
    // A part has its directory once kr has seen that the products are the same.
    let parts = || {
        let runs = std::fs::read_dir(s.home.path().join("repo/build/kr/evidence"));
        let runs = runs.into_iter().flatten().map(|run| run.unwrap().path());
        runs.flat_map(|run| std::fs::read_dir(run).unwrap())
            .filter(|class| class.as_ref().unwrap().path().join("part-1").is_dir())
            .count()
    };
    let deadline = Instant::now() + Duration::from_secs(30);
    while parts() < nth {
        assert!(Instant::now() < deadline, "class {nth} did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    change(&dir);
    let ran = finish(child);
    let order = s.ended().into_iter().map(|(name, _)| name).collect();
    (ran, order)
}

const REBUILT: Change = |dir| std::fs::write(app(dir), "built twice").unwrap();

#[test]
fn products_that_change_while_a_part_runs_fail_it_and_the_ones_after_it() {
    let ways: [(Change, &str); 3] = [
        (
            |dir| {
                let extra = dir.join("Debug-iphonesimulator/Extra.framework/Extra");
                std::fs::write(extra, "built twice").unwrap();
            },
            "Extra.framework/Extra was written again",
        ),
        (REBUILT, "KrSample.app/KrSample was written again"),
        (|dir| std::fs::remove_dir_all(dir).unwrap(), "cannot read /"),
    ];
    for (change, says) in ways {
        let s = Sample::new();
        let (ran, order) = changed_during(&s, 2, change);
        assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
        // The one that had ended before was checked, and stands.
        assert!(ran.out.contains("run: 1/3 PASS"), "{}", ran.out);
        assert!(
            ran.item(&order[0]).starts_with("PASS: "),
            "{}",
            ran.item(&order[0])
        );
        let during = ran.item(&order[1]);
        let why = "the test products changed while this part ran: ";
        assert!(during.starts_with("FAIL: "), "{during}");
        assert!(during.contains(&format!("\n  {why}")), "{during}");
        assert!(during.contains(says), "{says}: {during}");
        // Its tests did not fail, but have to run again.
        assert!(!during.contains("did not pass"), "{during}");
        assert!(
            during.contains(&format!("run it again: kr run --only {} ", order[1])),
            "{during}"
        );
        let after = ran.item(&order[2]);
        assert!(after.starts_with("FAIL: "), "{after}");
        assert!(
            after.contains("\n  the test products changed during the run: "),
            "{after}"
        );
        // Nobody rebuilds what is not kr's.
        assert!(s.of("queue_start").iter().all(|f| f["resource"] == "sim"));

        let marked = |f: &Value| f["products_changed"].as_str().map(|w| w.starts_with(why));
        let ends = s.of("item_end");
        assert_eq!(
            ends.iter().map(marked).collect::<Vec<_>>(),
            [None, Some(true), None]
        );
        // Only the last one never started.
        let not_run = ends.iter().map(|f| f["not_run"].is_string());
        assert_eq!(not_run.collect::<Vec<_>>(), [false, false, true]);
        assert_eq!(ends[1]["tests"]["failed"], 0);
        let result = read_json(&evidence(&s).join("result.json"));
        let items = result["items"].as_array().unwrap();
        let item = items.iter().find(|i| i["name"] == *order[1]).unwrap();
        assert_eq!(marked(item), Some(true));
        assert_eq!(item["parts"][0]["passed"], false);
        for case in item["cases"].as_array().unwrap() {
            assert_eq!(case["outcome"], "passed");
            assert_eq!(case["failure"], item["products_changed"]);
        }
        // Judged again it is no pass either.
        let again = s.kr(&[], &["--json", "rejudge"]).json();
        assert_eq!(again["changed"], 0, "{again:#}");
        let runs = s.state().join("runs");
        let run = std::fs::read_dir(runs).unwrap().next().unwrap().unwrap();
        let logs = format!("{}.part-1/verdict.json", order[1].replace('/', "."));
        let verdict = read_json(&run.path().join(logs));
        assert!(marked(&verdict["first"]).unwrap(), "{verdict:#}");
        assert_eq!(verdict["verdict"]["reasons"].as_array().unwrap().len(), 1);
    }
}

#[test]
fn products_that_change_while_the_last_part_runs_leave_no_pass() {
    let s = Sample::new();
    let (ran, order) = changed_during(&s, 3, REBUILT);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 2/3 PASS"), "{}", ran.out);
    let last = ran.item(&order[2]);
    assert!(last.contains("changed while this part ran"), "{last}");
}

#[test]
fn products_written_again_as_they_were_while_a_part_runs_are_no_change() {
    let s = Sample::new();
    let (ran, _) = changed_during(&s, 1, |dir| {
        std::fs::write(app(dir), "built once").unwrap();
    });
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert!(ran.out.contains("run: 3/3 PASS"), "{}", ran.out);
}

#[test]
fn the_command_to_run_again_names_the_given_products() {
    let s = Sample::new();
    given_products(&s);
    let ran = s.kr(
        &with_given(named("fail")),
        &[
            "run",
            "--only",
            SETTINGS,
            "--xctestrun",
            GIVEN,
            "--kind",
            "default",
        ],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert_eq!(
        run_again(&ran),
        [
            "run",
            "--only",
            "KrSampleUITests/SettingsUITests/testFailsOnRequest()",
            "--xctestrun",
            GIVEN,
            "--kind",
            "default",
        ]
    );
}

#[test]
fn given_products_need_no_scheme_and_are_checked_for_isolation() {
    let s = Sample::new();
    let (_, _) = given_products(&s);
    let file = s.home.path().join("repo/.kr.toml");
    let config = std::fs::read_to_string(&file).unwrap();
    let ours = "scheme = \"KrSample\"\nconfiguration";
    assert!(config.contains(ours));
    let config = config.replace(ours, "configuration");
    let suite = config.find("[suites.unit]").unwrap();
    let rest = config[suite..].find("[scenarios.launch]").unwrap() + suite;
    let config = format!("{}{}", &config[..suite], &config[rest..]);
    let config = config.replace("suites = [\"unit\"]\n", "");
    std::fs::write(&file, &config).unwrap();
    let args = ["run", "--only", SETTINGS, "--xctestrun", GIVEN];
    let ran = s.kr(&with_given(named("fail")), &args);
    assert!(ran.out.contains("run: 0/1 PASS"), "{}{}", ran.out, ran.err);

    let ids = "bundle_ids = [\"dev.kr.sample.e2e\"]";
    assert!(config.contains(ids));
    std::fs::write(&file, config.replace(ids, "bundle_ids = [\"other.app\"]")).unwrap();
    let ran = s.kr(&with_given(named("fail")), &args);
    assert!(
        ran.out
            .starts_with("FAIL: run · isolation failed; nothing ran"),
        "{}",
        ran.out
    );

    let wrong = ["run", "--only", "Nope/A", "--xctestrun", GIVEN];
    let ran = s.kr(&with_given(named("fail")), &wrong);
    assert!(
        ran.out.contains("xctestrun does not have (it has "),
        "{}",
        ran.out
    );
}

#[test]
fn an_xctestrun_that_is_none_inside_is_a_bad_argument() {
    let s = Sample::new();
    let file = s.home.path().join("repo/broken.xctestrun");
    let empty = r#"<plist version="1.0"><dict/></plist>"#;
    for content in ["not a property list", empty] {
        std::fs::write(&file, content).unwrap();
        let args = ["run", "--only", LAUNCH, "--xctestrun", "broken.xctestrun"];
        let ran = s.kr(&[], &args);
        assert_eq!(ran.code, Some(2), "{}{}", ran.out, ran.err);
        assert!(ran.err.contains("is no .xctestrun file"), "{}", ran.err);
    }
}

#[test]
fn arguments_that_make_no_sense_together_are_refused() {
    let s = Sample::new();
    for (args, says) in [
        (vec!["--only", LAUNCH, "launch"], "cannot be used with"),
        (
            vec!["--only", LAUNCH, "--changed", "main"],
            "cannot be used with",
        ),
        (
            vec!["--only", LAUNCH, "--kind", "default", "--name", "x"],
            "cannot be used with",
        ),
        (
            vec!["--only", LAUNCH, "--kind", "default", "--device", "x"],
            "cannot be used with",
        ),
        (vec!["launch", "--task", "x"], "--task goes with --only"),
        (
            vec!["launch", "--xctestrun", "x.xctestrun"],
            "--xctestrun goes with --only",
        ),
        (
            vec!["--only", LAUNCH, "--xctestrun", "nope.xctestrun"],
            "nope.xctestrun is no .xctestrun file",
        ),
        (
            vec!["--only", LAUNCH, "--xctestrun", ".kr.toml"],
            ".kr.toml is no .xctestrun file",
        ),
        (
            vec!["--only", LAUNCH, "--xctestrun", GIVEN, "--remote", "mini"],
            "cannot be used with",
        ),
        (
            vec!["--only", LAUNCH, "--xctestrun", GIVEN, "--device", "x"],
            "cannot be used with",
        ),
        (
            vec!["launch", "--kind", "default"],
            "--kind goes with --only",
        ),
        (
            vec!["--changed", "main", "--name", "x"],
            "--name goes with --only",
        ),
        (
            vec!["--only", "KrSampleUITests//testA"],
            "write it as Target",
        ),
        (
            vec!["--only", LAUNCH, "--kind", "iPad"],
            "no simulator kind `iPad` in .kr.toml; known kinds: default",
        ),
        (
            vec!["--only", LAUNCH, "--name", "Other-Verify-1"],
            "no pool device with name `Other-Verify-1` in this project",
        ),
    ] {
        let all: Vec<&str> = std::iter::once("run").chain(args).collect();
        let ran = s.kr(&[], &all);
        assert_eq!(ran.code, Some(2), "{all:?}: {}{}", ran.out, ran.err);
        assert!(ran.err.contains(says), "{all:?}: {}", ran.err);
    }
    // Like `kr pool lease --name`, and before anything is built.
    for args in [
        vec!["run", "--only", LAUNCH, "--name", "KrSample-Verify-9"],
        vec!["pool", "lease", "--name", "KrSample-Verify-9", "--", "true"],
    ] {
        let ran = s.kr(&recordings("gate-default"), &args);
        assert_eq!(ran.code, Some(2), "{args:?}: {}{}", ran.out, ran.err);
        let says = "no pool device with name `KrSample-Verify-9` in this project";
        assert!(ran.err.contains(says), "{args:?}: {}", ran.err);
    }
    assert!(s.events().is_empty(), "nothing ran");
}

#[test]
fn a_device_that_is_planned_but_not_there_is_refused_before_building() {
    let s = Sample::new();
    let mut recs = recordings("gate-default");
    for r in recs
        .iter_mut()
        .filter(|r| r.args.contains(&"devices".to_owned()))
    {
        r.stdout = r#"{"devices":{}}"#.to_owned();
    }
    let ran = s.kr(
        &recs,
        &["run", "--only", LAUNCH, "--name", "KrSample-Verify-2"],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(
        ran.err.contains("KrSample-Verify-2 cannot be used"),
        "{}",
        ran.err
    );
    assert!(s.events().is_empty(), "nothing ran");
}

#[test]
fn a_scenario_named_like_a_class_keeps_its_own_history() {
    // The item of a free function is its target, here also the name of a scenario.
    let s = Sample::new();
    let file = s.home.path().join("repo/.kr.toml");
    let config = std::fs::read_to_string(&file).unwrap();
    let scenario = format!("\n[scenarios.KrSampleTests]\nonly = [\"{GREETING}\"]\n");
    std::fs::write(&file, config + &scenario).unwrap();
    s.kr(
        &named("odd"),
        &[
            "run",
            "--only",
            "KrSampleUITests/ChildUITests",
            "--only",
            "KrSampleTests/Outer/Inner",
            "--only",
            "KrSampleTests/FailParam/fails",
            "--only",
            "KrSampleTests/freeFunction",
        ],
    );
    assert!(s.ended().contains(&("KrSampleTests".to_owned(), true)));
    let plan = s.kr(
        &recordings("gate-default"),
        &["--json", "plan", "KrSampleTests"],
    );
    let plan = plan.json();
    assert_eq!(plan["items"][0]["name"], "KrSampleTests");
    assert_eq!(plan["items"][0]["estimate_ms"], json!(null), "{plan:#}");
}

/// `<repo>/build/kr/evidence/<run id>` of the only run.
fn evidence(s: &Sample) -> PathBuf {
    let dir = s.home.path().join("repo/build/kr/evidence");
    let mut runs: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(runs.len(), 1, "{runs:?}");
    runs.remove(0).canonicalize().unwrap()
}

fn read_json(file: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap()
}

/// The case of the test `id`.
fn case(result: &Value, id: &str) -> Value {
    let items = result["items"].as_array().unwrap().iter();
    let mut cases = items.flat_map(|i| i["cases"].as_array().unwrap());
    let case = cases.find(|c| c["id"] == id);
    case.unwrap_or_else(|| panic!("no {id}: {result:#}"))
        .clone()
}

const MANY: &str = "KrSampleUITests/ManyUITests";
const ATTACH: &str = "KrSampleUITests/AttachUITests";

#[test]
fn every_test_says_why_and_where_to_look() {
    let args = ["run", "--only", MANY, "--only", ATTACH];
    let s = Sample::new();
    let ran = s.kr(&named("many"), &args);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let dir = evidence(&s);
    let part = dir.join("KrSampleUITests.ManyUITests/part-1");
    let item = ran.item(MANY);
    assert!(
        item.contains("testC(): failed - testC() asked to fail"),
        "{item}"
    );
    assert!(!item.contains("testD(): "), "{item}");
    let more = format!(
        "  and 2 more that did not pass: see {}",
        dir.join("result.json").display()
    );
    assert!(item.contains(&more), "{item}");
    assert!(
        item.contains(&format!("  evidence: {}", part.display())),
        "{item}"
    );
    let last = ran.out.lines().last().unwrap();
    assert_eq!(last, format!("evidence: {}", dir.display()));

    let result = read_json(&dir.join("result.json"));
    assert_eq!(result["evidence"], dir.display().to_string());
    for letter in ["A", "B", "C", "D", "E"] {
        let case = case(&result, &format!("{MANY}/test{letter}()"));
        assert_eq!(case["outcome"], "failed");
        let why = format!("failed - test{letter}() asked to fail");
        assert_eq!(case["failure"], why);
        assert_eq!(case["part"], 1);
        assert_eq!(case["device"], "KrSample-Verify-1");
        assert_eq!(
            case["xcresult"],
            part.join("run.xcresult").display().to_string()
        );
        assert_eq!(
            case["log"],
            part.join("xcodebuild.log").display().to_string()
        );
    }
    assert!(part.join("xcodebuild.log").is_file());
    // The screenshot the test kept and the recording of its failure, each with its test.
    let case = case(&result, &format!("{ATTACH}/testKeepsAPicture()"));
    let files = case["attachments"].as_array().unwrap();
    assert_eq!(files.len(), 2, "{case:#}");
    assert!(files[0]["name"].as_str().unwrap().starts_with("root_"));
    let attached = dir.join("KrSampleUITests.AttachUITests/part-1/attachments");
    for file in files {
        let file = Path::new(file["file"].as_str().unwrap());
        assert_eq!(file.parent().unwrap(), attached);
    }
    // Events stay small: they are read again and again.
    for end in s.of("item_end") {
        assert_eq!(end["cases"][0]["attachments"], Value::Null);
        assert_eq!(end["cases"][0]["failure"], Value::Null);
    }

    // `--json` prints what it writes.
    let s = Sample::new();
    let ran = s.kr(&named("many"), &[&["--json"], &args[..]].concat());
    assert_eq!(ran.json(), read_json(&evidence(&s).join("result.json")));
}

#[test]
fn runs_of_the_same_class_keep_their_own_evidence() {
    let s = Sample::new();
    for _ in 0..2 {
        s.kr(&named("fail"), &["run", "--only", SETTINGS]);
    }
    let dir = s.home.path().join("repo/build/kr/evidence");
    let runs: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(runs.len(), 2);
    for run in runs {
        let part = run.join("KrSampleUITests.SettingsUITests/part-1");
        assert!(part.join("xcodebuild.log").is_file(), "{}", part.display());
    }
}

#[test]
fn a_test_without_a_result_is_in_the_index_too() {
    let without = |edit: fn(&mut Recording)| {
        let s = Sample::new();
        let recs = edited(
            named("crash"),
            |r| {
                r.args
                    .starts_with(&["xcresulttool".to_owned(), "get".to_owned()])
            },
            edit,
        );
        s.kr(&recs, &["--json", "run", "--only", CRASH]).json()
    };
    // Not in the bundle.
    let result = without(|r| {
        r.stdout = r.stdout.replace(
            r#""nodeType":"Test Case","result":"Failed""#,
            r#""nodeType":"Lost""#,
        );
    });
    let lost = case(&result, &format!("{CRASH}/testACrash()"));
    assert_eq!(lost["outcome"], "not_run");
    assert!(
        lost["failure"].as_str().unwrap().starts_with("ran 1 of 2"),
        "{lost}"
    );
    assert_eq!(
        case(&result, &format!("{CRASH}/testBAfterIt()"))["outcome"],
        "passed"
    );
    // A bundle nobody can read.
    let result = without(|r| r.status = Some(1));
    for test in ["testACrash()", "testBAfterIt()"] {
        let lost = case(&result, &format!("{CRASH}/{test}"));
        assert_eq!(lost["outcome"], "not_run");
        assert!(
            lost["failure"]
                .as_str()
                .unwrap()
                .starts_with("no test results"),
            "{lost}"
        );
    }
}

#[test]
fn attachments_that_cannot_be_exported_change_no_verdict() {
    let export = |r: &Recording| r.args.iter().any(|a| a == "export");
    for (edit, why) in [
        (
            (|r: &mut Recording| {
                r.status = Some(1);
                r.stderr = "Error: no space left\n".to_owned();
            }) as fn(&mut Recording),
            "its attachments were not exported: Error: no space left",
        ),
        (
            |r| r.writes.clear(),
            "its attachments were not exported: cannot read ",
        ),
    ] {
        let s = Sample::new();
        let ran = s.kr(&edited(named("pass"), export, edit), &PASS);
        assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
        assert!(ran.item(LAUNCH).contains(why), "{}", ran.out);
    }
}

#[test]
fn tests_the_plan_leaves_out_are_named_but_fail_nothing_else() {
    // Real: a test plan that skips one method and a whole class.
    let plan = "KrSampleUITests/PlanUITests";
    let alone = "KrSampleUITests/SkippedUITests/testAnywhere";
    let s = Sample::new();
    let ran = s.kr(
        &named("disabled"),
        &["run", "--only", plan, "--only", alone, "--only", SKIPPED],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    // The class passes without the method the plan leaves out.
    assert!(
        ran.item(plan)
            .starts_with(&format!("PASS: {plan} (2 tests")),
        "{}",
        ran.out
    );
    let off = [
        format!("{plan}/testFailsInFrench()"),
        format!("{SKIPPED}/testAnywhere()"),
        format!("{SKIPPED}/testOnlyOnIPad()"),
    ];
    let line = format!(
        "not run, disabled in the scheme or test plan: {}",
        off.join(", ")
    );
    assert!(ran.out.lines().any(|l| l == line), "{}", ran.out);
    // Named by itself, or a class of which nothing is left, it is no pass.
    for name in [alone, SKIPPED] {
        let item = ran.item(name);
        assert!(item.starts_with("FAIL: "), "{item}");
        assert!(
            item.contains(&format!("`{name}` is disabled in the scheme")),
            "{item}"
        );
    }
    assert_eq!(
        read_json(&evidence(&s).join("result.json"))["disabled"],
        json!(off)
    );
    assert_eq!(s.of("parts_planned")[0]["disabled"], json!(off));

    // Of the classes it was not asked for, a run says nothing.
    let ran = s.kr(&named("disabled"), &["run", "--only", plan, "--json"]);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
    assert_eq!(ran.json()["disabled"], json!(off[..1]));
}

#[test]
fn a_test_disabled_in_its_code_counts_as_skipped() {
    // Real: Swift Testing's `.disabled` is listed like any other test, then skipped.
    let s = Sample::new();
    let ran = s.kr(
        &named("skip"),
        &[
            "run",
            "--only",
            SKIPPED,
            "--only",
            "KrSampleUITests/LaunchUITests/testFlakyOnce",
            "--only",
            "KrSampleTests/DisabledTests/isOff",
        ],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item("KrSampleTests/DisabledTests");
    assert!(
        item.contains("isOff() was skipped: Test skipped: not now"),
        "{item}"
    );
}

#[test]
fn a_stopped_run_leaves_its_index() {
    let s = Sample::new();
    let slow = edited(named("pass"), runs, |r| r.duration_ms = Some(20_000));
    let ran = s.stopped(&slow, &PASS, |e| e["type"] == "item_start");
    assert_eq!(ran.code, Some(143), "{}{}", ran.out, ran.err);
    let dir = evidence(&s);
    let last = ran.out.lines().last().unwrap();
    assert_eq!(last, format!("evidence: {}", dir.display()));
    let result = read_json(&dir.join("result.json"));
    assert_eq!(result["concluded"], false);
    assert_eq!(
        result["aborted"]["not_started"].as_array().unwrap().len(),
        2
    );
}

#[test]
fn a_part_that_runs_out_of_time_says_how_many_tests_it_did_not_get_to() {
    // The bundle has the results so far: A failed, D and E did not run.
    let recs = edited(named("many"), runs, |r| r.timed_out = true);
    let recs = edited(
        recs,
        |r| r.args.starts_with(&["xcresulttool".into(), "get".into()]),
        |r| {
            for test in ["testD()", "testE()"] {
                r.stdout = r.stdout.replace(test, "gone");
            }
            let lost = r#""nodeType":"Lost","name":"gone""#;
            r.stdout = r
                .stdout
                .replace(r#""name":"gone","nodeType":"Test Case""#, lost);
        },
    );
    let s = Sample::new();
    let ran = s.kr(&recs, &["run", "--only", MANY, "--only", ATTACH]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let index = evidence(&s).join("result.json");
    let result = read_json(&index);
    let outcome =
        |letter: &str| case(&result, &format!("{MANY}/test{letter}()"))["outcome"].clone();
    assert_eq!(
        ["A", "D", "E"].map(outcome),
        ["failed", "not_run", "not_run"]
    );
    // What the part left says more than kr can.
    let late = case(&result, &format!("{MANY}/testD()"));
    assert_eq!(
        (&late["part"], &late["failure"]),
        (&json!(1), &json!("timed out"))
    );
    for file in ["log", "xcresult"] {
        let file = Path::new(late[file].as_str().unwrap());
        assert!(file.exists(), "{}", file.display());
    }
    let item = ran.item(MANY);
    assert!(item.contains("\n  timed out\n"), "{item}");
    let lost = format!(
        "\n  2 of its tests did not run or finish: see {}\n",
        index.display()
    );
    assert!(item.contains(&lost), "{item}");
    // All that has not passed is run again.
    let again = run_again(&ran);
    for letter in ["A", "B", "C", "D", "E"] {
        let test = format!("{MANY}/test{letter}()");
        assert!(again.contains(&test), "{test}: {again:?}");
    }
}

#[test]
fn a_crash_of_kr_while_a_class_runs_still_lists_its_tests() {
    let s = Sample::new();
    let recs = edited(named("many"), runs, |r| {
        r.panics = r.args.iter().any(|a| a.contains("ManyUITests"));
    });
    let ran = s.kr(&recs, &["run", "--only", MANY, "--only", ATTACH]);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item(MANY);
    assert!(item.contains("kr failed while it ran this item"), "{item}");
    assert!(
        item.contains("5 of its tests did not run or finish: see /"),
        "{item}"
    );
    let result = read_json(&evidence(&s).join("result.json"));
    for letter in ["A", "B", "C", "D", "E"] {
        let case = case(&result, &format!("{MANY}/test{letter}()"));
        assert_eq!(case["outcome"], "not_run");
        assert!(case["failure"].as_str().unwrap().starts_with("kr failed"));
        // No bundle came to be, so none is named.
        assert_eq!(case["xcresult"], Value::Null);
    }
}

#[test]
fn attachments_of_no_test_kr_knows_are_mentioned() {
    let recs = edited(
        named("many"),
        |r| r.args.iter().any(|a| a == "export"),
        |r| {
            for file in &mut r.writes {
                file.text = file
                    .text
                    .replace("AttachUITests/testKeepsAPicture", "Other/test");
            }
        },
    );
    let s = Sample::new();
    let ran = s.kr(&recs, &["run", "--only", ATTACH, "--only", MANY]);
    let item = ran.item(ATTACH);
    let dir = evidence(&s).join("KrSampleUITests.AttachUITests/part-1/attachments");
    let note = format!(
        "note: attachments of what kr knows no test of: KrSampleUITests/Other/test(); they are in {}",
        dir.display()
    );
    assert!(item.contains(&note), "{item}");
    assert!(!ran.item(MANY).contains("knows no test"), "{}", ran.out);
}

#[test]
fn an_index_that_cannot_be_written_is_not_pointed_to() {
    let s = Sample::new();
    let slow = edited(named("many"), runs, |r| r.duration_ms = Some(700));
    let args = ["run", "--only", MANY, "--only", ATTACH];
    let child = s.command(&slow, &args).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while s.of("item_start").is_empty() {
        assert!(Instant::now() < deadline, "no item started");
        std::thread::sleep(Duration::from_millis(20));
    }
    let index = evidence(&s).join("result.json");
    std::fs::create_dir_all(index.join("in the way")).unwrap();
    let ran = finish(child);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(ran.err.contains("warning: cannot write "), "{}", ran.err);
    assert!(!ran.out.contains("result.json"), "{}", ran.out);
    let last = ran.out.lines().last().unwrap();
    assert!(
        last.starts_with("run: 0/2 PASS") || last.starts_with("run: 1/2 PASS"),
        "{last}"
    );
    assert!(
        ran.item(MANY).contains("  and 2 more that did not pass\n"),
        "{}",
        ran.out
    );
}

#[test]
fn a_class_without_a_directory_points_to_no_log() {
    let s = Sample::new();
    let slow = edited(named("many"), runs, |r| r.duration_ms = Some(700));
    let args = ["run", "--only", MANY, "--only", ATTACH];
    let child = s.command(&slow, &args).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while s.of("item_start").is_empty() {
        assert!(Instant::now() < deadline, "no item started");
        std::thread::sleep(Duration::from_millis(20));
    }
    // A file is where the directory of the class that runs next should be.
    std::fs::write(evidence(&s).join("KrSampleUITests.AttachUITests"), "").unwrap();
    let ran = finish(child);
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item(ATTACH);
    assert!(item.starts_with("FAIL: "), "{item}");
    assert!(!item.contains("log: "), "{item}");
    let end = s.of("item_end").pop().unwrap();
    assert_eq!((&end["item"], &end["log"]), (&json!(ATTACH), &Value::Null));
    assert!(end["not_run"].is_string(), "{end:#}");
}
