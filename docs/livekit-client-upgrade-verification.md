# LiveKit client upgrade verification

Issues: #2107 (web), #2108 (Android), #3305 (Apple), #3306 (Linux).

## Plan

- Resolve the latest stable SDK releases at the start of work and review every intervening release note.
- Update the existing manifest pins and lockfiles using each workspace's package manager.
- Check call lifecycle and SDK API changes, especially audio processor reuse, ICE configuration, and native framework resolution.
- Run workspace build, lint, typecheck, and test checks; compare web bundle and Android APK sizes.
- Verify against LiveKit server v1.13.11 only: 1:1 and group calls with reconnect on web, Android, macOS and iPhone, web screen share/noise filtering/background effects, and a 1:1 Linux audio call. Record the evidence and any outstanding device or environment checks separately from build results.
