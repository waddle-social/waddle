import Foundation
import WaddleKit

/// `urn:waddle:call-admission:0` answers (`server/docs/specs/call-admission.md`).
extension FFIInbound {
    static func knockAnswer(_ ask: () async throws -> WaddleKnockStatus) async throws -> KnockStatus {
        let status: WaddleKnockStatus
        do { status = try await ask() } catch { throw knockRefusal(error) }
        switch status {
        case .waiting(let expiresAt):
            guard let until = date(expiresAt) else { throw KnockRefusal.unanswered }
            return .waiting(until: until)
        case .admitted: return .admitted
        case .denied: return .denied
        case .expired: return .expired
        case .none: return .none
        }
    }

    /// A server's text, unless it is blank.
    static func shownText(_ text: String?) -> String? {
        text.flatMap { $0.allSatisfy(\.isWhitespace) ? nil : $0 }
    }

    static func knockRefusal(_ error: any Error) -> KnockRefusal {
        guard case WaddleError.Stanza(let condition, let text) = error else { return .unanswered }
        switch condition {
        case "item-not-found": return .callEnded
        case "not-allowed": return .deniedForCall
        case "policy-violation": return .askedTooOften
        case "resource-constraint": return .tooManyWaiting
        // The room is not ready; the same question may be answered later.
        case "service-unavailable", "internal-server-error", "remote-server-timeout": return .unanswered
        // Everything else is the error a join would get.
        default: return .refused(shownText(text))
        }
    }
}
