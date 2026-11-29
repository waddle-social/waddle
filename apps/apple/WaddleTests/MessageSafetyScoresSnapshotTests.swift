#if os(macOS)
import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageSafetyScoresSnapshotTests: XCTestCase {
    func testMessageShowsBothSafetyAndQuestionMarkers() throws {
        let sample = SampleSession()
        sample.seedThreadWithSubThread()
        let conversation = ConversationID.room(SampleSession.releaseTrain)
        let timeline = sample.coordinator.timelines.timeline(for: conversation)
        var item = try XCTUnwrap(timeline.item(withID: "reply-1"))
        item.safetyScores = SafetyScores(modelVersion: "sample", scores: [
            SafetyScore(category: .harassment, probability: try XCTUnwrap(SafetyProbability(0.85)), taxonomyVersion: "v1"),
            SafetyScore(category: .isQuestion, probability: try XCTUnwrap(SafetyProbability(0.93)), taxonomyVersion: "v1"),
        ])
        let entry = TimelineFeedEntry(
            item: item, daySeparator: nil, unreadDivider: nil, startsGroup: true, thread: nil, replyParent: nil
        )
        let actions = MessageActionModel(conversation: conversation, composer: ComposerModel(), thread: "root")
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
