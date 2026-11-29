#if os(macOS)
import SwiftUI
import WaddleKit

extension FocusedValues {
    @Entry var messageCommands: FocusedMessageCommands?
}

/// Menu-bar commands apply to the feed or thread that owns keyboard focus.
struct FocusedMessageCommands {
    let available: [MessageAction]
    let text: String?
    let perform: (MessageAction) -> Void
}

struct MessageKeyboardCommands: Commands {
    @FocusedValue(\.messageCommands) private var message

    private struct Shortcut {
        let key: KeyEquivalent
        let action: MessageAction
        var alternate: MessageAction? = nil
    }

    private static let shortcuts = [
        Shortcut(key: "a", action: .addReaction),
        Shortcut(key: "r", action: .reply),
        Shortcut(key: "t", action: .startThread, alternate: .openThread),
        Shortcut(key: "p", action: .pin, alternate: .unpin),
        Shortcut(key: "e", action: .edit),
        Shortcut(key: .delete, action: .delete),
    ]
    private static let modifiers: EventModifiers = [.command, .shift]

    var body: some Commands {
        CommandMenu("Message") {
            ForEach(Self.shortcuts, id: \.key) { shortcut in
                let action = message?.available.first { $0 == shortcut.action || $0 == shortcut.alternate }
                Button(action?.title ?? shortcut.action.title) {
                    if let action { message?.perform(action) }
                }
                .keyboardShortcut(shortcut.key, modifiers: Self.modifiers)
                .disabled(action == nil)
            }
            Button("Copy text") {
                if let text = message?.text { MessagePasteboard.copy(text) }
            }
            .keyboardShortcut("c", modifiers: Self.modifiers)
            .disabled(message?.text == nil)
        }
    }
}
#endif
