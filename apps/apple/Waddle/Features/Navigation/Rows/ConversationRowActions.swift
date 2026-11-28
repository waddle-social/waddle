import SwiftUI
import WaddleKit

extension View {
    /// Context menu and swipe actions shared by every conversation row.
    func conversationRowActions(_ conversation: ConversationID, style: ConversationLinkStyle) -> some View {
        modifier(ConversationRowActions(conversation: conversation, style: style))
    }
}

/// Mark as read, notification mode and details for one conversation.
struct ConversationRowActions: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @State private var notificationSave = NotificationSettingsSave()
    let conversation: ConversationID
    let style: ConversationLinkStyle

    func body(content: Content) -> some View {
        content
            .contextMenu {
                markReadButton
                notifyModeMenu
                Divider()
                Button {
                    ConversationDetailsOpener.open(conversation, style: style, navigation: navigation)
                } label: {
                    Label("Open details", systemImage: "info.circle")
                }
            }
            .swipeActions(edge: .leading, allowsFullSwipe: true) {
                markReadButton
                    .tint(Theme.Colors.info)
            }
            .swipeActions(edge: .trailing, allowsFullSwipe: false) {
                muteButton
                    .tint(Theme.Colors.fgSoft)
            }
            .background {
                Color.clear
                    .alert("Something went wrong", isPresented: notificationErrorBinding) {
                        Button("OK", role: .cancel) { notificationSave.dismissError() }
                    } message: {
                        Text(notificationSave.errorMessage ?? "")
                    }
            }
    }

    private var markReadButton: some View {
        Button {
            let session = self.session
            let conversation = self.conversation
            Task { await session.markDisplayed(conversation) }
        } label: {
            Label("Mark as read", systemImage: "envelope.open")
        }
        .disabled(!hasUnread)
    }

    private var muteButton: some View {
        let isMuted = session.directory.notifyMode(for: conversation) == .never
        return Button {
            saveNotificationSetting { try await session.toggleNotifyMute(for: conversation) }
        } label: {
            if isMuted {
                Label("Unmute", systemImage: "bell")
            } else {
                Label("Mute", systemImage: "bell.slash")
            }
        }
        .disabled(notificationSave.isSaving)
    }

    private var hasUnread: Bool {
        session.unread.count(for: conversation) > 0 || session.unread.mentions.contains(conversation)
    }

    private var notifyModeMenu: some View {
        let current = session.directory.notifyMode(for: conversation)
        return Menu {
            ForEach(NotifyModeLabels.ordered, id: \.self) { mode in
                Button {
                    saveNotificationSetting { try await session.setNotifyMode(mode, for: conversation) }
                } label: {
                    if mode == current {
                        Label(NotifyModeLabels.title(mode), systemImage: "checkmark")
                    } else {
                        Text(NotifyModeLabels.title(mode))
                    }
                }
            }
        } label: {
            Label("Notifications", systemImage: NotifyModeLabels.symbol(current))
        }
        .disabled(notificationSave.isSaving)
    }

    private var notificationErrorBinding: Binding<Bool> {
        Binding(
            get: { notificationSave.errorMessage != nil },
            set: { if !$0 { notificationSave.dismissError() } }
        )
    }

    private func saveNotificationSetting(_ change: @escaping @MainActor () async throws -> Void) {
        Task { await notificationSave.perform(for: conversation, change) }
    }
}

/// "Open details" from a row: the inspector beside the conversation on
/// iPad/Mac, a pushed details screen on iPhone.
@MainActor
enum ConversationDetailsOpener {
    static func open(_ conversation: ConversationID, style: ConversationLinkStyle, navigation: NavigationModel) {
        switch style {
        case .phone:
            navigation.open(conversation)
            navigation.showDetails(of: conversation, usesInspector: false)
        case .sidebar:
            navigation.open(conversation)
            navigation.inspector = .details
        }
    }
}
