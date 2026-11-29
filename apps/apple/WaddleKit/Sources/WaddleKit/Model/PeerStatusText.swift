import Foundation

/// Availability, status and call copy for peer headers and rows.
public struct PeerStatusText {
    public static let inACall = "In a call"

    public let availability: Availability
    public let isInCall: Bool
    public let statusMessage: String?
    private let idleSince: Date?

    public init(availability: Availability, status: String? = nil, idleSince: Date? = nil, isInCall: Bool = false) {
        self.availability = availability
        self.isInCall = availability.isOnline && isInCall
        let trimmed = status?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        self.statusMessage = trimmed.isEmpty ? nil : trimmed
        self.idleSince = idleSince
    }

    /// The DM subtitle gives the call with this peer priority over the peer's activity and presence.
    public func directLine(callWithPeer: DirectCallStatus? = nil) -> String {
        if let callWithPeer { return callWithPeer.text }
        if isInCall { return Self.inACall }
        return presenceLine(chatAsOnline: true)
    }

    public var presenceLine: String { presenceLine(chatAsOnline: false) }

    public var profileTitle: String {
        isInCall ? Self.inACall : Self.availabilityTitle(availability)
    }

    public var lastActiveLine: String? {
        guard let idleSince, availability.isOnline else { return nil }
        return "Last active \(idleSince.formatted(.relative(presentation: .named)))"
    }

    /// DM subtitles and presence dots describe any chat-ready peer as online.
    public static func availabilityTitle(_ availability: Availability, chatAsOnline: Bool = false) -> String {
        switch availability {
        case .available: "Online"
        case .chat: chatAsOnline ? availabilityTitle(.available) : "Free to chat"
        case .away: "Away"
        case .extendedAway: "Away for a while"
        case .doNotDisturb: "Do not disturb"
        case .offline: "Offline"
        }
    }

    private func presenceLine(chatAsOnline: Bool) -> String {
        let title = Self.availabilityTitle(availability, chatAsOnline: chatAsOnline)
        return statusMessage.map { "\(title) · \($0)" } ?? title
    }
}
