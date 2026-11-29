import SwiftUI
import WaddleKit

/// Handles Escape after focused controls and their native presentations.
struct InspectorEscapeShortcut: ViewModifier {
    @Environment(\.isEnabled) private var isEnabled
    @Environment(NavigationModel.self) private var navigation

    let inspectorIsVisible: Bool

    func body(content: Content) -> some View {
        content.background {
            if canDismiss {
                Button("Close panel", action: dismiss)
                    .keyboardShortcut(.cancelAction)
                    .frame(width: 0, height: 0)
                    .opacity(0)
                    .accessibilityHidden(true)
            }
        }
    }

    private var canDismiss: Bool {
        #if os(iOS)
        guard UIDevice.current.userInterfaceIdiom == .pad else { return false }
        #endif
        return ConversationEscape.target(
            hasPresentation: !isEnabled || navigation.sheet != nil || navigation.isQuickSwitcherPresented,
            hasInspector: inspectorIsVisible
        ) == .inspector
    }

    private func dismiss() {
        #if os(macOS)
        if let event = NSApp.currentEvent, event.type == .keyDown, event.isARepeat { return }
        #endif
        guard canDismiss else { return }
        navigation.dismissInspectorLevel()
    }
}
