# Waddle Flutter

An independent Flutter app backed directly by the shared Rust XMPP client. It targets
**Android** and **Linux / Wayland** (with clean web transport stubs preserved under analysis). On Android it installs alongside the
Kotlin app in `apps/android`. This app uses `social.waddle.flutter`,
its own credential namespace, storage, resource identity and push registration.

| Layer | Owner |
| --- | --- |
| Material You UI, navigation and presentation | Flutter/Dart |
| Authentication, account lifecycle, reconnect, views and durable outbox | Dart application runtime |
| XMPP authentication, protocol operations and signaling | Shared Rust XMPP client |
| Message identity, archive authority, deduplication and mutations | Shared Rust timeline |
| Android and Wayland protocol binding | Direct `dart:ffi` to `waddle-flutter-runtime` (`apps/flutter/rust`) |
| Browser protocol transport stubs | Stubbed/JS interop layer kept clean under analyzer |
| Files, secure credentials, notifications and call media | Flutter platform plugins and Dart adapters |

There is no dependency on the Kotlin application's AppGraph, stores, services,
JNI bindings, platform views or presentation channels. The small Java `FlutterActivity` shell lazily retains the Flutter engine across
activity destruction so a call service can keep it alive. Platform plugins may
contain their own native implementations. The original app's package and private files are
never opened by this app.

## Interface

The Night and Daylight themes follow the web client’s Polar Huddle design.
Bricolage Grotesque headings, Atkinson Hyperlegible body and monospace text,
and Waddle’s penguin artwork are bundled for offline use. Android wallpaper schemes,
text scaling, reduced animation, adaptive navigation and restored navigation are
supported. Room chat uses compact sender groups and a bottom composer in both
reading orders, with formatting, attachments and safety details on demand.

The UI includes multi-account simultaneous `AccountPool` sessions (up to five live
sessions with LRU parking), XEP-0156 domain/address sign-in, server selection and
desktop `ServerRail` indicators, device-flow sign-in, Space artwork and remote room
linking, room passwords and read-only voice notices, XEP-0191 blocking, XEP-0045
mediated invitations, rooms, DMs, pinned DMs, nested threads (`urn:waddle:threads:0`),
a searchable Threads view, the community feed, stories, calendar events (7-day agenda,
presets, `webcal://` external links, attendance filters), rich composition, RFC 5122
`xmpp:` mentions, reactions, message actions, moderation, encrypted attachments,
remote-media trust controls, GIFs/stickers, profiles/status, delegated co-hosted
tenant administration, and voice/video calls with XEP-0108 `"In a call"` activity,
lifecycle reporting, dynamic room call mixer discovery, media issue recovery banners,
and 2-second desktop overlay HUD auto-fade. Dart orchestrates these features through
typed Rust operations; Rust remains the protocol authority. LiveKit's Flutter SDK
owns media rendering and capture.

The [feature coverage matrix](FEATURE_PARITY.md) describes the shared workflows and their platform verification.

## Runtime boundaries

`lib/transport` provides the same asynchronous RPC/event interface on native and
web. Native requests enter a typed C ABI dispatcher and Tokio tasks; Dart never
blocks on a network operation or receives callbacks from arbitrary Rust threads.
Opaque handles, request IDs, generations and event sequences fence retired
sessions. Buffers are explicitly freed. Browser builds load a matched pair of
`wasm-pack --target web` JavaScript and WASM files under `web/rust`.

`lib/runtime` owns independent session/application state. Credentials and durable
account data use this app's secure store. UI snapshots exclude credentials,
media tokens and attachment encryption keys. Account changes fence every async
operation and clear private views, media and cached files. Browser tabs use separate resource identities. Native XMPP stream
resumption is disabled until this application persists/reuses resume state.

The shared Rust timeline validates archive authority and mutation actors before
projecting a message. Conversation controllers preserve visible-view/read-edge
ownership, threads, paging, durable origin IDs, acknowledgement/echo races and
Unicode mention offsets. Encrypted transfers validate HTTPS slots, allowed
headers, AES-GCM authentication and hashes before exposing bytes to a viewer.

Notifications use independent push identities. Android supports UnifiedPush,
optional Firebase Cloud Messaging and an optional foreground connection. The browser uses a separate Web Push worker.
A process owner coordinates plugin-created background engines with the visible
application before restoring credentials or opening a connection. Inline replies
use the same durable conversation send path.

To build with Google Play push, provision a Firebase Android app for
`social.waddle.flutter` and supply all four Gradle properties or environment
variables: `WADDLE_FIREBASE_PROJECT_ID`, `WADDLE_FIREBASE_APP_ID`,
`WADDLE_FIREBASE_API_KEY`, and `WADDLE_FIREBASE_SENDER_ID`. Configure the
matching FCM application at the XMPP push service. A configured Android build
defaults to FCM and offers UnifiedPush in Settings. With the four values unset,
the APK contains no Firebase SDK. Incoming FCM data messages carry the RFC 8291
ciphertext of the notification envelope.

## Live calendar subscriptions

In Calendar, copy the private community calendar feed URL or launch it directly as
a `webcal://` link in an external calendar application.

When signed in with an HTTP session, `calendar.issueSubscription` requests
`GET /api/calendar/community-feed-url?community_jid=...` against the server origin,
normalizes `http://` and `https://` feed links to `webcal://` for external handoff,
and falls back cleanly when the deployment does not expose a feed endpoint. Revoking
live feed tokens via `calendar.revokeSubscription` currently reports `unsupported`.

## Development

