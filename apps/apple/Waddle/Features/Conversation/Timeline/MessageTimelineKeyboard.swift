import SwiftUI
import WaddleKit

extension View {
    @ViewBuilder
    func messageTimelineKeyboard(
        entries: [TimelineFeedEntry], newestFirst: Bool, reveal: @escaping (String) -> Void
    ) -> some View {
        #if os(macOS)
        modifier(MessageTimelineKeyboard(entries: entries, newestFirst: newestFirst, reveal: reveal))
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
    @Environment(\.isEnabled) private var isEnabled
    @FocusState private var hasKeyboard: Bool
    @State private var focusOwner = ReactionKeyMonitor.FocusOwner()
    private var placement = ConversationInspectorPlacement()

    let entries: [TimelineFeedEntry]
    let reveal: (String) -> Void
    private let rows: Rows

    private struct Rows: Equatable {
        let ids: [String]
        let newestFirst: Bool
    }

    init(entries: [TimelineFeedEntry], newestFirst: Bool, reveal: @escaping (String) -> Void) {
        self.entries = entries
        self.reveal = reveal
        rows = Rows(ids: entries.filter(\.acceptsKeyboardFocus).map(\.id), newestFirst: newestFirst)
    }

    func body(content: Content) -> some View {
        keyboardSurface(content)
            .modifier(MessageReactionKeyboard(items: entries.map(\.item), hasTimelineFocus: hasKeyboard, focusOwner: focusOwner))
            .onChange(of: rows, initial: true) { _, rows in
                actions.keyboard.update(rows: rows.ids, newestFirst: rows.newestFirst)
            }
            .onChange(of: actions.keyboard.id, initial: true) { _, id in
                if id != nil { hasKeyboard = true }
            }
            .onChange(of: actions.keyboard.selectedID, initial: true) { _, id in
                if let id { reveal(id) }
            }
            .onChange(of: hasKeyboard) { _, focused in
                if !focused { actions.keyboard.clearMessageFocus() }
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
            .focusedValue(\.messageCommands, FocusedMessageCommands(resolve: commandTarget))
            .focusedValue(\.hasTimelineMessageFocus, actions.keyboard.id != nil)
            .onKeyPress(keys: [.upArrow, .downArrow, .escape], phases: [.down, .repeat], action: handle)
    }

    private func handle(_ press: KeyPress) -> KeyPress.Result {
        guard press.modifiers.isDisjoint(with: [.shift, .control, .option, .command]),
              !actions.hasBlockingPresentation(in: navigation) else {
            return .ignored
        }
        if press.key == .escape, actions.keyboard.id != nil {
            if press.phase != .repeat { actions.focusComposer() }
            return .handled
        }
        guard press.key == .upArrow || press.key == .downArrow else { return .ignored }
        let previous = actions.keyboard.id
        guard actions.keyboard.move(press.key == .upArrow ? .up : .down) else { return .ignored }
        if let previous, previous == actions.keyboard.id { reveal(previous) }
        return .handled
    }

    private func commandTarget() -> FocusedMessageCommands.Target? {
        guard hasKeyboard, focusOwner.ownsFirstResponder, isEnabled, navigation.selection == actions.conversation,
              !actions.hasBlockingPresentation(in: navigation),
              let id = actions.keyboard.selectedID, let entry = entries.first(where: { $0.id == id }),
              let item = session.currentMessage(withPresentationID: id, in: actions.conversation, thread: actions.thread),
              item.tombstone == nil else { return nil }
        let available = MessageActions.toolbar(
            for: item, in: actions.context(for: entry, session: session),
            isBeingEdited: actions.composer.editing?.presentationID == entry.id, maxButtons: .max
        )
        return FocusedMessageCommands.Target(available: available, text: MessageContent.visibleBody(of: item)) { action in
            actions.perform(action, on: item, session: session) {
                actions.openThread(of: item, navigation: navigation, placement: placement)
            }
        }
    }
}

private extension TimelineFeedEntry {
    var acceptsKeyboardFocus: Bool { item.callAnchor == nil || item.tombstone != nil }
}
#endif
