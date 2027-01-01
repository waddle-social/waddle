import Foundation
import Observation

/// A MainActor call slot; inbound reductions run before ordered remote effects.
@MainActor @Observable public final class CallStore {
    public let groupPresence = GroupCallPresence()
    /// The 1:1 calls our other devices are in.
    public let elsewhere = CallsElsewhere()
    /// Our place in a room call's waiting room.
    public let wait: CallWait
    /// The emoji rising on the stage of the call in the slot.
    public let reactions = CallReactions()
    /// Our optimistic choice; room echoes never overwrite local intent.
    public private(set) var isHandRaised = false
    /// Capture owns mute state; a failed presence write leaves this choice intact.
    public private(set) var isSelfMuteAdvertised = false
    /// The mute state the room last heard from us. It trails
    /// `isSelfMuteAdvertised` while a send is on its way or has failed.
    public private(set) var confirmedSelfMute = false
    @ObservationIgnored let groupControl: GroupCallControl
    /// The mixer each room's own deployment advertises this session.
    var groupCallMixers: [BareJID: BareJID] = [:]
    /// Rooms whose own deployment advertises no call mixer this session:
    /// their call cannot be started or joined from here.
    public internal(set) var roomsWithoutCallService: Set<BareJID> = []

    /// The one call slot; terminal states remain until dismissed or replaced.
    public private(set) var state: CallState = .idle {
        didSet {
            if !state.isLive || oldValue.sid != state.sid { clearMuteNotice() }
            if state == .idle || (state.isLive && oldValue.sid != state.sid) {
                terminalNotice = nil
                noticeTarget = nil
            }
            if case .inGroup(let call) = state {
                noticeTarget = (call.room.description, JID(parsing: call.join.identity), nil)
            } else if case .active(let call) = state {
                noticeTarget = (call.join.room, JID(parsing: call.join.identity), call.sid)
            }
            let cause = exitCause
            exitCause = nil
            if oldValue.isLive, oldValue.sid != state.sid || !state.isLive, let sid = oldValue.sid {
                markFinished(sid: sid)
                if let outcome = lifecycle.finish(sid: sid, from: oldValue, to: state, cause: cause, at: now()) {
                    report(outcome)
                }
            }
            if state.sid != oldValue.sid {
                switch state {
                case .incoming(let call): lifecycle.begin(sid: call.sid, kind: .direct)
                case .outgoing(let call): lifecycle.begin(sid: call.sid, kind: .direct)
                case .joiningGroup(let call): lifecycle.begin(sid: call.sid, kind: .group)
                case .idle, .active, .inGroup, .ended: break
                }
            }
            if case .ended(let sid, _) = state { markFinished(sid: sid) }
            if !oldValue.isLive, state.isLive { onWentLive?() }
            mediaSession?.update(state)
            if oldValue != state { onStateChanged?(oldValue, state) }
        }
    }
    @ObservationIgnored var onStateChanged: (@MainActor (CallState, CallState) -> Void)?
    /// Set by the device's `CallLine`: another account's call has the line.
    @ObservationIgnored var lineIsBusy: @MainActor () -> Bool = { false }
    /// Tells the line that this slot's call has it now.
    @ObservationIgnored var onWentLive: (@MainActor () -> Void)?
    /// Whether this slot must not go live: the device's one line is another
    /// account's. Its own call never makes it busy.
    public var isLineBusy: Bool { lineIsBusy() }
    /// Last failed wire verb; fresh calls, inbound transitions, dismissal and clear reset it.
    public private(set) var lastError: String?
    public var hostNotice: String? { terminalNotice ?? muteNotice }
    private var terminalNotice: String?
    private var muteNotice: String?
    @ObservationIgnored private var muteExpiry: Task<Void, Never>?

    private func clearMuteNotice() {
        muteExpiry?.cancel()
        muteExpiry = nil
        muteNotice = nil
    }

    // Keep only the addressing data for a late server explanation after media teardown.
    @ObservationIgnored private var noticeTarget: (room: String, device: JID?, directSID: String?)?

