//! `kr simulate` on the two recorded runs of #9 (tests/fixtures/simulate): the kr gate
//! on Krill and the old e2e.sh run of batch 6 on the same code tree.

use std::path::{Path, PathBuf};

use assert_cmd::Command;

const KR_GATE: &str = "01a13972-e967-759e-b387-d49fbf89cf37";
const BATCH6: &str = "01a13900-0000-7000-8000-00000000b606";

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    /// A home whose event log holds the given fixtures.
    fn with(fixtures: &[&str]) -> Self {
        let mut text = String::new();
        for f in fixtures {
            text +=
                &std::fs::read_to_string(root().join("tests/fixtures/simulate").join(f)).unwrap();
        }
        Self::with_events("2026-10-14", &text)
    }

    /// A home whose event log for `day` holds `text`.
    fn with_events(day: &str, text: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let events = dir.path().join(".local/state/kr/events");
        std::fs::create_dir_all(&events).unwrap();
        std::fs::write(events.join(format!("{day}.ndjson")), text).unwrap();
        Self { dir }
    }

    fn kr(&self, args: &[&str]) -> (Option<i32>, String) {
        let out = Command::cargo_bin("kr")
            .unwrap()
            .env_clear()
            .env("HOME", self.dir.path())
            .env("NO_COLOR", "1")
            .current_dir(self.dir.path())
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned()
            + &String::from_utf8_lossy(&out.stderr);
        (out.status.code(), text)
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        let mut all = vec!["--json"];
        all.extend(args);
        let (code, out) = self.kr(&all);
        assert_eq!(code, Some(0), "{out}");
        serde_json::from_str(&out).unwrap()
    }
}

fn both() -> Home {
    Home::with(&["krill-batch6-e2e.ndjson", "krill-p0-kr-gate.ndjson"])
}

fn minutes(ms: &serde_json::Value) -> f64 {
    ms.as_f64().unwrap() / 60_000.0
}

#[test]
fn the_kr_gate_replays_within_ten_percent_of_its_measured_time() {
    let v = both().json(&["simulate", KR_GATE]);
    assert_eq!(v["schema_version"], 1);
    let run = &v["calibration"]["runs"][0];
    assert_eq!(run["run_id"], KR_GATE);
    // First simulator item start to last end, 08:35:54 → 09:21:52.
    assert!((minutes(&run["measured_ms"]) - 46.0).abs() < 0.1, "{run}");
    assert_eq!(run["capacity"], 2);
    assert_eq!(
        run["lanes"],
        serde_json::json!(["default", "iPad", "default"])
    );
    assert!(run["error"].as_f64().unwrap().abs() <= 0.10, "{run}");
}

#[test]
fn the_batch6_script_run_replays_within_ten_percent_of_its_measured_time() {
    let v = both().json(&["simulate", BATCH6]);
    let run = &v["calibration"]["runs"][0];
    assert!((minutes(&run["measured_ms"]) - 44.4).abs() < 0.1, "{run}");
    assert_eq!(
        run["lanes"],
        serde_json::json!(["default", "default", "iPad"])
    );
    assert!(run["error"].as_f64().unwrap().abs() <= 0.10, "{run}");
}

#[test]
fn both_runs_together_rank_like_the_measurements() {
    // Measured: batch 6 (44.4 min) was faster than the kr gate (46.0 min).
    let v = both().json(&["simulate", BATCH6, KR_GATE]);
    let c = &v["calibration"];
    assert_eq!(c["runs"].as_array().unwrap().len(), 2);
    assert!(c["mape"].as_f64().unwrap() <= 0.10, "{c}");
    assert_eq!(c["ranking_matches"], true, "{c}");
}

