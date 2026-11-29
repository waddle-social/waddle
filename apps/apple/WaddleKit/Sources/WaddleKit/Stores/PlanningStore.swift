import Foundation
import Observation

/// In-memory planning state, scoped to one signed-in account.
@MainActor
@Observable
public final class PlanningStore {
    public private(set) var workspaces: [BareJID: PlanningWorkspace] = [:]
    public private(set) var bookmarks: [PlanningBookmark] = []
    public private(set) var invitations: [PlanningInvitation] = []

    @ObservationIgnored private var operations: [BareJID: RoomOperation] = [:]
    @ObservationIgnored private var pendingCreations: [Creation: PendingRoom] = [:]
    @ObservationIgnored private var creating: [Creation: UUID] = [:]
    @ObservationIgnored private var revoked: Set<BareJID> = []
    @ObservationIgnored private var accessGenerations: [BareJID: Int] = [:]
    @ObservationIgnored private(set) var verifiedRooms: Set<BareJID> = []
    @ObservationIgnored var existingRoomJoins: [BareJID: ExistingRoomJoin] = [:]
    private(set) var suspendedChats: Set<BareJID> = []
    @ObservationIgnored private var bookmarkRefresh = 0
    @ObservationIgnored private var invitationChecks: [BareJID: InvitationCheck] = [:]

    enum ExistingRoomJoin: Equatable {
        case awaitingPresence
        case cancellingCreation
    }

    private enum InvitationCheck: Equatable {
        case pending
        case checking(epoch: Int, ticket: UUID)
    }

    private struct RoomOperation {
        let ticket = UUID()
        let isRefresh: Bool
    }

    enum Creation: Hashable {
        case standalone(String)
        case calendarEvent(String)
    }

    struct PendingRoom {
        let room: BareJID
        var overviewPublished = false
    }

    func begin(_ room: BareJID) throws -> UUID {
        guard operations[room]?.isRefresh != false else { throw PortError.failed }
        let operation = RoomOperation(isRefresh: false)
        operations[room] = operation
        return operation.ticket
    }

    func beginRefresh(_ room: BareJID) -> UUID? {
        guard operations[room] == nil else { return nil }
        let operation = RoomOperation(isRefresh: true)
        operations[room] = operation
        return operation.ticket
    }

    func isCurrent(_ ticket: UUID, in room: BareJID) -> Bool { operations[room]?.ticket == ticket }

    func end(_ ticket: UUID, in room: BareJID) {
        if isCurrent(ticket, in: room) { operations[room] = nil }
    }

    func beginCreation(_ kind: Creation) throws -> UUID {
        guard creating[kind] == nil else { throw PortError.failed }
        let ticket = UUID()
        creating[kind] = ticket
        return ticket
    }

    func isCurrentCreation(_ ticket: UUID, _ kind: Creation) -> Bool { creating[kind] == ticket }

    func endCreation(_ ticket: UUID, _ kind: Creation) {
        if isCurrentCreation(ticket, kind) { creating[kind] = nil }
    }

    func pendingRoom(for kind: Creation) -> PendingRoom? { pendingCreations[kind] }
    func remember(_ pending: PendingRoom, for kind: Creation) { pendingCreations[kind] = pending }
    func complete(_ kind: Creation) { pendingCreations[kind] = nil }

    func showLoading(in room: BareJID) {
        if workspaces[room]?.phase != .ready { workspaces[room] = PlanningWorkspace(phase: .loading) }
    }

    func load(_ workspace: PlanningWorkspace, in room: BareJID) {
        restoreAccess(to: room)
        suspendedChats.remove(room)
        workspaces[room] = workspace
    }

    func fail(_ room: BareJID) {
        workspaces[room] = PlanningWorkspace(phase: .failed)
    }

    func recordVerification(of room: BareJID) { verifiedRooms.insert(room) }
    func hasVerified(_ room: BareJID) -> Bool { verifiedRooms.contains(room) }
    func isRevoked(_ room: BareJID) -> Bool { revoked.contains(room) }
    func accessGeneration(of room: BareJID) -> Int { accessGenerations[room, default: 0] }

    /// A gated overview read establishes access. Joining and reopening chat are separate.
    func restoreAccess(to room: BareJID) {
        recordVerification(of: room)
        if revoked.remove(room) != nil {
            accessGenerations[room, default: 0] += 1
            if existingRoomJoins[room] == .cancellingCreation { existingRoomJoins[room] = nil }
        }
    }

    func forgetDestroyed(_ room: BareJID) {
        if verifiedRooms.remove(room) != nil { accessGenerations[room, default: 0] += 1 }
        existingRoomJoins[room] = nil
        suspendedChats.remove(room)
        revoked.remove(room)
    }

