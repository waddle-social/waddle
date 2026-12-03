#if os(macOS)
/// Which builds the Developer ID app offers as updates. Promoted releases
/// reach everyone; `unstable` adds every build from main.
enum UpdateChannel: String, CaseIterable, Identifiable {
    case release
    case unstable

    var id: String { rawValue }

    var title: String {
        switch self {
        case .release: "Release"
        case .unstable: "Unstable"
        }
    }

    /// The feed channels to read besides the default one, which carries the
    /// releases and which no install can leave.
    var additionalFeedChannels: Set<String> {
        switch self {
        case .release: []
        case .unstable: ["unstable"]
        }
    }
}
#endif
