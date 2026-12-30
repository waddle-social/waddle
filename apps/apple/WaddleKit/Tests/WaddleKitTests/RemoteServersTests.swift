import Foundation
import Testing

@testable import WaddleKit
@testable import WaddleKitTestSupport

@MainActor
struct RemoteServersTests {
    private let general = RemoteSpaceAddress(service: bare("spaces.waddle.social"), node: "general")
    private let chat = bare("chat@muc.waddle.social")
    private let dev = bare("dev@muc.waddle.social")
    private let offsite = bare("offsite@muc.other.chat")

    // MARK: - Addresses

    @Test func aServersServiceHostsBelongToIt() {
        #expect(RemoteServerName.domain(forHost: "muc.waddle.social") == "waddle.social")
        #expect(RemoteServerName.domain(forHost: "Spaces.Waddle.Social") == "waddle.social")
        #expect(RemoteServerName.domain(forHost: "chat.example.org") == "chat.example.org")
        #expect(RemoteServerName.domain(forHost: "muc.org") == "muc.org")
    }

    @Test func readsWhatWasTypedAsAServerAddress() {
        #expect(RemoteServerName.parse("  Waddle.Social ", home: "rawkode.chat") == .domain("waddle.social"))
        #expect(RemoteServerName.parse("https://waddle.social/", home: "rawkode.chat") == .domain("waddle.social"))
        #expect(RemoteServerName.parse("@waddle.social", home: "rawkode.chat") == .domain("waddle.social"))
        #expect(RemoteServerName.parse("", home: "rawkode.chat") == .empty)
        #expect(RemoteServerName.parse("nodots", home: "rawkode.chat") == .invalid)
        #expect(RemoteServerName.parse("a b.chat", home: "rawkode.chat") == .invalid)
        #expect(RemoteServerName.parse("ana@waddle.social", home: "rawkode.chat") == .invalid)
        #expect(RemoteServerName.parse("muc.rawkode.chat", home: "rawkode.chat") == .home("muc.rawkode.chat"))
    }

    // MARK: - Failures

    @Test func tellsAnOutageFromADenialAndAMissingAddress() {
        #expect(RemoteFailure(RemoteServerRefusal(condition: "remote-server-timeout")).kind == .outage)
        #expect(RemoteFailure(RemoteServerRefusal(condition: "forbidden")).kind == .denial)
        #expect(RemoteFailure(RemoteServerRefusal(condition: "item-not-found")).kind == .notAvailable)
        #expect(RemoteFailure(RemoteServerRefusal(condition: "service-unavailable")).kind == .unavailable)
        #expect(RemoteFailure(PortError.notConnected).kind == .offline)
        #expect(RemoteFailure(PortError.timeout).kind == .outage)
        #expect(RemoteFailure(PortError.invalidRequest).kind == .invalid)
        #expect(RemoteFailure(RemoteServerRefusal(condition: "remote-server-timeout")).canRetry)
        #expect(!RemoteFailure(RemoteServerRefusal(condition: "forbidden")).canRetry)
    }

    // MARK: - Persistence

