//! `scripts/check.sh`, the checks to run before a commit: it takes a `light` slot through
//! the installed kr, and runs cargo directly where there is no kr (CI). kr and cargo are
//! stubs here, so nothing queues or compiles.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

const ALL: &str = "cargo fmt --check\ncargo clippy --all-targets -- -D warnings\ncargo test\n";

struct Stubs {
    dir: tempfile::TempDir,
}

impl Stubs {
    /// A `cargo` that records its arguments and fails on `cargo clippy` if asked to.
    fn new() -> Self {
        let s = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        s.stub(
            "cargo",
            r#"echo "cargo $*" >> "$LOG"; [ "$1" != "${FAIL:-}" ] || exit 101"#,
        );
        s
    }

    fn stub(&self, name: &str, script: &str) {
        let path = self.dir.path().join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// A `kr` that records `kr lock <res> --task <task> --`, then runs the command.
    fn with_kr(self) -> Self {
        self.stub(
            "kr",
            r#"echo "kr $1 $2 $3 $4 $5" >> "$LOG"; shift 5; exec "$@""#,
        );
        self
    }

    /// Runs the script; returns its exit code and what the stubs recorded.
    fn check(&self, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
        let log = self.dir.path().join("log");
        let _ = std::fs::remove_file(&log);
        let script: PathBuf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/check.sh");
        let out = Command::new(script)
            .args(args)
            .env_clear()
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.dir.path().display()),
            )
            .env("LOG", &log)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        (
            out.status.code(),
            std::fs::read_to_string(&log).unwrap_or_default(),
        )
    }
}

#[test]
fn takes_one_light_slot_for_all_checks() {
    let s = Stubs::new().with_kr();
    let expected = format!("kr lock light --task kr-cli check --\n{ALL}");
    assert_eq!(s.check(&[], &[]), (Some(0), expected));
}

#[test]
fn without_kr_runs_the_same_checks_directly() {
    assert_eq!(Stubs::new().check(&[], &[]), (Some(0), ALL.to_owned()));
}

#[test]
fn a_single_test_queues_too_and_keeps_its_arguments() {
    let s = Stubs::new().with_kr();
    let (code, log) = s.check(&["test", "-p", "kr", "--test", "lock", "a_name"], &[]);
    assert_eq!(code, Some(0));
    assert_eq!(
        log,
        "kr lock light --task kr-cli check test -p kr --test lock a_name --\n\
         cargo test -p kr --test lock a_name\n"
    );
}

#[test]
fn a_failed_check_stops_the_rest_and_fails_the_script() {
    let s = Stubs::new().with_kr();
    let (code, log) = s.check(&[], &[("FAIL", "clippy")]);
    assert_eq!(code, Some(101));
    assert!(!log.contains("cargo test"), "{log}");
}

#[test]
fn unknown_arguments_run_nothing() {
    let s = Stubs::new().with_kr();
    for args in [&["tset"][..], &["fmt", "-p", "kr"]] {
        assert_eq!(s.check(args, &[]), (Some(2), String::new()), "{args:?}");
    }
}
