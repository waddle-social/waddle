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
        let indices = Dictionary(entries.indices.lazy.map { (entries[$0].id, $0) }, uniquingKeysWith: { first, _ in first })
        let end = liveEnd
        VStack(alignment: .leading, spacing: 0) {
            olderEnd()
            ForEach(chunks[..<end]) { chunk in
                TimelineLiveChunk(
                    entries: chunk.rowIDs.compactMap { indices[$0].map { entries[$0] } }, width: width, typeSize: typeSize
                )
                .equatable()
            }
            if end < chunks.endIndex {
                // While reading history the window cannot trim from the top.
                // Keep the reader's chunks in place and build arrivals on demand.
                LazyVStack(alignment: .leading, spacing: 0) {
                    ForEach(chunks[end...].flatMap(\.rowIDs), id: \.self) { id in
                        if let index = indices[id] {
                            MessageRow(entry: entries[index])
                                .modifier(TimelineRowProbing(id: id, entry: entries[index]))
                                .id(id)
                        }
                    }
                }
                .scrollTargetLayout()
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

    private var liveEnd: Int {
        let sizes = TimelineListMode.liveWindow
        var remaining = sizes.size + sizes.step
        for index in chunks.indices {
            remaining -= chunks[index].rowIDs.count
            if remaining < 0 { return index }
        }
        return chunks.endIndex
    }
}
