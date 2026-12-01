import SwiftUI
import WaddleKit

/// A channel, group DM or 1:1 conversation: header, timeline, typing line
/// and composer.
struct ConversationScreen: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @State private var pinsSheetConversation: ConversationID?
    @State private var lastCallExpiry: SubtitleExpiry?
    private var placement = ConversationInspectorPlacement()

    private struct SubtitleExpiry: Hashable {
        let conversation: ConversationID
        let date: Date
    }

    let conversation: ConversationID

    init(conversation: ConversationID) {
        self.conversation = conversation
    }

    var body: some View {
        let header = ConversationHeaderText.make(for: conversation, session: session)
        let expiredAt = lastCallExpiry?.conversation == conversation ? lastCallExpiry?.date : nil
        let subtitle = ConversationHeaderText.subtitle(for: conversation, session: session, now: max(.now, expiredAt ?? .distantPast))
        let expiry = subtitle?.expiresAt.map { SubtitleExpiry(conversation: conversation, date: $0) }
        ConversationContent(
            conversation: conversation,
            header: header,
            composer: ComposerDraftStore.shared.model(for: ComposerDraftStore.Key(
                account: session.account.jid,
                conversation: conversation,
                thread: nil
            ))
        )
        .id(conversation)
        // A pushed conversation paints its own page ground.
        .background(Theme.Colors.bg)
        // Keep the navigation chrome alive while the timeline and composer reset.
        .navigationTitle(header.title)
        #if os(iOS)
        .navigationBarTitleDisplayMode(.inline)
        #endif
        #if os(macOS)
        .navigationSubtitle(subtitle?.text ?? "")
        #endif
        .toolbar {
            ConversationToolbar(
                conversation: conversation,
                subtitle: subtitle?.text,
                isCompact: !placement.usesInspector,
                canCall: conversation.isRoom
                    ? session.canJoinGroupCall(in: conversation.jid)
                    : !session.calls.state.isLive && session.connection == .online,
                roomHasCall: conversation.isRoom && session.calls.groupPresence.hasCall(in: conversation.jid),
                onCall: startCall,
                onSearch: { navigation.sheet = .search(conversation) },
                onPins: showPins,
                onDetails: { navigation.showDetails(of: conversation, usesInspector: placement.usesInspector) }
            )
        }
        .sheet(isPresented: showsPinsSheet) {
            PinnedMessagesSheet(conversation: conversation)
                .carryingCallDock()
                .environment(session)
                .environment(navigation)
        }
        .onChange(of: conversation) { _, current in
            // Leaving a conversation discards its sheet and subtitle clock, including on return.
            if let pinsSheetConversation, pinsSheetConversation != current { self.pinsSheetConversation = nil }
            if let lastCallExpiry, lastCallExpiry.conversation != current { self.lastCallExpiry = nil }
        }
        .task(id: expiry) {
            guard let expiry else { return }
            try? await Task.sleep(for: .seconds(max(0, expiry.date.timeIntervalSinceNow)))
            if !Task.isCancelled { lastCallExpiry = expiry }
        }
    }

    private var showsPinsSheet: Binding<Bool> {
        Binding(
            get: { pinsSheetConversation == conversation },
            set: { presented in
                if !presented, pinsSheetConversation == conversation { pinsSheetConversation = nil }
            }
        )
    }

    private func showPins() {
        if placement.usesInspector {
            navigation.inspector = navigation.inspector == .pins ? nil : .pins
        } else {
            pinsSheetConversation = conversation
        }
    }

    /// The dock owns the call UI. A room's buttons start or join its call.
    private func startCall(video: Bool) {
        guard !conversation.isRoom else {
            let room = conversation.jid
            Task { await session.joinGroupCall(in: room, video: video) }
            return
        }
        let calls = session.calls
        let peer = conversation.jid
        Task { _ = await calls.startCall(to: peer, media: CallMedia(audio: true, video: video)) }
    }
}