    func clearOccupancy(in room: BareJID, suspendChat: Bool) {
        if workspaces[room] != nil { fail(room) }
        if suspendChat {
            suspendedChats.insert(room)
            if let index = bookmarks.firstIndex(where: { $0.room == room }) {
                bookmarks[index] = bookmarks[index].withoutPrivateTitle()
            }
        }
        operations[room] = nil
    }

    func revoke(_ room: BareJID) {
        pendingCreations = pendingCreations.filter { $0.value.room != room }
        accessGenerations[room, default: 0] += 1
        revoked.insert(room)
        bookmarks.removeAll { $0.room == room }
        dismissInvitation(to: room)
    }

    func setAffiliation(_ affiliation: RoomAffiliation, in room: BareJID) {
        workspaces[room]?.affiliation = affiliation
    }

    func store(_ item: PlanningItem, in room: BareJID) {
        workspaces[room]?.items.removeAll { $0.id == item.id }
        workspaces[room]?.items.append(item)
    }

    func storeMembers(_ members: [RoomMember], in room: BareJID) {
        workspaces[room]?.members = members.filter { $0.affiliation.allowsPlanningAccess }.sorted { $0.jid < $1.jid }
    }

    func storeMember(_ jid: BareJID, affiliation: RoomAffiliation, in room: BareJID) {
        guard var workspace = workspaces[room] else { return }
        let old = workspace.members.first { $0.jid == jid }
        workspace.members.removeAll { $0.jid == jid }
        if affiliation.allowsPlanningAccess {
            workspace.members.append(RoomMember(jid: jid, nick: old?.nick, affiliation: affiliation))
            workspace.members.sort { $0.jid < $1.jid }
        }
        workspaces[room] = workspace
    }

    func beginBookmarkRefresh() -> Int {
        bookmarkRefresh += 1
        return bookmarkRefresh
    }

    func isCurrentBookmarkRefresh(_ ticket: Int) -> Bool { bookmarkRefresh == ticket }

    func loadBookmarks(_ list: [PlanningBookmark], at ticket: Int) {
        guard bookmarkRefresh == ticket else { return }
        bookmarks = list.filter { $0.room.isPlanningRoom && !revoked.contains($0.room) }
        let modes = Dictionary(bookmarks.compactMap { bookmark in
            bookmark.mode.map { (bookmark.room, $0) }
        }, uniquingKeysWith: { first, _ in first })
        for room in workspaces.keys {
            workspaces[room]?.notifyMode = modes[room] ?? PlanningWorkspace.defaultNotifyMode
        }
    }

    func storeBookmark(_ bookmark: PlanningBookmark) {
        bookmarkRefresh += 1
        bookmarks.removeAll { $0.room == bookmark.room }
        bookmarks.append(bookmark)
        workspaces[bookmark.room]?.notifyMode = bookmark.mode ?? PlanningWorkspace.defaultNotifyMode
    }

    func record(_ invitation: PlanningInvitation) {
        invitations.removeAll { $0.room == invitation.room }
        invitations.append(invitation)
    }

    func dismissInvitation(to room: BareJID) {
        invitationChecks[room] = nil
        invitations.removeAll { $0.room == room }
    }

    func stageInvitation(to room: BareJID, eligible: Bool) {
        invitationChecks[room] = eligible ? .pending : nil
    }

    func beginInvitationCheck(in room: BareJID, epoch: Int) -> UUID? {
        guard let check = invitationChecks[room] else { return nil }
        if case .checking(let currentEpoch, _) = check, currentEpoch == epoch { return nil }
        let ticket = UUID()
        invitationChecks[room] = .checking(epoch: epoch, ticket: ticket)
        return ticket
    }

    func isCurrentInvitationCheck(_ ticket: UUID, epoch: Int, in room: BareJID) -> Bool {
        invitationChecks[room] == .checking(epoch: epoch, ticket: ticket)
    }

    func endInvitationCheck(_ ticket: UUID, epoch: Int, in room: BareJID, retry: Bool) {
        guard isCurrentInvitationCheck(ticket, epoch: epoch, in: room) else { return }
        invitationChecks[room] = retry ? .pending : nil
    }

    func disconnect() {
        existingRoomJoins.removeAll()
        workspaces = workspaces.mapValues { _ in PlanningWorkspace(phase: .failed) }
        bookmarks = bookmarks.map { $0.withoutPrivateTitle() }
        operations.removeAll()
        creating.removeAll()
        bookmarkRefresh += 1
    }

    func reset() {
        disconnect()
        workspaces.removeAll()
        bookmarks.removeAll()
        invitations.removeAll()
        invitationChecks.removeAll()
        pendingCreations.removeAll()
        revoked.removeAll()
        accessGenerations.removeAll()
        verifiedRooms.removeAll()
        suspendedChats.removeAll()
    }
}
