/// XEP-0050 nodes understood by this client. Only nodes offered by the
/// active room are surfaced, irrespective of the member's cached role.
public enum RoomHostCommand: String, Sendable {
    case muteAll = "urn:waddle:call:mute-all:0"
    case remove = "urn:waddle:call:remove:0"
    case lock = "urn:waddle:call:lock:0"
    case unlock = "urn:waddle:call:unlock:0"
    /// Raises who waits, for this call only.
    case raiseWaitingRoom = "urn:waddle:call:waiting-room:0"

    private var title: String {
        switch self {
        case .muteAll: "Mute all"
        case .remove: "Remove from call"
        case .lock: "Lock call"
        case .unlock: "Unlock call"
        case .raiseWaitingRoom: "Raise the waiting room"
        }
    }

    func command(in room: BareJID) -> ExtensionCommand {
        ExtensionCommand(
            serviceJID: room.description, node: rawValue, name: title,
            scope: .channel, composerPrefix: nil, inlineField: nil, composerExecute: false
        )
    }
}

/// The room refused a host command and said why, in words for its host: an
/// account of another community learns here that its standing no longer counts.
public struct RoomHostRefusal: Error, Equatable, Sendable {
    public let reason: String

    public init(reason: String) {
        self.reason = reason
    }
}

/// Why the room did not raise who waits for a call.
public enum RaiseRefusal: Error, Equatable, Sendable {
    /// Another moderator raised it above the level asked for.
    case alreadyHigher
    /// The call ended, or nothing above the level in force is left.
    case notOffered
}

extension SessionCoordinator {
    public func roomHostCommands(for call: GroupCall) async -> Set<RoomHostCommand> {
        (try? await offeredHostCommands(for: call)) ?? []
    }

    private func offeredHostCommands(for call: GroupCall) async throws(RoomHostRefusal) -> Set<RoomHostCommand> {
        let epoch = connectionEpoch
        func isCurrent() -> Bool {
            !Task.isCancelled && epoch == connectionEpoch && connection == .online && calls.state == .inGroup(call)
        }
        // Only discovery is repeatable. A refusal or an empty list is final.
        for delay in [0, 500, 1_000] {
            if delay > 0 { try? await Task.sleep(for: .milliseconds(delay)) }
            guard isCurrent() else { return [] }
            do {
                let nodes = try await port.roomCallCommands(call.room)
                guard isCurrent() else { return [] }
                var offered = Set(nodes.compactMap(RoomHostCommand.init(rawValue:)))
                if offered.contains(.lock), offered.contains(.unlock) {
                    offered.subtract([.lock, .unlock])
                }
                return offered
            } catch PortError.timeout, PortError.notConnected {
                continue
            } catch let refusal as RoomHostRefusal {
                throw refusal
            } catch {
                return []
            }
        }
        return []
    }
}

public extension ExtensionCommandResult {
    /// Labels are for display only. The value ties the choice to the
    /// participant the server listed in this exact session.
    var removalChoices: [ExtensionFieldOption] {
        guard actions.contains(.complete), let form = pendingForm, form.blockedField == nil,
              let field = form.field("participant"), field.type == .listSingle else { return [] }
        return field.options.filter { !$0.value.isEmpty && $0.label?.isEmpty == false }
    }
}

public extension ExtensionCommandResult {
    /// The levels the room offers for this call, all above the one in force.
    var raiseChoices: [WaitingRoomLevel] {
        guard actions.contains(.complete), let form = pendingForm, form.blockedField == nil,
              let field = form.field("level"), field.type == .listSingle else { return [] }
        return WaitingRoomLevel.allCases.filter { level in field.options.contains { $0.value == level.rawValue } }
    }
}

