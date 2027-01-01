import SwiftUI
import WaddleKit

/// The panel as a sheet over a stage that covers a phone's screen: on the
/// stage's own Night ground, half the screen to begin with.
struct CallParticipantsSheet: View {
    let rows: [CallParticipantRow]
    var canResetVolumes = false
    let perform: @MainActor (CallStageAction) -> Void

    var body: some View {
        CallParticipantsPanel(rows: rows, canResetVolumes: canResetVolumes, perform: perform)
            .background(Theme.Colors.seaDeep.ignoresSafeArea())
            .environment(\.huddleGround, Theme.Colors.seaDeep)
            .environment(\.colorScheme, .dark)
            .presentationDetents([.medium, .large])
            .presentationDragIndicator(.visible)
    }
}

/// Who is in the call (web `CallParticipantsPanel` in the call dock): a row
/// per device with whether it is speaking, its hand, microphone and camera,
/// and how loud we play it. Nobody has a volume for themselves.
///
/// Pure: everything it shows is passed in.
struct CallParticipantsPanel: View {
    let rows: [CallParticipantRow]
    var canResetVolumes = false
    let perform: @MainActor (CallStageAction) -> Void

    static let width: CGFloat = 320

    var body: some View {
        VStack(spacing: 0) {
            header
            RoomHostControls()
            Theme.Colors.borderSoft.frame(height: WaddleTokens.BorderWidth.hair)
            ScrollView {
                VStack(spacing: Theme.Spacing.xxs) {
                    ForEach(rows) { row in
                        CallParticipantRowView(row: row) { perform(.setVolume(identity: row.id, gain: $0)) }
                    }
                }
                .padding(WaddleTokens.Spacing.s1Half)
            }
            Theme.Colors.borderSoft.frame(height: WaddleTokens.BorderWidth.hair)
            HStack {
                Button("Reset all", action: { perform(.resetVolumes) })
                    .buttonStyle(.huddle(size: .small))
                    .disabled(!canResetVolumes)
                    .help("Play everyone at their own volume")
                Spacer()
            }
            .padding(Theme.Spacing.m)
        }
        .background(Theme.Colors.surface)
        .clipShape(RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: Theme.Radius.medium, style: .continuous)
                .strokeBorder(Theme.Colors.borderSoft, lineWidth: WaddleTokens.BorderWidth.hair)
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel(Text("Participants"))
    }

    private var header: some View {
        HStack(spacing: Theme.Spacing.s) {
            Text("Participants")
                .huddleText(Theme.Typography.subtitle.sized(WaddleTokens.FontSize.sm))
                .foregroundStyle(Theme.Colors.fg)
                .accessibilityAddTraits(.isHeader)
            Text("\(rows.count)")
                .huddleText(Theme.Typography.label.sized(WaddleTokens.FontSize.xs))
                .monospacedDigit()
                .foregroundStyle(Theme.Colors.fgMuted)
                .padding(.horizontal, WaddleTokens.Spacing.s1Half)
                .background(Capsule().fill(Theme.Colors.surface2))
                .accessibilityLabel(Text(rows.count == 1 ? "1 person" : "\(rows.count) people"))
            Spacer()
            Button(action: { perform(.toggleParticipants) }) {
                Image(systemName: "xmark")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .frame(width: Metrics.close, height: Metrics.close)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityLabel(Text("Close participants"))
            .help("Close participants")
        }
        .padding(.leading, Theme.Spacing.m)
        .padding(.trailing, Theme.Spacing.s)
        .frame(height: Metrics.header)
    }

    private enum Metrics {
        static let header: CGFloat = 48
        static let close: CGFloat = 28
    }
}

/// One device: avatar, name and a dot while it speaks, what it has on, and its volume under the name.
private struct CallParticipantRowView: View {
    let row: CallParticipantRow
    let setVolume: @MainActor (Double) -> Void
    @State private var isHovered = false

    var body: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
            HStack(spacing: WaddleTokens.Spacing.s2Half) {
                CallPersonAvatar(
                    name: row.label, jid: JID(parsing: row.id).flatMap { $0.bare.localpart == nil ? nil : $0.bare },
                    size: Metrics.avatar
                )
                Text(row.label)
                    .huddleText(Theme.Typography.label.sized(WaddleTokens.FontSize.sm))
                    .foregroundStyle(Theme.Colors.fg)
                    .lineLimit(1)
                if row.isViewer {
                    Text("Viewer")
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                }
                if row.isSpeaking {
                    Circle().fill(Theme.Colors.live).frame(width: Theme.Size.liveDot, height: Theme.Size.liveDot)
                }
                Spacer(minLength: Theme.Spacing.s)
                devices
            }
            // Read as one: "linus, speaking, microphone on, camera off".
            .accessibilityElement(children: .ignore)
            .accessibilityLabel(Text(row.spokenLabel))
            if let volume = row.volume {
                CallVolumeSlider(name: row.label, gain: volume, set: setVolume)
                    .padding(.leading, Metrics.avatar + WaddleTokens.Spacing.s2Half)
            }
        }
        .padding(.horizontal, WaddleTokens.Spacing.s2Half)
        .padding(.vertical, Theme.Spacing.s)
        .background(RoundedRectangle(cornerRadius: Theme.Radius.small, style: .continuous).fill(isHovered ? Theme.State.hover : .clear))
        .onHover { isHovered = $0 }
    }

    @ViewBuilder
    private var devices: some View {
        HStack(spacing: WaddleTokens.Spacing.s1Half) {
            if row.isHandRaised {
                Image(systemName: "hand.raised").foregroundStyle(Theme.Colors.goldText)
            }
            if let devices = row.devices {
                Image(systemName: devices.isMicrophoneOn ? "mic" : "mic.slash")
                    .foregroundStyle(devices.isMicrophoneOn ? Theme.Colors.fgMuted : Theme.Colors.dangerText)
                Image(systemName: devices.isCameraOn ? "video" : "video.slash")
            }
        }
        .font(.system(size: Metrics.glyph, weight: .medium))
        .foregroundStyle(Theme.Colors.fgMuted)
    }

    private enum Metrics {
        static let avatar: CGFloat = 28
        static let glyph: CGFloat = 13
    }
}

