# Feature parity: Waddle for Linux

The Linux app (`apps/linux/`, written in Rust with `gpui` + `gpui-kit`) is a native desktop UI over the shared Rust core used across Waddle clients (`server/crates/waddle-xmpp-client-ffi` and `server/crates/waddle-client-session`).

Linux has no production users, so changes replace legacy surfaces directly without compatibility shims.

| Symbol | Meaning |
| --- | --- |
| ✅ | Implemented end-to-end against shared core and locally unit/UI-tested (live XMPP server run noted per row) |
| 🟡 | Partial or has known UI/runtime/hardware verification limits noted in Notes |
| ❌ | Missing |
| 🚫 | Out of scope on Linux (reason in Notes) |

Audit updated: **2026-12-16** on branch `feat/linux-gpui` (PR #3709).

## Core messaging

| Feature | XEP(s) | Now | Notes |
| --- | --- | --- | --- |
| Rooms and 1:1 DMs, paged history | 0045, 0313 | 🟡 | Virtualized `MessageScroller` in Chat (newest bottom) and Social (newest top) order, MAM pagination; UI tests use injected fixtures and were not run against a live XMPP server |
| Replies | 0461 | 🟡 | Inline reply banner in composer, quoted reply metadata, jump/context support; not run against a live server |
| Reactions (quick set & picker) | 0444 | 🟡 | Quick reactions in message menu/action bar and toggle send; full emoji grid chooser is limited to the quick palette |
| Corrections | 0308 | 🟡 | Edit own messages with restored XEP-0394 markup markers; not run against a live server |
| Retraction & moderation | 0424, 0425 | 🟡 | Own message retraction and room moderator removal wired through `WaddleClient`; not run against a live server |
| Threads and sub-threads | 0201 | 🟡 | Side thread drawer (`ChatTimelineView`), thread creation/sub-threads, sidebar thread items, and unread counters |
| Jev judgments (safety scores) | 0422 | 🟡 | Safety badges rendered beneath messages matching the current revision |
| Delivery states, persisted retry queue | 0198 | 🟡 | Waiting/Sending/Failed/Sent/Read labels, atomic `$XDG_STATE_HOME/waddle/outbox-<key>.json` (`0o600`), retry & discard actions, origin-id reconciliation against MAM pages; media/encrypted attachments are never persisted to disk |
| Typing indicators (send and show) | 0085 | 🟡 | Sends `composing`/`paused` (5 s quiet)/`active` and displays active peer typing with 30 s expiration |
| Read markers and cross-device cursors | 0333, 0490 | 🟡 | Dispatches XEP-0333 `displayed` and publishes XEP-0490 cursors on active conversation changes; fetches initial MDS cursors on connect |
| Reconnect controller | | 🟡 | Linux-local `ReconnectController` (`src/core/reconnect.rs`) with jittered 1 s..60 s backoff, immediate retry on window focus or `ashpd` `NetworkMonitor` recovery, offline banner, and Reconnect Now button (awaits shared ADR-0019 `ConnectionController`) |
| Message search (per conversation) | 0313 | 🟡 | Header search (`Ctrl+F`) queries conversation MAM history and jumps to results |
| Pinned messages, pin list | urn:waddle:pin:0 | 🟡 | Header pins panel, pin/unpin actions, live updates, row badges |
| Message actions & keyboard access | | 🟡 | Action bar and context/row actions via `available_message_actions` |
| `/me` actions | 0245 | ✅ | Rendered inline and handled cleanly in slash command parser (`src/core/session/messaging.rs`) |
| Formatting (bold, italic, strike, code, block, quote) | 0394 | 🟡 | Formatting bar + `Ctrl+B`/`Ctrl+I` inserts markdown markers parsed into XEP-0394 spans (`parse_composer_markup`), stored in `MarkupIndex`, and rendered with verified `http`/`https` clickable links |

## Conversations and rooms

| Feature | XEP(s) | Now | Notes |
| --- | --- | --- | --- |
| Bookmarks and autojoin | 0402 | 🟡 | Room creation bookmarks with autojoin, leaving updates bookmark; rejoining unbookmarked public rooms relies on browsing/search |
| Room create, edit, leave, destroy | 0045 | 🟡 | `+` menu Create Room dialog (`slugify_room_localpart`), Room Details owner settings diff-PATCH (`diff_room_config`), Leave and Delete confirmations |
| Members, affiliations, kick, ban, hats, bots | 0045, 0317 | 🟡 | `RoomDetailsView` lists members/occupants, roles, hats, bots, and affiliation/kick/ban actions gated by `allowed_affiliation_targets` and `can_kick`; not run against a live server |
| Group DMs: create, rename, add, leave | 0045 | 🟡 | Create Group DM from directory search, manage details, rename, add participants, leave |
| Browse/manage other servers & live Space sync | 0045, 0402, 0503, 0060, 0156 | 🟡 | `RemoteServersView` browses remote domains (`Add Channel`, `Add Space`, `Add Everything`), groups/filters sidebar (`Together`/`Isolated`), persists `$XDG_STATE_HOME/waddle/followed-spaces-<key>.json` via `FollowedSpaceFileStore` (`0o600`), and applies `WaddleRemoteSpaceListener` updates |
| Room invites | 0045 | ❌ | Mediated invite supported for Group DMs only; general room invites lack an FFI verb |
| Forum rooms | | 🟡 | Forum room toggle (`{urn:waddle:roomconfig}forum`) and badge; dedicated forum topic composer not separated |
| Inbox / unread overview | 0430 | 🟡 | `InboxView` sorted by recency with unread counts, Mark Read / Mark All Read, and direct jump |
| Notify modes and mute | 0492 | 🟡 | Header bell menu toggles All / Mentions / Mute (`WaddleNotifyMode`), sidebar mute indicators, evaluated in `should_notify` |
| Desktop notifications | | 🟡 | `notify-rust` desktop alerts gated by settings and XEP-0492 modes, plus `ashpd` portal notification actions (`OpenConversation`, `MarkConversationRead`, `AnswerCall`, `DeclineCall`); inline text reply is not supported |
| @-mentions, slash commands, extension commands | 0372, 0050, 0004 | 🟡 | Composer `@` mention & `/` suggestions, IME composition guard (`is_composing`), inline XEP-0050 dispatch, modal XEP-0004 form dialog blocking `text-private` / secret fields (`submit_safe_form_fields`) |
| Nick colors | 0392 | ✅ | Deterministic XEP-0392 HSL nick colors (`theme::nick_color`) and Polar Huddle 6-tint avatars (`avatar_tint_index`) |

## Presence and profile

| Feature | XEP(s) | Now | Notes |
| --- | --- | --- | --- |
| Presence picker, status message, auto-away | 0319 | ✅ | Automatic / Online / Away / DND + custom status in sidebar/profile (`urn:waddle:status-preference:0`), 10 m Away / 30 m XA based on window activity |
| Avatars: fetch, publish | 0084, 0153 | 🟡 | `ProfileDialogView` picks files via portal, resizes to `<= 512 px` PNG (`encode_avatar_png`), and publishes/clears via FFI; list/timeline rows currently render deterministic Polar initials avatars rather than decoded remote raster avatars |
| vCard / profile editor | 0292 | 🟡 | Own profile dialog edits full name, nickname, pronouns, note, mood, activity, tune; remote `PersonSheetView` loads peer vCard4 and PEP profile on open; background auto-lookup for unknown remote JIDs in timelines is not enabled |
| People view and profile sheet | 6121, 0055 | 🟡 | `PeopleView` lists roster contacts with status, searches XEP-0055 user directory, starts DMs/calls, and opens `PersonSheetView` |
| Mood, activity, tune | 0107, 0108, 0118 | 🟡 | Editable in `ProfileDialogView` (excludes `talking` activity so call state is never overwritten); displayed on `PersonSheetView` |
| Blocking, DND schedule | 0191 | 🚫 | No FFI verb yet |

## Media

| Feature | XEP(s) | Now | Notes |
| --- | --- | --- | --- |
| Upload, encrypted attachments | 0363, 0448 | 🟡 | `seal`/`open` AES-256/128-GCM with SHA-256 verification (`media::tests`), SSRF-safe slot PUT filtering sensitive headers (`Authorization`/`Cookie`/`Expires` on origin match only), bounded download + portal save; composer upload from XDG document portal works (`upload_to_slot`); clipboard paste upload not wired |
| Hardened image decoder | | ✅ | `decode_image_safe` restricts formats to PNG/JPEG/GIF/WebP (rejecting SVG) and checks 25 MP / 10,000 px limits before pixel allocation; UI raster image previews still use attachment file cards/save flow |
| GIF picker | | 🟡 | `GifPickerView` resolves `gif_proxy_origin` from `/api/auth/session`, searches `/api/giphy`, and inserts picked GIF URL; uses tenant web proxy |
| Stickers: send, packs | 0449 | 🟡 | `StickerPickerView` lists own packs and sends sticker message; sticker pack creation editor is not built |
| Link preview cards | urn:waddle:link-preview:0, 0511 | 🟡 | `MediaIndex` stores server previews bounded per account and renders title/description/safe external link cards in `ChatTimelineView` |

## Community & Calls

| Feature | XEP(s) | Now | Notes |
| --- | --- | --- | --- |
| Feed | 0472 | 🟡 | `FeedView` displays community feed posts with safe `http`/`https` link buttons and publishes new posts |
| Stories | 0501, 0470 | 🟡 | `FeedView` story buckets, 6 s auto-advance viewer, pause/next/prev, story creation, and read tracking; not run against a live server |
| Events and calendar, RSVP | xCal (`urn:waddle:*`) | 🟡 | `CalendarView` expands recurrences over 90 days (`expand_agenda_90_days`), shows Agenda & Month views, submits Going/Maybe/Declined RSVPs, and exposes owner create/delete controls |
| Admin console (owners) | `urn:waddle:admin:*` | 🟡 | `AdminView` (gated by `is_community_owner`) manages spaces, channels, users, room roles/affiliations, and occupant kicks |
| 1:1 Voice calls | 0353, 0166, 0215 | 🟡 | `CallEngine` state machine (`calls::tests`), caller trust filtering before opening call UI, `MediaSession` (`livekit` + `PlatformAudio` + XEP-0215 ICE servers), active-call HUD banner, and `CallsView` device/mute/hangup controls. Verified by unit & headless GPUI HUD/dialog tests; NOT verified against a live server, SFU, or real microphone/speaker hardware |
| Video, screen share, Muji group calls | 0272 | ❌ | 1:1 audio only in current release |

## Platform

| Feature | Now | Notes |
| --- | --- | --- |
| Device-flow sign-in, Secret Service, multi-account | ✅ | RFC 8628 discovery + local mock server test (`completes_device_flow_against_local_server`), `oo7` Secret Service persistence, 5-account LRU cap + multi-account rail (`ui::tests::multi_account_rail_sidebar_toggle_and_surfaces_render`) |
| Preferences, message order, notifications | ✅ | `PreferencesView` persists `$XDG_CONFIG_HOME/waddle/settings.json` (`0o600`), switches Appearance live between Night & Daylight, switches Chat/Social order |
| Polar Huddle design tokens | ✅ | `theme.rs` implements Night/Daylight `ThemeConfig` + `PolarTokens` + bundled SIL OFL fonts (`AtkinsonHyperlegibleNext`, `AtkinsonHyperlegibleMono`, `BricolageGrotesque`) |
| Keyboard shortcuts & Accessibility | 🟡 | `ShortcutsView`, Quick Switcher (`Ctrl+K`), conversation cycling (`Alt+Up/Down`), focus composer (`Ctrl+L`), ARIA `Role`s and `accessibility_label`s on key controls/landmarks (`#[gpui_kit::test]` verified); not audited with Orca screen reader or physical desktop |
| Single-instance D-Bus & Portals | 🟡 | `zbus` single-instance claim/activate and `ashpd` portal helpers compile and unit-test scheme/notification mapping; portal dialogs not exercised on a live desktop session |
| Push | 🚫 | Linux desktop runs live connections directly while open / backgrounded |
| Flatpak packaging | 🟡 | `flatpak/social.waddle.Waddle.yaml` updated for `org.freedesktop.Platform` `24.08` + `rust-stable` + `llvm21` + DRI/Wayland/PulseAudio/portals; `desktop-file-validate` and `appstreamcli validate --no-net` pass; `flatpak-builder` not run locally |

## Verification scope

- **Verified locally:** `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings` (0 warnings in `waddle-linux`), `cargo test --locked` (39/39 unit & headless `#[gpui_kit::test]` tests passing), `desktop-file-validate`, `appstreamcli validate --no-net`, `nix build --no-link .#linux`, `python3 server/scripts/test_ci_trigger_inputs.py`, and `cuenv sync ci --check -p apps/linux`.
- **Not verified locally:** end-to-end live XMPP server/room/DM traffic, browser OAuth click-through, live notification daemon, PipeWire/PulseAudio hardware calls against a LiveKit SFU, or `flatpak-builder`.
