import SwiftUI

struct TimelineLiveChunk: View, Equatable {
    let entries: [TimelineFeedEntry]
    let width: CGFloat?
    let typeSize: DynamicTypeSize

    private struct Context: Equatable, Sendable {
        let entries: [TimelineFeedEntry]
        let width: CGFloat?
        let typeSize: DynamicTypeSize
    }

    private struct Measurement: Equatable, Sendable {
        let context: Context
        let size: CGSize
    }

    @State private var measured: Measurement?

    init(entries: [TimelineFeedEntry], width: CGFloat?, typeSize: DynamicTypeSize) {
        self.entries = entries
        self.width = width
        self.typeSize = typeSize
    }

    nonisolated static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.entries == rhs.entries && lhs.width == rhs.width && lhs.typeSize == rhs.typeSize
    }

    var body: some View {
        let context = Context(entries: entries, width: width, typeSize: typeSize)
        let pin = entries.count == TimelineChunks.size && measured?.context == context ? measured?.size : nil
        VStack(alignment: .leading, spacing: 0) {
            ForEach(entries) { entry in
                MessageRow(entry: entry)
                    .modifier(TimelineRowProbing(id: entry.id, entry: entry))
                    .id(entry.id)
            }
        }
        // Even with a pin, a row may acquire a new natural height without
        // publishing a new feed entry (for instance, when an image is decoded).
        .fixedSize(horizontal: false, vertical: true)
        .onGeometryChange(for: Measurement.self) { geometry in
            Measurement(context: context, size: geometry.size)
        } action: { sample in
            guard entries.count == TimelineChunks.size, sample.context == context,
                  width != nil, sample.size.width > 0, sample.size.height > 0 else { return }
            if measured != sample { measured = sample }
        }
        // The scroll view proposes a new width before its geometry callback runs.
        // Pinning the old width here can keep layout cycling as the call pane closes.
        .frame(height: pin?.height, alignment: .topLeading)
    }
}