#[test]
fn ipad_first_beats_the_old_lane_order_on_batch6() {
    let v = both().json(&[
        "simulate",
        BATCH6,
        "--order",
        "ipad-first",
        "--order",
        "name",
    ]);
    let settings = v["settings"].as_array().unwrap();
    assert_eq!(settings.len(), 2);
    let p50 = |order: &str| {
        let s = settings.iter().find(|s| s["order"] == order).unwrap();
        assert!(s["lower_bound_ms"].as_u64() <= s["p50_ms"].as_u64(), "{s}");
        assert!(s["p50_ms"].as_u64() <= s["p90_ms"].as_u64(), "{s}");
        minutes(&s["p50_ms"])
    };
    let (ipad, name) = (p50("ipad-first"), p50("name"));
    assert!(ipad < name - 3.0, "ipad-first {ipad:.1} vs name {name:.1}");
}

#[test]
fn a_capacity_the_runs_did_not_use_is_outside_calibration() {
    let v = both().json(&["simulate", KR_GATE, "--sim", "2", "--sim", "3"]);
    let settings = v["settings"].as_array().unwrap();
    assert!(
        settings[0]["outside_calibration"].is_null(),
        "{}",
        settings[0]
    );
    let note = settings[1]["outside_calibration"].as_str().unwrap();
    assert!(note.contains("sim=3") && note.contains("sim=2"), "{note}");
}

#[test]
fn samples_from_several_runs_spread_p50_and_p90() {
    let v = both().json(&["simulate", BATCH6, KR_GATE]);
    let s = &v["settings"][0];
    assert!(s["p50_ms"].as_u64() < s["p90_ms"].as_u64(), "{s}");
}

#[test]
fn the_human_report_gives_calibration_then_one_line_per_setting() {
    let (code, out) = both().kr(&["simulate", KR_GATE, "--sim", "2", "--sim", "3"]);
    assert_eq!(code, Some(0), "{out}");
    insta::assert_snapshot!(out);
}

