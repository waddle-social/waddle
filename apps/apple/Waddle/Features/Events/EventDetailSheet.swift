import SwiftUI
import WaddleKit

/// One event: when and where, replies, its linked planning overview, and
/// Edit and Cancel for its organiser and for community owners. The owners
/// and admins of its room get Cancel alone (#3612).
struct EventDetailSheet: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.dismiss) private var dismiss
    @Environment(\.eventsCalendar) private var calendar
    let opened: OpenEvent
    @State private var isEditing = false
    @State private var isConfirmingCancel = false
    @State private var isCancelling = false
    @State private var errorMessage: String?
    @State private var planning: PlanningDestination?

    init(opened: OpenEvent) {
        self.opened = opened
    }

    var body: some View {
        NavigationStack {
            Group {
                if let event = session.events.event(opened.eventID) {
                    content(event)
                } else {
                    EmptyStateView(
                        title: "No longer on the calendar",
                        message: "This event was cancelled.",
                        symbol: "calendar.badge.minus"
                    )
                }
            }
            .background(Theme.Colors.bg)
            .navigationTitle("Event")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        #if os(macOS)
        .frame(width: 440, height: 680)
        #endif
        .sheet(isPresented: $isEditing) {
            if let event = session.events.event(opened.eventID) {
                EventEditorSheet(form: EventForm(editing: event, timeZone: calendar.timeZone)) { dismiss() }
                    .carryingCallDock()
            }
        }
        .sheet(item: $planning) { destination in
            PlanningSheet(room: destination.room)
                .carryingCallDock()
        }
    }

    private func content(_ event: CommunityEvent) -> some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.l) {
                EventFacts(event: event, occurrence: opened.occurrence, names: session.names)
                if let details = opened.occurrence?.details ?? event.details {
                    Text(details)
                        .huddleText(Theme.Typography.message)
                        .foregroundStyle(Theme.Colors.fg)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
                EventReplyCard(event: event)
                if session.events.canCancel(event) {
                    ownerActions(event, canEdit: session.events.canChange(event))
                } else if PlanningSheet.isAvailable, let room = event.workspaceRoom {
                    planningEntry(room)
                }
            }
            .padding(Theme.Spacing.l)
        }
        .task(id: event.id) { await session.learnEventRoomStanding(for: event) }
    }

    private func ownerActions(_ event: CommunityEvent, canEdit: Bool) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            if PlanningSheet.isAvailable, let room = event.workspaceRoom {
                ViewThatFits(in: .horizontal) {
                    HStack(alignment: .top, spacing: Theme.Spacing.s) {
                        editAndCancelButtons(canEdit: canEdit)
                        planningEntry(room)
                    }
                    VStack(alignment: .leading, spacing: Theme.Spacing.s) {
                        editAndCancelButtons(canEdit: canEdit)
                        planningEntry(room)
                    }
                }
            } else {
                editAndCancelButtons(canEdit: canEdit)
            }
            if let errorMessage {
                Label(errorMessage, systemImage: "exclamationmark.triangle")
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.dangerText)
            }
        }
        .confirmationDialog("Cancel \(event.title)?", isPresented: $isConfirmingCancel, titleVisibility: .visible) {
            if canEdit, event.recurrence != nil, let occurrence = opened.occurrence, occurrence.recurrenceStart != nil {
                Button("This event only", role: .destructive) {
                    cancel { try await session.cancelOccurrence(occurrence) }
                }
                Button("All events in the series", role: .destructive) {
                    cancel { try await session.cancelEvent(event.id) }
                }
            } else {
                Button("Cancel event", role: .destructive) {
                    cancel { try await session.cancelEvent(event.id) }
                }
            }
            Button("Keep it", role: .cancel) {
                // Closing the dialog is all it does.
            }
        } message: {
            Text("It's taken off everyone's calendar.")
        }
    }

    private func editAndCancelButtons(canEdit: Bool) -> some View {
        HStack(spacing: Theme.Spacing.s) {
            if canEdit {
                Button("Edit") { isEditing = true }
                    .buttonStyle(.huddle())
            }
            Button(isCancelling ? "Cancelling…" : "Cancel event") { isConfirmingCancel = true }
                .buttonStyle(.huddle(.danger))
                .disabled(isCancelling)
        }
    }

    private func planningEntry(_ room: BareJID) -> some View {
        Button {
            planning = PlanningDestination(room: room)
        } label: {
            Label("Open planning", systemImage: "calendar.badge.clock")
        }
        .buttonStyle(.huddle())
    }

    private struct PlanningDestination: Identifiable {
        let room: BareJID
        var id: BareJID { room }
    }

    private func cancel(_ action: @escaping () async throws -> Void) {
        isCancelling = true
        errorMessage = nil
        Task {
            do {
                try await action()
                dismiss()
            } catch {
                errorMessage = ActionErrorCopy.message(for: error, fallback: "Couldn't cancel the event. Try again.")
            }
            isCancelling = false
        }
    }
}

/// The title, when, how it repeats, where, and who organised it.
private struct EventFacts: View {
    @Environment(\.eventsCalendar) private var calendar
    let event: CommunityEvent
    let occurrence: EventOccurrence?
    var names: DisplayNameStore?

    var body: some View {
        let copy = EventsCopy(calendar: calendar)
        VStack(alignment: .leading, spacing: Theme.Spacing.m) {
            Text(occurrence?.title ?? event.title)
                .huddleText(Theme.Typography.title)
                .foregroundStyle(Theme.Colors.fg)
                .accessibilityAddTraits(.isHeader)
            VStack(alignment: .leading, spacing: Theme.Spacing.s) {
                if let occurrence {
                    let when = copy.when(occurrence)
                    EventFactRow(symbol: "calendar", text: when.date, detail: when.time)
                } else {
                    EventFactRow(symbol: "calendar", text: "No date yet")
                }
                if let rule = event.recurrence, let start = event.start {
                    EventFactRow(symbol: "repeat", text: copy.repeatSummary(rule, startingAt: start))
                }
                if let location = occurrence?.location ?? event.location {
                    EventFactRow(symbol: "mappin", text: location)
                }
                if let organizer = event.organizer {
                    EventFactRow(symbol: "person", text: "Organised by \(CommunityCopy.name(of: organizer, names: names))")
                }
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

/// One fact about an event, with its symbol.
struct EventFactRow: View {
    let symbol: String
    let text: String
    var detail: String?

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.m) {
            Image(systemName: symbol)
                .font(.system(size: 14, weight: .medium))
                .foregroundStyle(Theme.Colors.fgSoft)
                .frame(width: 20)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(text)
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fg)
                if let detail {
                    Text(detail)
                        .huddleText(Theme.Typography.body)
                        .foregroundStyle(Theme.Colors.fgMuted)
                }
            }
        }
        .accessibilityElement(children: .combine)
    }
}
