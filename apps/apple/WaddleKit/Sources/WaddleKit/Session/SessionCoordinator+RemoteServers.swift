import Foundation

extension SessionCoordinator {
    /// Reads the Spaces the account follows. A failure keeps what is held.
    func refreshFollowedSpaces() async {
        guard let spaces = try? await port.followedSpaces(), !isStopped, !Task.isCancelled else { return }
        remoteServers.replace(with: spaces)
        await loadSpaceImages(of: spaces)
    }

    /// Reads the avatar and banner of each followed Space not read yet. A
    /// Space that publishes none, or does not answer, keeps its generated tile.
    private func loadSpaceImages(of spaces: [FollowedRemoteSpace]) async {
        for space in spaces where remoteServers.images[space.address.key] == nil {
            guard let images = await port.spaceImages(for: space.address), !isStopped, !Task.isCancelled else { continue }
            remoteServers.setImages(images, for: space.address)
        }
    }

    /// Reads which Spaces each other server lists its rooms under, once per
    /// server, so a room joined on its own still shows under its real Space.
    /// A server that cannot be read leaves its rooms ungrouped.
    func loadListedSpaces() async {
        let placement = RemotePlacement(home: account.jid, directory: directory)
        let domains = Set(directory.channels.compactMap { placement.server(of: $0) })
        for domain in domains.sorted() where remoteServers.listed[domain] == nil && !listedSpacesAsked.contains(domain) {
            listedSpacesAsked.insert(domain)
            guard let listing = try? await port.browseServer(domain: domain), !isStopped, !Task.isCancelled else {
                continue
            }
            let spaces = listing.spaces.compactMap { space -> FollowedRemoteSpace? in
                guard let rooms = space.rooms else { return nil }
                let hosted = rooms.filter(\.joinable).map { FollowedRemoteRoom(jid: $0.jid, name: $0.name) }
                return hosted.isEmpty ? nil : FollowedRemoteSpace(address: space.address, name: space.title, rooms: hosted)
            }
            remoteServers.setListed(spaces, for: domain)
        }
    }

    /// The domain of the server hosting `room` when it is not the account's
    /// own; nil for a room at home, a group chat, or a room not joined.
    public func remoteServer(of room: BareJID) -> String? {
        guard let channel = directory.channels.first(where: { $0.roomJID == room }) else { return nil }
        return RemotePlacement(home: account.jid, directory: directory).server(of: channel)
    }

    /// The name `domain` gives itself, once read; nil until then or when it names none.
    public func serverName(for domain: String) -> String? {
        remoteServers.names[domain]
    }

    /// Reads the name `domain` gives itself (disco#info) unless held already.
    /// A server that names none, or does not answer, keeps showing its domain.
    public func loadServerName(for domain: String) async {
        guard remoteServers.names[domain] == nil else { return }
        guard let name = await port.serverName(domain: domain), !isStopped, !Task.isCancelled else { return }
        remoteServers.setName(name, for: domain)
    }

    /// Looks another server up by its domain.
    public func browseRemoteServer(domain: String) async throws -> RemoteServerListing {
        try await port.browseServer(domain: domain)
    }

    /// Joins one room on another server and bookmarks it. The room is
    /// joined even when the bookmark cannot be saved; the outcome says so.
    @discardableResult
    public func addRemoteChannel(_ room: BareJID, name: String?) async throws -> RemoteAddOutcome {
        try await changingRemoteServers { try await port.addChannel(room, name: name) }
    }

    /// Follows a Space on another server and joins the rooms its server hosts.
    public func addRemoteSpace(_ space: RemoteSpaceAddress, name: String?) async throws -> RemoteAddOutcome {
        try await changingRemoteServers { try await port.addSpace(space, name: name) }
    }

    /// Follows every public Space of a server and joins its rooms.
    public func addEverythingOnRemoteServer(_ domain: String) async throws -> RemoteAddOutcome {
        try await changingRemoteServers { try await port.addEverything(domain: domain) }
    }

    public func removeRemoteChannel(_ room: BareJID) async throws {
        try await changingRemoteServers { try await port.removeChannel(room) }
    }

    public func removeRemoteSpace(_ space: RemoteSpaceAddress) async throws -> RemoteRemovalOutcome {
        try await changingRemoteServers { try await port.removeSpace(space) }
    }

    public func removeRemoteServer(_ domain: String) async throws -> RemoteRemovalOutcome {
        try await changingRemoteServers { try await port.removeServer(domain: domain) }
    }

    /// Runs a change, then reads the followed Spaces and the directory again,
    /// so rooms appear and disappear in the sidebar at once. A change that
    /// failed may still have done part of its work.
    private func changingRemoteServers<Value>(_ change: () async throws -> Value) async throws -> Value {
        do {
            let value = try await change()
            await remoteServersChanged()
            return value
        } catch {
            await remoteServersChanged()
            throw error
        }
    }

    func remoteServersChanged() async {
        await refreshFollowedSpaces()
        await refreshDirectory(joiningOnlyNewRooms: true)
    }

    /// A followed Space changed its rooms: read the directory again. Changes
    /// that arrive while it runs share one more look.
    func refreshDirectoryAfterRemoteChange() {
        guard remoteRefreshTask == nil else {
            remoteRefreshAgain = true
            return
        }
        remoteRefreshTask = Task { [weak self] in
            repeat {
                guard let self else { return }
                self.remoteRefreshAgain = false
                await self.refreshDirectory(joiningOnlyNewRooms: true)
            } while self?.remoteRefreshAgain == true && !Task.isCancelled
            self?.remoteRefreshTask = nil
        }
    }
}
