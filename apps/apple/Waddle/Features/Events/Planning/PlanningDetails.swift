import SwiftUI
import WaddleKit

struct PlanningDetails: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.locale) private var locale
    @Environment(\.openURL) private var openURL
    let room: BareJID
    let event: PlanningItem
    let canOrganise: Bool
    let actions: PlanningActions
    @State private var isEditing = false

    init(room: BareJID, event: PlanningItem, canOrganise: Bool, actions: PlanningActions) {
        self.room = room
        self.event = event
        self.canOrganise = canOrganise
        self.actions = actions
    }

    private var status: PlanningStatus { event.status ?? .proposed }

    var body: some View {
        HuddleCard {
            VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                HStack {
                    FormSectionHeader("Event details")
                    Spacer()
                    statusControl
                }
                if let description = event.description, !description.isEmpty {
                    Text(description)
                        .huddleText(Theme.Typography.body)
                        .foregroundStyle(Theme.Colors.fg)
                        .textSelection(.enabled)
                }
                Label {
                    dateLabel
                } icon: {
                    Image(systemName: "calendar")
                }
                .huddleText(Theme.Typography.body)
                .foregroundStyle(Theme.Colors.fgMuted)
                if let location = event.location, !location.isEmpty {
                    Button {
                        actions.run("Couldn't open the map.") {
                            openURL(try session.planningMapURL(in: room))
                        }
                    } label: {
                        Label(location, systemImage: "arrow.up.right.square")
                    }
                    .buttonStyle(.plain)
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.action)
                    .accessibilityHint(Text("Opens an OpenStreetMap search"))
                }
                if canOrganise {
                    Button("Edit event details") { isEditing = true }
                        .buttonStyle(.huddle(size: .small))
                }
            }
        }
        .sheet(isPresented: $isEditing) {
            PlanningDetailsEditor(room: room, event: event)
                .carryingCallDock()
        }
        .onChange(of: canOrganise) { _, canOrganise in
            if !canOrganise { isEditing = false }
        }
    }

    @ViewBuilder
    private var statusControl: some View {
        if canOrganise {
            HuddlePicker(title: "Event status", valueTitle: status.title, selection: statusSelection) {
                ForEach(PlanningStatus.allCases, id: \.self) { choice in
                    Text(choice.title).tag(choice)
                }
            }
            .foregroundStyle(status == .cancelled ? Theme.Colors.dangerText : Theme.Colors.fg)
        } else {
            Text(status.title)
                .huddleText(Theme.Typography.caption)
                .foregroundStyle(status == .cancelled ? Theme.Colors.dangerText : Theme.Colors.fgMuted)
                .accessibilityLabel(Text("Event status, \(status.title)"))
        }
    }

    private var statusSelection: Binding<PlanningStatus> {
        Binding(
            get: { status },
            set: { choice in
                guard choice != status else { return }
                actions.run("Couldn't update the event status. Try again.") {
                    try await session.savePlanningStatus(choice, in: room)
                }
            })
    }

    @ViewBuilder
    private var dateLabel: some View {
        if let start = event.startsAt {
            let format = Date.FormatStyle(
                date: .abbreviated, time: .shortened, locale: locale,
                timeZone: event.timezone.flatMap(TimeZone.init(identifier:)) ?? .gmt
            )
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(start.formatted(format))
                if let end = event.endsAt {
                    Text("Ends \(end.formatted(format))")
                }
                Text(event.timezone ?? "UTC")
                    .huddleText(Theme.Typography.caption)
            }
        } else {
            Text("Date to be confirmed")
        }
    }
}

private extension PlanningStatus {
    var title: String {
        switch self {
        case .proposed: "Proposed"
        case .confirmed: "Confirmed"
        case .cancelled: "Cancelled"
        }
    }
}
