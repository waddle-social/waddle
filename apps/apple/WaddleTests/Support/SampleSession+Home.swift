import Foundation
@testable import WaddleKit

extension SampleSession {
    func seedHome() async {
        let session = coordinator
        for (jid, name) in [(Self.priya, "Priya Shah"), (Self.mika, "Mika Chen"), (Self.theo, "Theo Martin"), (Self.jo, "Jo Jensen")] {
            session.names.record(name, for: jid)
        }
        session.presence.apply(.init(
            from: Self.general.with(resource: "Ana")!, kind: .available,
            occupant: .init(affiliation: .member, role: .participant, realJID: nil, statusCodes: [110])
        ))
        for (peer, nick) in [(Self.priya, "Priya"), (Self.mika, "Mika")] {
            session.calls.groupPresence.apply(.init(
                from: Self.general.with(resource: nick)!, kind: .available,
                occupant: .init(affiliation: .member, role: .participant, realJID: peer.with(resource: "desktop"), statusCodes: []),
                groupCall: .init(isPreparing: false, media: .init(audio: true, video: true))
            ))
            session.handle(.activityChanged(jid: peer, activity: .init(general: "talking", specific: "on_video_phone")))
        }
        await session.discoverGroupCallService(in: Self.general)

        for (index, dm) in session.directory.directConversations.enumerated() {
            session.directory.touchDirect(
                dm.peer, at: Self.eventsClock.addingTimeInterval(TimeInterval(-300 * (index + 1))), preview: dm.preview
            )
        }
        session.unread.setThread(2, for: .init(room: Self.releaseTrain, threadID: "release-checklist"))
        session.unread.set(2, for: .direct(Self.priya))
        setRoomPreview("Can you check the release notes before we tag?", in: Self.releaseTrain)
        setRoomPreview("First pass of the icon drafts is ready.", in: Self.design)
        seedEvents()

        let ticket = session.roomBots.beginRefresh(in: Self.general)
        session.roomBots.replace(
            [.init(jid: BareJID(parsing: "build@waddle.test")!, name: "Build Bot")], in: Self.general, ticket: ticket
        )
    }

    private func setRoomPreview(_ text: String, in room: BareJID) {
        _ = coordinator.inbox.apply(.init(
            partner: room, kind: .room, lastStanzaID: "home-preview", lastUpdated: Int64(Self.eventsClock.timeIntervalSince1970) - 300, unread: 0, preview: text
        ))
    }
}
