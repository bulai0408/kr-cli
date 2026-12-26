//! The verdict for one scenario. Covers the four false passes seen in Krill
//! (pitfalls T5, R2): zero tests, a swallowed exit code, half a run, an ignored filter.

use kr_run::{Attempt, Final, judge};
use kr_xcode::{Enumeration, NotPassed, TestCase, TestOutcome};

fn enumeration(ids: &[&str]) -> Enumeration {
    Enumeration {
        enabled: ids.iter().map(|s| s.to_string()).collect(),
        ..Enumeration::default()
    }
}

fn case(id: &str, outcome: TestOutcome) -> TestCase {
    TestCase {
        id: id.into(),
        outcome,
        duration_s: 1.0,
        failure: (outcome == TestOutcome::Failed).then(|| format!("{id} broke")),
        not_passed: Vec::new(),
        filter: id.trim_end_matches("()").into(),
    }
}

const A: &str = "AppUITests/LoginUITests/testA()";
const B: &str = "AppUITests/LoginUITests/testB()";
const C: &str = "AppUITests/LoginUITests/testC()";

fn attempt(exit: i32, cases: Vec<TestCase>) -> Attempt {
    Attempt {
        exit: Some(exit),
        timed_out: false,
        results: Some(cases),
        bundle: None,
        products_changed: None,
    }
}

#[test]
fn all_enumerated_tests_passing_is_a_pass() {
    let v = judge(
        &enumeration(&[A, B]),
        &attempt(
            0,
            vec![case(A, TestOutcome::Passed), case(B, TestOutcome::Passed)],
        ),
        &[],
    );
    assert!(v.passed(), "{v:?}");
    assert_eq!(v.count(Final::Passed), 2);
}

#[test]
fn zero_selected_tests_is_a_failure_even_with_exit_zero() {
    let v = judge(&enumeration(&[]), &attempt(0, vec![]), &[]);
    assert!(!v.passed());
    assert_eq!(v.reasons, ["the filters select 0 tests"]);
}

#[test]
fn an_enumeration_error_is_the_reason_not_the_filters() {
    // Real, on an iPad whose profile did not include it (2026-10-15).
    let error = "KrSampleUITests-Runner encountered an error. (Underlying Error: Failed to install or launch the test runner. (Underlying Error: Failed to install embedded profile for dev.kr.KrSampleUITests.xctrunner : 0xe8008012 (This provisioning profile cannot be installed on this device.)))";
    // The failed enumeration still lists the test target.
    let e = Enumeration {
        enabled: vec!["KrSampleUITests".to_owned()],
        errors: vec![error.to_owned()],
        ..Enumeration::default()
    };
    let v = judge(&e, &attempt(0, vec![]), &[]);
    assert!(!v.passed());
    assert_eq!(
        v.reasons,
        [format!("xcodebuild could not list the tests: {error}")]
    );
}

#[test]
fn a_swallowed_exit_code_does_not_hide_failed_tests() {
    // xcodebuild reported success, the result bundle has a failure.
    let v = judge(
        &enumeration(&[A, B]),
        &attempt(
            0,
            vec![case(A, TestOutcome::Passed), case(B, TestOutcome::Failed)],
        ),
        &[None],
    );
    assert!(!v.passed());
    assert_eq!(v.count(Final::Failed), 1);
}

#[test]
fn a_failing_exit_code_without_failed_tests_is_a_failure() {
    let v = judge(
        &enumeration(&[A]),
        &attempt(65, vec![case(A, TestOutcome::Passed)]),
        &[],
    );
    assert!(!v.passed());
    assert_eq!(v.reasons, ["xcodebuild exited 65 although no test failed"]);
}

#[test]
fn running_only_part_of_the_selection_is_a_failure() {
    let v = judge(
        &enumeration(&[A, B, C]),
        &attempt(0, vec![case(A, TestOutcome::Passed)]),
        &[],
    );
    assert!(!v.passed());
    assert_eq!(
        v.reasons,
        [
            "ran 1 of 3 selected tests; not run: AppUITests/LoginUITests/testB(), AppUITests/LoginUITests/testC()"
        ]
    );
}

