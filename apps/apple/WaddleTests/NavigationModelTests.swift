import WaddleKit
import XCTest
@testable import Waddle

@MainActor
final class NavigationModelTests: XCTestCase {
    private let lobby = ConversationID.room(BareJID(parsing: "lobby@muc.waddle.test")!)
    private let design = ConversationID.room(BareJID(parsing: "design@muc.waddle.test")!)

    func testUnloadedDirectDiscussionOpensTheConversationThenUsesItsLoadedThread() throws {
        let sample = SampleSession()
        let peer = SampleSession.jo
        let discussion = Discussion(partner: peer, threadID: "call", title: "Call", author: "Jo",
                                    lastActivity: nil, unread: 1, replyCount: 1,
                                    call: .init(kind: .direct, hasVideo: false, ended: true))
        let navigation = sample.navigation
        navigation.show(.inbox)
        navigation.openDiscussion(discussion, style: .phone, session: sample.coordinator)
        XCTAssertEqual(navigation.inboxPath, [.conversation(.direct(peer))])
        navigation.openDiscussion(discussion, style: .sidebar, session: sample.coordinator)
        XCTAssertEqual(navigation.selection, .direct(peer))
        XCTAssertNil(navigation.inspector)

        var reply = directMessage("Reply", from: try XCTUnwrap(peer.with(resource: "phone")),
                                  to: try XCTUnwrap(SampleSession.ana.jid.with(resource: "mac")), id: "message")
        reply.thread = discussion.threadID
        sample.coordinator.timelines.ingest(reply)
        navigation.show(.inbox)
        navigation.openDiscussion(discussion, style: .phone, session: sample.coordinator)
        XCTAssertEqual(navigation.inboxPath, [.thread(.direct(peer), rootID: "call")])
    }

    func testRoomDiscussionOpensItsOwnArchiveEvenWithoutLoadedMessages() {
        let sample = SampleSession()
        let discussion = Discussion(partner: SampleSession.general, threadID: "root", title: "Question",
                                    author: "Jo", lastActivity: nil, unread: 1, replyCount: 1, call: nil)
        sample.navigation.openDiscussion(discussion, style: .phone, session: sample.coordinator)
        XCTAssertEqual(sample.navigation.inboxPath, [.thread(.room(SampleSession.general), rootID: "root")])
    }

    func testRoomLinkUsesTheExactAddressAndOpensOnlyKnownRooms() throws {
        let navigation = NavigationModel()
        let address = try XCTUnwrap(BareJID(parsing: "café+build@[::1]"))
        let channel = Channel(roomJID: address, name: "Build")
        let links = MessageRoomLinks(
            blocks: [.paragraph([RichSegment(text: "#Build", styles: [.roomLink(address)])])],
            channels: [channel]
        )
        let url = try XCTUnwrap(links.url(for: address))
        guard case let .room(room) = links.destination(for: url) else {
            return XCTFail("The rendered link should open its room")
        }

        navigation.open(lobby)
        MessageRoomLinks.open(room, using: navigation, channels: [channel.with(hasLeft: true)])
        XCTAssertEqual(navigation.selection, lobby)
        MessageRoomLinks.open(room, using: navigation, channels: [channel])
        XCTAssertEqual(navigation.selection, .room(address))
        XCTAssertEqual(navigation.tab, .home)
        XCTAssertEqual(navigation.homePath, [.conversation(.room(address))])
    }

