import SwiftUI
import WaddleKit

/// The call dock: the shown account's call slot, or, while another account's
/// call has the device's line, that call, drawn with its own session and
/// named for its account. A call is on one account and is reached from any.
struct CallDock: View {
    /// Absent in a snapshot or a presentation given no app state.
    @Environment(AppState.self) private var app: AppState?
    @Environment(SessionCoordinator.self) private var shown: SessionCoordinator?
    /// See `SessionCallDock.isInSheet`.
    var isInSheet = false

    var body: some View {
        VStack(spacing: 0) {
            dock
            CallWaitCard(isInSheet: isInSheet)
            CallWaitingListCard(isInSheet: isInSheet)
        }
    }

    @ViewBuilder
    private var dock: some View {
        if let app, let owner = app.calls.session, owner.coordinator !== shown, owner.coordinator.calls.state.isLive {
            SessionCallDock(isInSheet: isInSheet, elsewhere: .init(tenant: owner.account.tenant) {
                Task { await app.switchAccount(to: owner.account.key) }
            })
            .environment(owner.coordinator)
            .environment(owner.callStage)
            .environment(\.callMediaControls, owner.callMedia)
            .environment(\.accountKey, owner.account.key)
        } else {
            SessionCallDock(isInSheet: isInSheet)
        }
    }
}

/// One session's call dock: shows the call slot through
/// `CallDockView`, or `GroupCallDockView` for a room's call, runs the
/// in-call clock, and answers through the store. Absent while the slot is
/// idle, and while the call has a stage of its own, beside its conversation
/// or over a phone's screen (`CallSurface`): one surface draws a call.
struct SessionCallDock: View {
    /// The call is on an account that is not shown: its dock says which,
    /// and opening it shows that account.
    struct Elsewhere {
        let tenant: String
        let show: @MainActor () -> Void
    }

    /// Absent where a presentation was given no session.
    @Environment(SessionCoordinator.self) private var session: SessionCoordinator?
    @Environment(NavigationModel.self) private var navigation: NavigationModel?
    @Environment(\.callMediaControls) private var media
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    /// Absent in a sheet given no session; a dock there never yields anyway.
    @Environment(CallStageModel.self) private var stageModel: CallStageModel?
    /// Absent in a sheet, whose dock never yields.
    @Environment(CallWindowLayout.self) private var layout: CallWindowLayout?
    @CallPlatform private var platform
    /// The dock a sheet carries. It stays quiet, so a stage change is spoken
    /// once, and it leaves the video of a call in session to the surface
    /// behind the sheet.
    var isInSheet = false
    var elsewhere: Elsewhere?
    @State private var speaking = SpeakingHold()

    var body: some View {
        let state = session?.calls.state ?? .idle
        let phase = media?.phase ?? .idle
        let stage = CallStage(state: state, media: phase)
        let group = GroupCallStage(state: state, media: phase)
        let surface = stageModel?.surface(of: state, open: navigation?.selection, platform: platform, in: layout)
            ?? CallSurface.placement(of: state, open: navigation?.selection, platform: platform, pane: nil)
        let content = surface
            .dockContent(
                isInSession: state.sessionConversation != nil, isInSheet: isInSheet, isOnShownAccount: elsewhere == nil)
        let shown = content == .hidden ? nil : stage
        let speakers = (media?.participants ?? []).lazy.filter(\.isSpeaking).map(\.identity)
        ZStack {
            if let shown, let session {
                // A floating call's picture is in its window: a track keeps one renderer.
                let floats = state.sid.flatMap { stageModel?.stage(of: $0).isFloating } ?? false
                VStack(spacing: Theme.Spacing.xs) {
                    clocked(shown, group: group, showsVideo: content == .call && !floats, in: session)
                    if let notice = session.calls.hostNotice {
                        Text(notice)
                            .huddleText(Theme.Typography.caption)
                            .foregroundStyle(Theme.Colors.fg)
                    }
                    if let elsewhere {
                        Text("On \(elsewhere.tenant)")
                            .huddleText(Theme.Typography.caption)
                            .foregroundStyle(Theme.Colors.fgMuted)
                            .accessibilityLabel(Text("This call is on the account at \(elsewhere.tenant)"))
                    }
                }
                    .frame(maxWidth: CallDockView.maxWidth)
                    .padding(.horizontal, Theme.Spacing.m)
                    .padding(.vertical, Theme.Spacing.s)
                    .frame(maxWidth: .infinity)
                    .transition(reduceMotion ? .opacity : .move(edge: .top).combined(with: .opacity))
            }
        }
        .huddleAnimation(.settle, value: shown == nil)
        .onChange(of: GroupCallRoster.speakers(speakers), initial: true) { _, accounts in
            speaking.update(accounts)
        }
    }

