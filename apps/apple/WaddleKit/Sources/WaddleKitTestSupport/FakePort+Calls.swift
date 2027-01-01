import WaddleKit

/// Wire-level observations shared by the store and session coordinator suites.
enum CallSend: Hashable {
    case groupPresence(BareJID, String, GroupCallPresenceUpdate)
    case groupInitiate(BareJID, JID, String, Bool)
    case groupTerminate(BareJID, String)
    case propose(BareJID, String, CallMedia)
    case ringing(JID, String)
    case reaction(String, CallReactionLedger.Destination)
    case proceed(JID, String)
    case reject(JID, String, Bool)
    case retract(BareJID, String)
    case retractTieBreak(JID, String)
    case finish(JID, String, JingleReason?)
    case migrated(JID, String, String)
    case initiate(JID, JID, String, CallMedia)
    case accept(JID, JID, String, CallMedia)
    case terminate(JID, String, JingleReason?)

    /// Sent as an IQ: its result is the server's answer.
    var isAnswered: Bool {
        switch self {
        case .groupInitiate, .groupTerminate, .initiate, .accept, .terminate: true
        case .groupPresence, .propose, .ringing, .reaction, .proceed, .reject, .retract, .retractTieBreak, .finish,
            .migrated: false
        }
    }

    var verb: String {
        switch self {
        case .groupPresence: "groupPresence"
        case .groupInitiate: "groupInitiate"
        case .groupTerminate: "groupTerminate"
        case .propose: "propose"
        case .ringing: "ringing"
        case .reaction: "reaction"
        case .proceed: "proceed"
        case .reject: "reject"
        case .retract: "retract"
        case .retractTieBreak: "retractTieBreak"
        case .finish: "finish"
        case .migrated: "migrated"
        case .initiate: "initiate"
        case .accept: "accept"
        case .terminate: "terminate"
        }
    }
}

extension FakePort {
    func reportCallLifecycle(_ report: CallLifecycleReport) async -> CallLifecycleReportResult {
        callLifecycleReports.append(report)
        let result = callLifecycleReportResult
        if holdCallLifecycleReports {
            await withCheckedContinuation { heldCallLifecycleReports.append($0) }
        }
        return result
    }

    func releaseCallLifecycleReports() {
        let held = heldCallLifecycleReports
        heldCallLifecycleReports = []
        for continuation in held { continuation.resume() }
    }

    func updateGroupCallPresence(_ presence: GroupCallPresenceUpdate, in room: BareJID, nick: String) async -> Bool {
        await recordCall(.groupPresence(room, nick, presence))
    }
    func groupCallMixer(for room: BareJID) async throws -> BareJID? {
        groupCallMixerLookups.append(room)
        await groupCallMixerRequests.wait()
        if groupCallMixerLookupFails { throw PortError.timeout }
        if let named = groupCallMixers[room] { return named }
        return defaultGroupCallMixer
    }
    func sendGroupCallSessionInitiate(
        in room: BareJID, mixer: BareJID, initiator: JID, sid: String, video: Bool
    ) async -> GroupCallInitiation {
        groupMixersAddressed.append(mixer)
        let sent = await recordCall(.groupInitiate(room, initiator, sid, video))
        if let groupJoinRefusal { return .refused(groupJoinRefusal) }
        return sent ? .acknowledged : .failed
    }
    func sendGroupCallSessionTerminate(in room: BareJID, mixer: BareJID, sid: String) async -> Bool {
        groupMixersAddressed.append(mixer)
        return await recordCall(.groupTerminate(room, sid))
    }

    func knock(in room: BareJID) async throws -> KnockStatus { try answerKnock("knock") }
    func knockStatus(in room: BareJID) async throws -> KnockStatus { try answerKnock("read") }
    func withdrawKnock(in room: BareJID) async throws { knockRequests.append("withdraw") }

    private func answerKnock(_ question: String) throws -> KnockStatus {
        knockRequests.append(question)
        let answer = knockAnswers.count > 1 ? knockAnswers.removeFirst() : knockAnswers[0]
        onKnockRequest?(question)
        return try answer.get()
    }

