/// How long a call may go on without its XMPP stream.
struct CallOutageTiming {
    /// For media that is not connected to connect, and between one look at it
    /// and the next (web `CALL_MEDIA_CONNECT_GRACE_MS`).
    var mediaGrace: Duration = .seconds(60)
    /// For any call. The web ends a call when it gives up reconnecting, after
    /// ten attempts; this app never gives up, so this is about how long those
    /// take. Past it the other side's hang-up has been out of reach for too
    /// long to keep the microphone open.
    var limit: Duration = .seconds(360)
    /// Between the two tries at taking back our place in the room of a call.
    var roomRetry: Duration = .seconds(2)
    /// Waits all of these out; tests set it.
    var sleep: @MainActor (Duration) async throws -> Void = { try await Task.sleep(for: $0) }
}

/// The end of a call no stream could carry (web `$pendingDmCallTerminate`).
enum OwedCallEnding {
    case direct(CallState, JingleReason)
    /// A 1:1 call whose session the server has already ended.
    case finish(JID, sid: String)
    /// A room's call ends at the mixer; the room itself forgot our place in
    /// the call along with the stream.
    case room(BareJID, sid: String)
}

/// Media runs over LiveKit, so a call outlives the XMPP stream it was set up
/// on for as long as its media does: one rule with the web
/// (`call-transport-recovery.ts`) and Android.
extension CallStore {
    /// The stream is gone; also told of every failed attempt to replace it,
    /// which does not start the limit over.
    func streamLost() {
        isStreamLost = true
        groupPresence.streamLost()
        wait.streamLost()
        abandonSetup()
        guard outageTask == nil, state.isEstablished, let sid = state.sid else { return }
        outageTask = Task { [weak self, outageTiming] in
            var waited = Duration.zero
            while waited < outageTiming.limit {
                do { try await outageTiming.sleep(outageTiming.mediaGrace) } catch { return }
                waited += outageTiming.mediaGrace
                guard !Task.isCancelled, let self else { return }
                guard isMediaConnected, waited < outageTiming.limit else { return endForOutage(sid: sid) }
            }
        }
    }

    /// A fresh stream: it carries what the last one could not.
    func streamReady() {
        isStreamLost = false
        outageTask?.cancel()
        outageTask = nil
        wait.streamReady()
        let endings = owedEndings
        owedEndings = []
        let epoch = generation
        Task {
            for ending in endings { await settle(ending, epoch: epoch) }
        }
    }

    private func settle(_ ending: OwedCallEnding, epoch: Int) async {
        guard generation == epoch else { return }
        switch ending {
        case .direct(let call, let reason):
            await sendTeardown(of: call, reason: reason, epoch: epoch)
        case .finish(let peer, let sid):
            await sendFinish(to: peer, sid: sid, epoch: epoch)
        case .room(let room, let sid):
            // In the presence queue, as any leave: joining that room's call
            // again takes the session over, so nothing is owed for the old one.
            _ = await groupControl.serializePresence { [self] in
                if !groupSlotHolds(room) { await terminateGroup(in: room, sid: sid, epoch: epoch) }
                return true
            }
        }
    }

    /// The server turned the account away: no stream will carry this call
    /// again, nor the answer to a ring.
    func signInRejected() {
        abandonSetup()
        wait.clear()
        if state.isEstablished, let sid = state.sid { endForOutage(sid: sid) }
        if case .incoming(let call) = state { transition(.ended(sid: call.sid, reason: .error)) }
    }

    /// Nothing is left to carry the signalling of a call still being set up.
    /// A ring nobody answered has none under way: it stays for as long as any
    /// ring may, to be answered on the next stream.
    private func abandonSetup() {
        guard state.isLive, !state.isEstablished, let sid = state.sid else { return }
        if case .incoming(let call) = state, !call.isAccepting { return }
        let claimed = state
        cancelTimers()
        transition(.ended(sid: sid, reason: .error))
        let epoch = generation
        Task { await sendTeardown(of: claimed, reason: .gone, epoch: epoch) }
    }

    /// Runs in its own task: the stream's return must not cancel it halfway.
    private func endForOutage(sid: String) {
        Task { await hangUpActive(ifSid: sid, reason: .gone, cause: .mediaFailure) }
    }
}
