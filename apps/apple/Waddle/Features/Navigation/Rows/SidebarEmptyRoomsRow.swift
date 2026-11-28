import SwiftUI

struct SidebarEmptyRoomsRow: View {
    let leadingIndent: CGFloat

    var body: some View {
        Text("No rooms yet.")
            .huddleText(Theme.Typography.caption)
            .foregroundStyle(Theme.Colors.fgMuted)
            .padding(.leading, leadingIndent)
            .navigationListRow()
    }
}
