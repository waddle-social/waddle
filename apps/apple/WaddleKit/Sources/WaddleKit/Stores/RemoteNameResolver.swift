import Foundation

/// When a remote person's name may be looked up. Pure: the clock is
/// injected. A lookup is allowed only for a person on another server (never
/// this account's own domain, a room or an anonymous occupant), once while
/// it runs, not again for ten minutes after it found nothing (an hour after
/// the server answered with an error), with at most four running at once
/// and thirty started in any minute.
public struct RemoteNamePolicy {
    public static let maxInFlight = 4
    public static let maxPerWindow = 30
    public static let window: TimeInterval = 60
    public static let negativeTTL: TimeInterval = 10 * 60
    public static let refusedTTL: TimeInterval = 60 * 60

    public enum Decision: Equatable, Sendable {
        /// Look the profile up now; report back with `finish`.
        case lookup
        case skip(Skip)
    }

    public enum Skip: Equatable, Sendable {
        case notRemote
        case known
        case inFlight
        case cooling
        case busy
        case overBudget
    }

    public enum Outcome: Equatable, Sendable {
        case found
        /// No profile, or one without a name.
        case missing
        /// The request could not be made or timed out.
        case failed
        /// The server answered with an error.
        case refused
    }

    private let accountDomain: String
    private let isRoom: (BareJID) -> Bool
    private let now: () -> Date
    private var inFlight: Set<BareJID> = []
    private var retryAt: [BareJID: Date] = [:]
    private var resolved: Set<BareJID> = []
    private var started: [Date] = []

    public init(
        accountDomain: String,
        isRoom: @escaping (BareJID) -> Bool = { _ in false },
        now: @escaping () -> Date = { Date() }
    ) {
        self.accountDomain = accountDomain.lowercased()
        self.isRoom = isRoom
        self.now = now
    }

    /// May `jid`'s profile be looked up now? A `.lookup` is counted as
    /// started and in flight.
    public mutating func request(_ jid: BareJID) -> Decision {
        guard RemoteUser.isRemote(jid, accountDomain: accountDomain, isRoom: isRoom) else {
            return .skip(.notRemote)
        }
        if resolved.contains(jid) { return .skip(.known) }
        if inFlight.contains(jid) { return .skip(.inFlight) }
        let current = now()
        if let until = retryAt[jid], current < until { return .skip(.cooling) }
        if inFlight.count >= Self.maxInFlight { return .skip(.busy) }
        started.removeAll { current.timeIntervalSince($0) >= Self.window }
        if started.count >= Self.maxPerWindow { return .skip(.overBudget) }
        started.append(current)
        inFlight.insert(jid)
        return .lookup
    }

    /// Records how the lookup for `jid` ended.
    public mutating func finish(_ jid: BareJID, _ outcome: Outcome) {
        inFlight.remove(jid)
        switch outcome {
        case .found:
            retryAt[jid] = nil
            resolved.insert(jid)
        case .missing, .failed:
            retryAt[jid] = now().addingTimeInterval(Self.negativeTTL)
        case .refused:
            retryAt[jid] = now().addingTimeInterval(Self.refusedTTL)
        }
    }
}

/// Looks up the names of people on other servers (their vCard4, XEP-0292:
/// full name, else nickname) and records them where labels read from, so
/// a bare address is replaced by the name once it arrives.
@MainActor
public final class RemoteNameResolver {
    private var policy: RemoteNamePolicy
    private let names: DisplayNameStore
    private let fetch: @MainActor (BareJID) async throws -> ProfileDetails?

    public init(
        policy: RemoteNamePolicy,
        names: DisplayNameStore,
        fetch: @escaping @MainActor (BareJID) async throws -> ProfileDetails?
    ) {
        self.policy = policy
        self.names = names
        self.fetch = fetch
    }

    /// The name a vCard gives: the full name, else the nickname.
    nonisolated static func name(in details: ProfileDetails?) -> String? {
        guard let details else { return nil }
        return DisplayNames.clean(details.fullName) ?? DisplayNames.clean(details.nickname)
    }

    /// Looks `jid`'s name up when the policy allows; otherwise does nothing.
    public func resolve(_ jid: BareJID) {
        guard policy.request(jid) == .lookup else { return }
        Task { [weak self] in
            guard let self else { return }
            let outcome: RemoteNamePolicy.Outcome
            do {
                let details = try await self.fetch(jid)
                if let name = Self.name(in: details) {
                    self.names.record(name, for: jid)
                    outcome = .found
                } else {
                    outcome = .missing
                }
            } catch PortError.rejected {
                outcome = .refused
            } catch {
                outcome = .failed
            }
            self.policy.finish(jid, outcome)
        }
    }
}
