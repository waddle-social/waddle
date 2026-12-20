/// How long a call may go on without its XMPP stream.
struct CallOutageTiming {
    /// For media that is not connected to connect (web `CALL_MEDIA_CONNECT_GRACE_MS`).
    var mediaGrace: Duration = .seconds(60)
    /// For any call. The web ends a call when it gives up reconnecting, after
    /// ten attempts; this app never gives up, so this is about how long those
    /// take. Past it the other side's hang-up has been out of reach for too
    /// long to keep the microphone open.
    var limit: Duration = .seconds(360)
    /// Between the two tries at taking back our place in the room of a call.
    var roomRetry: Duration = .seconds(2)
}

/// Media runs over LiveKit, so a call outlives the XMPP stream it was set up
/// on for as long as its media does: one rule with the web
/// (`call-transport-recovery.ts`) and Android.
extension CallStore {
    /// The stream is gone; also told of every failed attempt to replace it,
    /// which does not start the limit over.
    func streamLost() {
        groupPresence.streamLost()
        abandonSetup()
        guard outageTask == nil, state.isEstablished, let sid = state.sid else { return }
        outageTask = Task { [weak self, outageTiming] in
            do { try await Task.sleep(for: outageTiming.mediaGrace) } catch { return }
            guard !Task.isCancelled else { return }
            if self?.isMediaConnected != true { self?.endForOutage(sid: sid) }
            do { try await Task.sleep(for: outageTiming.limit - outageTiming.mediaGrace) } catch { return }
            guard !Task.isCancelled else { return }
            self?.endForOutage(sid: sid)
        }
    }

    func streamReady() {
        outageTask?.cancel()
        outageTask = nil
    }

    /// The server turned the account away: no stream will carry this call again.
    func signInRejected() {
        abandonSetup()
        if state.isEstablished, let sid = state.sid { endForOutage(sid: sid) }
    }

    /// Nothing is left to carry the signalling of a call still being set up.
    /// A ring nobody answered is dropped without a word: a reject would also
    /// stop the account's other devices ringing.
    private func abandonSetup() {
        guard state.isLive, !state.isEstablished, let sid = state.sid else { return }
        let claimed = state
        cancelTimers()
        transition(.ended(sid: sid, reason: .error))
        if case .incoming(let call) = claimed, !call.isAccepting { return }
        let epoch = generation
        Task { await sendTeardown(of: claimed, reason: .gone, epoch: epoch) }
    }

    /// Runs in its own task: the stream's return must not cancel it halfway.
    private func endForOutage(sid: String) {
        Task { await hangUpActive(ifSid: sid, reason: .gone, cause: .mediaFailure) }
    }
}