/// How loud we play one person, from silent to twice their own volume,
/// with a tick at their own volume that a drag settles on (`CallVolume.gain`).
private struct CallVolumeSlider: View {
    let name: String
    let gain: Double
    let set: @MainActor (Double) -> Void

    var body: some View {
        let percent = (gain * 100).rounded()
        HStack(spacing: Theme.Spacing.s) {
            Image(systemName: gain == 0 ? "speaker.slash" : "speaker.wave.2")
                .font(.system(size: 12, weight: .medium))
                .frame(width: Metrics.glyph)
                .accessibilityHidden(true)
            Slider(
                value: Binding(
                    get: { percent },
                    set: { set(CallVolume.gain(forPercent: $0.rounded(), currentGain: gain)) }
                ),
                in: 0...200
            )
            .controlSize(.small)
            .tint(Theme.Colors.action)
            .background {
                // Their own volume, at the middle of the track.
                Theme.Colors.borderStrong.frame(width: WaddleTokens.BorderWidth.hair, height: Metrics.tick)
            }
            .accessibilityLabel(Text("Volume of \(name)"))
            .accessibilityValue(Text(gain == 0 ? "Muted" : "\(Int(percent)) percent"))
            Text("\(Int(percent))%")
                .huddleText(Theme.Typography.caption)
                .monospacedDigit()
                .lineLimit(1)
                .fixedSize()
                .frame(width: Metrics.readout, alignment: .trailing)
                .accessibilityHidden(true)
        }
        .foregroundStyle(Theme.Colors.fgMuted)
    }

    private enum Metrics {
        static let glyph: CGFloat = 16
        static let tick: CGFloat = 14
        static let readout: CGFloat = 40
    }
}

/// A room supplies both the available commands and the removal list.
/// A session change destroys any pending selection, even in the same room.
private struct RoomHostControls: View {
    @Environment(SessionCoordinator.self) private var session: SessionCoordinator?

    var body: some View {
        if let session, session.connection == .online, case .inGroup(let call) = session.calls.state {
            RoomHostActions(session: session, call: call)
                .id(call.sid)
        }
    }
}

struct RoomHostButtons: View {
    let offered: Set<RoomHostCommand>
    let perform: @MainActor (RoomHostCommand) -> Void

    var body: some View {
        ViewThatFits(in: .horizontal) {
            HStack { buttons }
            VStack { buttons }
        }
        .buttonStyle(.huddle(size: .small))
    }

    @ViewBuilder private var buttons: some View {
        if offered.contains(.muteAll) {
            Button("Mute all") { perform(.muteAll) }
        }
        if offered.contains(.remove) {
            Button("Remove from call…") { perform(.remove) }
        }
        if offered.contains(.lock) {
            Button("Lock call") { perform(.lock) }
        }
        if offered.contains(.unlock) {
            Button("Unlock call") { perform(.unlock) }
        }
        if offered.contains(.raiseWaitingRoom) {
            Button("Raise waiting room…") { perform(.raiseWaitingRoom) }
        }
    }
}

private struct RoomHostActions: View {
    let session: SessionCoordinator
    let call: GroupCall
    @State private var offered: Set<RoomHostCommand> = []
    @State private var removal: ExtensionCommandResult?
    @State private var raise: ExtensionCommandResult?
    @State private var busy = false
    @State private var feedback: String?
    @State private var confirmsMute = false

    // Presence only invalidates discovery. Never infer authority from a role.
    private struct Membership: Equatable {
        let role: RoomRole?
        let affiliation: RoomAffiliation?
    }

    private var membership: Membership {
        let occupant = session.presence.selfNicks[call.room].flatMap {
            session.presence.occupant(named: $0, in: call.room)
        }
        return Membership(role: occupant?.role, affiliation: occupant?.affiliation)
    }

