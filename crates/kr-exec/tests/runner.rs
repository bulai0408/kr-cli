use kr_exec::{Command, RealRunner, Recording, ReplayRunner, Runner, Sanitizer, Written};

fn recording(program: &str, args: &[&str], status: i32, stdout: &str) -> Recording {
    Recording {
        program: program.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        status: Some(status),
        stdout: stdout.into(),
        stderr: String::new(),
        timed_out: false,
        duration_ms: None,
        panics: false,
        repeats: false,
        until: None,
        really: None,
        writes: Vec::new(),
    }
}

#[test]
fn replay_returns_the_recorded_output_for_a_matching_command() {
    let runner = ReplayRunner::new(vec![recording(
        "xcode-select",
        &["-p"],
        0,
        "/Applications/Xcode.app/Contents/Developer\n",
    )]);

    let out = runner.run(&Command::new("xcode-select").arg("-p")).unwrap();

    assert!(out.success());
    assert_eq!(out.stdout, "/Applications/Xcode.app/Contents/Developer\n");
}

#[test]
fn replay_returns_repeated_calls_in_recorded_order() {
    let runner = ReplayRunner::new(vec![
        recording("xcrun", &["simctl", "boot", "A"], 149, "first"),
        recording("xcrun", &["simctl", "boot", "A"], 0, "second"),
    ]);
    let cmd = Command::new("xcrun").args(["simctl", "boot", "A"]);

    assert_eq!(runner.run(&cmd).unwrap().stdout, "first");
    assert_eq!(runner.run(&cmd).unwrap().stdout, "second");
    let err = runner.run(&cmd).unwrap_err().to_string();
    assert!(err.contains("xcrun simctl boot A"), "{err}");
    assert!(err.contains("2 time"), "{err}");
}

#[test]
fn replay_rejects_an_unrecorded_command_and_names_it() {
    let runner = ReplayRunner::new(vec![recording("xcode-select", &["-p"], 0, "")]);

    let err = runner
        .run(&Command::new("sysctl").args(["-n", "hw.ncpu"]))
        .unwrap_err()
        .to_string();

    assert!(err.contains("sysctl -n hw.ncpu"), "{err}");
    assert!(err.contains("no recording"), "{err}");
}

#[test]
fn replay_loads_recordings_from_fixture_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("p.json");
    std::fs::write(
        &path,
        serde_json::to_string(&recording("xcode-select", &["-p"], 0, "/X\n")).unwrap(),
    )
    .unwrap();

    let runner = ReplayRunner::from_files([&path]).unwrap();

    assert_eq!(
        runner
            .run(&Command::new("xcode-select").arg("-p"))
            .unwrap()
            .stdout,
        "/X\n"
    );
}

#[test]
fn real_runner_captures_stdout_and_exit_status() {
    let out = RealRunner
        .run(&Command::new("sh").args(["-c", "echo hi; exit 3"]))
        .unwrap();

    assert_eq!(out.stdout, "hi\n");
    assert_eq!(out.status, Some(3));
    assert!(!out.success());
}

#[test]
fn sanitizer_removes_home_and_secrets_but_keeps_words_containing_the_user_name() {
    let sanitizer = Sanitizer::new("/Users/alice", "alice").with_secrets(["s3cr3t-token"]);
    let rec = recording(
        "sh",
        &["-c", "cat /Users/alice/a"],
        0,
        "malice at /Users/alice/Library /Users/alice/../alice/x token=s3cr3t-token",
    );

    let clean = sanitizer.sanitize(rec);

    assert_eq!(clean.args, vec!["-c", "cat ~/a"]);
    assert_eq!(
        clean.stdout,
        "malice at ~/Library ~/../alice/x token=<redacted>"
    );
}

#[test]
fn sanitizer_removes_the_user_name_from_other_paths_under_users() {
    // e.g. a home directory moved elsewhere, with paths still mentioning /Users/<name>/.
    let sanitizer = Sanitizer::new("/Volumes/Home/alice", "alice");
    let rec = recording("ls", &[], 0, "/Users/alice/x");
    assert_eq!(sanitizer.sanitize(rec).stdout, "/Users/<user>/x");
}

#[test]
fn sanitizer_also_cleans_json_escaped_paths() {
    let sanitizer = Sanitizer::new("/Users/alice", "alice");
    let rec = recording(
        "xcrun",
        &[],
        0,
        r#"{"dataPath" : "\/Users\/alice\/Library"}"#,
    );
    assert_eq!(
        sanitizer.sanitize(rec).stdout,
        r#"{"dataPath" : "~\/Library"}"#
    );
}

