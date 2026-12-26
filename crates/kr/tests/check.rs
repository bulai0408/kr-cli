//! `kr check` on the sample project, replaying a real recorded run (tests/fixtures/check).

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use kr_exec::Recording;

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

struct Sample {
    home: tempfile::TempDir,
}

impl Sample {
    /// A copy of tests/sample's .kr.toml (edited by `edit`) with the recorded build products.
    fn new(edit: impl Fn(String) -> String) -> Self {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let config = std::fs::read_to_string(root().join("tests/sample/.kr.toml")).unwrap();
        std::fs::write(repo.join(".kr.toml"), edit(config)).unwrap();
        copy_dir(
            &root().join("tests/fixtures/xcode/products"),
            &repo.join("build/kr/DerivedData/Build/Products"),
        );
        Self { home }
    }

    fn check(&self, recording: &str, args: &[&str]) -> (Option<i32>, String) {
        let dir = root().join("tests/fixtures/check").join(recording);
        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path().display().to_string())
            .collect();
        files.sort();
        self.check_files(files, args)
    }

    /// Like [`Sample::check`], with every call of a recording edited (and possibly
    /// repeated) by `edit` first.
    fn check_edited(
        &self,
        recording: &str,
        args: &[&str],
        edit: impl Fn(Recording) -> Vec<Recording>,
    ) -> (Option<i32>, String) {
        self.check_files(self.edited(recording, edit), args)
    }

    fn edited(&self, recording: &str, edit: impl Fn(Recording) -> Vec<Recording>) -> Vec<String> {
        let dir = root().join("tests/fixtures/check").join(recording);
        let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        paths.sort();
        let edited = self.home.path().join("recordings");
        std::fs::create_dir_all(&edited).unwrap();
        let mut files = Vec::new();
        for path in paths {
            for rec in edit(kr_exec::read_recording(&path).unwrap()) {
                let file = edited.join(format!("{:03}.json", files.len()));
                std::fs::write(&file, serde_json::to_string(&rec).unwrap()).unwrap();
                files.push(file.display().to_string());
            }
        }
        files
    }

    fn state(&self) -> PathBuf {
        self.home.path().join(".local/state/kr")
    }

    fn check_files(&self, files: Vec<String>, args: &[&str]) -> (Option<i32>, String) {
        let args = [&["check"], args].concat();
        let out = Command::from_std(self.kr(&files, &args)).output().unwrap();
        let canonical = self.home.path().canonicalize().unwrap();
        let text = String::from_utf8_lossy(&out.stdout)
            .replace(canonical.to_str().unwrap(), "<home>")
            .replace(self.home.path().to_str().unwrap(), "<home>");
        (out.status.code(), text)
    }

    fn kr(&self, files: &[String], args: &[&str]) -> std::process::Command {
        let mut cmd = std::process::Command::new(assert_cmd::cargo::cargo_bin("kr"));
        cmd.env_clear()
            .env("HOME", self.home.path())
            .env("NO_COLOR", "1")
            .env("KR_REPLAY", files.join(":"))
            .env("KR_APPLICATIONS", root().join("tests/fixtures/xcode/apps"))
            .env("KR_RESOURCES__BUILD", "1")
            // The default cache limit depends on this Mac's disk.
            .env("KR_COMPILATION_CACHE__LIMIT", "8G")
            .current_dir(self.home.path().join("repo"))
            .args(args);
        cmd
    }

    fn events(&self) -> Vec<serde_json::Value> {
        let dir = self.home.path().join(".local/state/kr/events");
        std::fs::read_dir(dir)
            .unwrap()
            .flat_map(|e| {
                std::fs::read_to_string(e.unwrap().path())
                    .unwrap()
                    .lines()
                    .map(|l| serde_json::from_str(l).unwrap())
                    .collect::<Vec<serde_json::Value>>()
            })
            .collect()
    }
}

