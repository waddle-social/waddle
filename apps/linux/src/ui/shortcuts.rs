//! Single global shortcut table: drives both `cx.bind_keys(...)` and the
//! keyboard-shortcuts reference dialog so the two never drift apart.

use gpui_kit::{actions, App, KeyBinding};

actions!(
    waddle,
    [
        QuickSwitcher,
        ToggleSidebar,
        EscapeOverlay,
        FocusComposer,
        ToggleSearch,
        OpenPreferences,
        ShowShortcuts,
        PrevConversation,
        NextConversation,
        PrevAccount,
        NextAccount,
        SwitchAccount1,
        SwitchAccount2,
        SwitchAccount3,
        SwitchAccount4,
        SwitchAccount5,
        SwitchAccount6,
        SwitchAccount7,
        SwitchAccount8,
        SwitchAccount9,
    ]
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShortcutSpec {
    pub keys: &'static str,
    pub display: &'static str,
    pub category: &'static str,
    pub description: &'static str,
}

pub const SHORTCUTS: &[ShortcutSpec] = &[
    ShortcutSpec {
        keys: "ctrl-k",
        display: "Ctrl+K",
        category: "Navigation",
        description: "Open Quick Switcher",
    },
    ShortcutSpec {
        keys: "ctrl-\\",
        display: "Ctrl+\\",
        category: "Navigation",
        description: "Toggle sidebar",
    },
    ShortcutSpec {
        keys: "alt-up",
        display: "Alt+Up / Alt+Down",
        category: "Navigation",
        description: "Switch to previous / next conversation",
    },
    ShortcutSpec {
        keys: "ctrl-f",
        display: "Ctrl+F",
        category: "Navigation",
        description: "Search messages in active conversation",
    },
    ShortcutSpec {
        keys: "ctrl-l",
        display: "Ctrl+L",
        category: "Composer",
        description: "Focus message composer",
    },
    ShortcutSpec {
        keys: "ctrl-b",
        display: "Ctrl+B / Ctrl+I",
        category: "Composer",
        description: "Toggle Bold / Italic formatting in composer",
    },
    ShortcutSpec {
        keys: "ctrl-,",
        display: "Ctrl+,",
        category: "Application",
        description: "Open Preferences",
    },
    ShortcutSpec {
        keys: "ctrl-/",
        display: "Ctrl+? / Ctrl+/",
        category: "Help",
        description: "Show keyboard shortcuts",
    },
    ShortcutSpec {
        keys: "escape",
        display: "Esc",
        category: "Navigation",
        description: "Close active thread drawer, search, or overlay",
    },
    ShortcutSpec {
        keys: "ctrl-1",
        display: "Ctrl+1 .. Ctrl+9",
        category: "Accounts",
        description: "Switch to account 1..9 in the account rail",
    },
    ShortcutSpec {
        keys: "ctrl-shift-[",
        display: "Ctrl+Shift+[ / ]",
        category: "Accounts",
        description: "Cycle previous / next account",
    },
    ShortcutSpec {
        keys: "enter",
        display: "Enter",
        category: "Composer",
        description: "Send message (Shift+Enter inserts a newline)",
    },
    ShortcutSpec {
        keys: "up",
        display: "Up Arrow",
        category: "Composer",
        description: "Edit your last sent message when the composer is empty",
    },
];

/// Register all global application keyboard bindings.
pub fn bind_global_shortcuts(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-k", QuickSwitcher, None),
        KeyBinding::new("ctrl-\\", ToggleSidebar, None),
        KeyBinding::new("escape", EscapeOverlay, None),
        KeyBinding::new("ctrl-l", FocusComposer, None),
        KeyBinding::new("ctrl-f", ToggleSearch, None),
        KeyBinding::new("ctrl-,", OpenPreferences, None),
        KeyBinding::new("ctrl-/", ShowShortcuts, None),
        KeyBinding::new("shift-ctrl-/", ShowShortcuts, None),
        KeyBinding::new("f1", ShowShortcuts, None),
        KeyBinding::new("alt-up", PrevConversation, None),
        KeyBinding::new("alt-down", NextConversation, None),
        KeyBinding::new("shift-ctrl-[", PrevAccount, None),
        KeyBinding::new("shift-ctrl-]", NextAccount, None),
        KeyBinding::new("ctrl-1", SwitchAccount1, None),
        KeyBinding::new("ctrl-2", SwitchAccount2, None),
        KeyBinding::new("ctrl-3", SwitchAccount3, None),
        KeyBinding::new("ctrl-4", SwitchAccount4, None),
        KeyBinding::new("ctrl-5", SwitchAccount5, None),
        KeyBinding::new("ctrl-6", SwitchAccount6, None),
        KeyBinding::new("ctrl-7", SwitchAccount7, None),
        KeyBinding::new("ctrl-8", SwitchAccount8, None),
        KeyBinding::new("ctrl-9", SwitchAccount9, None),
    ]);
}

#[cfg(test)]
mod tests {
    use super::SHORTCUTS;
    use std::collections::HashSet;

    #[test]
    fn shortcut_table_entries_are_unique_and_documented() {
        let mut seen = HashSet::new();
        for entry in SHORTCUTS {
            assert!(
                !entry.keys.is_empty()
                    && !entry.display.is_empty()
                    && !entry.description.is_empty(),
                "incomplete shortcut entry: {entry:?}"
            );
            assert!(
                seen.insert(entry.keys),
                "duplicate shortcut key binding: {}",
                entry.keys
            );
        }
    }
}