    var body: some View {
        VStack(spacing: Theme.Spacing.xs) {
            if !offered.isEmpty {
                RoomHostButtons(offered: offered) { command in
                    if command == .muteAll {
                        confirmsMute = true
                    } else {
                        perform(command)
                    }
                }
                .disabled(busy)
                .confirmationDialog("Mute all non-moderators?", isPresented: $confirmsMute) {
                    Button("Mute all") { perform(.muteAll) }
                }
                .padding(.bottom, Theme.Spacing.s)
            }
            if let feedback {
                Text(feedback)
                    .huddleText(Theme.Typography.caption)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .padding(.horizontal, Theme.Spacing.m)
            }
        }
        .task(id: membership) {
            offered = []
            confirmsMute = false
            let previous = removal
            removal = nil
            if let stage = raise {
                // Another role: what the form offered is no longer ours.
                raise = nil
                _ = try? await session.finishRaise(in: call, stage: stage, level: nil)
            }
            let commands = await session.roomHostCommands(for: call)
            guard !Task.isCancelled else { return }
            offered = commands
            if let previous {
                if commands.contains(.remove) {
                    removal = previous
                } else {
                    _ = try? await session.finishRemoval(in: call, stage: previous, choice: nil)
                }
            }
        }
        .confirmationDialog(
            "Remove from this call only", isPresented: Binding(
                get: { removal != nil }, set: { if !$0 { removal = nil } }
            ), titleVisibility: .visible, presenting: removal
        ) { stage in
            ForEach(stage.removalChoices, id: \.value) { choice in
                Button(choice.label ?? "", role: .destructive) {
                    perform(.remove, stage: stage, choice: choice)
                }
            }
            Button("Cancel", role: .cancel) { perform(.remove, stage: stage) }
        } message: { _ in
            Text("They can still chat in this room and join future calls.")
        }
        .confirmationDialog(
            "Raise the waiting room", isPresented: Binding(
                get: { raise != nil }, set: { if !$0 { raise = nil } }
            ), titleVisibility: .visible, presenting: raise
        ) { stage in
            ForEach(stage.raiseChoices, id: \.self) { level in
                Button(level.title) { finish(stage, raisingTo: level) }
            }
            Button("Cancel", role: .cancel) { finish(stage, raisingTo: nil) }
        } message: { stage in
            Text(
                (["For this call only. It can’t be lowered again until the call ends."]
                    + stage.raiseChoices.map { "\($0.title): \($0.hint)" }).joined(separator: "\n\n"))
        }
    }

    private func finish(_ stage: ExtensionCommandResult, raisingTo level: WaitingRoomLevel?) {
        run {
            let result = try await session.finishRaise(in: call, stage: stage, level: level)
            guard session.calls.state == .inGroup(call), let level else { return }
            guard result.status == .completed else { throw PortError.rejected }
            feedback = "Waiting room raised to \(level.title) for this call."
            // The room may now offer only what is higher still, or nothing.
            offered = await session.roomHostCommands(for: call)
        }
    }

    private func perform(
        _ command: RoomHostCommand, stage: ExtensionCommandResult? = nil, choice: ExtensionFieldOption? = nil
    ) {
        run {
            let result: ExtensionCommandResult
            if let stage {
                result = try await session.finishRemoval(in: call, stage: stage, choice: choice)
            } else {
                result = try await session.startRoomHostCommand(command, in: call)
            }
            guard session.calls.state == .inGroup(call) else { return }
            if command == .lock || command == .unlock {
                offered = []
                feedback = result.notes.first?.text ?? "Done"
                offered = await session.roomHostCommands(for: call)
            } else if command == .raiseWaitingRoom {
                if offered.contains(.raiseWaitingRoom), !result.raiseChoices.isEmpty {
                    raise = result
                } else {
                    _ = try? await session.finishRaise(in: call, stage: result, level: nil)
                    // Otherwise our role changed meanwhile, and what is offered is being asked again.
                    if result.raiseChoices.isEmpty { throw RaiseRefusal.notOffered }
                }
            } else if command == .remove, result.awaitsAction, !result.removalChoices.isEmpty {
                if offered.contains(.remove) {
                    removal = result
                } else {
                    _ = try? await session.finishRemoval(in: call, stage: result, choice: nil)
                }
            } else if result.status != .canceled {
                feedback = result.notes.first?.text ?? (result.status == .completed ? "Done" : "No one available to remove.")
            }
        }
    }

    /// One action at a time; a failure says why and asks again what is offered.
    private func run(_ action: @escaping @MainActor () async throws -> Void) {
        guard !busy else { return }
        feedback = nil
        busy = true
        Task {
            defer { busy = false }
            do {
                try await action()
            } catch {
                offered = await session.roomHostCommands(for: call)
                feedback = Self.explanation(of: error)
            }
        }
    }

    private static func explanation(of error: Error) -> String {
        switch error {
        case let refusal as RoomHostRefusal: refusal.reason
        case RaiseRefusal.alreadyHigher: "Another moderator has raised it higher already."
        case RaiseRefusal.notOffered: "The waiting room can’t be raised for this call any more."
        default: "Couldn’t complete that action. Check your connection and moderator access."
        }
    }
}