#[test]
fn no_recorded_run_says_what_to_do() {
    let home = Home::with(&[]);
    let (code, out) = home.kr(&["simulate"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("no run with simulator items"), "{out}");
    assert!(out.contains("kr gate"), "{out}");
}

#[test]
fn a_cache_miss_needs_a_recorded_build_time() {
    let (code, out) = both().kr(&["simulate", KR_GATE, "--cache", "miss"]);
    assert_eq!(code, Some(1), "{out}");
    assert!(out.contains("no build step"), "{out}");
}

#[test]
fn a_cache_miss_adds_the_recorded_build_time() {
    let home = both();
    // A build of ten minutes in the kr gate's run.
    let build = serde_json::json!({
        "ts": "2026-10-14T08:06:30Z", "run_id": KR_GATE, "project": "Krill", "type": "step_end",
        "fields": { "command": "run", "step": "build build-for-testing Krill (generic/platform=iOS Simulator)", "duration_ms": 600_000, "ok": true }
    });
    let events = home
        .dir
        .path()
        .join(".local/state/kr/events/2026-10-14.ndjson");
    let text = std::fs::read_to_string(&events).unwrap() + &build.to_string() + "\n";
    std::fs::write(&events, text).unwrap();
    let v = home.json(&["simulate", KR_GATE, "--cache", "hit", "--cache", "miss"]);
    let s = v["settings"].as_array().unwrap();
    let diff = s[1]["p50_ms"].as_u64().unwrap() - s[0]["p50_ms"].as_u64().unwrap();
    assert_eq!(diff, 600_000, "{v}");
}

// `kr simulate --build N` (#65): the build requests of the event log, replayed under
// kr's FIFO slot rule.

/// Three hours of Conflux build and sim requests, 2026-11-13 04:00–07:00 UTC (README).
fn conflux() -> Home {
    let text =
        std::fs::read_to_string(root().join("tests/fixtures/simulate/conflux-build-queue.ndjson"))
            .unwrap();
    Home::with_events("2026-11-13", &text)
}

const CONFLUX_SINCE: &str = "2026-11-13T00:00:00Z";

fn assert_ms(v: &serde_json::Value, seconds: f64) {
    let ms = v.as_f64().unwrap();
    assert!(
        (ms - seconds * 1000.0).abs() < 100.0,
        "{ms} ms, expected {seconds} s"
    );
}

fn assert_share(v: &serde_json::Value, share: f64) {
    assert!(
        (v.as_f64().unwrap() - share).abs() < 0.0005,
        "{v}, expected {share}"
    );
}

/// One request of `task` on `resource` at minute `at`: it waited `waited` and held the
/// slot `held` minutes. With `lock`, it took the old machine-wide lock right at arrival.
fn request(resource: &str, task: &str, at: u64, waited: u64, held: u64, lock: bool) -> String {
    let ts = |minute: u64| format!("2026-11-01T{:02}:{:02}:00Z", minute / 60, minute % 60);
    let run = format!(
        "01a1d000-0000-7000-8000-{:012}",
        at * 1000 + task.len() as u64
    );
    let event = |minute: u64, kind: &str, fields: serde_json::Value| {
        serde_json::json!({ "ts": ts(minute), "run_id": run, "project": "Conflux", "type": kind, "fields": fields })
            .to_string()
            + "\n"
    };
    let mut text = event(
        at,
        "queue_start",
        serde_json::json!({ "resource": resource, "task": task, "capacity": 1 }),
    );
    if lock {
        text += &event(
            at + waited,
            "machine_lock",
            serde_json::json!({ "waited_ms": waited * 60_000, "held_by_ancestor": false, "shared_in_process": false }),
        );
    }
    text += &event(
        at + waited,
        "slot_acquired",
        serde_json::json!({ "resource": resource, "task": task, "waited_ms": waited * 60_000 }),
    );
    text += &event(
        at + waited + held,
        "slot_released",
        serde_json::json!({ "resource": resource, "task": task, "held_ms": held * 60_000 }),
    );
    text
}

const NOV1: &str = "2026-11-01T00:00:00Z";

#[test]
fn the_recorded_capacity_replays_the_measured_waits_of_a_single_queue() {
    // A, B, C, D arrive at minutes 0, 1, 2, 3 and hold 10, 10, 5, 1 minutes. With one
    // slot they start at 0, 10, 20, 25: waits 0, 9, 18, 22 = 49 minutes.
    let text = request("build", "a", 0, 0, 10, false)
        + &request("build", "b", 1, 9, 10, false)
        + &request("build", "c", 2, 18, 5, false)
        + &request("build", "d", 3, 22, 1, false);
    let v = Home::with_events("2026-11-01", &text)
        .json(&["simulate", "--build", "1", "--build", "2", "--since", NOV1]);
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["requests"]["build"], 4);
    let c = &v["calibration"];
    assert_ms(&c["measured"]["queued_ms"], 49.0 * 60.0);
    assert_ms(&c["replayed"]["queued_ms"], 49.0 * 60.0);
    assert_eq!(c["error"], 0.0, "{c}");
    assert_eq!(c["capacities"], serde_json::json!([1]));
    // Held 26 minutes in all: 49 ÷ (49 + 26).
    assert_share(&c["measured"]["queue_share"], 49.0 / 75.0);
    let s = v["settings"].as_array().unwrap();
    assert_eq!(s[0]["build"], 1);
    assert_ms(&s[0]["queued_ms"], 49.0 * 60.0);
    assert!(s[0]["outside_calibration"].is_null(), "{}", s[0]);
    // Two slots: A [0, 10], B [1, 11], C waits for A [10, 15], D for B [11, 12]: 8 + 8.
    assert_eq!(s[1]["build"], 2);
    assert_ms(&s[1]["queued_ms"], 16.0 * 60.0);
    // Nearest rank of 0, 0, 8, 8 minutes.
    assert_ms(&s[1]["p50_wait_ms"], 0.0);
    assert_ms(&s[1]["p90_wait_ms"], 8.0 * 60.0);
    assert!(
        s[1]["outside_calibration"]
            .as_str()
            .unwrap()
            .contains("build=1"),
        "{}",
        s[1]
    );
}

