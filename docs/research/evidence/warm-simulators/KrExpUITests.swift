import UserNotifications
import XCTest

/// Question 3 of the warm simulator experiment: tests that leave a device in a mess, and one that
/// reports what it finds. Put into Krill's `App/iOSUITests` in the experiment's own checkout only.
final class KrExpUITests: XCTestCase {
    /// What the task before left, as one line in the xcodebuild log. Launches nothing first.
    @MainActor func testProbe() throws {
        let springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        let krill = XCUIApplication()
        let alerts = springboard.alerts.allElementsBoundByIndex.map(\.label)
        let found: [String: Any] = [
            "orientation": XCUIDevice.shared.orientation.rawValue,
            "springboard_frame": "\(springboard.frame.size)",
            "alerts": alerts,
            "krill_state": krill.state.rawValue,
            "dark": UITraitCollection.current.userInterfaceStyle.rawValue,
            "keyboards": springboard.keyboards.count,
        ]
        let data = try JSONSerialization.data(withJSONObject: found, options: [.sortedKeys])
        print("KR_EXP_PROBE \(String(decoding: data, as: UTF8.self))")
    }

    @MainActor func testLeaveLandscape() throws {
        _ = try KrillLauncher.launch(route: "home", language: "en")
        XCUIDevice.shared.orientation = .landscapeLeft
        sleep(1)
    }

    /// The system asks whether the test runner may send notifications, and nobody answers.
    @MainActor func testLeaveAlert() throws {
        XCUIDevice.shared.press(.home)
        UNUserNotificationCenter.current().requestAuthorization(options: [.alert]) { _, _ in }
        let alert = XCUIApplication(bundleIdentifier: "com.apple.springboard").alerts.firstMatch
        XCTAssertTrue(alert.waitForExistence(timeout: 15), "the system asks")
    }

    /// Everything at once, and then it never ends: the experiment stops it midway.
    @MainActor func testHangInLandscape() throws {
        let app = try KrillLauncher.launch(route: "sources/Fixture Stations", language: "en")
        XCUIDevice.shared.orientation = .landscapeLeft
        print("KR_EXP_HANGS \(app.state.rawValue)")
        sleep(600)
    }
}
