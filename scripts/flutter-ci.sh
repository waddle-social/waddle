#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
FLUTTER_RUST_DIR="$REPO_ROOT/apps/flutter/rust"
MODE="${1:-}"

case "$MODE" in
  rust)
    python3 "$FLUTTER_RUST_DIR/crates/waddle-flutter-runtime/scripts/generate_dispatch.py" --check
    (
      cd "$FLUTTER_RUST_DIR"
      cargo fmt --check
      cargo clippy --locked --workspace --all-targets -- -D warnings
      cargo test --locked --workspace --all-targets
    )
    (
      cd "$REPO_ROOT/server"
      cargo fmt --check -p waddle-xmpp-client-ffi
      cargo clippy --locked -p waddle-xmpp-client-ffi --all-targets -- -D warnings
      cargo test --locked -p waddle-xmpp-client-ffi --lib
    )
    ;;
  analyze)
    bash "$REPO_ROOT/scripts/flutter-boundary-check.sh"
    bash "$REPO_ROOT/scripts/check-native-remote-telemetry.sh" --all
    (
      cd "$REPO_ROOT/apps/flutter"
      dart format --output=none --set-exit-if-changed lib test
      flutter analyze --fatal-infos
    )
    ;;
  test)
    bash "$REPO_ROOT/scripts/build-flutter-rust.sh" --host
    export WADDLE_FLUTTER_RUNTIME_LIBRARY="${WADDLE_FLUTTER_RUNTIME_LIBRARY:-$FLUTTER_RUST_DIR/target/debug/libwaddle_flutter_runtime.so}"
    python3 "$FLUTTER_RUST_DIR/crates/waddle-flutter-runtime/scripts/smoke_library.py" "$WADDLE_FLUTTER_RUNTIME_LIBRARY"
    (cd "$REPO_ROOT/apps/flutter" && flutter test --dart-define=WADDLE_PREVIEW_DIR="$REPO_ROOT/apps/flutter/build/design-previews")
    ;;
  apk)
    bash "$REPO_ROOT/scripts/build-flutter-rust.sh" --android
    for FLUTTER_ABI in arm64-v8a x86_64; do
      test -f "$REPO_ROOT/apps/flutter/android/app/src/main/jniLibs/$FLUTTER_ABI/libwaddle_flutter_runtime.so"
    done
    COMMIT_TIME="$(cd "$REPO_ROOT" && git show -s --format=%ct HEAD)"
    BUILD_NUMBER=$((COMMIT_TIME / 60))
    BUILD_NAME="pr-$(cd "$REPO_ROOT" && git rev-parse --short=12 HEAD)"
    rm -f "$REPO_ROOT/apps/flutter/build/artifacts/waddle-flutter.apk"
    (
      cd "$REPO_ROOT/apps/flutter"
      flutter build apk --profile --no-pub \
        --target-platform android-arm64,android-x64 \
        --build-number "$BUILD_NUMBER" \
        --build-name "$BUILD_NAME"
    )
    APK_PATH="$REPO_ROOT/apps/flutter/build/app/outputs/flutter-apk/app-profile.apk"
    python3 "$REPO_ROOT/scripts/flutter-verify-apk.py" "$APK_PATH" "$BUILD_NUMBER" "$BUILD_NAME"
    mkdir -p "$REPO_ROOT/apps/flutter/build/artifacts"
    cp "$APK_PATH" "$REPO_ROOT/apps/flutter/build/artifacts/waddle-flutter.apk"
    ;;
  *)
    echo "Usage: $0 {rust|analyze|test|apk}" >&2
    exit 2
    ;;
esac
