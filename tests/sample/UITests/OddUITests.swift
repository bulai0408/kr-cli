import XCTest

/// Tests that do not simply pass or fail, for `kr run --only`.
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