extension SessionCoordinator {
    /// Raises the call to `level`, or gives the form back when nil. The
    /// form names the call, so a raise never lands on a later one.
    public func finishRaise(
        in call: GroupCall, stage: ExtensionCommandResult, level: WaitingRoomLevel?
    ) async throws -> ExtensionCommandResult {
        let command = RoomHostCommand.raiseWaitingRoom.command(in: call.room)
        guard let level else {
            return try await submitExtensionCommand(command, continuing: stage, action: .cancel, room: nil)
        }
        guard calls.state == .inGroup(call), stage.raiseChoices.contains(level) else { throw PortError.rejected }
        var submission = stage
        submission.form = stage.form?.setting([level.rawValue], for: "level")
        do {
            return try await submitExtensionCommand(command, continuing: submission, action: .complete, room: nil)
        } catch RaiseRefusal.alreadyHigher {
            // The room keeps the form open for another level: give it back.
            _ = try? await submitExtensionCommand(command, continuing: stage, action: .cancel, room: nil)
            throw RaiseRefusal.alreadyHigher
        }
    }

    public func startRoomHostCommand(_ command: RoomHostCommand, in call: GroupCall) async throws -> ExtensionCommandResult {
        guard try await offeredHostCommands(for: call).contains(command) else {
            if command == .raiseWaitingRoom { throw RaiseRefusal.notOffered }
            throw PortError.rejected
        }
        let epoch = connectionEpoch
        let stage = try await runExtensionCommand(command.command(in: call.room), room: nil)
        guard !Task.isCancelled, epoch == connectionEpoch, calls.state == .inGroup(call) else { throw PortError.notConnected }
        if (command == .lock || command == .unlock), stage.status != .completed {
            throw PortError.rejected
        }
        return stage
    }

    public func finishRemoval(
        in call: GroupCall, stage: ExtensionCommandResult, choice: ExtensionFieldOption?
    ) async throws -> ExtensionCommandResult {
        guard calls.state == .inGroup(call), stage.awaitsAction else { throw PortError.rejected }
        var submission = stage
        if let choice {
            guard stage.removalChoices.contains(choice) else { throw PortError.invalidRequest }
            do {
                guard try await offeredHostCommands(for: call).contains(.remove) else { throw PortError.rejected }
            } catch {
                if !Task.isCancelled, calls.state == .inGroup(call) {
                    _ = try? await submitExtensionCommand(
                        RoomHostCommand.remove.command(in: call.room), continuing: stage, action: .cancel, room: nil
                    )
                }
                throw error
            }
            submission.form = stage.form?.setting([choice.value], for: "participant")
        }
        return try await submitExtensionCommand(
            RoomHostCommand.remove.command(in: call.room), continuing: submission,
            action: choice == nil ? .cancel : .complete, room: nil
        )
    }
}

/// Service notices are explanatory only. Media and Jingle events
/// still own teardown, including when the SFU closes the room first.
public struct CallServiceNotice: Hashable, Sendable {
    var isPersonalRoomNotice: Bool {
        !isBroadcast && (code == "removed-by-moderator" || code == "muted-by-moderator")
    }

    // A direct call ends at the initiator's domain. This remains a service
    // message even after the call slot has been dismissed or replaced.
    var isDirectEndNotice: Bool {
        guard !isBroadcast, to.resource != nil, from.localpart == nil,
              let initiator, initiator.localpart != nil, from.domain == initiator.domain,
              let sid, !sid.isEmpty else { return false }
        return code == "call-ended-by-owner" || code == "call-ended-by-operator"
    }

    let code: String
    let from: BareJID
    let to: JID
    let isBroadcast: Bool
    let text: String
    let initiator: BareJID?
    let sid: String?
    /// Who waits to be let in, or stopped waiting.
    let account: BareJID?

    public init(
        code: String, from: BareJID, to: JID, isBroadcast: Bool, text: String,
        initiator: BareJID? = nil, sid: String? = nil, account: BareJID? = nil
    ) {
        self.initiator = initiator
        self.sid = sid
        self.account = account
        self.code = code
        self.from = from
        self.to = to
        self.isBroadcast = isBroadcast
        self.text = text
    }
}
