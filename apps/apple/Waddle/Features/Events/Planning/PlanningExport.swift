#if os(macOS)
import AppKit
#endif
import SwiftUI
import UniformTypeIdentifiers
import WaddleKit

struct PlanningExport: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let actions: PlanningActions
    @State private var saveFailed = false
    #if os(iOS)
    @State private var isPickingFolder = false
    @State private var folderChoice: CheckedContinuation<URL?, any Error>?
    #endif
    private static let filename = "waddle-event.ics"

    init(room: BareJID, actions: PlanningActions) {
        self.room = room
        self.actions = actions
    }

    var body: some View {
        Button {
            actions.run("Couldn't export the calendar. Try again.") {
                #if os(macOS)
                // The Save panel starts security-scoped access on the confirmed URL.
                var selectedURL: URL?
                defer { selectedURL?.stopAccessingSecurityScopedResource() }
                #endif
                try await session.exportPlanningCalendar(room) {
                    do {
                        guard let destination = try await chooseDestination() else { return nil }
                        #if os(macOS)
                        selectedURL = destination
                        #endif
                        return { text in
                            do { try save(Data(text.utf8), to: destination) }
                            catch { saveFailed = true }
                        }
                    } catch {
                        saveFailed = true
                        return nil
                    }
                }
            }
        } label: {
            Label("Export calendar", systemImage: "arrow.down.to.line")
        }
        .buttonStyle(.huddle())
        #if os(iOS)
        .fileImporter(
            isPresented: $isPickingFolder, allowedContentTypes: [.folder], allowsMultipleSelection: false,
            onCompletion: { result in finishPicking(result.map(\.first)) },
            onCancellation: { finishPicking(.success(nil)) }
        )
        .onDisappear { finishPicking(.success(nil)) }
        #endif
        .alert("Couldn't save the calendar", isPresented: $saveFailed) {
            Button("OK", role: .cancel) {}
        }
    }

    private func chooseDestination() async throws -> URL? {
        #if os(macOS)
        let panel = NSSavePanel()
        panel.allowedContentTypes = [UTType(filenameExtension: "ics") ?? .calendarEvent]
        panel.nameFieldStringValue = Self.filename
        panel.canCreateDirectories = true
        let response: NSApplication.ModalResponse
        if let window = NSApp.keyWindow {
            response = await panel.beginSheetModal(for: window)
        } else {
            response = await panel.begin()
        }
        return response == .OK ? panel.url : nil
        #else
        // The Files picker grants directory access without exporting a source file.
        return try await withCheckedThrowingContinuation { choice in
            folderChoice = choice
            isPickingFolder = true
        }
        #endif
    }

    #if os(iOS)
    private func finishPicking(_ result: Result<URL?, any Error>) {
        let choice = folderChoice
        folderChoice = nil
        isPickingFolder = false
        choice?.resume(with: result)
    }
    #endif

    private func save(_ data: Data, to destination: URL) throws {
        #if os(macOS)
        try data.write(to: destination, options: .atomic)
        #else
        guard destination.startAccessingSecurityScopedResource() else {
            throw CocoaError(.fileWriteNoPermission)
        }
        defer { destination.stopAccessingSecurityScopedResource() }

        let files = FileManager.default
        var file = destination.appendingPathComponent(Self.filename)
        var suffix = 2
        while files.fileExists(atPath: file.path) {
            file = destination.appendingPathComponent("waddle-event \(suffix).ics")
            suffix += 1
        }

        var coordinationError: NSError?
        var writeError: (any Error)?
        NSFileCoordinator().coordinate(writingItemAt: file, options: [], error: &coordinationError) { url in
            do {
                let staging = try files.url(for: .itemReplacementDirectory, in: .userDomainMask,
                                            appropriateFor: url, create: true)
                defer { try? files.removeItem(at: staging) }
                let complete = staging.appendingPathComponent(Self.filename)
                try data.write(to: complete)
                // Moving a complete file also refuses a name claimed since we checked it.
                try files.moveItem(at: complete, to: url)
            } catch {
                writeError = error
            }
        }
        if let error = coordinationError ?? writeError { throw error }
        #endif
    }
}
