import Foundation
import WaddleKit

/// Records every port call and answers with scripted values.
@MainActor
final class FakePort: XmppPort {
    nonisolated let events: AsyncStream<XmppEvent>
    private let continuation: AsyncStream<XmppEvent>.Continuation

    var externalServices: [ExternalService] = []
    var accountCallMixerJID = "account-mixer.test"
    var externalServicesTargets: [String] = []
    var externalServicesError: (any Error)?
    var externalServicesFetchCount: Int { externalServicesTargets.count }
    var holdExternalServicesFetch = false
    var heldExternalServicesFetches: [CheckedContinuation<Void, Never>] = []

    var blockListFetchCount = 0
    var blockListResult: Result<[JID], PortError> = .success([])
    let blockListFetches = HeldCalls()
    var blockRequests: [[JID]] = []
    var unblockRequests: [[JID]] = []
    var unblockAllCount = 0
    var blockResult: Result<Void, PortError> = .success(())
    var unblockResult: Result<Void, PortError> = .success(())
    var unblockAllResult: Result<Void, PortError> = .success(())
    let blockingWrites = HeldCalls()

    var callLifecycleReports: [CallLifecycleReport] = []
    var callLifecycleReportResult: CallLifecycleReportResult = .accepted
    var holdCallLifecycleReports = false
    var heldCallLifecycleReports: [CheckedContinuation<Void, Never>] = []

    /// Contacts that receive the account's presence; the standard test peer is one.
    var presenceSubscribers: Set<BareJID> = Set([BareJID(parsing: "bob@waddle.test")].compactMap { $0 })
    var callSends: [CallSend] = []
    var completedCallSends: [CallSend] = []
    var callResults: [String: Bool] = [:]
    /// The call sends a stream that is still being opened has taken, with
    /// who waits for the server's answer; nil while no stream is opening.
    var openingCallSends: [(send: CallSend, answer: CheckedContinuation<Bool, Never>?)]?
    var callTerminateOutcome: CallTerminateOutcome = .ok
    var heldCallVerbs: Set<String> = []
    var heldCallSends: [CheckedContinuation<Void, Never>] = []
    /// What each room's server names as its call mixer; a room not listed
    /// uses `defaultGroupCallMixer`. `.some(nil)` is a server without one.
    var groupCallMixers: [BareJID: BareJID?] = [:]
    var defaultGroupCallMixer: BareJID? = BareJID(localpart: nil, domain: "calls.waddle.test")
    var groupCallMixerLookups: [BareJID] = []
    let groupCallMixerRequests = HeldCalls()
    var groupCallMixerLookupFails = false
    /// The mixer each group session IQ was addressed to, in order.
    var groupMixersAddressed: [BareJID] = []
    var groupJoinRefusal: GroupCallRefusal?
    /// Every question about a knock, in order: `knock`, `read`, `withdraw`.
    var knockRequests: [String] = []
    /// Answers to `knock` and `read`, used up in order; the last one stays.
    var knockAnswers: [Result<KnockStatus, KnockRefusal>] = [.failure(.unanswered)]
    /// Runs once a question is recorded, before its answer.
    var onKnockRequest: (@MainActor (String) -> Void)?

    /// Device tokens offered for registration, in order.
    var pushRegistrationRequests: [String] = []
    var pushRegistrationResult: PushRegistration?
    var enabledPush: [PushRegistration] = []
    /// Every retirement asked for, confirmed or not.
    var disabledPush: [PushRegistration] = []
    var disablesPush = true

    struct NotifySettingsWrite: Equatable {
        let conversation: ConversationID
        let mode: NotifyMode
        let showsMessagesInPush: Bool
    }
    struct MembershipWrite: Equatable {
        let room: BareJID
        let membership: RoomMembership
        let name: String?
    }
    /// Membership records the server accepted.
    var membershipWrites: [MembershipWrite] = []
    var membershipWriteResult: Result<Void, PortError> = .success(())
    /// Rooms a leave presence was sent to.
    var leavePresences: [BareJID] = []
    var notifySettingsWrites: [NotifySettingsWrite] = []
    var notifySettingsWriteResult: Result<Void, PortError> = .success(())
    /// Results for the next writes, in order, before `notifySettingsWriteResult`.
    var notifySettingsWriteResults: [Result<Void, PortError>] = []
    var notifySettings = NotifySettings()
    var failsNotifySettingsFetch = false

