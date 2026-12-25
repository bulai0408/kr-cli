use std::path::{Path, PathBuf};

use kr_xcode::{
    Enumeration, TestOutcome, only_testing_id, parse_attachments, parse_test_results, selects,
};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

fn read(rel: &str) -> String {
    std::fs::read_to_string(fixture(rel)).unwrap()
}

#[test]
fn enumeration_lists_enabled_tests_in_full_form() {
    let e = Enumeration::parse(&read("xcresult/sample-enumeration.json")).unwrap();
    assert_eq!(
        e.enabled,
        [
            "KrSampleTests/GreetingTests/greetsByName()",
            "KrSampleTests/GreetingTests/greetsEmptyName()",
            "KrSampleUITests/LaunchUITests/testFlakyOnce()",
            "KrSampleUITests/LaunchUITests/testShowsGreeting()",
        ]
    );
    assert!(e.errors.is_empty());
}

#[test]
fn enumeration_tells_which_filters_hit_nothing() {
    let e = Enumeration::parse(&read("xcresult/sample-enumeration.json")).unwrap();
    assert!(e.hits("KrSampleUITests/LaunchUITests"));
    assert!(e.hits("KrSampleTests"));
    assert!(e.hits("KrSampleUITests/LaunchUITests/testShowsGreeting"));
    assert!(e.hits("KrSampleTests/GreetingTests/greetsByName()"));
    assert!(
        !e.hits("KrSampleUITests/SettingsUITests"),
        "disabled by the filters, not enabled"
    );
    assert!(
        !e.hits("KrSampleUITests/Launch"),
        "no prefix matches inside a name"
    );
}

#[test]
fn test_results_give_every_case_with_target_and_outcome() {
    let results = parse_test_results(&read("xcresult/sample-r1-tests.json")).unwrap();
    let got: Vec<(&str, TestOutcome)> =
        results.iter().map(|t| (t.id.as_str(), t.outcome)).collect();
    assert_eq!(
        got,
        [
            (
                "KrSampleTests/GreetingTests/greetsByName()",
                TestOutcome::Passed
            ),
            (
                "KrSampleTests/GreetingTests/greetsEmptyName()",
                TestOutcome::Passed
            ),
            (
                "KrSampleUITests/LaunchUITests/testFlakyOnce()",
                TestOutcome::Failed
            ),
            (
                "KrSampleUITests/LaunchUITests/testShowsGreeting()",
                TestOutcome::Passed
            ),
        ]
    );
    let flaky = &results[2];
    assert_eq!(
        flaky.failure.as_deref(),
        Some("failed - first run fails on purpose")
    );
    assert!(flaky.duration_s > 1.0);
}

#[test]
fn a_rerun_result_has_just_the_rerun_test() {
    let results = parse_test_results(&read("xcresult/sample-r2-tests.json")).unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].outcome, TestOutcome::Passed);
}

#[test]
fn rerun_filters_follow_the_test_framework_of_each_case() {
    // Real output: the URL of an XCTest case has no "()", a Swift Testing one has.
    let results = parse_test_results(&read("xcresult/sample-r1-tests.json")).unwrap();
    let filter = |id: &str| {
        results
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.filter.clone())
            .unwrap()
    };
    assert_eq!(
        filter("KrSampleUITests/LaunchUITests/testFlakyOnce()"),
        "KrSampleUITests/LaunchUITests/testFlakyOnce"
    );
    assert_eq!(
        filter("KrSampleTests/GreetingTests/greetsByName()"),
        "KrSampleTests/GreetingTests/greetsByName()"
    );
}

#[test]
fn a_swift_testing_function_named_test_keeps_its_parentheses() {
    // Krill #125: `testLocalBackend…()` is a Swift Testing function; without "()" its
    // rerun selected 0 tests.
    let json = read("xcresult/sample-r1-tests.json").replace("greetsByName", "testGreetsByName");
    let results = parse_test_results(&json).unwrap();
    let case = results
        .iter()
        .find(|c| c.id == "KrSampleTests/GreetingTests/testGreetsByName()")
        .unwrap();
    assert_eq!(
        case.filter,
        "KrSampleTests/GreetingTests/testGreetsByName()"
    );
}

#[test]
fn a_parameterized_swift_testing_function_keeps_its_argument_labels() {
    let json = read("xcresult/sample-r1-tests.json").replace("greetsByName()", "greets(name:)");
    let results = parse_test_results(&json).unwrap();
    assert!(
        results
            .iter()
            .any(|c| c.filter == "KrSampleTests/GreetingTests/greets(name:)")
    );
}

#[test]
fn without_a_url_rerun_filters_fall_back_to_the_method_name() {
    assert_eq!(
        only_testing_id("KrSampleUITests/LaunchUITests/testFlakyOnce()", None),
        "KrSampleUITests/LaunchUITests/testFlakyOnce"
    );
    assert_eq!(
        only_testing_id("KrSampleTests/GreetingTests/greetsByName()", None),
        "KrSampleTests/GreetingTests/greetsByName()"
    );
}

/// Each test of a recorded result bundle that did not simply pass, with why.
fn not_passed(name: &str) -> Vec<String> {
    let results = parse_test_results(&read(&format!("xcresult/named-{name}-tests.json"))).unwrap();
    results
        .iter()
        .flat_map(|t| {
            let test = t.id.rsplit('/').next().unwrap().to_owned();
            t.not_passed.iter().map(move |run| format!("{test} {run}"))
        })
        .collect()
}

