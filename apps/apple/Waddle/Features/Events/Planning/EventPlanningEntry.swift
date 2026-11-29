import SwiftUI
import WaddleKit

struct EventPlanningEntry: View {
    @Environment(SessionCoordinator.self) private var session
    let event: CommunityEvent
    let actions: PlanningActions
    let onOpen: (BareJID) -> Void

    var body: some View {
        if PlanningSheet.isAvailable {
            if let room = event.workspaceRoom {
                Button {
                    onOpen(room)
                } label: {
                    Label("Open planning", systemImage: "calendar.badge.clock")
                }
                .buttonStyle(.huddle())
            } else if session.events.canManage {
                VStack(alignment: .leading, spacing: Theme.Spacing.s) {
                    Button {
                        actions.run("Couldn't link the planning space. Try again.") {
                            let room = try await session.createPlanningSpace(for: event.id)
                            onOpen(room)
                        }
                    } label: {
                        Label(actions.isBusy ? "Creating…" : "Create planning space", systemImage: "calendar.badge.plus")
                    }
                    .buttonStyle(.huddle())
                    .disabled(actions.isBusy)
                    PlanningActionNotice(message: actions.errorMessage)
                }
            }
        }
    }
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
