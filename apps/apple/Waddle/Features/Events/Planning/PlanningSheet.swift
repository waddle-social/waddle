import SwiftUI
import WaddleKit
#if os(iOS)
import UIKit
#endif

struct PlanningSheet: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.dismiss) private var dismiss
    @Environment(\.scenePhase) private var scenePhase
    @State private var openError: String?
    @State private var hasRequestedOverview = false
    let room: BareJID

    init(room: BareJID) {
        self.room = room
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
            PlanningOverview(room: room, workspace: workspace, openError: openError, onRetry: requestOverview)
                .task(id: session.connection == .online) {
                    hasRequestedOverview = false
                    if session.connection == .online { await loadOverview() }
                }
                .navigationTitle("Overview")
                #if os(iOS)
                .navigationBarTitleDisplayMode(.inline)
                #endif
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button("Done") { dismiss() }
                    }
                }
        }
        #if os(macOS)
        .frame(width: 560, height: 700)
        #endif
    }

    private var workspace: PlanningWorkspace? {
        guard hasRequestedOverview, session.connection == .online, openError == nil else { return nil }
        return session.planning.workspaces[room]
    }

    private func requestOverview() async throws {
        hasRequestedOverview = false
        openError = nil
        defer {
            if !Task.isCancelled { hasRequestedOverview = true }
        }
        do {
            try await session.openPlanning(room)
        } catch {
            if !Task.isCancelled, session.planning.workspaces[room]?.phase != .failed {
                openError = ActionErrorCopy.message(for: error, fallback: "Couldn't load the event.")
            }
            throw error
        }
    }

    private func loadOverview() async {
        try? await requestOverview()
        while !Task.isCancelled {
            do { try await Task.sleep(for: .seconds(20)) } catch { return }
            if scenePhase == .active, session.planning.workspaces[room]?.canAccess == true {
                try? await session.refreshPlanning(room)
            }
        }
    }
}
