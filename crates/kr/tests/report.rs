//! `kr report`: the batch report from events and the invocation log (ADR 0016). The main
//! fixture is the real event log of Krill batches 7 and 8 (tests/fixtures/report).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use serde_json::{Value, json};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Batch 7: Krill #153, its pre-merge check and the stopped post-merge run.
const BATCH_7: [&str; 4] = [
    "--since",
    "2026-10-14T09:40:00Z",
    "--until",
    "2026-10-14T10:55:00Z",
];
/// Batch 8: Krill #125 and #133 up to their merged pre-merge check.
const BATCH_8: [&str; 4] = [
    "--since",
    "2026-10-14T10:55:00Z",
    "--until",
    "2026-10-14T16:20:00Z",
];

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    /// A home whose state directory has the real events of Krill batches 7 and 8.
    fn krill() -> Self {
        let home = Self::empty();
        let events = home.state().join("events");
        std::fs::create_dir_all(&events).unwrap();
        std::fs::copy(
            root().join("tests/fixtures/report/krill-batch7-8/events/2026-10-14.ndjson"),
            events.join("2026-10-14.ndjson"),
        )
        .unwrap();
        home
    }

    fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("repo/.git")).unwrap();
        Self { dir }
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join(".local/state/kr")
    }

    /// Adds lines to a log (`events` or `invocations`) in the day file of their date.
    fn add(&self, log: &str, day: &str, lines: &[Value]) {
        let path = self.state().join(format!("{log}/{day}.ndjson"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut text = std::fs::read_to_string(&path).unwrap_or_default();
        for l in lines {
            text.push_str(&l.to_string());
            text.push('\n');
        }
        std::fs::write(path, text).unwrap();
    }

    fn kr(&self, args: &[&str]) -> (Option<i32>, String) {
        let out = Command::cargo_bin("kr")
            .unwrap()
            .env_clear()
            .env("HOME", self.dir.path())
            .env("NO_COLOR", "1")
            .env("KR_REQUESTER", "test-agent")
            .current_dir(self.dir.path().join("repo"))
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr)
                .lines()
                .filter(|l| l.starts_with("error"))
                .collect::<Vec<_>>()
                .join("\n");
        (out.status.code(), text)
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["report", "--json"];
        all.extend_from_slice(args);
        let (code, out) = self.kr(&all);
        assert_eq!(code, Some(0), "{out}");
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    fn invocations(&self) -> Vec<Value> {
        let dir = self.state().join("invocations");
        let mut all = Vec::new();
        for entry in std::fs::read_dir(dir).into_iter().flatten() {
            let text = std::fs::read_to_string(entry.unwrap().path()).unwrap();
            all.extend(
                text.lines()
                    .map(|l| serde_json::from_str::<Value>(l).unwrap()),
            );
        }
        all
    }
}

fn event(ts: &str, run: &str, kind: &str, fields: Value) -> Value {
    json!({ "ts": ts, "run_id": run, "project": "Krill", "type": kind, "fields": fields })
}

fn find<'a>(list: &'a Value, key: &str, value: &str) -> &'a Value {
    list.as_array()
        .unwrap()
        .iter()
        .find(|v| v[key] == value)
        .unwrap_or_else(|| panic!("no {key} = {value} in {list:#}"))
}

#[test]
fn the_batch_7_report_starts_with_the_conclusion() {
    let home = Home::krill();
    let mut args = vec!["report", "--project", "Krill"];
    args.extend(BATCH_7);
    let (code, out) = home.kr(&args);
    assert_eq!(code, Some(0), "{out}");
    insta::assert_snapshot!(out);
}

