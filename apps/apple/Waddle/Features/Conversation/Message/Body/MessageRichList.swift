import SwiftUI
import WaddleKit

struct MessageRichList<Content: View>: View {
    @ScaledMetric(relativeTo: .body) private var indentUnit = Theme.Spacing.s

    let items: [RichListItem]
    @ViewBuilder let content: (RichListItem, Int) -> Content

    var body: some View {
        let markers = Dictionary(grouping: items, by: \.indentation).mapValues { group in
            group.compactMap { columnLabel($0.marker) }.max { $0.count < $1.count } ?? ""
        }
        VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
            ForEach(Array(items.enumerated()), id: \.offset) { index, item in
                row(item, index: index, column: markers[item.indentation] ?? "")
                    .padding(.leading, Theme.Spacing.xs + indentUnit * CGFloat(min(item.indentation, 8)))
            }
        }
    }

    @ViewBuilder
    private func row(_ item: RichListItem, index: Int, column: String) -> some View {
        if let label = columnLabel(item.marker) {
            HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.xs) {
                ZStack(alignment: .trailing) {
                    markerText(column).hidden()
                    markerText(label)
                }
                .fixedSize(horizontal: false, vertical: true)
                content(item, index)
            }
        } else if case let .number(number) = item.marker {
            // A long numeral wraps as part of the body and takes no space
            // in the marker column used by its siblings.
            content(RichListItem(
                marker: item.marker, indentation: item.indentation,
                segments: [RichSegment(text: "\(number). ", styles: [])] + item.segments
            ), index)
        }
    }

    private func markerText(_ label: String) -> some View {
        Text(label)
            .huddleText(Theme.Typography.message)
            .monospacedDigit()
            .foregroundStyle(Theme.Colors.fg)
    }

    private func columnLabel(_ marker: RichListItem.Marker) -> String? {
        switch marker {
        case .bullet: "•"
        case let .number(number): number.utf8.count <= 6 ? "\(number)." : nil
        }
    }
}
