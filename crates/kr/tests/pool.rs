//! `kr pool` against recorded simctl outputs (KR_REPLAY).
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use kr_exec::Recording;

const PROJECT: &str = r#"
[project]
name = "Krill"

[simulators]
runtime = "iOS 18.6"

[simulators.devices.default]
device_type = "iPhone 16 Pro"
count = 3

[simulators.devices.iPad]
device_type = "iPad Pro 13-inch (M4) (16GB)"
"#;

const RECORDED_UDID: &str = "2A3B86EB-E206-4C43-9C35-0F8124258FB6";
const KRILL_1: &str = "6BFDF46B-1778-4C7E-B901-4E825CB78C4D";

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

struct Repo {
    home: tempfile::TempDir,
}

impl Repo {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("repo/.git")).unwrap();
        std::fs::write(home.path().join("repo/.kr.toml"), PROJECT).unwrap();
        Self { home }
    }

    /// Writes recordings (fixture files, optionally with a UDID or name swapped) for KR_REPLAY.
    fn replay(&self, items: &[(&str, &str, &str)]) -> String {
        let dir = self.home.path().join("replay");
        std::fs::create_dir_all(&dir).unwrap();
        items
            .iter()
            .enumerate()
            .map(|(i, (rel, from, to))| {
                let mut r: Recording = kr_exec::read_recording(&fixture(rel)).unwrap();
                if !from.is_empty() {
                    for a in &mut r.args {
                        *a = a.replace(from, to);
                    }
                }
                let path = dir.join(format!("{i}.json"));
                std::fs::write(&path, serde_json::to_string(&r).unwrap()).unwrap();
                path.display().to_string()
            })
            .collect::<Vec<_>>()
            .join(":")
    }

    fn kr(&self, replay: String) -> Command {
        Command::from_std(self.process(replay))
    }

    fn process(&self, replay: String) -> std::process::Command {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("kr"));
        cmd.env_clear()
            .env("HOME", self.home.path())
            .env("PATH", std::env::var("PATH").unwrap())
            .env("NO_COLOR", "1")
            .env("KR_REPLAY", replay)
            .env("KR_APPLICATIONS", fixture("xcode/apps"))
            .env("KR_RESOURCES__SIM", "1")
            .current_dir(self.home.path().join("repo"));
        cmd
    }
}

