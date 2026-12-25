import Foundation
import Testing

// Tests that are not simply a function in a suite, for `kr run --only`.

private let failAlways = ProcessInfo.processInfo.environment["KR_FAIL_ALWAYS"] != nil

struct FailParam {
    @Test(arguments: [1, 2, 3]) func fails(n: Int) {
        #expect(n != 2 || !failAlways)
    }
}

struct Outer {
    struct Inner {
        @Test func works() {}
    }
}

@Test func freeFunction() {}

struct KnownIssueTests {
    @Test func hasAKnownIssue() {
        withKnownIssue("a known bug") { #expect(Bool(false)) }
    }
}

struct DisabledTests {
    @Test(.disabled("not now")) func isOff() {}
    @Test func isOn() {}
}