    struct PresenceSend: Equatable {
        let availability: Availability
        let status: String?
        let idleSince: Date?
    }
    var presenceSends: [PresenceSend] = []
    var storedPresenceMode: Result<PresenceMode, PortError> = .success(.automatic)
    /// Every mode offered for storing, taken by the server or not.
    var publishedPresenceModes: [PresenceMode] = []
    var presenceModePublishResult: Result<Void, PortError> = .success(())
    var holdsPresenceModePublishes = false
    private var heldPresenceModeContinuations: [CheckedContinuation<Void, Never>] = []
    var heldPresenceModePublishes: Int { heldPresenceModeContinuations.count }

    var sent: [OutboundMessage] = []
    var linkPreviewResult: Result<LinkPreviewLookup, PortError> = .success(.unsupported)
    var linkPreviewRequests: [LinkPreviewRequest] = []
    let linkPreviewLookups = HeldCalls()
    var sendOutcome: (OutboundMessage) -> SendOutcome = { .sent(stanzaID: $0.clientID) }
    var reactions: [(target: String, emojis: [String])] = []
    var corrections: [(target: String, body: String, options: OutboundOptions)] = []
    var retractions: [String] = []
    var displayed: [(id: String, conversation: ConversationID)] = []
    var publishedCursors: [DisplayedCursor] = []
    var chatStates: [(ChatState, ConversationID)] = []
    var joined: [BareJID] = []
    var roomBots: [BareJID: [RoomBot]] = [:]
    /// What `listMembers(of:)` answers, per room.
    var roomMembers: [BareJID: [RoomMember]] = [:]
    var roomBotRequests: [BareJID] = []
    var failsRoomBots = false
    var userSearchResults: [String: [UserSearchResult]] = [:]
    /// What the core answers for a display-name lookup.
    var displayNames: [BareJID: String] = [:]
    var userSearchRequests: [String] = []
    var failsUserSearch = false
    var inboxReads: [BareJID] = []
    /// Every `<mark-read/>` with its thread, in order.
    var inboxReadRequests: [(partner: BareJID, threadID: String?)] = []
    var failingInboxReads = 0
    let inboxReadResponses = HeldCalls()
    var discussionRequests: [(query: DiscussionQuery, after: String?)] = []
    var discussionPages: [Result<DiscussionPage, PortError>] = []
    let discussionFetches = HeldCalls()
    var failsInboxFetch = false
    let inboxFetches = HeldCalls()
    var roomSettingsUpdates: [(room: BareJID, patch: RoomSettingsPatch)] = []
    var roomSettingsUpdateResult: Result<Void, PortError> = .success(())
    var roomDestructions: [(room: BareJID, reason: String?)] = []
    var roomDestructionResult: Result<Void, PortError> = .success(())
    var groupDMRenames: [(room: BareJID, name: String?)] = []
    var groupDMRenameResult: Result<Void, PortError> = .success(())
    var groupDMInvitations: [(room: BareJID, invitee: BareJID, history: GroupDMHistoryAccess)] = []
    var groupDMInvitationResult: Result<Void, PortError> = .success(())
    var groupDMLeaves: [BareJID] = []
    var groupDMLeaveResult: Result<Void, PortError> = .success(())
    var roomPinPermissionRequests: [BareJID] = []
    var roomPinPermissionResult: Result<PinPermission?, PortError> = .success(nil)
    private(set) var roomPinPermissionReadsAnswered = 0
    var roomVisibilityRequests: [BareJID] = []
    /// The rooms the server shows this account, or why it cannot say.
    var visibleRooms: Result<Set<BareJID>, PortError> = .success([])
    var roomServiceResult: Result<BareJID, PortError> = .success(BareJID(localpart: nil, domain: "muc.waddle.test")!)
    var roomSettingsRequests: [BareJID] = []
    var roomSettingsResult: Result<RoomSettings, PortError> = .success(RoomSettings(name: nil, summary: nil, pinPermission: nil))
    var holdsTopology = false
    private(set) var heldTopology: [CheckedContinuation<Void, Never>] = []
    var heldDirectoryVerbs: Set<String> = []
    let community = FakeCommunity()
    let stickers = FakeStickers()
    let calendar = FakeEvents()
    let planning = FakePlanning()
    let admin = FakeAdmin()
    let remoteServers = FakeRemoteServers()
    /// When set, discovery fails with it.
    var topologyFailure: PortError?
    private(set) var heldDirectoryRequests: [CheckedContinuation<Void, Never>] = []
    var topologyRequests = 0
    var topology: Topology = .empty
    var inbox: [InboxEntry] = []
    var cursors: [DisplayedCursor] = []
    var historyPages: [ArchivePage] = []
    var historyRequests: [(ConversationID, String?)] = []
    var failingHistoryRequests = 0
    var connectCount = 0
    var probeConnectionResult = true
    var probeConnectionCount = 0
    var avatarLookups: [BareJID] = []
    var avatarLookup: (BareJID, String?) -> AvatarFetch = { _, _ in .absent }
    var contacts: Result<[Contact], PortError> = .success([])
    var sharedStatus: Result<SharedStatus, PortError> = .success(SharedStatus())
    var sharedStatusLookups: [BareJID] = []
    /// What a strict lookup of the account's own activity answers.
    var ownActivity: Result<UserActivity?, PortError> = .success(nil)
    var ownActivityLookupCount = 0
    let ownActivityFetches = HeldCalls()
    let activityWrites = HeldCalls()
    /// Every activity and tune offered for publishing; nil is a retraction.
    var publishedActivities: [UserActivity?] = []
    var publishedTunes: [UserTune?] = []
    var sharedStatusPublishResult: Result<Void, PortError> = .success(())
    /// A held lookup answers with what was set when it began.
    let sharedStatusFetches = HeldCalls()
    let ownProfileDetailsFetches = HeldCalls()
    /// What a strict lookup of the account's own details answers.
    var ownProfileDetails: Result<ProfileDetails?, PortError> = .success(nil)
    /// Other people's details.
    var profileDetails: [BareJID: ProfileDetails] = [:]
    var publishedProfileDetails: [ProfileDetails] = []
    var profileDetailsPublishResult: Result<Void, PortError> = .success(())

