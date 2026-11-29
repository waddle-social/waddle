import SwiftUI
import WaddleKit

struct PlanningPeople: View {
    let workspace: PlanningWorkspace

    @ViewBuilder var body: some View {
        let otherReplies = workspace.attendanceOutsideRoster
        if !workspace.members.isEmpty || !otherReplies.isEmpty {
            HuddleCard {
                VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                    FormSectionHeader(workspace.peopleSectionTitle)
                    ForEach(workspace.members) { member in
                        memberRow(member)
                    }
                    ForEach(otherReplies) { item in
                        if let author = item.author, let reply = item.attendance {
                            personLabel(author, attendance: reply.title)
                        }
                    }
                }
            }
        }
    }

    private func memberRow(_ member: RoomMember) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.s) {
            personLabel(member.jid, attendance: attendance(of: member))
            Spacer(minLength: 0)
            HuddleTag(roleTitle(member.affiliation))
        }
    }

    private func personLabel(_ jid: BareJID, attendance: String) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
            Text(jid.description)
                .huddleText(Theme.Typography.body)
                .foregroundStyle(Theme.Colors.fg)
                .textSelection(.enabled)
            Text(attendance)
                .huddleText(Theme.Typography.caption)
                .foregroundStyle(Theme.Colors.fgMuted)
        }
    }

    private func attendance(of member: RoomMember) -> String {
        workspace.attendance.first { $0.author == member.jid }?.attendance?.title ?? "Invited · no response yet"
    }

    private func roleTitle(_ affiliation: RoomAffiliation) -> String {
        switch affiliation {
        case .owner: "Organiser"
        case .admin: "Co-organiser"
        case .member, .none, .outcast: "Attendee"
        }
    }
}