#[test]
fn a_slowdown_stretches_every_build_while_it_runs_beside_another() {
    // Two slots, 1.5×. A runs alone [0, 1]; from 1, A and B each advance at 1/1.5: A
    // has 9 left and ends at 14.5, B then has 1 left. C starts at 14.5 beside B, which
    // ends at 16; D starts at 16 beside C and ends at 17.5. Waits 0 + 0 + 12.5 + 13.
    let text = request("build", "a", 0, 0, 10, false)
        + &request("build", "b", 1, 9, 10, false)
        + &request("build", "c", 2, 18, 5, false)
        + &request("build", "d", 3, 22, 1, false);
    let home = Home::with_events("2026-11-01", &text);
    let v = home.json(&[
        "simulate",
        "--build",
        "1",
        "--build",
        "2",
        "--since",
        NOV1,
        "--slowdown",
        "1.5",
    ]);
    assert_eq!(v["slowdown"], 1.5);
    let s = v["settings"].as_array().unwrap();
    // One slot: no build runs beside another, so nothing slows down.
    assert_ms(&s[0]["queued_ms"], 49.0 * 60.0);
    assert_ms(&s[1]["queued_ms"], 25.5 * 60.0);
    // The recorded capacity is replayed as recorded, without the slowdown.
    assert_ms(&v["calibration"]["replayed"]["queued_ms"], 49.0 * 60.0);
}

#[test]
fn two_builds_side_by_side_both_take_the_measured_slowdown() {
    // #69: two cold Conflux builds started together each took 2.03 times as long. A and
    // B arrive together and hold 3 minutes; C arrives at minute 1 and waits for the
    // first slot to free. Both A and B end at 3 × 2.03 = 6.09, so C waits 5.09 minutes.
    let text = request("build", "a", 0, 0, 3, false)
        + &request("build", "bb", 0, 3, 3, false)
        + &request("build", "c", 1, 5, 1, false);
    let v = Home::with_events("2026-11-01", &text).json(&[
        "simulate",
        "--build",
        "2",
        "--since",
        NOV1,
        "--slowdown",
        "2.03",
    ]);
    let s = &v["settings"][0];
    assert_ms(&s["queued_ms"], 5.09 * 60.0);
    // Held 6.09 + 6.09 + 1 minutes.
    assert_share(&s["queue_share"], 5.09 / (5.09 + 13.18));
}

#[test]
fn the_calibration_replays_the_old_machine_lock_that_sims_shared() {
    // A sim lease takes the machine lock at minute 0 for 10 minutes; a build arrives at
    // minute 1, waits for the lock 9 minutes, and builds 5.
    let text =
        request("sim", "run Conflux lane", 0, 0, 10, true) + &request("build", "b", 1, 9, 5, true);
    let v =
        Home::with_events("2026-11-01", &text).json(&["simulate", "--build", "1", "--since", NOV1]);
    assert_eq!(v["requests"]["build"], 1);
    assert_eq!(v["requests"]["bridged"], 1);
    let c = &v["calibration"];
    assert_ms(&c["measured"]["queued_ms"], 9.0 * 60.0);
    assert_ms(&c["replayed"]["queued_ms"], 9.0 * 60.0);
    // Without the machine lock, the one build has the build slot to itself.
    assert_ms(&v["settings"][0]["queued_ms"], 0.0);
}

#[test]
fn requests_before_since_and_without_an_end_are_left_out() {
    let mut text =
        request("build", "early", 0, 0, 10, false) + &request("build", "late", 20, 0, 10, false);
    // Queued at minute 40 and never got a slot (killed while waiting).
    text += &serde_json::json!({
        "ts": "2026-11-01T00:40:00Z", "run_id": "01a1d000-0000-7000-8000-00000000dead",
        "project": "Conflux", "type": "queue_start",
        "fields": { "resource": "build", "task": "killed", "capacity": 1 }
    })
    .to_string();
    text += "\n";
    let v = Home::with_events("2026-11-01", &text).json(&[
        "simulate",
        "--build",
        "1",
        "--since",
        "2026-11-01T00:15:00Z",
    ]);
    assert_eq!(v["requests"]["build"], 1);
    assert_eq!(v["requests"]["unfinished"], 1);
}

