import Foundation
import WaddleKit

extension FFIInbound {
    /// The room service the server lists; nil when none was found, which
    /// the core's `muc` does not tell: that is a conventional name then.
    static func roomService(_ services: WaddleAccountServices) -> BareJID? {
        bareJID(services.discoveredMuc).flatMap { $0.localpart == nil ? $0 : nil }
    }

    /// False for `item-not-found`, the one error that says there is
    /// nothing (to see); any other says nothing about it.
    static func isFound(_ lookup: () async throws -> Void) async throws -> Bool {
        do {
            try await lookup()
            return true
        } catch WaddleError.Stanza(condition: "item-not-found", text: _) {
            return false
        } catch {
            throw FFIOutbound.portError(error)
        }
    }

    static func roomSettings(_ config: WaddleRoomConfig) -> RoomSettings {
        RoomSettings(
            name: config.name, summary: config.description, pinPermission: config.pinPermission.map(pinPermission),
            waitingRoom: config.waitingRoom.map(waitingRoomLevel))
    }

    static func waitingRoomLevel(_ level: WaddleWaitingRoomLevel) -> WaitingRoomLevel {
        switch level {
        case .off: return .off
        case .outsiders: return .outsiders
        case .everyone: return .everyone
        }
    }

    static func pinPermission(_ permission: WaddlePinPermission) -> PinPermission {
        switch permission {
        case .adminsOnly: return .adminsOnly
        case .anyone: return .anyone
        }
    }

    static func topology(_ topology: WaddleTopology) -> Topology {
        Topology(
            spaces: topology.spaces.map(space), channels: topology.channels.compactMap(channel),
            ownBookmarksLoaded: topology.bookmarksLoaded)
    }

    static func space(_ space: WaddleSpace) -> Space {
        Space(
            id: space.id, serviceJID: bareJID(space.serviceJid), name: space.name, summary: space.description,
            avatarURL: space.avatarUrl.flatMap(URL.init(string:)),
            bannerURL: space.bannerUrl.flatMap(URL.init(string:)))
    }

    /// `name` is already resolved by the core (bookmark name, else the
    /// catalog name, else the localpart).
    static func channel(_ channel: WaddleChannel) -> Channel? {
        guard let room = bareJID(channel.roomJid) else { return nil }
        return Channel(
            roomJID: room,
            name: channel.name,
            summary: channel.description,
            kind: Channel.Kind(wire: channel.channelType),
            position: Int(channel.position),
            spaceID: channel.spaceId.isEmpty ? nil : channel.spaceId,
            autojoin: channel.autojoin,
            isGroupDM: channel.isGroupDm,
            membersOnly: channel.membersOnly,
            // A group chat is left for good, with its own request.
            hasLeft: channel.hasLeft && !channel.isGroupDm,
            pinPermission: channel.pinPermission.map(pinPermission)
        )
    }

    static func roomMember(_ entry: WaddleRoomMemberEntry) -> RoomMember? {
        guard let member = bareJID(entry.jid) else { return nil }
        return RoomMember(jid: member, nick: entry.nick, affiliation: roomAffiliation(entry.affiliation))
    }

    static func roomBot(_ entry: WaddleRoomBot) -> RoomBot? {
        guard let bot = bareJID(entry.jid) else { return nil }
        return RoomBot(jid: bot, name: entry.name)
    }

    /// One row per JID across the per-affiliation lists, keeping the
    /// highest affiliation (`RoomAffiliation` orders owner first) and
    /// first-seen order.
    static func mergedMembers(_ members: [RoomMember]) -> [RoomMember] {
        var order: [BareJID] = []
        var best: [BareJID: RoomMember] = [:]
        for member in members {
            guard let existing = best[member.jid] else {
                order.append(member.jid)
                best[member.jid] = member
                continue
            }
            let winner = member.affiliation < existing.affiliation ? member : existing
            let loser = winner == member ? existing : member
            best[member.jid] = RoomMember(jid: winner.jid, nick: winner.nick ?? loser.nick, affiliation: winner.affiliation)
        }
        return order.compactMap { best[$0] }
    }

    static func userSearchResult(_ entry: WaddleUserSearchEntry) -> UserSearchResult? {
        guard let user = bareJID(entry.jid) else { return nil }
        return UserSearchResult(jid: user, username: entry.username, displayName: entry.displayName)
    }

    /// XEP-0430 row. `last_updated` is epoch seconds on the wire.
    static func inboxEntry(_ entry: WaddleInboxEntry) -> InboxEntry? {
        guard let partner = bareJID(entry.partner) else { return nil }
        return InboxEntry(
            partner: partner,
            kind: InboxEntry.Kind(wire: entry.kind),
            lastStanzaID: entry.lastStanzaId,
            lastUpdated: entry.lastUpdated,
            unread: Int(entry.unread),
            preview: entry.preview,
            thread: entry.threadId.map {
                InboxEntry.Thread(id: $0, title: entry.threadTitle, replyCount: Int(entry.replyCount ?? 0))
            }
        )
    }

    static func uploadSlot(_ slot: WaddleUploadSlot) -> UploadSlot? {
        // XEP-0363 slots are HTTP(S); anything else is not fetched or opened.
        guard let put = webURL(slot.putUrl), let get = webURL(slot.getUrl) else { return nil }
        let headers = slot.putHeaders.map { UploadHeader(name: $0.name, value: $0.value) }
        return UploadSlot(putURL: put, getURL: get, headers: headers)
    }

    /// A `request_avatar` answer. The core returns in-band bytes only;
    /// an id without bytes means the id was the known one. Dimensions are
    /// unknown on fetch.
    static func avatarFetch(_ result: WaddleAvatarResult?, knownID: String?) -> AvatarFetch {
        guard let result else { return .absent }
        guard let avatar = result.avatar else {
            return result.id == knownID ? .unchanged : .failed
        }
        guard !avatar.data.isEmpty else { return .absent }
        let image = AvatarImage(data: avatar.data, mediaType: avatar.mimeType, width: 0, height: 0)
        return .published(id: result.id, image: image)
    }

    static func sharedStatus(_ profile: WaddlePepProfile) -> SharedStatus {
        SharedStatus(
            mood: profile.mood.map { UserMood(value: $0.kind, text: $0.text) },
            activity: profile.activity.map(activity),
            tune: profile.tune.map {
                UserTune(title: $0.title ?? "", artist: $0.artist ?? "", album: $0.source ?? "", link: $0.uri ?? "")
            }
        )
    }

    static func activity(_ activity: WaddleActivity) -> UserActivity {
        UserActivity(general: activity.general, specific: activity.specific, text: activity.text)
    }

    static func profileDetails(_ vcard: WaddleVCard4) -> ProfileDetails {
        ProfileDetails(
            fullName: vcard.fullName ?? "", nickname: vcard.nickname ?? "", pronouns: vcard.pronouns ?? "",
            bio: vcard.note ?? "", link: vcard.url ?? "", photoURI: vcard.photoUri
        )
    }

    static func presenceMode(_ preference: WaddleStatusPreference) -> PresenceMode {
        switch preference {
        case .automatic: .automatic
        case .manual(.available): .manual(.available)
        case .manual(.chat): .manual(.chat)
        case .manual(.away): .manual(.away)
        case .manual(.dnd): .manual(.doNotDisturb)
        }
    }
}
