import SwiftUI
import WaddleKit

struct PlanningDetailsEditor: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.dismiss) private var dismiss
    @Environment(\.timeZone) private var timeZone
    let room: BareJID
    @State private var event: PlanningItem
    @State private var actions = PlanningActions()

    init(room: BareJID, event: PlanningItem) {
        self.room = room
        _event = State(initialValue: event)
    }

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.l) {
                    HuddleCard {
                        TextField("Event title", text: $event.title)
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
            .navigationTitle("Edit event details")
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
                        .disabled(!isValid || actions.isBusy)
                }
            }
            .interactiveDismissDisabled(actions.isBusy)
        }
        #if os(macOS)
        .frame(width: 480, height: 490)
        #endif
    }

    private var dates: some View {
        HuddleCard {
            FormToggle("Set a start time", caption: nil, isOn: hasStart)
            if let start = event.startsAt {
                DatePicker("Starts", selection: date(\.startsAt, fallback: start))
                FormToggle("Set an end time", caption: nil, isOn: hasEnd)
                if let end = event.endsAt {
                    DatePicker("Ends", selection: date(\.endsAt, fallback: end))
                    if end <= start {
                        PlanningActionNotice(message: "End time must be after start time.")
                    }
                }
            }
        }
        .environment(\.timeZone, event.timezone.flatMap(TimeZone.init(identifier:)) ?? timeZone)
    }

    private var hasStart: Binding<Bool> {
        Binding(
            get: { event.startsAt != nil },
            set: { hasDate in
                event.startsAt = hasDate ? Date() : nil
                if !hasDate { event.endsAt = nil }
            })
    }

    private var hasEnd: Binding<Bool> {
        Binding(
            get: { event.endsAt != nil },
            set: { hasDate in
                event.endsAt = hasDate ? event.startsAt?.addingTimeInterval(3600) : nil
            })
    }

    private func date(_ keyPath: WritableKeyPath<PlanningItem, Date?>, fallback: Date) -> Binding<Date> {
        Binding(get: { event[keyPath: keyPath] ?? fallback }, set: { event[keyPath: keyPath] = $0 })
    }

    private func text(_ keyPath: WritableKeyPath<PlanningItem, String?>) -> Binding<String> {
        Binding(get: { event[keyPath: keyPath] ?? "" }, set: { event[keyPath: keyPath] = $0 })
    }

    private var isValid: Bool {
        guard !event.title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return false }
        if let start = event.startsAt, let end = event.endsAt { return start < end }
        return true
    }

    private func save() {
        actions.run("Couldn't save the event details. Try again.") {
            var draft = event
            draft.timezone = event.timezone ?? timeZone.identifier
            try await session.savePlanningOverview(draft, in: room)
            dismiss()
        }
    }
}