#[test]
fn pool_status_lists_pool_devices_only() {
    let repo = Repo::new();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
    ]);
    let out = repo.kr(replay).args(["pool", "--json"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    insta::assert_json_snapshot!(json);
}

#[test]
fn pool_status_lists_what_nobody_leased_but_is_on_or_did_not_shut_down() {
    let repo = Repo::new();
    let sims = repo.home.path().join(".local/state/kr/sims");
    std::fs::create_dir_all(&sims).unwrap();
    let lease = r#"{"device":"Krill-Verify-1","project":"Krill","task":"ui test","pid":1000000,
        "hold_id":7,"started":"2026-12-26T00:00:00Z"}"#;
    std::fs::write(sims.join(format!("{KRILL_1}.json")), lease).unwrap();
    std::fs::write(sims.join(format!("{KRILL_1}.failed")), "timed out").unwrap();
    let run = |args: &[&str]| {
        let replay = repo.replay(&[
            ("simctl/list-runtimes.json", "", ""),
            ("simctl/list-devices-booted.json", "", ""),
        ]);
        let out = repo.kr(replay).args(args).output().unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    let text = run(&["pool", "status"]);
    let (_, listed) = text.split_once("not leased, but not shut down:\n").unwrap();
    let lines: Vec<&str> = listed.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    let krill = format!("  Krill-Verify-1 (iOS-18-6, {KRILL_1}) · Shutdown: left on by `ui test`");
    assert!(lines[0].starts_with(&krill), "{text}");
    assert!(lines[0].contains("did not shut down when kr asked it to at 20"));
    // Outside this pool.
    let other = "KrTest-Verify-1 (iOS-18-6, 2A3B86EB-E206-4C43-9C35-0F8124258FB6) · Booted: not started by kr, which leaves it alone";
    assert_eq!(lines[1].trim(), other);

    let json: serde_json::Value = serde_json::from_str(&run(&["pool", "--json"])).unwrap();
    let found = &json["not_shut_down"];
    assert_eq!(found[0]["left_by"]["task"], "ui test");
    assert!(found[0]["shutdown_failed"].is_string());
    assert_eq!(
        (&found[1]["name"], &found[1]["left_by"]),
        (&"KrTest-Verify-1".into(), &serde_json::Value::Null)
    );
}

#[test]
fn pool_list_is_pool_status() {
    let repo = Repo::new();
    let run = |args: &[&str]| {
        let replay = repo.replay(&[
            ("simctl/list-runtimes.json", "", ""),
            ("simctl/list-devices.json", "", ""),
        ]);
        let out = repo.kr(replay).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    for flag in [&[][..], &["--json"]] {
        let (status, _) = run(&[&["pool", "status"][..], flag].concat());
        let (list, hint) = run(&[&["pool", "list"][..], flag].concat());
        assert_eq!(list, status);
        assert!(
            hint.contains("`kr pool list` is `kr pool status`"),
            "{hint}"
        );
    }
}

#[test]
fn pool_sync_creates_the_missing_device() {
    let repo = Repo::new();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
        ("simctl/create.json", "KrTest-Verify-2", "Krill-Verify-3"),
    ]);
    let out = repo.kr(replay).args(["pool", "sync"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    insta::assert_snapshot!(String::from_utf8_lossy(&out.stdout));
}

#[test]
fn pool_lease_runs_the_command_on_a_booted_pool_device() {
    let repo = Repo::new();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
        (
            "simctl/shutdown-already-shutdown.json",
            RECORDED_UDID,
            KRILL_1,
        ),
        ("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
        ("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
    ]);
    let out = repo
        .kr(replay)
        .args([
            "pool",
            "lease",
            "--",
            "sh",
            "-c",
            "echo $KR_SIM_NAME $KR_SIM_UDID; exit 3",
        ])
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!("Krill-Verify-1 {KRILL_1}\n")
    );

    let events = std::fs::read_dir(repo.home.path().join(".local/state/kr/events")).unwrap();
    let text: String = events
        .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();
    let types: Vec<String> = text
        .lines()
        .map(|l| {
            serde_json::from_str::<serde_json::Value>(l).unwrap()["type"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(
        types,
        [
            "queue_start",
            "slot_acquired",
            "sim_leased",
            "sim_released",
            "slot_released"
        ]
    );
}

#[test]
fn pool_lease_without_a_task_queues_a_command_longer_than_a_file_name() {
    let repo = Repo::new();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
        (
            "simctl/shutdown-already-shutdown.json",
            RECORDED_UDID,
            KRILL_1,
        ),
        ("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
        ("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
    ]);
    let only_testing: Vec<String> = (0..40)
        .map(|i| format!("-only-testing:KrillUITests/LongScenarioSuite/testCase{i}"))
        .collect();
    let mut args = vec!["pool", "lease", "--", "sh", "-c", "exit 0", "sh"];
    args.extend(only_testing.iter().map(String::as_str));
    let out = repo.kr(replay).args(&args).output().unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A kind whose runtime this Mac does not have (iOS 17.5 is not in the recording).
const MINIMUM: &str = r#"
[simulators.devices.Minimum]
device_type = "iPhone 16 Pro"
runtime = "iOS 17.5"
"#;

impl Repo {
    fn with_minimum() -> Self {
        let repo = Self::new();
        std::fs::write(
            repo.home.path().join("repo/.kr.toml"),
            format!("{PROJECT}{MINIMUM}"),
        )
        .unwrap();
        repo
    }
}

#[test]
fn pool_sync_fails_when_any_kind_has_no_runtime() {
    let repo = Repo::with_minimum();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
        ("simctl/create.json", "KrTest-Verify-2", "Krill-Verify-3"),
    ]);
    let out = repo
        .kr(replay)
        .args(["pool", "sync", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        json["problems"],
        serde_json::json!([
            "Krill-Verify-Minimum-1: runtime iOS 17.5 is not installed (see `kr doctor`)"
        ])
    );
}

#[test]
fn pool_sync_kind_creates_and_reports_only_those_kinds() {
    let repo = Repo::with_minimum();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
        ("simctl/create.json", "KrTest-Verify-2", "Krill-Verify-3"),
    ]);
    let out = repo
        .kr(replay)
        .args([
            "pool", "sync", "--kind", "default", "--kind", "iPad", "--json",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["kinds"], serde_json::json!(["default", "iPad"]));
    assert_eq!(json["created"], serde_json::json!(["Krill-Verify-3"]));
    assert_eq!(json["problems"], serde_json::json!([]));
    let existing = json["existing"].to_string();
    assert!(!existing.contains("Minimum"), "{existing}");

    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
    ]);
    let out = repo
        .kr(replay)
        .args(["pool", "sync", "--kind", "iPad"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("pool Krill (iPad): 0 created, 1 already there"),
        "{text}"
    );
}

#[test]
fn pool_sync_of_an_unknown_kind_explains_the_kinds() {
    let repo = Repo::new();
    for json in [false, true] {
        let replay = repo.replay(&[]);
        let mut args = vec!["pool", "sync", "--kind", "default", "--kind", "watch"];
        if json {
            args.push("--json");
        }
        let out = repo.kr(replay).args(&args).output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            all.contains("no simulator kind `watch`") && all.contains("default, iPad"),
            "{all}"
        );
    }
}

#[test]
fn pool_lease_of_an_unknown_kind_explains_the_kinds() {
    let repo = Repo::new();
    let replay = repo.replay(&[]);
    let out = repo
        .kr(replay)
        .args(["pool", "lease", "--kind", "watch", "--", "true"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("no simulator kind `watch`") && err.contains("default, iPad"),
        "{err}"
    );
}

#[test]
fn pool_lease_selects_a_free_device_by_name_or_udid() {
    const SECOND: &str = "DF280713-8C80-4056-8737-4E3B90B6B933";
    for (flag, value) in [("--name", "Krill-Verify-2"), ("--udid", SECOND)] {
        let repo = Repo::new();
        let replay = repo.replay(&[
            ("simctl/list-runtimes.json", "", ""),
            ("simctl/list-devices.json", "", ""),
            ("simctl/shutdown.json", RECORDED_UDID, SECOND),
            ("simctl/bootstatus.json", RECORDED_UDID, SECOND),
            ("simctl/shutdown.json", RECORDED_UDID, SECOND),
        ]);
        let out = repo
            .kr(replay)
            .args([
                "pool",
                "lease",
                flag,
                value,
                "--",
                "sh",
                "-c",
                "echo $KR_SIM_NAME $KR_SIM_UDID",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            format!("Krill-Verify-2 {SECOND}\n")
        );
    }
}

/// A child that fails shows only as a timeout here, so say what the children said.
impl Drop for Repo {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        for entry in std::fs::read_dir(self.home.path().join("repo"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = entry.path();
            if path.extension().is_some_and(|x| x == "log") {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                eprintln!("--- {}\n{text}", path.display());
            }
        }
    }
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let start = std::time::Instant::now();
    while !ready() {
        assert!(
            start.elapsed().as_secs() < 60,
            "timed out waiting for lease"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

struct Child(std::process::Child);

impl Drop for Child {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_some() {
            return;
        }
        // Let kr forward termination to its command group before forcing exit.
        unsafe {
            libc::kill(self.0.id() as i32, libc::SIGTERM);
        }
        for _ in 0..100 {
            if self.0.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn pool_lease_waits_for_the_selected_device_and_queue_names_it() {
    for (flag, value, capacity) in [("--name", "Krill-Verify-1", "1"), ("--udid", KRILL_1, "2")] {
        let repo = Repo::new();
        let replay = repo.replay(&[
            ("simctl/list-runtimes.json", "", ""),
            ("simctl/list-devices.json", "", ""),
            (
                "simctl/shutdown-already-shutdown.json",
                RECORDED_UDID,
                KRILL_1,
            ),
            ("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
            ("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
        ]);
        let root = repo.home.path().join("repo");
        let mut owner = Child(
            repo.process(replay.clone()).env("KR_RESOURCES__SIM", capacity)
                .args(["pool", "lease", "--task", "current-owner", "--", "sh", "-c",
                    "touch ready; n=0; while [ ! -f release ] && [ $n -lt 400 ]; do sleep 0.05; n=$((n+1)); done"])
                .spawn().unwrap(),
        );
        wait_until(|| root.join("ready").exists());
        let stderr_path = root.join("waiting.log");
        let mut command = repo.process(replay.clone());
        command.env("KR_RESOURCES__SIM", capacity);
        if flag == "--udid" {
            command.arg("--json");
        }
        let mut waiter = Child(
            command
                .args([
                    "pool",
                    "lease",
                    flag,
                    value,
                    "--task",
                    "target-waiter",
                    "--",
                    "sh",
                    "-c",
                    "echo $KR_SIM_NAME $KR_SIM_UDID > selected",
                ])
                .stderr(std::fs::File::create(&stderr_path).unwrap())
                .spawn()
                .unwrap(),
        );
        wait_until(|| {
            // Stderr is unbuffered, so a notice arrives in pieces: wait for the whole line.
            let text = std::fs::read_to_string(&stderr_path).unwrap();
            text.contains("current-owner") && text.ends_with('\n')
        });
        assert!(
            !root.join("selected").exists(),
            "must not take another free device"
        );
        assert!(waiter.0.try_wait().unwrap().is_none());
        let stderr = std::fs::read_to_string(&stderr_path).unwrap();
        assert!(
            stderr.contains("Krill-Verify-1") && stderr.contains(KRILL_1),
            "{stderr}"
        );
        if flag == "--udid" {
            let notice: serde_json::Value = stderr
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .find(|v| v["waiting"] == "pool_device")
                .unwrap();
            assert_eq!(notice["holder"]["task"], "current-owner");
            assert_eq!(
                notice["selection"],
                serde_json::json!({"by": "udid", "value": KRILL_1})
            );
        }
        let out = repo
            .kr(replay.clone())
            .env("KR_RESOURCES__SIM", capacity)
            .args(["queue", "sim", "--json"])
            .output()
            .unwrap();
        assert!(out.status.success());
        let queue: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        wait_until(|| {
            let out = repo
                .kr(replay.clone())
                .env("KR_RESOURCES__SIM", capacity)
                .args(["queue", "sim", "--json"])
                .output()
                .unwrap();
            let queue: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            ["holders", "waiters", "device_waiters"]
                .into_iter()
                .flat_map(|key| queue["resources"][0][key].as_array().unwrap())
                .any(|h| {
                    let task = h["task"].as_str().unwrap();
                    task.contains("target-waiter")
                        && task.contains("Krill-Verify-1")
                        && task.contains(KRILL_1)
                })
        });
        assert_eq!(
            queue["resources"][0]["capacity"],
            capacity.parse::<u32>().unwrap()
        );
        std::fs::write(root.join("release"), "").unwrap();
        wait_until(|| owner.0.try_wait().unwrap().is_some());
        wait_until(|| waiter.0.try_wait().unwrap().is_some());
        assert!(owner.0.wait().unwrap().success());
        assert!(waiter.0.wait().unwrap().success(), "{stderr}");
        assert_eq!(
            std::fs::read_to_string(root.join("selected")).unwrap(),
            format!("Krill-Verify-1 {KRILL_1}\n")
        );
    }
}

#[test]
fn pool_lease_help_explains_exact_device_selection() {
    let repo = Repo::new();
    let out = repo
        .kr(repo.replay(&[]))
        .args(["pool", "lease", "--help"])
        .output()
        .unwrap();
    assert!(out.status.success());
    insta::assert_snapshot!(String::from_utf8_lossy(&out.stdout));
}

#[test]
fn pool_lease_rejects_devices_outside_the_project_pool_before_queueing() {
    for (flag, value) in [
        ("--name", "iPhone 16 Pro"),
        ("--name", "Other-Verify-1"),
        ("--udid", "D4B96787-C994-476B-9379-6D1BFD205DAC"),
        ("--udid", "unknown"),
    ] {
        let repo = Repo::new();
        let replay = repo.replay(&[
            ("simctl/list-runtimes.json", "", ""),
            ("simctl/list-devices.json", "", ""),
        ]);
        let out = repo
            .kr(replay)
            .args(["pool", "lease", flag, value, "--", "true"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains(value) && err.contains("kr pool status"),
            "{err}"
        );
        assert!(!repo.home.path().join(".local/state/kr/resources").exists());
    }
}

#[test]
fn pool_lease_selectors_are_mutually_exclusive() {
    for args in [
        vec!["--name", "Krill-Verify-1", "--udid", KRILL_1],
        vec!["--name", "Krill-Verify-1", "--kind", "default"],
        vec!["--udid", KRILL_1, "--kind", "default"],
    ] {
        let repo = Repo::new();
        let out = repo
            .kr(repo.replay(&[]))
            .args(["pool", "lease"])
            .args(args)
            .args(["--", "true"])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains("cannot be used with"));
    }
}

#[test]
fn pool_lease_json_notices_and_events_record_the_selection() {
    for (flag, value, by) in [
        ("--name", "Krill-Verify-1", "name"),
        ("--udid", KRILL_1, "udid"),
        ("--kind", "default", "kind"),
    ] {
        let repo = Repo::new();
        let replay = repo.replay(&[
            ("simctl/list-runtimes.json", "", ""),
            ("simctl/list-devices.json", "", ""),
            (
                "simctl/shutdown-already-shutdown.json",
                RECORDED_UDID,
                KRILL_1,
            ),
            ("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
            ("simctl/shutdown.json", RECORDED_UDID, KRILL_1),
        ]);
        let out = repo
            .kr(replay)
            .args([
                "pool",
                "lease",
                "--json",
                flag,
                value,
                "--",
                "sh",
                "-c",
                "echo child-output; exit 3",
            ])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"child-output\n");
        let notices: Vec<serde_json::Value> = String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .filter(|v: &serde_json::Value| v["type"] == "sim_leased")
            .collect();
        assert_eq!(notices.len(), 1, "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(
            notices[0]["selection"],
            serde_json::json!({"by": by, "value": value})
        );
        assert_eq!(notices[0]["device"], "Krill-Verify-1");
        assert_eq!(notices[0]["udid"], KRILL_1);
        let text: String = std::fs::read_dir(repo.home.path().join(".local/state/kr/events"))
            .unwrap()
            .map(|e| std::fs::read_to_string(e.unwrap().path()).unwrap())
            .collect();
        let events: Vec<serde_json::Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|v: &serde_json::Value| {
                matches!(v["type"].as_str(), Some("sim_leased" | "sim_released"))
            })
            .collect();
        assert_eq!(events.len(), 2);
        for event in events {
            assert_eq!(
                event["fields"]["selection"],
                serde_json::json!({"by": by, "value": value})
            );
        }
    }
}

const IPAD_1: &str = "5673C3CE-3081-49C9-8405-1FA321F3607E";

impl Repo {
    /// Recordings for one lease of `udid`.
    fn lease_replay(&self, udid: &str) -> String {
        self.replay(&[
            ("simctl/list-runtimes.json", "", ""),
            ("simctl/list-devices.json", "", ""),
            ("simctl/shutdown-already-shutdown.json", RECORDED_UDID, udid),
            ("simctl/bootstatus.json", RECORDED_UDID, udid),
            ("simctl/shutdown.json", RECORDED_UDID, udid),
        ])
    }

    /// Starts `kr pool lease <args> --task <task>` whose command writes `<task>.ready`
    /// with the device's name and waits for `<task>.release`. Its stderr goes to
    /// `<task>.log`.
    fn spawn_lease(&self, udid: &str, capacity: &str, task: &str, args: &[&str]) -> Child {
        let root = self.home.path().join("repo");
        let command = format!(
            "echo $KR_SIM_NAME > {task}.tmp; mv {task}.tmp {task}.ready; n=0; while [ ! -f {task}.release ] && [ $n -lt 1200 ]; do sleep 0.05; n=$((n+1)); done"
        );
        Child(
            self.process(self.lease_replay(udid))
                .env("KR_RESOURCES__SIM", capacity)
                .args(["pool", "lease", "--task", task])
                .args(args)
                .args(["--", "sh", "-c", &command])
                .stderr(std::fs::File::create(root.join(format!("{task}.log"))).unwrap())
                .spawn()
                .unwrap(),
        )
    }

    fn file(&self, name: &str) -> PathBuf {
        self.home.path().join("repo").join(name)
    }

    fn ready(&self, task: &str) -> bool {
        self.file(&format!("{task}.ready")).exists()
    }

    fn release(&self, task: &str) {
        std::fs::write(self.file(&format!("{task}.release")), "").unwrap();
    }

    fn log(&self, task: &str) -> String {
        std::fs::read_to_string(self.file(&format!("{task}.log"))).unwrap()
    }

    fn output(&self, capacity: &str, args: &[&str]) -> String {
        let out = self
            .kr(self.replay(&[]))
            .env("KR_RESOURCES__SIM", capacity)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn sim_queue(&self, capacity: &str) -> serde_json::Value {
        let out = self.output(capacity, &["queue", "sim", "--json"]);
        serde_json::from_str::<serde_json::Value>(&out).unwrap()["resources"][0].clone()
    }

    fn events(&self) -> Vec<serde_json::Value> {
        let Ok(dir) = std::fs::read_dir(self.home.path().join(".local/state/kr/events")) else {
            return Vec::new();
        };
        dir.flat_map(|e| {
            std::fs::read_to_string(e.unwrap().path())
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
    }

    /// The fields of the events of `kind` of `task`.
    fn fields(&self, kind: &str, task: &str) -> Vec<serde_json::Value> {
        self.events()
            .into_iter()
            .filter(|e| e["type"] == kind && e["fields"]["task"] == task)
            .map(|e| e["fields"].clone())
            .collect()
    }
}

fn ends(child: &mut Child) {
    wait_until(|| child.0.try_wait().unwrap().is_some());
    assert!(child.0.wait().unwrap().success());
}

#[test]
fn a_wait_for_a_kind_is_announced_shown_and_recorded_apart_from_the_boot() {
    let repo = Repo::new();
    let mut owner = repo.spawn_lease(IPAD_1, "2", "owner", &["--kind", "iPad"]);
    wait_until(|| repo.ready("owner"));
    let mut waiter = repo.spawn_lease(IPAD_1, "2", "waiter", &["--kind", "iPad"]);
    wait_until(|| {
        let log = repo.log("waiter");
        log.contains("waiting for a `iPad`") && log.ends_with('\n')
    });
    let log = repo.log("waiter");
    assert!(log.contains("Krill-Verify-iPad-1 by owner"), "{log}");

    let waiters = || {
        repo.sim_queue("2")["device_waiters"]
            .as_array()
            .unwrap()
            .clone()
    };
    wait_until(|| !waiters().is_empty());
    let waiting = waiters();
    assert_eq!(waiting.len(), 1, "the owner has its device: {waiting:?}");
    assert_eq!(waiting[0]["task"], "waiter");
    assert_eq!(waiting[0]["kind"], "iPad");
    assert!(waiting[0]["device"].is_null(), "{waiting:?}");
    assert!(waiting[0]["waited_seconds"].is_u64(), "{waiting:?}");
    let human = repo.output("2", &["queue", "sim"]);
    assert!(
        human.contains(", 1 waiting for a device")
            && human.contains("waiting for a device: Krill · waiter")
            && human.contains("any `iPad` device"),
        "{human}"
    );

    std::thread::sleep(std::time::Duration::from_millis(500));
    repo.release("owner");
    ends(&mut owner);
    wait_until(|| repo.ready("waiter"));
    assert!(waiters().is_empty());
    repo.release("waiter");
    ends(&mut waiter);

    assert!(repo.fields("device_wait", "owner").is_empty());
    let owner = &repo.fields("sim_leased", "owner")[0];
    assert_eq!(owner["device_wait_ms"], 0);
    let started = repo.fields("device_wait", "waiter");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["kind"], "iPad");
    assert_eq!(started[0]["candidates"], 1);
    let leased = &repo.fields("sim_leased", "waiter")[0];
    let (wait, boot) = (
        leased["device_wait_ms"].as_u64().unwrap(),
        leased["boot_ms"].as_u64().unwrap(),
    );
    assert!(wait >= 500, "{leased}");
    assert!(boot < wait, "{leased}");

    let report = repo.output("2", &["report", "--json"]);
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(report["time"]["device_wait_ms"], wait, "{report}");
    assert!(
        report["time"]["queued_ms"].as_u64().unwrap() >= wait,
        "{report}"
    );
}

#[test]
fn a_waiter_killed_while_it_waits_for_a_device_leaves_a_record() {
    let repo = Repo::new();
    let mut owner = repo.spawn_lease(IPAD_1, "2", "owner", &["--kind", "iPad"]);
    wait_until(|| repo.ready("owner"));
    let mut waiter = repo.spawn_lease(IPAD_1, "2", "waiter", &["--name", "Krill-Verify-iPad-1"]);
    let recorded = || {
        repo.events()
            .into_iter()
            .find(|e| e["type"] == "device_wait" && e["fields"]["device"] == "Krill-Verify-iPad-1")
    };
    wait_until(|| recorded().is_some());
    waiter.0.kill().unwrap();
    waiter.0.wait().unwrap();
    // Neither the slot nor the wait of the dead kr is shown.
    let queue = repo.sim_queue("2");
    assert_eq!(queue["holders"].as_array().unwrap().len(), 1, "{queue}");
    assert_eq!(queue["device_waiters"], serde_json::json!([]), "{queue}");
    repo.release("owner");
    ends(&mut owner);
    let report = repo.output("2", &["report", "--json"]);
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    let kinds = report["device_waits"]["kinds"].as_array().unwrap();
    let exact = kinds.iter().find(|k| k["device"].is_string()).unwrap();
    assert_eq!(exact["unfinished"], 1, "{report}");
}

const KRILL_2: &str = "DF280713-8C80-4056-8737-4E3B90B6B933";

impl Repo {
    /// Rewrites the default kind's `count`, as in a worktree on an older branch.
    fn with_count(self, count: u32) -> Self {
        let text = PROJECT.replace("count = 3", &format!("count = {count}"));
        std::fs::write(self.file(".kr.toml"), text).unwrap();
        self
    }

    fn tasks(&self, capacity: &str, list: &str) -> Vec<String> {
        self.sim_queue(capacity)[list]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["task"].as_str().unwrap().to_owned())
            .collect()
    }

    fn state(&self) -> PathBuf {
        self.home.path().join(".local/state/kr")
    }
}

#[test]
fn a_task_waiting_for_a_device_leaves_the_slot_to_others() {
    let repo = Repo::new();
    let mut owner = repo.spawn_lease(IPAD_1, "2", "owner", &["--kind", "iPad"]);
    wait_until(|| repo.ready("owner"));
    let mut waiter = repo.spawn_lease(IPAD_1, "2", "waiter", &["--kind", "iPad"]);
    wait_until(|| repo.tasks("2", "device_waiters") == ["waiter"]);
    assert_eq!(repo.tasks("2", "holders"), ["owner"]);
    // The second slot goes to a task that came later and has a device.
    let mut other = repo.spawn_lease(KRILL_1, "2", "other", &[]);
    wait_until(|| repo.ready("other"));
    assert_eq!(repo.tasks("2", "device_waiters"), ["waiter"]);
    assert!(!repo.ready("waiter"));
    // The device is free, the slots are not: the waiter is first in line for the next.
    let mut fourth = repo.spawn_lease(KRILL_2, "2", "fourth", &[]);
    wait_until(|| repo.tasks("2", "waiters") == ["fourth"]);
    repo.release("owner");
    ends(&mut owner);
    wait_until(|| repo.ready("waiter"));
    assert!(!repo.ready("fourth"));
    repo.release("waiter");
    ends(&mut waiter);
    wait_until(|| repo.ready("fourth"));
    for (task, child) in [("other", &mut other), ("fourth", &mut fourth)] {
        repo.release(task);
        ends(child);
    }
    let acquired = &repo.fields("slot_acquired", "waiter")[0];
    assert!(
        acquired["device_wait_ms"].as_u64().unwrap() > 0,
        "{acquired}"
    );
    assert!(
        acquired["waited_ms"].as_u64() >= acquired["device_wait_ms"].as_u64(),
        "{acquired}"
    );
}

#[test]
fn a_lease_by_kind_uses_devices_beyond_an_older_count_but_a_name_waits() {
    let repo = Repo::new().with_count(1);
    let mut owner = repo.spawn_lease(KRILL_1, "3", "owner", &[]);
    wait_until(|| repo.ready("owner"));
    let mut named = repo.spawn_lease(KRILL_1, "3", "named", &["--name", "Krill-Verify-1"]);
    wait_until(|| repo.tasks("3", "device_waiters").len() == 1);
    let mut second = repo.spawn_lease(KRILL_2, "3", "second", &[]);
    wait_until(|| repo.ready("second"));
    let name = std::fs::read_to_string(repo.file("second.ready")).unwrap();
    assert_eq!(name, "Krill-Verify-2\n");
    assert!(!repo.ready("named"));
    for (task, child) in [
        ("owner", &mut owner),
        ("named", &mut named),
        ("second", &mut second),
    ] {
        wait_until(|| repo.ready(task));
        repo.release(task);
        ends(child);
    }
    assert_eq!(repo.fields("sim_leased", "second")[0]["candidates"], 2);

    // `kr pool sync` still makes what `count` says: nothing to create here.
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
    ]);
    let out = repo
        .kr(replay)
        .args(["pool", "sync", "--json"])
        .output()
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        json["existing"],
        serde_json::json!(["Krill-Verify-1", "Krill-Verify-iPad-1"])
    );
}

#[test]
fn tasks_waiting_for_the_same_device_get_it_in_the_order_they_came() {
    let repo = Repo::new();
    let mut running = repo.spawn_lease(IPAD_1, "2", "t0", &["--kind", "iPad"]);
    wait_until(|| repo.ready("t0"));
    let mut waiting = Vec::new();
    for i in 1..4 {
        let task = format!("t{i}");
        // By kind and by name wait in one line.
        let args = [["--kind", "iPad"], ["--name", "Krill-Verify-iPad-1"]][i % 2];
        waiting.push(repo.spawn_lease(IPAD_1, "2", &task, &args));
        wait_until(|| repo.tasks("2", "device_waiters").len() == i);
    }
    for (i, mut next) in waiting.into_iter().enumerate() {
        repo.release(&format!("t{i}"));
        ends(&mut running);
        wait_until(|| repo.ready(&format!("t{}", i + 1)));
        for later in i + 2..4 {
            assert!(!repo.ready(&format!("t{later}")), "t{later} came later");
        }
        std::mem::swap(&mut running, &mut next);
    }
    repo.release("t3");
    ends(&mut running);
}

#[test]
fn killed_waiters_and_holders_leave_no_lock_behind() {
    let repo = Repo::new();
    let mut owner = repo.spawn_lease(IPAD_1, "2", "owner", &["--kind", "iPad"]);
    wait_until(|| repo.ready("owner"));
    let mut dead = repo.spawn_lease(IPAD_1, "2", "dead", &["--kind", "iPad"]);
    wait_until(|| repo.tasks("2", "device_waiters") == ["dead"]);
    let mut waiter = repo.spawn_lease(IPAD_1, "2", "waiter", &["--kind", "iPad"]);
    wait_until(|| repo.tasks("2", "device_waiters") == ["dead", "waiter"]);
    // SIGKILL: kr cannot clean up. The first in line is gone, so is its claim.
    dead.0.kill().unwrap();
    dead.0.wait().unwrap();
    wait_until(|| repo.tasks("2", "device_waiters") == ["waiter"]);
    owner.0.kill().unwrap();
    owner.0.wait().unwrap();
    repo.release("owner"); // its command, which outlives kr
    wait_until(|| repo.ready("waiter"));
    repo.release("waiter");
    ends(&mut waiter);
    let queue = repo.sim_queue("2");
    for list in ["holders", "waiters", "device_waiters"] {
        assert_eq!(queue[list], serde_json::json!([]), "{queue}");
    }
    let locks = kr_sim::DeviceLocks::new(kr_sim::locks_dir(&repo.state()));
    assert!(locks.is_free(IPAD_1));
}

#[test]
fn a_killed_kr_keeps_its_slot_and_its_device_until_its_command_is_gone() {
    // The next one lacks the slot or, with a second slot, only the device.
    for (capacity, what) in [("1", "sim slot 1"), ("2", "Krill-Verify-iPad-1")] {
        let repo = Repo::new();
        let mut owner = repo.spawn_lease(IPAD_1, capacity, "owner", &["--kind", "iPad"]);
        wait_until(|| repo.ready("owner"));
        owner.0.kill().unwrap();
        owner.0.wait().unwrap();
        let mut next = repo.spawn_lease(IPAD_1, capacity, "next", &["--kind", "iPad"]);
        wait_until(|| !repo.fields("slot_orphaned", "owner").is_empty());
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(!repo.ready("next"), "{}", repo.log("next"));

        repo.release("owner"); // its command, which is all there is left
        let ended = std::time::Instant::now();
        wait_until(|| repo.ready("next"));
        let after = ended.elapsed();
        assert!(after < std::time::Duration::from_secs(10), "{after:?}");
        repo.release("next");
        ends(&mut next);

        let told = format!(
            "{what}: the kr of `owner` is gone, so nobody gets its result, but its command still runs\nto see what it is and how to end it: kr queue sim\n"
        );
        let log = repo.log("next");
        assert_eq!(log.matches(&told).count(), 1, "{log}");
        let orphaned = repo.fields("slot_orphaned", "owner");
        assert_eq!(orphaned.len(), 1, "{orphaned:?}");
        assert_eq!(orphaned[0]["waiter"], "next");
        assert_eq!(orphaned[0]["resource"], "sim");
        // What `next` took over: that slot, and a device that nobody had shut down.
        let left = repo.fields("slot_left", "owner");
        let of = |key: &str| left.iter().find(|l| l[key].is_string() || l[key].is_u64());
        let (slot, device) = (of("slot").unwrap(), of("udid").unwrap());
        assert_eq!((left.len(), &device["udid"]), (2, &IPAD_1.into()));
        let same = if capacity == "1" { slot } else { device };
        assert_eq!(same["hold_id"], orphaned[0]["hold_id"]);
        assert_eq!(repo.sim_queue(capacity)["holders"], serde_json::json!([]));
    }
}

/// kr 0.1.8 or older takes a slot first and holds it while it waits for a device. It
/// reads `queue/` only.
#[test]
fn an_older_kr_that_holds_a_slot_while_it_waits_does_not_deadlock_with_a_new_one() {
    let repo = Repo::new();
    let mut owner = repo.spawn_lease(IPAD_1, "2", "owner", &["--kind", "iPad"]);
    wait_until(|| repo.ready("owner"));
    let mut new = repo.spawn_lease(IPAD_1, "2", "new", &["--kind", "iPad"]);
    wait_until(|| repo.tasks("2", "device_waiters") == ["new"]);

    let pool = kr_resource::Pool::new(repo.state().join("resources"));
    let old = kr_resource::Holder {
        project: Some("Krill".into()),
        task: "old".into(),
        pid: std::process::id(),
        child_pid: None,
        hold_id: None,
        started: jiff::Timestamp::now(),
        worktree: None,
        limits: None,
        progress: None,
        wants: None,
    };
    let ticket = pool.enqueue(kr_resource::Resource::Sim, &old).unwrap();
    let slot = ticket.try_acquire(2).unwrap();
    assert!(slot.is_some(), "the waiter aside is not ahead of it");
    drop(ticket);
    let sims = kr_sim::locks_dir(&repo.state());
    let lock = std::fs::File::open(sims.join(format!("{IPAD_1}.lock"))).unwrap();
    repo.release("owner");
    ends(&mut owner);
    // Both get the device, whoever is faster.
    wait_until(|| {
        repo.release("new");
        lock.try_lock().is_ok()
    });
    lock.unlock().unwrap();
    drop(slot);
    ends(&mut new);
}

#[test]
fn many_processes_share_slots_and_devices_without_clashes_or_losers() {
    const PROCESSES: usize = 14;
    const CAPACITY: &str = "2";
    let repo = Repo::new().with_count(1);
    let devices = [KRILL_1, KRILL_2, IPAD_1];
    let boots = |u| {
        [
            ("simctl/shutdown.json", RECORDED_UDID, u),
            ("simctl/bootstatus.json", RECORDED_UDID, u),
            ("simctl/shutdown.json", RECORDED_UDID, u),
        ]
    };
    let mut recordings = vec![
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
    ];
    recordings.extend(devices.into_iter().flat_map(boots));
    let replay = repo.replay(&recordings);
    // A device or a third slot in use twice at a time leaves a `clash` line.
    let command = "mkdir dev-$KR_SIM_NAME || echo device >> clash; touch run-$$; \
        [ $(ls -d run-* | wc -l) -le 2 ] || echo slots >> clash; sleep 0.1; \
        rm run-$$; rmdir dev-$KR_SIM_NAME; echo $KR_SIM_NAME >> done";
    let mut children: Vec<Child> = (0..PROCESSES)
        .map(|i| {
            let args: &[&str] = match i % 4 {
                0 => &["--kind", "iPad"],
                1 => &["--name", "Krill-Verify-1"],
                _ => &[],
            };
            Child(
                repo.process(replay.clone())
                    .env("KR_RESOURCES__SIM", CAPACITY)
                    .args(["pool", "lease", "--task", &format!("p{i}")])
                    .args(args)
                    .args(["--", "sh", "-c", command])
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .unwrap(),
            )
        })
        .collect();
    children.iter_mut().for_each(ends);
    assert!(!repo.file("clash").exists());
    let done = std::fs::read_to_string(repo.file("done")).unwrap();
    assert_eq!(done.lines().count(), PROCESSES);
    let queue = repo.sim_queue(CAPACITY);
    for list in ["holders", "waiters", "device_waiters"] {
        assert_eq!(queue[list], serde_json::json!([]), "{queue}");
    }
}

#[test]
fn a_high_load_after_the_slot_gives_the_device_back_with_it() {
    let sysctl = |load: &str| {
        let mut r = kr_exec::read_recording(&fixture("sysctl/m3-imac.json")).unwrap();
        let start = r.stdout.find("vm.loadavg:").unwrap();
        let end = start + r.stdout[start..].find('\n').unwrap();
        let line = format!("vm.loadavg: {{ {load} {load} {load} }}");
        r.stdout.replace_range(start..end, &line);
        r
    };
    let repo = Repo::new();
    let mut replay = repo.lease_replay(KRILL_1);
    // Fine before the queue, high with the slot in hand, fine again both times.
    for (i, load) in ["1.00", "99.00", "1.00", "1.00"].into_iter().enumerate() {
        let path = repo.home.path().join(format!("sysctl-{i}.json"));
        std::fs::write(&path, serde_json::to_string(&sysctl(load)).unwrap()).unwrap();
        replay += &format!(":{}", path.display());
    }
    let out = repo
        .kr(replay)
        .env("KR_LOAD__BLOCK", "true")
        .args(["pool", "lease", "--task", "ui", "--", "sh", "-c", "echo x"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert_eq!(out.stdout, b"x\n");
    assert!(err.contains("giving the slot back"), "{err}");
    let waits = repo.fields("load_wait", "ui");
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0]["after_slot"], true);
    assert_eq!(repo.fields("sim_leased", "ui").len(), 1);
}

/// Recordings for one lease of the iPad, with a 1-minute load per reading.
fn with_loads(repo: &Repo, loads: &[&str]) -> String {
    let mut replay = repo.lease_replay(IPAD_1);
    for (i, load) in loads.iter().enumerate() {
        let mut r = kr_exec::read_recording(&fixture("sysctl/m3-imac.json")).unwrap();
        let start = r.stdout.find("vm.loadavg:").unwrap();
        let end = start + r.stdout[start..].find('\n').unwrap();
        let line = format!("vm.loadavg: {{ {load} {load} {load} }}");
        r.stdout.replace_range(start..end, &line);
        let path = repo.home.path().join(format!("load-{i}.json"));
        std::fs::write(&path, serde_json::to_string(&r).unwrap()).unwrap();
        replay += &format!(":{}", path.display());
    }
    replay
}

/// Leases the iPad for this test, as another task would.
fn hold_ipad(repo: &Repo) -> std::fs::File {
    let sims = kr_sim::locks_dir(&repo.state());
    std::fs::create_dir_all(&sims).unwrap();
    let file = std::fs::File::create(sims.join(format!("{IPAD_1}.lock"))).unwrap();
    file.lock().unwrap();
    file
}

#[test]
fn a_waiter_held_up_by_the_load_lets_others_have_its_device() {
    let repo = Repo::new();
    let ipad = hold_ipad(&repo);
    // Fine when it queues, too high when the device is free.
    let _waiter = Child(
        repo.process(with_loads(&repo, &["1.00", "99.00"]))
            .env("KR_LOAD__BLOCK", "true")
            .args(["pool", "lease", "--task", "waiter", "--kind", "iPad"])
            .args(["--", "touch", "waiter.ready"])
            .spawn()
            .unwrap(),
    );
    wait_until(|| repo.tasks("1", "device_waiters") == ["waiter"]);
    drop(ipad);
    // It came later, but the waiter cannot use the device until the next load reading.
    let mut other = repo.spawn_lease(IPAD_1, "1", "other", &["--kind", "iPad"]);
    wait_until(|| repo.ready("other"));
    assert!(!repo.ready("waiter"));
    repo.release("other");
    ends(&mut other);
}

#[test]
fn a_waiter_held_up_by_the_load_stays_alive_for_its_reservation() {
    let repo = Repo::new();
    let ipad = hold_ipad(&repo);
    // Fine when it queues, too high when the device is free.
    let _waiter = Child(
        repo.process(with_loads(&repo, &["1.00", "99.00"]))
            .env("KR_LOAD__BLOCK", "true")
            .args(["pool", "lease", "--task", "waiter", "--kind", "iPad"])
            .args(["--", "true"])
            .spawn()
            .unwrap(),
    );
    wait_until(|| repo.tasks("1", "device_waiters") == ["waiter"]);
    drop(ipad);
    let idle = || {
        std::fs::read_dir(repo.state().join("resources/sim/aside"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.extension().unwrap() == "idle")
    };
    wait_until(|| idle().is_some());
    let ticket = idle().unwrap();
    let long_ago = std::time::SystemTime::now() - 2 * kr_resource::RESERVATION;
    let file = std::fs::File::options().write(true).open(&ticket).unwrap();
    file.set_modified(long_ago).unwrap();
    // Well before the next load reading.
    let start = std::time::Instant::now();
    wait_until(|| std::fs::metadata(&ticket).unwrap().modified().unwrap() > long_ago);
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
}

#[test]
fn a_waiter_keeps_its_claim_while_it_only_checks_the_load() {
    let repo = Repo::new();
    let ipad = hold_ipad(&repo);
    // The load is fine each time. The second reading, once the device is free, takes a
    // while, so that a claim given up meanwhile would show.
    let replay = with_loads(&repo, &["1.00", "1.00", "1.00"]);
    let slow = repo.home.path().join("load-1.json");
    let mut reading: Recording = kr_exec::read_recording(&slow).unwrap();
    reading.duration_ms = Some(3000);
    std::fs::write(&slow, serde_json::to_string(&reading).unwrap()).unwrap();
    let command = "touch first.ready; while [ ! -f first.release ]; do sleep 0.05; done";
    let mut first = Child(
        repo.process(replay)
            .args(["pool", "lease", "--task", "first", "--kind", "iPad"])
            .args(["--", "sh", "-c", command])
            .spawn()
            .unwrap(),
    );
    wait_until(|| repo.tasks("1", "device_waiters") == ["first"]);
    let mut second = repo.spawn_lease(IPAD_1, "1", "second", &["--kind", "iPad"]);
    wait_until(|| repo.tasks("1", "device_waiters") == ["first", "second"]);
    drop(ipad);
    wait_until(|| repo.ready("first") || repo.ready("second"));
    assert!(repo.ready("first"), "the later waiter took its device");
    repo.release("first");
    ends(&mut first);
    wait_until(|| repo.ready("second"));
    repo.release("second");
    ends(&mut second);
}

#[test]
fn a_stopped_lease_keeps_its_device_until_the_last_of_its_command_is_gone() {
    // ADR 0036. The leader goes at once; the rest ignores SIGTERM, for 40 s at most.
    let repo = Repo::new();
    let script = "(trap '' TERM; for i in $(seq 400); do : > ran-until; sleep 0.1; done) & wait";
    let mut kr = Child(
        repo.process(repo.lease_replay(KRILL_1))
            // As in another kr: 5 s until SIGKILL.
            .env("KR_INNER", "1")
            .args([
                "pool",
                "lease",
                "--name",
                "Krill-Verify-1",
                "--task",
                "mine",
            ])
            .args(["--", "sh", "-c", script])
            .spawn()
            .unwrap(),
    );
    wait_until(|| repo.file("ran-until").exists());
    let stopped = jiff::Timestamp::now();
    // SAFETY: plain kill(2) on the kr this test started.
    unsafe { libc::kill(kr.0.id() as i32, libc::SIGTERM) };
    std::thread::sleep(std::time::Duration::from_secs(2));
    let state = repo.home.path().join(".local/state/kr");
    let locks = kr_sim::DeviceLocks::new(kr_sim::locks_dir(&state));
    assert!(!locks.is_free(KRILL_1));
    wait_until(|| kr.0.try_wait().unwrap().is_some());
    assert_eq!(kr.0.wait().unwrap().code(), Some(128 + libc::SIGTERM));
    assert!(locks.is_free(KRILL_1));

    let ran_until = std::fs::metadata(repo.file("ran-until")).unwrap();
    let ran_until = jiff::Timestamp::try_from(ran_until.modified().unwrap()).unwrap();
    assert!(ran_until.duration_since(stopped).as_secs_f64() > 4.0);
    let events = repo.events();
    let released = |kind: &str| {
        let event = events.iter().find(|e| e["type"] == kind).unwrap();
        event["ts"].as_str().unwrap().parse::<jiff::Timestamp>()
    };
    assert!(released("sim_released").unwrap() > ran_until);
    assert!(released("slot_released").unwrap() > ran_until);
}

#[test]
fn a_lease_whose_device_does_not_shut_down_gives_both_back_and_fails() {
    let repo = Repo::new();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
        (
            "simctl/shutdown-already-shutdown.json",
            RECORDED_UDID,
            KRILL_1,
        ),
        ("simctl/bootstatus.json", RECORDED_UDID, KRILL_1),
        // No recording of the last shutdown, so it fails.
    ]);
    let args = [
        "pool",
        "lease",
        "--name",
        "Krill-Verify-1",
        "--task",
        "mine",
    ];
    let out = repo.kr(replay).args(args).args(["--", "true"]).output();
    let out = out.unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("shutdown"), "{err}");
    let kinds: Vec<_> = repo.events().iter().map(|e| e["type"].clone()).collect();
    assert_eq!(kinds[kinds.len() - 2..], ["sim_released", "slot_released"]);
}

#[test]
fn a_lease_that_cannot_boot_gives_both_back() {
    let repo = Repo::new();
    let replay = repo.replay(&[
        ("simctl/list-runtimes.json", "", ""),
        ("simctl/list-devices.json", "", ""),
        (
            "simctl/shutdown-already-shutdown.json",
            RECORDED_UDID,
            KRILL_1,
        ),
        // No recording of the boot, so it fails.
    ]);
    let args = [
        "pool",
        "lease",
        "--name",
        "Krill-Verify-1",
        "--task",
        "mine",
    ];
    let out = repo.kr(replay).args(args).args(["--", "true"]).output();
    assert_eq!(out.unwrap().status.code(), Some(1));
    let events = repo.events();
    let released = events.iter().find(|e| e["type"] == "slot_released");
    assert!(released.unwrap()["fields"]["exit_code"].is_null());
    let state = repo.home.path().join(".local/state/kr");
    assert!(kr_sim::DeviceLocks::new(kr_sim::locks_dir(&state)).is_free(KRILL_1));
}
