import Foundation
import Observation
import WaddleKit

/// Message actions for one timeline (a conversation or a thread): what
/// rows trigger and the confirmations the screen presents.
@MainActor
@Observable
final class MessageActionModel {
    let conversation: ConversationID
    let composer: ComposerModel
    /// The thread these rows are in, or nil for the main feed. Inside a
    /// thread "Reply in thread" opens a reply's sub-thread.
    let thread: String?
    var isThread: Bool { thread != nil }
    #if os(macOS)
    let keyboard = MessageKeyboardFocus()
    #endif

    var keyboardFocusedMessageID: String? {
        #if os(macOS)
        keyboard.selectedID
        #else
        nil
        #endif
    }

    var pendingDeletion: TimelineItem?
    var pendingRemoval: TimelineItem?
    var removalReason = ""
    /// The row whose full emoji picker is open.
    var reactionTarget: TimelineItem?
    /// The row whose safety-score breakdown is open.
    var safetyScoresTarget: TimelineItem?
    /// The sticker pack open in a sheet.
    var stickerPackTarget: StickerPackLocation?
    var errorMessage: String?
    /// A row the timeline should scroll to, then clear.
    var scrollRequest: String?
    /// A row briefly highlighted after scrolling to it.
    private(set) var highlightedID: String?
    /// Incremented to ask the composer to take focus.
    private(set) var focusRequest = 0

    /// The row whose hover toolbar the pointer is on. That toolbar floats
    /// over the row above its own, so while it is held no other row shows
    /// one. Released when the pointer leaves it or the row goes away.
    private(set) var heldToolbarRow: String?
    @ObservationIgnored private var highlightTask: Task<Void, Never>?

    init(conversation: ConversationID, composer: ComposerModel, thread: String?) {
        self.conversation = conversation
        self.composer = composer
        self.thread = thread
    }

    func holdToolbar(of row: String) {
        heldToolbarRow = row
    }

    func releaseToolbar(of row: String) {
        if heldToolbarRow == row {
            heldToolbarRow = nil
        }
    }

    /// `row` shows its toolbar while held, else while hovered and no other
    /// row's is held.
    func showsToolbar(of row: String, isRowHovered: Bool) -> Bool {
        guard let heldToolbarRow else { return isRowHovered }
        return heldToolbarRow == row
    }

    func context(for entry: TimelineFeedEntry, session: SessionCoordinator) -> MessageActionContext {
        MessageActionContext(
            thread: thread, replyCount: entry.replyCount,
            isPinned: session.isPinned(entry.item), pinning: session.pinAccess(for: entry.item)
        )
    }

    func hasBlockingPresentation(in navigation: NavigationModel) -> Bool {
        navigation.sheet != nil || navigation.isQuickSwitcherPresented
            || pendingDeletion != nil || pendingRemoval != nil || errorMessage != nil
            || reactionTarget != nil || safetyScoresTarget != nil || stickerPackTarget != nil
    }

    func openThread(of item: TimelineItem, navigation: NavigationModel, placement: ConversationInspectorPlacement) {
        guard let root = item.threadTarget(inside: thread) else { return }
        navigation.openThread(root, in: item.conversation, usesInspector: placement.usesInspector, from: thread)
    }

    func focusComposer() {
        #if os(macOS)
        keyboard.clear()
        #endif
        focusRequest += 1
    }

    /// Runs a row action from the toolbar, the menu or VoiceOver.
    func perform(_ action: MessageAction, on item: TimelineItem, session: SessionCoordinator, openThread: () -> Void) {
        #if os(macOS)
        keyboard.cancelReactions()
        #endif
        switch action {
        case let .react(emoji): react(emoji, to: item, session: session)
        case .addReaction: pickReaction(for: item)
        case .reply: reply(to: item, authorName: session.names.authorName(of: item))
        case .startThread, .openThread: openThread()
        case .pin, .unpin: setPinned(action == .pin, item, session: session)
        case .edit: edit(item)
        case .delete: requestDeletion(of: item)
        }
    }

    func reply(to item: TimelineItem, authorName: String? = nil) {
        composer.beginReply(to: item, authorName: authorName)
        focusComposer()
    }

    func edit(_ item: TimelineItem) {
        composer.beginEdit(item)
        focusComposer()
    }

    func pickReaction(for item: TimelineItem) {
        reactionTarget = item
    }

    func showSafetyScores(for item: TimelineItem) {
        safetyScoresTarget = item
    }

    func showStickerPack(_ location: StickerPackLocation) {
        stickerPackTarget = location
    }

    func requestDeletion(of item: TimelineItem) {
        pendingDeletion = item
    }

    func requestRemoval(of item: TimelineItem) {
        removalReason = ""
        pendingRemoval = item
    }

    /// XEP-0444 sends our full set, so toggle against the freshest row, not
    /// a snapshot a picker may have held while other reactions arrived.
    func react(_ emoji: String, to item: TimelineItem, session: SessionCoordinator) {
        react(emoji, to: item.presentationID, session: session)
    }

    #if os(macOS)
    func ownsReactionKeyboard(in navigation: NavigationModel) -> Bool {
        guard navigation.selection == conversation else { return false }
        if conversation.isRoom, case let .thread(rootID) = navigation.inspector {
            return thread == rootID
        }
        return !isThread
    }

    func react(
        _ emoji: String, toKeyboardSelection id: String, session: SessionCoordinator, navigation: NavigationModel
    ) {
        react(emoji, to: id, session: session) { item in
            self.ownsReactionKeyboard(in: navigation) && !self.hasBlockingPresentation(in: navigation)
                && MessageReactionTargets.isEligible(
                    item, editingID: self.composer.editing?.presentationID, deliveryState: session.deliveries.state(of:)
                )
        }
    }
    #endif

    private func react(
        _ emoji: String, to id: String, session: SessionCoordinator, canDispatch: @escaping (TimelineItem) -> Bool = { _ in true }
    ) {
        Task {
            guard let current = session.currentMessage(withPresentationID: id, in: conversation, thread: thread),
                  current.tombstone == nil, canDispatch(current) else { return }
            let succeeded = await session.toggleReaction(emoji, on: current)
            if !succeeded {
                errorMessage = "Couldn't update the reaction. Try again."
            }
        }
    }

    func setPinned(_ pinned: Bool, _ item: TimelineItem, session: SessionCoordinator) {
        Task {
            let succeeded = await session.setPinned(pinned, item)
            if !succeeded {
                errorMessage = pinned ? "Couldn't pin the message." : "Couldn't unpin the message."
            }
        }
    }

    /// XEP-0424 retraction of an own message.
    func delete(_ item: TimelineItem, session: SessionCoordinator) async {
        pendingDeletion = nil
        let succeeded = await session.retract(item)
        if !succeeded {
            errorMessage = "Couldn't delete the message. Try again."
        }
    }

    /// XEP-0425 moderation of someone else's message.
    func remove(_ item: TimelineItem, reason: String, session: SessionCoordinator) async {
        pendingRemoval = nil
        let trimmed = reason.trimmingCharacters(in: .whitespacesAndNewlines)
        let succeeded = await session.moderate(item, reason: trimmed.isEmpty ? nil : trimmed)
        if !succeeded {
            errorMessage = "Couldn't remove the message. Try again."
        }
    }

    func showMessage(_ id: String) {
        scrollRequest = id
    }

    func highlight(_ id: String) {
        highlightedID = id
        highlightTask?.cancel()
        highlightTask = Task { [weak self] in
            try? await Task.sleep(nanoseconds: 1_600_000_000)
            guard !Task.isCancelled else { return }
            self?.highlightedID = nil
        }
    }
}
