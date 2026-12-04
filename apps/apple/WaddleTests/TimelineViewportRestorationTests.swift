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

    func testViewportHeightRowKeepsItsSignedTop() async throws {
        try await checkRestoration(height: .equal)
    }

    func testViewportHeightAnchorFallsBackOnlyWhenAnotherRowIsVisible() {
        let equal = ThreadViewport.Row(id: "equal", top: -19, height: 280, viewportHeight: 280)
        let shorter = ThreadViewport.Row(id: "shorter", top: 261, height: 56, viewportHeight: 280)
        XCTAssertEqual(ThreadViewportRestoration.anchor(in: [equal, shorter]), shorter)
        XCTAssertEqual(ThreadViewportRestoration.anchor(in: [equal]), equal)
    }

    func testRowTallerThanViewportKeepsItsSignedTop() async throws {
        try await checkRestoration(height: .tall)
    }

    func testSecondSlideKeepsTheOriginalAnchorWhileTheFirstIsPending() async throws {
        try await checkRestoration(height: .short, slidesAgain: true)
    }

    func testCorrectionRechecksRevisedGeometryAndIgnoresASupersededRestore() throws {
        let wanted = ThreadViewport.Row(id: "anchor", top: -19, height: 56, viewportHeight: 280)
        let old = ThreadViewportRestoration(row: wanted)
        var current: ThreadViewportRestoration? = old
        let pending = Binding(get: { current }, set: { current = $0 })
        var offsets: [CGFloat] = []
        let moveBy: (CGFloat) -> Bool = {
            offsets.append($0)
            return true
        }
        func measure(top: CGFloat, for target: ThreadViewportRestoration) {
            let row = ThreadViewport.Row(id: wanted.id, top: top, height: wanted.height, viewportHeight: wanted.viewportHeight)
            target.correct(in: row, pending: pending, moveBy: moveBy)
        }

        measure(top: 0, for: old)
        XCTAssertEqual(current?.id, old.id)
        measure(top: 0, for: old)
        XCTAssertEqual(offsets, [19], "Geometry from before the first move applied its delta twice")
        let replacement = ThreadViewportRestoration(row: wanted)
        current = replacement
        measure(top: -18, for: old)
        XCTAssertEqual(current, replacement)

        measure(top: 0, for: replacement)
        measure(top: -16, for: try XCTUnwrap(current))
        XCTAssertEqual(current?.id, replacement.id)
        measure(top: -18.75, for: try XCTUnwrap(current))
        XCTAssertNil(current)
        XCTAssertEqual(offsets, [19, 19, 3])
    }

    func testCorrectionStopsAfterFourMovesOrWhenTheOffsetCannotMove() throws {
        let wanted = ThreadViewport.Row(id: "anchor", top: -19, height: 56, viewportHeight: 280)
        let measured = ThreadViewport.Row(id: wanted.id, top: 0, height: wanted.height, viewportHeight: wanted.viewportHeight)
        var current: ThreadViewportRestoration? = ThreadViewportRestoration(row: wanted)
        let pending = Binding(get: { current }, set: { current = $0 })
        var moves = 0
        for _ in 0..<5 {
            try XCTUnwrap(current).correct(in: measured, pending: pending) { _ in
                moves += 1
                return true
            }
        }
        XCTAssertNil(current)
        XCTAssertEqual(moves, 4)

        let unattached = ThreadViewportRestoration(row: wanted)
        current = unattached
        let offset = ViewportScrollOffset()
        unattached.correct(in: measured, pending: pending, moveBy: offset.move)
        XCTAssertNil(current)
    }

    func testCorrectionLeavesReaderMovementAfterTheFirstWriteAlone() throws {
        let wanted = ThreadViewport.Row(id: "anchor", top: -19, height: 56, viewportHeight: 280)
        let measured = ThreadViewport.Row(id: "anchor", top: 0, height: 56, viewportHeight: 280)
        var offset = ViewportScrollOffset.Sample(offset: 100)
        var current: ThreadViewportRestoration? = ThreadViewportRestoration(row: wanted, startingAt: offset)
        let pending = Binding(get: { current }, set: { current = $0 })
        try XCTUnwrap(current).correct(in: measured, pending: pending, measuredAt: offset, readOffset: { offset }) {
            offset = .init(offset: offset.offset + $0)
            return true
        }
        XCTAssertEqual(offset.offset, 119)
        let afterScroll = ThreadViewport.Row(id: "anchor", top: -23, height: 56, viewportHeight: 280)
        // AppKit reports the reader's own scrolling; an offset that moved without it is layout.
        offset = .init(offset: 123, userScrolls: 1)
        try XCTUnwrap(current).correct(in: afterScroll, pending: pending, measuredAt: offset, readOffset: { offset }) { _ in
            XCTFail("The correction tried to undo the reader's movement")
            return true
        }
        XCTAssertNil(current)
    }

    func testCorrectionDiscardsGeometryMeasuredBeforeTheReaderMoved() {
        let wanted = ThreadViewport.Row(id: "anchor", top: -19, height: 56, viewportHeight: 280)
        let measured = ThreadViewport.Row(id: "anchor", top: 0, height: 56, viewportHeight: 280)
        let before = ViewportScrollOffset.Sample(offset: 100)
        let after = ViewportScrollOffset.Sample(offset: 104, userScrolls: 1)
        let target = ThreadViewportRestoration(row: wanted, startingAt: before)
        var current: ThreadViewportRestoration? = target
        let pending = Binding(get: { current }, set: { current = $0 })
        target.correct(in: measured, pending: pending, measuredAt: before, readOffset: { after }) { _ in
            XCTFail("The correction used geometry from before the movement")
            return true
        }
        XCTAssertNil(current)
    }

    func testLiveScrollDuringTheFirstPassCancelsCorrection() {
        let wanted = ThreadViewport.Row(id: "anchor", top: -19, height: 56, viewportHeight: 280)
        let measured = ThreadViewport.Row(id: "anchor", top: 0, height: 56, viewportHeight: 280)
        let before = ViewportScrollOffset.Sample(offset: 100)
        let after = ViewportScrollOffset.Sample(offset: 104, userScrolls: 1)
        let target = ThreadViewportRestoration(row: wanted, startingAt: before)
        var current: ThreadViewportRestoration? = target
        let pending = Binding(get: { current }, set: { current = $0 })
        target.correct(in: measured, pending: pending, measuredAt: after, readOffset: { after }) { _ in
            XCTFail("The correction used geometry from after the reader moved")
            return true
        }
        XCTAssertNil(current)
    }

    private func checkRestoration(height: AnchorHeight, slidesAgain: Bool = false) async throws {
        for newestFirst in [false, true] {
            try await checkRestoration(height: height, newestFirst: newestFirst, path: .conversation, slidesAgain: slidesAgain)
            try await checkRestoration(height: height, newestFirst: newestFirst, path: .thread, slidesAgain: slidesAgain)
            if #available(macOS 15.0, *) {
                try await checkRestoration(height: height, newestFirst: newestFirst, path: .legacyThread, slidesAgain: slidesAgain)
            }
        }
    }

    private func checkRestoration(
        height: AnchorHeight, newestFirst: Bool, path: AnchorPath, slidesAgain: Bool
    ) async throws {
        let fixture = RestorationFixture(newestFirst: newestFirst, slidesAgain: slidesAgain)
        let size = CGSize(width: 320, height: 280)
        let window = NSWindow(
            contentRect: CGRect(origin: .zero, size: size), styleMask: [.borderless], backing: .buffered, defer: false
        )
        window.isReleasedWhenClosed = false
        let controller = NSHostingController(rootView: RestorationContent(
            fixture: fixture, height: height, path: path
        ).frame(width: size.width, height: size.height))
        window.contentViewController = controller
        window.setContentSize(size)
        placeOffScreen(window)
        defer { HostedSplitShell.close(window) }

        let view = controller.view
        let order = newestFirst ? "social" : "chat"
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

        let before = try XCTUnwrap(fixture.row(anchorID), context)
        fixture.shouldSlide = true
        var wasQuiet = false
        try await waitForHostedCondition("The \(context) restoration finished for \(anchorID)") {
            _ = try? drawHostedView(view)
            let expected = slidesAgain ? fixture.secondRestoration : fixture.firstRestoration
            let isQuiet = expected != nil && fixture.completedRestoration == expected && !HostedSplitShell.hasPendingLayout(view)
            defer { wasQuiet = isQuiet }
            return isQuiet && wasQuiet
        }
        if slidesAgain {
            XCTAssertNotNil(fixture.firstRestoration, context)
            XCTAssertEqual(fixture.supersededRestoration, fixture.firstRestoration, "The first slide must still be pending")
            XCTAssertNotEqual(fixture.secondRestoration, fixture.firstRestoration, context)
        }
        let after = try XCTUnwrap(
            fixture.row(anchorID), "The \(context) row \(anchorID) moved out of the viewport from \(before.top) pt"
        )
        XCTAssertEqual(after.top, before.top, accuracy: 1, "The \(context) row \(anchorID) moved \(after.top - before.top) pt")
    }
}

