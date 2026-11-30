import SwiftUI
import WaddleKit

struct PlanningAttendanceSection: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let attendance: [PlanningItem]
    let actions: PlanningActions

    var body: some View {
        HuddleCard {
            FormSectionHeader("Are you coming?")
            ViewThatFits(in: .horizontal) {
                HStack(spacing: Theme.Spacing.s) { choices }
                VStack(alignment: .leading, spacing: Theme.Spacing.s) { choices }
            }
            .padding(.vertical, Theme.Spacing.xs)
            Text("\(count(.going)) going · \(count(.interested)) interested")
                .huddleText(Theme.Typography.caption)
                .foregroundStyle(Theme.Colors.fgMuted)
        }
    }

    private var choices: some View {
        ForEach([PlanningAttendance.interested, .going, .declined], id: \.self) { choice in
            let selected = myReply == choice
            Button(choice.title) {
                actions.run("Couldn't save your attendance reply. Try again.") {
                    try await session.replyToPlanning(choice, in: room)
                }
            }
            .buttonStyle(.huddleChip(isSelected: selected))
            .accessibilityAddTraits(selected ? .isSelected : [])
        }
    }

    private var myReply: PlanningAttendance? {
        attendance.first { $0.id == "attendance:\(session.account.jid)" }?.attendance
    }

    private func count(_ choice: PlanningAttendance) -> Int {
        attendance.count { $0.attendance == choice }
    }
}

extension PlanningAttendance {
    var title: String {
        switch self {
        case .invited: "Invited"
        case .interested: "Interested"
        case .going: "Going"
        case .declined: "Declined"
        }
    }
}
