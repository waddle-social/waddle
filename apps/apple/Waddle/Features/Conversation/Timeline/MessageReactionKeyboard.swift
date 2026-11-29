#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit

struct MessageReactionKeyboard: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.isEnabled) private var isEnabled
    @Environment(\.announceMessageFocus) private var announce

    let items: [TimelineItem]
    let hasTimelineFocus: Bool
    let focusOwner: ReactionKeyMonitor.FocusOwner

    func body(content: Content) -> some View {
        let isReactionTarget = isReactionTarget
        let candidates = isReactionTarget ? reactionTargets : MessageReactionTargets(items: [])
        let handle: ((NSEvent, NSWindow) -> Bool)? = isReactionTarget ? { event, window in
            handleReactionKey(event, in: window, candidates: candidates)
        } : nil
        return content
            .background {
                ReactionKeyMonitor(focusOwner: focusOwner, handle: handle)
            }
            .onChange(of: candidates) { _, candidates in
                actions.keyboard.updateReactions(rows: candidates.ids, newestID: candidates.newestID)
            }
            .onChange(of: isReactionTarget) { _, isTarget in
                if !isTarget { actions.keyboard.cancelReactions() }
            }
    }

    private var reactionTargets: MessageReactionTargets {
        MessageReactionTargets(
            items: items, threadRootID: actions.thread, editingID: actions.composer.editing?.presentationID,
            deliveryState: session.deliveries.state(of:)
        )
    }

    private var isReactionTarget: Bool {
        isEnabled && actions.ownsReactionKeyboard(in: navigation)
    }

    private func handleReactionKey(_ event: NSEvent, in window: NSWindow, candidates: MessageReactionTargets) -> Bool {
        let modifiers = event.modifierFlags
        guard isReactionTarget, modifiers.isDisjoint(with: [.control, .option, .command]) else { return false }
        let isPlus = event.characters == "+"
        let key = reactionKey(for: event)
        guard isPlus || key != nil else { return false }

        let responder = window.firstResponder
        let timelineOwnsKey = (responder == nil || responder === window || hasTimelineFocus) && focusOwner.ownsFirstResponder
        let hasPresentation = actions.hasBlockingPresentation(in: navigation) || window.attachedSheet != nil
        let keyboard = actions.keyboard
        if let selectedID = keyboard.reactions.selectedID {
            if hasPresentation || !timelineOwnsKey {
                keyboard.cancelReactions()
                return false
            }
            if isPlus { return true }
            guard let key else { return false }
            if case let .toggle(emoji) = keyboard.react(key, rows: candidates.ids) {
                actions.react(emoji, toKeyboardSelection: selectedID, session: session, navigation: navigation)
            }
            return true
        }

        guard isPlus, !hasPresentation, let newestID = candidates.newestID,
              timelineOwnsKey || isEmptyComposer(responder) else { return false }
        keyboard.beginReactions(at: newestID)
        let bindings = MessageActions.quickReactions.enumerated().map { "\($0.offset + 1) \($0.element)" }.joined(separator: ", ")
        announce("Reaction mode. Use the arrow keys to select a message. \(bindings). Press Escape or Delete to exit.")
        return true
    }

    private func isEmptyComposer(_ responder: NSResponder?) -> Bool {
        guard let editor = responder as? ComposerNSTextView, editor.composerID == ObjectIdentifier(actions.composer),
              editor.isEditable, editor.string.isEmpty, !editor.hasMarkedText() else { return false }
        let composer = actions.composer
        return composer.text.isEmpty && !composer.isEditing && composer.reply == nil && composer.attachments.isEmpty
    }

    private func reactionKey(for event: NSEvent) -> MessageReactionMode.Key? {
        if let characters = event.characters, ["1", "2", "3", "4", "5"].contains(characters),
           let number = Int(characters) {
            return .number(number)
        }
        guard !event.modifierFlags.contains(.shift) else { return nil }
        return switch event.charactersIgnoringModifiers {
        case String(UnicodeScalar(NSUpArrowFunctionKey)!): .up
        case String(UnicodeScalar(NSDownArrowFunctionKey)!): .down
        case "\u{1b}": .escape
        case "\u{8}", "\u{7f}", String(UnicodeScalar(NSDeleteFunctionKey)!): .delete
        default: nil
        }
    }
}
#endif
