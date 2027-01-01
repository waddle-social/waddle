import WaddleKit

/// XEP-0353 invitations use bare or full JIDs according to each verb;
/// XEP-0166 session verbs preserve both bound resource identities.
extension FFIXmppPort {
    func reportCallLifecycle(_ report: CallLifecycleReport) async -> CallLifecycleReportResult {
        let kind: WaddleCallLifecycleKind = switch report.kind {
        case .direct: .dm
        case .group: .muc
        }
        let setup: WaddleCallSetupOutcome = switch report.setupOutcome {
        case .proposed: .proposed
        case .accepted: .accepted
        case .declined: .declined
        case .timeout: .timeout
        case .failed: .failed
        }
        let end: WaddleCallEndReason = switch report.endReason {
        case .hangup: .hangup
        case .peerLeft: .peerLeft
        case .error: .error
        case .reconnectExhausted: .reconnectExhausted
        }
        let duration: WaddleCallDurationBucket = switch report.duration {
        case .none: .none
        case .underOneMinute: .underOneMinute
        case .oneToTenMinutes: .oneToTenMinutes
        case .tenToSixtyMinutes: .tenToSixtyMinutes
        case .overSixtyMinutes: .overSixtyMinutes
        }
        let reconnects: WaddleCallReconnectBucket = switch report.reconnects {
        case .none: .none
        case .once: .once
        case .multiple: .multiple
        }
        let outcome = await client.reportCallLifecycle(report: WaddleCallLifecycleReport(
            kind: kind, setupOutcome: setup, endReason: end, duration: duration, reconnects: reconnects))
        switch outcome {
        case .accepted: return .accepted
        case .unsupported: return .unsupported
        case .rateLimited: return .rateLimited
        case .failed: return .failed
        }
    }

    func accountCallMixer() async throws -> BareJID? {
        let services = try await mappingPortErrors { try await client.accountServices() }
        return FFIInbound.bareJID(services.calls)
    }

    func fetchExternalServices(from mixer: BareJID) async throws -> [ExternalService] {
        do {
            return try await client.fetchExternalServices(mixerJid: mixer.description).map(FFIInbound.externalService)
        } catch WaddleError.Stanza(condition: "forbidden", text: let text) {
            throw CallRelayRefusal(text: text)
        } catch {
            BridgeLog.debug("external services lookup failed: \(error)")
            throw error
        }
    }

    func sendCallPropose(to peer: BareJID, sid: String, media: CallMedia) async -> Bool {
        await client.sendCallPropose(peerBareJid: peer.description, sid: sid, audio: media.audio, video: media.video)
    }

    func sendInCallReaction(_ emoji: String, to destination: CallReactionLedger.Destination) async -> Bool {
        switch destination {
        case .device(let device, let sid):
            await client.sendInCallReaction(to: device.description, audience: .direct, sid: sid, emoji: emoji)
        case .room(let room, let sid):
            await client.sendInCallReaction(to: room.description, audience: .muc, sid: sid, emoji: emoji)
        }
    }

    func sendCallRinging(to peer: JID, sid: String) async -> Bool {
        await client.sendCallRinging(peerFullJid: peer.description, sid: sid)
    }

    func peerReceivesOurPresence(_ peer: BareJID) async -> Bool {
        do {
            return try await client.fetchRosterContacts().contains {
                $0.receivesOurPresence && FFIInbound.bareJID($0.jid) == peer
            }
        } catch {
            BridgeLog.debug("roster lookup for the call gate failed: \(error)")
            return false
        }
    }

    func sendCallProceed(to peer: JID, sid: String) async -> Bool {
        await client.sendCallProceed(peerFullJid: peer.description, sid: sid)
    }

    func sendCallReject(to peer: JID, sid: String, tieBreak: Bool) async -> Bool {
        if tieBreak {
            return await client.sendCallRejectTieBreak(peerFullJid: peer.description, sid: sid)
        }
        return await client.sendCallReject(peerFullJid: peer.description, sid: sid)
    }

    func sendCallRetract(to peer: BareJID, sid: String) async -> Bool {
        await client.sendCallRetract(peerBareJid: peer.description, sid: sid)
    }

    func sendCallRetractTieBreak(to peer: JID, sid: String) async -> Bool {
        await client.sendCallRetractTieBreak(peerFullJid: peer.description, sid: sid)
    }