#[test]
fn running_tests_outside_the_filter_is_a_failure() {
    // A single-test filter was ignored and the whole class ran.
    let v = judge(
        &enumeration(&[A]),
        &attempt(
            0,
            vec![case(A, TestOutcome::Passed), case(B, TestOutcome::Passed)],
        ),
        &[],
    );
    assert!(!v.passed());
    assert_eq!(
        v.reasons,
        ["ran 1 test(s) the filters did not select: AppUITests/LoginUITests/testB()"]
    );
}

#[test]
fn a_failure_that_passes_on_its_rerun_is_flaky_and_the_scenario_passes() {
    let first = attempt(
        65,
        vec![case(A, TestOutcome::Passed), case(B, TestOutcome::Failed)],
    );
    let rerun = attempt(0, vec![case(B, TestOutcome::Passed)]);
    let v = judge(&enumeration(&[A, B]), &first, &[Some(rerun)]);
    assert!(v.passed(), "{v:?}");
    assert_eq!(v.count(Final::Flaky), 1);
    assert_eq!(
        v.tests.iter().find(|t| t.id == B).unwrap().outcome,
        Final::Flaky
    );
}

#[test]
fn a_failure_that_fails_again_is_a_failure_with_its_message() {
    let first = attempt(65, vec![case(A, TestOutcome::Failed)]);
    let rerun = attempt(65, vec![case(A, TestOutcome::Failed)]);
    let v = judge(&enumeration(&[A]), &first, &[Some(rerun)]);
    assert!(!v.passed());
    assert_eq!(v.summary(), [format!("{A}: {A} broke")]);
}

#[test]
fn skipped_tests_are_reported_but_do_not_fail() {
    let v = judge(
        &enumeration(&[A, B]),
        &attempt(
            0,
            vec![case(A, TestOutcome::Passed), case(B, TestOutcome::Skipped)],
        ),
        &[],
    );
    assert!(v.passed());
    assert_eq!(v.count(Final::Skipped), 1);
}

#[test]
fn a_pass_of_products_that_changed_meanwhile_is_a_failure_of_no_test() {
    let a = Attempt {
        products_changed: Some("App was written again".into()),
        ..attempt(0, vec![case(A, TestOutcome::Passed)])
    };
    let v = judge(&enumeration(&[A]), &a, &[]);
    assert!(!v.passed());
    assert_eq!(v.reasons, ["App was written again"]);
    assert_eq!((v.count(Final::Passed), v.count(Final::Failed)), (1, 0));
}

#[test]
fn a_timeout_is_a_failure() {
    let a = Attempt {
        exit: None,
        timed_out: true,
        results: None,
        bundle: None,
        products_changed: None,
    };
    let v = judge(&enumeration(&[A]), &a, &[]);
    assert!(!v.passed());
    assert_eq!(v.reasons[0], "timed out");
}

#[test]
fn a_missing_result_bundle_is_a_failure() {
    let a = Attempt {
        exit: Some(0),
        timed_out: false,
        results: None,
        bundle: None,
        products_changed: None,
    };
    let v = judge(&enumeration(&[A]), &a, &[]);
    assert_eq!(
        v.reasons,
        ["no test results (the result bundle is missing or unreadable)"]
    );
}

#[test]
fn a_missing_result_bundle_is_named_when_known() {
    let a = Attempt {
        exit: Some(0),
        timed_out: false,
        results: None,
        bundle: Some("/repo/build/kr/results/login/run.xcresult".into()),
        products_changed: None,
    };
    let v = judge(&enumeration(&[A]), &a, &[]);
    assert_eq!(
        v.reasons,
        ["no test results: /repo/build/kr/results/login/run.xcresult is missing or unreadable"]
    );
}

fn not_passed(run: &[&str], result: &str, why: &str) -> NotPassed {
    NotPassed {
        run: run.iter().map(|r| (*r).to_owned()).collect(),
        result: Some(result.to_owned()),
        why: Some(why.to_owned()),
    }
}