    @discardableResult
    func receiveNotice(_ notice: CallServiceNotice) -> Bool {
        guard let target = noticeTarget, notice.to.resource != nil,
              notice.to == ownJID(), notice.to == target.device else { return false }
        if let sid = target.directSID {
            guard notice.isDirectEndNotice, notice.sid == sid, let initiator = notice.initiator,
                  target.room == "\(initiator)::\(sid)" else { return false }
        } else {
            guard notice.from.description == target.room else { return false }
            switch (notice.code, notice.isBroadcast) {
            case ("muted-by-moderator", false):
                guard case .inGroup = state else { return false }
                clearMuteNotice()
                muteNotice = notice.text
                muteExpiry = Task { [weak self] in
                    try? await Task.sleep(for: .seconds(5))
                    guard !Task.isCancelled else { return }
                    self?.clearMuteNotice()
                }
                return true
            case ("removed-by-moderator", false), ("call-ended-by-owner", true), ("call-ended-by-operator", true):
                break
            default:
                return false
            }
        }
        clearMuteNotice()
        terminalNotice = notice.text
        return true
    }
    @ObservationIgnored private var lifecycle = CallLifecycleTracker()
    @ObservationIgnored var exitCause: CallLifecycleTracker.Exit?
    @ObservationIgnored private let now: @MainActor () -> ContinuousClock.Instant
    @ObservationIgnored private let report: @MainActor (CallLifecycleReport) -> Void
    @ObservationIgnored private var mediaSession: CallSessionController?
    @ObservationIgnored let port: any CallPort
    @ObservationIgnored let ownJID: @MainActor () -> JID?
    @ObservationIgnored private let ownBareJID: BareJID
    @ObservationIgnored private let newSid: () -> String
    @ObservationIgnored private let ringTimeout: Duration
    @ObservationIgnored private let sessionTimeout: Duration
    @ObservationIgnored private let unansweredTimeout: Duration
    /// The answer on its way to the caller, and how it will turn out.
    @ObservationIgnored var acceptInFlight: (sid: String, outcome: GroupCallWaiter<Bool>)?
    @ObservationIgnored private var ringTimer: Task<Void, Never>?
    @ObservationIgnored private var sessionTimer: Task<Void, Never>?
    /// Abort history is bounded because reductions can outpace the effects queue.
    @ObservationIgnored private(set) var recentlyAbortedSids: [String] = []
    /// Rooms that must get no more group presence from us: one sent to a
    /// room that was deleted would create it again.
    @ObservationIgnored var sealedGroupRooms: Set<BareJID> = []
    @ObservationIgnored var outageTiming = CallOutageTiming()
    @ObservationIgnored var outageTask: Task<Void, Never>?
    /// From the loss of one stream until the next is ready.
    @ObservationIgnored var isStreamLost = false
    @ObservationIgnored var owedEndings: [OwedCallEnding] = []
    @ObservationIgnored private var finishedSids: [String] = []
    @ObservationIgnored private var declinedBeforeProposalSids: [String] = []
    @ObservationIgnored private(set) var generation = 0
    @ObservationIgnored private var effectTask: Task<Void, Never>?
    @ObservationIgnored private var effects: [@MainActor () async -> Void] = []