    init() {
        var captured: AsyncStream<XmppEvent>.Continuation!
        events = AsyncStream { captured = $0 }
        continuation = captured
    }

    func emit(_ event: XmppEvent) {
        switch event {
        case .connected: settleOpeningStream(isUp: true)
        case .disconnected: settleOpeningStream(isUp: false)
        default: break
        }
        continuation.yield(event)
    }

    var connectDelay: UInt64 = 0
    var disconnectCount = 0
    var emitsDisconnectEvent = true
    var holdsConnects = false
    private(set) var heldConnects: [CheckedContinuation<Void, Never>] = []

    func releaseConnects() {
        let held = heldConnects
        heldConnects = []
        held.forEach { $0.resume() }
    }

    func connect() async {
        connectCount += 1
        if holdsConnects {
            await withCheckedContinuation { heldConnects.append($0) }
        }
        if connectDelay > 0 {
            try? await Task.sleep(nanoseconds: connectDelay)
        }
    }

    func disconnect() async {
        disconnectCount += 1
        if emitsDisconnectEvent { emit(.disconnected) }
    }
    func probeConnection() async -> Bool {
        probeConnectionCount += 1
        return probeConnectionResult
    }
    func sendPresence(_ availability: Availability, status: String?, idleSince: Date?) async {
        presenceSends.append(PresenceSend(availability: availability, status: status, idleSince: idleSince))
    }

    func send(_ message: OutboundMessage) async -> SendOutcome {
        sent.append(message)
        return sendOutcome(message)
    }

    func sendCorrection(of targetID: String, body: String, in conversation: ConversationID, options: OutboundOptions) async -> SendOutcome {
        corrections.append((targetID, body, options))
        return .sent(stanzaID: "correction")
    }

    func sendReaction(to targetID: String, emojis: [String], in conversation: ConversationID) async -> Bool {
        reactions.append((targetID, emojis))
        return true
    }