    @ViewBuilder
    private func clocked(_ stage: CallStage, group: GroupCallStage?, showsVideo: Bool, in session: SessionCoordinator) -> some View {
        let video = showsVideo ? dockVideo : CallDockVideo()
        // The media session keeps the start time, so every dock on screen
        // shows the same clock.
        if stage.isInSession, let connectedAt = media?.connectedSince {
            TimelineView(.periodic(from: connectedAt, by: 1)) { context in
                dock(stage, group: group, elapsed: .seconds(context.date.timeIntervalSince(connectedAt)), video: video, in: session)
            }
        } else {
            dock(stage, group: group, elapsed: nil, video: video, in: session)
        }
    }

    @ViewBuilder
    private func dock(
        _ stage: CallStage, group: GroupCallStage?, elapsed: Duration?, video: CallDockVideo, in session: SessionCoordinator
    ) -> some View {
        let commands = CallCommands(calls: session.calls, media: media)
        // On a phone the stage covers the screen once opened; a sheet's dock is over whatever would show it.
        let open: (@MainActor () -> Void)? = if let elsewhere {
            // Its stage is in its own account's shell.
            session.calls.state.sessionConversation != nil ? elsewhere.show : nil
        } else if platform == .phone, !isInSheet, let stageModel,
            let sid = session.calls.state.sid, session.calls.state.sessionConversation != nil {
            { stageModel.update(sid) { $0.open() } }
        } else {
            nil
        }
        if let group {
            GroupCallDockView(
                stage: group,
                roomName: session.directory.title(for: .room(group.room)),
                roomSymbol: session.directory.channel(for: group.room).map(ChannelSymbol.name(for:)) ?? "number",
                rows: session.callRoster(of: group, media: media?.callRoster, speaking: speaking.shown),
                elapsed: elapsed,
                isMicrophoneOn: media?.isMicrophoneOn ?? false,
                isCameraOn: media?.isCameraOn ?? false,
                isHandRaised: session.calls.isHandRaised,
                isViewer: media?.isViewer == true,
                video: video,
                notice: media?.dockNotice,
                announcesChanges: !isInSheet,
                actions: GroupCallDockActions(
                    leave: commands.hangUp, toggleMicrophone: commands.toggleMicrophone,
                    toggleCamera: commands.toggleCamera, toggleHand: commands.toggleHand, open: open
                )
            )
        } else {
            CallDockView(
                stage: stage,
                peerName: stage.peer.map { ConversationHeaderText.make(for: .direct($0), session: session).name } ?? "",
                peerJID: stage.peer,
                elapsed: elapsed,
                isMicrophoneOn: media?.isMicrophoneOn ?? false,
                isCameraOn: media?.isCameraOn ?? false,
                video: video,
                notice: media?.dockNotice,
                announcesChanges: !isInSheet,
                actions: CallDockActions(
                    accept: commands.accept, decline: commands.decline, hangUp: commands.hangUp,
                    toggleMicrophone: commands.toggleMicrophone, toggleCamera: commands.toggleCamera,
                    dismiss: commands.dismiss, open: open
                )
            )
        }
    }

    private var dockVideo: CallDockVideo {
        guard let media else { return CallDockVideo() }
        let cameras = media.dockCameraIdentities
        let preview = cameras.local.flatMap { media.video(of: $0, source: .camera) }
        // A shared screen is what the call is about while it is shared.
        if let sharer = cameras.remoteScreen, let screen = media.video(of: sharer, source: .screen) {
            return CallDockVideo(
                remote: screen, preview: preview, screenSharer: sharerName(sharer)
            )
        }
        return CallDockVideo(remote: cameras.remote.flatMap { media.video(of: $0, source: .camera) }, preview: preview)
    }

    /// The account sharing its screen, by display name, else localpart.
    private func sharerName(_ identity: String) -> String {
        guard let account = JID(parsing: identity)?.bare else { return identity }
        return session?.names.name(of: account) ?? account.localpart ?? identity
    }
}

extension View {
    /// A sheet or a cover hides the shell's dock, so it carries its own: a
    /// call that arrives while it is open is still seen and can be answered.
    func carryingCallDock() -> some View {
        VStack(spacing: 0) {
            CallDock(isInSheet: true)
            self
        }
    }
}
