import SwiftUI
import WaddleKit

struct PlanningDetailsEditor: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.dismiss) private var dismiss
    let room: BareJID
    @Binding private var draft: PlanningOverviewDraft
    @State private var actions = PlanningActions()

    init(room: BareJID, draft: Binding<PlanningOverviewDraft>) {
        self.room = room
        _draft = draft
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.l) {
                    HuddleCard {
                        TextField("Event title", text: $draft.event.title)
                            .huddleField()
                        TextField("Location", text: text(\.location))
                            .huddleField()
                        TextField("Description", text: text(\.description), axis: .vertical)
                            .lineLimit(3...6)
                            .huddleField()
                    }
                    dates
                    PlanningActionNotice(message: actions.errorMessage)
                }
                .padding(Theme.Spacing.l)
                .disabled(actions.isBusy)
            }
            .background(Theme.Colors.bg)
            .navigationTitle(draft.isNew ? "Add event details" : "Edit event details")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Cancel") { dismiss() }
                        .disabled(actions.isBusy)
                }
                ToolbarItem(placement: .confirmationAction) {
                    Button(actions.isBusy ? "Saving…" : "Save", action: save)
                        .disabled(!isValid || actions.isBusy || session.planning.workspaces[room]?.canOrganise != true)
                }
            }
            .interactiveDismissDisabled(actions.isBusy)
        }
        .onDisappear(perform: actions.cancel)
        #if os(macOS)
        .frame(width: 480, height: 490)
        #endif
    }

    private var dates: some View {
        HuddleCard {
            TextField("Time zone", text: text(\.timezone), prompt: Text("Time zone (UTC by default)"))
                .autocorrectionDisabled()
                .huddleField()
            if !draft.hasValidTimeZone {
                PlanningActionNotice(message: "Enter a time zone such as Europe/London.")
            }
            FormToggle("Set a start time", caption: nil, isOn: hasStart)
            if let start = draft.event.startsAt {
                DatePicker("Starts", selection: date(\.startsAt, fallback: start))
                FormToggle("Set an end time", caption: nil, isOn: hasEnd)
                if let end = draft.event.endsAt {
                    DatePicker("Ends", selection: date(\.endsAt, fallback: end))
                    if end <= start {
                        PlanningActionNotice(message: "End time must be after start time.")
                    }
                }
            }
        }
        .environment(\.timeZone, draft.datePickerTimeZone)
    }

    private var hasStart: Binding<Bool> {
        Binding(
            get: { draft.event.startsAt != nil },
            set: { hasDate in
                draft.event.startsAt = hasDate ? Date() : nil
                if !hasDate { draft.event.endsAt = nil }
            })
    }

    private var hasEnd: Binding<Bool> {
        Binding(
            get: { draft.event.endsAt != nil },
            set: { hasDate in
                draft.event.endsAt = hasDate ? draft.event.startsAt?.addingTimeInterval(3600) : nil
            })
    }

    private func date(_ keyPath: WritableKeyPath<PlanningItem, Date?>, fallback: Date) -> Binding<Date> {
        Binding(get: { draft.event[keyPath: keyPath] ?? fallback }, set: { draft.event[keyPath: keyPath] = $0 })
    }

    private func text(_ keyPath: WritableKeyPath<PlanningItem, String?>) -> Binding<String> {
        Binding(
            get: { draft.event[keyPath: keyPath] ?? "" },
            set: { draft.event[keyPath: keyPath] = $0.isEmpty ? nil : $0 }
        )
    }

    private var isValid: Bool {
        let event = draft.event
        guard draft.hasValidTimeZone,
              !event.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return false }
        if let start = event.startsAt, let end = event.endsAt { return start < end }
        return true
    }

    private func save() {
        actions.run("Couldn't save the event details. Try again.") {
            try await session.savePlanningOverview(draft, in: room)
            dismiss()
        }
    }
}

struct PlanningSuspendedEditor: View {
    let state: PlanningOverviewEditing.Suspension
    let onRetry: () -> Void
    let onCancel: () -> Void

    var body: some View {
        VStack(spacing: Theme.Spacing.m) {
            switch state {
            case .offline:
                Text("You're offline. Reconnect to continue editing.")
                    .huddleText(Theme.Typography.body)
                    .multilineTextAlignment(.center)
            case .unconfirmed:
                Text("Couldn’t confirm organiser access.")
                    .huddleText(Theme.Typography.body)
                Button("Retry", action: onRetry)
                    .buttonStyle(.huddle())
            case .checking:
                ProgressView("Checking organiser access…")
            }
            Button("Cancel", action: onCancel)
                .buttonStyle(.huddle())
        }
        .padding(Theme.Spacing.xl)
        .background(Theme.Colors.bg)
    }
}
