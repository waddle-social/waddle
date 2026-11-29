import SwiftUI
import WaddleKit

/// Creates a room with a name and an optional description.
struct NewChannelSheet: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.dismiss) private var dismiss
    @State private var name = ""
    @State private var summary = ""
    @State private var isCreating = false
    @State private var errorMessage: String?
    @FocusState private var isNameFocused: Bool

    private let destination: RoomCreationDestination

    init(space: Space? = nil) {
        destination = space.map(RoomCreationDestination.space) ?? .standalone
    }

    var body: some View {
        NavigationStack {
            form
                .huddleForm()
                .disabled(isCreating)
                .navigationTitle("New room")
                .toolbar { sheetToolbar }
        }
        .interactiveDismissDisabled(isCreating)
        .onAppear { isNameFocused = true }
        .newChannelSheetFrame()
    }

    private var form: some View {
        Form {
            Section {
                TextField("Name", text: $name, prompt: Text("e.g. design reviews"))
                    .focused($isNameFocused)
                    .onSubmit { create() }
                    .huddleField()
                TextField("Description", text: $summary, prompt: Text("What is it about? (optional)"), axis: .vertical)
                    .lineLimit(2...4)
                    .huddleField()
            } footer: {
                destinationFooter
            }
            if let errorMessage {
                Section {
                    Label(errorMessage, systemImage: "exclamationmark.triangle")
                        .foregroundStyle(Theme.Colors.dangerText)
                }
            }
        }
    }

    @ViewBuilder
    private var destinationFooter: some View {
        switch destination {
        case .standalone:
            ChannelAddressPreview(name: name)
        case let .space(space):
            FormSectionFooter("This room will appear in \(space.name).")
        }
    }

    @ToolbarContentBuilder
    private var sheetToolbar: some ToolbarContent {
        ToolbarItem(placement: .cancellationAction) {
            Button("Cancel") { dismiss() }
                .disabled(isCreating)
        }
        ToolbarItem(placement: .confirmationAction) {
            if isCreating {
                ProgressView()
                    .controlSize(.small)
            } else {
                Button("Create") { create() }
                    .disabled(!canCreate)
            }
        }
    }

    private var canCreate: Bool {
        session.canCreateRooms && destination.acceptsName(name)
    }

    private func create() {
        guard canCreate, !isCreating else { return }
        let trimmedSummary = summary.trimmingCharacters(in: .whitespacesAndNewlines)
        let channelName = name
        isCreating = true
        errorMessage = nil
        Task {
            do {
                let description = trimmedSummary.isEmpty ? nil : trimmedSummary
                let conversation = try await destination.create(name: channelName, summary: description, using: session)
                navigation.open(conversation)
                dismiss()
            } catch {
                errorMessage = ActionErrorCopy.message(for: error, fallback: "Couldn't create the room. Try again.")
                isCreating = false
            }
        }
    }
}

/// "#slug" preview of the address a channel name produces.
private struct ChannelAddressPreview: View {
    let name: String

    var body: some View {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        if let slug = RoomLocalpart.make(from: trimmed) {
            HStack(spacing: Theme.Spacing.xs) {
                FormSectionFooter("Address")
                Text("#\(slug)")
                    .font(.footnote.monospaced())
                    .foregroundStyle(Theme.Colors.fg)
            }
            .accessibilityElement(children: .combine)
        } else if trimmed.isEmpty {
            FormSectionFooter("The name becomes the room's address, like #design-reviews.")
        } else {
            Text("Use at least one letter or number.")
                .huddleText(Theme.Typography.caption)
                .foregroundStyle(Theme.Colors.dangerText)
        }
    }
}

private extension View {
    func newChannelSheetFrame() -> some View {
        #if os(macOS)
        return self.frame(minWidth: 420, idealWidth: 460, minHeight: 280)
        #else
        return self
        #endif
    }
}
