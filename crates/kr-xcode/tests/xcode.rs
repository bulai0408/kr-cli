use std::path::{Path, PathBuf};

use kr_xcode::{TestSymbols, XcTestRun, Xcodebuild, error_summary, parse_entitlements_dump};

fn fixture(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(rel)
}

fn recorded_stdout(rel: &str) -> String {
    kr_exec::read_recording(&fixture(rel)).unwrap().stdout
}

#[test]
fn xcodebuild_commands_carry_kr_defaults_in_a_stable_order() {
    let cmd = Xcodebuild::new("build-for-testing")
        .project(Some("Krill.xcodeproj".into()), None)
        .scheme("KrillControls")
        .configuration(Some("DebugUIAcceptance"))
        .destination("generic/platform=iOS Simulator")
        .derived_data("build/kr/DerivedData")
        .settings([("KRILL_ACCEPTANCE_BUNDLE_ID", "com.kami.krill.e2e148")])
        .command();
    assert_eq!(
        cmd.to_string(),
        "xcodebuild build-for-testing -quiet -skipMacroValidation -project Krill.xcodeproj -scheme KrillControls -configuration DebugUIAcceptance -destination generic/platform=iOS Simulator -derivedDataPath build/kr/DerivedData KRILL_ACCEPTANCE_BUNDLE_ID=com.kami.krill.e2e148"
    );
}

#[test]
fn test_actions_never_collect_diagnostics_or_clone_simulators() {
    let cmd = Xcodebuild::new("test-without-building")
        .scheme("S")
        .destination("id=X")
        .command();
    assert!(
        cmd.args
            .windows(2)
            .any(|w| w == ["-collect-test-diagnostics", "never"])
    );
    assert!(
        cmd.args
            .windows(2)
            .any(|w| w == ["-parallel-testing-enabled", "NO"])
    );
}

#[test]
fn error_summary_takes_the_first_three_distinct_compiler_errors() {
    let log = "\
/r/A.swift:3:5: error: cannot find 'Foo' in scope
/r/A.swift:3:5: error: cannot find 'Foo' in scope
note: something
/r/B.swift:9:1: error: missing import of defining module 'Modules'
/r/C.swift:1:1: error: third
/r/D.swift:1:1: error: fourth
** TEST BUILD FAILED **
";
    assert_eq!(
        error_summary(log),
        [
            "/r/A.swift:3:5: error: cannot find 'Foo' in scope",
            "/r/B.swift:9:1: error: missing import of defining module 'Modules'",
            "/r/C.swift:1:1: error: third",
        ]
    );
}

