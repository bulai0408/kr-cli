//! What cargo starts cannot send a signal to anything outside its sandbox: cargo starts it
//! through `scripts/sandbox.sh` (`.cargo/config.toml`). kr ends processes, and a mutated
//! check in it once ended nearly all the programs of whoever ran the tests.
#![allow(
    clippy::disallowed_methods,
    reason = "a test may start programs, and signal those it started"
)]
#![cfg(target_os = "macos")]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn signal(pid: u32, signal: libc::c_int) -> Result<(), Option<i32>> {
    // SAFETY: plain kill(2).
    match unsafe { libc::kill(pid as libc::pid_t, signal) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error().raw_os_error()),
    }
}

#[test]
fn a_signal_reaches_what_a_test_started_and_nothing_outside_the_sandbox() {
    // All that a test starts is in the sandbox with it, so the process outside is the cargo
    // that started this one. Neither signal does anything to it, should it arrive.
    let cargo = std::os::unix::process::parent_id();
    assert!(cargo > 1, "whoever started this is gone");
    for s in [0, libc::SIGWINCH] {
        assert_eq!(
            signal(cargo, s),
            Err(Some(libc::EPERM)),
            "signal {s} left the sandbox: start this with cargo or scripts/sandbox.sh"
        );
    }

    let mut own = Command::new("sleep").arg("60").spawn().unwrap();
    assert_eq!(signal(own.id(), libc::SIGTERM), Ok(()));
    assert!(!own.wait().unwrap().success());
}

/// Runs a program through the script, with `stub` for sandbox-exec if given. Returns the exit
/// code, what the program printed, and stderr.
fn sandboxed(stub: Option<&str>) -> (Option<i32>, String, String) {
    let dir = tempfile::tempdir().unwrap();
    if let Some(stub) = stub {
        let path = dir.path().join("sandbox-exec");
        std::fs::write(&path, format!("#!/bin/sh\n{stub}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/sandbox.sh");
    let out = Command::new(script)
        .args(["/bin/sh", "-c", "echo ran \"$1\"; exit 7", "sh", "a  b"])
        .env("PATH", format!("{}:/usr/bin:/bin", dir.path().display()))
        .output()
        .unwrap();
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (out.status.code(), text(out.stdout), text(out.stderr))
}

#[test]
fn without_a_sandbox_that_keeps_signals_in_nothing_runs() {
    for (what, stub) in [
        ("it does not start", Some("exit 71")),
        ("it keeps nothing in", Some(r#"shift 2; exec "$@""#)),
        ("this test is in one already", None),
    ] {
        let (code, out, err) = sandboxed(stub);
        assert_eq!((code, out.as_str()), (Some(1), ""), "{what}: {err}");
        assert!(err.contains("not running /bin/sh"), "{what}: {err}");
    }
}

#[test]
fn with_one_the_program_gets_its_arguments_and_gives_its_exit_code() {
    // The trial, which has a process ID as its last argument, finds the signal kept in.
    let stub = r#"[ "$1" = -p ] || exit 64; shift 2
case "$3" in *"kill -0"*) exit 0;; esac; exec "$@""#;
    let (code, out, err) = sandboxed(Some(stub));
    assert_eq!((code, out.as_str()), (Some(7), "ran a  b\n"), "{err}");
}