#[test]
fn the_batch_8_report_counts_time_rework_and_flaky_tests() {
    let home = Home::krill();
    let mut args = vec!["--project", "Krill"];
    args.extend(BATCH_8);
    let v = home.json(&args);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["decisions"], json!([]));

    // Cross-checked with an independent script over the same events (see the commit).
    let time = &v["time"];
    assert_eq!(time["runs"], 88);
    assert_eq!(find(&time["by_command"], "command", "check")["runs"], 47);
    assert_eq!(find(&time["by_command"], "command", "run")["runs"], 38);
    assert_eq!(find(&time["by_command"], "command", "lock")["runs"], 3);
    let secs = |key: &str| (time[key].as_u64().unwrap() as f64 / 1000.0).round() as i64;
    assert!((secs("wall_ms") - 14701).abs() <= 1, "{time:#}");
    assert!((secs("queued_ms") - 5275).abs() <= 1, "{time:#}");

    assert_eq!(v["rework"]["rounds"], 22);
    let preload_unit = find(&v["rework"]["items"], "item", "preload-unit");
    assert_eq!(preload_unit["runs"], 22);
    assert_eq!(preload_unit["rounds"], 11);
    assert_eq!(preload_unit["last"], "pass");

    let flaky = v["flaky"].as_array().unwrap();
    assert_eq!(flaky.len(), 4, "{flaky:#?}");
    let whole = find(&v["flaky"], "test", "preload-ipad (whole item)");
    assert_eq!(whole["flaky"], 1);
    assert_eq!(whole["item_runs"], 4);

    // Batch 8 has no invocation log: the commands come from the events.
    assert_eq!(v["usage"]["source"], "events");
    assert_eq!(v["accuracy"], json!([]));
}

#[test]
fn detours_list_the_runs_that_went_around() {
    let home = Home::krill();
    let mut args = vec!["--project", "Krill"];
    args.extend(BATCH_7);
    let v = home.json(&args);
    let detours = &v["usage"]["detours"];
    // The post-merge run that died without results (kr-cli #25) and the one the owner
    // stopped with SIGTERM before run_aborted existed.
    let no_result = find(detours, "kind", "no_result");
    assert_eq!(no_result["count"], 2, "{no_result:#}");
    assert_eq!(
        no_result["examples"][0]["run_id"],
        "01a139fb-9e0a-75b5-8176-1466d6a20cc9"
    );
}

