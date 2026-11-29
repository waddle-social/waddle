import SwiftUI
import WaddleKit

struct PlanningAccess: View {
    @Environment(SessionCoordinator.self) private var session
    let onOpen: (BareJID) -> Void
    @State private var title = ""
    @State private var address = ""
    @State private var isCreating = false
    @State private var actions = PlanningActions()
    @State private var loadError: String?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: Theme.Spacing.l) {
                header
                if isCreating { createForm }
                if !session.planning.invitations.isEmpty { invitations }
                if !session.planning.bookmarks.isEmpty { bookmarks }
                openForm
                PlanningActionNotice(message: actions.errorMessage ?? loadError)
            }
            .padding(Theme.Spacing.l)
            .disabled(actions.isBusy)
        }
        .task(id: session.connection == .online) {
            if session.connection == .online { await refresh() }
        }
        .onDisappear(perform: actions.cancel)
    }

    private var header: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            Text("Events & trips")
                .huddleText(Theme.Typography.title)
                .foregroundStyle(Theme.Colors.fg)
                .accessibilityAddTraits(.isHeader)
            Text("Only invited members can read the planning space.")
                .huddleText(Theme.Typography.body)
                .foregroundStyle(Theme.Colors.fgMuted)
            HStack(spacing: Theme.Spacing.s) {
                Button {
                    isCreating = true
                } label: {
                    Label("Plan an event", systemImage: "plus")
                }
                .buttonStyle(.huddle(.primary))
                .disabled(isCreating)
                Button {
                    Task { await refresh() }
                } label: {
                    Label("Refresh", systemImage: "arrow.clockwise")
                }
                .buttonStyle(.huddle())
            }
        }
    }

    private var createForm: some View {
        HuddleCard {
            FormSectionHeader("Plan an event")
            TextField("Event title", text: $title)
                .huddleField()
                .onSubmit(create)
            HStack(spacing: Theme.Spacing.s) {
                Button(actions.isBusy ? "Creating…" : "Create planning space", action: create)
                    .buttonStyle(.huddle(.primary))
                    .disabled(title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                Button("Cancel") { isCreating = false }
                    .buttonStyle(.huddle())
            }
        }
    }

    private var invitations: some View {
        HuddleCard {
            FormSectionHeader("Invitations")
            ForEach(session.planning.invitations, id: \.room) { invitation in
                VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                    Text(invitation.room.description)
                        .huddleText(Theme.Typography.body)
                        .foregroundStyle(Theme.Colors.fg)
                    Text("Invited by \(invitation.inviter.bare.description)")
                        .huddleText(Theme.Typography.caption)
                        .foregroundStyle(Theme.Colors.fgMuted)
                    Button("Open invited event") {
                        actions.run("Couldn't open the invited event. Try again.") {
                            let room = try await session.acceptPlanningInvitation(invitation)
                            try Task.checkCancellation()
                            onOpen(room)
                        }
                    }
                    .buttonStyle(.huddle(size: .small))
                }
            }
        }
    }

    private var bookmarks: some View {
        HuddleCard {
            FormSectionHeader("Your event planning spaces")
            ForEach(session.planning.bookmarks, id: \.room) { bookmark in
                Button {
                    onOpen(bookmark.room)
                } label: {
                    Label(bookmark.name ?? "Event planning", systemImage: "calendar")
                }
                .buttonStyle(.huddle())
                .help(bookmark.room.description)
            }
        }
    }

    private var openForm: some View {
        HuddleCard {
            FormSectionHeader("Open an invited event")
            TextField("Event address", text: $address, prompt: Text("event-…@muc.example.com"))
                .huddleField()
                .onSubmit(open)
            Button("Open", action: open)
                .buttonStyle(.huddle())
                .disabled(address.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
        }
    }

    private func create() {
        guard !title.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        actions.run("Couldn't create the planning space. Try again.") {
            let room = try await session.createPlanningSpace(named: title)
            try Task.checkCancellation()
            onOpen(room)
        }
    }

    private func open() {
        guard !address.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        actions.run("Couldn't open that event. Check the address and try again.") {
            let room = try await session.openPlanning(address: address)
            try Task.checkCancellation()
            onOpen(room)
        }
    }

    private func refresh() async {
        loadError = nil
        do {
            try await session.refreshPlanningBookmarks()
        } catch {
            if !Task.isCancelled {
                loadError = ActionErrorCopy.message(for: error, fallback: "Couldn't load saved events. Try again.")
            }
        }
    }
}
