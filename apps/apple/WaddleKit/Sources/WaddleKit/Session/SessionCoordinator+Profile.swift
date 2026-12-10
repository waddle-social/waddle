import Foundation

/// The version of each part of the profile. A lookup that began before an
/// edit or a call activity update may hold an older value for that part.
struct ProfileEdits: Equatable {
    var mood = 0
    var activity = 0
    var tune = 0
    var details = 0
}

extension SessionCoordinator {
    /// A row showing `jid` rendered: look up its XEP-0084 avatar unless a
    /// current one is held. Offline rows wait for the next session, which
    /// marks every avatar stale.
    public func loadAvatarIfNeeded(_ jid: BareJID) {
        guard connection == .online else { return }
        avatars.request(jid)
    }

    /// The real JID behind a row's author, for its avatar. A room row
    /// resolves only from its stamp (the archived `muc#user` item, our
    /// local echo, or the occupant when an undelayed message arrived):
    /// a nick may have changed hands since, and initials beat a wrong face.
    public func authorJID(of item: TimelineItem) -> BareJID? {
        item.authorJID
    }

    /// How the signed-in account is shown: its display name once the core
    /// has learned it or the profile's provider name has loaded, else the
    /// username it signed in with.
    public var ownName: String {
        names.displayName(of: account.jid) ?? DisplayNames.clean(status.details?.fullName) ?? account.nick
    }

    /// XEP-0107 mood; nil retracts it.
    public func setMood(_ mood: UserMood?) async throws {
        if let mood {
            try await port.publishMood(mood)
        } else {
            try await port.retractMood()
        }
        status.mood = mood
        profileEdits.mood += 1
    }

    /// XEP-0108 activity; nil retracts it.
    ///
    /// The account has one activity, and a device in a call uses it to show
    /// the call (ADR-010). What is published is looked up first, and while
    /// it shows a call it is left alone: writing over it would end the "in
    /// a call" mark for everyone. A lookup that fails throws, so nothing
    /// is written while what is published is unknown. For the same reason
    /// an activity that would itself show a call is refused: it is a
    /// call's to publish, and once published it could not be changed here.
    public func setActivity(_ activity: UserActivity?) async throws {
        guard activity?.showsACall != true else { throw PortError.invalidRequest }
        guard !isStopped else { throw PortError.notConnected }
        let generation = activityWriteGeneration
        try await enqueueActivityWrite { session in
            guard !session.isStopped, generation == session.activityWriteGeneration else {
                throw PortError.notConnected
            }
            let published = try await session.port.fetchOwnActivity()
            guard !session.isStopped, generation == session.activityWriteGeneration else {
                throw PortError.notConnected
            }
            if let published, published.showsACall {
                session.recordOwnActivity(published)
                throw PortError.rejected
            }
            try await session.writeOwnActivity(activity)
        }.value
    }

    func writeOwnActivity(_ activity: UserActivity?) async throws {
        let generation = activityWriteGeneration
        if let activity {
            try await port.publishActivity(activity)
        } else {
            try await port.retractActivity()
        }
        // A write can finish after sign-out has moved on.
        guard !Task.isCancelled, generation == activityWriteGeneration else { return }
        recordOwnActivity(activity)
    }

    func recordOwnActivity(_ activity: UserActivity?) {
        status.activity = activity
        profileEdits.activity += 1
    }

    /// Looks up the activity the account publishes now. A failed lookup
    /// leaves what is shown, and so does one overtaken by an edit here.
    public func refreshOwnActivity() async {
        let before = profileEdits
        guard let published = try? await port.fetchOwnActivity() as UserActivity??,
              profileEdits.activity == before.activity
        else { return }
        status.activity = published
    }

    /// XEP-0118 tune; nil retracts it. A tune with nothing in it means
    /// "stopped" on the wire (§3.2), so it is refused rather than published.
    public func setTune(_ tune: UserTune?) async throws {
        let tune = tune?.cleaned
        if let tune {
            guard !tune.isEmpty, tune.hasUsableLink else { throw PortError.invalidRequest }
            try await port.publishTune(tune)
        } else {
            try await port.retractTune()
        }
        status.tune = tune
        profileEdits.tune += 1
    }

    /// The mood, activity and tune the account shares now. A failed lookup
    /// leaves what is shown. The editors stay usable while this runs, so a
    /// part set here in the meantime keeps its new value.
    public func loadOwnSharedStatus() async {
        let before = profileEdits
        guard let shared = try? await port.fetchSharedStatus(of: account.jid) else { return }
        if profileEdits.mood == before.mood { status.mood = shared.mood }
        if profileEdits.activity == before.activity { status.activity = shared.activity }
        if profileEdits.tune == before.tune { status.tune = shared.tune }
    }

