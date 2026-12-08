import SwiftUI
import WaddleKit

/// A channel, group DM or 1:1 conversation: header, timeline, typing line
/// and composer.
struct ConversationScreen: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.accountKey) private var accountKey
    let conversation: ConversationID

    init(conversation: ConversationID) {
        self.conversation = conversation
    }

    var body: some View {
        ConversationContent(
            conversation: conversation,
            composer: ComposerDraftStore.shared.model(for: ComposerDraftStore.Key(
                account: accountKey,
                conversation: conversation,
                thread: nil
            ))
        )
        .id(conversation)
        // The timeline needs its own page ground when pushed on a stack.
        .background(Theme.Colors.bg)
    }
}

/// The screen body, created once per conversation so its action model
/// resets when the conversation changes. The "New messages" divider's
/// place is the session's: the split view builds this screen twice, and
/// the second never sees the messages unread.
private struct ConversationContent: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(AppState.self) private var app
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.hasSplitConversationToolbar) private var hasSplitConversationToolbar
    @State private var actions: MessageActionModel
    /// Names this screen to the session: the split view can hold two
    /// screens for one conversation.
    @State private var screenID = ConversationScreenID()
    /// A focus request whose row is not loaded yet, while history pages in.
    @State private var pendingFocus: FocusRequest?
    @State private var showsRevealMiss = false
    #if os(macOS)
    @State private var lastCallExpiry = Date.distantPast
    #endif

    let conversation: ConversationID
    let composer: ComposerModel

    init(conversation: ConversationID, composer: ComposerModel) {
        self.conversation = conversation
        self.composer = composer
        _actions = State(initialValue: MessageActionModel(conversation: conversation, composer: composer, thread: nil))
    }

    var body: some View {
        let header = ConversationHeaderText.make(for: conversation, session: session)
        #if os(macOS)
        let subtitle = ConversationHeaderText.subtitle(for: conversation, session: session, now: max(.now, lastCallExpiry))
        #endif
        let content = ConversationTimelineContainer(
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
                        ThreadAttentionStrip(room: conversation.jid)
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
            .navigationTitle(header.title)
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            #if os(macOS)
            .navigationSubtitle(subtitle?.text ?? "")
            .task(id: subtitle?.expiresAt) {
                guard let due = subtitle?.expiresAt else { return }
                try? await Task.sleep(for: .seconds(max(0, due.timeIntervalSinceNow)))
                if !Task.isCancelled { lastCallExpiry = due }
            }
            #endif
            .environment(actions)
            .modifier(MessageActionDialogs(actions: actions))
            .onAppear {
                session.retainTimeline(of: conversation, for: screenID)
            }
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
                session.releaseTimeline(of: conversation, for: screenID)
                session.stopTyping(in: conversation, notify: true)
            }

        if hasSplitConversationToolbar {
            content
        } else {
            content.modifier(ConversationToolbarHost(conversation: conversation))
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
            if session.hasNoVoice(in: conversation) {
                Text("You can't post in this room.")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity)
                    .padding(Theme.Spacing.m)
                    .accessibilityIdentifier("composer.readOnly")
            } else {
                ConversationComposer(
                    model: composer,
                    conversation: conversation,
                    thread: nil,
                    placeholder: placeholder
                )
            }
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