#[test]
fn a_clean_project_passes_with_timed_steps_under_a_build_slot() {
    let s = Sample::new(|c| c);
    let (code, out) = s.check("pass", &[]);
    assert_eq!(code, Some(0), "{out}");
    assert!(out.starts_with("PASS: check · generate "), "{out}");
    for step in ["build ", "filters ", "isolation "] {
        assert!(out.contains(step), "{out}");
    }
    let events = s.events();
    let steps: Vec<(&str, bool)> = events
        .iter()
        .filter(|e| e["type"] == "step_end")
        .map(|e| {
            (
                e["fields"]["step"].as_str().unwrap(),
                e["fields"]["ok"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(steps.len(), 4);
    assert!(steps.iter().all(|(_, ok)| *ok));
    assert!(
        events
            .iter()
            .filter(|e| e["type"] == "step_end")
            .all(|e| e["fields"]["duration_ms"].is_u64())
    );
    let kinds: Vec<&str> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds.first(), Some(&"queue_start"));
    assert_eq!(kinds.last(), Some(&"slot_released"));
    assert_eq!(
        events[0]["fields"]["resource"], "build",
        "check holds only a build slot"
    );
}

#[test]
fn a_compile_error_fails_with_the_compiler_message_and_the_log_path() {
    let s = Sample::new(|c| c);
    let (code, out) = s.check("compile-error", &[]);
    assert_eq!(code, Some(1));
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("FAIL: check · build build-for-testing KrSample"),
        "{out}"
    );
    assert!(
        lines[1]
            .ends_with("App/KrSampleApp.swift:14:52: error: cannot find 'missingHelper' in scope"),
        "{out}"
    );
    let log = lines
        .last()
        .unwrap()
        .strip_prefix("  log: ")
        .unwrap()
        .replace(
            "<home>",
            s.home.path().canonicalize().unwrap().to_str().unwrap(),
        );
    assert!(
        std::fs::read_to_string(log)
            .unwrap()
            .contains("TEST BUILD FAILED")
    );
}

#[test]
fn a_filter_that_matches_no_test_points_at_its_line() {
    let s = Sample::new(|c| {
        c.replace(
            "KrSampleUITests/LaunchUITests\"",
            "KrSampleUITests/NoSuchTests\"",
        )
    });
    let (code, out) = s.check("pass", &[]);
    assert_eq!(code, Some(1));
    insta::assert_snapshot!(out, @r"
    FAIL: check · filters failed after 0s
      `KrSampleUITests/NoSuchTests` matches no test (<home>/repo/.kr.toml:25:9)
    ");
}

#[test]
fn a_filter_naming_a_target_the_scheme_does_not_build_is_explained() {
    let s = Sample::new(|c| {
        c.replace(
            "\"KrSampleTests\"]",
            "\"KrSampleTests\", \"KrSampleSnapshotTests\"]",
        )
    });
    let (code, out) = s.check("pass", &["unit"]);
    assert_eq!(code, Some(1));
    assert!(out.contains("`KrSampleSnapshotTests` names test target `KrSampleSnapshotTests`, which scheme KrSample does not build (it has KrSampleTests, KrSampleUITests)"), "{out}");
}

#[test]
fn an_app_with_a_real_bundle_id_fails_the_isolation_check() {
    let s = Sample::new(|c| {
        c.replace(
            "bundle_ids = [\"dev.kr.sample.e2e\"]",
            "bundle_ids = [\"dev.kr.sample.uitest\"]",
        )
    });
    let (code, out) = s.check("pass", &[]);
    assert_eq!(code, Some(1));
    assert!(out.contains("isolation failed"), "{out}");
    assert!(out.contains("has bundle id `dev.kr.sample.e2e`, not one of the synthetic ids [\"dev.kr.sample.uitest\"]"), "{out}");
}

#[test]
fn an_entitlement_outside_the_allowed_environments_fails_the_isolation_check() {
    let s = Sample::new(|c| c.replace("= [\"Development\"]", "= [\"Sandbox\"]"));
    let (code, out) = s.check("pass", &[]);
    assert_eq!(code, Some(1));
    assert!(out.contains("entitlement com.apple.developer.icloud-container-environment = `Development`, allowed: [\"Sandbox\"]"), "{out}");
}

#[test]
fn an_unknown_target_name_lists_the_known_ones() {
    let s = Sample::new(|c| c);
    let out = Command::cargo_bin("kr")
        .unwrap()
        .env_clear()
        .env("HOME", s.home.path())
        .current_dir(s.home.path().join("repo"))
        .args(["check", "lunch"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("`lunch` is neither a scenario nor a suite")
            && err.contains("launch, settings, unit"),
        "{err}"
    );
}

/// `.kr.toml` with the shared compilation cache turned on.
fn with_cache(config: String) -> String {
    config.replace(
        "platforms = [\"iOS\"]",
        "platforms = [\"iOS\"]\ncompilation_cache = true",
    )
}

/// The settings kr adds to a build when the cache is on (ADR 0013), with the cache at
/// `cas`, for the repo in `s`.
fn cache_settings(s: &Sample, cas: &Path) -> Vec<String> {
    // The repo root kr finds is the canonical path (/private/var/… on macOS).
    let root = s.home.path().canonicalize().unwrap().join("repo");
    vec![
        "COMPILATION_CACHE_ENABLE_CACHING=YES".to_owned(),
        format!("COMPILATION_CACHE_CAS_PATH={}", cas.display()),
        format!("COMPILATION_CACHE_LIMIT_SIZE={}", 8u64 << 30),
        "COMPILATION_CACHE_ENABLE_DIAGNOSTIC_REMARKS=YES".to_owned(),
        "SWIFT_ENABLE_PREFIX_MAPPING=YES".to_owned(),
        "SWIFT_ENABLE_PROJECT_PREFIX_MAPPING=YES".to_owned(),
        "CLANG_ENABLE_PREFIX_MAPPING=YES".to_owned(),
        "CLANG_ENABLE_PROJECT_PREFIX_MAPPING=YES".to_owned(),
        format!("SWIFT_OTHER_PREFIX_MAPPINGS={}=/^worktree", root.display()),
        format!("CLANG_OTHER_PREFIX_MAPPINGS={}=/^worktree", root.display()),
    ]
}

fn build_steps(events: &[serde_json::Value]) -> Vec<&serde_json::Value> {
    events
        .iter()
        .filter(|e| {
            e["type"] == "step_end"
                && e["fields"]["step"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("build "))
        })
        .collect()
}

#[test]
fn with_the_cache_on_every_build_of_the_project_shares_one_cache() {
    let s = Sample::new(with_cache);
    let cas = s.state().join("cache/KrSample/compilation");
    let (code, out) = s.check_edited("pass", &[], |mut r| {
        if r.program == "xcodebuild" {
            r.args.extend(cache_settings(&s, &cas));
        }
        vec![r]
    });
    assert_eq!(code, Some(0), "{out}");
    let events = s.events();
    let builds = build_steps(&events);
    assert_eq!(builds.len(), 1);
    assert_eq!(builds[0]["fields"]["compilation_cache"]["enabled"], true);
}

#[test]
fn with_the_cache_on_builds_record_the_hits_and_misses_xcode_reported() {
    let s = Sample::new(with_cache);
    let cas = s.state().join("cache/KrSample/compilation");
    // The activity log the build writes (a recording cannot write files, so it is put
    // there before, dated after the build starts).
    let logs = s.home.path().join("repo/build/kr/DerivedData/Logs/Build");
    std::fs::create_dir_all(&logs).unwrap();
    let log = logs.join("A2A00082.xcactivitylog");
    std::fs::copy(
        root().join("tests/fixtures/xcode/activity/cache-remarks.xcactivitylog"),
        &log,
    )
    .unwrap();
    std::fs::File::options()
        .write(true)
        .open(&log)
        .unwrap()
        .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .unwrap();
    let (code, out) = s.check_edited("pass", &[], |mut r| {
        if r.program == "xcodebuild" {
            r.args.extend(cache_settings(&s, &cas));
        }
        vec![r]
    });
    assert_eq!(code, Some(0), "{out}");
    let events = s.events();
    let cache = &build_steps(&events)[0]["fields"]["compilation_cache"];
    assert_eq!(cache["hits"], 6, "{cache}");
    assert_eq!(cache["misses"], 3, "{cache}");
}

#[test]
fn with_the_cache_off_builds_say_so() {
    let s = Sample::new(|c| c);
    let (code, out) = s.check("pass", &[]);
    assert_eq!(code, Some(0), "{out}");
    let events = s.events();
    let builds = build_steps(&events);
    assert_eq!(builds[0]["fields"]["compilation_cache"]["enabled"], false);
}

/// The `pass` recording with the cache on, where the build with the shared cache ends
/// with `failure` (exit 65), followed by a build with a clean cache that ends with
/// `second` (`None`: passes as recorded).
fn failing_with_the_shared_cache(
    s: &Sample,
    failure: &'static str,
    second: Option<&'static str>,
) -> (Option<i32>, String) {
    let shared = s.state().join("cache/KrSample/compilation");
    // The repo root kr finds is the canonical path (/private/var/… on macOS).
    let clean = s
        .home
        .path()
        .canonicalize()
        .unwrap()
        .join("repo/build/kr/CleanCompilationCache");
    s.check_edited("pass", &[], |r| {
        if r.program != "xcodebuild" || r.args[0] != "build-for-testing" {
            return vec![r];
        }
        let mut first = r.clone();
        first.args.extend(cache_settings(s, &shared));
        first.status = Some(65);
        first.stdout = failure.to_owned();
        let mut retry = r;
        retry.args.extend(cache_settings(s, &clean));
        if let Some(out) = second {
            retry.status = Some(65);
            retry.stdout = out.to_owned();
        }
        vec![first, retry]
    })
}

const CACHE_FAILURE: &str = "error: failed to load cached output: llvmcas://0123abcd: No such file or directory (in target 'KrSample' from project 'KrSample')\n** TEST BUILD FAILED **\n";

#[test]
fn a_build_that_fails_with_the_shared_cache_is_judged_again_with_a_clean_one() {
    let s = Sample::new(with_cache);
    let (code, out) = failing_with_the_shared_cache(&s, CACHE_FAILURE, None);
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.contains("passed with a clean compilation cache after failing with the shared one"),
        "{out}"
    );
    let events = s.events();
    let builds = build_steps(&events);
    assert_eq!(builds.len(), 2, "both attempts are recorded");
    assert_eq!(builds[0]["fields"]["ok"], false);
    assert_eq!(builds[0]["fields"]["compilation_cache"]["clean"], false);
    assert_eq!(builds[1]["fields"]["ok"], true);
    assert_eq!(builds[1]["fields"]["compilation_cache"]["clean"], true);
    let retry = events
        .iter()
        .find(|e| e["type"] == "compilation_cache_retry")
        .expect("a retry event");
    assert_eq!(retry["fields"]["first_ok"], false);
    assert_eq!(retry["fields"]["ok"], true);
    assert_eq!(retry["fields"]["cache_caused"], true);
    assert!(
        !s.home
            .path()
            .join("repo/build/kr/CleanCompilationCache")
            .exists(),
        "the clean cache is removed afterwards"
    );
}

#[test]
fn a_build_that_fails_again_with_a_clean_cache_fails_and_says_the_cache_is_not_the_cause() {
    let s = Sample::new(with_cache);
    let (code, out) = failing_with_the_shared_cache(&s, CACHE_FAILURE, Some(CACHE_FAILURE));
    assert_eq!(code, Some(1), "{out}");
    assert!(out.starts_with("FAIL: check · build "), "{out}");
    assert!(
        out.contains("failed again with a clean compilation cache"),
        "{out}"
    );
    let events = s.events();
    assert_eq!(build_steps(&events).len(), 2);
    let retry = events
        .iter()
        .find(|e| e["type"] == "compilation_cache_retry")
        .unwrap();
    assert_eq!(retry["fields"]["cache_caused"], false);
}

#[test]
fn a_compile_error_with_the_cache_on_is_not_built_again() {
    let s = Sample::new(with_cache);
    let shared = s.state().join("cache/KrSample/compilation");
    let (code, out) = s.check_edited("compile-error", &[], |mut r| {
        if r.program == "xcodebuild" {
            r.args.extend(cache_settings(&s, &shared));
        }
        vec![r]
    });
    assert_eq!(code, Some(1), "{out}");
    assert!(
        out.contains("error: cannot find 'missingHelper' in scope"),
        "{out}"
    );
    let events = s.events();
    assert_eq!(build_steps(&events).len(), 1);
    assert!(
        events
            .iter()
            .all(|e| e["type"] != "compilation_cache_retry")
    );
}

#[test]
fn a_build_that_cannot_be_ended_keeps_its_slot() {
    let s = Sample::new(|c| c);
    let (code, out) = s.check_edited("pass", &[], |mut r| {
        if r.args.iter().any(|a| a == "build-for-testing") {
            r.really = Some("sleep 20".into());
            r.stays = true;
            // It is there: kr ends the command at once.
            r.until = Some(root());
        }
        vec![r]
    });
    assert_eq!(code, Some(1), "{out}");
    let events = s.events();
    let of = |kind: &str| events.iter().filter(|e| e["type"] == kind).count();
    assert_eq!((of("slot_acquired"), of("slot_released")), (1, 0));
}

/// In the command that generates the project.
const GENERATES: &str = "generate";

#[test]
fn a_kr_in_a_command_of_a_check_does_not_wait_for_the_slot_around_it() {
    for wanted in [GENERATES, "build-for-testing"] {
        let s = Sample::new(|c| c);
        let kr = assert_cmd::cargo::cargo_bin("kr");
        let ran = s.home.path().join("ran");
        // Ended after 5 s should it wait after all.
        let script = format!(
            "'{kr}' lock build -- touch '{ran}' & for i in $(seq 50); do [ -e '{ran}' ] && break; sleep 0.1; done; [ -e '{ran}' ] || kill $!; wait",
            kr = kr.display(),
            ran = ran.display()
        );
        let (code, out) = s.check_edited("pass", &[], |mut r| {
            if r.args.iter().any(|a| a.contains(wanted)) {
                r.really = Some(script.clone());
            }
            vec![r]
        });
        assert_eq!(code, Some(0), "{out}");
        assert!(ran.exists());
        let events = s.events();
        let slots = events.iter().filter(|e| e["type"] == "slot_acquired");
        assert_eq!(slots.count(), 1);
    }
}

#[test]
#[allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]
fn the_slot_of_a_killed_check_is_not_free_while_its_command_goes_on() {
    // Also that of the first command, which generates the project.
    for wanted in [GENERATES, "build-for-testing"] {
        let s = Sample::new(|c| c);
        let file = |name: &str| s.home.path().join(name);
        let (runs, gate) = (file("runs"), file("gate"));
        // 40 s at most, or until its directory is gone.
        let script = format!(
            "echo $$ > '{runs}'; for i in $(seq 400); do [ -e '{gate}' ] && break; [ -e '{runs}' ] || break; sleep 0.1; done",
            runs = runs.display(),
            gate = gate.display()
        );
        let files = s.edited("pass", |mut r| {
            if r.args.iter().any(|a| a.contains(wanted)) {
                r.really = Some(script.clone());
            }
            vec![r]
        });
        let wait = |what: &str, is: &dyn Fn() -> bool| {
            let begun = std::time::Instant::now();
            while !is() {
                assert!(begun.elapsed().as_secs() < 30, "{what}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        let mut check = s.kr(&files, &["check"]).spawn().unwrap();
        wait(wanted, &|| runs.exists());
        check.kill().unwrap();
        check.wait().unwrap();

        let next = ["lock", "build", "--", "sh", "-c", "exit 7"];
        let mut next = s.kr(&files[..0], &next).spawn().unwrap();
        let of = |kind: &str| s.events().iter().filter(|e| e["type"] == kind).count();
        wait("it is told", &|| of("slot_orphaned") == 1);
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(next.try_wait().unwrap().is_none());
        std::fs::write(&gate, "").unwrap();
        let ended = std::time::Instant::now();
        assert_eq!(next.wait().unwrap().code(), Some(7));
        assert!(ended.elapsed().as_secs() < 10);
        assert_eq!(of("slot_left"), 1);
    }
}
