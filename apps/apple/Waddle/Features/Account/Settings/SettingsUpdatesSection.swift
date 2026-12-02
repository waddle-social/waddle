#if WADDLE_UPDATER
import SwiftUI

/// Which builds this install is offered. Only in the Developer ID build.
struct SettingsUpdatesSection: View {
    @Bindable var preferences: Preferences

    var body: some View {
        Section {
            VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
                Picker(selection: $preferences.updateChannel) {
                    ForEach(UpdateChannel.allCases) { channel in
                        Text(channel.title).tag(channel)
                    }
                } label: {
                    Text("Update channel")
                        .foregroundStyle(Theme.Colors.fg)
                }
                .huddleText(Theme.Typography.body)
                FormSectionFooter(channelDescription)
            }
        } header: {
            FormSectionHeader("Updates")
        }
    }

    private var channelDescription: String {
        switch preferences.updateChannel {
        case .release:
            "Waddle checks for a new release each time it opens."
        case .unstable:
            "Every build from main, as soon as it is published. Expect rough edges. Switching back to Release keeps this build until a newer release arrives."
        }
    }
}
#endif