    @Test func followedSpacesSurviveARestart() throws {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: directory) }
        let storage = FileFollowedSpaceStorage(url: directory.appendingPathComponent("spaces.json"))
        #expect(storage.load().isEmpty)

        let followed = FollowedRemoteSpace(
            address: general, name: "General", subscriptionID: "sub-1",
            rooms: [FollowedRemoteRoom(jid: chat, name: "chat"), FollowedRemoteRoom(jid: dev, name: nil)], joinNew: false)
        storage.save([followed])
        #expect(storage.load() == [followed])

        storage.save([])
        #expect(storage.load().isEmpty)
        #expect(!FileManager.default.fileExists(atPath: storage.url.path))
    }

    // MARK: - Live changes

    @Test func aFollowedSpacesRoomChangesUpdateTheListAndReadTheDirectory() async {
        let (session, port) = online()
        session.remoteServers.replace(with: [FollowedRemoteSpace(address: general, name: "General")])

        session.handle(.remoteSpace(.roomAdded(space: general, room: chat, name: "chat", joined: true)))
        session.handle(.remoteSpace(.roomAdded(space: general, room: dev, name: "dev", joined: true)))
        #expect(session.remoteServers.followed.first?.rooms.map(\.jid) == [chat, dev])
        await eventually { port.topologyRequests >= 1 && session.remoteRefreshTask == nil }
        #expect(port.topologyRequests >= 1)

        session.handle(.remoteSpace(.roomRenamed(space: general, room: dev, name: "development")))
        #expect(session.remoteServers.followed.first?.rooms.last?.name == "development")
        session.handle(.remoteSpace(.roomRemoved(space: general, room: chat)))
        #expect(session.remoteServers.followed.first?.rooms.map(\.jid) == [dev])
        #expect(session.remoteServers.space(listing: dev)?.address == general)
        #expect(session.remoteServers.space(listing: chat) == nil)
    }

    @Test func aChangeForASpaceNotFollowedIsIgnored() {
        let (session, _) = online()
        session.handle(.remoteSpace(.roomAdded(space: general, room: chat, name: nil, joined: false)))
        #expect(session.remoteServers.followed.isEmpty)
    }

    @Test func theFollowedSpacesAreReadAgainAfterAChange() async throws {
        let (session, port) = online()
        port.remoteServers.followed = [FollowedRemoteSpace(address: general, name: "General", rooms: [])]
        port.remoteServers.addOutcome = RemoteAddOutcome(followed: [general], joined: [chat], failed: [], otherServer: [])

        let outcome = try await session.addRemoteSpace(general, name: "General")

        #expect(outcome.joined == [chat])
        #expect(port.remoteServers.writes == [.addSpace(general)])
        #expect(session.remoteServers.followed.map(\.address) == [general])
        #expect(port.topologyRequests == 1)
    }

    @Test func aRoomJoinedOnItsOwnGroupsUnderTheSpaceItsServerListsItIn() async throws {
        let (session, port) = online()
        port.remoteServers.listings["waddle.social"] = .success(listing())
        session.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: chat, name: "chat")]))

        await session.loadListedSpaces()

        #expect(session.remoteServers.followed.isEmpty)
        let group = try #require(SidebarRoomGroups(session: session).servers.first?.groups.first)
        #expect(group.title == "General")
        #expect(group.rooms.map(\.channel.name) == ["chat"])
    }

    @Test func aFollowedSpacesImagesReachItsGroup() async throws {
        let (session, port) = online()
        let avatar = try #require(URL(string: "https://remote.test/a.png"))
        let banner = try #require(URL(string: "https://remote.test/b.png"))
        port.remoteServers.followed = [
            FollowedRemoteSpace(address: general, name: "General", rooms: [FollowedRemoteRoom(jid: chat, name: "chat")])
        ]
        port.remoteServers.spaceImages[general.key] = RemoteSpaceImages(avatarURL: avatar, bannerURL: banner)
        session.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: chat, name: "chat")]))

        await session.refreshFollowedSpaces()

        let group = try #require(SidebarRoomGroups(session: session).servers.first?.groups.first)
        #expect(group.avatarURL == avatar)
        #expect(group.bannerURL == banner)
    }

    // MARK: - Grouping

    @Test func roomsOnOtherServersGroupByServerThenSpace() throws {
        let (session, _) = online()
        session.remoteServers.replace(with: [
            FollowedRemoteSpace(address: general, name: "General", rooms: [FollowedRemoteRoom(jid: chat, name: "chat")])
        ])
        session.directory.apply(Topology(
            spaces: [Space(id: "standalone", serviceJID: bare("muc.waddle.test"), name: "Rooms", summary: nil)],
            channels: [
                Channel(roomJID: bare("lounge@muc.waddle.test"), name: "lounge", spaceID: "standalone"),
                Channel(roomJID: chat, name: "chat"),
                Channel(roomJID: dev, name: "dev"),
                Channel(roomJID: offsite, name: "offsite"),
                Channel(roomJID: bare("private@muc.waddle.social"), name: "private", isGroupDM: true),
            ]))

        let grouped = SidebarRoomGroups(session: session)
        #expect(grouped.groups.map(\.title) == ["Standalone rooms"])
        #expect(grouped.groups.first?.rooms.map(\.channel.name) == ["lounge"])
        #expect(grouped.servers.map(\.domain) == ["other.chat", "waddle.social"])

        let waddle = try #require(grouped.servers.last)
        #expect(waddle.groups.map(\.title) == ["General", "Channels"])
        #expect(waddle.groups.map { $0.rooms.map(\.channel.name) } == [["chat"], ["dev"]])
        #expect(waddle.groups.map(\.id) == [.remoteSpace(server: "waddle.social", key: general.key), .remoteRooms(server: "waddle.social")])
        #expect(waddle.groups.map(\.hasTitle) == [true, false])
        #expect(waddle.roomCount == 2)
        #expect(grouped.servers.first?.groups.map(\.title) == ["Channels"])
    }

    @Test func aRoomAtHomeIsNeverFiledUnderAServer() {
        let (session, _) = online()
        session.directory.apply(Topology(
            spaces: [Space(id: "standalone", serviceJID: bare("rooms.waddle.test"), name: "Rooms", summary: nil)],
            channels: [Channel(roomJID: bare("a@muc.waddle.test"), name: "a"), Channel(roomJID: bare("b@rooms.waddle.test"), name: "b")]))
        #expect(SidebarRoomGroups(session: session).servers.isEmpty)
    }

    @Test func nothingIsRemoteBeforeTheDirectoryIsRead() {
        let (session, _) = online()
        #expect(SidebarRoomGroups(session: session).servers.isEmpty)
    }

    @Test func revealsTheGroupOfARemoteRoom() {
        let (session, _) = online()
        let followed = [FollowedRemoteSpace(address: general, name: "General", rooms: [FollowedRemoteRoom(jid: chat, name: "chat")])]
        session.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: chat, name: "chat"), Channel(roomJID: dev, name: "dev")]))
        let home = me.jid
        #expect(
            SidebarRoomGroups.groupID(for: .room(chat), in: session.directory, home: home, followed: followed)
                == .remoteSpace(server: "waddle.social", key: general.key))
        #expect(
            SidebarRoomGroups.groupID(for: .room(dev), in: session.directory, home: home, followed: followed)
                == .remoteRooms(server: "waddle.social"))
    }

    // MARK: - The browser

    @Test func browsingAServerShowsItsSpacesAndRooms() async {
        let (session, port) = online()
        let listing = self.listing()
        port.remoteServers.listings["waddle.social"] = .success(listing)
        let browser = RemoteServerBrowser(session: session)
        browser.domain = " Waddle.Social "

        await browser.browse()

        #expect(port.remoteServers.browsed == ["waddle.social"])
        #expect(browser.lookup == .ready(listing))
    }

    @Test func saysWhyALookupFailedAndRetriesIt() async {
        let (session, port) = online()
        port.remoteServers.listings["waddle.social"] = .failure(RemoteServerRefusal(condition: "remote-server-timeout"))
        let browser = RemoteServerBrowser(session: session)
        browser.domain = "waddle.social"
        await browser.browse()
        #expect(browser.lookup == .failed(domain: "waddle.social", RemoteFailure(kind: .outage)))

        port.remoteServers.listings["waddle.social"] = .success(listing())
        await browser.retry()
        #expect(browser.lookup == .ready(listing()))
    }

    @Test func doesNotAskForTheHomeServerOrANonsense() async {
        let (session, port) = online()
        let browser = RemoteServerBrowser(session: session)
        browser.domain = "waddle.test"
        await browser.browse()
        #expect(browser.lookup == .home("waddle.test"))
        browser.domain = "not a server"
        await browser.browse()
        #expect(browser.lookup == .invalid)
        browser.domain = ""
        await browser.browse()
        #expect(browser.lookup == .idle)
        #expect(port.remoteServers.browsed.isEmpty)
    }

    @Test func addingEverythingReportsWhatWasJoined() async {
        let (session, port) = online()
        port.remoteServers.addOutcome = RemoteAddOutcome(followed: [general], joined: [chat, dev], failed: [offsite], otherServer: [])
        let browser = RemoteServerBrowser(session: session)

        await browser.addEverything(on: "waddle.social")

        #expect(port.remoteServers.writes == [.addEverything("waddle.social")])
        #expect(
            browser.progress
                == .done("Added. 2 rooms joined, 1 could not be joined. Each room's own server decides who may join."))
    }

    @Test func aChannelJoinedButNotSavedSaysItIsKeptHereOnly() async {
        let (session, port) = online()
        port.remoteServers.bookmarksNotSaved = true
        let browser = RemoteServerBrowser(session: session)

        await browser.addChannel(RemoteRoomListing(jid: chat, name: "chat", joinable: true))

        #expect(port.remoteServers.writes == [.addChannel(chat, name: "chat")])
        #expect(
            browser.progress
                == .done("Added chat here, but your server can't keep it private for your other devices, so they won't list it."))
    }

    @Test func aSavedChannelIsAddedWithoutANote() async {
        let (session, _) = online()
        let browser = RemoteServerBrowser(session: session)

        await browser.addChannel(RemoteRoomListing(jid: chat, name: "chat", joinable: true))

        #expect(browser.progress == .done("Added chat."))
    }

    @Test func roomsJoinedButNotSavedAreCountedAsJoinedAndNamedInTheSummary() {
        let outcome = RemoteAddOutcome(
            followed: [general], joined: [chat], joinedUnsaved: [dev], failed: [], otherServer: [])

        #expect(
            outcome.summary
                == "Added. 2 rooms joined, 1 not saved for your other devices, because your server can't keep them private. Each room's own server decides who may join.")
    }

    @Test func aRefusedAddShowsItsFailureAndAddsNothing() async {
        let (session, port) = online()
        port.remoteServers.writeFailure = RemoteServerRefusal(condition: "forbidden")
        let browser = RemoteServerBrowser(session: session)

        await browser.addChannel(RemoteRoomListing(jid: chat, name: "chat", joinable: true))

        #expect(browser.progress == .failed(RemoteFailure(kind: .denial)))
    }

    @Test func tracksWhatIsAddedAndLetsItBeRemoved() async {
        let (session, port) = online()
        session.remoteServers.replace(with: [
            FollowedRemoteSpace(address: general, name: "General", rooms: [FollowedRemoteRoom(jid: chat, name: "chat")])
        ])
        session.directory.apply(Topology(spaces: [], channels: [Channel(roomJID: chat, name: "chat"), Channel(roomJID: dev, name: "dev")]))
        let browser = RemoteServerBrowser(session: session)

        #expect(browser.isAdded(chat))
        #expect(browser.isAdded(dev))
        #expect(!browser.isAdded(offsite))
        #expect(browser.isAdded(general))
        let server = browser.addedServers.first
        #expect(browser.addedServers.map(\.domain) == ["waddle.social"])
        #expect(server?.spaces.map(\.address) == [general])
        #expect(server?.channels.map(\.roomJID) == [dev])
        #expect(server?.roomCount == 2)

        await browser.removeServer("waddle.social")
        #expect(port.remoteServers.writes == [.removeServer("waddle.social")])
        #expect(browser.progress == .done("Removed. 0 rooms left."))
        await browser.removeChannel(dev)
        await browser.removeSpace(general)
        #expect(port.remoteServers.writes.suffix(2) == [.removeChannel(dev), .removeSpace(general)])
    }

    // MARK: - Server names

    @Test func aServersOwnNameIsReadOnceAndKept() async {
        let (session, port) = online()
        port.remoteServers.serverNames["rawkode.chat"] = "Rawkode Chat"

        #expect(session.serverName(for: "rawkode.chat") == nil)
        await session.loadServerName(for: "rawkode.chat")
        await session.loadServerName(for: "rawkode.chat")

        #expect(session.serverName(for: "rawkode.chat") == "Rawkode Chat")
        #expect(port.remoteServers.nameLookups == ["rawkode.chat"])
    }

    @Test func aServerThatNamesNoneKeepsItsDomainAndIsAskedAgain() async {
        let (session, port) = online()

        await session.loadServerName(for: "plain.example")
        await session.loadServerName(for: "plain.example")

        #expect(session.serverName(for: "plain.example") == nil)
        #expect(port.remoteServers.nameLookups == ["plain.example", "plain.example"])
    }

    // MARK: - Fixtures

    private func listing() -> RemoteServerListing {
        RemoteServerListing(
            domain: "waddle.social",
            spaces: [
                RemoteSpaceListing(
                    address: general, title: "General", summary: "Everything",
                    rooms: [
                        RemoteRoomListing(jid: chat, name: "chat", joinable: true),
                        RemoteRoomListing(jid: offsite, name: nil, joinable: false),
                    ])
            ],
            looseRooms: [RemoteRoomListing(jid: dev, name: "dev", joinable: true)])
    }

    private func online() -> (SessionCoordinator, FakePort) {
        let port = FakePort()
        let session = SessionCoordinator(account: me, port: port)
        session.status.connection = .online
        session.isSendReady = true
        return (session, port)
    }
}
