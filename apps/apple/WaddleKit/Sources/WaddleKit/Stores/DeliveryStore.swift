import Foundation
import Observation

/// Delivery state of an own send, keyed by its client stanza id.
public enum DeliveryState: Hashable, Sendable {
    /// Handed to the core; not yet written.
    case sending
    /// Offline; will be re-sent when the session is ready.
    case queued
    /// Written to the stream.
    case sent
    /// XEP-0198 acknowledged by the server.
    case acknowledged
    case failed
}

/// Tracks the lifecycle of own sends. Ack and failure events can beat the
/// send's own continuation, so both are remembered (bounded) until the
/// outcome arrives. A XEP-0198 ack is proof the server has the stanza, so
/// it wins over a transport failure (the core may have re-sent it); only an
/// error bounce from the recipient overrides an ack.
@MainActor
@Observable
public final class DeliveryStore {
    public private(set) var states: [String: DeliveryState] = [:]
    /// Why the server refused a bounced send (its error text, else the
    /// condition), shown next to the failed message.
    public private(set) var failureReasons: [String: String] = [:]

    @ObservationIgnored private var earlyAcks: [String] = []
    @ObservationIgnored private var earlyFailures: [String] = []
    @ObservationIgnored private var bouncedIDs: Set<String> = []
    @ObservationIgnored private let cap = 256

    public init() {}

    public func state(of clientID: String) -> DeliveryState? {
        states[clientID]
    }

    public func began(_ clientID: String) {
        // A bounced retry waits for the old stream to be retired before it
        // starts. The marker can now be cleared: subsequent acks belong to
        // the retry's fresh stream.
        bouncedIDs.remove(clientID)
        failureReasons[clientID] = nil
        states[clientID] = .sending
    }

    public func queued(_ clientID: String) {
        states[clientID] = .queued
    }

    /// A failed send restored from the saved outbox.
    public func restoredFailure(_ clientID: String) {
        states[clientID] = .failed
    }

    /// Settles a send. An ack or failure that arrived while the send was
    /// suspended (recorded in `states`, or early before `began`) is kept:
    /// the outcome never downgrades it. Early markers are consumed so a
    /// retry under the same id starts clean.
    public func outcome(_ outcome: SendOutcome, for clientID: String) {
        let current = states[clientID]
        let ackedEarly = consume(clientID, from: &earlyAcks)
        let failedEarly = consume(clientID, from: &earlyFailures)
        let bounced = bouncedIDs.contains(clientID)
        let acknowledged = current == .acknowledged || ackedEarly
        let failed = current == .failed || failedEarly
        if outcome == .rejected {
            states[clientID] = .failed
        } else if bounced {
            states[clientID] = .failed
        } else if acknowledged {
            // The server has the stanza; it is never re-sent.
            states[clientID] = .acknowledged
        } else if failed {
            // Reported failed mid-send: it goes to retry/discard, not back
            // to the queue.
            states[clientID] = .failed
        } else if case .sent = outcome {
            states[clientID] = .sent
        } else {
            states[clientID] = .queued
        }
    }

    public func acknowledged(_ clientID: String) {
        guard states[clientID] != nil else {
            remember(clientID, in: &earlyAcks)
            return
        }
        if bouncedIDs.contains(clientID) {
            // A late ack from the bounced attempt cannot settle an explicit
            // retry that is queued for a fresh stream.
            if states[clientID] != .queued {
                states[clientID] = .failed
            }
        } else {
            states[clientID] = .acknowledged
        }
    }

    /// The server reflected our own stanza, including after an error bounce
    /// when a later replay succeeded.
    public func confirmedByReflection(_ clientID: String) {
        bouncedIDs.remove(clientID)
        earlyAcks.removeAll { $0 == clientID }
        earlyFailures.removeAll { $0 == clientID }
        states[clientID] = .acknowledged
    }

    public func wasBounced(_ clientID: String) -> Bool {
        bouncedIDs.contains(clientID)
    }

    public func failed(_ clientID: String) {
        guard let current = states[clientID] else {
            remember(clientID, in: &earlyFailures)
            return
        }
        if current != .acknowledged {
            states[clientID] = .failed
        }
    }

    /// The recipient returned an error for the stanza.
    public func bounced(_ clientID: String, reason: String? = nil) {
        bouncedIDs.insert(clientID)
        if let reason, !reason.isEmpty { failureReasons[clientID] = reason }
        guard states[clientID] != nil else { return }
        states[clientID] = .failed
    }

    public func forget(_ clientID: String) {
        states[clientID] = nil
        failureReasons[clientID] = nil
        bouncedIDs.remove(clientID)
    }

    public func clear() {
        states.removeAll()
        earlyAcks.removeAll()
        earlyFailures.removeAll()
        bouncedIDs.removeAll()
    }

    private func consume(_ id: String, from list: inout [String]) -> Bool {
        guard let index = list.firstIndex(of: id) else { return false }
        list.remove(at: index)
        return true
    }

    private func remember(_ id: String, in list: inout [String]) {
        list.removeAll { $0 == id }
        list.append(id)
        if list.count > cap {
            list.removeFirst(list.count - cap)
        }
    }
}
