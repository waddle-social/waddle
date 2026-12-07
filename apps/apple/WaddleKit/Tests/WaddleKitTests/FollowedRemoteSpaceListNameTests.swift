import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

struct FollowedRemoteSpaceListNameTests {
    private func space(node: String, name: String?) -> FollowedRemoteSpace {
        FollowedRemoteSpace(address: RemoteSpaceAddress(service: BareJID(parsing: "pubsub.rawkode.chat")!, node: node), name: name)
    }

    @Test func aSpaceNamedAfterItsNodeTakesTheServersName() {
        #expect(space(node: "general", name: "general").listName(onServer: "rawkode.chat") == "Rawkode")
        #expect(space(node: "general", name: nil).listName(onServer: "waddle.social") == "Waddle")
    }

    @Test func aRealTitleIsKept() {
        #expect(space(node: "general", name: "General").listName(onServer: "rawkode.chat") == "General")
        #expect(space(node: "eng", name: "Engineering").listName(onServer: "waddle.social") == "Engineering")
    }

    @Test func humanizesADomainWithoutItsTopLevelDomain() {
        #expect(FollowedRemoteSpace.humanizedServerName("my-club.example.org") == "My Club Example")
        #expect(FollowedRemoteSpace.humanizedServerName("localhost") == "Localhost")
    }
}
