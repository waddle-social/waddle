import SwiftUI
import WaddleKit

extension EnvironmentValues {
    /// The detail column supplies the toolbar so it can outlive the selected screen.
    @Entry var hasSplitConversationToolbar = false
}

/// Keeps the toolbar on the detail stack when its conversation changes.
struct SplitConversationToolbar: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(CallStageModel.self) private var callStage
    @Environment(CallWindowLayout.self) private var layout: CallWindowLayout?
    @CallPlatform private var callPlatform

    func body(content: Content) -> some View {
        let conversation = navigation.selection
        content
            .environment(\.hasSplitConversationToolbar, true)
            .modifier(ConversationToolbarHost(conversation: conversation, isCovered: isCovered(conversation)))
    }

    /// The call stage disables the conversation it covers, including its actions.
    private func isCovered(_ conversation: ConversationID?) -> Bool {
        let state = session.calls.state
        guard let conversation, state.sessionConversation == conversation else { return false }
        let surface = callStage.surface(of: state, open: conversation, platform: callPlatform, in: layout)
        return surface == .expanded || surface == .fullscreen
    }
}

/// Presents pins from the same view that owns the toolbar actions.
struct ConversationToolbarHost: ViewModifier {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @State private var pinsSheet: PinsSheet?
    private var placement = ConversationInspectorPlacement()

    let conversation: ConversationID?
    let isCovered: Bool

    /// Written out: a private stored property makes the synthesised initializer private.
    init(conversation: ConversationID?, isCovered: Bool = false) {
        self.conversation = conversation
        self.isCovered = isCovered
    }

    func body(content: Content) -> some View {
        content
            .toolbar {
                if let conversation {
                    let actions = ConversationToolbarActions(
                        session: session, navigation: navigation, conversation: conversation,
                        usesInspector: placement.usesInspector, showPinsSheet: { pinsSheet = PinsSheet(id: conversation) }
                    )
                    ConversationToolbar(
                        conversation: conversation, isCompact: !actions.usesInspector,
                        canCall: actions.canCall, roomHasCall: actions.roomHasCall, isCovered: isCovered,
                        onCall: actions.startCall, onSearch: actions.search, onPins: actions.pins, onDetails: actions.details
                    )
                }
            }
            .sheet(item: $pinsSheet) { sheet in
                PinnedMessagesSheet(conversation: sheet.id)
                    .carryingCallDock()
                    .environment(session)
                    .environment(navigation)
            }
            .onChange(of: conversation) { _, _ in pinsSheet = nil }
    }

    private struct PinsSheet: Identifiable {
        let id: ConversationID
    }
}

/// Binds actions to the conversation whose controls the toolbar is showing.
@MainActor
struct ConversationToolbarActions {
    let session: SessionCoordinator
    let navigation: NavigationModel
    let conversation: ConversationID
    let usesInspector: Bool
    let showPinsSheet: () -> Void

    var canCall: Bool {
        conversation.isRoom
            ? session.canJoinGroupCall(in: conversation.jid)
            : !session.calls.state.isLive && !session.calls.isLineBusy && session.connection == .online
    }

    var roomHasCall: Bool {
        conversation.isRoom && session.calls.groupPresence.hasCall(in: conversation.jid)
    }

    func startCall(video: Bool) {
        guard !conversation.isRoom else {
            let room = conversation.jid
            Task { await session.joinGroupCall(in: room, video: video) }
            return
        }
        let calls = session.calls
        let peer = conversation.jid
        Task { _ = await calls.startCall(to: peer, media: CallMedia(audio: true, video: video)) }
    }

    func search() {
        navigation.sheet = .search(conversation)
    }

    func details() {
        navigation.showDetails(of: conversation, usesInspector: usesInspector)
    }

    func pins() {
        if usesInspector {
            navigation.inspector = navigation.inspector == .pins ? nil : .pins
        } else {
            showPinsSheet()
        }
    }
}
