#if os(macOS)
import Observation
import WaddleKit

@MainActor
@Observable
final class MessageKeyboardFocus {
    @ObservationIgnored private var cursor = MessageFocus()
    @ObservationIgnored private var lastAnnouncedID: String?
    private(set) var id: String?
    /// The row presented as selected while the native responder retains its focus.
    private(set) var selectedID: String?
    private(set) var reactions = MessageReactionMode()

    func update(rows: [String], newestFirst: Bool) {
        cursor.update(rows: rows, newestFirst: newestFirst)
        publish()
    }

    @discardableResult
    func move(_ direction: MessageFocus.Direction) -> Bool {
        cursor.move(direction)
        publish()
        return id != nil
    }

    func clear() {
        if reactions.selectedID != nil { reactions.cancel() }
        clearMessageFocus()
    }

    func clearMessageFocus() {
        cursor.clear()
        publish()
    }

    func beginReactions(at newestID: String) {
        reactions.begin(at: newestID)
        publish()
    }

    func updateReactions(rows: [String], newestID: String?) {
        guard reactions.selectedID != nil else { return }
        reactions.update(rows: rows, newestID: newestID)
        publish()
    }

    func cancelReactions() {
        guard reactions.selectedID != nil else { return }
        reactions.cancel()
        publish()
    }

    func react(_ key: MessageReactionMode.Key, rows: [String]) -> MessageReactionMode.Effect {
        let effect = reactions.handle(key, rows: rows)
        publish()
        return effect
    }

    func takeAnnouncement(for rowID: String) -> Bool {
        guard selectedID == rowID, lastAnnouncedID != rowID else { return false }
        lastAnnouncedID = rowID
        return true
    }

    private func publish() {
        if id != cursor.id { id = cursor.id }
        let selection = reactions.selectedID ?? id
        guard selectedID != selection else { return }
        lastAnnouncedID = nil
        selectedID = selection
    }
}
#endif
