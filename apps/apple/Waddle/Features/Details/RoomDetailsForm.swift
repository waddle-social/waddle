import SwiftUI
import WaddleKit

/// Room details (web `drawer-details`): header, room or group chat
/// actions, notifications, members, pins and search, then delete or leave.
struct RoomDetailsForm: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(NavigationModel.self) private var navigation
    @Environment(\.isInInspector) private var isInInspector
    let room: BareJID
    @State private var model: RoomMembersModel
    @State private var management: RoomManagementModel

    init(room: BareJID) {
        self.room = room
        _model = State(initialValue: RoomMembersModel(room: room))
        _management = State(initialValue: RoomManagementModel(room: room))
    }

    var body: some View {
        let channel = session.directory.channel(for: room)
        let actions = RoomManagementPermissions.actions(for: channel, occupant: session.selfOccupant(in: room))
        Form {
            RoomHeaderSection(room: room, channel: channel)
            RoomManagementSection(actions: actions, onSelect: management.select)
            // Left on another device while this is open: its notifications
            // stay off until it is joined again.
            if channel?.hasLeft != true {
                NotificationModeSection(conversation: .room(room))
            }
            Section {
                detailsLink(.members) {
                    FormRowLabel(title: "Members", symbol: "person.2") {
                        Text("\(hereCount) here")
                    }
                }
                detailsLink(.pinnedMessages) {
                    FormRowLabel(title: "Pinned messages", symbol: "pin") {
                        Text("\(session.pins.pins(in: room).count)")
                    }
                }
                FormActionButton(title: "Search in conversation", symbol: "magnifyingglass") {
                    navigation.sheet = .search(.room(room))
                }
            }
            if let level = session.waitingRoomLevels[room] {
                Section {
                    VStack(alignment: .leading, spacing: Theme.Spacing.xxs) {
                        Text("Call waiting room: \(level.title)")
                            .huddleText(Theme.Typography.body)
                            .foregroundStyle(Theme.Colors.fg)
                        Text(level.hint)
                            .huddleText(Theme.Typography.caption)
                            .foregroundStyle(Theme.Colors.fgMuted)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .accessibilityElement(children: .combine)
                }
            }
            RoomExitSection(actions: actions, exiting: management.exiting, onSelect: management.select)
        }
        .huddleForm()
        .task(id: session.connection == .online) { await session.readWaitingRoomLevel(of: room) }
        .navigationDestination(for: RoomDetailsDestination.self, destination: detailsDestination)
        .roomManagementDialogs(management, name: session.directory.title(for: .room(room)), groupMembers: groupMembers)
    }

    @ViewBuilder
    private func detailsLink<Label: View>(_ destination: RoomDetailsDestination, @ViewBuilder label: () -> Label) -> some View {
        if isInInspector {
            NavigationLink(value: destination, label: label)
        } else {
            NavigationLink(destination: { detailsDestination(destination) }, label: label)
        }
    }

    @ViewBuilder
    private func detailsDestination(_ destination: RoomDetailsDestination) -> some View {
        switch destination {
        case .members:
            RoomMembersView(room: room, model: model)
        case .pinnedMessages:
            PinnedMessagesView(conversation: .room(room))
        }
    }

    /// People in the room now, as Members counts them.
    private var hereCount: Int {
        let present = Array(session.presence.occupants(in: room).values)
        return MemberRoster.cards(present: present, members: nil, contacts: [:]).count
    }

    /// Us, the people here and, once loaded, every member. Not the banned,
    /// which owners and admins load with the members.
    private func groupMembers() -> Set<BareJID> {
        let present = session.presence.occupants(in: room).values.compactMap(\.realJID)
        return Self.groupMemberJIDs(present: present, members: model.members, account: session.account.jid)
    }

    static func groupMemberJIDs(present: [BareJID], members: [RoomMember]?, account: BareJID) -> Set<BareJID> {
        let memberJIDs = members?.filter { $0.affiliation != .outcast }.map(\.jid) ?? []
        return Set(present + memberJIDs + [account])
    }
}