#[test]
fn sanitizer_scrubs_plain_and_escaped_user_paths_without_changing_similar_names() {
    let sanitizer = Sanitizer::new("/Volumes/Home/alice", "alice");
    let rec = recording(
        "ls",
        &[],
        0,
        r"malice /Users/alice/plain \/Users\/alice\/escaped /Users/alice2/keep",
    );
    assert_eq!(
        sanitizer.sanitize(rec).stdout,
        r"malice /Users/<user>/plain \/Users\/<user>\/escaped /Users/alice2/keep"
    );
}

#[test]
fn replay_remembers_the_commands_it_answered_in_order() {
    let runner = ReplayRunner::new(vec![
        recording("a", &["1"], 0, ""),
        recording("b", &[], 0, ""),
    ]);
    runner.run(&Command::new("b")).unwrap();
    runner.run(&Command::new("a").arg("1")).unwrap();
    assert_eq!(runner.calls(), ["b", "a 1"]);
}

#[test]
fn replay_takes_as_long_as_the_recorded_duration() {
    let mut rec = recording("xcodebuild", &["test"], 0, "");
    rec.duration_ms = Some(300);
    let runner = ReplayRunner::new(vec![rec]);
    let started = std::time::Instant::now();
    runner.run(&Command::new("xcodebuild").arg("test")).unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(300));
}

#[test]
fn a_replay_answers_whatever_run_a_path_is_of() {
    let path = |id: &str| format!("build/{id}/part-1/run.xcresult");
    let recorded = path("01a2ac9f-3540-76be-8bc2-4bfae76dbf74");
    let runner = ReplayRunner::new(vec![recording("x", &["-o", &recorded], 0, "")]);
    // A simulator is no run: its UUID has to be the recorded one.
    let other = path("31038384-DFE3-45BC-8984-78A3857E5A5F");
    assert!(runner.run(&Command::new("x").args(["-o", &other])).is_err());
    let later = path("019f0000-0000-7000-8000-000000000001");
    assert!(runner.run(&Command::new("x").args(["-o", &later])).is_ok());
}

#[test]
fn a_replay_leaves_the_files_the_command_left() {
    let dir = tempfile::tempdir().unwrap();
    let mut rec = recording("export", &["--to", "out"], 0, "");
    rec.writes = vec![Written {
        into: "--to".to_owned(),
        name: "manifest.json".to_owned(),
        text: "[]".to_owned(),
    }];
    let cmd = Command::new("export").args(["--to", "out"]);
    ReplayRunner::new(vec![rec])
        .run(&cmd.current_dir(dir.path()))
        .unwrap();
    let file = dir.path().join("out/manifest.json");
    assert_eq!(std::fs::read_to_string(file).unwrap(), "[]");
}

#[test]
fn a_command_has_the_environment_of_kr() {
    // How TEST_RUNNER_<VAR> set for `kr run` reaches xcodebuild (ADR 0035).
    let path = std::env::var("PATH").unwrap();
    let cmd = Command::new("sh").args(["-c", "printf %s \"$PATH\""]);
    assert_eq!(RealRunner.run(&cmd).unwrap().stdout, path);
    let dir = tempfile::tempdir().unwrap();
    let logged = RealRunner.run_logged(&cmd.env("OTHER", "1"), &dir.path().join("log"));
    assert_eq!(logged.unwrap().stdout, path);
}

#[test]
fn what_is_around_children_here_happens_in_the_logged_commands_of_this_thread() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("log");
    let run = |log: &std::path::Path| {
        let sh = Command::new("sh").args(["-c", "echo ran"]);
        assert!(RealRunner.run_logged(&sh, log).unwrap().success());
    };
    let noted = dir.path().join("noted");
    let file = std::fs::File::create(&noted).unwrap();
    let ended = std::rc::Rc::new(std::cell::Cell::new(0));
    let ends = ended.clone();
    let note = move || (&file).write_all(b"child ").unwrap();
    // SAFETY: a plain write(2).
    let around = unsafe { kr_exec::around_children_here(note, move || ends.set(ends.get() + 1)) };
    run(&log);
    std::thread::scope(|scope| {
        scope.spawn(|| run(&dir.path().join("other")));
    });
    drop(around);
    run(&log);
    assert_eq!(std::fs::read_to_string(&noted).unwrap(), "child ");
    assert_eq!(ended.get(), 1);
}
