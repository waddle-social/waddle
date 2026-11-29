import Testing
import WaddleKit

struct RoomCreationDestinationTests {
    @Test func standaloneRoomNameMustProduceAnAddress() {
        let destination = RoomCreationDestination.standalone

        #expect(destination.acceptsName("  Design reviews  "))
        #expect(!destination.acceptsName("!!!"))
    }

    @Test func roomInASpaceUsesTheCommunityRoomNameRules() {
        let destination = RoomCreationDestination.space(Space(id: "hq", serviceJID: nil, name: "Waddle HQ", summary: nil))

        #expect(destination.acceptsName("!!!"))
        #expect(!destination.acceptsName(" \n "))
        #expect(destination.acceptsName(String(repeating: "a", count: 80)))
        #expect(!destination.acceptsName(String(repeating: "a", count: 81)))
    }
}
