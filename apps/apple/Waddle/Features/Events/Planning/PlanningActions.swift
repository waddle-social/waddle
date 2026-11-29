import Observation
import SwiftUI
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
            } catch {
                errorMessage = ActionErrorCopy.message(for: error, fallback: fallback)
            }
        }
    }

    func cancel() { task?.cancel() }
}

struct PlanningActionNotice: View {
    let message: String?

    var body: some View {
        if let message {
            Label(message, systemImage: "exclamationmark.triangle")
                .huddleText(Theme.Typography.caption)
                .foregroundStyle(Theme.Colors.dangerText)
        }
    }
}
