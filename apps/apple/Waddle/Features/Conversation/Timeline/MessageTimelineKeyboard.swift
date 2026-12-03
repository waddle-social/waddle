import SwiftUI
import WaddleKit

extension View {
    @ViewBuilder
    func messageTimelineKeyboard(
        feed: TimelineFeed,
        moveBeyondWindow: MessageFocus.WindowMove? = nil,
        reveal: @escaping (String) -> Void
    ) -> some View {
        #if os(macOS)
        modifier(MessageTimelineKeyboard(feed: feed, moveBeyondWindow: moveBeyondWindow, reveal: reveal))
        #else
        self
        #endif
    }
}

#if os(macOS)
/// One focus target for the scroll view, independent of which lazy rows are mounted.
struct MessageTimelineKeyboard: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(MessageActionModel.self) private var actions
    @FocusState private var hasKeyboard: Bool
    private var placement = ConversationInspectorPlacement()

    let feed: TimelineFeed
    let moveBeyondWindow: MessageFocus.WindowMove?
    let reveal: (String) -> Void

    init(feed: TimelineFeed, moveBeyondWindow: MessageFocus.WindowMove? = nil, reveal: @escaping (String) -> Void) {
        self.feed = feed
        self.moveBeyondWindow = moveBeyondWindow
        self.reveal = reveal
    }

    func body(content: Content) -> some View {
        keyboardSurface(content)
            .onChange(of: feed, initial: true) { _, feed in
                actions.keyboard.update(
                    rows: feed.keyboardRowIDs, newestFirst: feed.newestFirst, moveBeyondWindow: moveBeyondWindow
                )
            }
            .onChange(of: actions.keyboard.id, initial: true) { _, id in
                if let id {
                    hasKeyboard = true
                    reveal(id)
                }
            }
            .onChange(of: hasKeyboard) { _, focused in
                if !focused { actions.keyboard.clear() }
            }
    }

    @ViewBuilder
    private func keyboardSurface(_ content: Content) -> some View {
        // Opening the inspector leaves its composer unfocused.
        if actions.isThread {
            focusTarget(content)
        } else {
            content.background(alignment: .topLeading) { cursorTarget }
        }
    }

    @ViewBuilder
    private var cursorTarget: some View {
        // Keep the feed's usual focus and scroll geometry until the composer hands over.
        if actions.keyboard.id != nil {
            focusTarget(Color.clear.frame(width: 1, height: 1))
                .accessibilityHidden(true)
        }
    }

    private func focusTarget(_ view: some View) -> some View {
        view
            .focusable(interactions: .edit)
            .focusEffectDisabled()
            .focused($hasKeyboard)
            .focusedValue(\.messageCommands, commands)
            .onKeyPress(keys: [.upArrow, .downArrow, .escape], phases: [.down, .repeat], action: handle)
    }

    private func handle(_ press: KeyPress) -> KeyPress.Result {
        guard press.modifiers.intersection([.shift, .control, .option, .command]).isEmpty else { return .ignored }
        if press.key == .escape {
            guard actions.keyboard.id != nil else { return .ignored }
            actions.focusComposer()
        } else {
            let previous = actions.keyboard.id
            guard actions.keyboard.move(press.key == .upArrow ? .up : .down) else { return .ignored }
            if let previous, previous == actions.keyboard.id { reveal(previous) }
        }
        return .handled
    }

    private var commands: FocusedMessageCommands? {
        guard let id = actions.keyboard.id, let entry = feed.entries.first(where: { $0.id == id }),
              entry.item.tombstone == nil
        else { return nil }
        let item = entry.item
        let available = MessageActions.toolbar(
            for: item, in: actions.context(for: entry, session: session),
            isBeingEdited: actions.composer.editing?.presentationID == id, maxButtons: .max
        )
        return FocusedMessageCommands(available: available, text: MessageContent.visibleBody(of: item)) { action in
            actions.perform(action, on: item, session: session) {
                actions.openThread(of: item, navigation: navigation, placement: placement)
            }
        }
    }
}

@MainActor
@Observable
final class MessageKeyboardFocus {
    @ObservationIgnored private var cursor = MessageFocus()
    @ObservationIgnored private var moveBeyondWindow: MessageFocus.WindowMove?
    private(set) var id: String?

    func update(rows: [String], newestFirst: Bool, moveBeyondWindow: MessageFocus.WindowMove? = nil) {
        self.moveBeyondWindow = moveBeyondWindow
        cursor.update(rows: rows, newestFirst: newestFirst)
        publish()
    }

    @discardableResult
    func move(_ direction: MessageFocus.Direction) -> Bool {
        let handled = cursor.move(direction, beyondWindow: moveBeyondWindow)
        publish()
        return handled
    }

    func clear() {
        cursor.clear()
        publish()
    }

    private func publish() {
        if cursor.id != id { id = cursor.id }
    }
}
#endif
