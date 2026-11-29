#if os(macOS)
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageEmojiPickerSnapshotTests: XCTestCase {
    func testPickerShowsMatchingEmoji() async throws {
        try await assertPicker(initialQuery: "joy")
    }

    func testPickerShowsRecentEmojiAboveCommonEmoji() async throws {
        try await assertPicker(picks: ["🤩", "🧊", "🚀"])
    }

    private func assertPicker(initialQuery: String = "", picks: [String] = [], testName: String = #function) async throws {
        let suite = "MessageEmojiPickerSnapshotTests.\(UUID())"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        defer { defaults.removePersistentDomain(forName: suite) }
        let recents = RecentEmojiStore(defaults: defaults)
        for emoji in picks { recents.record(emoji) }
        try await assertScreenSnapshot(
            of: MessageEmojiPicker(recents: recents, initialQuery: initialQuery) { _ in }
                // Give the grid the same width with legacy or overlay scroll bars.
                .scrollIndicators(.never)
                .background(Theme.Colors.bg),
            size: CGSize(width: 360, height: 270),
            testName: testName
        )
    }
}
#elseif os(iOS)
import SwiftUI
import XCTest
@testable import Waddle

@MainActor
final class MessageEmojiPickerLayoutTests: XCTestCase {
    func testCloseButtonFitsTheMinimumTouchTarget() {
        let picker = MessageEmojiPicker { _ in }
        let host = UIHostingController(rootView: picker.closeButton)
        let size = host.sizeThatFits(in: CGSize(width: 100, height: 100))

        XCTAssertGreaterThanOrEqual(size.width, Theme.Size.minHitTarget)
        XCTAssertGreaterThanOrEqual(size.height, Theme.Size.minHitTarget)
    }
}
#endif