#[test]
fn decisions_are_scored_per_kind_and_choice() {
    let home = Home::empty();
    let run = "01a14000-0000-7000-8000-000000000001";
    let later = "01a14000-0000-7000-8000-000000000002";
    let decision = |id: &str, test: &str, choice: &str| {
        event(
            "2026-10-15T10:05:00Z",
            run,
            "decision",
            json!({ "id": id, "kind": "failure_kind", "item": "modules", "test": test,
                    "choice": choice, "reason": "…", "via": "kr decide" }),
        )
    };
    let reconciled = |id: &str, test: &str, choice: &str, outcome: &str, supported: bool| {
        event(
            "2026-10-15T11:00:00Z",
            later,
            "reconciliation",
            json!({ "id": id, "decided_run": run, "kind": "failure_kind", "item": "modules",
                    "test": test, "choice": choice,
                    "later": { "run_id": later, "outcome": outcome },
                    "input_hash": "abc", "supported": supported }),
        )
    };
    home.add(
        "events",
        "2026-10-15",
        &[
            event(
                "2026-10-15T10:00:00Z",
                run,
                "item_start",
                json!({ "item": "modules", "kind": "scenario", "device": "Krill-Verify-1" }),
            ),
            event(
                "2026-10-15T10:01:00Z",
                run,
                "item_end",
                json!({ "item": "modules", "kind": "scenario", "passed": false,
                        "duration_ms": 60000, "tests": { "failed": 4, "passed": 1 }, "flaky": [] }),
            ),
            event(
                "2026-10-15T10:01:00Z",
                run,
                "decision_point",
                json!({ "id": format!("{run}-4"), "kind": "failure_kind", "affects": "conclusion",
                        "item": "modules", "test": "T/d()" }),
            ),
            event(
                "2026-10-15T10:01:00Z",
                run,
                "run_end",
                json!({ "label": "run", "ok": false, "passed": 0, "total": 1,
                        "duration_ms": 60000, "decisions_pending": 4 }),
            ),
            decision(&format!("{run}-1"), "T/a()", "product"),
            decision(&format!("{run}-2"), "T/b()", "flaky"),
            decision(&format!("{run}-3"), "T/c()", "environment"),
            event(
                "2026-10-15T10:10:00Z",
                later,
                "item_start",
                json!({ "item": "modules", "kind": "scenario", "device": "Krill-Verify-1" }),
            ),
            event(
                "2026-10-15T10:59:00Z",
                later,
                "item_end",
                json!({ "item": "modules", "kind": "scenario", "passed": false,
                        "duration_ms": 60000, "tests": { "failed": 2, "passed": 3 }, "flaky": [] }),
            ),
            event(
                "2026-10-15T10:59:00Z",
                later,
                "run_end",
                json!({ "label": "run", "ok": false, "passed": 0, "total": 1, "duration_ms": 60000 }),
            ),
            reconciled(&format!("{run}-1"), "T/a()", "product", "failed", true),
            reconciled(&format!("{run}-2"), "T/b()", "flaky", "failed", false),
        ],
    );
    let range = [
        "--project",
        "Krill",
        "--since",
        "2026-10-15T09:00:00Z",
        "--until",
        "2026-10-15T12:00:00Z",
    ];
    let v = home.json(&range);
    let kind = find(&v["accuracy"], "kind", "failure_kind");
    assert_eq!(kind["decided"], 3);
    assert_eq!(kind["reconciled"], 2);
    assert_eq!(kind["supported"], 1);
    assert_eq!(kind["rate"], 0.5);
    assert_eq!(kind["pending"], 1);
    assert_eq!(find(&kind["choices"], "choice", "flaky")["supported"], 0);
    assert_eq!(find(&kind["choices"], "choice", "product")["rate"], 1.0);

    let wrong = v["usage"]["wrong_decisions"].as_array().unwrap();
    assert_eq!(wrong.len(), 1);
    assert_eq!(wrong[0]["id"], format!("{run}-2"));
    assert_eq!(wrong[0]["later_outcome"], "failed");
    assert_eq!(
        find(&v["usage"]["detours"], "kind", "undecided")["count"],
        1
    );

    let mut args = vec!["report"];
    args.extend(range);
    let (code, out) = home.kr(&args);
    assert_eq!(code, Some(0), "{out}");
    insta::assert_snapshot!(out);
}

#[test]
fn every_invocation_is_logged_and_bad_arguments_are_counted() {
    let home = Home::empty();
    let (code, _) = home.kr(&["run", "--no-such-flag"]);
    assert_eq!(code, Some(2));
    let (code, _) = home.kr(&["skill"]);
    assert_eq!(code, Some(0));
    let (code, _) = home.kr(&["--help"]);
    assert_eq!(code, Some(0));

    let logged = home.invocations();
    assert_eq!(logged.len(), 2, "help is not logged: {logged:#?}");
    let bad = &logged[0];
    assert_eq!(bad["type"], "invocation");
    assert_eq!(bad["fields"]["command"], "run");
    assert_eq!(bad["fields"]["args"], json!(["run", "--no-such-flag"]));
    assert_eq!(bad["fields"]["exit_code"], 2);
    assert!(
        bad["fields"]["error"]
            .as_str()
            .unwrap()
            .contains("--no-such-flag"),
        "{bad:#}"
    );
    assert_eq!(bad["fields"]["requester"]["agent"], "test-agent");
    assert_eq!(logged[1]["fields"]["exit_code"], 0);

    let v = home.json(&["--since", "1h"]);
    let usage = &v["usage"];
    assert_eq!(usage["source"], "invocations");
    let run = find(&usage["commands"], "command", "run");
    assert_eq!(run["calls"], 1);
    assert_eq!(run["bad_arguments"], 1);
    assert_eq!(find(&usage["commands"], "command", "skill")["calls"], 1);
    assert_eq!(usage["bad_arguments"].as_array().unwrap().len(), 1);
    assert_eq!(find(&usage["detours"], "kind", "bad_arguments")["count"], 1);
}