    /// Learns the account's own name: the FN of its XEP-0292 vCard, which
    /// its server sets from the identity provider. Nothing else names the
    /// account in a room of another domain, which seats it under its bare
    /// JID and passes on no XEP-0172 name for it. Best-effort.
    func learnOwnName() async {
        guard let details = try? await port.fetchOwnProfileDetails() else { return }
        names.record(details.fullName, for: account.jid)
    }

    /// The account's own XEP-0292 details; empty only when it is confirmed
    /// that none are published. A lookup that fails throws: saving replaces
    /// every field, so details that could not be read must not be edited.
    /// Details saved here while the lookup ran are newer than its answer,
    /// and are what is kept and returned.
    @discardableResult
    public func loadOwnDetails() async throws -> ProfileDetails {
        let before = profileEdits
        let details = try await port.fetchOwnProfileDetails() ?? ProfileDetails()
        if let saved = status.details, profileEdits.details != before.details { return saved }
        status.details = details
        return details
    }

    /// Publishes the details a person may edit. The name and picture are
    /// left out, so the server keeps the sign-in provider's; what is shown
    /// keeps the ones loaded.
    public func saveDetails(_ details: ProfileDetails) async throws {
        let details = details.cleaned
        guard details.hasUsableLink else { throw PortError.invalidRequest }
        try await port.publishProfileDetails(details.userEditable)
        status.details = details
        profileEdits.details += 1
    }

    /// Someone's details, or nil when they have published none we can read.
    public func details(of jid: BareJID) async -> ProfileDetails? {
        guard let details = try? await port.fetchProfileDetails(of: jid), !details.hasNoText else { return nil }
        // A remote person's profile that is opened teaches every label
        // their name, so none keeps showing the bare address.
        if names.remoteMarker(of: jid) != nil {
            names.record(RemoteNameResolver.name(in: details), for: jid)
        }
        return details
    }

    /// What someone shares about the moment, or nil when it could not be
    /// looked up. The activity it finds is also kept: a call that began
    /// before this stream sent no notification on it, so this is how it is
    /// first learned. Someone else's is kept with their presence
    /// (`PresenceStore.activityLookedUp`); the account's own as
    /// `status.activity`, since no notification about it reaches here.
    /// Either way a lookup teaches an activity but never clears one: the
    /// core answers an activity request that failed as no activity. Show
    /// it with `liveSharedStatus`.
    public func sharedStatus(of jid: BareJID) async -> SharedStatus? {
        let stamp = presence.activityStamp(of: jid)
        let edits = profileEdits
        guard let status = try? await port.fetchSharedStatus(of: jid) else { return nil }
        if jid != account.jid {
            presence.activityLookedUp(status.activity, of: jid, since: stamp)
        } else if let activity = status.activity, profileEdits.activity == edits.activity {
            self.status.activity = activity
        }
        return status
    }

    /// What to show of someone's shared status: the mood and tune `lookedUp`
    /// found, and their activity. Someone whose activity is heard
    /// (`hearsActivity(of:)`) shows it as their notifications keep it; the
    /// account's own as this device last looked it up (`status.activity`,
    /// with `refreshOwnActivity` while it shows a call); anyone else as
    /// `lookedUp` found it, the only source there is. Nil when nothing is
    /// known. See `SharedStatus.shown(isOnline:)` for what to show of it.
    public func liveSharedStatus(of jid: BareJID, lookedUp: SharedStatus?) -> SharedStatus? {
        let activity = if jid == account.jid {
            status.activity
        } else if hearsActivity(of: jid) {
            presence.activities[jid]
        } else {
            lookedUp?.activity ?? presence.activities[jid]
        }
        guard lookedUp != nil || activity != nil else { return nil }
        var live = lookedUp ?? SharedStatus()
        live.activity = activity
        return live
    }

    /// Whether someone's activity notifications reach this device: they
    /// come with their presence (XEP-0163 §4), so only from someone whose
    /// presence is seen. Not the account itself, whose own the core drops.
    /// A room occupant seen only in the room sends none.
    public func hearsActivity(of jid: BareJID) -> Bool {
        jid != account.jid && presence.contacts[jid] != nil
    }

    /// XEP-0363 slot for an attachment the platform layer then uploads.
    public func uploadSlot(filename: String, size: Int, mediaType: String) async -> UploadSlot? {
        guard connection == .online else { return nil }
        return await port.requestUploadSlot(filename: filename, size: size, mediaType: mediaType)
    }

    public func registerPush(deviceToken: String, environment: PushEnvironment, appID: String) async -> PushRegistration? {
        guard connection == .online else { return nil }
        return await port.registerPush(deviceToken: deviceToken, environment: environment, appID: appID)
    }

    public func disablePush(_ registration: PushRegistration) async -> Bool {
        await port.disablePush(registration)
    }

    public func enablePush(_ registration: PushRegistration) async -> Bool {
        guard connection == .online else { return false }
        return await port.enablePush(registration)
    }
}