/// Keeps row actions, scroll and focus state local to one mounted conversation.
/// The session owns the unread divider so a second screen for the same room
/// can show the divider after the first has cleared the unread count.
private struct ConversationContent: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(AppState.self) private var app
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var actions: MessageActionModel
    /// Names this screen to the session: the split view can hold two
    /// screens for one conversation.
    @State private var screenID = ConversationScreenID()
    /// A focus request whose row is not loaded yet, while history pages in.
    @State private var pendingFocus: FocusRequest?
    @State private var showsRevealMiss = false

    let conversation: ConversationID
    let header: ConversationHeaderText
    let composer: ComposerModel

    init(conversation: ConversationID, header: ConversationHeaderText, composer: ComposerModel) {
        self.conversation = conversation
        self.header = header
        self.composer = composer
        _actions = State(initialValue: MessageActionModel(conversation: conversation, composer: composer, thread: nil))
    }

    var body: some View {
        ConversationTimelineContainer(
            conversation: conversation, header: header, unreadAnchorID: session.unreadAnchor(for: conversation))
            // Opposite the jump-to-latest pill, which sits at the newest
            // edge: the top in the social order.
            .overlay(alignment: newestFirst ? .bottom : .top) {
                ZStack {
                    if let phase = revealPhase {
                        TimelineRevealBanner(phase: phase, edge: newestFirst ? .bottom : .top)
                            .transition(.move(edge: newestFirst ? .bottom : .top).combined(with: .opacity))
                    }
                }
                .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: revealPhase)
            }
            .safeAreaInset(edge: .top, spacing: 0) {
                VStack(alignment: .leading, spacing: 0) {
                    ConnectionBanner(status: session.connection)
                    if conversation.isRoom {
                        RoomCallBanner(room: conversation.jid)
                    }
                    if newestFirst {
                        composerStack(placeholder: header.composerPlaceholder)
                    }
                }
            }
            .safeAreaInset(edge: .bottom, spacing: 0) {
                if !newestFirst {
                    composerStack(placeholder: header.composerPlaceholder)
                }
            }
            .modifier(ConversationDropTarget(composer: composer))
            .animation(reduceMotion ? nil : .easeInOut(duration: 0.2), value: session.connection)
            .environment(actions)
            .modifier(MessageActionDialogs(actions: actions))
            .task(id: conversation) {
                // A screen that went before this ran has already closed.
                guard !Task.isCancelled else { return }
                await session.open(conversation, screen: screenID)
            }
            .task(id: conversation) {
                // A room's call goes to its own server's mixer; a server
                // with none stops the room offering a call.
                guard conversation.isRoom, !Task.isCancelled else { return }
                await session.discoverGroupCallService(in: conversation.jid)
            }
            .onChange(of: navigation.focusRequest, initial: true) { _, request in
                guard let request, request.conversation == conversation else { return }
                navigation.focusRequest = nil
                focus(on: request)
            }
            .task(id: pendingFocus) {
                await reveal(pendingFocus)
            }
            .task(id: showsRevealMiss) {
                guard showsRevealMiss else { return }
                try? await Task.sleep(nanoseconds: 2_500_000_000)
                guard !Task.isCancelled else { return }
                showsRevealMiss = false
            }
            .onDisappear {
                session.close(conversation, screen: screenID)
                session.stopTyping(in: conversation, notify: true)
            }
    }

    /// The social order puts the composer above the feed, newest first,
    /// with the typing line under it next to where messages arrive.
    private var newestFirst: Bool {
        app.preferences.messageOrder.isNewestFirst
    }

    /// The typing line sits between the composer and the feed.
    private func composerStack(placeholder: String) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
            if !newestFirst {
                ConversationTypingIndicator(conversation: conversation)
            }
            ConversationComposer(
                model: composer,
                conversation: conversation,
                thread: nil,
                placeholder: placeholder
            )
            if newestFirst {
                ConversationTypingIndicator(conversation: conversation)
                    .padding(.bottom, Theme.Spacing.xs)
            }
        }
    }

    private var revealPhase: TimelineRevealBanner.Phase? {
        if pendingFocus != nil { return .finding }
        return showsRevealMiss ? .missed : nil
    }

    /// Scrolls to a loaded row at once; otherwise hands the request to
    /// `reveal`, replacing (and so cancelling) any search still running.
    private func focus(on request: FocusRequest) {
        showsRevealMiss = false
        // Resolve the wire id, then scroll using the row's local key.
        if let item = session.timelines.timeline(for: conversation).item(withID: request.messageID) {
            pendingFocus = nil
            actions.scrollRequest = item.presentationID
        } else {
            pendingFocus = request
        }
    }

    /// Pages history back until the requested row is loaded, then scrolls
    /// to it and highlights it.
    private func reveal(_ request: FocusRequest?) async {
        guard let request else { return }
        let outcome = await session.reveal(messageID: request.messageID, in: conversation)
        guard !Task.isCancelled else { return }
        pendingFocus = nil
        if case .found = outcome,
           let item = session.timelines.timeline(for: conversation).item(withID: request.messageID) {
            actions.scrollRequest = item.presentationID
        } else {
            showsRevealMiss = true
        }
    }
}