#[test]
fn a_worktree_filter_keeps_its_runs_and_says_how_many_had_no_requester() {
    let home = Home::krill();
    let run = "01a14000-0000-7000-8000-0000000000aa";
    let other = "01a14000-0000-7000-8000-0000000000bb";
    let start = |id: &str, worktree: &str| {
        event(
            "2026-10-14T12:00:00Z",
            id,
            "run_start",
            json!({ "label": "run", "targets": ["smoke"],
                    "requester": { "agent": "codex", "worktree": worktree, "parent_pid": 1 } }),
        )
    };
    let end = |id: &str| {
        event(
            "2026-10-14T12:10:00Z",
            id,
            "run_end",
            json!({ "label": "run", "ok": true, "passed": 1, "total": 1, "duration_ms": 600000 }),
        )
    };
    home.add(
        "events",
        "2026-10-14",
        &[
            start(run, "/work/krill-133"),
            end(run),
            start(other, "/work/krill-125"),
            end(other),
        ],
    );
    let mut args = vec!["--project", "Krill", "--worktree", "/work/krill-133"];
    args.extend(BATCH_8);
    let v = home.json(&args);
    assert_eq!(v["time"]["runs"], 1);
    assert_eq!(v["runs"][0]["run_id"], run);
    assert_eq!(v["batch"]["runs_without_requester"], 88);
}

#[test]
fn an_empty_range_says_so_and_how_to_widen_it() {
    let home = Home::krill();
    let (code, out) = home.kr(&[
        "report",
        "--since",
        "2026-10-13T00:00:00Z",
        "--until",
        "2026-10-13T01:00:00Z",
    ]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.starts_with("no runs"), "{out}");
    assert!(out.contains("--since"), "{out}");
}

#[test]
fn a_time_kr_cannot_read_is_a_bad_argument() {
    let home = Home::empty();
    let (code, out) = home.kr(&["report", "--since", "yesterday"]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("2026-10-14T09:40:00Z"), "{out}");
}

#[test]
fn a_passed_item_run_again_on_the_same_inputs_is_a_detour() {
    let home = Home::empty();
    let item_end = |ts: &str, run: &str, hash: &str| {
        event(
            ts,
            run,
            "item_end",
            json!({ "item": "smoke", "kind": "scenario", "passed": true, "duration_ms": 1000,
                    "tests": { "passed": 10 }, "flaky": [],
                    "identity": { "input_hash": hash } }),
        )
    };
    home.add(
        "events",
        "2026-10-15",
        &[
            item_end(
                "2026-10-15T10:00:00Z",
                "01a14000-0000-7000-8000-0000000000c1",
                "h1",
            ),
            item_end(
                "2026-10-15T10:10:00Z",
                "01a14000-0000-7000-8000-0000000000c2",
                "h1",
            ),
            item_end(
                "2026-10-15T10:20:00Z",
                "01a14000-0000-7000-8000-0000000000c3",
                "h2",
            ),
        ],
    );
    let v = home.json(&[
        "--project",
        "Krill",
        "--since",
        "2026-10-15T09:00:00Z",
        "--until",
        "2026-10-15T11:00:00Z",
    ]);
    let repeat = find(&v["usage"]["detours"], "kind", "repeat_after_pass");
    assert_eq!(repeat["count"], 1, "{repeat:#}");
    assert_eq!(
        repeat["examples"][0]["run_id"],
        "01a14000-0000-7000-8000-0000000000c2"
    );
}

