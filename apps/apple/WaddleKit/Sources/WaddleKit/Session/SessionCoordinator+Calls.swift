public enum LiveRoomCallJoinResult: Equatable, Sendable {
    case joined
    /// The request became unavailable before it reached the call store.
    case unavailable
    /// The call store owns feedback once it handles an attempt.
    case failed

    public var unavailableMessage: String? {
        self == .unavailable ? CallEndReason.error.summary : nil
    }
}

extension SessionCoordinator {
    /// Eligibility shared by the sidebar and room call controls. The actual
    /// call send also requires the room's self-presence.
    func canRequestGroupCall(in room: BareJID) -> Bool {
        connection == .online && !isStopped && !calls.state.isLive && !calls.isLineBusy
            && !isFenced(room) && !directory.hasLeft(room)
            && !calls.roomsWithoutCallService.contains(room)
            // We have asked already: asking again would only move the wait.
            && !calls.wait.isWaiting(for: room)
    }

    /// A live list can offer Join once the room's own mixer is known.
    func canRequestLiveRoomCall(in room: BareJID) -> Bool {
        canRequestGroupCall(in: room) && calls.groupPresence.hasCall(in: room) && calls.hasGroupCallService(in: room)
    }

    func canJoinLiveRoomCall(in room: BareJID) -> Bool {
        canRequestLiveRoomCall(in: room) && presence.joinedRooms.contains(room)
    }

    func updateRoomCallPresence(_ presence: WirePresence) {
        let room = presence.from.bare
        let wasActive = calls.groupPresence.hasCall(in: room)
        calls.handleGroupPresence(presence)
        guard connection == .online, presence.kind == .available,
            presence.occupant != nil || directory.isRoom(room),
            presence.groupCall?.media != nil, calls.groupPresence.hasCall(in: room)
        else { return }
        if self.presence.joinedRooms.contains(room), let occupant = presence.occupant {
            if occupant.isSelf, occupant.realJID.map({ $0 == calls.ownJID() }) ?? true {
                calls.groupPresence.observeLocalActivityEcho(in: room, wasActive: wasActive)
            } else if !wasActive, !occupant.isSelf, occupant.realJID?.bare != account.jid {
                calls.groupPresence.observeActivityStart(in: room, from: occupant.realJID?.bare)
            }
        }
        calls.prefetchGroupCallMixer(for: room)
    }

    func stopCalls() async {
        if calls.state != .idle || calls.wait.needsConnection {
            await waitForCallTeardown { [calls] in
                async let withdrawn: Void = calls.wait.withdraw()
                if calls.state != .idle { await calls.hangUp() }
                await withdrawn
            }
        }
        // Fence suspended sends before disconnect can suspend too; a late
        // terminate must never send a finish on the next signed-in session.
        calls.clear()
    }

    /// A transport request may ignore cancellation. Race it against a
    /// deadline so sign-out can continue even if the request is still waiting.
    func waitForCallTeardown(_ work: @escaping @MainActor () async -> Void) async {
        let (completed, continuation) = AsyncStream<Void>.makeStream()
        let teardown = Task {
            await work()
            continuation.yield(())
            continuation.finish()
        }
        let deadline = Task { [callTeardownTimeout] in
            do { try await Task.sleep(for: callTeardownTimeout) } catch { return }
            continuation.yield(())
            continuation.finish()
        }
        var iterator = completed.makeAsyncIterator()
        _ = await iterator.next()
        teardown.cancel()
        deadline.cancel()
        continuation.finish()
    }
}

public extension SessionCoordinator {
    /// A room's call is joined by announcing it in the room, so only an
    /// occupant can: the room has let us in, we are online, the one call
    /// slot is free, and the room's own server has not said it has no call
    /// service.
    func canJoinGroupCall(in room: BareJID) -> Bool {
        canRequestGroupCall(in: room) && presence.joinedRooms.contains(room)
    }

    /// Asks `room`'s own server for its call service, so a room without one
    /// stops offering a call. Asked once per session; failures are retried
    /// on the next ask.
    func discoverGroupCallService(in room: BareJID) async {
        guard connection == .online, !isStopped else { return }
        _ = try? await calls.groupCallMixer(for: room)
    }

    /// Starts `room`'s call, or joins the one in progress, under the nick
    /// we hold in that room.
    @discardableResult
    func joinGroupCall(in room: BareJID, video: Bool) async -> Bool {
        await startGroupCall(in: room, video: video, whileAvailable: { true })
    }

    /// Joins from a live call list, with the camera off as in the room banner.
    /// A stale row must not start a new call after the last participant leaves.
    @discardableResult
    func joinLiveRoomCall(in room: BareJID, waitingForOccupancy: Bool = false) async -> LiveRoomCallJoinResult {
        await joinLiveRoomCall(in: room, waitingForOccupancy: waitingForOccupancy, matching: { true })
    }
}

extension SessionCoordinator {
    func joinLiveRoomCall(
        in room: BareJID, waitingForOccupancy: Bool = false, matching announcement: @escaping @MainActor () -> Bool
    ) async -> LiveRoomCallJoinResult {
        let epoch = connectionEpoch
        let stillLive: @MainActor () -> Bool = {
            epoch == self.connectionEpoch && !Task.isCancelled
                && self.calls.groupPresence.hasCall(in: room) && announcement()
        }
        guard canRequestGroupCall(in: room), stillLive() else { return .unavailable }
        // Sidebar activation also opens the conversation. Its room entry may
        // still be in flight when a live marker arrives ahead of self-presence.
        if waitingForOccupancy, !presence.joinedRooms.contains(room) {
            guard await presence.waitForRoomJoin(room) else { return .unavailable }
        }
        guard stillLive(), canJoinGroupCall(in: room) else { return .unavailable }
        await discoverGroupCallService(in: room)
        // Discovery can suspend while the last participant leaves the call.
        guard stillLive(), canJoinLiveRoomCall(in: room) else { return .unavailable }
        return await startGroupCall(in: room, video: false, whileAvailable: stillLive) ? .joined : .failed
    }

    /// The room let us into its call. After a reconnect we may still be on
    /// our way back into the room itself.
    func joinHeldCall(_ call: HeldCall, while isWanted: @escaping @MainActor () -> Bool) async {
        if !presence.joinedRooms.contains(call.room) { _ = await presence.waitForRoomJoin(call.room) }
        guard isWanted() else { return }
        await joinGroupCall(in: call.room, video: call.media.video)
    }

    private func startGroupCall(in room: BareJID, video: Bool, whileAvailable: @escaping @MainActor () -> Bool) async -> Bool {
        guard canJoinGroupCall(in: room) else { return false }
        let nick = presence.selfNicks[room] ?? account.nick
        let observation = threadHistory.roomObservation(in: room)
        let epoch = connectionEpoch
        return await calls.joinGroupCall(
            in: room, media: CallMedia(audio: true, video: video), nick: nick, whileAvailable: whileAvailable
        ) {
            self.connection == .online && self.connectionEpoch == epoch && self.presence.joinedRooms.contains(room)
                && self.threadHistory.roomObservation(in: room) == observation
        }
    }
}