    func accountCallMixer() async throws -> BareJID? {
        BareJID(parsing: accountCallMixerJID)
    }

    func fetchExternalServices(from mixer: BareJID) async throws -> [ExternalService] {
        externalServicesTargets.append(mixer.description)
        let services = externalServices
        let error = externalServicesError
        if holdExternalServicesFetch {
            await withCheckedContinuation { heldExternalServicesFetches.append($0) }
        }
        if let error { throw error }
        return services
    }

    func releaseExternalServicesFetches() {
        let held = heldExternalServicesFetches
        heldExternalServicesFetches = []
        for continuation in held { continuation.resume() }
    }

    /// From here to the next `.connected` or `.disconnected` a stream is
    /// being opened. As the core does, the port takes call sends for it: a
    /// stanza nobody answers counts as sent at once, and an IQ waits for its
    /// answer. They go out when the stream comes up, and are lost otherwise.
    func openStream() {
        openingCallSends = []
    }

    func settleOpeningStream(isUp: Bool) {
        let taken = openingCallSends ?? []
        openingCallSends = nil
        for (send, answer) in taken {
            if isUp { callSends.append(send) }
            answer?.resume(returning: isUp && callResults[send.verb] ?? true)
        }
    }

    private func recordCall(_ send: CallSend) async -> Bool {
        if openingCallSends != nil {
            guard send.isAnswered else {
                openingCallSends?.append((send, nil))
                return true
            }
            return await withCheckedContinuation { openingCallSends?.append((send, $0)) }
        }
        callSends.append(send)
        let result = callResults[send.verb] ?? true
        if heldCallVerbs.contains(send.verb) {
            await withCheckedContinuation { heldCallSends.append($0) }
        }
        completedCallSends.append(send)
        return result
    }

    func releaseCallSends() {
        let held = heldCallSends
        heldCallSends = []
        for continuation in held { continuation.resume() }
    }

    func sendInCallReaction(_ emoji: String, to destination: CallReactionLedger.Destination) async -> Bool {
        await recordCall(.reaction(emoji, destination))
    }
    func sendCallPropose(to peer: BareJID, sid: String, media: CallMedia) async -> Bool {
        await recordCall(.propose(peer, sid, media))
    }
    func sendCallRinging(to peer: JID, sid: String) async -> Bool {
        await recordCall(.ringing(peer, sid))
    }
    func peerReceivesOurPresence(_ peer: BareJID) async -> Bool {
        presenceSubscribers.contains(peer)
    }
    func sendCallProceed(to peer: JID, sid: String) async -> Bool {
        await recordCall(.proceed(peer, sid))
    }
    func sendCallReject(to peer: JID, sid: String, tieBreak: Bool) async -> Bool {
        await recordCall(.reject(peer, sid, tieBreak))
    }
    func sendCallRetract(to peer: BareJID, sid: String) async -> Bool {
        await recordCall(.retract(peer, sid))
    }
    func sendCallRetractTieBreak(to peer: JID, sid: String) async -> Bool {
        await recordCall(.retractTieBreak(peer, sid))
    }
    func sendCallFinish(to peer: JID, sid: String, reason: JingleReason?) async -> Bool {
        await recordCall(.finish(peer, sid, reason))
    }
    func sendCallFinishMigrated(to peer: JID, oldSid: String, newSid: String) async -> Bool {
        await recordCall(.migrated(peer, oldSid, newSid))
    }
    func sendCallSessionInitiate(to peer: JID, initiator: JID, sid: String, media: CallMedia) async -> Bool {
        await recordCall(.initiate(peer, initiator, sid, media))
    }
    func sendCallSessionAccept(to peer: JID, responder: JID, sid: String, media: CallMedia) async -> Bool {
        await recordCall(.accept(peer, responder, sid, media))
    }
    func sendCallSessionTerminate(to peer: JID, sid: String, reason: JingleReason?) async -> CallTerminateOutcome {
        let result = callTerminateOutcome
        let sent = await recordCall(.terminate(peer, sid, reason))
        return sent ? result : .error
    }
}
