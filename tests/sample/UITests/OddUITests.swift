import XCTest

// Tests that do not simply pass or fail, for `kr run --only`.

final class SkippedUITests: XCTestCase {
    func testOnlyOnIPad() throws {
        try XCTSkipUnless(UIDevice.current.userInterfaceIdiom == .pad, "only on an iPad")
    }

    func testAnywhere() {}
}

final class CrashUITests: XCTestCase {
    func testACrash() {
        // TEST_RUNNER_KR_CRASH for xcodebuild.
        if ProcessInfo.processInfo.environment["KR_CRASH"] != nil {
            fatalError("asked to crash")
        }
    }

    func testBAfterIt() {}
}

final class ExpectedUITests: XCTestCase {
    func testFailsAsExpected() {
        XCTExpectFailure("a known bug")
        XCTFail("the bug")
    }
}

/// Under the test plans: `Languages` runs every test in two configurations, `Retry` runs a
/// failed one again.
final class PlanUITests: XCTestCase {
    private nonisolated(unsafe) static var runs = 0

    func testSkipsInFrench() throws {
        let language = ProcessInfo.processInfo.environment["KR_LANGUAGE"]
        try XCTSkipIf(language == "French", "not translated yet")
    }

    func testFailsInFrench() {
        if ProcessInfo.processInfo.environment["KR_LANGUAGE"] == "French" {
            XCTFail("mauvais")
        }
    }

    func testFailsTheFirstTime() {
        Self.runs += 1
        if ProcessInfo.processInfo.environment["KR_RETRY"] != nil, Self.runs == 1 {
            XCTFail("first run")
        }
    }
}

class ParentUITests: XCTestCase {
    func testFailsWhenAsked() {
        if ProcessInfo.processInfo.environment["KR_FAIL_ALWAYS"] != nil {
            XCTFail("asked to fail")
        }
    }
}

/// Has no method of its own.
final class ChildUITests: ParentUITests {}

/// Leaves attachments, as evidence for people. A failed UI test also gets a recording.
final class AttachUITests: XCTestCase {
    func testKeepsAPicture() {
        let app = XCUIApplication()
        app.launch()
        let picture = XCTAttachment(screenshot: app.screenshot())
        picture.name = "root"
        picture.lifetime = .keepAlways
        add(picture)
        if ProcessInfo.processInfo.environment["KR_FAIL_ALWAYS"] != nil {
            XCTFail("asked to fail")
        }
    }
}

/// More failures than fit in a short report.
final class ManyUITests: XCTestCase {
    func testA() { failWhenAsked() }
    func testB() { failWhenAsked() }
    func testC() { failWhenAsked() }
    func testD() { failWhenAsked() }
    func testE() { failWhenAsked() }

    private func failWhenAsked(_ test: String = #function) {
        if ProcessInfo.processInfo.environment["KR_FAIL_ALWAYS"] != nil {
            XCTFail("\(test) asked to fail")
        }
    }
}