/// One `kr lock` run: it queued `waited_ms`, got the slot at `acquired`, held it `held_ms`.
fn lock_run(
    id: &str,
    task: &str,
    resource: &str,
    acquired: &str,
    waited_ms: i64,
    held_ms: i64,
) -> Vec<Value> {
    let at: jiff::Timestamp = acquired.parse().unwrap();
    let ts = |t: jiff::Timestamp| t.to_string();
    let queued = at - jiff::SignedDuration::from_millis(waited_ms);
    let released = at + jiff::SignedDuration::from_millis(held_ms);
    vec![
        event(
            &ts(queued),
            id,
            "queue_start",
            json!({ "resource": resource, "task": task, "capacity": 1 }),
        ),
        event(
            &ts(at),
            id,
            "slot_acquired",
            json!({ "resource": resource, "slot": 1, "task": task, "waited_ms": waited_ms }),
        ),
        event(
            &ts(released),
            id,
            "slot_released",
            json!({ "resource": resource, "slot": 1, "task": task, "held_ms": held_ms, "exit_code": 0 }),
        ),
    ]
}

fn run_id(n: usize) -> String {
    format!("01a14000-0000-7000-8000-{n:012}")
}

#[test]
fn short_holds_of_build_or_sim_are_listed_as_light_candidates() {
    let home = Home::empty();
    let mut lines = Vec::new();
    // guard: 10 short build holds of 1 s … 10 s, each after a 0.5 s wait.
    for k in 0..10 {
        lines.extend(lock_run(
            &run_id(k),
            "guard",
            "build",
            &format!("2026-10-15T11:0{k}:00Z"),
            500,
            (k as i64 + 1) * 1000,
        ));
    }
    // waiter waits 30 s for build, across guard's first hold (11:00:00–11:00:01).
    lines.extend(lock_run(
        &run_id(20),
        "waiter",
        "build",
        "2026-10-15T11:00:30Z",
        30_000,
        1000,
    ));
    // Long holds, short holds of `light`, too few holds, and pool leases are not candidates.
    for k in 0..5 {
        lines.extend(lock_run(
            &run_id(30 + k),
            "build-app",
            "build",
            &format!("2026-10-15T12:{k}0:00Z"),
            0,
            300_000,
        ));
        lines.extend(lock_run(
            &run_id(40 + k),
            "already-light",
            "light",
            &format!("2026-10-15T13:0{k}:00Z"),
            0,
            1000,
        ));
        let lease = run_id(50 + k);
        lines.extend(lock_run(
            &lease,
            "lease",
            "sim",
            &format!("2026-10-15T14:0{k}:00Z"),
            0,
            1000,
        ));
        lines.push(event(
            &format!("2026-10-15T14:0{k}:00.1Z"),
            &lease,
            "sim_leased",
            json!({ "device": "Krill-Verify-1", "udid": "U", "boot_ms": 100 }),
        ));
    }
    lines.extend(lock_run(
        &run_id(60),
        "rare",
        "build",
        "2026-10-15T15:00:00Z",
        0,
        1000,
    ));
    home.add("events", "2026-10-15", &lines);

    let range = [
        "--since",
        "2026-10-15T00:00:00Z",
        "--until",
        "2026-10-16T00:00:00Z",
    ];
    let v = home.json(&range);
    let light = &v["light_candidates"];
    assert_eq!(light["max_p90_ms"], 15_000);
    assert_eq!(light["min_holds"], 5);
    assert_eq!(
        light["tasks"],
        json!([{
            "task": "guard", "resource": "build", "holds": 10,
            "p90_held_ms": 9000, "max_held_ms": 10_000, "held_ms": 55_000,
            "queued_ms": 5000, "others_waited_ms": 1000,
            "suggestion": "kr lock light --task guard -- <command>",
        }])
    );

    let mut args = vec!["report"];
    args.extend(range);
    let (code, out) = home.kr(&args);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("guard (build): 10 holds, p90 9s, max 10s"),
        "{out}"
    );
    assert!(
        out.contains("kr lock light --task guard -- <command>"),
        "{out}"
    );
}

