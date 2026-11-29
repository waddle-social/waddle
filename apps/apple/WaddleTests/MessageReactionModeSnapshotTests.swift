#if os(macOS)
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageReactionModeSnapshotTests: XCTestCase {
    func testQuickReactionKeycapsOnTheFocusedRow() throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        let item = try XCTUnwrap(timeline.item(withID: "reply-1"))
        let entry = TimelineFeedEntry(
            item: item, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
        )
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: "root")
        actions.keyboard.beginReactions(at: entry.id)
        assertHuddleSnapshot(
            of: sample.host(
                MessageRow(entry: entry, showsThreadChip: false) { _ in }
                    .padding(.vertical, Theme.Spacing.l)
                    .environment(actions)
            ),
            width: 420
        )
    }
}
#endif
