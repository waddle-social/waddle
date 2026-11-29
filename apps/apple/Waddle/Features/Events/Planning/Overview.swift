import SwiftUI
import WaddleKit

struct PlanningOverview: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let workspace: PlanningWorkspace?
    let onOpenChat: (ConversationID) -> Void
    var openError: String? = nil
    @State private var actions = PlanningActions()

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.l) {
                if let workspace, workspace.canAccess {
                    header(workspace)
                    PlanningActionNotice(message: actions.errorMessage)
                    if let event = workspace.event {
                        PlanningDetails(room: room, event: event, canOrganise: workspace.canOrganise, actions: actions)
                    }
                    PlanningAttendanceSection(room: room, attendance: workspace.attendance, actions: actions)
                    PlanningPeople(room: room, workspace: workspace, actions: actions)
                    PlanningNotifications(room: room, mode: workspace.notifyMode, actions: actions)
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
            ViewThatFits(in: .horizontal) {
                HStack(spacing: Theme.Spacing.s) { commands }
                VStack(alignment: .leading, spacing: Theme.Spacing.s) { commands }
            }
        }
    }

    private var commands: some View {
        Group {
            Button {
                actions.run("Couldn't open the conversation. Try again.") {
                    let chat = try await session.openPlanningChat(room)
                    try Task.checkCancellation()
                    onOpenChat(chat)
                }
            } label: {
                Label("Open chat", systemImage: "bubble")
            }
            .buttonStyle(.huddle(.primary))
            if !session.planning.bookmarks.contains(where: { $0.room == room }) {
                Button("Save event") {
                    actions.run("Couldn't save the event. Try again.") {
                        try await session.savePlanningSpace(room)
                    }
                }
                .buttonStyle(.huddle())
            }
            PlanningExport(room: room, actions: actions)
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
                actions.run("Couldn't load the event. Try again.") {
                    try await session.openPlanning(room)
                }
            }
            .buttonStyle(.huddle())
        }
        .frame(maxWidth: .infinity)
    }
}