private enum AnchorPath {
    case conversation, thread, legacyThread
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
    let slidesAgain: Bool
    var shouldPosition = false
    var shouldSlide = false
    var firstRestoration: UUID?
    var supersededRestoration: UUID?
    var secondRestoration: UUID?
    var completedRestoration: UUID?

    init(newestFirst: Bool, slidesAgain: Bool) {
        self.newestFirst = newestFirst
        self.slidesAgain = slidesAgain
    }

    var anchorID: String { id(at: 20) }

    func id(at position: Int) -> String { "row-\(newestFirst ? 59 - position : position)" }

    func row(_ id: String) -> ThreadViewport.Row? {
        measurements.rows.first { $0.id == id }
    }
}

private struct RestorationContent: View {
    let fixture: RestorationFixture
    let height: AnchorHeight
    let path: AnchorPath
    @State private var range = 0..<40
    @State private var pending: ThreadViewportRestoration?
    @State private var rowsBeforeSlide: [ThreadViewport.Row] = []

    init(fixture: RestorationFixture, height: AnchorHeight, path: AnchorPath) {
        self.fixture = fixture
        self.height = height
        self.path = path
    }

    var body: some View {
        // In the overlap case, hold the first correction until its replacement is installed.
        let measuredRestoration = fixture.slidesAgain && fixture.secondRestoration == nil ? nil : pending
        GeometryReader { layout in
            ScrollViewReader { proxy in
                let scroll = ScrollView {
                    LazyVStack(spacing: 0) {
                        ForEach(range.map { fixture.id(at: $0) }, id: \.self) { id in
                            let rowHeight = id == fixture.anchorID ? height.points(in: layout.size.height) : 56
                            fixture.measurements.measure(
                                Color.gray.frame(height: rowHeight), id: id, restoration: measuredRestoration, pending: $pending
                            )
                            .id(id)
                        }
                    }
                    .scrollTargetLayout()
                    .background(fixture.measurements.scrollOffset.probe)
                }
                Group {
                    switch path {
                    case .conversation:
                        scroll.modifier(ConversationScrollAnchor(newestFirst: fixture.newestFirst))
                    case .legacyThread:
                        scroll.modifier(LegacyThreadEdgeScroll(
                            newestFirst: fixture.newestFirst, request: nil, liveEdgeID: ThreadScrollAnchor.liveEdgeID
                        ))
                    case .thread:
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
                    let previous = pending?.id
                    ThreadViewportRestoration.restore(
                        rowsBeforeSlide, pending: $pending, proxy: proxy, scrollOffset: fixture.measurements.scrollOffset
                    )
                    if fixture.firstRestoration == nil {
                        fixture.firstRestoration = pending?.id
                        if fixture.slidesAgain { withoutViewportAnimation { range = 15..<55 } }
                    } else {
                        fixture.supersededRestoration = previous
                        fixture.secondRestoration = pending?.id
                    }
                }
                .onChange(of: pending?.id) { previous, current in
                    if current == nil { fixture.completedRestoration = previous }
                }
            }
            .scrollIndicators(.hidden)
        }
    }
}
#endif
