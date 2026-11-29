import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

/// Night and Daylight goldens for the signed-in shell: the phone tabs on
/// iOS, the split view on macOS. Compared on the OS the goldens were
/// recorded on; see `assertScreenSnapshot`.
@MainActor
final class ShellScreenSnapshotTests: XCTestCase {
    #if os(iOS)
    func testPhoneHome() async throws {
        let sample = SampleSession()
        try await assertScreenSnapshot(of: sample.host(PhoneShell()), size: .phone)
    }

    func testPhoneDirectMessages() async throws {
        let sample = SampleSession()
        sample.navigation.tab = .directMessages
        try await assertScreenSnapshot(of: sample.host(PhoneShell()), size: .phone)
    }

    func testPhoneInbox() async throws {
        let sample = SampleSession()
        sample.seedInbox()
        sample.navigation.tab = .inbox
        try await assertScreenSnapshot(of: sample.host(PhoneShell()), size: .phone)
    }
    #else
    func testSplitHome() async throws {
        let sample = SampleSession()
        await sample.seedHome()
        try await assertScreenSnapshot(of: home(sample), size: .desktop)
    }

    func testSplitHomeWithNoRooms() async throws {
        let sample = SampleSession()
        sample.coordinator.directory.clear()
        sample.coordinator.directory.apply(.empty)
        sample.coordinator.presence.clear()
        sample.coordinator.unread.clearAll()
        try await assertScreenSnapshot(of: home(sample), size: .desktop)
    }

    private func home(_ sample: SampleSession) -> some View {
        sample.host(SplitShell(homeClock: SampleSession.eventsClock))
            .environment(\.timeZone, SampleSession.oslo)
            .environment(\.locale, Locale(identifier: "en_GB"))
    }

    func testSplitInbox() async throws {
        let sample = SampleSession()
        sample.seedInbox()
        sample.navigation.show(.inbox)
        try await assertScreenSnapshot(of: sample.host(SplitShell()), size: .desktop)
    }

    /// A call in session takes a stage beside its own conversation, and the
    /// dock above the shell leaves the call to it.
    func testSplitCallBesideItsConversation() async throws {
        let sample = SampleSession(account: SampleSession.anaOnThisMac)
        await sample.answerCall(from: SampleSession.priya, video: true)
        XCTAssertEqual(sample.coordinator.calls.state.sessionConversation, .direct(SampleSession.priya))
        sample.navigation.selection = .direct(SampleSession.priya)
        let screen = VStack(spacing: 0) {
            CallDock()
            SplitShell()
        }
        try await assertScreenSnapshot(of: sample.host(screen), size: .callDesktop)
    }

    /// Expanded, the stage takes the conversation's pane and the sidebar stays.
    func testExpandedCallOverItsConversation() async throws {
        let sample = SampleSession(account: SampleSession.anaOnThisMac)
        await sample.answerCall(from: SampleSession.priya, video: true)
        let sid = try XCTUnwrap(sample.coordinator.calls.state.sid)
        sample.callStage.update(sid) { $0.size = .expanded }
        sample.navigation.selection = .direct(SampleSession.priya)
        let screen = VStack(spacing: 0) {
            CallDock()
            SplitShell()
        }
        try await assertScreenSnapshot(of: sample.host(screen), size: .callDesktop)
    }

    /// Away from its conversation, a call in session is a card in the sidebar and the dock is gone.
    func testCallCardInTheSidebarAwayFromItsConversation() async throws {
        let sample = SampleSession(account: SampleSession.anaOnThisMac)
        await sample.answerCall(from: SampleSession.priya, video: true)
        sample.navigation.selection = nil
        let screen = VStack(spacing: 0) {
            CallDock()
            home(sample)
        }
        try await assertScreenSnapshot(of: sample.host(screen), size: .callDesktop)
    }
    #endif
}
