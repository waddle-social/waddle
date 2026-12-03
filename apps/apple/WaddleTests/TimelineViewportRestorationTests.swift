#if os(macOS)
import AppKit
import SwiftUI
import XCTest
@testable import Waddle
@testable import WaddleKit

@MainActor
final class TimelineViewportRestorationTests: XCTestCase {
    func testPartlyHiddenRowKeepsItsSignedTop() async throws {
        try await checkRestoration(height: .short)
    }

    func testViewportHeightRowUsesTheNextVisibleRow() async throws {
        try await checkRestoration(height: .equal)
    }

    func testRowTallerThanViewportKeepsItsSignedTop() async throws {
        try await checkRestoration(height: .tall)
    }

    private func checkRestoration(height: AnchorHeight) async throws {
        for newestFirst in [false, true] {
            try await checkRestoration(height: height, newestFirst: newestFirst, legacy: false)
            if #available(macOS 15.0, *) {
                try await checkRestoration(height: height, newestFirst: newestFirst, legacy: true)
            }
        }
    }

    private func checkRestoration(height: AnchorHeight, newestFirst: Bool, legacy: Bool) async throws {
        let fixture = RestorationFixture(newestFirst: newestFirst)
        let size = CGSize(width: 320, height: 280)
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        let controller = NSHostingController(rootView: RestorationContent(
            fixture: fixture, height: height, legacy: legacy
        ).frame(width: size.width, height: size.height))
        window.contentViewController = controller
        window.setContentSize(size)
        placeOffScreen(window)
        defer { HostedSplitShell.close(window) }

        let view = controller.view
        let order = newestFirst ? "social" : "chat"
        let path = legacy ? "legacy" : "default"
        let context = "\(height), \(order), \(path)"
        let anchorID = fixture.anchorID
        try await waitForHostedCondition("The \(context) scroll view is ready") {
            _ = try? drawHostedView(view)
            return !fixture.measurements.rows.isEmpty
        }
        fixture.shouldPosition = true
        try await waitForHostedCondition("The \(context) row \(anchorID) is aligned to the viewport top") {
            _ = try? drawHostedView(view)
            return fixture.row(anchorID).map { abs($0.top) <= 1 } ?? false
        }
        let initial = try XCTUnwrap(fixture.row(anchorID))
        switch height {
        case .short: XCTAssertLessThan(initial.height, initial.viewportHeight, context)
        case .equal: XCTAssertEqual(initial.height, initial.viewportHeight, context)
        case .tall: XCTAssertGreaterThan(initial.height, initial.viewportHeight, context)
        }

        let scroll = try XCTUnwrap(HostedSplitShell.timelineScrollView(in: view), context)
        HostedSplitShell.scrollTimeline(scroll, toward: .bottom, by: 19 + initial.top)
        try await waitForHostedCondition("The \(context) row \(anchorID) is partly above the viewport") {
            _ = try? drawHostedView(view)
            return fixture.row(anchorID).map { abs($0.top + 19) <= 1 } ?? false
        }

        let expectedID = height == .equal ? fixture.fallbackID : anchorID
        let before = try XCTUnwrap(fixture.row(expectedID), context)
        fixture.shouldSlide = true
        var wasQuiet = false
        try await waitForHostedCondition("The \(context) restoration finished for \(expectedID)") {
            _ = try? drawHostedView(view)
            let isQuiet = fixture.completedRow != nil && !HostedSplitShell.hasPendingLayout(view)
            defer { wasQuiet = isQuiet }
            return isQuiet && wasQuiet
        }
        let after = try XCTUnwrap(
            fixture.row(expectedID), "The \(context) row \(expectedID) moved out of the viewport from \(before.top) pt"
        )
        XCTAssertEqual(fixture.completedRow, expectedID, context)
        XCTAssertEqual(after.top, before.top, accuracy: 1, "The \(context) row \(expectedID) moved \(after.top - before.top) pt")
    }
}

private enum AnchorHeight: Equatable {
    case short, equal, tall

    func points(in viewport: CGFloat) -> CGFloat {
        switch self {
        case .short: 56
        case .equal: viewport
        case .tall: viewport + 120
        }
    }
}

@MainActor
@Observable
private final class RestorationFixture {
    let measurements = ThreadViewportMeasurements()
    let newestFirst: Bool
    var shouldPosition = false
    var shouldSlide = false
    var completedRow: String?

    init(newestFirst: Bool) {
        self.newestFirst = newestFirst
    }

    var anchorID: String { id(at: 20) }
    var fallbackID: String { id(at: 21) }

    func id(at position: Int) -> String { "row-\(newestFirst ? 59 - position : position)" }

    func row(_ id: String) -> ThreadViewport.Row? {
        measurements.rows.first { $0.id == id }
    }
}

private struct RestorationContent: View {
    let fixture: RestorationFixture
    let height: AnchorHeight
    let legacy: Bool
    @State private var range = 0..<40
    @State private var pending: ThreadViewportRestoration?
    @State private var rowsBeforeSlide: [ThreadViewport.Row] = []

    init(fixture: RestorationFixture, height: AnchorHeight, legacy: Bool) {
        self.fixture = fixture
        self.height = height
        self.legacy = legacy
    }

    var body: some View {
        // Read here, as the timelines do: the lazy rows only see a new restoration when the body runs again.
        let _ = pending
        GeometryReader { layout in
            ScrollViewReader { proxy in
                let scroll = ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(range.map { fixture.id(at: $0) }, id: \.self) { id in
                            let rowHeight = id == fixture.anchorID ? height.points(in: layout.size.height) : 56
                            fixture.measurements.measure(
                                Color.gray.frame(height: rowHeight), id: id, restoration: $pending, proxy: proxy,
                                onRestoreComplete: { fixture.completedRow = id }
                            )
                            .id(id)
                        }
                    }
                    .scrollTargetLayout()
                }
                Group {
                    if legacy {
                        scroll.modifier(LegacyThreadEdgeScroll(
                            newestFirst: fixture.newestFirst, request: nil, liveEdgeID: ThreadScrollAnchor.liveEdgeID
                        ))
                    } else {
                        scroll.modifier(ThreadScrollAnchor(newestFirst: fixture.newestFirst, request: nil))
                    }
                }
                .onChange(of: fixture.shouldPosition) {
                    withoutViewportAnimation { proxy.scrollTo(fixture.anchorID, anchor: .top) }
                }
                .onChange(of: fixture.shouldSlide) {
                    rowsBeforeSlide = HostedSplitShell.timelineRowFrames(in: fixture.measurements)
                    withoutViewportAnimation { range = 10..<50 }
                }
                // Restore once the new rows are rendered, as the timelines do.
                .onChange(of: range) {
                    ThreadViewportRestoration.restore(rowsBeforeSlide, pending: $pending, proxy: proxy)
                }
            }
            .scrollIndicators(.hidden)
        }
    }
}
#endif