/// A `kr lock` run that queued on `git` (`{commit, dirty}` or null) and exited `exit`.
fn lock_run_on(
    id: &str,
    task: &str,
    acquired: &str,
    waited_ms: i64,
    git: Value,
    exit: i32,
) -> Vec<Value> {
    let mut run = lock_run(id, task, "build", acquired, waited_ms, 5000);
    run[0]["fields"]["git"] = git;
    run[2]["fields"]["exit_code"] = json!(exit);
    run
}

#[test]
fn runs_on_a_clean_commit_that_already_passed_are_counted_per_task() {
    let home = Home::empty();
    let clean = |c: &str| json!({ "commit": c, "dirty": false });
    let dirty = json!({ "commit": "c1", "dirty": true });
    let lines: Vec<Value> = [
        lock_run_on(
            &run_id(1),
            "core",
            "2026-10-15T10:00:00Z",
            0,
            clean("c1"),
            0,
        ),
        // Repeat: c1 passed before and the tree is clean.
        lock_run_on(
            &run_id(2),
            "core",
            "2026-10-15T10:10:00Z",
            60_000,
            clean("c1"),
            0,
        ),
        // Not a repeat: the tree had uncommitted changes.
        lock_run_on(&run_id(3), "core", "2026-10-15T10:20:00Z", 0, dirty, 0),
        // Not a repeat: c2 had only failed before the second run.
        lock_run_on(
            &run_id(4),
            "core",
            "2026-10-15T10:30:00Z",
            0,
            clean("c2"),
            1,
        ),
        lock_run_on(
            &run_id(5),
            "core",
            "2026-10-15T10:40:00Z",
            0,
            clean("c2"),
            0,
        ),
        // Repeat, though it failed: c2 had passed.
        lock_run_on(
            &run_id(6),
            "core",
            "2026-10-15T10:50:00Z",
            30_000,
            clean("c2"),
            1,
        ),
        // Another task on the same commit is not a repeat of `core`.
        lock_run_on(
            &run_id(7),
            "other",
            "2026-10-15T11:00:00Z",
            0,
            clean("c1"),
            0,
        ),
        // Before #67: no commit recorded.
        lock_run(&run_id(8), "core", "build", "2026-10-15T11:10:00Z", 0, 5000),
    ]
    .concat();
    home.add("events", "2026-10-15", &lines);

    let range = [
        "--since",
        "2026-10-15T00:00:00Z",
        "--until",
        "2026-10-16T00:00:00Z",
    ];
    let v = home.json(&range);
    assert_eq!(
        v["same_commit_repeats"],
        json!({
            "runs_with_commit": 7,
            "tasks": [{ "task": "core", "repeats": 2, "commits": 2,
                        "running_ms": 10_000, "queued_ms": 90_000 }],
        })
    );

    let mut args = vec!["report"];
    args.extend(range);
    let (code, out) = home.kr(&args);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("core: 2 runs on 2 commits · 10s running · 1m queued"),
        "{out}"
    );
    assert!(out.contains("7 of 8 runs recorded a commit"), "{out}");
}

