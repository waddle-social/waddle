import Foundation

public struct HomeActivityCard: Identifiable {
    public let id: String
    public let conversation: ConversationID
    public let title: String
    public let kicker: String
    public let detail: String?
    public let lastActivity: Date?
    public let people: [GroupCallRosterRow]
    public let action: HomeDashboard.Action
    public let actionTitle: String
    public let isLive: Bool
    public let hasVideo: Bool
    public let endAction: EndAction?

    public struct EndAction {
        public let sid: String
        public let title: String
    }

    var heroActionTitle: String {
        switch action {
        case .join, .answer: "\(actionTitle) \(title) call"
        case .open: "Open \(title) \(conversation.isRoom ? "channel" : "conversation")"
        case .returnToCall, .browseRooms: actionTitle
        }
    }

    init(_ room: HomeRoom) {
        id = "room:\(room.id)"
        conversation = room.conversation
        title = room.title
        kicker = room.kicker
        detail = room.preview
        lastActivity = room.lastActivity
        people = []
        action = .open(room.conversation)
        actionTitle = "Enter"
        isLive = false
        hasVideo = false
        endAction = nil
    }

    init(_ call: LiveCall) {
        id = "call:\(call.id)"
        conversation = call.conversation
        title = call.title
        kicker = call.kind == .room ? "Live now" : "Other device"
        detail = call.meta
        lastActivity = nil
        people = call.people
        action = call.action == .join ? .join(call.conversation.jid) : .open(call.conversation)
        actionTitle = call.action.title
        isLive = true
        hasVideo = call.hasVideo ?? false
        endAction = nil
    }

    @MainActor
    static func current(in session: SessionCoordinator) -> Self? {
        let state = session.calls.state
        switch state {
        case .active(let call):
            let peer = ConversationID.direct(call.peer.bare)
            return .init(
                peer, sid: call.sid, video: call.media.video, session: session,
                kicker: "You're here", detail: call.media.video ? "Video call" : "Voice call",
                action: .returnToCall(peer, sid: call.sid), actionTitle: "Return", endTitle: "End call"
            )
        case .inGroup(let call):
            let room = ConversationID.room(call.room)
            return .init(
                room, sid: call.sid, video: call.media.video, session: session,
                kicker: "You're here", detail: call.media.video ? "Group video call" : "Group call",
                action: .returnToCall(room, sid: call.sid), actionTitle: "Return", endTitle: "Leave call"
            )
        case .incoming(let call) where !call.isAccepting:
            let peer = ConversationID.direct(call.from.bare)
            return .init(
                peer, sid: call.sid, video: call.media.video, session: session,
                kicker: "Incoming call", detail: call.media.video ? "Video call" : "Voice call",
                action: .answer(sid: call.sid), actionTitle: "Answer", endTitle: "Decline"
            )
        case .idle, .outgoing, .incoming, .joiningGroup, .ended:
            // Setup progress and cancellation are shown by the call dock.
            return nil
        }
    }

    @MainActor
    private init(
        _ conversation: ConversationID, sid: String, video: Bool, session: SessionCoordinator,
        kicker: String, detail: String, action: HomeDashboard.Action, actionTitle: String, endTitle: String
    ) {
        id = "local:\(sid)"
        self.conversation = conversation
        title = session.directory.title(for: conversation)
        self.kicker = kicker
        self.detail = detail
        lastActivity = nil
        if conversation.isRoom {
            people = GroupCallRoster.presenceRows(
                session.calls.listedGroupCallParticipants(in: conversation.jid), own: session.account.jid,
                displayName: { session.names.displayName(of: $0) }
            )
        } else if case .returnToCall = action {
            people = [.init(nick: title, jid: conversation.jid)]
        } else {
            people = []
        }
        self.action = action
        self.actionTitle = actionTitle
        if case .answer = action { isLive = false } else { isLive = true }
        hasVideo = video
        endAction = EndAction(sid: sid, title: endTitle)
    }
}
