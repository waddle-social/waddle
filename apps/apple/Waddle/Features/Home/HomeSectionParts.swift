import SwiftUI

struct HomeSectionTitle: View {
    let title: String
    var color = Theme.Colors.fgSoft

    var body: some View {
        Text(title)
            .huddleText(Theme.Typography.sidebarSection)
            .foregroundStyle(color)
            .accessibilityAddTraits(.isHeader)
    }
}

struct HomeNote: View {
    let text: String

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Theme.Radius.medium)
        Text(text)
            .huddleText(Theme.Typography.caption)
            .foregroundStyle(Theme.Colors.fgMuted)
            .padding(Theme.Spacing.l)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background {
                shape.strokeBorder(Theme.Colors.border, style: StrokeStyle(dash: [4, 4]))
            }
    }
}

struct HomeRowStyle: ButtonStyle {
    var accent = Color.clear

    func makeBody(configuration: Configuration) -> some View {
        let shape = RoundedRectangle(cornerRadius: Theme.Radius.medium)
        configuration.label
            .padding(.horizontal, Theme.Spacing.m)
            .padding(.vertical, Theme.Spacing.s)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Theme.Colors.surface, in: shape)
            .overlay { shape.strokeBorder(Theme.Colors.borderSoft) }
            .overlay(alignment: .leading) {
                Capsule().fill(accent)
                    .frame(width: Theme.Size.rail)
                    .padding(.vertical, Theme.Spacing.s)
            }
            .overlay { shape.fill(configuration.isPressed ? Theme.State.press : .clear) }
            .contentShape(shape)
            .huddleTouchTarget()
    }
}
