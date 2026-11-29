import SwiftUI
import WaddleKit

struct HomeDashboardView: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(CallStageModel.self) private var callStage
    @Environment(\.callMediaControls) private var media
    @State private var peopleSearch = ""
    @State private var showsAway = false
    @State private var callListAsOf = Date()
    @State private var joinFailure: String?

    var clock: Date?

    var body: some View {
        let now = clock ?? max(callListAsOf, Date())
        let roster = session.calls.state.isGroupPhase ? media?.callRoster : nil
        let home = HomeDashboard(session: session, now: now, callMediaRoster: roster)
        let callExpiry = LiveCalls.nextExpiry(of: session.calls.elsewhere.calls, after: now)
        GeometryReader { pane in
            let width = min(pane.size.width, 1200)
            let insets = 2 * Theme.Spacing.xl
            if width >= Self.minDashboardWidth + Self.railWidth + insets {
                HStack(spacing: 0) {
                    ScrollView {
                        dashboard(home, width: width - Self.railWidth - insets)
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
                    LazyVStack(alignment: .leading, spacing: Theme.Spacing.xl) {
                        dashboard(home, width: max(0, width - insets))
                        context(home)
                    }
                    .padding(Theme.Spacing.xl)
                }
            }
        }
        .safeAreaInset(edge: .top, spacing: 0) {
            if let joinFailure {
                Label(joinFailure, systemImage: "exclamationmark.triangle")
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.dangerText)
                    .padding(.horizontal, Theme.Spacing.xl)
                    .padding(.vertical, Theme.Spacing.s)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(Theme.Colors.bg)
            }
        }
        .background(Theme.Colors.bg)
        .task(id: callExpiry) {
            guard clock == nil, let callExpiry else { return }
            try? await Task.sleep(for: .seconds(max(0, callExpiry.timeIntervalSinceNow)))
            if !Task.isCancelled { callListAsOf = Date() }
        }
        .task(id: session.connection == .online) {
            guard clock == nil, session.connection == .online, session.events.needsRefresh() else { return }
            await session.refreshEvents()
        }
        .task(id: session.homeBotDiscovery) {
            guard clock == nil else { return }
            await session.loadHomeRoomBots()
        }
    }

    private static let railWidth: CGFloat = 240
    private static let minDashboardWidth: CGFloat = 424

    private func dashboard(_ home: HomeDashboard, width: CGFloat) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xl) {
            HomeHero(home: home, clock: clock) { perform(home.nextAction) }
            if let guidance = home.roomGuidance {
                HomeRoomGuidance(guidance: guidance)
            }
            if !home.activity.isEmpty {
                HomeActivity(
                    cards: home.activity, liveCount: home.liveCount, clock: clock, width: width, perform: perform, end: end
                )
            }
            if !home.attention.isEmpty {
                HomeAttention(rooms: home.attention, perform: perform)
            }
            HomeDirectMessages(messages: home.directMessages, clock: clock, columns: width >= 440 ? 2 : 1) { navigation.open($0) }
        }
        .frame(width: width, alignment: .leading)
    }

    private func context(_ home: HomeDashboard) -> some View {
        LazyVStack(alignment: .leading, spacing: Theme.Spacing.l) {
            HomeNextEvent(clock: clock) { navigation.show(.events) }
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
            Task {
                joinFailure = nil
                if let failure = await session.joinLiveRoomCall(in: room).unavailableMessage {
                    joinFailure = failure
                    AccessibilityNotification.Announcement(failure).post()
                }
            }
        case .answer(let sid):
            Task { await session.calls.answer(sid: sid) }
        case .returnToCall(let conversation, let sid):
            guard session.calls.state.sid == sid, session.calls.state.sessionConversation == conversation else { return }
            callStage.update(sid) { $0.size = .split }
            navigation.open(conversation)
        }
    }

    private func end(_ action: HomeActivityCard.EndAction) {
        Task { await action.perform(using: session.calls) }
    }
}