    func sendRetraction(of targetID: String, in conversation: ConversationID) async -> Bool {
        retractions.append(targetID)
        return true
    }

    func sendModeration(of targetID: String, in room: BareJID, reason: String?) async -> Bool { true }

    func sendChatState(_ state: ChatState, in conversation: ConversationID) async -> Bool {
        chatStates.append((state, conversation))
        return true
    }

    struct PinWrite: Equatable {
        let pinned: Bool
        let targetID: String
        let conversation: ConversationID
    }

    var pinWrites: [PinWrite] = []
    var pinsByConversation: [BareJID: [PinEntry]] = [:]

    func setPinned(_ pinned: Bool, targetID: String, in conversation: ConversationID) async -> Bool {
        pinWrites.append(PinWrite(pinned: pinned, targetID: targetID, conversation: conversation))
        return true
    }
    func fetchPins(in room: BareJID) async throws -> [PinEntry] { pinsByConversation[room] ?? [] }

    /// While set, history fetches suspend until `releaseHistory()`.
    var holdsHistory = false
    private(set) var heldHistory: [CheckedContinuation<Void, Never>] = []

    func releaseHistory() {
        let held = heldHistory
        heldHistory = []
        held.forEach { $0.resume() }
    }

    func fetchHistory(of conversation: ConversationID, before cursor: String?, max: Int) async throws -> ArchivePage {
        historyRequests.append((conversation, cursor))
        if holdsHistory {
            await withCheckedContinuation { heldHistory.append($0) }
        }
        if failingHistoryRequests > 0 {
            failingHistoryRequests -= 1
            throw PortError.failed
        }
        guard !historyPages.isEmpty else { return ArchivePage(messages: [], first: nil, isComplete: true) }
        return historyPages.removeFirst()
    }

    /// Thread pages by thread id; a missing entry is an empty, complete page.
    var threadPages: [String: ArchivePage] = [:]
    var failingThreads: Set<String> = []
    var threadRequests: [(room: BareJID, threadID: String, cursor: String?, max: Int)] = []
    var threadHistoryResponse: ((ThreadKey, String?) async throws -> ArchivePage)?

    func fetchThreadHistory(in room: BareJID, threadID: String, before cursor: String?, max: Int) async throws -> ArchivePage {
        threadRequests.append((room, threadID, cursor, max))
        if let threadHistoryResponse {
            return try await threadHistoryResponse(ThreadKey(room: room, threadID: threadID), cursor)
        }
        if failingThreads.contains(threadID) { throw PortError.failed }
        return threadPages[threadID] ?? ArchivePage(messages: [], first: nil, isComplete: true)
    }

    func searchHistory(of conversation: ConversationID, query: String, max: Int) async throws -> ArchivePage {
        ArchivePage(messages: [], first: nil, isComplete: true)
    }

    func sendDisplayed(stanzaID: String, in conversation: ConversationID) async -> Bool {
        displayed.append((stanzaID, conversation))
        return true
    }

    func publishDisplayedCursor(_ cursor: DisplayedCursor) async -> Bool {
        publishedCursors.append(cursor)
        return true
    }

    func supportsDisplayedCursorPublish() async -> Bool { true }
    func fetchDisplayedCursors() async throws -> [DisplayedCursor] { cursors }
    func subscribeDisplayedCursors() async -> Bool { true }
    func fetchDiscussions(_ query: DiscussionQuery, after cursor: String?) async throws -> DiscussionPage {
        discussionRequests.append((query, cursor))
        guard !discussionPages.isEmpty else { throw PortError.failed }
        let page = discussionPages.removeFirst()
        await discussionFetches.wait()
        return try page.get()
    }

    func fetchInbox() async throws -> [InboxEntry] {
        let result: Result<[InboxEntry], PortError> = failsInboxFetch ? .failure(.failed) : .success(inbox)
        await inboxFetches.wait()
        return try result.get()
    }

    func markInboxRead(partner: BareJID, threadID: String?) async throws {
        inboxReadRequests.append((partner, threadID))
        await inboxReadResponses.wait()
        if failingInboxReads > 0 {
            failingInboxReads -= 1
            throw PortError.rejected
        }
        inboxReads.append(partner)
    }