/// A `kr pool lease` run that got its slot at `acquired` at once, waited `wait_ms` for
/// one of `candidates` devices, booted for 2 s and held it for 60 s.
fn lease_run(
    id: &str,
    acquired: &str,
    wait_ms: i64,
    selection: Value,
    candidates: u64,
) -> Vec<Value> {
    let start: jiff::Timestamp = acquired.parse().unwrap();
    let at = |ms: i64| (start + jiff::SignedDuration::from_millis(ms)).to_string();
    let device = "Krill-Verify-1";
    let exact = (selection["by"] != "kind").then_some(device);
    let mut run = vec![
        event(
            acquired,
            id,
            "queue_start",
            json!({ "resource": "sim", "task": "ui", "capacity": 6 }),
        ),
        event(
            acquired,
            id,
            "slot_acquired",
            json!({ "resource": "sim", "slot": 1, "task": "ui", "waited_ms": 0 }),
        ),
    ];
    if wait_ms > 0 {
        run.push(event(
            acquired,
            id,
            "device_wait",
            json!({ "resource": "sim", "task": "ui", "pid": 1, "slot": 1, "kind": "default", "device": exact, "candidates": candidates }),
        ));
    }
    run.push(event(
        &at(wait_ms + 2000),
        id,
        "sim_leased",
        json!({ "device": device, "udid": "U", "kind": "default", "task": "ui", "slot": 1, "selection": selection, "candidates": candidates, "device_wait_ms": wait_ms, "boot_ms": 2000 }),
    ));
    run.push(event(
        &at(wait_ms + 62_000),
        id,
        "slot_released",
        json!({ "resource": "sim", "slot": 1, "task": "ui", "held_ms": wait_ms + 62_000, "exit_code": 0 }),
    ));
    run
}

const OCT_15: [&str; 4] = [
    "--since",
    "2026-10-15T00:00:00Z",
    "--until",
    "2026-10-16T00:00:00Z",
];

#[test]
fn waits_for_a_device_count_as_queued_and_frequent_ones_get_a_suggestion() {
    let home = Home::empty();
    let any = json!({ "by": "kind", "value": "default" });
    let named = json!({ "by": "name", "value": "Krill-Verify-1" });
    let mut lines = Vec::new();
    for k in 0..6 {
        let wait = if k < 5 { 120_000 } else { 0 };
        let at = |h| format!("2026-10-15T{h}:{k}0:00Z");
        lines.extend(lease_run(&run_id(k), &at(10), wait, any.clone(), 2));
        lines.extend(lease_run(&run_id(10 + k), &at(12), wait, named.clone(), 1));
    }
    home.add("events", "2026-10-15", &lines);
    let v = home.json(&OCT_15);
    assert_eq!(v["time"]["device_wait_ms"], 1_200_000);
    assert_eq!(v["time"]["queued_ms"], 1_200_000);
    let kinds = &v["device_waits"]["kinds"];
    let of_kind = kinds
        .as_array()
        .unwrap()
        .iter()
        .find(|k| k["device"].is_null())
        .unwrap();
    assert_eq!(
        (&of_kind["leases"], &of_kind["waits"], &of_kind["waited_ms"]),
        (&json!(6), &json!(5), &json!(600_000))
    );
    let hint = of_kind["suggestion"].as_str().unwrap();
    assert!(
        hint.contains("raise `count` of [simulators.devices.default]")
            && hint.contains("capacity of 6")
            && hint.contains("only 2"),
        "{hint}"
    );
    // More devices do not help a task that asks for one of them.
    let exact = find(kinds, "device", "Krill-Verify-1");
    let hint = exact["suggestion"].as_str().unwrap();
    assert!(
        hint.contains("--kind default") && !hint.contains("count"),
        "{hint}"
    );

    let mut args = vec!["report"];
    args.extend(OCT_15);
    let (_, out) = home.kr(&args);
    assert!(
        out.contains("Device waits: 10 of 12 leases waited 5s or longer for a pool device · 20m"),
        "{out}"
    );
}

#[test]
fn rare_waits_and_waits_with_a_device_per_slot_get_no_suggestion() {
    for (waits, candidates) in [(4, 2), (6, 6)] {
        let home = Home::empty();
        let any = json!({ "by": "kind", "value": "default" });
        let lines: Vec<Value> = (0..6)
            .flat_map(|k| {
                let wait = if k < waits { 60_000 } else { 0 };
                let at = format!("2026-10-15T10:{k}0:00Z");
                lease_run(&run_id(k), &at, wait, any.clone(), candidates)
            })
            .collect();
        home.add("events", "2026-10-15", &lines);
        let kind = &home.json(&OCT_15)["device_waits"]["kinds"][0];
        assert_eq!(kind["waits"], waits);
        assert!(kind["suggestion"].is_null(), "{kind}");
    }
}

