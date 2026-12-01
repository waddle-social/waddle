import Foundation

/// The server answered a remote-server request with a stanza error.
public struct RemoteServerRefusal: Error, Equatable, Sendable {
    /// The defined-condition name, such as `forbidden`.
    public let condition: String

    public init(condition: String) {
        self.condition = condition
    }
}

/// What a failed request to another server means for the person, as on the
/// web (`remote-outcome.ts`). An outage may pass, so it offers a retry; a
/// denial or a missing room will not, until something changes.
public struct RemoteFailure: Equatable, Sendable {
    public enum Kind: Equatable, Sendable {
        case offline
        case outage
        case denial
        case notAvailable
        case unavailable
        case invalid
        case unknown
    }

    public let kind: Kind

    public init(kind: Kind) {
        self.kind = kind
    }

    public init(_ error: Error) {
        switch error {
        case let refusal as RemoteServerRefusal:
            self.init(kind: Self.kind(forCondition: refusal.condition))
        case let port as PortError:
            switch port {
            case .notConnected: self.init(kind: .offline)
            case .timeout: self.init(kind: .outage)
            case .rejected: self.init(kind: .denial)
            case .invalidRequest: self.init(kind: .invalid)
            case .failed, .notificationSettingsStorageMismatch: self.init(kind: .unknown)
            }
        default:
            self.init(kind: .unknown)
        }
    }

    private static func kind(forCondition condition: String) -> Kind {
        switch condition {
        case "remote-server-timeout", "remote-server-not-found", "resource-constraint", "recipient-unavailable":
            .outage
        case "forbidden", "registration-required", "not-authorized", "subscription-required", "not-allowed",
            "policy-violation":
            .denial
        case "item-not-found", "gone":
            .notAvailable
        case "service-unavailable", "feature-not-implemented":
            .unavailable
        case "bad-request", "jid-malformed":
            .invalid
        default:
            .unknown
        }
    }

    /// Whether trying the same request again may work.
    public var canRetry: Bool {
        switch kind {
        case .offline, .outage, .unknown: true
        case .denial, .notAvailable, .unavailable, .invalid: false
        }
    }

    public var title: String {
        switch kind {
        case .offline: "You're offline"
        case .outage: "Server unreachable"
        case .denial: "Not open to you"
        case .notAvailable: "Not available"
        case .unavailable: "No rooms to browse"
        case .invalid: "That doesn't look like a server"
        case .unknown: "Something went wrong"
        }
    }

    public var detail: String {
        switch kind {
        case .offline: "Connect, then try again."
        case .outage: "The server may be fine and out of reach for now. Try again in a moment."
        case .denial: "The server answered and refused. Nothing changes until its owners open it to you."
        case .notAvailable:
            "The server doesn't know this address, or it isn't open to other servers."
        case .unavailable: "This server doesn't offer rooms or Spaces to other servers."
        case .invalid: "Check the address and try again."
        case .unknown: "Try again."
        }
    }
}