#[test]
fn conflux_build_queue_replays_like_an_independent_count() {
    // Expected values from a separate script over the same fixture (see its README).
    let v = conflux().json(&[
        "simulate",
        "--build",
        "1",
        "--build",
        "2",
        "--build",
        "3",
        "--since",
        CONFLUX_SINCE,
    ]);
    assert_eq!(v["requests"]["build"], 62);
    assert_eq!(v["requests"]["unfinished"], 1);
    assert_eq!(v["requests"]["bridged"], 62);
    let c = &v["calibration"];
    assert_ms(&c["measured"]["queued_ms"], 5612.1);
    assert_share(&c["measured"]["queue_share"], 0.5135);
    assert_ms(&c["measured"]["p90_wait_ms"], 330.1);
    assert_ms(&c["replayed"]["queued_ms"], 3837.7);
    assert!(
        (c["error"].as_f64().unwrap() - (3837.7 / 5612.1 - 1.0)).abs() < 0.001,
        "{c}"
    );
    let s = v["settings"].as_array().unwrap();
    assert_ms(&s[0]["queued_ms"], 3361.2);
    assert_ms(&s[0]["p90_wait_ms"], 205.0);
    assert_ms(&s[1]["queued_ms"], 223.0);
    assert_ms(&s[2]["queued_ms"], 0.0);
}

#[test]
fn conflux_build_queue_with_a_slowdown() {
    let v = conflux().json(&[
        "simulate",
        "--build",
        "2",
        "--since",
        CONFLUX_SINCE,
        "--slowdown",
        "1.5",
    ]);
    assert_ms(&v["settings"][0]["queued_ms"], 682.7);
    assert_share(&v["settings"][0]["queue_share"], 0.0972);
}

#[test]
fn the_human_build_report_says_the_default_slowdown_is_a_lower_bound() {
    let (code, out) = conflux().kr(&[
        "simulate",
        "--build",
        "1",
        "--build",
        "2",
        "--since",
        CONFLUX_SINCE,
    ]);
    assert_eq!(code, Some(0), "{out}");
    insta::assert_snapshot!(out);
}

#[test]
fn build_replay_does_not_mix_with_the_sim_settings() {
    let (code, out) = conflux().kr(&["simulate", "--build", "2", "--sim", "2"]);
    assert_eq!(code, Some(2), "{out}");
    assert!(out.contains("--sim"), "{out}");
}

/// The kr gate's events with other `sim_leased` fields: `edit` gets each one.
fn gate_with_leases(edit: impl Fn(&mut serde_json::Map<String, serde_json::Value>)) -> Home {
    let text =
        std::fs::read_to_string(root().join("tests/fixtures/simulate/krill-p0-kr-gate.ndjson"))
            .unwrap();
    let text: String = text
        .lines()
        .map(|l| {
            let mut e: serde_json::Value = serde_json::from_str(l).unwrap();
            if e["type"] == "sim_leased" {
                edit(e["fields"].as_object_mut().unwrap());
            }
            format!("{e}\n")
        })
        .collect();
    Home::with_events("2026-10-14", &text)
}

#[test]
fn a_wait_for_a_device_is_replayed_but_not_simulated_as_boot_time() {
    let of = |home: &Home| {
        let v = home.json(&["simulate", KR_GATE]);
        (
            v["calibration"]["runs"][0]["simulated_ms"].clone(),
            v["settings"][0]["p50_ms"].clone(),
        )
    };
    let fast = gate_with_leases(|f| {
        f.insert("boot_ms".into(), 2000.into());
        f.insert("device_wait_ms".into(), 0.into());
    });
    // The third lane waited for its device while it held its slot.
    let waited = gate_with_leases(|f| {
        f.insert("boot_ms".into(), 2000.into());
        f.insert("device_wait_ms".into(), 600_000.into());
    });
    let (fast, waited) = (of(&fast), of(&waited));
    assert_ne!(fast.0, waited.0, "the replay has the wait");
    assert_eq!(fast.1, waited.1, "the simulated setting does not");
}

