import SwiftUI
import WaddleKit

#if os(macOS)
private struct MessageFocusAnnouncementKey: EnvironmentKey {
    static let defaultValue: @MainActor (String) -> Void = { AccessibilityNotification.Announcement($0).post() }
}

extension EnvironmentValues {
    var announceMessageFocus: @MainActor (String) -> Void {
        get { self[MessageFocusAnnouncementKey.self] }
        set { self[MessageFocusAnnouncementKey.self] = newValue }
    }
}
#endif

/// Preserve the message's actions and expose controls that need their own focus.
struct MessageRowAccessibility: ViewModifier {
    #if os(macOS)
    @Environment(\.announceMessageFocus) private var announceMessageFocus
    @Environment(MessageActionModel.self) private var actionModel
    #endif
    let id: String
    let label: String
    let actions: MessageAccessibilityActions
    let media: MessageMedia
    let loadMedia: () -> Void
    let isKeyboardFocused: Bool
    let hasInlineControls: Bool

    func body(content: Content) -> some View {
        messageAccessibility(content)
            #if os(macOS)
            .onChange(of: isKeyboardFocused, initial: true) { _, focused in
                if focused, actionModel.keyboard.takeAnnouncement(for: id) { announceMessageFocus(label) }
            }
            #endif
    }

    @ViewBuilder
    private func messageAccessibility(_ content: Content) -> some View {
        if let withheld = media.withheld {
            content.accessibilityRepresentation {
                VStack(alignment: .leading) {
                    messageElement(Text(label))
                    WithheldMediaCard(media: withheld, load: loadMedia)
                }
            }
        } else if hasInlineControls {
            messageElement(content, children: .contain)
        } else {
            messageElement(content, children: media.linkPreviews.contains { $0.playback != nil } ? .contain : .ignore)
        }
    }

    private func messageElement(_ content: some View, children: AccessibilityChildBehavior = .ignore) -> some View {
        content
            .accessibilityElement(children: children)
            .accessibilityLabel(Text(label))
            .accessibilityAddTraits(isKeyboardFocused ? .isSelected : [])
            .modifier(actions)
    }
}
