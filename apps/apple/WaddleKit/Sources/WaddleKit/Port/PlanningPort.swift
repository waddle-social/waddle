/// Reads and updates the planning overview attached to a calendar event.
public protocol PlanningPort: AnyObject, Sendable {
    func planningRoomService() async throws -> BareJID
    func fetchPlanningRoster(in room: BareJID) async throws -> (members: [RoomMember], hasOrganiserTiers: Bool)
    func fetchPlanningItems(in room: BareJID) async throws -> [PlanningItem]
    func publishPlanningItem(_ item: PlanningItem, in room: BareJID) async throws -> PlanningItem
}
