import Foundation
import WaddleKit

/// XEP-0050 extension commands of the server's extension service.
extension FFIXmppPort {
    func roomCallCommands(_ room: BareJID) async throws -> [String] {
        do {
            return try await client.roomCallCommands(roomJid: room.description)
        } catch WaddleError.Transport {
            throw PortError.notConnected
        } catch WaddleError.Stanza(condition: "remote-server-timeout", text: _) {
            throw PortError.timeout
        } catch {
            throw Self.hostRefusal(error) ?? FFIOutbound.portError(error)
        }
    }

    /// The reason the room gave a host it refused.
    private static func hostRefusal(_ error: Error) -> RoomHostRefusal? {
        guard case let WaddleError.Stanza(condition: "forbidden", text: text) = error,
              let text, !text.isEmpty else { return nil }
        return RoomHostRefusal(reason: text)
    }

    /// Runs `body`, and for a command that hosts a call keeps the reason of a
    /// refusal.
    private func running<Value>(
        _ command: ExtensionCommand, _ body: () async throws -> Value
    ) async throws -> Value {
        do {
            return try await body()
        } catch {
            throw Self.commandError(error, node: command.node)
        }
    }

    static func commandError(_ error: Error, node: String) -> Error {
        let isAnswer = WaitAnswer(rawValue: node) != nil
        let host = RoomHostCommand(rawValue: node)
        if case let WaddleError.Stanza(condition: condition, text: _) = error {
            switch condition {
            case "item-not-found" where isAnswer: return NotWaiting()
            case "item-not-found" where host == .raiseWaitingRoom: return RaiseRefusal.notOffered
            case "not-acceptable" where host == .raiseWaitingRoom: return RaiseRefusal.alreadyHigher
            default: break
            }
        }
        if isAnswer || host != nil, let refusal = hostRefusal(error) { return refusal }
        return FFIOutbound.portError(error)
    }

    func discoverExtensionCommands() async throws -> [ExtensionCommand] {
        let commands = try await mappingPortErrors { try await client.discoverExtensionCommands() }
        return commands.map(FFIInbound.extensionCommand)
    }

    func invokeExtensionCommand(_ command: ExtensionCommand, room: BareJID?) async throws -> ExtensionCommandResult {
        let result = try await running(command) {
            try await client.invokeExtensionCommand(
                serviceJid: command.serviceJID,
                node: command.node,
                roomJid: room?.description
            )
        }
        return FFIInbound.extensionCommandResult(result)
    }

    func submitExtensionCommandForm(
        _ command: ExtensionCommand,
        sessionID: String?,
        values: [ExtensionFormValue],
        action: ExtensionCommandAction,
        room: BareJID?
    ) async throws -> ExtensionCommandResult {
        let result = try await running(command) {
            try await client.submitExtensionCommandForm(
                serviceJid: command.serviceJID,
                node: command.node,
                sessionId: sessionID,
                fields: values.map(FFIOutbound.extensionFormField),
                action: FFIOutbound.adhocAction(action),
                roomJid: room?.description
            )
        }
        return FFIInbound.extensionCommandResult(result)
    }
}

extension FFIInbound {
    static func extensionCommand(_ command: WaddleExtensionCommand) -> ExtensionCommand {
        ExtensionCommand(
            serviceJID: command.serviceJid,
            node: command.node,
            name: command.name,
            scope: extensionCommandScope(command.scope),
            composerPrefix: command.composerPrefix,
            inlineField: command.inlineField,
            composerExecute: command.composerExecute
        )
    }

    static func extensionCommandResult(_ result: WaddleExtensionCommandResult) -> ExtensionCommandResult {
        ExtensionCommandResult(
            status: adhocStatus(result.status),
            sessionID: result.sessionId,
            actions: result.actions.map(adhocAction),
            form: result.form.map(extensionCommandForm),
            notes: result.notes.map(extensionCommandNote)
        )
    }

    private static func extensionCommandForm(_ form: WaddleExtensionCommandForm) -> ExtensionCommandForm {
        ExtensionCommandForm(
            title: form.title,
            instructions: form.instructions,
            fields: form.fields.map(extensionCommandField)
        )
    }

    private static func extensionCommandField(_ field: WaddleExtensionCommandFormField) -> ExtensionCommandField {
        ExtensionCommandField(
            variable: field.`var`,
            label: field.label,
            type: extensionFieldType(field.fieldType),
            required: field.required,
            blocked: field.blocked,
            options: field.options.map { ExtensionFieldOption(label: $0.label, value: $0.value) },
            values: field.values
        )
    }

    private static func extensionCommandNote(_ note: WaddleExtensionCommandNote) -> ExtensionCommandNote {
        ExtensionCommandNote(type: extensionNoteType(note.noteType), text: note.value)
    }

    private static func extensionCommandScope(_ scope: WaddleExtensionCommandScope) -> ExtensionCommandScope {
        switch scope {
        case .global: return .global
        case .channel: return .channel
        }
    }

    private static func adhocStatus(_ status: WaddleAdhocStatus) -> ExtensionCommandStatus {
        switch status {
        case .executing: return .executing
        case .completed: return .completed
        case .canceled: return .canceled
        }
    }

    private static func adhocAction(_ action: WaddleAdhocAction) -> ExtensionCommandAction {
        switch action {
        case .execute: return .execute
        case .cancel: return .cancel
        case .next: return .next
        case .prev: return .prev
        case .complete: return .complete
        }
    }

    private static func extensionFieldType(_ type: WaddleExtensionFieldType) -> ExtensionFieldType {
        switch type {
        case .boolean: return .boolean
        case .fixed: return .fixed
        case .hidden: return .hidden
        case .jidMulti: return .jidMulti
        case .jidSingle: return .jidSingle
        case .listMulti: return .listMulti
        case .listSingle: return .listSingle
        case .textMulti: return .textMulti
        case .textPrivate: return .textPrivate
        case .textSingle: return .textSingle
        }
    }

    private static func extensionNoteType(_ type: WaddleExtensionNoteType) -> ExtensionCommandNoteType {
        switch type {
        case .info: return .info
        case .warn: return .warn
        case .error: return .error
        }
    }
}

extension FFIOutbound {
    static func extensionFormField(_ value: ExtensionFormValue) -> WaddleExtensionFormField {
        WaddleExtensionFormField(`var`: value.variable, values: value.values)
    }

    static func adhocAction(_ action: ExtensionCommandAction) -> WaddleAdhocAction {
        switch action {
        case .execute: return .execute
        case .cancel: return .cancel
        case .next: return .next
        case .prev: return .prev
        case .complete: return .complete
        }
    }
}