    func fetchRoomPinPermission(of room: BareJID) async throws -> PinPermission? {
        roomPinPermissionRequests.append(room)
        await holdDirectoryVerb("fetchRoomPinPermission")
        defer { roomPinPermissionReadsAnswered += 1 }
        return try roomPinPermissionResult.get()
    }

    func showsRoom(_ room: BareJID) async throws -> Bool {
        roomVisibilityRequests.append(room)
        return try visibleRooms.get().contains(room)
    }

    func roomService() async throws -> BareJID { try roomServiceResult.get() }

    func fetchRoomSettings(of room: BareJID) async throws -> RoomSettings {
        roomSettingsRequests.append(room)
        return try roomSettingsResult.get()
    }
    var archivedRooms: Set<BareJID> = []
    private(set) var archivedRequests: [BareJID] = []
    /// How many of the next reads fail.
    var failingArchivedReads = 0
    func isRoomArchived(_ room: BareJID) async throws -> Bool {
        archivedRequests.append(room)
        if failingArchivedReads > 0 {
            failingArchivedReads -= 1
            throw PortError.timeout
        }
        return archivedRooms.contains(room)
    }
    var waitingRoomLevel: WaitingRoomLevel?
    /// Runs once the level has been read and before it is answered.
    var onWaitingRoomLevelRead: (@MainActor () async -> Void)?
    func fetchRoomWaitingRoomLevel(of room: BareJID) async throws -> WaitingRoomLevel? {
        let read = waitingRoomLevel
        await onWaitingRoomLevelRead?()
        return read
    }
    func updateRoomSettings(_ patch: RoomSettingsPatch, of room: BareJID) async throws {
        roomSettingsUpdates.append((room, patch))
        await holdDirectoryVerb("updateRoomSettings")
        try roomSettingsUpdateResult.get()
    }
    func destroyRoom(_ room: BareJID, reason: String?) async throws {
        roomDestructions.append((room, reason))
        await holdDirectoryVerb("destroyRoom")
        try roomDestructionResult.get()
    }

    func renameGroupDM(_ room: BareJID, name: String?) async throws {
        groupDMRenames.append((room, name))
        await holdDirectoryVerb("renameGroupDM")
        try groupDMRenameResult.get()
    }

    func inviteToGroupDM(_ room: BareJID, invitee: BareJID, history: GroupDMHistoryAccess) async throws {
        groupDMInvitations.append((room, invitee, history))
        await holdDirectoryVerb("inviteToGroupDM")
        try groupDMInvitationResult.get()
    }

    func leaveGroupDM(_ room: BareJID) async throws {
        groupDMLeaves.append(room)
        await holdDirectoryVerb("leaveGroupDM")
        try groupDMLeaveResult.get()
    }

    func holdDirectoryVerb(_ verb: String) async {
        if heldDirectoryVerbs.contains(verb) {
            await withCheckedContinuation { heldDirectoryRequests.append($0) }
        }
    }

    func releaseDirectoryRequests() {
        let held = heldDirectoryRequests
        heldDirectoryRequests = []
        held.forEach { $0.resume() }
    }

    /// Answers one held lookup, so lookups can answer out of order.
    func releaseTopology(at index: Int) {
        heldTopology.remove(at: index).resume()
    }

    func releaseTopology() {
        let held = heldTopology
        heldTopology = []
        held.forEach { $0.resume() }
    }

    func discoverTopology() async -> Result<Topology, PortError> {
        topologyRequests += 1
        let snapshot = topology
        if holdsTopology {
            await withCheckedContinuation { heldTopology.append($0) }
        }
        if let topologyFailure { return .failure(topologyFailure) }
        return .success(snapshot)
    }

    func joinRoom(_ room: BareJID, nick: String) async {
        await holdDirectoryVerb("joinRoom")
        joined.append(room)
    }

    func leaveRoom(_ room: BareJID, nick: String) async {
        await holdDirectoryVerb("leaveRoom")
        leavePresences.append(room)
    }