    func testARoomLeftOnAnotherDeviceIsMovedOffWhileOthersStay() {
        let navigation = NavigationModel()
        navigation.open(design)
        navigation.openThread("root", in: design, usesInspector: false)

        navigation.closeRooms([lobby.jid])
        XCTAssertEqual(navigation.selection, design)
        XCTAssertEqual(navigation.homePath.count, 2)

        navigation.closeRooms([design.jid])
        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.homePath, [])
    }

    func testThreadOpenedWithItsRoomSurvivesTheSelectionChange() {
        let navigation = NavigationModel()
        navigation.show(.inbox)

        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: true)

        XCTAssertEqual(navigation.selection, lobby)
        XCTAssertEqual(navigation.inspector, .thread(rootID: "root-1"))
    }

    /// People is pushed on the phone's Home stack, so an iPad that shrinks
    /// to compact width while showing People still shows People.
    func testShowingPeopleLeavesTheConversationAndPushesItOnHome() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        navigation.show(.people)

        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.splitSection, .people)
        XCTAssertEqual(navigation.tab, .home)
        XCTAssertEqual(navigation.homePath, [.people])
    }

    /// The phone opens People by pushing it on Home. An iPad that widens
    /// then must show People, not the conversation it showed before.
    func testPushingPeopleOnHomeShowsItInTheSplitViewToo() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        navigation.homePath = [.people]

        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.splitSection, .people)
    }

    func testGoingBackFromPeopleOnThePhoneLeavesItInTheSplitViewToo() {
        let navigation = NavigationModel()
        navigation.homePath = [.people]

        navigation.homePath = []

        XCTAssertEqual(navigation.splitSection, .home)
    }

    /// Opening a room replaces People on the Home stack; the stack and
    /// its path never disagree.
    func testOpeningARoomFromPeopleReplacesItOnTheHomeStack() {
        let navigation = NavigationModel()
        navigation.show(.people)

        navigation.open(lobby)

        XCTAssertEqual(navigation.homePath, [.conversation(lobby)])
    }

    func testBrowseRoomsOpensOnBothShellsAndBackReturnsToIt() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        navigation.show(.browseRooms)
        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.homePath, [.browseRooms])

        navigation.open(design, returningTo: .browseRooms)
        XCTAssertEqual(navigation.selection, design)
        XCTAssertEqual(navigation.homePath, [.browseRooms, .conversation(design)])

        navigation.homePath.removeLast()
        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.splitSection, .browseRooms)
    }

    // MARK: - Sub-threads

    func testASubThreadReplacesItsParentInTheInspectorAndBack() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: true)

        navigation.openThread("reply-1", in: lobby, usesInspector: true, from: "root-1")
        XCTAssertEqual(navigation.inspector, .thread(rootID: "reply-1"))

        navigation.openEnclosingThread("root-1", along: ["root-1", "reply-1"], in: lobby, usesInspector: true)
        XCTAssertEqual(navigation.inspector, .thread(rootID: "root-1"))
        navigation.dismissInspectorLevel()
        XCTAssertNil(navigation.inspector)
    }

    func testDirectThreadEntryReplacesTheInspectorHistory() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: true)
        navigation.openThread("reply-1", in: lobby, usesInspector: true, from: "root-1")
        navigation.openThread("reply-1", in: lobby, usesInspector: true)

        navigation.dismissInspectorLevel()

        XCTAssertNil(navigation.inspector)
    }

    func testDismissalPopsEachVisitedInspectorThread() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: true)
        navigation.openThread("reply-1", in: lobby, usesInspector: true, from: "root-1")
        navigation.openThread("reply-2", in: lobby, usesInspector: true, from: "reply-1")

        navigation.dismissInspectorLevel()
        XCTAssertEqual(navigation.inspector, .thread(rootID: "reply-1"))
        navigation.dismissInspectorLevel()
        XCTAssertEqual(navigation.inspector, .thread(rootID: "root-1"))
        navigation.dismissInspectorLevel()
        XCTAssertNil(navigation.inspector)
    }

    func testGoingUpToAnUnvisitedInspectorThreadDiscardsItsSubThreads() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("reply-1", in: lobby, usesInspector: true)
        navigation.openThread("reply-2", in: lobby, usesInspector: true, from: "reply-1")

        navigation.openEnclosingThread("root-1", along: ["root-1", "reply-1", "reply-2"], in: lobby, usesInspector: true)
        XCTAssertEqual(navigation.inspector, .thread(rootID: "root-1"))

        navigation.dismissInspectorLevel()
        XCTAssertNil(navigation.inspector)
    }

    func testDismissalPopsRoomDetailsDestinationsBeforeClosingDetails() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        for destination: RoomDetailsDestination in [.members, .pinnedMessages] {
            navigation.showDetails(of: lobby, usesInspector: true)
            navigation.inspectorDetailsPath.append(destination)

            navigation.dismissInspectorLevel()
            XCTAssertEqual(navigation.inspector, .details)
            XCTAssertTrue(navigation.inspectorDetailsPath.isEmpty)

            navigation.dismissInspectorLevel()
            XCTAssertNil(navigation.inspector)
        }
    }

    func testDetailsDestinationsResetOnSelectionAndPanelChanges() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.showDetails(of: lobby, usesInspector: true)
        navigation.inspectorDetailsPath.append(.members)

        navigation.selection = design
        XCTAssertEqual(navigation.inspector, .details)
        XCTAssertTrue(navigation.inspectorDetailsPath.isEmpty)

        navigation.inspectorDetailsPath.append(.pinnedMessages)
        navigation.inspector = .pins
        XCTAssertTrue(navigation.inspectorDetailsPath.isEmpty)
    }

    func testBackFromASubThreadOnThePhonePopsToItsParent() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: false)
        navigation.openThread("reply-1", in: lobby, usesInspector: false)
        XCTAssertEqual(navigation.homePath, [.conversation(lobby), .thread(lobby, rootID: "root-1"), .thread(lobby, rootID: "reply-1")])

        navigation.openEnclosingThread("root-1", along: ["root-1", "reply-1"], in: lobby, usesInspector: false)

        XCTAssertEqual(navigation.homePath, [.conversation(lobby), .thread(lobby, rootID: "root-1")])
    }

    /// The breadcrumb can go back more than one level.
    func testTheBreadcrumbPopsBackToAThreadFurtherDown() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: false)
        navigation.openThread("reply-1", in: lobby, usesInspector: false)
        navigation.openThread("reply-2", in: lobby, usesInspector: false)

        navigation.openEnclosingThread("root-1", along: ["root-1", "reply-1", "reply-2"], in: lobby, usesInspector: false)

        XCTAssertEqual(navigation.homePath, [.conversation(lobby), .thread(lobby, rootID: "root-1")])
    }

    /// Back never goes from a thread to one of its sub-threads: going up
    /// to a grandparent that is not on the stack drops the sub-threads
    /// above it.
    func testGoingUpToAThreadOffTheStackDropsItsSubThreads() {
        let navigation = NavigationModel()
        navigation.tab = .inbox
        navigation.inboxPath = [.thread(lobby, rootID: "reply-1"), .thread(lobby, rootID: "reply-2")]

        navigation.openEnclosingThread("root-1", along: ["root-1", "reply-1", "reply-2"], in: lobby, usesInspector: false)

        XCTAssertEqual(navigation.inboxPath, [.thread(lobby, rootID: "root-1")])
    }

    func testTheThreadBelowASubThreadIsKnown() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: false)
        navigation.openThread("reply-1", in: lobby, usesInspector: false)

        XCTAssertEqual(navigation.threadBelow("reply-1", in: lobby), "root-1")
        XCTAssertNil(navigation.threadBelow("root-1", in: lobby))

        navigation.tab = .inbox
        navigation.inboxPath = [.thread(lobby, rootID: "reply-1")]
        XCTAssertNil(navigation.threadBelow("reply-1", in: lobby))
    }

    /// Opened straight from the Inbox, a sub-thread has no parent below it.
    func testBackFromASubThreadOpenedFromTheInboxShowsItsParentInItsPlace() {
        let navigation = NavigationModel()
        navigation.tab = .inbox
        navigation.inboxPath = [.thread(lobby, rootID: "reply-1")]

        navigation.openEnclosingThread("root-1", along: ["root-1", "reply-1"], in: lobby, usesInspector: false)

        XCTAssertEqual(navigation.inboxPath, [.thread(lobby, rootID: "root-1")])
    }

    func testSelectingAnotherConversationClosesTheThread() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: true)

        navigation.selection = design

        XCTAssertNil(navigation.inspector)
    }

    func testSelectingAnotherConversationKeepsDetailsAndPins() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.inspector = .pins

        navigation.selection = design

        XCTAssertEqual(navigation.inspector, .pins)
    }

    func testFocusingAMessageInTheSameConversationKeepsTheThread() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.openThread("root-1", in: lobby, usesInspector: true)

        navigation.focus("message-1", in: lobby)

        XCTAssertEqual(navigation.inspector, .thread(rootID: "root-1"))
    }

    func testShowingHomeReturnsThePhoneStackToItsRoot() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        navigation.show(.home)

        XCTAssertEqual(navigation.tab, .home)
        XCTAssertEqual(navigation.homePath, [])
    }

    /// The phone has no Feed tab: Feed is pushed on Home, as People is.
    func testShowingTheFeedLeavesTheConversationAndPushesItOnHome() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.inspector = .details

        navigation.show(.feed)

        XCTAssertNil(navigation.selection)
        XCTAssertNil(navigation.inspector)
        XCTAssertEqual(navigation.splitSection, .feed)
        XCTAssertEqual(navigation.tab, .home)
        XCTAssertEqual(navigation.homePath, [.feed])
    }

    /// The calendar opens from its own row on the phone's Home.
    func testShowingTheCalendarLeavesTheConversationAndPushesItOnHome() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.inspector = .details

        navigation.show(.events)

        XCTAssertNil(navigation.selection)
        XCTAssertNil(navigation.inspector)
        XCTAssertEqual(navigation.splitSection, .events)
        XCTAssertEqual(navigation.tab, .home)
        XCTAssertEqual(navigation.homePath, [.calendar])
    }

    func testPushingTheCalendarOrFeedOnHomeShowsItInTheSplitViewToo() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        navigation.homePath = [.calendar]
        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.splitSection, .events)

        navigation.homePath = [.feed]
        XCTAssertEqual(navigation.splitSection, .feed)
    }

    /// The split view keeps Feed on the phone's Home stack while a DM is
    /// open; leaving a room elsewhere must not swap the DM for the Feed.
    func testLeavingARoomKeepsTheOpenDirectMessageOverTheFeed() {
        let navigation = NavigationModel()
        let theo = ConversationID.direct(BareJID(parsing: "theo@waddle.test")!)
        navigation.show(.feed)
        navigation.open(theo)

        navigation.closeRooms([lobby.jid])

        XCTAssertEqual(navigation.selection, theo)
    }

    /// A notification opened a DM on the phone, then Feed was popped from
    /// Home: closing the DM later must not bring the Feed back.
    func testFeedLeftOnThePhoneWhileADirectMessageIsOpenStaysLeft() {
        let navigation = NavigationModel()
        let theo = ConversationID.direct(BareJID(parsing: "theo@waddle.test")!)
        navigation.homePath = [.feed]
        navigation.open(theo)

        navigation.homePath = []
        navigation.close(theo)

        XCTAssertEqual(navigation.splitSection, .home)
    }

    func testGoingBackFromTheFeedOnThePhoneLeavesItInTheSplitViewToo() {
        let navigation = NavigationModel()
        navigation.homePath = [.feed]

        navigation.homePath = []

        XCTAssertEqual(navigation.splitSection, .home)
    }

    func testShowingInboxReturnsThePhoneStackToItsRoot() {
        let navigation = NavigationModel()
        navigation.inboxPath = [.conversation(lobby)]

        navigation.show(.inbox)

        XCTAssertEqual(navigation.tab, .inbox)
        XCTAssertEqual(navigation.inboxPath, [])
    }

    func testClosingTheSelectedConversationSelectsNothingAndClosesTheInspector() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.inspector = .details

        navigation.close(lobby)

        XCTAssertNil(navigation.selection)
        XCTAssertNil(navigation.inspector)
    }

    func testClosingAnotherConversationKeepsTheSelection() {
        let navigation = NavigationModel()
        navigation.open(lobby)
        navigation.inspector = .details

        navigation.close(design)

        XCTAssertEqual(navigation.selection, lobby)
        XCTAssertEqual(navigation.inspector, .details)
    }

    func testClosingAConversationPopsEveryPhoneStackBelowIt() {
        let navigation = NavigationModel()
        navigation.homePath = [.conversation(design), .conversation(lobby), .details(lobby)]
        navigation.inboxPath = [.thread(lobby, rootID: "root-1")]
        navigation.directPath = [.conversation(.direct(BareJID(parsing: "mika@waddle.test")!))]

        navigation.close(lobby)

        XCTAssertEqual(navigation.homePath, [.conversation(design)])
        XCTAssertEqual(navigation.inboxPath, [])
        XCTAssertEqual(navigation.directPath.count, 1)
    }

    func testClosingAConversationDismissesItsSearch() {
        let navigation = NavigationModel()
        navigation.sheet = .search(lobby)

        navigation.close(lobby)

        XCTAssertNil(navigation.sheet)
    }

    /// The contact list is asked for at the end of connecting, so an
    /// account that is online with no lookup started yet is loading.
    func testPeopleSaysLoadingNotOfflineOnceConnected() {
        XCTAssertEqual(PeopleLoadNotice(load: .idle, isOnline: true), .loading)
        XCTAssertEqual(PeopleLoadNotice(load: .idle, isOnline: false), .offline)
        XCTAssertEqual(PeopleLoadNotice(load: .loading, isOnline: true), .loading)
        XCTAssertEqual(PeopleLoadNotice(load: .failed, isOnline: true), .failed)
    }

    /// The phone opens the admin console from You, so an iPad that shrinks
    /// to compact width while showing it still shows it.
    func testShowingAdminLeavesTheConversationAndPushesItOnYou() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        navigation.show(.admin)

        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.splitSection, .admin)
        XCTAssertEqual(navigation.tab, .you)
        XCTAssertEqual(navigation.youPath, [.admin])
    }

    func testPushingAdminOnYouShowsItInTheSplitViewToo() {
        let navigation = NavigationModel()
        navigation.open(lobby)

        navigation.youPath = [.admin]

        XCTAssertNil(navigation.selection)
        XCTAssertEqual(navigation.splitSection, .admin)
    }

    func testGoingBackFromAdminOnThePhoneLeavesItInTheSplitViewToo() {
        let navigation = NavigationModel()
        navigation.youPath = [.admin]

        navigation.youPath = []

        XCTAssertEqual(navigation.splitSection, .home)
    }

    /// People stays pushed on Home while Admin is open on You.
    func testGoingBackFromAdminReturnsToPeopleWhenHomeShowsIt() {
        let navigation = NavigationModel()
        navigation.homePath = [.people]
        navigation.youPath = [.admin]

        navigation.youPath = []

        XCTAssertEqual(navigation.splitSection, .people)
    }

    /// The calendar stays pushed on Home while Admin is open on You.
    func testGoingBackFromAdminReturnsToTheCalendarWhenHomeShowsIt() {
        let navigation = NavigationModel()
        navigation.homePath = [.calendar]
        navigation.youPath = [.admin]

        navigation.youPath = []

        XCTAssertEqual(navigation.splitSection, .events)
    }

    /// A link waits for whatever may hold something typed.
    func testAMeetingLinkWaitsForSheetsButNotForACall() {
        let meeting = SheetRoute.meeting(MeetingLink(eventID: "critique"))
        XCTAssertFalse(AppState.meetingLinkWaits(behind: nil, and: []))
        XCTAssertTrue(AppState.meetingLinkWaits(behind: .newChannel, and: [.sheet]))
        XCTAssertTrue(AppState.meetingLinkWaits(behind: nil, and: [.sheet]))
        XCTAssertFalse(AppState.meetingLinkWaits(behind: meeting, and: [.sheet]))
        // The call minimises for the meeting, but not under a sheet of its own.
        XCTAssertFalse(AppState.meetingLinkWaits(behind: nil, and: [.call]))
        XCTAssertTrue(AppState.meetingLinkWaits(behind: nil, and: [.call, .sheet]))
    }
}
