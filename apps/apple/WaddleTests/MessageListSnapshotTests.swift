import SwiftUI
import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class MessageListSnapshotTests: XCTestCase {
    func testLongMarkerAndFollowingBulletFitANarrowBubble() throws {
        let items = [
            RichListItem(marker: .number(String(repeating: "9", count: 70)), indentation: 0,
                         segments: [RichSegment(text: "x", styles: [])]),
            RichListItem(marker: .bullet, indentation: 0, segments: [RichSegment(text: "Buy milk", styles: [])]),
        ]
        let renderer = ImageRenderer(content: MessageRichList(items: items) { item, _ in
            Text(item.segments.map(\.text).joined())
                .huddleText(Theme.Typography.message)
                .fixedSize(horizontal: false, vertical: true)
        })
        renderer.proposedSize = ProposedViewSize(width: 120, height: nil)
        let image = try XCTUnwrap(renderer.cgImage)
        XCTAssertLessThanOrEqual(image.width, 120)
        XCTAssertGreaterThan(image.height, 40, "The long marker should wrap within the bubble.")
    }

    func testBulletedAndNumberedListsInMessageBody() throws {
        let sample = SampleSession()
        let body = """
        Before the hike:
        - Pack a windproof jacket and enough water for the whole trail.
          - Bring a bottle for the refills.
        - Check the forecast.

        9. Meet by the bridge.
        10. Follow the trail signs.
        """
        let message = WireMessage(
            type: .groupchat, from: SampleSession.general.with(resource: "priya"), to: nil,
            identity: MessageIdentity(messageID: "lists", originID: nil, stanzaID: nil, stanzaIDs: []),
            body: body
        )
        let item = TimelineItem(
            id: "lists", conversation: .room(SampleSession.general), isMine: false, message: message, body: body
        )
        let presentation = try XCTUnwrap(MessageBodyPresentation(
            item: item, account: sample.coordinator.account,
            channels: sample.coordinator.directory.channels, actor: "Priya"
        ))
        assertHuddleSnapshot(
            of: sample.host(MessageRichBody(
                presentation: presentation, showsEditedMark: false, isSelectable: false, openRoom: { _ in }
            ))
            .padding(Theme.Spacing.m),
            width: 330
        )
    }
}