#[test]
fn the_old_lock_given_back_while_waiting_for_a_device_is_not_replayed_as_held() {
    // A lease takes the old lock at minute 0, gives it back to wait for a device, and
    // takes it again with its slot at minute 20 for 5 minutes. A build at minute 1 can
    // only have waited for those 5 minutes in the replay: 4 of them, not 24.
    let run = "01a1d000-0000-7000-8000-0000000000aa";
    let event = |minute: u64, kind: &str, fields: serde_json::Value| {
        serde_json::json!({
            "ts": format!("2026-11-01T00:{minute:02}:00Z"), "run_id": run,
            "project": "Conflux", "type": kind, "fields": fields,
        })
        .to_string()
            + "\n"
    };
    let lock = serde_json::json!({
        "resource": "sim", "task": "ui", "waited_ms": 0,
        "held_by_ancestor": false, "shared_in_process": false,
    });
    let text = event(
        0,
        "queue_start",
        serde_json::json!({ "resource": "sim", "task": "ui", "capacity": 1 }),
    ) + &event(0, "machine_lock", lock.clone())
        + &request("build", "b", 1, 0, 5, true)
        + &event(20, "machine_lock", lock)
        + &event(
            20,
            "slot_acquired",
            serde_json::json!({ "resource": "sim", "task": "ui", "waited_ms": 1_200_000, "device_wait_ms": 1_200_000 }),
        )
        + &event(
            25,
            "slot_released",
            serde_json::json!({ "resource": "sim", "task": "ui", "held_ms": 300_000 }),
        );
    let v =
        Home::with_events("2026-11-01", &text).json(&["simulate", "--build", "1", "--since", NOV1]);
    assert_ms(&v["calibration"]["replayed"]["queued_ms"], 4.0 * 60.0);
}

/// The events of a `kr pool lease` of `device` that arrives at `at`, waits `waited` and holds
/// its slot for `held` seconds. `old`: as kr 0.1.8 wrote them, which held the slot while it
/// waited for the device.
fn lease(run: u32, at: i64, waited: i64, held: i64, device: Option<&str>, old: bool) -> String {
    let start: jiff::Timestamp = NOV1.parse().unwrap();
    let time = |s: i64| start + jiff::SignedDuration::from_secs(s);
    let event = |s: i64, kind: &str, fields: serde_json::Value| {
        let run = format!("019f0000-0000-7000-8000-{run:012}");
        let e = serde_json::json!({
            "ts": time(s), "run_id": run, "project": "Krill", "type": kind, "fields": fields,
        });
        format!("{e}\n")
    };
    let slot = run % 8 + 1;
    let task = format!("verify {run}");
    let (taken, waited_ms) = if old {
        (at, 0)
    } else {
        (at + waited, waited * 1000)
    };
    let released = at + waited + held;
    let mut text = event(
        at,
        "queue_start",
        serde_json::json!({ "resource": "sim", "task": task, "capacity": 8 }),
    );
    text += &event(
        taken,
        "slot_acquired",
        serde_json::json!({
            "resource": "sim", "slot": slot, "task": task, "waited_ms": waited_ms,
        }),
    );
    if let Some(device) = device {
        let mut fields = serde_json::json!({ "device": device, "udid": device, "task": task });
        if !old {
            fields["slot"] = slot.into();
            fields["device_wait_ms"] = (waited * 1000).into();
        }
        // The boot takes 2 s.
        text += &event(at + waited + 2, "sim_leased", fields);
    }
    text += &event(
        released,
        "slot_released",
        serde_json::json!({
            "resource": "sim", "slot": slot, "task": task, "held_ms": (released - taken) * 1000,
        }),
    );
    text
}

