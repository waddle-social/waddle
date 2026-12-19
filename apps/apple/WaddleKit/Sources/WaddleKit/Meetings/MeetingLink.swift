import Foundation

/// A link to a meeting: `https://waddle.chat/meet/<event id>`, as the web
/// makes it.
public struct MeetingLink: Hashable, Sendable {
    public let eventID: String

    public init(eventID: String) {
        self.eventID = eventID
    }

    /// Nil for any other address. The `/a/<account key>` the web's address
    /// bar puts first is skipped: it names an account in that browser.
    public init?(url: URL) {
        guard let link = URLComponents(url: url, resolvingAgainstBaseURL: true),
              link.scheme?.lowercased() == "https", link.host?.lowercased() == "waddle.chat",
              link.port == nil, link.user == nil, link.password == nil
        else { return nil }
        var path = link.percentEncodedPath.split(separator: "/")
        if path.count == 4, path[0] == "a", path[1].wholeMatch(of: /[0-9a-f]{16}/) != nil {
            path.removeFirst(2)
        }
        guard path.count == 2, path[0] == "meet", let eventID = path[1].removingPercentEncoding,
              !eventID.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        else { return nil }
        self.init(eventID: eventID)
    }
}
