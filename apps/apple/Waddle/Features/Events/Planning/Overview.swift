import SwiftUI
import WaddleKit

struct PlanningOverview: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let workspace: PlanningWorkspace?
    let openError: String?
    let onRetry: () -> Void
    @State private var actions = PlanningActions()
    @State private var editing = PlanningOverviewEditing()

    init(
        room: BareJID, workspace: PlanningWorkspace?, openError: String? = nil,
        onRetry: @escaping () -> Void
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
                        PlanningDetails(room: room, event: event, canOrganise: workspace.canOrganise, actions: actions) {
                            editing.draft = PlanningOverviewDraft(event)
                        }
                    } else {
                        EmptyStateView(
                            title: "No event details yet",
                            message: "The organiser hasn't added an overview.",
                            symbol: "calendar"
                        )
                    }
                    PlanningAttendanceSection(room: room, attendance: workspace.attendance, actions: actions)
                    PlanningPeople(workspace: workspace)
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
        .sheet(isPresented: isEditing) {
            if editing.visibleDraft(in: workspace) != nil, let draft = Binding($editing.draft) {
                PlanningDetailsEditor(room: room, draft: draft)
                    .carryingCallDock()
            } else {
                suspendedEditor
            }
        }
        .onChange(of: workspace) { _, workspace in
            editing.updateAccess(workspace)
            if workspace?.canAccess != true { actions.cancel() }
        }
        .onDisappear(perform: actions.cancel)
    }

    private var isEditing: Binding<Bool> {
        Binding(
            get: { editing.draft != nil },
            set: { if !$0 { editing.draft = nil } }
        )
    }

    private var suspendedEditor: some View {
        VStack(spacing: Theme.Spacing.m) {
            if openError != nil || workspace?.phase == .failed || workspace?.canAccess == true {
                Text("Couldn’t confirm organiser access.")
                    .huddleText(Theme.Typography.body)
                Button("Retry", action: onRetry)
                    .buttonStyle(.huddle())
            } else {
                ProgressView("Checking organiser access…")
            }
            Button("Cancel") { editing.draft = nil }
                .buttonStyle(.huddle())
        }
        .padding(Theme.Spacing.xl)
        .background(Theme.Colors.bg)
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
            Button("Retry", action: onRetry)
            .buttonStyle(.huddle())
        }
        .frame(maxWidth: .infinity)
    }
}