    func sendCallFinish(to peer: JID, sid: String, reason: JingleReason?) async -> Bool {
        if let reason {
            return await client.sendCallFinishWithReason(peerFullJid: peer.description, sid: sid, reason: FFIOutbound.jingleReason(reason))
        }
        return await client.sendCallFinish(peerFullJid: peer.description, sid: sid)
    }

    func sendCallFinishMigrated(to peer: JID, oldSid: String, newSid: String) async -> Bool {
        await client.sendCallFinishMigrated(peerFullJid: peer.description, oldSid: oldSid, newSid: newSid)
    }

    func sendCallSessionInitiate(to peer: JID, initiator: JID, sid: String, media: CallMedia) async -> Bool {
        await client.sendCallSessionInitiate(
            peerFullJid: peer.description, initiatorFullJid: initiator.description,
            sid: sid, audio: media.audio, video: media.video
        )
    }

    func sendCallSessionAccept(to peer: JID, responder: JID, sid: String, media: CallMedia) async -> Bool {
        await client.sendCallSessionAccept(
            peerFullJid: peer.description, responderFullJid: responder.description,
            sid: sid, audio: media.audio, video: media.video
        )
    }

    func sendCallSessionTerminate(to peer: JID, sid: String, reason: JingleReason?) async -> CallTerminateOutcome {
        let outcome = await client.sendCallSessionTerminateWithOutcome(
            peerFullJid: peer.description, sid: sid, reason: reason.map(FFIOutbound.jingleReason)
        )
        return FFIInbound.callTerminateOutcome(outcome)
    }

    /// The Rust core owns the XEP-0272 wire shape; leaving clears both markers.
    func updateGroupCallPresence(_ presence: GroupCallPresenceUpdate, in room: BareJID, nick: String) async -> Bool {
        let active: Bool
        let preparing: Bool
        let video: Bool
        switch presence.state {
        case .preparing:
            (active, preparing, video) = (false, true, false)
        case .active(let hasVideo):
            (active, preparing, video) = (true, false, hasVideo)
        case .left:
            (active, preparing, video) = (false, false, false)
        }
        let isLeaving = presence.state == .left
        do {
            try await client.updateMujiPresence(
                roomJid: room.description, nick: nick, active: active, preparing: preparing, video: video,
                flags: WaddleInCallPresenceFlags(
                    handRaised: !isLeaving && presence.isHandRaised,
                    muted: !isLeaving && presence.isMuted))
            return true
        } catch {
            BridgeLog.debug("muji presence update failed: \(error)")
            return false
        }
    }

    func groupCallMixer(for room: BareJID) async throws -> BareJID? {
        let mixer = try await mappingPortErrors { try await client.roomCallService(roomJid: room.description) }
        guard let mixer else { return nil }
        guard let parsed = FFIInbound.bareJID(mixer) else { throw PortError.failed }
        return parsed
    }

    func sendGroupCallSessionInitiate(
        in room: BareJID, mixer: BareJID, initiator: JID, sid: String, video: Bool
    ) async -> GroupCallInitiation {
        do {
            try await client.sendMujiSessionInitiate(
                roomJid: room.description, mixerJid: mixer.description, initiatorFullJid: initiator.description,
                sid: sid, video: video)
            return .acknowledged
        } catch WaddleError.KnockRequired {
            return .refused(.knockRequired)
        } catch WaddleError.Stanza(condition: "forbidden", text: let text) {
            return FFIInbound.groupCallRefusal(text).map(GroupCallInitiation.refused) ?? .failed
        } catch {
            BridgeLog.debug("muji session initiate failed: \(error)")
            return .failed
        }
    }

    func knock(in room: BareJID) async throws -> KnockStatus {
        try await FFIInbound.knockAnswer { try await client.knock(roomJid: room.description) }
    }

    func knockStatus(in room: BareJID) async throws -> KnockStatus {
        try await FFIInbound.knockAnswer { try await client.knockStatus(roomJid: room.description) }
    }

    func withdrawKnock(in room: BareJID) async throws {
        do {
            try await client.withdrawKnock(roomJid: room.description)
        } catch {
            throw FFIInbound.knockRefusal(error)
        }
    }

    func sendGroupCallSessionTerminate(in room: BareJID, mixer: BareJID, sid: String) async -> Bool {
        do {
            try await client.sendMujiSessionTerminate(roomJid: room.description, mixerJid: mixer.description, sid: sid)
            return true
        } catch {
            // The client core already treats XEP-0166 unknown-session, the
            // usual answer after the leave presence, as a successful leave.
            BridgeLog.debug("muji session terminate failed: \(error)")
            return false
        }
    }
}
