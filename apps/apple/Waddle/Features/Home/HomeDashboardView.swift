import SwiftUI
import WaddleKit

struct HomeDashboardView: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(CallStageModel.self) private var callStage
    @Environment(\.eventsCalendar) private var calendar
    @Environment(\.locale) private var locale
    @State private var peopleSearch = ""
    @State private var showsAway = false

    var clock: Date?

    var body: some View {
        TimelineView(.everyMinute) { timeline in
            let now = clock ?? timeline.date
            let home = HomeDashboard(session: session, now: now, timeZone: calendar.timeZone, locale: locale)
            GeometryReader { pane in
                let width = min(pane.size.width, 1200)
                let insets = 2 * Theme.Spacing.xl
                if width >= Self.minDashboardWidth + Self.railWidth + insets {
                    HStack(spacing: 0) {
                        ScrollView {
                            dashboard(home, now: now, width: width - Self.railWidth - insets)
                                .padding(Theme.Spacing.xl)
                        }
                        ScrollView {
                            context(home)
                                .padding(Theme.Spacing.l)
                        }
                        .frame(width: Self.railWidth)
                        .background(Theme.Colors.bgRail)
                        .overlay(alignment: .leading) {
                            Rectangle().fill(Theme.Colors.borderSoft).frame(width: WaddleTokens.BorderWidth.hair)
                        }
                    }
                    .frame(width: width)
                    .frame(maxWidth: .infinity)
                } else {
                    ScrollView {
                        VStack(alignment: .leading, spacing: Theme.Spacing.xl) {
                            dashboard(home, now: now, width: max(0, width - insets))
                            context(home)
                        }
                        .padding(Theme.Spacing.xl)
                    }
                }
            }
        }
        .background(Theme.Colors.bg)
        .task(id: session.connection == .online) {
            guard clock == nil, session.connection == .online, session.events.needsRefresh() else { return }
            await session.refreshEvents()
        }
        .task(id: session.homeBotRooms) {
            guard clock == nil else { return }
            await session.loadHomeRoomBots()
        }
    }

    private static let railWidth: CGFloat = 240
    private static let minDashboardWidth: CGFloat = 424

    private func dashboard(_ home: HomeDashboard, now: Date, width: CGFloat) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xl) {
            HomeHero(home: home) { perform(home.nextAction) }
            if let guidance = home.roomGuidance {
                HomeRoomGuidance(guidance: guidance)
            }
            if !home.activity.isEmpty {
                HomeActivity(
                    cards: home.activity, liveCount: home.liveCount, now: now, width: width, perform: perform, end: end
                )
            }
            if !home.attention.isEmpty {
                HomeAttention(rooms: home.attention) { navigation.open($0) }
            }
            HomeDirectMessages(messages: home.directMessages, now: now, columns: width >= 440 ? 2 : 1) { navigation.open($0) }
        }
        .frame(width: width, alignment: .leading)
    }

    private func context(_ home: HomeDashboard) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.l) {
            HomeNextEvent(event: home.event) { navigation.show(.events) }
            HomePeopleRail(people: home.people, query: $peopleSearch, showsAway: $showsAway) {
                navigation.open(session.directConversation(with: $0))
            }
        }
    }

    private func perform(_ action: HomeDashboard.Action) {
        switch action {
        case .browseRooms:
            navigation.show(.browseRooms)
        case .open(let conversation):
            navigation.open(conversation)
        case .join(let room):
            Task { await session.joinLiveRoomCall(in: room) }
        case .answer(let sid):
            Task { await session.calls.answer(sid: sid) }
        case .returnToCall(let conversation, let sid):
            guard session.calls.state.sid == sid, session.calls.state.sessionConversation == conversation else { return }
            callStage.update(sid) { $0.size = .split }
            navigation.open(conversation)
        }
    }

    private func end(_ action: HomeActivityCard.EndAction) {
        Task { await session.calls.end(sid: action.sid) }
    }
}