    /// The port belongs to this signed-in session; clear fences every suspended continuation.
    public init(
        port: any CallPort, ownJID: @escaping @MainActor () -> JID?, ownBareJID: BareJID,
        media: (any CallMediaController)? = nil,
        ringTimeout: Duration = .seconds(45), sessionTimeout: Duration = .seconds(45),
        unansweredTimeout: Duration = .seconds(60),
        groupPreparingEchoTimeout: Duration = .seconds(2), groupOtherPreparingTimeout: Duration = .seconds(2),
        groupAcceptTimeout: Duration = .seconds(10),
        now: @escaping @MainActor () -> ContinuousClock.Instant = { ContinuousClock.now },
        report: @escaping @MainActor (CallLifecycleReport) -> Void = { _ in /* A store nobody reports for, as in most tests. */ },
        newSid: @escaping () -> String = { "c" + UUID().uuidString.replacingOccurrences(of: "-", with: "").prefix(16).lowercased() }
    ) {
        self.groupControl = GroupCallControl(
            echoTimeout: groupPreparingEchoTimeout, peersTimeout: groupOtherPreparingTimeout, acceptTimeout: groupAcceptTimeout)
        self.ringTimeout = ringTimeout
        self.sessionTimeout = sessionTimeout
        self.unansweredTimeout = unansweredTimeout
        self.port = port
        self.wait = CallWait(port: port, ownJID: ownJID)
        self.ownJID = ownJID
        self.ownBareJID = ownBareJID
        self.newSid = newSid
        self.now = now
        self.report = report
        wait.isBusy = { [weak self] in self.map { $0.state.isLive || $0.isLineBusy } ?? true }
        if let media {
            self.mediaSession = CallSessionController(
                media: media, fetchExternalServices: { [weak self] room in
                    let mixer: BareJID?
                    if let room {
                        mixer = try? await self?.groupCallMixer(for: room)
                    } else {
                        mixer = try? await port.accountCallMixer()
                    }
                    guard let mixer, !Task.isCancelled else { return .success([]) }
                    do {
                        return .success(try await port.fetchExternalServices(from: mixer))
                    } catch let refusal as CallRelayRefusal {
                        return .failure(refusal)
                    } catch {
                        // Media then keeps the servers LiveKit names itself.
                        return .success([])
                    }
                },
                mediaConnected: { [weak self] sid in
                    guard let self else { return }
                    self.lifecycle.mediaConnected(sid: sid, at: self.now())
                },
                phaseChanged: { [weak self] sid, phase in
                    switch phase {
                    case .reconnecting: self?.lifecycle.mediaReconnecting(sid: sid)
                    case .connected: self?.lifecycle.mediaRecovered(sid: sid)
                    case .idle, .connecting: break
                    }
                },
                hangUp: { [weak self] sid, reason, endedByServer, refusal in
                    await self?.hangUpActive(
                        ifSid: sid, reason: reason, cause: endedByServer ? .endedByServer : .mediaFailure, refusal: refusal)
                })
        }
    }

    /// Reduce arrivals synchronously; only remote-originated effects enter the serial queue.
    public func handle(_ event: CallEvent) {
        elsewhere.apply(event, own: ownBareJID, device: ownJID(), at: Date())
        if case .propose(let media) = event.kind, isFinished(sid: event.sid) {
            if let index = declinedBeforeProposalSids.firstIndex(of: event.sid) {
                declinedBeforeProposalSids.remove(at: index)
                // Only the stream proposal can supply the reject's destination.
                if event.from.bare != ownBareJID, event.from.resource != nil {
                    let epoch = generation
                    enqueue { [weak self] in
                        guard let self, self.generation == epoch else { return }
                        await self.answerDeclined(
                            IncomingCall(from: event.from, sid: event.sid, media: media), epoch: epoch)
                    }
                }
            }
            return
        }
        if fulfillGroupAccept(event) { return }
        if endGroupFromRemote(event) { return }
        let before = state
        switch event.kind {
        case .reject where before.sid != event.sid, .retract where before.sid != event.sid:
            if !recentlyAbortedSids.contains(event.sid) { recentlyAbortedSids.append(event.sid) }
            if recentlyAbortedSids.count > 256 { recentlyAbortedSids.removeFirst() }
        default: break
        }
        let isSelfOriginated = event.from.bare == ownBareJID
        if case .propose = event.kind, !before.isLive, !isSelfOriginated, isLineBusy {
            // The device is on another account's call. No answer goes out:
            // a reject would speak for this account on all its devices, and
            // tell the caller that the two accounts share a device. The
            // call is over here; this account's other devices still ring.
            markFinished(sid: event.sid)
            return
        }
        let next = reduceCallState(before, event, isOwn: isSelfOriginated)
        if next != before {
            exitCause = .remote(own: isSelfOriginated)
            transition(next)
        }
        // The ring is answered only when the reducer took this proceed's
        // sender as the responder; an ignored proceed leaves the timeout running.
        if case .outgoing(let was) = before, was.responder == nil, case .outgoing(let now) = state, now.responder != nil {
            ringTimer?.cancel()
            ringTimer = nil
        }
        guard !isSelfOriginated else { return }
        let epoch = generation
        if case .propose = event.kind, case .incoming(let call) = state, call.sid == event.sid,
            !(before.isIncoming && before.sid == event.sid)
        {
            enqueue { [weak self] in
                // A decline that ran while this effect was queued already answered the proposer.
                guard let self, self.isRinging(sid: event.sid) else { return }
                // A stranger's call is surfaced silently: no automatic reply leaks that this device is online.
                guard await self.port.peerReceivesOurPresence(event.from.bare) else { return }
                guard self.isRinging(sid: event.sid) else { return }
                _ = await self.send(epoch: epoch, error: "call ringing failed") {
                    await self.port.sendCallRinging(to: event.from, sid: event.sid)
                }
            }
        }
        enqueue { [weak self] in
            await self?.remoteEffect(event, before: before, epoch: epoch)
        }
    }

