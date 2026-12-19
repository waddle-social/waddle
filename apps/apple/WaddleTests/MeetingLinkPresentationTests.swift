#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

/// A meeting link that arrives while a sheet is open, in a window hosted
/// off screen with the shell's own presentation.
@MainActor
final class MeetingLinkPresentationTests: XCTestCase {
    private let sample = SampleSession()
    private let screen = Screen()
    private var window: NSWindow!
    private let link = URL(string: "https://waddle.chat/meet/critique")!

    @Observable
    final class Screen {
        var showsOwnSheet = false
        /// The sheets that came up, in order.
        var shown: [String] = []
    }

    override func setUp() async throws {
        try await super.setUp()
        window = titledWindow(width: 600, height: 500)
        window.contentViewController = NSHostingController(
            rootView: Host(screen: screen, app: sample.app, navigation: sample.navigation))
        placeOffScreen(window)
        try await settle()
    }

    override func tearDown() async throws {
        window.close()
        try await super.tearDown()
    }

    func testALinkShowsTheMeetingAtOnce() async throws {
        sample.app.openMeeting(at: link)
        try await settle()
        XCTAssertEqual(screen.shown, ["meeting critique"])
        XCTAssertEqual(window.sheets.count, 1)
    }

    /// Event details, the event editor, pins: sheets a screen opens itself.
    func testALinkWaitsForAScreensOwnSheetToClose() async throws {
        screen.showsOwnSheet = true
        try await settle()
        XCTAssertEqual(screen.shown, ["own"])

        sample.app.openMeeting(at: link)
        try await settle()
        XCTAssertEqual(screen.shown, ["own"], "What was typed there stays")
        XCTAssertNil(sample.navigation.sheet)

        screen.showsOwnSheet = false
        try await settle()
        XCTAssertEqual(screen.shown, ["own", "meeting critique"])
        XCTAssertEqual(window.sheets.count, 1)
    }

    /// New channel: a sheet the shell opens.
    func testALinkWaitsForTheShellsSheetToClose() async throws {
        sample.navigation.sheet = .newChannel
        try await settle()
        sample.app.openMeeting(at: link)
        try await settle()
        XCTAssertEqual(sample.navigation.sheet, .newChannel)
        XCTAssertEqual(screen.shown, ["shell"])

        sample.navigation.sheet = nil
        try await settle()
        XCTAssertEqual(screen.shown, ["shell", "meeting critique"])
        XCTAssertEqual(window.sheets.count, 1)
    }

    /// The shell's sheet is shared by all of the app's windows.
    func testALinkWaitsForASheetInAnotherWindow() async throws {
        let (other, sheet) = otherWindowWithASheet()
        defer { other.close() }
        try await settle()

        sample.app.openMeeting(at: link)
        try await settle()
        XCTAssertNil(sample.navigation.sheet)
        XCTAssertEqual(screen.shown, [])

        other.endSheet(sheet)
        try await settle()
        XCTAssertEqual(screen.shown, ["meeting critique"])
    }

    /// Nobody could close that sheet, so the link would wait for ever.
    func testALinkDoesNotWaitForASheetInAClosedWindow() async throws {
        let (other, _) = otherWindowWithASheet()
        try await settle()
        other.close()
        XCTAssertNotNil(other.attachedSheet)

        sample.app.openMeeting(at: link)
        try await settle()
        XCTAssertEqual(screen.shown, ["meeting critique"])
    }

    private func otherWindowWithASheet() -> (window: NSWindow, sheet: NSWindow) {
        let (other, sheet) = (titledWindow(width: 600, height: 500), titledWindow(width: 200, height: 100))
        placeOffScreen(other)
        other.beginSheet(sheet, completionHandler: nil)
        return (other, sheet)
    }

    private func titledWindow(width: CGFloat, height: CGFloat) -> NSWindow {
        let window = NSWindow(
            contentRect: CGRect(x: 0, y: 0, width: width, height: height), styleMask: [.titled], backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        return window
    }

    /// A meeting on show holds nothing typed: the newer link takes over.
    func testAnotherLinkReplacesTheMeetingOnShow() async throws {
        sample.app.openMeeting(at: link)
        try await settle()
        sample.app.openMeeting(at: URL(string: "https://waddle.chat/meet/standup")!)
        try await settle()
        XCTAssertEqual(screen.shown, ["meeting critique", "meeting standup"])
        XCTAssertEqual(window.sheets.count, 1)
    }

    /// The association file hands the app such an address too.
    func testAMeetingAddressWithoutAnEventIsNotIgnored() async throws {
        XCTAssertTrue(sample.app.openMeeting(at: URL(string: "https://waddle.chat/meet/")!))
        try await settle()
        XCTAssertEqual(screen.shown, ["meeting unnamed"])
    }

    /// Longer than a sheet takes to come or go, one after the other.
    private func settle() async throws { try await Task.sleep(for: .seconds(2)) }

    private struct Host: View {
        @Bindable var screen: Screen
        let app: AppState
        @Bindable var navigation: NavigationModel

        var body: some View {
            Color.clear
                .sheet(isPresented: $screen.showsOwnSheet) { sheet("own") }
                .frame(width: 600, height: 500)
                .sheet(item: $navigation.sheet) { route in
                    if case let .meeting(link) = route { sheet("meeting \(link.eventID ?? "unnamed")").id(link) } else { sheet("shell") }
                }
                .showingMeetingLinks(app, navigation: navigation)
        }

        private func sheet(_ name: String) -> some View {
            Text(name)
                .frame(width: 200, height: 100)
                .onAppear { screen.shown.append(name) }
        }
    }
}
#endif
