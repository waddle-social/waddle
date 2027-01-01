import SwiftUI
import WaddleKit

/// Who waits to be let into the calls we moderate, under the call dock: a
/// moderator is told wherever they are in the app. One card per account.
/// Absent while nobody waits.
struct CallWaitingListCard: View {
    /// Absent in a snapshot or a presentation given no app state.
    @Environment(AppState.self) private var app: AppState?
    @Environment(SessionCoordinator.self) private var shown: SessionCoordinator?
    /// See `SessionCallDock.isInSheet`.
    var isInSheet = false

    var body: some View {
        ForEach(accounts, id: \.session.account.jid) { account in
            SessionCallWaitingList(session: account.session, tenant: account.tenant, announcesChanges: !isInSheet)
        }
    }

    /// The shown account first, then the others on the device.
    private var accounts: [(session: SessionCoordinator, tenant: String?)] {
        let others = (app?.accounts.accounts ?? []).compactMap { account in
            app?.coordinator(for: account.key).map { (session: $0, tenant: Optional(account.tenant)) }
        }
        return (shown.map { [(session: $0, tenant: nil)] } ?? []) + others.filter { $0.session !== shown }
    }
}

private struct SessionCallWaitingList: View {
    let session: SessionCoordinator
    let tenant: String?
    let announcesChanges: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    var body: some View {
        @Bindable var list = session.callWaitingList
        let rows = session.shownCallWaiters.map { waiter in
            CallWaitingListView.Row(
                waiter: waiter, name: session.names.name(of: waiter.account),
                roomName: session.directory.title(for: .room(waiter.room)), isAnswering: list.answering.contains(waiter))
        }
        ZStack {
            if !rows.isEmpty || list.problem != nil {
                CallWaitingListView(
                    rows: rows, tenant: tenant, problem: list.problem, isExpanded: $list.isExpanded,
                    announcesChanges: announcesChanges
                ) { waiter, answer in
                    Task { await list.answer(waiter, answer) }
                }
                .frame(maxWidth: CallDockView.maxWidth)
                .padding(.horizontal, Theme.Spacing.m)
                .padding(.vertical, Theme.Spacing.s)
                .frame(maxWidth: .infinity)
                .environment(session)
                .transition(reduceMotion ? .opacity : .move(edge: .top).combined(with: .opacity))
            }
        }
        .huddleAnimation(.settle, value: rows.map(\.waiter))
    }
}

/// The list itself. Pure: everything it shows is passed in. The account is
/// shown beside the name: a name is chosen, the account is not.
struct CallWaitingListView: View {
    struct Row: Hashable, Identifiable {
        let waiter: CallWaiter
        let name: String
        let roomName: String
        var isAnswering = false
        var id: CallWaiter { waiter }
    }

    let rows: [Row]
    /// The account they wait on, when it is not the one shown.
    var tenant: String?
    /// Why the last answer did not do what was asked.
    var problem: String?
    @Binding var isExpanded: Bool
    /// Whether this card speaks its changes; one per screen does.
    var announcesChanges = true
    let answer: @MainActor (CallWaiter, WaitAnswer) -> Void

    /// More than these scroll, so that the card leaves room for the app.
    private var maxRows: Int { isShort ? 1 : 3 }
    @ScaledMetric(relativeTo: .body) private var scrollHeight: CGFloat = 264
    @ScaledMetric(relativeTo: .body) private var shortScrollHeight: CGFloat = 72
    /// An iPhone on its side.
    private var isShort: Bool {
        #if os(iOS)
        verticalSizeClass == .compact
        #else
        false
        #endif
    }
    #if os(iOS)
    @Environment(\.verticalSizeClass) private var verticalSizeClass
    #endif