    /// Remembers a call ended on this device, even before it held the slot.
    /// The last 32 distinct session ids survive dismissal and session clear.
    public func markFinished(sid: String) {
        guard !finishedSids.contains(sid) else { return }
        finishedSids.append(sid)
        if finishedSids.count > 32 { finishedSids.removeFirst() }
    }

    public func isFinished(sid: String) -> Bool { finishedSids.contains(sid) }

    /// An early decline waits for the stream proposal to address its reject.
    /// Like finished calls, the last 32 distinct declines survive session clear.
    /// An adopted call uses `end(sid:)` instead.
    public func declinePushedCall(sid: String) -> Bool {
        guard state.sid != sid || !state.isLive else { return false }
        markFinished(sid: sid)
        if let outcome = lifecycle.declinedUnseen(sid: sid) { report(outcome) }
        if !declinedBeforeProposalSids.contains(sid) {
            declinedBeforeProposalSids.append(sid)
            if declinedBeforeProposalSids.count > 32 { declinedBeforeProposalSids.removeFirst() }
        }
        return true
    }

    private func isRinging(sid: String) -> Bool {
        guard case .incoming(let call) = state else { return false }
        return call.sid == sid && !call.isAccepting && !isFinished(sid: sid)
    }

    /// Claim the one slot before the propose send can suspend.
    public func startCall(to peer: BareJID, media: CallMedia) async -> Bool {
        guard !state.isLive, !isLineBusy else { return false }
        cancelTimers()
        let sid = newSid()
        state = .outgoing(OutgoingCall(to: peer, sid: sid, media: media, initiator: ownJID()))
        lastError = nil
        let epoch = generation
        let sent = await port.sendCallPropose(to: peer, sid: sid, media: media)
        guard generation == epoch else { return false }
        if !sent {
            if case .outgoing(let current) = state, current.sid == sid { state = .ended(sid: sid, reason: .error) }
            lastError = "call propose failed"
        }
        if sent { scheduleRingTimeout(sid: sid) }
        return sent
    }