    func setRoomMembership(_ membership: RoomMembership, of room: BareJID, name: String?) async throws {
        await holdDirectoryVerb("setRoomMembership")
        try membershipWriteResult.get()
        membershipWrites.append(.init(room: room, membership: membership, name: name))
    }
    func listMembers(of room: BareJID) async throws -> [RoomMember] {
        await holdDirectoryVerb("listMembers")
        return roomMembers[room] ?? []
    }
    func setAffiliation(_ affiliation: RoomAffiliation, of user: BareJID, in room: BareJID, reason: String?) async throws {}
    func kick(nick: String, from room: BareJID, reason: String?) async throws {}
    func fetchContacts() async throws -> [Contact] { try contacts.get() }
    func displayName(of jid: BareJID) -> String? {
        displayNames[jid]
    }

    func searchUsers(_ query: String) async throws -> [UserSearchResult] {
        userSearchRequests.append(query)
        if failsUserSearch { throw PortError.failed }
        return userSearchResults[query] ?? []
    }

    func createRoom(localpart: String, name: String, summary: String?, nick: String) async throws -> BareJID {
        BareJID(localpart: localpart, domain: "muc.waddle.test")!
    }

    func createGroupDM(name: String, members: [BareJID]) async throws -> BareJID {
        BareJID(localpart: "group", domain: "muc.waddle.test")!
    }

    func setNotifyMode(_ mode: NotifyMode, showsMessagesInPush: Bool, for conversation: ConversationID) async throws {
        notifySettingsWrites.append(.init(conversation: conversation, mode: mode, showsMessagesInPush: showsMessagesInPush))
        await holdDirectoryVerb("setNotifyMode")
        let result = notifySettingsWriteResults.isEmpty ? notifySettingsWriteResult : notifySettingsWriteResults.removeFirst()
        try result.get()
        notifySettings.modes[conversation] = mode
        if showsMessagesInPush {
            notifySettings.showingMessagesInPush.insert(conversation)
        } else {
            notifySettings.showingMessagesInPush.remove(conversation)
        }
    }
    func fetchNotifySettings() async throws -> NotifySettings {
        if failsNotifySettingsFetch { throw PortError.timeout }
        // A held answer is the one from when it was asked for.
        let answer = notifySettings
        await holdDirectoryVerb("fetchNotifySettings")
        return answer
    }
    func fetchAvatar(of jid: BareJID, knownID: String?) async -> AvatarFetch {
        avatarLookups.append(jid)
        return avatarLookup(jid, knownID)
    }
    func fetchSharedStatus(of jid: BareJID) async throws -> SharedStatus {
        sharedStatusLookups.append(jid)
        let answer = sharedStatus
        await sharedStatusFetches.wait()
        return try answer.get()
    }
    func fetchOwnProfileDetails() async throws -> ProfileDetails? {
        let answer = ownProfileDetails
        await ownProfileDetailsFetches.wait()
        return try answer.get()
    }
    func fetchOwnActivity() async throws -> UserActivity? {
        ownActivityLookupCount += 1
        let answer = ownActivity
        await ownActivityFetches.wait()
        return try answer.get()
    }
    func publishMood(_ mood: UserMood) async throws {}
    func retractMood() async throws {}
    func publishActivity(_ activity: UserActivity) async throws {
        publishedActivities.append(activity)
        await activityWrites.wait()
        try sharedStatusPublishResult.get()
        ownActivity = .success(activity)
    }
    func retractActivity() async throws {
        publishedActivities.append(nil)
        await activityWrites.wait()
        try sharedStatusPublishResult.get()
        ownActivity = .success(nil)
    }
    func publishTune(_ tune: UserTune) async throws {
        publishedTunes.append(tune)
        try sharedStatusPublishResult.get()
    }
    func retractTune() async throws {
        publishedTunes.append(nil)
        try sharedStatusPublishResult.get()
    }
    func fetchProfileDetails(of jid: BareJID) async throws -> ProfileDetails? { profileDetails[jid] }
    func publishProfileDetails(_ details: ProfileDetails) async throws {
        publishedProfileDetails.append(details)
        try profileDetailsPublishResult.get()
    }
    func fetchPresenceMode() async throws -> PresenceMode { try storedPresenceMode.get() }
    func publishPresenceMode(_ mode: PresenceMode) async throws {
        publishedPresenceModes.append(mode)
        if holdsPresenceModePublishes {
            await withCheckedContinuation { heldPresenceModeContinuations.append($0) }
        }
        try presenceModePublishResult.get()
    }
    func releasePresenceModePublishes() {
        let held = heldPresenceModeContinuations
        heldPresenceModeContinuations = []
        held.forEach { $0.resume() }
    }
    var spaceImageWrites: [(node: String, kind: SpaceImageKind, url: URL?)] = []
    func requestUploadSlot(filename: String, size: Int, mediaType: String) async -> UploadSlot? { nil }
    func setSpaceImage(of space: AdminSpace, kind: SpaceImageKind, image: SpaceImageUpload?) async throws {
        spaceImageWrites.append((space.node, kind, image?.url))
    }
    func registerPush(deviceToken: String, environment: PushEnvironment, appID: String) async -> PushRegistration? {
        pushRegistrationRequests.append(deviceToken)
        return pushRegistrationResult
    }
    func enablePush(_ registration: PushRegistration) async -> Bool {
        enabledPush.append(registration)
        return true
    }
    func disablePush(_ registration: PushRegistration) async -> Bool {
        disabledPush.append(registration)
        return disablesPush
    }