    var body: some View {
        HuddleCard(isLive: !rows.isEmpty) {
            VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                if !rows.isEmpty { header }
                if isExpanded {
                    if rows.count > maxRows {
                        ScrollView { people }.frame(height: isShort ? shortScrollHeight : scrollHeight)
                    } else if !rows.isEmpty {
                        people
                    }
                }
                if let problem {
                    Text(problem)
                        .huddleText(Theme.Typography.label)
                        .foregroundStyle(Theme.Colors.warningText)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .environment(\.huddleGround, Theme.Colors.surface)
        .accessibilityElement(children: .contain)
        .accessibilityLabel(Text("Waiting to join"))
        .onChange(of: rows.map(\.waiter), initial: true) { before, now in
            // Who came, never who was there already when somebody else left.
            let known = before == now ? [] : Set(before)
            guard announcesChanges, let latest = rows.last(where: { !known.contains($0.waiter) }) else { return }
            AccessibilityNotification.Announcement("\(latest.name) is waiting to join the call in \(latest.roomName).").post()
        }
        .onChange(of: problem, initial: true) { _, problem in
            if announcesChanges, let problem { AccessibilityNotification.Announcement(problem).post() }
        }
    }

    private var header: some View {
        HStack(spacing: Theme.Spacing.s) {
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(rows.count == 1 ? "1 person is waiting" : "\(rows.count) people are waiting")
                    .huddleText(Theme.Typography.subtitle)
                    .foregroundStyle(Theme.Colors.fg)
                    .accessibilityAddTraits(.isHeader)
                if let tenant {
                    Text("On \(tenant)")
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                }
            }
            Spacer(minLength: Theme.Spacing.s)
            Button { isExpanded.toggle() } label: {
                Image(systemName: isExpanded ? "chevron.up" : "chevron.down")
            }
            .buttonStyle(.huddle(size: .small))
            .accessibilityLabel(Text(isExpanded ? "Hide who is waiting" : "Show who is waiting"))
            .help(isExpanded ? "Hide who is waiting" : "Show who is waiting")
        }
    }

    private var people: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.m) {
            ForEach(rows) { row in
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: Theme.Spacing.m) {
                        person(row)
                        Spacer(minLength: Theme.Spacing.s)
                        HStack(spacing: Theme.Spacing.s) { buttons(row, stretched: false) }
                    }
                    VStack(alignment: .leading, spacing: Theme.Spacing.s) {
                        person(row)
                        HStack(spacing: Theme.Spacing.s) { buttons(row, stretched: true) }
                    }
                }
            }
        }
    }

    private func person(_ row: Row) -> some View {
        HStack(spacing: Theme.Spacing.m) {
            CallPersonAvatar(name: row.name, jid: row.waiter.account, size: Theme.Size.smallAvatar)
            VStack(alignment: .leading, spacing: 0) {
                Text(row.name)
                    .huddleText(Theme.Typography.label)
                    .foregroundStyle(Theme.Colors.fg)
                Text(row.waiter.account.description)
                Text("Wants to join \(row.roomName)")
            }
            .huddleText(Theme.Typography.caption)
            .foregroundStyle(Theme.Colors.fgMuted)
            .fixedSize(horizontal: false, vertical: true)
        }
        .accessibilityElement(children: .combine)
    }

    @ViewBuilder
    private func buttons(_ row: Row, stretched: Bool) -> some View {
        Group {
            Button { answer(row.waiter, .deny) } label: {
                Text("Don’t let in").frame(maxWidth: stretched ? .infinity : nil)
            }
            .buttonStyle(.huddle(size: .small))
            .accessibilityLabel(Text("Don’t let \(row.waiter.account) into the call in \(row.roomName)"))
            Button { answer(row.waiter, .admit) } label: {
                Text("Let in").frame(maxWidth: stretched ? .infinity : nil)
            }
            .buttonStyle(.huddle(.primary, size: .small))
            .accessibilityLabel(Text("Let \(row.waiter.account) into the call in \(row.roomName)"))
        }
        .disabled(row.isAnswering)
    }
}
