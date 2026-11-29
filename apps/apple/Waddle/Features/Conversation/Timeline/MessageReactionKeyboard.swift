#if os(macOS)
import AppKit
import SwiftUI
import WaddleKit

struct MessageReactionKeyboard: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(MessageActionModel.self) private var actions
    @Environment(\.isEnabled) private var isEnabled

    let items: [TimelineItem]

    func body(content: Content) -> some View {
        let isReactionTarget = isReactionTarget
        let candidates = isReactionTarget ? reactionTargets : MessageReactionTargets(items: [])
        return content
            .background {
                if isReactionTarget {
                    ReactionKeyMonitor { event, window in
                        handleReactionKey(event, in: window, candidates: candidates)
                    }
                }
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
        guard isEnabled, navigation.selection == actions.conversation else { return false }
        if actions.conversation.isRoom, case let .thread(rootID) = navigation.inspector {
            return actions.thread == rootID
        }
        return !actions.isThread
    }

    private func handleReactionKey(_ event: NSEvent, in window: NSWindow, candidates: MessageReactionTargets) -> Bool {
        let modifiers = event.modifierFlags
        guard modifiers.isDisjoint(with: [.control, .option, .command]) else { return false }
        let isPlus = event.characters == "+"
        let key = modifiers.contains(.shift) ? nil : reactionKey(for: event.charactersIgnoringModifiers)
        guard isPlus || key != nil else { return false }

        let editor = window.firstResponder as? NSTextView
        let isEditable = editor?.isEditable == true
        let hasPresentation = actions.hasBlockingPresentation(in: navigation) || window.attachedSheet != nil
        let keyboard = actions.keyboard
        if let selectedID = keyboard.reactions.selectedID {
            if hasPresentation || isEditable {
                keyboard.cancelReactions()
                return false
            }
            if isPlus { return true }
            guard let key else { return false }
            if case let .toggle(emoji) = keyboard.react(key, rows: candidates.ids),
               let item = items.first(where: { $0.presentationID == selectedID }) {
                actions.react(emoji, to: item, session: session)
            }
            return true
        }

        guard isPlus, !hasPresentation, let newestID = candidates.newestID else { return false }
        // Like the web, an empty composer may start the mode without losing editor focus.
        if isEditable {
            guard let composer = editor as? ComposerNSTextView, composer.string.isEmpty, !composer.hasMarkedText()
            else { return false }
        }
        keyboard.beginReactions(at: newestID)
        return true
    }

    private func reactionKey(for characters: String?) -> MessageReactionMode.Key? {
        switch characters {
        case String(UnicodeScalar(NSUpArrowFunctionKey)!): .up
        case String(UnicodeScalar(NSDownArrowFunctionKey)!): .down
        case "\u{1b}": .escape
        case "\u{8}", "\u{7f}", String(UnicodeScalar(NSDeleteFunctionKey)!): .delete
        case "1", "2", "3", "4", "5": characters.flatMap(Int.init).map(MessageReactionMode.Key.number)
        default: nil
        }
    }
}
#endif
