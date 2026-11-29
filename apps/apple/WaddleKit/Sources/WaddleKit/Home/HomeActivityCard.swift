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

    var heroActionTitle: String {
        switch action {
        case .join, .answer: "\(actionTitle) \(title) call"
        case .open: "Open \(title) \(conversation.isRoom ? "channel" : "conversation")"
        case .returnToCall, .browseRooms: actionTitle
        }
    }

    var huddleHeadcount: Int {
        guard isLive else { return 0 }
        return conversation.isRoom ? max(1, people.count) : people.count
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
    static func current(in session: SessionCoordinator, media: CallMediaRoster?) -> Self? {
        let state = session.calls.state
        let stage = GroupCallStage(state: state, media: media?.phase ?? .idle)
        let roster = stage.map { session.callRoster(of: $0, media: media) }
        switch state {
        case .active(let call):
            let peer = ConversationID.direct(call.peer.bare)
            return .init(
                peer, sid: call.sid, video: call.media.video, session: session,
                kicker: "You're here", detail: call.media.video ? "Video call" : "Voice call",
                people: [.init(nick: session.directory.title(for: peer), jid: peer.jid)],
                action: .returnToCall(peer, sid: call.sid), actionTitle: "Return",
                endAction: .end(sid: call.sid, title: "End call")
            )
        case .inGroup(let call):
            let room = ConversationID.room(call.room)
            return .init(
                room, sid: call.sid, video: call.media.video, session: session,
                kicker: "You're here", detail: call.media.video ? "Group video call" : "Group call",
                people: roster ?? [],
                action: .returnToCall(room, sid: call.sid), actionTitle: "Return",
                endAction: .end(sid: call.sid, title: "Leave call")
            )
        case .joiningGroup(let call):
            let room = ConversationID.room(call.room)
            return .init(
                room, sid: call.sid, video: call.media.video, session: session,
                kicker: "Connecting", detail: call.media.video ? "Group video call" : "Group call",
                people: roster ?? [], action: .open(room), actionTitle: "Open", endAction: nil
            )
        case .incoming(let call) where !call.isAccepting:
            let peer = ConversationID.direct(call.from.bare)
            return .init(
                peer, sid: call.sid, video: call.media.video, session: session,
                kicker: "Incoming call", detail: call.media.video ? "Video call" : "Voice call",
                people: [], action: .answer(sid: call.sid), actionTitle: "Answer",
                endAction: .decline(sid: call.sid)
            )
        case .idle, .outgoing, .incoming, .ended:
            // Setup progress and cancellation are shown by the call dock.
            return nil
        }
    }

    @MainActor
    private init(
        _ conversation: ConversationID, sid: String, video: Bool, session: SessionCoordinator,
        kicker: String, detail: String, people: [GroupCallRosterRow],
        action: HomeDashboard.Action, actionTitle: String, endAction: EndAction?
    ) {
        id = "local:\(sid)"
        self.conversation = conversation
        title = session.directory.title(for: conversation)
        self.kicker = kicker
        self.detail = detail
        lastActivity = nil
        self.people = people
        self.action = action
        self.actionTitle = actionTitle
        if case .answer = action { isLive = false } else { isLive = true }
        hasVideo = video
        self.endAction = endAction
    }
}
