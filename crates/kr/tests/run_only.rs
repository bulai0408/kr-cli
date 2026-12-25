//! `kr run --only` (ADR 0035): tests named on the command line. The recordings under
//! `tests/fixtures/run/named` are a real run of the sample project (Xcode 27.3, iOS 18.6),
//! with the simulator's UDID and the `.xctestrun` name of the other fixtures.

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
        .filter(|r| !is_test(r) && !r.args.iter().any(|a| a.contains("KrSampleUITests.xctest")))
        .collect();
    recs.push(read_recording(&root().join("tests/fixtures/run/named/symbols.json")).unwrap());
    recs.extend(recordings(&format!("named/{case}")));
    recs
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
    "KrSampleTests",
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
    assert_eq!(planned[0]["listed"], 5);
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
        &named("skip"),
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
}

#[test]
fn a_misspelt_name_is_reported_before_queueing_for_a_simulator() {
    let s = Sample::new();
    let ran = s.kr(
        &named("pass"),
        &[
            "run",
            "--only",
            LAUNCH,
            "--only",
            "KrSampleUITests/LaunchUITests/testNope",
            "--only",
            "Nope/A",
        ],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    assert!(
        ran.out
            .starts_with("FAIL: run · filters failed; nothing ran"),
        "{}",
        ran.out
    );
    assert!(
        ran.out
            .contains("`KrSampleUITests/LaunchUITests/testNope` matches no test (from --only)"),
        "{}",
        ran.out
    );
    assert!(
        ran.out.contains("`Nope/A` names test target `Nope`"),
        "{}",
        ran.out
    );
    assert!(s.of("queue_start").iter().all(|f| f["resource"] != "sim"));
}

#[test]
fn a_name_the_device_does_not_list_fails_and_the_others_run() {
    // Real: a Swift Testing function named without its parentheses.
    let s = Sample::new();
    let missing = "KrSampleTests/GreetingTests/greetsByName";
    let ran = s.kr(
        &named("swift"),
        &[
            "run",
            "--only",
            missing,
            "--only",
            "KrSampleTests/GreetingTests/greetsEmptyName()",
        ],
    );
    assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
    let item = ran.item(missing);
    assert!(item.starts_with("FAIL: "), "{item}");
    assert!(item.contains("selects no test on the device"), "{item}");
    assert!(
        item.contains("(`KrSampleTests/GreetingTests/greetsByName()`)"),
        "{item}"
    );
    assert!(ran.item(GREETING).starts_with("PASS: "));
    assert_eq!(s.of("parts_planned")[0]["missing"], json!([missing]));
    assert!(s.ended().contains(&(missing.to_owned(), false)));
}

#[test]
fn a_device_that_cannot_list_the_tests_fails_every_name() {
    let broken = |stdout: &'static str| {
        let mut recs = edited(named("skip"), lists, |r| r.stdout = stdout.to_owned());
        recs.retain(|r| !runs(r));
        recs
    };
    for (stdout, why) in [
        (
            r#"{"errors":["the runner was not installed"],"values":[]}"#,
            "xcodebuild could not list the tests: the runner was not installed",
        ),
        ("garbage", "xcodebuild listed no tests at all (log: "),
    ] {
        let s = Sample::new();
        let flaky = "KrSampleUITests/LaunchUITests/testFlakyOnce";
        let ran = s.kr(
            &broken(stdout),
            &["run", "--only", SKIPPED, "--only", flaky],
        );
        assert_eq!(ran.code, Some(1), "{}{}", ran.out, ran.err);
        for name in [SKIPPED, flaky] {
            assert!(ran.item(name).contains(why), "{}", ran.out);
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
    let names = json!([
        LAUNCH,
        format!("{SETTINGS}/testFailsOnRequest"),
        "KrSampleTests"
    ]);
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
    let lines = [
        end("KrSample-Verify-2", "passed", 80.0), // the other device of the kind
        end("KrSample-Verify-1", "failed", 600.0),
        end("KrSample-Verify-iPad-1", "passed", 300.0),
        end("somebody's iPhone", "passed", 300.0),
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
            "its devices: KrSample-Verify-1, KrSample-Verify-2",
        ),
    ] {
        let all: Vec<&str> = std::iter::once("run").chain(args).collect();
        let ran = s.kr(&[], &all);
        assert_eq!(ran.code, Some(2), "{all:?}: {}{}", ran.out, ran.err);
        assert!(ran.err.contains(says), "{all:?}: {}", ran.err);
    }
    assert!(s.events().is_empty(), "nothing ran");
}