#[test]
fn a_named_test_passes_only_if_every_run_of_it_did() {
    let french = &["French"][..];
    for (outcome, runs, is, says) in [
        (
            TestOutcome::Skipped,
            vec![not_passed(&[], "Skipped", "no iPad")],
            Final::Skipped,
            "was skipped: no iPad",
        ),
        (
            TestOutcome::Passed,
            vec![not_passed(french, "Skipped", "later")],
            Final::Skipped,
            "was skipped in French: later",
        ),
        (
            TestOutcome::Passed,
            vec![not_passed(&["First Run"], "Failed", "once")],
            Final::Failed,
            ": failed in First Run: once",
        ),
        (
            TestOutcome::Other,
            vec![not_passed(&[], "Expected Failure", "a bug")],
            Final::Failed,
            ": failed as expected, which is no pass: a bug",
        ),
        (
            TestOutcome::Passed,
            vec![
                not_passed(&["English"], "Skipped", "x"),
                not_passed(french, "unknown", "y"),
            ],
            Final::Failed,
            ": skipped in English: x; ended as `unknown` in French: y",
        ),
    ] {
        let mut odd = case(B, outcome);
        odd.not_passed = runs;
        let first = attempt(0, vec![case(A, TestOutcome::Passed), odd]);
        let scenario = judge(&enumeration(&[A, B]), &first, &[]);
        assert!(
            scenario.passed(),
            "a scenario goes by the test's own result"
        );
        let named = scenario.with_every_test_required(&first);
        assert!(!named.passed(), "{says}");
        assert_eq!(named.tests[1].outcome, is, "{says}");
        assert_eq!(named.tests[0].outcome, Final::Passed);
        let summary = named.summary();
        assert_eq!(summary.len(), 1, "{summary:?}");
        assert!(
            summary[0].starts_with(B) && summary[0].ends_with(says),
            "{summary:?}"
        );
    }
}

#[test]
fn a_named_test_that_simply_failed_keeps_its_message() {
    let mut failed = case(A, TestOutcome::Failed);
    failed.not_passed = vec![not_passed(&[], "Failed", &format!("{A} broke"))];
    let first = attempt(65, vec![failed]);
    let v = judge(&enumeration(&[A]), &first, &[]).with_every_test_required(&first);
    assert_eq!(v.summary(), [format!("{A}: {A} broke")]);
}

/// A run in which every selected test passed, as far as its results say.
fn all_passed(exit: Option<i32>, timed_out: bool) -> Attempt {
    Attempt {
        exit,
        timed_out,
        ..attempt(0, vec![case(A, TestOutcome::Passed)])
    }
}

#[test]
fn a_run_that_did_not_exit_properly_is_no_pass_whatever_its_results_say() {
    for (exit, timed_out, why) in [
        (None, false, "xcodebuild did not exit"),
        (Some(137), false, "signal 9 ended xcodebuild"),
        (
            Some(1),
            false,
            "xcodebuild exited 1 although no test failed",
        ),
        // Once is enough.
        (None, true, "timed out"),
        (Some(143), true, "timed out"),
        (Some(0), true, "timed out"),
    ] {
        let v = judge(&enumeration(&[A]), &all_passed(exit, timed_out), &[]);
        assert!(!v.passed(), "{exit:?}");
        assert_eq!(v.reasons, [why], "{exit:?}");
    }
    // A signal is told although a test failed too: the rest may not have run.
    let killed = attempt(137, vec![case(A, TestOutcome::Failed)]);
    let v = judge(&enumeration(&[A]), &killed, &[None]);
    assert_eq!(v.reasons, ["signal 9 ended xcodebuild"]);
}

#[test]
fn a_rerun_counts_as_a_pass_only_if_it_exited_properly() {
    let first = attempt(65, vec![case(A, TestOutcome::Failed)]);
    let changed = Attempt {
        products_changed: Some("App was written again".into()),
        ..all_passed(Some(0), false)
    };
    for (rerun, why) in [
        (all_passed(None, false), "xcodebuild did not exit"),
        (all_passed(Some(137), false), "signal 9 ended xcodebuild"),
        (
            all_passed(Some(65), false),
            "xcodebuild exited 65 although no test failed",
        ),
        (all_passed(Some(0), true), "timed out"),
        (changed, "App was written again"),
    ] {
        let v = judge(&enumeration(&[A]), &first, &[Some(rerun)]);
        assert!(!v.passed(), "{why}");
        assert_eq!((v.count(Final::Flaky), v.count(Final::Failed)), (0, 1));
        let reason = format!("{A} passed when run again, but {why}");
        assert_eq!(v.reasons, [reason]);
    }
}
