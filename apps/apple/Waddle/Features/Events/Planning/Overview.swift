import SwiftUI
import WaddleKit

struct PlanningOverview: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let workspace: PlanningWorkspace?
    let openError: String?
    let onRetry: () async throws -> Void
    @State private var actions = PlanningActions()

    init(
        room: BareJID, workspace: PlanningWorkspace?, openError: String? = nil,
        onRetry: @escaping () async throws -> Void
    ) {
        self.room = room
        self.workspace = workspace
        self.openError = openError
        self.onRetry = onRetry
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.l) {
                if let workspace, workspace.canAccess {
                    header(workspace)
                    PlanningActionNotice(message: actions.errorMessage)
                    if let event = workspace.event {
                        PlanningDetails(room: room, event: event, canOrganise: workspace.canOrganise, actions: actions)
                        PlanningAttendanceSection(room: room, attendance: workspace.attendance, actions: actions)
                        PlanningPeople(workspace: workspace)
                    } else {
                        EmptyStateView(
                            title: "No event details yet",
                            message: "The organiser hasn't added an overview.",
                            symbol: "calendar"
                        )
                    }
                } else if openError != nil || workspace?.phase == .failed || session.connection != .online {
                    failure
                } else {
                    VStack(spacing: Theme.Spacing.m) {
                        ProgressView()
                            .accessibilityHidden(true)
                        Text("Loading event…")
                            .huddleText(Theme.Typography.body)
                            .foregroundStyle(Theme.Colors.fgMuted)
                    }
                    .frame(maxWidth: .infinity)
                    .padding(Theme.Spacing.xl)
                }
            }
            .padding(Theme.Spacing.l)
            .disabled(actions.isBusy)
        }
        .background(Theme.Colors.bg)
        .onDisappear(perform: actions.cancel)
    }

    private func header(_ workspace: PlanningWorkspace) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.m) {
            VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                Text(workspace.event?.title ?? "Event planning")
                    .huddleText(Theme.Typography.title)
                    .foregroundStyle(Theme.Colors.fg)
                    .accessibilityAddTraits(.isHeader)
                Text(room.description)
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .textSelection(.enabled)
            }
            if workspace.event != nil {
                PlanningExport(room: room, actions: actions)
            }
        }
    }

    private var failure: some View {
        VStack(spacing: Theme.Spacing.m) {
            EmptyStateView(
                title: "Couldn’t open this event",
                message: session.connection == .online
                    ? "Check the event address and ask an organiser to confirm you have access."
                    : "Connect to open this event.",
                symbol: "calendar.badge.exclamationmark"
            )
            PlanningActionNotice(message: actions.errorMessage ?? openError)
            Button("Retry") {
                actions.run("Couldn't load the event. Try again.", action: onRetry)
            }
            .buttonStyle(.huddle())
        }
        .frame(maxWidth: .infinity)
    }
}
