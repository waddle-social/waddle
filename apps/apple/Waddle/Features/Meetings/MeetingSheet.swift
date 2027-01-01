import SwiftUI
import WaddleKit

/// The meeting a link names: when it is, and the way into its room and
/// call. Moves on by itself as the time passes.
struct MeetingSheet: View {
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.eventsCalendar) private var calendar
    @Environment(\.dismiss) private var dismiss
    @State private var visit: MeetingVisit

    init(visit: MeetingVisit) {
        _visit = State(initialValue: visit)
    }

    var body: some View {
        let state = visit.state
        NavigationStack {
            content(state)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .background(Theme.Colors.bg)
                .navigationTitle("Meeting")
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
        .frame(width: 440, height: 480)
        #endif
        .task { await visit.follow() }
        .onDisappear { visit.leave() }
        .onChange(of: state) { old, new in
            if let text = MeetingCopy.announcement(from: old, to: new) { announce(text) }
        }
        .onChange(of: visit.problem) { _, problem in
            if let problem { announce(problem.message) }
        }
    }

    @ViewBuilder
    private func content(_ state: MeetingState) -> some View {
        switch state {
        case .loading:
            ProgressView("Loading the meeting…")
        case .unavailable:
            VStack(spacing: 0) {
                EmptyStateView(
                    title: "Couldn't load this meeting", message: "Check your connection and try again.",
                    symbol: "wifi.exclamationmark"
                )
                .fixedSize(horizontal: false, vertical: true)
                Button("Try again") { visit.retry() }
                    .buttonStyle(.huddle())
            }
        case .notFound:
            VStack(spacing: 0) {
                EmptyStateView(
                    title: "Meeting not found",
                    message: "It was cancelled, the link is wrong, or it belongs to another account. "
                        + "We can't tell which from here. Check with whoever sent it.",
                    symbol: "calendar.badge.exclamationmark"
                )
                .fixedSize(horizontal: false, vertical: true)
                calendarButton
            }
        case let .noRoom(event):
            details(MeetingCopy(state, at: visit.now, calendar: calendar), title: event.title, on: nil, of: event) {
                calendarButton
            }
        case let .upcoming(event, date):
            details(MeetingCopy(state, at: visit.now, calendar: calendar), title: date.title, on: date, of: event) {
                openButton("Open room", .primary)
            }
        case let .open(event, date, _):
            details(
                MeetingCopy(state, at: visit.now, calendar: calendar, offersCall: visit.offersCall),
                title: date.title, on: date, of: event
            ) {
                if visit.offersCall {
                    Button(visit.entering == .joiningCall ? "Joining…" : "Join meeting") { enter(.joiningCall) }
                        .buttonStyle(.huddle(.live))
                        .disabled(visit.entering != nil)
                    openButton("Open room without joining", .secondary)
                } else {
                    openButton("Open room", .primary)
                }
            }
        case let .ended(event, date):
            details(
                MeetingCopy(state, at: visit.now, calendar: calendar), title: date?.title ?? event.title, on: date, of: event
            ) {
                calendarButton
                openButton("Open room", .secondary)
            }
        case let .archived(event):
            details(MeetingCopy(state, at: visit.now, calendar: calendar), title: event.title, on: nil, of: event) {
                calendarButton
                openButton("Open room", .secondary)
            }
        }
    }

    private func details(
        _ copy: MeetingCopy, title: String, on date: EventOccurrence?, of event: CommunityEvent,
        @ViewBuilder actions: () -> some View
    ) -> some View {
        ScrollView {
            HuddleCard(isLive: copy.isLive) {
                VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                    VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                        if let kicker = copy.kicker { self.kicker(kicker, isLive: copy.isLive) }
                        Text(title)
                            .huddleText(Theme.Typography.title)
                            .foregroundStyle(Theme.Colors.fg)
                            .accessibilityAddTraits(.isHeader)
                    }
                    if let date {
                        let when = EventsCopy(calendar: calendar).when(date)
                        EventFactRow(symbol: "calendar", text: when.date, detail: when.time)
                        if let location = date.location, copy.showsDetails {
                            EventFactRow(symbol: "mappin", text: location)
                        }
                        if let details = date.details, copy.showsDetails {
                            paragraph(details, color: Theme.Colors.fg).textSelection(.enabled)
                        }
                    }
                    if let body = copy.body { paragraph(body, color: Theme.Colors.fgMuted) }
                    ViewThatFits(in: .horizontal) {
                        HStack(spacing: Theme.Spacing.s) { actions() }
                        VStack(alignment: .leading, spacing: Theme.Spacing.s) { actions() }
                    }
                    if let problem = visit.problem {
                        Label(problem.message, systemImage: "exclamationmark.triangle")
                            .huddleText(Theme.Typography.caption)
                            .foregroundStyle(Theme.Colors.dangerText)
                            .fixedSize(horizontal: false, vertical: true)
                        if problem == .leftRoom {
                            Button("Browse rooms") {
                                navigation.show(.browseRooms)
                                dismiss()
                            }
                            .buttonStyle(.huddle(.secondary))
                        }
                    }
                }
            }
            .padding(Theme.Spacing.l)
        }
    }

    private func kicker(_ text: String, isLive: Bool) -> some View {
        HStack(spacing: Theme.Spacing.s) {
            if isLive {
                Circle()
                    .fill(Theme.Colors.live)
                    .frame(width: Theme.Size.liveDot, height: Theme.Size.liveDot)
                    .accessibilityHidden(true)
            }
            Text(text)
                .huddleText(Theme.Typography.sidebarSection)
                .foregroundStyle(isLive ? Theme.Colors.liveText : Theme.Colors.fgSoft)
        }
    }

    private func paragraph(_ text: String, color: Color) -> some View {
        Text(text)
            .huddleText(Theme.Typography.body)
            .foregroundStyle(color)
            .fixedSize(horizontal: false, vertical: true)
    }

    private func openButton(_ title: String, _ variant: HuddleButtonStyle.Variant) -> some View {
        Button(visit.entering == .openingRoom ? "Opening…" : title) { enter(.openingRoom) }
            .buttonStyle(.huddle(variant))
            .disabled(visit.entering != nil)
    }

    private var calendarButton: some View {
        Button("Go to the calendar") {
            navigation.show(.events)
            dismiss()
        }
        .buttonStyle(.huddle(.primary))
    }

    private func enter(_ entry: MeetingVisit.Entry) {
        Task {
            await visit.enter(entry) { room in
                navigation.open(room)
                dismiss()
            }
        }
    }

    private func announce(_ text: String) {
        AccessibilityNotification.Announcement(text).post()
    }
}
