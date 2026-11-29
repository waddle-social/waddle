#if os(macOS)
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageFocusSnapshotTests: XCTestCase {
    func testKeyboardFocusRevealsTheToolbarOnAThreadReply() throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        let item = try XCTUnwrap(timeline.item(withID: "reply-1"))
        let entry = TimelineFeedEntry(
            item: item, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
        )
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: "root")
        actions.keyboard.update(rows: [entry.id], newestFirst: false)
        actions.keyboard.move(.up)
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