    /// Proceed is claimed before sending so a second Accept cannot answer twice.
    public func acceptIncoming() async -> Bool {
        guard case .incoming(var target) = state, !target.isAccepting else { return false }
        guard !isStreamLost else {
            // The core queues it for a stream that may never come up, and
            // the ring would go with that attempt.
            lastError = "call proceed failed"
            return false
        }
        target.isAccepting = true
        state = .incoming(target)
        let epoch = generation
        // Whoever else asks to answer this call meanwhile shares the outcome.
        let outcome = GroupCallWaiter<Bool>()
        acceptInFlight = (target.sid, outcome)
        let sent = await port.sendCallProceed(to: target.from, sid: target.sid)
        if acceptInFlight?.outcome === outcome { acceptInFlight = nil }
        outcome.resolve(sent && generation == epoch)
        guard generation == epoch else { return false }
        if !sent {
            if case .incoming(var current) = state, current.sid == target.sid {
                current.isAccepting = false
                state = .incoming(current)
                // The ring is back, and its first timer may have come due
                // while the answer was on its way.
                scheduleUnansweredTimeout(sid: current.sid)
            }
            lastError = "call proceed failed"
        }
        if sent { scheduleIncomingTimeout(peer: target.from, sid: target.sid) }
        return sent
    }

    /// An unanswered invitation is rejected to the proposer's full resource.
    public func declineIncoming() async -> Bool {
        guard case .incoming(let target) = state else { return false }
        cancelTimers()
        exitCause = .decline
        state = .idle
        return await answerDeclined(target, epoch: generation)
    }

    /// Clearing a session fences all suspended sends as well as queued effects.
    public func clear() {
        ringTimer?.cancel()
        ringTimer = nil
        sessionTimer?.cancel()
        sessionTimer = nil
        recentlyAbortedSids.removeAll()
        sealedGroupRooms.removeAll()
        outageTask?.cancel()
        outageTask = nil
        isStreamLost = false
        owedEndings = []
        acceptInFlight?.outcome.cancel()
        acceptInFlight = nil
        generation += 1
        groupControl.clear()
        groupCallMixers.removeAll()
        roomsWithoutCallService.removeAll()
        groupPresence.clear()
        elsewhere.clear()
        wait.clear()
        reactions.clear()
        setGroupMarkers(hand: false, muted: false, confirmedMute: false)
        effectTask?.cancel()
        effectTask = nil
        effects.removeAll()
        exitCause = .cleared
        state = .idle
        lastError = nil
    }

    var isMediaConnected: Bool { mediaSession?.isMediaConnected == true }

    func nextGroupSid() -> String { newSid() }

    func setGroupMarkers(hand: Bool? = nil, muted: Bool? = nil, confirmedMute: Bool? = nil) {
        if let hand { isHandRaised = hand }
        if let muted {
            if !muted { clearMuteNotice() }
            isSelfMuteAdvertised = muted
        }
        if let confirmedMute, confirmedSelfMute != confirmedMute { confirmedSelfMute = confirmedMute }
    }

    /// Local teardown claims the slot without erasing the last wire failure.
    func claimHangUp() -> CallState {
        let claimed = state
        cancelTimers()
        exitCause = .hangUp
        state = .idle
        return claimed
    }

    func transition(_ next: CallState) {
        if state != next {
            if (state.isOutgoing && !next.isOutgoing) || (state.isIncoming && !next.isIncoming) {
                cancelTimers()
            }
            lastError = nil
            let previous = state
            state = next
            // A reaction was to the call it was sent in: it does not rise over the next one.
            if previous.sid != next.sid { reactions.clear() }
            // Every way a call starts ringing here bounds the ring: a
            // proposal, a tie-break won, a slot taken over.
            if case .incoming(let call) = next, !call.isAccepting, !(previous.isIncoming && previous.sid == call.sid) {
                scheduleUnansweredTimeout(sid: call.sid)
            }
        }
    }

    /// Every suspension is fenced by the signed-in store's clear generation.
    func send(epoch: Int, error: String, _ operation: () async -> Bool) async -> Bool {
        guard generation == epoch else { return false }
        let sent = await operation()
        guard generation == epoch else { return false }
        if !sent { lastError = error }
        return sent
    }

    func failCall(sid: String, message: String, epoch: Int) {
        guard generation == epoch, state.sid == sid, state.isLive else { return }
        cancelTimers()
        transition(.ended(sid: sid, reason: .error))
        lastError = message
    }

