import Foundation

/// A link to a meeting: `https://waddle.chat/meet/<event id>`, as the web
/// makes it.
public struct MeetingLink: Hashable, Sendable {
    /// Nil when the address names no event, such as `/meet/` alone.
    public let eventID: String?

    public init(eventID: String?) {
        self.eventID = eventID
    }

    /// Nil for an address that is no meeting link. Every address the web
    /// hands the app (`apple-app-site-association` in `chat/`) is one,
    /// even when it names no event, so that opening it shows something.
    /// The `/a/<account key>` the web's address bar puts first is skipped:
    /// it names an account in that browser.
    public init?(url: URL) {
        guard let link = URLComponents(url: url, resolvingAgainstBaseURL: true),
              link.scheme?.lowercased() == "https", link.host?.lowercased() == "waddle.chat",
              link.port == nil, link.user == nil, link.password == nil,
              let path = link.percentEncodedPath.wholeMatch(of: /(?:\/a\/([^\/]+))?\/meet\/(.*)/)
        else { return nil }
        let isAccountKey = path.1.map { $0.wholeMatch(of: /[0-9a-f]{16}/) != nil } ?? true
        let segments = path.2.split(separator: "/")
        let eventID = isAccountKey && segments.count == 1 ? segments[0].removingPercentEncoding : nil
        let isBlank = eventID?.allSatisfy(\.isWhitespace) ?? true
        self.init(eventID: isBlank ? nil : eventID)
    }
}
