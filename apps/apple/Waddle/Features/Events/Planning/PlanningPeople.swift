import SwiftUI
import WaddleKit

struct PlanningPeople: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let workspace: PlanningWorkspace
    let actions: PlanningActions
    @State private var invitee = ""
    @State private var removing: RoomMember?

    var body: some View {
        let roster = Set(workspace.members.map(\.jid))
        HuddleCard {
            VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                FormSectionHeader("Members")
                ForEach(workspace.members) { member in
                    memberRow(member)
                }
                ForEach(workspace.attendance) { item in
                    if let author = item.author, let reply = item.attendance, !roster.contains(author) {
                        personLabel(author, attendance: reply.title)
                    }
                }
                if workspace.canOrganise { inviteForm }
            }
        }
        .confirmationDialog(
            "Remove access?", isPresented: isConfirmingRemoval, titleVisibility: .visible, presenting: removing
        ) { person in
            Button("Remove access", role: .destructive) { changeRole(.none, of: person) }
        } message: { person in
            Text("\(person.jid.description) will lose access to this planning space.")
        }
    }

    private var inviteForm: some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.s) {
            TextField("Waddle address", text: $invitee, prompt: Text("name@example.com"))
                .huddleField()
                .onSubmit(invite)
            Button("Send invitation", action: invite)
                .buttonStyle(.huddle(size: .small))
                .disabled(inviteeAddress == nil || inviteeAddress == session.account.jid)
        }
    }

    private func memberRow(_ member: RoomMember) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: Theme.Spacing.s) {
            personLabel(member.jid, attendance: attendance(of: member))
            Spacer(minLength: 0)
            HuddleTag(roleTitle(member.affiliation))
            if workspace.mayChangeRole(of: member, account: session.account.jid)
                || workspace.mayRemove(member, account: session.account.jid)
            {
                menu(for: member)
            }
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

    private func menu(for member: RoomMember) -> some View {
        Menu {
            if workspace.mayChangeRole(of: member, account: session.account.jid) {
                if member.affiliation == .admin {
                    Button("Make attendee") { changeRole(.member, of: member) }
                } else {
                    Button("Make co-organiser") { changeRole(.admin, of: member) }
                }
            }
            if workspace.mayRemove(member, account: session.account.jid) {
                Button("Remove access", role: .destructive) { removing = member }
            }
        } label: {
            Image(systemName: "ellipsis")
                .accessibilityLabel(Text("Manage \(member.jid.description)"))
        }
        .menuStyle(.button)
        .menuIndicator(.hidden)
        .buttonStyle(.huddle(size: .small))
    }

    private var isConfirmingRemoval: Binding<Bool> {
        Binding(get: { removing != nil }, set: { if !$0 { removing = nil } })
    }

    private var inviteeAddress: BareJID? {
        guard let jid = BareJID(parsing: invitee.trimmingCharacters(in: .whitespacesAndNewlines)),
            jid.localpart != nil
        else { return nil }
        return jid
    }

    private func invite() {
        guard let jid = inviteeAddress else { return }
        actions.run("Couldn't send the invitation. Try again.") {
            try await session.inviteToPlanning(jid, in: room)
            invitee = ""
        }
    }

    private func changeRole(_ affiliation: RoomAffiliation, of member: RoomMember) {
        actions.run("Couldn't update this member's access. Try again.") {
            try await session.changePlanningRole(affiliation, of: member.jid, in: room)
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
