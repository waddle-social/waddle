import SwiftUI
import WaddleKit

struct MessageRichList<Content: View>: View {
    @ScaledMetric(relativeTo: .body) private var indentUnit = Theme.Spacing.s

    let items: [RichListItem]
    @ViewBuilder let content: (RichListItem, Int) -> Content

    var body: some View {
        let markers = Dictionary(grouping: items, by: \.indentation).mapValues { group in
            group.map { label($0.marker) }.max { $0.count < $1.count } ?? ""
        }
        VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
            ForEach(Array(items.enumerated()), id: \.offset) { index, item in
                HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.xs) {
                    ZStack(alignment: .trailing) {
                        markerText(markers[item.indentation] ?? "").hidden()
                        markerText(label(item.marker))
                    }
                    .fixedSize()
                    content(item, index)
                }
                .padding(.leading, Theme.Spacing.xs + indentUnit * CGFloat(min(item.indentation, 8)))
            }
        }
    }

    private func markerText(_ label: String) -> some View {
        Text(label)
            .huddleText(Theme.Typography.message)
            .monospacedDigit()
            .foregroundStyle(Theme.Colors.fg)
    }

    private func label(_ marker: RichListItem.Marker) -> String {
        switch marker {
        case .bullet: "•"
        case let .number(number): "\(number)."
        }
    }
}
