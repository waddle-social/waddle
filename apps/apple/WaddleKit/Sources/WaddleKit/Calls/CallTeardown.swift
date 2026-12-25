extension CallStore {
    /// Dismiss only terminal banners; live phases need a wire-answering action.
    public func dismiss() {
        guard case .ended = state else { return }
        cancelTimers()
        transition(.idle)
    }

    /// The media plane can end only the active sid it was connected to.
    ///
    /// Nobody chose this ending, so the slot keeps it on show as an ended
    /// call instead of going idle.
    public func hangUpActive(
        ifSid sid: String, reason: JingleReason, cause: CallLifecycleTracker.Exit = .remote(own: false),
        refusal: CallRelayRefusal? = nil
    ) async {
        let ending = refusal.map { CallEndReason.relayRefused(text: $0.text) } ?? .finished(reason)
        if case .inGroup(let current) = state, current.sid == sid {
            let epoch = generation
            cancelTimers()
            exitCause = cause
            transition(.ended(sid: sid, reason: ending))
            await teardownGroup(.inGroup(current), identity: ownJID(), epoch: epoch)
            return
        }
        guard case .active(let current) = state, current.sid == sid else { return }
        cancelTimers()
        exitCause = cause
        transition(.ended(sid: sid, reason: ending))
        await terminate(current, reason: reason, epoch: generation)
    }

    /// Claim idle before awaiting the wire, so a local hang-up wins queued effects.
    public func hangUp(reason: JingleReason = .success) async {
        let claimed = claimHangUp()
        await sendTeardown(of: claimed, reason: reason, epoch: generation)
    }

    /// The caller has already claimed the slot.
    func sendTeardown(of claimed: CallState, reason: JingleReason, epoch: Int) async {
        if claimed.isGroupPhase {
            await teardownGroup(claimed, identity: ownJID(), epoch: epoch)
            return
        }
        if case .incoming(let call) = claimed { await answerDeclined(call, epoch: epoch) }
        if case .outgoing(let call) = claimed {
            guard let responder = call.responder else {
                await send(orOwe: .direct(claimed, reason), error: "call retract failed", epoch: epoch) {
                    await port.sendCallRetract(to: call.to, sid: call.sid)
                }
                return
            }
            // A device has answered and may already be in the session, where
            // a retract means nothing: end the Jingle session, then send the
            // finish. The finish goes out even when the server does not know
            // the session yet, since it is all a still-accepting device sees.
            let outcome = await port.sendCallSessionTerminate(to: responder, sid: call.sid, reason: reason)
            guard generation == epoch else { return }
            if outcome == .error { reportError("call session terminate failed", epoch: epoch) }
            await sendFinish(
                to: responder, sid: call.sid, orOwe: outcome == .error ? .direct(claimed, reason) : nil, epoch: epoch)
        }
        if case .active(let call) = claimed { await terminate(call, reason: reason, epoch: epoch) }
    }

    /// Ends the Jingle session, then sends the XEP-0353 finish. The terminate
    /// is an IQ, so its outcome is the server's word even on a stream that is
    /// still being opened.
    private func terminate(_ call: ActiveCall, reason: JingleReason, epoch: Int) async {
        let outcome = await port.sendCallSessionTerminate(to: call.peer, sid: call.sid, reason: reason)
        guard generation == epoch else { return }
        if outcome == .error {
            owe(.direct(.active(call), reason), error: "call session terminate failed", epoch: epoch)
            return
        }
        await sendFinish(to: call.peer, sid: call.sid, epoch: epoch)
    }

    /// The last word of a call whose session is over: all that is owed when
    /// it fails, unless `ending` is owed as a whole.
    func sendFinish(to peer: JID, sid: String, orOwe ending: OwedCallEnding? = nil, epoch: Int) async {
        await send(orOwe: ending ?? .finish(peer, sid: sid), error: "call finish failed", epoch: epoch) {
            await port.sendCallFinish(to: peer, sid: sid, reason: nil)
        }
    }

    /// Once our `<proceed/>` is out, the abandon verb is `<finish/>` with
    /// `<cancel/>`; a reject would contradict the proceed.
    @discardableResult
    func answerDeclined(_ call: IncomingCall, epoch: Int) async -> Bool {
        let ending = OwedCallEnding.direct(.incoming(call), .cancel)
        if call.isAccepting {
            return await send(orOwe: ending, error: "call finish failed", epoch: epoch) {
                await port.sendCallFinish(to: call.from, sid: call.sid, reason: .cancel)
            }
        }
        return await send(orOwe: ending, error: "call reject failed", epoch: epoch) {
            await port.sendCallReject(to: call.from, sid: call.sid, tieBreak: false)
        }
    }

    /// For a stanza nobody answers. The core takes it for a stream that is
    /// still being opened, and loses it if that attempt fails: without a
    /// stream it is owed and not sent.
    @discardableResult
    private func send(
        orOwe ending: OwedCallEnding, error: String, epoch: Int, _ stanza: () async -> Bool
    ) async -> Bool {
        guard generation == epoch else { return false }
        let sent = isStreamLost ? false : await stanza()
        guard generation == epoch else { return false }
        if !sent { owe(ending, error: error, epoch: epoch) }
        return sent
    }

    /// Sent again on the next stream: the other side must not be left in a
    /// call we are out of.
    func owe(_ ending: OwedCallEnding, error: String, epoch: Int) {
        guard generation == epoch else { return }
        owedEndings.append(ending)
        reportError(error, epoch: epoch)
    }
}

/// Answer and End from outside the dock (the system's call screen, a
/// notification) name the call they were shown for.
extension CallStore {
    /// Answers the ringing call `sid`. True when its answer has gone out,
    /// by this or by an earlier answer; false when that call is not
    /// ringing here or the answer could not be sent.
    public func answer(sid: String) async -> Bool {
        switch state {
        case .incoming(let call) where call.sid == sid:
            guard call.isAccepting else { return await acceptIncoming() }
            // Someone already answered it here. If that answer is still
            // on its way, it is not answered until it has gone out.
            guard let pending = acceptInFlight, pending.sid == sid else { return true }
            return await pending.outcome.wait(timeout: .seconds(60)) ?? false
        case .active(let call) where call.sid == sid:
            return true
        case .idle, .incoming, .outgoing, .active, .joiningGroup, .inGroup, .ended:
            return false
        }
    }

    /// Declines the call `sid` only while it is still ringing here.
    public func decline(sid: String) async {
        guard case .incoming(let call) = state, call.sid == sid, !call.isAccepting else { return }
        _ = await declineIncoming()
    }

    /// Ends the call `sid` if the slot still holds it live: a ringing call
    /// is declined, any other is hung up.
    public func end(sid: String) async {
        guard state.sid == sid, state.isLive else { return }
        if case .incoming(let call) = state, !call.isAccepting {
            _ = await declineIncoming()
        } else {
            await hangUp()
        }
    }
}
