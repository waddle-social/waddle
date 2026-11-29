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
    @State private var requestID = UUID()
    @State private var completedRequest: UUID?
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
            PlanningOverview(room: room, workspace: workspace, openError: currentError) {
                requestID = UUID()
            }
                .task(id: canLoadOverview ? requestID : nil) { [requestID] in
                    if canLoadOverview { await loadOverview(requestID) }
                }
                .onChange(of: canLoadOverview) { _, canLoadOverview in
                    if !canLoadOverview { requestID = UUID() }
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

    private var canLoadOverview: Bool {
        scenePhase == .active && session.connection == .online
    }

    private var workspace: PlanningWorkspace? {
        guard canLoadOverview, completedRequest == requestID, currentError == nil else { return nil }
        return session.planning.workspaces[room]
    }

    private var currentError: String? {
        canLoadOverview && completedRequest == requestID ? openError : nil
    }

    private func loadOverview(_ request: UUID) async {
        var errorMessage: String?
        do {
            try await session.openPlanning(room)
        } catch is CancellationError {
            // A newer request owns the shared workspace.
        } catch {
            if session.planning.workspaces[room]?.phase != .failed {
                errorMessage = ActionErrorCopy.message(for: error, fallback: "Couldn't load the event.")
            }
        }
        guard !Task.isCancelled, request == requestID else { return }
        openError = errorMessage
        completedRequest = request

        while !Task.isCancelled {
            do { try await Task.sleep(for: .seconds(20)) } catch { return }
            if request == requestID, session.planning.workspaces[room]?.canAccess == true {
                try? await session.refreshPlanning(room)
            }
        }
    }
}
