# Waddle for Linux

A native GPUI + `gpui-kit` desktop client in Rust, built on the shared client core (`server/crates/waddle-client-session` and `server/crates/waddle-xmpp-client-ffi`) following ADR-0019.

## Status

- **Sign-in:** RFC 8628 device flow against any Waddle/XMPP server (`/.well-known/host-meta` WebSocket/API discovery, provider selection, verification URL opened through XDG portals, polling with exponential slow-down).
- **Multi-account & Secret Service:** credentials stored in Secret Service (`oo7`), up to five live concurrent sessions (`AccountKey = sha256(origin\njid)[..16]`) with LRU parking when above cap, a left account rail with unread badges and connection rings (`Ctrl+1..9`, `Ctrl+Shift+[ / ]`), per-account files (`$XDG_STATE_HOME/waddle/outbox-<key>.json`, `followed-spaces-<key>.json`), and "Stay connected in background" setting.
- **Shell & Theme:** responsive workspace with collapsible sidebar (`Ctrl+\`), Polar Huddle Daylight and Night palettes (`src/theme.rs`) following the system appearance portal or Preferences override, plus bundled Atkinson Hyperlegible Next/Mono and Bricolage Grotesque fonts.
- **Messaging & Timeline:** rooms, DMs, threads and sub-threads, virtualized `MessageScroller` in Chat (newest bottom) or Social (newest top) order, paged MAM archive history (XEP-0313), replies (XEP-0461), reactions (XEP-0444), message edits (XEP-0308), retractions (XEP-0424), moderator removal (XEP-0425), Jev safety score pills, pinned messages (`urn:waddle:pin:0`), `/me` actions (XEP-0245), read markers (XEP-0333 / XEP-0490), persistent outbox with retry/discard (`outbox-<key>.json`), typing states (XEP-0085), and XEP-0394 formatting spans with clickable `http`/`https` links.
- **Composer & Extensions:** multiline composer with IME composition guard (`is_composing`), inline formatting toolbar (Bold, Italic, Strikethrough, Code, Code Block, Quote; `Ctrl+B`, `Ctrl+I`), `@`-mention and slash-command autocomplete, and XEP-0050 ad-hoc command execution including XEP-0004 data forms (with `text-private` / secret field blocking).
- **Media:** XEP-0363 HTTP upload + XEP-0448 AES-GCM encrypted attachments (portal file picker, bounded download/decrypt, portal save), 25 MP pre-allocation hardened `image` decoder (PNG/JPEG/GIF/WebP only), GIF picker (`/api/giphy` via tenant `gif_proxy_origin` or server origin), XEP-0449 sticker picker & pack import, and XEP-0511 link preview cards.
- **Spaces, Rooms & Federation:** room and group-DM creation, room details (owner settings diff-PATCH, member affiliations/roles/kick/ban, hats, bots, leave, delete), remote server/Space browsing (XEP-0503 / PubSub), followed Space persistence (`followed-spaces-<account_key>.json` via `WaddleFollowedSpaceStore`), and server/Space removal.
- **Community Surfaces:** Inbox overview (XEP-0430) with unread counts and jump-to-conversation, Community Feed (XEP-0472) & Stories (XEP-0501 / XEP-0470) with 6s auto-advancing viewer, Calendar (xCal 90-day expanded agenda + month grid, RSVP, owner event CRUD), People directory & vCard4/PEP profile editor & contact sheet (mood/activity/tune, XEP-0084 avatar upload/remove), and owner-only Admin Console (`urn:waddle:admin:*`).
- **Voice Calls (1:1 Audio):** XEP-0353 invitations + XEP-0166 LiveKit sessions using `livekit` + `PlatformAudio` over PipeWire/PulseAudio/ALSA and XEP-0215 ICE servers, active-call HUD banner, and dedicated Calls dialog (`CallsView`) with timer, mute, and audio device selection.
- **Platform & Accessibility:** D-Bus single-instance activation (`zbus`), XDG portals (`ashpd`) for URLs, files, and dark/light preference monitoring, desktop notifications (`notify-rust`), keyboard shortcuts (`Ctrl+K` quick switcher, `Ctrl+L` focus composer, `Ctrl+F` search, `Ctrl+,` preferences, `Ctrl+?` shortcuts dialog, `Alt+Up/Down` switch conversation), and semantic ARIA `Role` + `accessibility_label` annotations.

## Build

Enter the Linux Nix dev shell (provides Vulkan/Wayland/X11 libs, Clang/LLVM 21+ for LiveKit/libwebrtc C++ bridges, and validation tools):

```sh
nix develop .#linux
cd apps/linux
cargo run
```

LiveKit links `libwebrtc` through `webrtc-sys-build`, which downloads the pinned prebuilt archive on first build (override with `LK_CUSTOM_WEBRTC` when building offline).

## Checks

CI checks defined in `apps/linux/env.cue`:

```sh
nix develop .#linux --command bash -lc 'cd apps/linux && cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked'
nix develop .#linux --command desktop-file-validate apps/linux/data/social.waddle.Waddle.desktop
nix develop .#linux --command appstreamcli validate --no-net apps/linux/data/social.waddle.Waddle.metainfo.xml
nix build --no-link .#linux
cuenv sync ci --check -p apps/linux
```

UI surface tests use GPUI's headless test harness (`#[gpui_kit::test]`) directly inside `cargo test --locked` without needing an X11/Xvfb display server.

## Flatpak

`flatpak/social.waddle.Waddle.yaml` targets `org.freedesktop.Platform` `24.08` with `org.freedesktop.Sdk.Extension.rust-stable` and `org.freedesktop.Sdk.Extension.llvm21` (`--device=dri`, `--socket=wayland`, `--socket=fallback-x11`, `--socket=pulseaudio`, `--share=network`, and portal access for files/notifications/secrets). `flatpak-builder` has not been run locally and `cargo-sources.json` is not committed.

## Layout

| Path | What |
|---|---|
| `src/main.rs` | Application entrypoint, single-instance claim, asset loader, `Root` window creation, Tokio shutdown |
| `src/theme.rs` | Polar Huddle Daylight/Night `ThemeConfig` + `PolarTokens`, bundled font registration, XEP-0392 nick colors |
| `src/core/runtime.rs` | Dedicated Tokio runtime and client/media shutdown registry |
| `src/core/http.rs` | SSRF-hardened `reqwest` clients, loopback-only HTTP rule for dev servers, bounded transfer fetch, safe external URL check |
| `src/core/storage.rs` | Private XDG state/config path helpers (`0o700`) and atomic file writes (`0o600`) |
| `src/core/settings.rs` | Persistent app preferences (`Appearance`, `MessageOrder`, `ServersView`, notifications, stay connected) |
| `src/core/auth.rs` | `ServerUrl` validation, `/.well-known/host-meta` discovery, RFC 8628 device authorization client |
| `src/core/keyring.rs` | Secret Service credential store (`oo7`) |
| `src/core/accounts.rs` | Deterministic `AccountKey`, `Standing`, LRU live-session cap (`LIVE_CAP = 5`), `AccountsRegistry` |
| `src/core/reconnect.rs` | Reconnect state machine with jittered 1s–60s backoff, focus recovery, and manual retry |
| `src/core/session/mod.rs` | `AppCoordinator`, `AccountState`, session spawn/disconnect, conversation keys & history adaptation |
| `src/core/session/calls.rs` | XEP-0353/0166 `CallEngine`, XEP-0215 ICE server mapper, LiveKit + `PlatformAudio` `MediaSession` |
| `src/core/session/community.rs` | Inbox (XEP-0430), Feed/Stories (XEP-0472/0501), xCal 90-day expansion, owner Admin models |
| `src/core/session/media.rs` | XEP-0448 AES-GCM seal/open, XEP-0363 slot upload filter, bounded download, 25 MP image decoder, GIPHY proxy, `MediaIndex` |
| `src/core/session/messaging.rs` | Persistent outbox, XEP-0394 markup parsing & index, slash commands, XEP-0004 safe form submit, pins/typing/notify helpers |
| `src/core/session/presence.rs` | Presence mode & 10m/30m auto-away, 512px PNG avatar resize, XEP-0107/0118 mood & tune formatting |
| `src/core/session/rooms.rs` | Room slugifier, owner config diff, affiliation rules, file-backed `FollowedSpaceFileStore` |
| `src/platform/portals.rs` | `ashpd` open URI, file chooser, appearance change stream, and `notify-rust` notifications |
| `src/platform/single_instance.rs` | `zbus` single-instance activation service (`social.waddle.Waddle`) |
| `src/ui/app.rs` | `AppModel` GPUI entity bridging FFI/portal events to reactive UI state and async session actions |
| `src/ui/shell.rs` | Main window layout: multi-account rail, sidebar, active call HUD, navigation, toast/reconnect banners, modal host |
| `src/ui/auth_view.rs` | Multi-step device-flow sign-in view |
| `src/ui/shortcuts.rs` | Global keybinding definitions and shortcut table |
| `src/ui/chat/` | `ChatWorkspaceView`, `ChatHeaderView` (pins, search, notify mode, 1:1 call button), `ChatTimelineView`, `ChatComposerView` |
| `src/ui/media.rs` | `GifPickerView` and `StickerPickerView` |
| `src/ui/people.rs` | `PeopleView`, `ProfileDialogView`, and `PersonSheetView` |
| `src/ui/rooms.rs` | `CreateRoomView`, `RoomDetailsView`, and `RemoteServersView` |
| `src/ui/inbox.rs`, `feed.rs`, `calendar.rs`, `admin.rs` | Inbox overview, Feed & Stories viewer, Calendar agenda/month/editor, Owner Admin console |
| `src/ui/calls.rs`, `dialogs.rs` | `CallsView`, `PreferencesView`, `ShortcutsView`, `QuickSwitcherView` |
| `src/ui/tests.rs` | Headless `#[gpui_kit::test]` UI integration suite |
| `data/`, `flatpak/`, `env.cue` | Desktop entry, AppStream XML, SVG icon, OFL fonts, Flatpak manifest, CI/task config |
