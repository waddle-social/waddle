/// Definitive responses to the affiliation-gated planning read.
public enum PlanningReadError: Error, Equatable, Sendable {
    case accessDenied
    case roomNotFound
}

/// Private room planning over the account's XMPP connection.
public protocol PlanningPort: AnyObject, Sendable {
    func planningRoomService() async throws -> BareJID
    func createPlanningRoom(named name: String) async throws -> BareJID
    func fetchPlanningItems(in room: BareJID) async throws -> [PlanningItem]
    func publishPlanningItem(_ item: PlanningItem, in room: BareJID) async throws -> PlanningItem
    func retractPlanningItem(_ id: String, from room: BareJID) async throws
    func linkPlanningRoom(_ room: BareJID, to event: CommunityEvent) async throws -> CommunityEvent
    func fetchPlanningBookmarks() async throws -> [PlanningBookmark]
    func savePlanningBookmark(
        for room: BareJID, name: String?, mode: NotifyMode, showsMessagesInPush: Bool
    ) async throws -> PlanningBookmark
    func inviteToRoom(_ invitee: BareJID, in room: BareJID, reason: String?) async throws
}
