import Foundation
import Testing
import WaddleKit
@testable import WaddleKitTestSupport

@Suite("Message reaction targets")
struct MessageReactionTargetsTests {
    @Test(arguments: [Tombstone.retracted, .moderated(by: nil, reason: nil)])
    func excludesTombstones(_ tombstone: Tombstone) {
        var deleted = item("deleted", at: 2)
        deleted.tombstone = tombstone
        let targets = MessageReactionTargets(items: [item("live"), deleted])
        #expect(targets.ids == ["row-live"])
        #expect(targets.newestID == "row-live")
    }

    @Test func excludesCallAnchors() {
        var call = item("call")
        call.message.from = JID(bare: room, resource: nil)
        call.message.callThread = CallThreadAnchor(kind: .room, hasVideo: false)
        #expect(call.callAnchor != nil)
        #expect(call.actionTargetID != nil)
        #expect(MessageReactionTargets(items: [call]).ids.isEmpty)
    }

    @Test func excludesRowsWithoutAnActionTarget() {
        var untargetable = item("untargetable")
        untargetable.message.identity = MessageIdentity(messageID: untargetable.id)
        #expect(MessageReactionTargets(items: [untargetable]).ids.isEmpty)
    }

    @Test func excludesTheRowBeingEditedByPresentationID() {
        let edited = item("edited")
        let targets = MessageReactionTargets(items: [edited, item("other")], editingID: edited.presentationID)
        #expect(targets.ids == ["row-other"])
    }

    @Test(arguments: [DeliveryState.sending, .queued, .failed])
    func excludesUndeliveredOwnMessages(_ state: DeliveryState) {
        let own = item("own", isMine: true)
        let targets = MessageReactionTargets(items: [own, item("other")]) { id in
            #expect(id == own.id)
            return state
        }
        #expect(targets.ids == ["row-other"])
    }

    @Test func anOwnLocalEchoRequiresDelivery() {
        var echo = item("echo", isMine: true)
        echo.isLocalEcho = true
        #expect(MessageReactionTargets(items: [echo]).ids.isEmpty)
        #expect(MessageReactionTargets(items: [echo]) { _ in .sent }.ids == ["row-echo"])
        #expect(MessageReactionTargets(items: [echo]) { _ in .acknowledged }.ids == ["row-echo"])
        #expect(MessageReactionTargets(items: [item("archived", isMine: true)]).ids == ["row-archived"])
    }

    @Test func putsTheThreadRootFirstAndKeepsReplyOrder() {
        let root = item("root")
        let first = item("first", at: 1)
        let second = item("second", at: 2)
        let olderFirst = MessageReactionTargets(items: [root, first, second], threadRootID: root.id)
        let newerFirst = MessageReactionTargets(items: [second, first, root], threadRootID: root.id)
        #expect(olderFirst.ids == ["row-root", "row-first", "row-second"])
        #expect(newerFirst.ids == ["row-root", "row-second", "row-first"])
        #expect(newerFirst.newestID == "row-second")
    }

    @Test func picksTheNewestByTimeAndBreaksTiesByLastInNavigationOrder() {
        let root = item("root", at: 4)
        let latest = item("latest", at: 4)
        let older = item("older", at: 1)
        #expect(MessageReactionTargets(items: [latest, older]).newestID == "row-latest")
        #expect(MessageReactionTargets(items: [older, latest, root], threadRootID: root.id).newestID == "row-latest")
        #expect(MessageReactionTargets(items: []).newestID == nil)
    }

    private func item(_ id: String, at time: TimeInterval = 0, isMine: Bool = false) -> TimelineItem {
        let message = roomMessage(id, from: "bob", stanzaID: id)
        return TimelineItem(
            id: id, presentationID: "row-\(id)", conversation: roomConversation,
            isMine: isMine, message: message, body: id, receivedAt: Date(timeIntervalSince1970: time)
        )
    }
}
