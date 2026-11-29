import SwiftUI
import WaddleKit
#if os(iOS)
import UIKit
#endif

struct PlanningDestination: Identifiable {
    let room: BareJID
    var id: BareJID { room }
}

struct PlanningSheet: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @State private var room: BareJID?
    @State private var openError: String?
    var onOpenChat: () -> Void = {}

    init(room: BareJID? = nil, onOpenChat: @escaping () -> Void = {}) {
        _room = State(initialValue: room)
        self.onOpenChat = onOpenChat
    }

    static var isAvailable: Bool {
        #if os(iOS)
        UIDevice.current.userInterfaceIdiom == .pad
        #else
        true
        #endif
    }

    var body: some View {
        NavigationStack {
            Group {
                if let room {
                    PlanningOverview(
                        room: room, workspace: session.planning.workspaces[room], onOpenChat: openChat,
                        openError: openError
                    )
                    .id(room)
                    .task(id: session.connection == .online) {
                        guard session.connection == .online else { return }
                        openError = nil
                        do {
                            try await session.openPlanning(room)
                        } catch {
                            guard !Task.isCancelled else { return }
                            if session.planning.workspaces[room] == nil {
                                openError = ActionErrorCopy.message(for: error, fallback: "Couldn't load the event.")
                            }
                        }
                        while !Task.isCancelled {
                            do { try await Task.sleep(for: .seconds(20)) } catch { return }
                            if scenePhase == .active, session.planning.workspaces[room]?.canAccess == true {
                                try? await session.refreshPlanning(room)
                            }
                        }
                    }
                } else {
                    PlanningAccess { room = $0 }
                }
            }
            .background(Theme.Colors.bg)
            .navigationTitle(room == nil ? "Event planning" : "Overview")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
            .toolbar {
                if room != nil {
                    ToolbarItem(placement: .automatic) {
                        Button {
                            room = nil
                        } label: {
                            Label("Planning spaces", systemImage: "chevron.left")
                        }
                    }
                }
                ToolbarItem(placement: .cancellationAction) {
                    Button("Done") { dismiss() }
                }
            }
        }
        #if os(macOS)
        .frame(width: 560, height: 700)
        #endif
    }

    private func openChat(_ conversation: ConversationID) {
        navigation.open(conversation, returningTo: .calendar)
        dismiss()
        onOpenChat()
    }
}