/// `count` tests of a minute each that a lease ran, for `--tests`.
fn tests_of(home: &Home, run: u32, count: usize) -> String {
    let test = |n: usize| {
        serde_json::json!({
            "id": format!("UITests/Search{}/test{n}()", n / 2), "duration_s": 60.0, "passed": true,
        })
    };
    let run = format!("019f0000-0000-7000-8000-{run:012}");
    let tests = serde_json::json!({ run: (0..count).map(test).collect::<Vec<_>>() });
    let file = home.dir.path().join("tests.json");
    std::fs::write(&file, tests.to_string()).unwrap();
    file.display().to_string()
}

#[test]
fn arrivals_are_replayed_on_one_mac_with_named_tests_spread() {
    // Eight tests in 498 s on one simulator, and somebody else on another iPhone.
    let text = lease(1, 0, 0, 498, Some("Krill-Verify-1"), false)
        + &lease(2, 10, 0, 100, Some("Krill-Verify-2"), false);
    let home = Home::with_events("2026-11-01", &text);
    let file = tests_of(&home, 1, 8);
    let args = [
        "simulate",
        "--arrivals",
        "--since",
        NOV1,
        "--tests",
        &file,
        "--devices",
        "default=6",
        "--max-lanes",
        "1",
        "--max-lanes",
        "4",
    ];
    let v = home.json(&args);
    assert_eq!(v["tasks"]["count"], 2);
    assert_eq!(
        (&v["tasks"]["with_tests"], &v["tasks"]["several_tests"]),
        (&1.into(), &1.into())
    );
    assert_eq!(v["devices"]["Krill/default"], 6);
    // 2 to boot, 9 for the first call, 7 for the call, and the tests.
    assert_eq!(v["calibration"]["modelled_held_ms"], 498_000);
    assert_eq!(v["calibration"]["error"], 0.0);
    let settings = v["settings"].as_array().unwrap();
    let several = |n: usize| settings[n]["several_tests"]["total_ms"].as_u64().unwrap() / 1000;
    // One simulator: list 5, and a call for each of the four classes.
    assert_eq!(several(0), 2 + 9 + 5 + 4 * 7 + 480);
    // Four: the others boot after the listing at 16, and run a class each.
    assert_eq!(several(1), 16 + 2 + 9 + 7 + 120);
    assert_eq!(settings[1]["extra_lanes"], 3);
    let (code, out) = home.kr(&args);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("sim=8 max-lanes=4: all "), "{out}");
}

#[test]
fn an_old_lease_waited_for_its_device_while_it_held_the_slot() {
    // The second waited 90 s for the only iPhone, then used it for 60.
    for old in [true, false] {
        let text = lease(1, 0, 0, 100, Some("Krill-Verify-1"), old)
            + &lease(2, 10, 90, 60, Some("Krill-Verify-1"), old)
            + &lease(3, 20, 0, 5, None, old);
        let home = Home::with_events("2026-11-01", &text);
        let v = home.json(&["simulate", "--arrivals", "--since", NOV1]);
        let calibration = &v["calibration"];
        assert_eq!(calibration["measured_wait_ms"], 90_000, "old {old}: {v:#}");
        assert_eq!(calibration["replayed_wait_ms"], 90_000, "old {old}: {v:#}");
        assert_eq!(calibration["error"], serde_json::Value::Null);
        // Who needs no device waits for nobody.
        assert_eq!(v["settings"][0]["first_wait"]["p50_ms"], 0);
        assert_eq!(v["settings"][0]["busy_ms"], 165_000);
        assert_eq!(v["settings"][0]["max_lanes"], 4, "half of the slots");
    }
}

