import SwiftUI

struct TimelineLiveStack<OlderEnd: View, LiveEdge: View>: View {
    @Environment(\.dynamicTypeSize) private var typeSize
    @State private var width: CGFloat?

    let chunks: [TimelineChunks.Chunk]
    let entries: [TimelineFeedEntry]
    let olderEnd: () -> OlderEnd
    let liveEdge: () -> LiveEdge

    init(
        chunks: [TimelineChunks.Chunk], entries: [TimelineFeedEntry],
        @ViewBuilder olderEnd: @escaping () -> OlderEnd,
        @ViewBuilder liveEdge: @escaping () -> LiveEdge
    ) {
        self.chunks = chunks
        self.entries = entries
        self.olderEnd = olderEnd
        self.liveEdge = liveEdge
    }

    var body: some View {
        // A duplicate presentation ID must not turn a bad feed into a crash.
        let entriesByID = Dictionary(entries.map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        VStack(alignment: .leading, spacing: 0) {
            olderEnd()
            ForEach(chunks) { chunk in
                TimelineLiveChunk(
                    entries: chunk.rowIDs.compactMap { entriesByID[$0] }, width: width, typeSize: typeSize
                )
                .equatable()
            }
            liveEdge()
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .onGeometryChange(for: CGFloat.self) { geometry in
            geometry.bounds(of: .scrollView)?.width ?? geometry.size.width
        } action: { measured in
            if measured > 0 { width = measured }
        }
    }
}
