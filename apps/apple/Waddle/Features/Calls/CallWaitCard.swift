import SwiftUI
import WaddleKit

/// Our place in a room call's waiting room, under the call dock: that we
/// wait, and why we did not get in. Being let in needs no tap. Absent
/// while nothing holds us.
struct CallWaitCard: View {
    /// Absent in a snapshot or a presentation given no app state.
    @Environment(AppState.self) private var app: AppState?
    @Environment(SessionCoordinator.self) private var shown: SessionCoordinator?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// See `SessionCallDock.isInSheet`.
    var isInSheet = false

    var body: some View {
        let owner = owner
        ZStack {
            if let owner, let held = owner.session.calls.wait.held {
                let wait = owner.session.calls.wait
                CallWaitCardView(
                    phase: held.phase,
                    roomName: owner.session.directory.title(for: .room(held.call.room)),
                    tenant: owner.tenant,
                    canJoin: !wait.isBusyElsewhere,
                    announcesChanges: !isInSheet,
                    dismiss: wait.cancel, join: wait.joinAdmitted, askAgain: wait.askAgain
                )
                .frame(maxWidth: CallDockView.maxWidth)
                .padding(.horizontal, Theme.Spacing.m)
                .padding(.vertical, Theme.Spacing.s)
                .frame(maxWidth: .infinity)
                .transition(reduceMotion ? .opacity : .move(edge: .top).combined(with: .opacity))
            }
        }
        .huddleAnimation(.settle, value: owner == nil)
    }

    /// The shown account's wait, else that of another account on the device.
    private var owner: (session: SessionCoordinator, tenant: String?)? {
        if let shown, shown.calls.wait.held != nil { return (shown, nil) }
        guard let app else { return nil }
        for account in app.accounts.accounts {
            guard let session = app.coordinator(for: account.key), session !== shown, session.calls.wait.held != nil else { continue }
            return (session, account.tenant)
        }
        return nil
    }
}

/// The card itself. Pure: everything it shows is passed in.
struct CallWaitCardView: View {
    let phase: CallWait.Phase
    let roomName: String
    /// The account that waits, when it is not the one shown.
    var tenant: String?
    /// No other call is going on.
    var canJoin = true
    /// Whether this card speaks its changes; one per screen does.
    var announcesChanges = true
    let dismiss: @MainActor () -> Void
    let join: @MainActor () -> Void
    let askAgain: @MainActor () -> Void

    @ScaledMetric(relativeTo: .body) private var glyphSize: CGFloat = 17

    var body: some View {
        HuddleCard {
            ViewThatFits(in: .horizontal) {
                HStack(spacing: Theme.Spacing.m) {
                    message
                    Spacer(minLength: Theme.Spacing.s)
                    buttons(stretched: false)
                }
                VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                    message
                    HStack(spacing: Theme.Spacing.s) { buttons(stretched: true) }
                }
            }
        }
        .environment(\.huddleGround, Theme.Colors.surface)
        .huddleAnimation(.settle, value: phase)
        .accessibilityElement(children: .contain)
        .accessibilityLabel(Text("Waiting room"))
        .onChange(of: phase, initial: true) {
            if announcesChanges { AccessibilityNotification.Announcement("\(copy.title). \(copy.detail)").post() }
        }
    }

    private var message: some View {
        HStack(spacing: Theme.Spacing.m) {
            Image(systemName: symbol)
                .font(.system(size: glyphSize, weight: .semibold))
                .foregroundStyle(phase.isOpen || phase == .admitted ? Theme.Colors.liveText : Theme.Colors.fgSoft)
                .frame(width: Theme.Size.callAvatar, height: Theme.Size.callAvatar)
                .background(Circle().fill(Theme.Colors.surface2))
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                Text(copy.title)
                    .huddleText(Theme.Typography.subtitle)
                    .foregroundStyle(Theme.Colors.fg)
                Text(copy.detail)
                    .huddleText(Theme.Typography.label.weight(400))
                    .foregroundStyle(Theme.Colors.fgMuted)
                if let tenant {
                    Text("On \(tenant)")
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                        .accessibilityLabel(Text("This is on the account at \(tenant)"))
                }
            }
            .fixedSize(horizontal: false, vertical: true)
        }
        .accessibilityElement(children: .combine)
    }

    private var symbol: String {
        switch phase {
        case .asking, .waiting, .joining: "hourglass"
        case .admitted: "door.left.hand.open"
        case .denied, .unanswered, .ended, .failed: "phone.down.fill"
        }
    }

    private var copy: (title: String, detail: String) {
        switch phase {
        case .asking: ("Asking to join…", roomName)
        case .waiting: ("Waiting to be let in", "You’ll join the call in \(roomName) as soon as a moderator lets you in.")
        case .joining: ("Joining…", roomName)
        case .admitted:
            ("You can join now", "A moderator let you into the call in \(roomName)."
                + (canJoin ? "" : " Leave your current call to join."))
        case .denied(let reason): ("You weren’t let in", reason ?? "A moderator didn’t let you into the call in \(roomName).")
        case .unanswered: ("Nobody answered", "Nobody was available to let you into the call in \(roomName).")
        case .ended: ("The call has ended", "There’s no call in \(roomName) right now.")
        case .failed(let reason): ("Couldn’t join the call", reason)
        }
    }

    @ViewBuilder
    private func buttons(stretched: Bool) -> some View {
        switch phase {
        case .asking, .waiting, .joining: button("Cancel", stretched: stretched, dismiss)
        case .admitted:
            button("Not now", stretched: stretched, dismiss)
            button("Join", .live, stretched: stretched, join).disabled(!canJoin)
        case .denied, .ended: button("Close", stretched: stretched, dismiss)
        case .unanswered:
            button("Close", stretched: stretched, dismiss)
            button("Ask again", .primary, stretched: stretched, askAgain)
        case .failed:
            button("Close", stretched: stretched, dismiss)
            button("Try again", .primary, stretched: stretched, askAgain)
        }
    }

    private func button(
        _ title: String, _ variant: HuddleButtonStyle.Variant = .secondary, stretched: Bool,
        _ action: @escaping @MainActor () -> Void
    ) -> some View {
        Button(action: action) {
            Text(title).frame(maxWidth: stretched ? .infinity : nil)
        }
        .buttonStyle(.huddle(variant))
    }
}
