import SwiftUI
import WaddleKit

struct MessageEmojiPicker: View {
    @Environment(\.dismiss) private var dismiss
    @State private var query: String
    #if os(macOS)
    @FocusState private var searchIsFocused: Bool
    #endif
    private let recents: RecentEmojiStore
    private let onPick: (String) -> Void

    private let columns = [GridItem(.adaptive(minimum: 38), spacing: Theme.Spacing.xs)]

    @MainActor
    init(recents: RecentEmojiStore? = nil, initialQuery: String = "", onPick: @escaping (String) -> Void) {
        self.recents = recents ?? .device
        self.onPick = onPick
        _query = State(initialValue: initialQuery)
    }

    var body: some View {
        let search = EmojiPickerSearch(query)
        VStack(spacing: Theme.Spacing.s) {
            searchField
                .padding([.top, .horizontal], Theme.Spacing.m)
            ScrollView {
                VStack(alignment: .leading, spacing: Theme.Spacing.m) {
                    pickerContent(search)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding([.horizontal, .bottom], Theme.Spacing.m)
            }
            .id(search)
        }
        .frame(idealWidth: 320, maxWidth: 420, idealHeight: 360, maxHeight: 480)
        #if os(macOS)
        .defaultFocus($searchIsFocused, true)
        .onExitCommand { dismiss() }
        #endif
    }

    private var searchField: some View {
        HStack(spacing: Theme.Spacing.s) {
            Image(systemName: "magnifyingglass")
                .foregroundStyle(Theme.Colors.fgSoft)
                .accessibilityHidden(true)
            TextField("Search emoji", text: $query, prompt: Text("Search emoji…"))
                .autocorrectionDisabled()
                #if os(macOS)
                .focused($searchIsFocused)
                #endif
            closeButton
        }
        .huddleField()
    }

    var closeButton: some View {
        Button {
            dismiss()
        } label: {
            Image(systemName: "xmark")
                .foregroundStyle(Theme.Colors.fgSoft)
                #if os(iOS)
                .frame(minWidth: Theme.Size.minHitTarget)
                .huddleTouchTarget()
                #endif
        }
        .buttonStyle(.plain)
        .accessibilityLabel(Text("Close emoji picker"))
        #if os(iOS)
        .keyboardShortcut(.cancelAction)
        #endif
    }

    @ViewBuilder
    private func pickerContent(_ search: EmojiPickerSearch) -> some View {
        switch search {
        case .browse:
            if !recents.glyphs.isEmpty {
                section("Recent", emoji: recents.glyphs)
            }
            section("Common", emoji: Theme.quickReactions)
            ForEach(EmojiCatalog.groups) { group in
                section(group.title, emoji: group.emoji)
            }
        case let .results(emoji):
            if emoji.isEmpty {
                Text("No emoji found")
                    .huddleText(Theme.Typography.body)
                    .foregroundStyle(Theme.Colors.fgMuted)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, Theme.Spacing.l)
            } else {
                section("Results", emoji: emoji)
            }
        }
    }

    private func section(_ title: String, emoji: [String]) -> some View {
        VStack(alignment: .leading, spacing: Theme.Spacing.xs) {
            Text(title)
                .huddleText(Theme.Typography.caption.weight(700))
                .foregroundStyle(Theme.Colors.fgMuted)
                .accessibilityAddTraits(.isHeader)
            LazyVGrid(columns: columns, spacing: Theme.Spacing.xs) {
                ForEach(emoji, id: \.self) { glyph in
                    emojiButton(glyph)
                }
            }
        }
    }

    private func emojiButton(_ emoji: String) -> some View {
        Button {
            recents.record(emoji)
            onPick(emoji)
        } label: {
            Text(emoji)
                .font(.title2)
                .frame(width: 38, height: 38)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
    }
}

/// The full picker as a sheet, opened from a row's context menu.
struct MessageReactionPickerSheet: View {
    @Environment(SessionCoordinator.self) private var session
    @Environment(\.dismiss) private var dismiss
    let item: TimelineItem
    let actions: MessageActionModel

    var body: some View {
        NavigationStack {
            MessageEmojiPicker { emoji in
                actions.react(emoji, to: item, session: session)
                dismiss()
            }
            .navigationTitle("Add reaction")
            #if os(iOS)
            .navigationBarTitleDisplayMode(.inline)
            #endif
        }
        .presentationDetents([.medium, .large])
        #if os(macOS)
        .frame(minWidth: 360, minHeight: 420)
        #endif
    }
}