#[test]
fn error_summary_prefers_located_compiler_errors_over_driver_noise() {
    let log = "\
error: the following command failed with exit code 1 but produced no further output
/r/App.swift:14:52: error: cannot find 'missingHelper' in scope
   |                                                    `- error: cannot find 'missingHelper' in scope
** TEST BUILD FAILED **
";
    assert_eq!(
        error_summary(log),
        ["/r/App.swift:14:52: error: cannot find 'missingHelper' in scope"]
    );
}

#[test]
fn error_summary_falls_back_to_the_last_lines() {
    assert_eq!(error_summary("a\n\nb\nc\nd\n"), ["b", "c", "d"]);
}

#[test]
fn xctestrun_lists_test_targets_with_resolved_paths() {
    let run = XcTestRun::read(&fixture(
        "xcode/products/KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun",
    ))
    .unwrap();
    let ui = run.target("KrSampleUITests").unwrap();
    assert_eq!(ui.module, "KrSampleUITests");
    assert_eq!(
        ui.bundle,
        PathBuf::from(
            "Debug-iphonesimulator/KrSampleUITests-Runner.app/PlugIns/KrSampleUITests.xctest"
        )
    );
    assert_eq!(
        ui.app.as_deref(),
        Some(Path::new("Debug-iphonesimulator/KrSample.app"))
    );
    let unit = run.target("KrSampleTests").unwrap();
    assert_eq!(
        unit.bundle,
        PathBuf::from("Debug-iphonesimulator/KrSample.app/PlugIns/KrSampleTests.xctest")
    );
    assert_eq!(
        unit.app.as_deref(),
        Some(Path::new("Debug-iphonesimulator/KrSample.app"))
    );
}

#[test]
fn an_xctestrun_says_where_its_tests_load_from() {
    let recorded = fixture("xcode/products/KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun");
    // Of the frameworks of the platform and of the simulator, nothing.
    assert_eq!(
        XcTestRun::read(&recorded).unwrap().searched,
        [
            PathBuf::from("Debug-iphonesimulator"),
            PathBuf::from(
                "Debug-iphonesimulator/KrSample.app/Frameworks/libXCTestBundleInject.dylib"
            ),
        ]
    );
    // By its own path, in another variable; for the app under test, which has its own.
    let dir = tempfile::tempdir().unwrap();
    let text = std::fs::read_to_string(&recorded).unwrap();
    for of in [
        "TestingEnvironmentVariables",
        "UITargetAppEnvironmentVariables",
    ] {
        let own = format!("{}/Mine:/usr/lib:relative", dir.path().display());
        let variable = format!("<key>DYLD_FALLBACK_LIBRARY_PATH</key><string>{own}</string>");
        let (before, after) = text.split_once(&format!("<key>{of}</key>")).unwrap();
        let after = after.replacen("<dict>", &format!("<dict>{variable}"), 1);
        let file = dir.path().join("Changed.xctestrun");
        std::fs::write(&file, format!("{before}<key>{of}</key>{after}")).unwrap();
        let searched = XcTestRun::read(&file).unwrap().searched;
        assert_eq!(searched.len(), 3, "{of}: {searched:?}");
        assert_eq!(searched[2], PathBuf::from("Mine"));
    }
}

/// The recorded file, changed, in a directory of its own.
fn changed_xctestrun(change: impl Fn(&mut plist::Dictionary)) -> (tempfile::TempDir, XcTestRun) {
    let recorded = fixture("xcode/products/KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun");
    let mut root: plist::Dictionary = plist::from_file(recorded).unwrap();
    // One entry per target.
    for (_, target) in root.iter_mut().filter(|(name, _)| !name.starts_with("__")) {
        change(target.as_dictionary_mut().unwrap());
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Changed.xctestrun");
    plist::to_file_xml(&file, &root).unwrap();
    let run = XcTestRun::read(&file).unwrap();
    (dir, run)
}

#[test]
fn the_app_tests_run_in_is_a_product_though_the_file_lists_none() {
    let (_dir, run) = changed_xctestrun(|target| {
        target.remove("DependentProductPaths").unwrap();
    });
    assert_eq!(
        run.products(),
        [
            Path::new("Debug-iphonesimulator/KrSample.app"),
            Path::new("Debug-iphonesimulator/KrSampleUITests-Runner.app"),
        ]
    );
    // Not one of Xcode's own.
    let (_dir, run) = changed_xctestrun(|target| {
        let tool = "__PLATFORMS__/iPhoneSimulator.platform/Developer/Library/Xcode/Agents/xctest";
        target.insert("TestHostPath".into(), tool.into());
        target.insert("TestBundlePath".into(), "__TESTROOT__/Kit.xctest".into());
        target.remove("DependentProductPaths");
        target.remove("UITargetAppPath");
    });
    assert_eq!(run.products(), [Path::new("Kit.xctest")]);
}

#[test]
fn a_place_dyld_looks_in_is_known_by_any_of_its_names() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("real");
    let link = dir.path().join("link");
    std::fs::create_dir_all(real.join("Products")).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let recorded = fixture("xcode/products/KrSample_iphonesimulator27.1-arm64-x86_64.xctestrun");
    let text = std::fs::read_to_string(recorded).unwrap();
    // Also one that is not there yet.
    let file = real.join("Products/Changed.xctestrun");
    let place = link.join("Products/Later/Frameworks");
    let own = format!("<string>{}</string>", place.display());
    let old = "<string>__TESTROOT__/Debug-iphonesimulator</string>";
    std::fs::write(&file, text.replace(old, &own)).unwrap();
    for file in [file.clone(), link.join("Products/Changed.xctestrun")] {
        let searched = XcTestRun::read(&file).unwrap().searched;
        assert!(
            searched.contains(&PathBuf::from("Later/Frameworks")),
            "{searched:?}"
        );
    }
}

#[test]
fn symbols_answer_whether_a_filter_names_real_tests() {
    let mut symbols = TestSymbols::default();
    symbols.add(
        "KrSampleUITests",
        &recorded_stdout("nm/sample-uitests.json"),
    );
    symbols.add(
        "KrSampleTests",
        &recorded_stdout("nm/sample-unittests.json"),
    );

    for ok in [
        "KrSampleUITests",
        "KrSampleUITests/LaunchUITests",
        "KrSampleUITests/LaunchUITests/testShowsGreeting",
        "KrSampleUITests/SettingsUITests/testLaunchesTwice",
        "KrSampleTests/GreetingTests/greetsByName()",
        "KrSampleTests/GreetingTests",
    ] {
        assert!(symbols.matches(ok), "{ok}");
    }
    for bad in [
        "KrSampleUITests/NoSuchTests",
        "KrSampleUITests/LaunchUITests/testMissing",
        "KrSampleTests/GreetingTests/greetsByNickname()",
        "OtherTests",
        "KrSampleUITests/LaunchUITests/init",
    ] {
        assert!(!symbols.matches(bad), "{bad}");
    }
}

#[test]
fn simulator_entitlements_are_read_from_the_otool_dump() {
    let ent = parse_entitlements_dump(&recorded_stdout("otool/sample-entitlements.json")).unwrap();
    assert_eq!(
        ent.get("com.apple.developer.icloud-container-environment")
            .and_then(|v| v.as_string()),
        Some("Development")
    );
}

#[test]
fn bundle_identifier_comes_from_the_built_info_plist() {
    let id = kr_xcode::bundle_identifier(&fixture(
        "xcode/products/Debug-iphonesimulator/KrSample.app",
    ))
    .unwrap();
    assert_eq!(id, "dev.kr.sample.e2e");
}

#[test]
fn the_xctestrun_of_a_scheme_is_picked_when_several_share_a_products_dir() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "KrillControls_iphonesimulator27.1-arm64-x86_64.xctestrun",
        "Krill_iphonesimulator27.1-arm64-x86_64.xctestrun",
    ] {
        std::fs::write(dir.path().join(name), "").unwrap();
    }
    let found = XcTestRun::find(dir.path(), "KrillControls").unwrap();
    assert!(found.ends_with("KrillControls_iphonesimulator27.1-arm64-x86_64.xctestrun"));
    let found = XcTestRun::find(dir.path(), "Krill").unwrap();
    assert!(found.ends_with("Krill_iphonesimulator27.1-arm64-x86_64.xctestrun"));
    assert!(XcTestRun::find(dir.path(), "Other").is_err());
}