    func reportError(_ message: String, epoch: Int) {
        guard generation == epoch else { return }
        lastError = message
    }

    func cancelTimers() {
        ringTimer?.cancel()
        ringTimer = nil
        sessionTimer?.cancel()
        sessionTimer = nil
    }

    func scheduleRingTimeout(sid: String) {
        // An answered ring is bounded by the session timeout instead.
        guard case .outgoing(let current) = state, current.sid == sid, current.responder == nil else { return }
        ringTimer?.cancel()
        let epoch = generation
        ringTimer = Task { [weak self, ringTimeout] in
            do { try await Task.sleep(for: ringTimeout) } catch { return }
            // A sleep whose deadline already passed returns normally even when cancelled.
            guard !Task.isCancelled, let self, self.generation == epoch,
                case .outgoing(let current) = self.state, current.sid == sid, current.responder == nil
            else { return }
            self.state = .ended(sid: sid, reason: .timeout)
            let sent = await self.port.sendCallRetract(to: current.to, sid: sid)
            guard self.generation == epoch else { return }
            if !sent { self.lastError = "call retract failed" }
        }
    }

    /// A caller who lost their connection never retracts, so a call nobody
    /// answers ends here by itself, a little after the caller's own ring
    /// would have run out. Nobody is told: there is nobody left to tell.
    /// An accepted call is bounded by the session timeout instead.
    func scheduleUnansweredTimeout(sid: String) {
        ringTimer?.cancel()
        let epoch = generation
        ringTimer = Task { [weak self, unansweredTimeout] in
            do { try await Task.sleep(for: unansweredTimeout) } catch { return }
            guard !Task.isCancelled, let self, self.generation == epoch,
                case .incoming(let current) = self.state, current.sid == sid, !current.isAccepting
            else { return }
            self.state = .ended(sid: sid, reason: .missed)
        }
    }

    func scheduleSessionTimeout(peer: JID, sid: String) {
        guard case .outgoing(let current) = state, current.sid == sid else { return }
        sessionTimer?.cancel()
        let epoch = generation
        sessionTimer = Task { [weak self, sessionTimeout] in
            do { try await Task.sleep(for: sessionTimeout) } catch { return }
            guard !Task.isCancelled, let self, self.generation == epoch,
                case .outgoing(let current) = self.state, current.sid == sid
            else { return }
            self.state = .ended(sid: sid, reason: .timeout)
            let outcome = await self.port.sendCallSessionTerminate(to: peer, sid: sid, reason: .timeout)
            guard self.generation == epoch else { return }
            if outcome == .error { self.lastError = "call session terminate failed" }
            // The terminate is an IQ only the answering device sees; the
            // finish tells the peer's other devices the call is over.
            _ = await self.send(epoch: epoch, error: "call finish failed") {
                await self.port.sendCallFinish(to: peer, sid: sid, reason: .timeout)
            }
        }
    }

    func scheduleIncomingTimeout(peer: JID, sid: String) {
        guard state.isIncoming, state.sid == sid else { return }
        sessionTimer?.cancel()
        let epoch = generation
        sessionTimer = Task { [weak self, sessionTimeout] in
            do { try await Task.sleep(for: sessionTimeout) } catch { return }
            guard !Task.isCancelled, let self, self.generation == epoch, self.state.isIncoming, self.state.sid == sid else { return }
            self.state = .ended(sid: sid, reason: .timeout)
            _ = await self.send(epoch: epoch, error: "call finish failed") {
                await self.port.sendCallFinish(to: peer, sid: sid, reason: .timeout)
            }
        }
    }

    func enqueue(_ effect: @escaping @MainActor () async -> Void) {
        effects.append(effect)
        guard effectTask == nil else { return }
        let epoch = generation
        effectTask = Task { [weak self] in
            guard let self else { return }
            while self.generation == epoch, !self.effects.isEmpty {
                let next = self.effects.removeFirst()
                await next()
            }
            if self.generation == epoch { self.effectTask = nil }
        }
    }
}