#[test]
fn a_result_below_the_test_that_is_no_pass_shows() {
    // Real bundles of the sample project (Xcode 27.3). xcresulttool calls testSkipsInFrench
    // and testFailsTheFirstTime "Passed".
    assert_eq!(
        not_passed("languages"),
        [
            "testFailsInFrench() failed in French: failed - mauvais",
            "testSkipsInFrench() skipped in French: Test skipped - not translated yet",
        ]
    );
    assert_eq!(
        not_passed("retry"),
        ["testFailsTheFirstTime() failed in First Run: failed - first run"]
    );
    assert_eq!(
        not_passed("odd"),
        [
            "fails(n:) failed in 2: Expectation failed: n != 2 || !failAlways",
            "hasAKnownIssue() failed as expected, which is no pass: a known bug",
            "testFailsWhenAsked() failed: failed - asked to fail",
            "testFailsAsExpected() failed as expected, which is no pass: a known bug",
        ]
    );
}

#[test]
fn only_passed_is_a_pass_whatever_else_a_result_may_say() {
    let of = |test: &str| {
        let json = format!(
            r#"{{"testNodes":[{{"name":"T","nodeType":"UI test bundle","children":[{test}]}}]}}"#
        );
        let results = parse_test_results(&json).unwrap();
        let all: Vec<String> = results[0]
            .not_passed
            .iter()
            .map(|n| n.to_string())
            .collect();
        all
    };
    let case = |result: &str, children: &str| {
        of(&format!(
            r#"{{"name":"a()","nodeType":"Test Case"{result},"children":[{children}]}}"#
        ))
    };
    let passed = r#","result":"Passed""#;
    assert!(case(passed, "").is_empty());
    assert_eq!(case(r#","result":"unknown""#, ""), ["ended as `unknown`"]);
    assert_eq!(case(r#","result":"Dazed""#, ""), ["ended as `Dazed`"]);
    assert_eq!(case("", ""), ["has no result"]);
    // A run without a result, and a node kr does not know with one.
    let run = r#"{"name":"French","nodeType":"Test Plan Configuration"}"#;
    assert_eq!(case(passed, run), ["has no result in French"]);
    let new = r#"{"name":"Moon","nodeType":"Gravity","result":"Skipped"}"#;
    assert_eq!(case(passed, new), ["skipped in Moon"]);
    // Two levels, and an attachment, which has no result to have.
    let deep = r#"{"name":"French","nodeType":"Test Plan Configuration","result":"Passed","children":[
        {"name":"First Run","nodeType":"Repetition","result":"Failed"},
        {"name":"Retry 1","nodeType":"Repetition","result":"Passed"}]},
        {"name":"shot.png","nodeType":"Attachment"}"#;
    assert_eq!(case(passed, deep), ["failed in French, First Run"]);
}

#[test]
fn a_name_selects_a_test_with_or_without_its_parentheses() {
    for (filter, id) in [
        ("T", "T/A/test()"),
        ("T/A", "T/A/test()"),
        ("T/A/test", "T/A/test()"),
        ("T/A/test()", "T/A/test()"),
        ("T/Outer", "T/Outer/Inner/works()"),
        ("T/Outer/Inner/works", "T/Outer/Inner/works()"),
        ("T/P/fails", "T/P/fails(n:)"),
        ("T/P/fails(n:)", "T/P/fails(n:)"),
        ("T/free", "T/free()"),
    ] {
        assert!(selects(filter, id), "{filter} {id}");
    }
    for (filter, id) in [
        ("T/A", "T/AB/test()"),
        ("T/A/tes", "T/A/test()"),
        ("T/P/fails()", "T/P/fails(n:)"),
        ("T/P/fails(m:)", "T/P/fails(n:)"),
        ("Inner", "T/Outer/Inner/works()"),
    ] {
        assert!(!selects(filter, id), "{filter} {id}");
    }
}

#[test]
fn attachments_belong_to_their_test() {
    let all = parse_attachments(&read("xcresult/named-attachments-manifest.json")).unwrap();
    let tests: Vec<&str> = all.keys().map(String::as_str).collect();
    assert_eq!(
        tests,
        [
            "KrSampleUITests/AttachUITests/testKeepsAPicture()",
            "KrSampleUITests/ManyUITests/testA()",
        ]
    );
    let files = &all["KrSampleUITests/AttachUITests/testKeepsAPicture()"];
    assert_eq!(files.len(), 2);
    assert!(files[0].name.starts_with("root_") && files[0].name.ends_with(".png"));
    assert!(files[1].file.extension().is_some_and(|x| x == "mp4"));
}

#[test]
fn attachments_belong_to_their_test_whatever_its_target_is_called() {
    let manifest = |target: &str| {
        read("xcresult/named-attachments-manifest.json").replace(
            "/KrSampleUITests/AttachUITests",
            &format!("/{target}/AttachUITests"),
        )
    };
    for (escaped, target) in [
        ("Odd%20UI%20Tests", "Odd UI Tests"),
        ("%E7%95%8C%E9%9D%A2%E6%B5%8B%E8%AF%95", "界面测试"),
        ("100%", "100%"),
        ("A%2FB", "A/B"),
    ] {
        let all = parse_attachments(&manifest(escaped)).unwrap();
        let test = format!("{target}/AttachUITests/testKeepsAPicture()");
        assert!(all.contains_key(&test), "{test}: {:?}", all.keys());
    }
}
