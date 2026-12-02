#if canImport(os)
import os
#endif

/// Times client work without including conversation or account data in traces.
public struct PerformanceSignposts: Sendable {
    public enum Interval: Equatable, Sendable {
        case handleLiveEvent
        case timelinePublish
        case openConversation
        case sendMessage

        #if canImport(os)
        fileprivate var name: StaticString {
            switch self {
            case .handleLiveEvent: "Handle Live Event"
            case .timelinePublish: "Publish Timeline"
            case .openConversation: "Open Conversation"
            case .sendMessage: "Send Message"
            }
        }
        #endif
    }

    /// Work too short and too frequent to time, counted instead.
    public enum Point: Equatable, Sendable {
        /// A message row read the stores to see whether it has to be drawn again.
        case resolveMessageRow
        /// A message row was drawn.
        case drawMessageRow

        #if canImport(os)
        fileprivate var name: StaticString {
            switch self {
            case .resolveMessageRow: "Resolve Message Row"
            case .drawMessageRow: "Draw Message Row"
            }
        }
        #endif
    }

    public enum Event: Equatable, Sendable {
        case begin(Interval)
        case end(Interval)
        case point(Point)
    }

    #if canImport(os)
    private static let signposter = OSSignposter(subsystem: "social.waddle.ios", category: "Performance")
    #endif

    private let recorder: (@Sendable (Event) -> Void)?

    /// A recorder observes intervals for this instance even without system tracing.
    public init(recorder: (@Sendable (Event) -> Void)? = nil) {
        self.recorder = recorder
    }

    public func withInterval<Value>(_ interval: Interval, _ body: () throws -> Value) rethrows -> Value {
        let end = begin(interval)
        defer { end?() }
        return try body()
    }

    /// Inherits the caller's isolation to avoid an extra executor hop.
    public func withAsyncInterval<Value: Sendable>(
        _ interval: Interval, isolation: isolated (any Actor)? = #isolation, _ body: () async throws -> Value
    ) async rethrows -> Value {
        let end = begin(interval)
        defer { end?() }
        return try await body()
    }

    public func emit(_ point: Point) {
        if let recorder {
            recorder(.point(point))
            return
        }
        #if canImport(os)
        let signposter = Self.signposter
        guard signposter.isEnabled else { return }
        signposter.emitEvent(point.name)
        #endif
    }

    private func begin(_ interval: Interval) -> (() -> Void)? {
        if let recorder {
            recorder(.begin(interval))
            return { recorder(.end(interval)) }
        }
        #if canImport(os)
        let signposter = Self.signposter
        guard signposter.isEnabled else { return nil }
        let name = interval.name
        let state = signposter.beginInterval(name, id: signposter.makeSignpostID())
        return { signposter.endInterval(name, state) }
        #else
        return nil
        #endif
    }
}
