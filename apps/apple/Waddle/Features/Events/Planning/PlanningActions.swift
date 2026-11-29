import Observation
import WaddleKit

@MainActor
@Observable
final class PlanningActions {
    private var task: Task<Void, Never>?
    private(set) var errorMessage: String?
    var isBusy: Bool { task != nil }

    func run(_ fallback: String, action: @escaping () async throws -> Void) {
        guard !isBusy else { return }
        errorMessage = nil
        task = Task {
            defer { task = nil }
            do {
                try await action()
            } catch is CancellationError {
            } catch PlanningInvitationError.membershipGranted {
                errorMessage = "Membership was granted, but the invitation couldn't be sent. Share the event address with this person."
            } catch {
                errorMessage = ActionErrorCopy.message(for: error, fallback: fallback, notificationSettingsFor: .room)
            }
        }
    }

    func cancel() { task?.cancel() }
}