#[test]
fn leases_by_an_older_kr_are_named_as_not_recording_their_wait() {
    let home = Home::empty();
    let any = json!({ "by": "kind", "value": "default" });
    let mut lines = lease_run(&run_id(1), "2026-10-15T10:00:00Z", 0, any, 1);
    let leased = lines[2]["fields"].as_object_mut().unwrap();
    for new in ["device_wait_ms", "kind", "slot", "candidates"] {
        leased.remove(new);
    }
    leased["boot_ms"] = json!(500_000);
    home.add("events", "2026-10-15", &lines);
    let v = home.json(&OCT_15);
    assert_eq!(v["device_waits"]["leases_without_wait_time"], 1);
    assert_eq!(v["device_waits"]["kinds"], json!([]));
    assert_eq!(v["time"]["queued_ms"], 0);
}

#[test]
fn lanes_that_wait_for_a_device_at_the_same_time_count_once_as_queued() {
    // Two lanes of one run get their slots together. One waits 60 s for a device, the
    // other 90 s, both from 10:00:00: the run waited 90 s, and its leases 150 s.
    let home = Home::empty();
    let run = run_id(1);
    let lane = |slot: u64, wait_s: i64| {
        let start: jiff::Timestamp = "2026-10-15T10:00:00Z".parse().unwrap();
        let leased = start + jiff::SignedDuration::from_secs(wait_s + 2);
        vec![
            event(
                "2026-10-15T10:00:00Z",
                &run,
                "slot_acquired",
                json!({ "resource": "sim", "slot": slot, "task": "run default lane", "waited_ms": 0 }),
            ),
            event(
                &leased.to_string(),
                &run,
                "sim_leased",
                json!({ "device": format!("Krill-Verify-{slot}"), "udid": "U", "kind": "default", "task": "run default lane", "slot": slot, "candidates": 2, "device_wait_ms": wait_s * 1000, "boot_ms": 2000 }),
            ),
        ]
    };
    let lines = [lane(1, 60), lane(2, 90)].concat();
    home.add("events", "2026-10-15", &lines);
    let v = home.json(&OCT_15);
    for of in [&v["time"], &v["runs"][0]] {
        assert_eq!(of["queued_ms"], 90_000, "{of}");
        assert_eq!(of["device_wait_ms"], 90_000, "{of}");
    }
    assert_eq!(v["device_waits"]["kinds"][0]["waited_ms"], 150_000);
}

#[test]
fn a_run_of_an_item_kr_failed_on_is_no_sample_for_flaky_tests() {
    let home = Home::empty();
    let end = |ts: &str, run: &str, more: Value| {
        let mut fields = json!({ "item": "search", "kind": "scenario", "passed": true });
        fields
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        event(ts, run, "item_end", fields)
    };
    home.add(
        "events",
        "2026-12-01",
        &[
            end(
                "2026-12-01T10:00:00Z",
                "019f0000-0000-7000-8000-000000000001",
                json!({ "flaky": ["T/A/testB()"] }),
            ),
            end(
                "2026-12-01T11:00:00Z",
                "019f0000-0000-7000-8000-000000000002",
                json!({ "passed": false, "flaky": [], "kr_error": "panicked" }),
            ),
        ],
    );
    let v = home.json(&["--project", "Krill", "--since", "2026-12-01T00:00:00Z"]);
    let flaky = find(&v["flaky"], "test", "T/A/testB()");
    assert_eq!(
        (&flaky["flaky"], &flaky["item_runs"]),
        (&json!(1), &json!(1))
    );
}
