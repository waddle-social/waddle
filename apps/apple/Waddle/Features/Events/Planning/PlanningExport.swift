import SwiftUI
import UniformTypeIdentifiers
import WaddleKit

struct PlanningExport: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let actions: PlanningActions
    @State private var document: PlanningCalendarDocument?
    @State private var isExporting = false
    @State private var saveFailed = false

    init(room: BareJID, actions: PlanningActions) {
        self.room = room
        self.actions = actions
    }

    var body: some View {
        Button {
            actions.run("Add a date to the event or an itinerary entry before exporting.") {
                document = PlanningCalendarDocument(text: try await session.exportPlanningCalendar(room))
                isExporting = true
            }
        } label: {
            Label("Export calendar", systemImage: "arrow.down.to.line")
        }
        .buttonStyle(.huddle())
        .fileExporter(
            isPresented: $isExporting, document: document,
            contentType: PlanningCalendarDocument.contentType, defaultFilename: "waddle-event.ics"
        ) { result in
            document = nil
            if case .failure = result { saveFailed = true }
        }
        .onChange(of: isExporting) { _, exporting in
            if !exporting { document = nil }
        }
        .alert("Couldn't save the calendar", isPresented: $saveFailed) {
            Button("OK", role: .cancel) {}
        }
    }
}

private struct PlanningCalendarDocument: FileDocument {
    static let contentType = UTType(filenameExtension: "ics") ?? .calendarEvent
    static var readableContentTypes: [UTType] { [contentType] }
    let data: Data

    init(text: String) {
        data = Data(text.utf8)
    }

    init(configuration: ReadConfiguration) throws {
        guard let data = configuration.file.regularFileContents else {
            throw CocoaError(.fileReadCorruptFile)
        }
        self.data = data
    }

    func fileWrapper(configuration: WriteConfiguration) throws -> FileWrapper {
        FileWrapper(regularFileWithContents: data)
    }
}