    var roomCommandNodes: [String] = []
    var roomCommandFailures: [PortError] = []
    var roomCommandRefusal: RoomHostRefusal?
    private(set) var roomCommandQueries = 0
    func roomCallCommands(_ room: BareJID) async throws -> [String] {
        roomCommandQueries += 1
        if let roomCommandRefusal { throw roomCommandRefusal }
        if !roomCommandFailures.isEmpty { throw roomCommandFailures.removeFirst() }
        return roomCommandNodes
    }

    var extensionCommandDiscovery: Result<[ExtensionCommand], PortError> = .success([])
    var extensionDiscoveryCount = 0
    var invokeResult: Result<ExtensionCommandResult, PortError> = .failure(.failed)
    var invocations: [(command: ExtensionCommand, room: BareJID?)] = []
    var submitResult: Result<ExtensionCommandResult, PortError> = .failure(.failed)
    /// Thrown in place of `submitResult`, for an error that is not a port's.
    var submitFailure: (any Error)?
    var submissions: [ExtensionSubmission] = []

    struct ExtensionSubmission: Equatable {
        let command: ExtensionCommand
        let sessionID: String?
        let values: [ExtensionFormValue]
        let action: ExtensionCommandAction
        let room: BareJID?
    }

    /// While set, discovery suspends until `releaseExtensionDiscovery()`.
    var holdsExtensionDiscovery = false
    private var heldExtensionDiscovery: [CheckedContinuation<Void, Never>] = []

    func releaseExtensionDiscovery() {
        let held = heldExtensionDiscovery
        heldExtensionDiscovery = []
        held.forEach { $0.resume() }
    }

    func discoverExtensionCommands() async throws -> [ExtensionCommand] {
        extensionDiscoveryCount += 1
        if holdsExtensionDiscovery {
            await withCheckedContinuation { heldExtensionDiscovery.append($0) }
        }
        return try extensionCommandDiscovery.get()
    }

    func invokeExtensionCommand(_ command: ExtensionCommand, room: BareJID?) async throws -> ExtensionCommandResult {
        invocations.append((command, room))
        return try invokeResult.get()
    }

    func submitExtensionCommandForm(
        _ command: ExtensionCommand,
        sessionID: String?,
        values: [ExtensionFormValue],
        action: ExtensionCommandAction,
        room: BareJID?
    ) async throws -> ExtensionCommandResult {
        submissions.append(ExtensionSubmission(command: command, sessionID: sessionID, values: values, action: action, room: room))
        if let submitFailure { throw submitFailure }
        return try submitResult.get()
    }
}

/// Lets a test keep calls waiting, as a slow server would, until it
/// releases them.
@MainActor
final class HeldCalls {
    var isHolding = false
    private var waiting: [CheckedContinuation<Void, Never>] = []
    var count: Int { waiting.count }

    func wait() async {
        guard isHolding else { return }
        await withCheckedContinuation { waiting.append($0) }
    }

    func release() {
        let held = waiting
        waiting = []
        held.forEach { $0.resume() }
    }
}
