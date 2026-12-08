# LiveKit client upgrade verification

Issues: #2107 (web), #2108 (Android), #3305 (Apple), #3306 (Linux).

## Plan

- Resolve the latest stable SDK releases at the start of work and review every intervening release note.
- Update the existing manifest pins and lockfiles using each workspace's package manager.
- Check call lifecycle and SDK API changes, especially audio processor reuse, ICE configuration, and native framework resolution.
- Run workspace build, lint, typecheck, and test checks; compare web bundle and Android APK sizes.
- Verify against LiveKit server v1.13.11 only: 1:1 and group calls with reconnect on web, Android, macOS and iPhone, web screen share/noise filtering/background effects, and a 1:1 Linux audio call. Record the evidence and any outstanding device or environment checks separately from build results.

## Versions and release-note review (2026-12-09)

Latest stable versions were checked against the package registries and upstream
releases at implementation time, rather than using the December 6 snapshots
in the issues.

| Client | Previous | Selected | Release notes reviewed |
| --- | --- | --- | --- |
| Web SDK | 2.21.0 | 2.26.3 | [JS releases](https://github.com/livekit/client-sdk-js/releases): 2.22.0–2.22.4, 2.23.0, 2.24.0–2.24.1, 2.25.0, 2.26.0–2.26.3 (including 2.26.1, marked prerelease upstream) |
| Track processors | 0.7.2 | 0.9.0 | [Processor releases](https://github.com/livekit/track-processors-js/releases): 0.8.0–0.8.3, 0.9.0 |
| Android | 2.27.0 | 2.31.0 | [Android releases](https://github.com/livekit/client-sdk-android/releases): 2.28.0–2.28.2, 2.29.0–2.29.2, 2.30.0, 2.31.0 |
| Apple | 2.19.0 | 2.21.0 | [Swift releases](https://github.com/livekit/client-sdk-swift/releases): 2.20.0, 2.20.1, 2.21.0 |
| Linux | 0.12.1 | 0.13.0 | [0.12.2](https://github.com/livekit/rust-sdks/releases/tag/livekit/v0.12.2), [0.13.0](https://github.com/livekit/rust-sdks/releases/tag/livekit/v0.13.0) |

### Compatibility decisions

- Web: upstream now releases owned audio contexts and destroys processors on
  disconnect. Waddle does not retain capture tracks across rooms: it creates a
  new room, seeds persisted processor preferences and reconciles on local track
  publication. Keep the full `Room` import. Track-processors' constructor-only
  options stay at construction, and its MediaPipe pin remains 0.10.14.
  Confidence-based alpha blending is the new upstream default.
- Android: explicit nonempty ICE lists remain authoritative; absent lists allow
  LiveKit's server-provided ICE configuration. Waddle uses its own join tokens,
  not the SDK caching token source or data-stream APIs, and does not opt into
  single-PC mode. Match JNA 5.19.1 to LiveKit's FFI 0.13.2; the existing arm64
  release filter and JNA AAR handling are unchanged.
- Apple: Swift tools 6.2 requires Xcode 26+. Both GitHub Apple workflows last
  observed on December 8 used Xcode 26.1.1; local Xcode is 27.2. The resolved
  package set includes FFI 0.13.4 and WebRTC 150.7871.10. Signalling moves to
  Network.framework; the default single-PC mode negotiates and falls back as
  needed. The delegate and connect option APIs Waddle uses remain.
- Linux: 0.13.0 fixes/changes the reconnect and video paths; the audio session
  API remains applicable. The new libwebrtc archive tag `webrtc-a6e4448`
  (from locked `webrtc-sys-build` 0.3.22) is pinned consistently in Nix and
  Flatpak with [upstream release asset digests](https://github.com/livekit/rust-sdks/releases/tag/webrtc-a6e4448).
  The existing local `livekit-net` patch is retained.

## Web verification

- `bun run build`: passed, including Astro check (592 files, zero errors and
  zero warnings). The first attempt on the unmodified branch exposed stale,
  ignored Panda output from an earlier version; regenerating the directory
  resolved it without a tracked source change.
- `bun run lint`: passed (including WASM generation and Knip).
- Focused engine, AI-filter and background-effect tests: 82 passed.
- `bun run test`: 4,996 passed, zero failed (411 files).
- A local, official `livekit/livekit-server:v1.13.11` Docker SFU with dev
  credentials and loopback ICE was exercised from headless Chrome using a
  temporary Vite fixture that instantiates Waddle's actual `CallEngine`.
  Two and three independent participants published and received A/V RTP,
  a simulated signalling interruption emitted reconnecting then connected,
  and remote screen-share video decoded. RNNoise and background processors
  were attached again after leaving and joining. Remote video screenshots
  showed the blur and then the catalog-image replacement using fake camera
  capture; no third-party asset requests or Waddle processor errors occurred.
  This is synthetic-device smoke coverage, not a production TURN or hardware
  qualification.
- Bundle comparison: identical minified Vite CallEngine fixture, swapping only
  the installed old/new SDK package resolutions (decimal kB, gzip in
  parentheses). Main call entry: 522.66 (136.17) → 604.81 (160.38),
  +82.15 (+24.21) kB. Lazy background processor chunk: 159.83 (47.66) →
  166.93 (49.99), +7.10 (+2.33) kB. These are call-path bundle chunks, not
  the entire deployed app; MediaPipe and denoiser asset versions are unchanged.
- Independently measured receiver-side PCM through a Web Audio analyser using a
  prerecorded synthetic speech input on the RNNoise-enabled participant.
  Peak RMS was 0.134 both before and after rejoin, with 92/100 and 93/100
  non-silent sample windows respectively; the remote audio tracks stayed live.
  This proves the filter path was not merely attached but transmitting
  non-silent audio on both joins (not a denoising-quality benchmark).

## Android verification

- Official Maven release and SDK notes verified; no Waddle media-controller
  API changes required.
- Both baseline and upgraded FOSS preview APKs built locally via Gradle on
  JDK 21 / Android SDK 37, including Kotlin compilation, R8, and release
  vital lint. Size: 20,372,780 → 22,365,601 bytes (+1,992,821 bytes,
  +9.78%). Both comparison builds omit Waddle's Rust JNI library, which
  was unavailable locally, and use unstripped native libraries because the
  pinned NDK was not installed. This is a controlled non-shippable APK size
  comparison, not a production distribution measurement.
- Upgraded APK contained only arm64 native libraries, one JNA dispatcher
  and the new `liblivekit_ffi.so` (1,593,576 bytes). Official AAR arm64
  library size grew by 1,767,584 bytes raw (932,750 bytes compressed).
- 73 focused call-package JVM tests passed across six suites; both FOSS and
  Play runtime classpath guards and the native telemetry contract passed.
- Detekt and FOSS/Play debug lint passed. Full local JVM suites: 922/922 core, 649/650 FOSS, 649/650 Play.
  Both app suites differed only at the same `CallScreenshotTest.banners`
  light golden on macOS (maximum channel delta 2 RGB). The README
  documents Linux x86_64 as the reference rendering environment; no visual
  source changed and no golden was regenerated.
- Physical-device 1:1/group media and reconnect against v1.13.11 are
  **outstanding**: no Android device or emulator was available.

## Linux verification

- Locked dependency fetch and metadata, `cargo fmt`, and upstream WebRTC
  tag/digest parity checked.
- Host macOS cannot build GTK/libadwaita Linux app. An isolated Ubuntu 26.04
  ARM64 container with Rust 1.98.1, clang 21, GTK 4.22 and libadwaita 1.9
  ran the checks against the checksum-verified ARM64 WebRTC archive:
  `cargo check --locked --offline` and
  `cargo clippy --locked --offline --all-targets -- -D warnings` passed.
- `cargo test --locked --offline`: 540 passed, zero failed, seven ignored
  display-dependent GTK tests.
- A temporary harness importing Waddle's actual `MediaSession` ran two
  Linux processes against the local v1.13.11 SFU with isolated PulseAudio
  synthetic microphones and null sinks. Both connected and published audio.
  The receiver PCM in A contained B's 733 Hz tone (amplitude 1480.9 versus
  A's own 437 Hz at 1.6); B contained A's 437 Hz tone (1633.3 versus B's
  own 733 Hz at 0.8). Real bidirectional audio passed. SDK logged Opus
  bundle-parameter collision and playout-underflow warnings; decoded audio
  was verified despite them. No physical desktop/microphone was used.
- Desktop and AppStream metadata validators passed. The x86_64 archive digest
  was checked against upstream metadata; a Flatpak package was not built.

## Apple verification

- `xcodegen` generated the project and `xcodebuild -resolvePackageDependencies`
  resolved all three matching LiveKit packages. No unrelated lock changes.
- 17 Bun update-feed checks, the Apple native telemetry contract and all
  2,589 WaddleKit Swift tests passed.
- The first local app link exposed a stale ignored Rust FFI XCFramework
  missing symbols from unrelated XMPP changes on main. Rebuilding the
  locked macOS arm64 slice resolved the link without tracked changes.
- Waddle-macOS real SFU capture/media tests: 19 passed, zero skipped/failing
  against v1.13.11. Covered microphone processing, generated screen-share
  tracks, two- and three-participant join/leave, controller room
  replacement/rejoin, ICE overrides, invalid token and server close.
- Added an opt-in SFU regression test at the same media seam. The final
  test passed in 8.385 seconds: a 1:1 quick reconnect preserves the
  participant and publication IDs (including a fresh third receiver); a
  three-party full reconnect restores a new matching publication ID on
  both receivers. Inbound RTP bytes increase on the real hosted receiver
  views after each reconnect. This covers the SDK, Waddle's delegate
  adapter and receiving media controllers with synthetic screen capture.
- A full local macOS app suite was attempted and stopped after 221
  passing tests and 12 unrelated UI snapshot failures in the Xcode 27.2
  host environment, while slow conversation performance tests were running.
  No snapshots were changed. The complete platform CI suite is separate.
- A physical iPhone is **outstanding**: no device or iOS simulator runtime
  was available locally.

## Review and CI

The independent standards and ticket-spec reviews found no actionable
implementation defects; the reconnect test was strengthened to avoid
false positives from quick-to-full fallback or stale cached track metadata,
then both review lenses returned CLEAN. Automated source verification
does not waive the remaining Android/iPhone device acceptance gates.

CI on the SDK-bump commits:

- [Chat queue checks](https://github.com/waddle-social/waddle/actions/runs/48183793010)
- [Android queue checks](https://github.com/waddle-social/waddle/actions/runs/48183805521)
- [Linux queue checks](https://github.com/waddle-social/waddle/actions/runs/48183819771)
- [Apple full platform build and tests](https://github.com/waddle-social/waddle/actions/runs/48183825196)

No production SFU rollout was performed as part of these client changes.