#[test]
fn arrivals_without_a_lease_or_with_a_wrong_option_say_so() {
    let home = Home::with_events(
        "2026-11-01",
        &lease(1, 0, 0, 9, Some("Krill-Verify-1"), false),
    );
    for (args, says) in [
        (vec!["--devices", "Duo=2"], "nothing used such a device"),
        (vec!["--devices", "Duo"], "write KIND=N"),
        (vec!["--tests", ".kr.toml"], "cannot read "),
        (
            vec!["--since", "2027-01-01T00:00:00Z"],
            "nothing took a `sim` slot since",
        ),
        (vec!["--build", "2"], "cannot be used with"),
    ] {
        let since = if args[0] == "--since" {
            vec![]
        } else {
            vec!["--since", NOV1]
        };
        let args = [vec!["simulate", "--arrivals"], since, args].concat();
        let (code, out) = home.kr(&args);
        assert_ne!(code, Some(0), "{out}");
        assert!(out.contains(says), "{says}: {out}");
    }
    let (code, out) = home.kr(&["simulate", "--max-lanes", "2"]);
    assert_eq!(code, Some(2), "{out}");
}

#[test]
fn a_run_on_several_simulators_is_measured_and_modelled_with_all_of_them() {
    // Two classes of two tests, a part each on its own iPhone. The first lane boots (2 s),
    // lists the tests (9 and 5) and runs a part (7 and 120); the second boots at 16 and runs
    // the other one (9, 7 and 120).
    let start: jiff::Timestamp = NOV1.parse().unwrap();
    let mut text = String::new();
    let mut event = |s: i64, kind: &str, fields: serde_json::Value| {
        let e = serde_json::json!({
            "ts": start + jiff::SignedDuration::from_secs(s), "project": "Krill", "type": kind,
            "run_id": "019f0000-0000-7000-8000-000000000001", "fields": fields,
        });
        text += &format!("{e}\n");
    };
    let slot = |slot: u32, more: serde_json::Value| {
        let mut fields = serde_json::json!({ "resource": "sim", "slot": slot, "task": "run" });
        let more = more.as_object().unwrap().clone();
        fields.as_object_mut().unwrap().extend(more);
        fields
    };
    let leased = |n: u32| {
        let device = format!("Krill-Verify-{n}");
        slot(
            n,
            serde_json::json!({ "device": device, "udid": device, "device_wait_ms": 0 }),
        )
    };
    let end = |class: &str| {
        let case = |test: &str| {
            let id = format!("UITests/{class}/{test}()");
            serde_json::json!({ "id": id, "outcome": "passed", "duration_s": 60.0 })
        };
        serde_json::json!({
            "item": format!("UITests/{class}"), "kind": "tests", "passed": true,
            "cases": [case("one"), case("two")], "parts": [{ "part": 1 }],
        })
    };
    event(
        0,
        "queue_start",
        serde_json::json!({ "resource": "sim", "task": "run", "capacity": 8 }),
    );
    event(
        0,
        "slot_acquired",
        slot(1, serde_json::json!({ "waited_ms": 0 })),
    );
    event(2, "sim_leased", leased(1));
    event(
        16,
        "slot_acquired",
        slot(2, serde_json::json!({ "waited_ms": 0, "extra": true })),
    );
    event(18, "sim_leased", leased(2));
    event(143, "item_end", end("A"));
    event(
        143,
        "slot_released",
        slot(1, serde_json::json!({ "held_ms": 143_000 })),
    );
    event(154, "item_end", end("B"));
    event(
        154,
        "slot_released",
        slot(2, serde_json::json!({ "held_ms": 138_000 })),
    );
    let home = Home::with_events("2026-11-01", &text);
    let v = home.json(&["simulate", "--arrivals", "--since", NOV1]);
    assert_eq!(v["tasks"]["count"], 1, "one task on two simulators");
    assert_eq!(v["devices"]["Krill/default"], 2);
    let calibration = &v["calibration"];
    assert_eq!(calibration["measured_held_ms"], 281_000);
    assert_eq!(calibration["modelled_held_ms"], 281_000);
    assert_eq!(calibration["error"], 0.0);
    // Replayed, it spreads again and takes as long as it did.
    let several = &v["settings"][0]["several_tests"];
    assert_eq!(several["total_ms"], 154_000, "{v:#}");
}
