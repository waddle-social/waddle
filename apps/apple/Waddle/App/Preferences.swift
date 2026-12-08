import Foundation
import Observation
import SwiftUI
import WaddleKit

/// User preferences persisted in UserDefaults.
@MainActor
@Observable
final class Preferences {
    /// Where the newest message sits. `social` flips the timeline so the
    /// newest message leads and the composer sits above it, as the web
    /// client's "Newest at top" scroll direction does.
    enum MessageOrder: String, CaseIterable, Identifiable {
        case chat
        case social

        var id: String { rawValue }

        var title: String {
            switch self {
            case .chat: return "Chat"
            case .social: return "Social"
            }
        }

        var subtitle: String {
            switch self {
            case .chat: return "Newest at bottom"
            case .social: return "Newest at top"
            }
        }

        var isNewestFirst: Bool { self == .social }
    }

    /// How the sidebar lists servers on this device: every server's spaces
    /// and rooms in one list, or one server at a time with its name in the
    /// header as the switcher.
    enum ServersView: String, CaseIterable, Identifiable {
        case together
        case isolated

        var id: String { rawValue }

        var title: String {
            switch self {
            case .together: return "All servers together"
            case .isolated: return "One server at a time"
            }
        }

        var subtitle: String {
            switch self {
            case .together: return "One list of every server's spaces and rooms."
            case .isolated: return "Pick a server from its name at the top; the list stays on it."
            }
        }
    }

    var serversView: ServersView {
        didSet { defaults.set(serversView.rawValue, forKey: Keys.serversView) }
    }

    /// The server an isolated view shows, when it is still listed.
    var activeServer: String? {
        didSet { defaults.set(activeServer, forKey: Keys.activeServer) }
    }

    var appearance: AppearancePreference {
        didSet { defaults.set(appearance.rawValue, forKey: Keys.appearance) }
    }

    /// XEP-0085 chat states (typing indicators). XEP-0085 requires the
    /// user be able to disable them.
    var sendsChatStates: Bool {
        didSet { defaults.set(sendsChatStates, forKey: Keys.chatStates) }
    }

    /// XEP-0333 displayed markers. Cross-device read sync (XEP-0490) is
    /// independent of this and always on.
    var sendsReadReceipts: Bool {
        didSet { defaults.set(sendsReadReceipts, forKey: Keys.readReceipts) }
    }

    /// Show message previews in notifications.
    var showsNotificationPreviews: Bool {
        didSet { defaults.set(showsNotificationPreviews, forKey: Keys.previews) }
    }

    let messageSounds: MessageSoundPreference

    /// Whether this install shows message alerts and registers for push.
    var notificationsEnabled: Bool {
        didSet {
            defaults.set(notificationsEnabled, forKey: Keys.notificationsEnabled)
            if notificationsEnabled != oldValue {
                notificationPreferenceRevision += 1
                onNotificationsEnabledChanged?()
            }
        }
    }

    /// Lets an authorization request defer to newer changes in Settings.
    @ObservationIgnored private(set) var notificationPreferenceRevision = 0

    /// Set by the owner of the push registrations.
    @ObservationIgnored var onNotificationsEnabledChanged: (() -> Void)?

    /// Denser rows: smaller avatars and tighter spacing.
    var compactMessages: Bool {
        didSet { defaults.set(compactMessages, forKey: Keys.compact) }
    }

    var messageOrder: MessageOrder {
        didSet { defaults.set(messageOrder.rawValue, forKey: Keys.messageOrder) }
    }

    #if os(macOS)
    /// Read by the Developer ID build's updater; unused in the App Store build.
    var updateChannel: UpdateChannel {
        didSet { defaults.set(updateChannel.rawValue, forKey: Keys.updateChannel) }
    }
    #endif

    @ObservationIgnored private let defaults: UserDefaults

    init(defaults: UserDefaults = .standard) {
        self.defaults = defaults
        messageSounds = MessageSoundPreference(defaults: defaults)
        appearance = defaults.string(forKey: Keys.appearance).flatMap(AppearancePreference.init(rawValue:)) ?? .system
        sendsChatStates = defaults.object(forKey: Keys.chatStates) as? Bool ?? true
        sendsReadReceipts = defaults.object(forKey: Keys.readReceipts) as? Bool ?? true
        showsNotificationPreviews = defaults.object(forKey: Keys.previews) as? Bool ?? true
        notificationsEnabled = defaults.object(forKey: Keys.notificationsEnabled) as? Bool ?? true
        compactMessages = defaults.object(forKey: Keys.compact) as? Bool ?? false
        serversView = defaults.string(forKey: Keys.serversView).flatMap(ServersView.init(rawValue:)) ?? .together
        activeServer = defaults.string(forKey: Keys.activeServer)
        messageOrder = defaults.string(forKey: Keys.messageOrder).flatMap(MessageOrder.init(rawValue:)) ?? .chat
        #if os(macOS)
        updateChannel = defaults.string(forKey: Keys.updateChannel).flatMap(UpdateChannel.init(rawValue:)) ?? .release
        #endif
    }

    private enum Keys {
        static let appearance = "waddle.apple.appearance"
        static let chatStates = "waddle.apple.chat-states"
        static let readReceipts = "waddle.apple.read-receipts"
        static let previews = "waddle.apple.notification-previews"
        static let notificationsEnabled = "waddle.apple.notifications-enabled"
        static let compact = "waddle.apple.compact-messages"
        static let messageOrder = "waddle.apple.message-order"
        static let updateChannel = "waddle.apple.update-channel"
        static let serversView = "waddle.apple.servers-view"
        static let activeServer = "waddle.apple.servers-view.active"
    }
}

extension AppearancePreference {
    var title: String {
        switch self {
        case .system: "System"
        case .light: "Daylight"
        case .dark: "Night"
        }
    }

    var colorScheme: ColorScheme? {
        switch self {
        case .system: nil
        case .light: .light
        case .dark: .dark
        }
    }
}
