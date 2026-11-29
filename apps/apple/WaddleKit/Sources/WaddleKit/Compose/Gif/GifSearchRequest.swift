import Foundation

/// A tenant web app's `/api/giphy` proxy, which holds the Giphy key.
public enum GifSearchRequest {
    public static let defaultLimit = 24
    static let limitRange = 1...50
    static let maxQueryLength = 100

    /// The proxy's origin for an account: the session's advertised
    /// `gif_proxy_origin` when it is a usable origin (`https`, or `http`
    /// only on loopback, as for a server address), else the account's own
    /// server. A tenant's web app may live on another host than its server.
    public static func proxyOrigin(advertised: String?, server: URL) -> URL {
        let trimmed = advertised?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        guard trimmed.contains("://"),
              var components = URLComponents(string: trimmed),
              let scheme = components.scheme?.lowercased(),
              let host = components.host, !host.isEmpty,
              components.user == nil, components.password == nil,
              scheme == "https" || (scheme == "http" && isLoopback(host))
        else { return server }
        components.path = ""
        components.query = nil
        components.fragment = nil
        return components.url ?? server
    }

    /// `localhost`, `::1`, or a literal IPv4 address in 127.0.0.0/8.
    private static func isLoopback(_ host: String) -> Bool {
        let bare = host.lowercased().trimmingCharacters(in: CharacterSet(charactersIn: "[]"))
        if bare == "localhost" || bare == "::1" {
            return true
        }
        let octets = bare.split(separator: ".", omittingEmptySubsequences: false)
        guard octets.count == 4,
              octets.allSatisfy({ !$0.isEmpty && $0.allSatisfy(\.isASCII) && $0.allSatisfy(\.isNumber) && UInt8($0) != nil })
        else { return false }
        return octets.first == "127"
    }

    /// `<base>/api/giphy?limit=N&q=…`; an empty query asks for trending
    /// GIFs and omits `q`.
    public static func url(base: URL, query: String, limit: Int = defaultLimit) -> URL {
        var components = URLComponents(url: base.appendingPathComponent("api/giphy"), resolvingAgainstBaseURL: false)!
        let clamped = min(max(limit, limitRange.lowerBound), limitRange.upperBound)
        var items = [URLQueryItem(name: "limit", value: String(clamped))]
        let trimmed = String(query.trimmingCharacters(in: .whitespacesAndNewlines).prefix(maxQueryLength))
        if !trimmed.isEmpty {
            items.append(URLQueryItem(name: "q", value: encoded(trimmed)))
        }
        components.percentEncodedQueryItems = items
        return components.url!
    }

    /// Percent-encodes a query value, including `+`, `&`, `=` and `#`,
    /// which a form-decoding server would otherwise misread.
    private static func encoded(_ value: String) -> String {
        var allowed = CharacterSet.urlQueryAllowed
        allowed.remove(charactersIn: "+&=#")
        return value.addingPercentEncoding(withAllowedCharacters: allowed) ?? ""
    }
}
