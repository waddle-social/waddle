/// The media session's observation of who is currently connected.
public struct CallMediaRoster: Equatable, Sendable {
    public let phase: CallMediaPhase
    let identities: [JID]

    public init(phase: CallMediaPhase, participantIdentities: [String]) {
        self.phase = phase
        identities = participantIdentities.compactMap { JID(parsing: $0) }
    }
}

extension SessionCoordinator {
    /// Before the media connects, use Muji presence. Once available, use
    /// the connected identities and let presence supply labels and badges.
    public func callRoster(
        of stage: GroupCallStage, media: CallMediaRoster?, speaking: Set<BareJID> = []
    ) -> [GroupCallRosterRow] {
        GroupCallRoster.rows(
            presence: calls.groupPresence.participants[stage.room] ?? [],
            live: stage.hasMedia ? media?.identities ?? [] : [],
            speaking: speaking, own: account.jid,
            displayName: { names.displayName(of: $0) }
        )
    }
}
