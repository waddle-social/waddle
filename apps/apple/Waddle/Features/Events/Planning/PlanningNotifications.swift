import SwiftUI
import WaddleKit

struct PlanningNotifications: View {
    @Environment(SessionCoordinator.self) private var session
    let room: BareJID
    let mode: NotifyMode
    let actions: PlanningActions

    var body: some View {
        HuddleCard {
            FormSectionHeader("Event notifications")
            HuddlePicker(title: "Event notifications", valueTitle: label(mode), selection: selection) {
                ForEach(NotifyMode.allCases, id: \.self) { choice in
                    Text(label(choice)).tag(choice)
                }
            }
            FormSectionFooter("These settings apply to chat messages in this planning space.")
        }
    }

    private var selection: Binding<NotifyMode> {
        Binding(
            get: { mode },
            set: { choice in
                guard choice != mode else { return }
                actions.run("Couldn't save event notifications. Try again.") {
                    try await session.setPlanningNotifications(choice, in: room)
                }
            })
    }

    private func label(_ mode: NotifyMode) -> String {
        switch mode {
        case .always: "All messages"
        case .onMention: "Mentions only"
        case .never: "Muted"
        }
    }
}