Enter `nix develop .#flutter` from the repository root for this app's independent
toolchain. It includes Flutter 3.47 (Dart 3.13), the repository's pinned Rust,
JDK 21, CMake and Ninja. Android builds use NDK `28.2.13676358` and Android API 26
or newer. The SDK setup helper writes only this application's local configuration.

```sh
cd apps/flutter
flutter pub get --enforce-lockfile
../../scripts/build-flutter-rust.sh --host
WADDLE_FLUTTER_RUNTIME_LIBRARY="$PWD/rust/target/debug/libwaddle_flutter_runtime.so" flutter test
```

For Wayland, start a desktop session with a Secret Service keyring for storing
credentials. Desktop notifications use the session notification daemon while
Waddle is running. The build bundles the Rust runtime and native plugins beside
the executable.

```sh
cd apps/flutter
flutter pub get --enforce-lockfile
GDK_BACKEND=wayland flutter run -d linux
```

To build an optimized desktop bundle, run `flutter build linux --release`
from the Flutter app directory. On x86_64 the executable is
`build/linux/x64/release/bundle/waddle_flutter`. Keep `lib`, `libexec` and `data`
beside it. The x86_64 CI archive uses a dynamic loader and shared libraries
from the repository's pinned Nix store. To run the archive on another x86_64
Wayland desktop, install Nix with flakes enabled, check out the Git revision
that produced the archive, and run the following from the repository root.
Use the same shell on NixOS and on other Linux distributions with Nix installed.

```sh
mkdir -p waddle-linux
tar -xzf waddle-linux-x64.tar.gz -C waddle-linux
nix develop .#flutter --command env GDK_BACKEND=wayland ./waddle-linux/waddle_flutter
```

The bundled FFmpeg records video stories with H.264 and PulseAudio. Wayland screen sharing
uses the session's ScreenCast portal and PipeWire. To test actual frames and
consent cleanup on a disposable compositor, run this from the repository root.

```sh
nix develop .#flutter --command bash scripts/flutter-wayland-capture-smoke.sh
```

For a two-participant call, set `WADDLE_LIVEKIT_FIXTURE` to the path of a
local JSON file before running the same command. The viewer decodes the
shared screen and samples the synthetic camera with replacement, blur and
effects disabled. The test also changes live microphone processing and remote
playback gain, then reads the RTP statistics. A second call injects speech and
noise into a private microphone and measures the decoded output with RNNoise,
DTLN and filtering disabled. It also switches the filtered microphone to a
second isolated input.
Supply `publisher` and `viewer` objects, each with `url` (a `wss://` address),
`room`, `identity` and a short-lived `token`. Use distinct identities in the
same room with permission to publish and subscribe. For a private test CA,
set the optional top-level `cert` field to its absolute PEM file path.

For an independent Android APK, run these commands from the repository root.
Gradle builds the Rust libraries for arm64 and x86_64 as part of the app build.
After SDK setup, `flutter run -d <device-id>` from `apps/flutter` uses the same
Gradle integration.

```sh
scripts/setup-flutter-android.sh
scripts/flutter-ci.sh apk
```

The verified profile APK is `apps/flutter/build/artifacts/waddle-flutter.apk`.
Profile mode uses ahead-of-time compilation and the committed public preview
keystore for consistent upgrades across CI runs; it is not a production signing
key. Release signing must be configured separately. The artifact is preserved
when the emulator smoke test rebuilds its test application.

GIF search uses the Waddle chat proxy for the default production account and
the server origin for custom accounts. To configure a different proxy, add
`--dart-define=WADDLE_GIF_PROXY_ORIGIN=https://gif.example` to the Flutter build.
Use an HTTPS origin without credentials, a path, query or fragment; local web
development may also use HTTP.
Uploads are limited to 10 MiB of transmitted data, including the encryption tag;
custom servers may impose a lower limit.
For web:

```sh
scripts/build-flutter-rust.sh --web
scripts/flutter-ci.sh web
```

Serve `apps/flutter/build/web` over HTTPS or localhost. The Flutter application
and its Rust WASM assets must be served together. Do not copy the chat app's
Vite-specific WASM glue into this app. Cross-origin attachment hosts must allow
the web app's origin to fetch image data so previews can verify integrity.

## Verification and delivery

The standalone CI lane builds Rust for Android arm64/x86_64, host FFI and browser
WASM; checks Rust formatting/warnings/tests and Flutter analysis/tests; produces
the independent APK, web build and inspectable design previews. The boundary
check rejects changes to the original Kotlin app and its build pipeline.

Tests exercise real C ABI WebSocket authentication, messages, acknowledgements
and retirement; Dart/native ABI conversion and Rust timeline trust; account
handoff, authentication cancellation and stale operations; encrypted transfers;
call permission/SID races; and the UI in light/dark/wallpaper colors, wide panes,
320px/2× text, both reading orders and keyboard/reply/mention layouts. Android
and headless Weston smoke tests exercise the standalone bootstrap, secure storage
and packaged Rust library under their respective operating systems.

To export synthetic UI previews:

```sh
flutter test test/layout_test.dart --dart-define=WADDLE_PREVIEW_DIR=build/design-previews
```

The Wayland media tests exercise portal teardown, MP4 recording and remote
screen-share decoding. Notification wakeups through a deployed distributor,
physical camera performance and external file viewers require testing on the
target devices.

Room edits and retractions use archive author identities and immutable presence
attribution captured when a live message arrives. A target with a known stable
author rejects an unstamped actor, even when a mutation arrives before history.
The Flutter adapter opts into this stronger policy; existing adapters keep their
prior default until they provide live identity stamps.
Genuinely anonymous histories retain nickname-bound behavior; the current client
facades do not expose XEP-0421 occupant IDs, so nickname reuse in those anonymous
histories cannot be proven or retroactively resolved.
