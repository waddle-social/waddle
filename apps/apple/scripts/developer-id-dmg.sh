#!/usr/bin/env bash
# Archive Waddle-macOS, sign it for Developer ID distribution, notarize it and
# put it in a disk image anyone can open.
#
# Usage:
#   ./apps/apple/scripts/developer-id-dmg.sh <output-directory>
#
# Environment:
#   ASC_KEY_PATH   App Store Connect API key file (.p8), Admin role
#   ASC_KEY_ID     its key ID
#   ASC_ISSUER_ID  its issuer ID
#   BUILD_NUMBER   CFBundleVersion for this build (default: project.yml's)
#   COMMIT         commit named in the file name (default: HEAD)
#
# Signing is Apple-managed: Xcode fetches the certificate and the Developer ID
# provisioning profile with the API key, so the key never has to leave Apple
# and nothing is imported into a keychain. That also means nothing here can
# sign the disk image itself; the notarization ticket is stapled to the app
# inside it, which is what Gatekeeper checks.
#
# Prerequisite: scripts/build-xcframework.sh --platform macos
#
# Output: <output-directory>/Waddle-<version>-<commit>.dmg, path on stdout.

set -euo pipefail

[[ $# -eq 1 ]] || { echo "usage: $0 <output-directory>" >&2; exit 64; }
: "${ASC_KEY_PATH:?}" "${ASC_KEY_ID:?}" "${ASC_ISSUER_ID:?}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
APPLE="$REPO_ROOT/apps/apple"
mkdir -p "$1"
OUT="$(cd "$1" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

TEAM="$(sed -n 's/^ *DEVELOPMENT_TEAM: *//p' "$APPLE/project.yml")"
COMMIT="${COMMIT:-$(git -C "$REPO_ROOT" rev-parse HEAD)}"
AUTH=(
  -allowProvisioningUpdates
  -authenticationKeyPath "$ASC_KEY_PATH"
  -authenticationKeyID "$ASC_KEY_ID"
  -authenticationKeyIssuerID "$ASC_ISSUER_ID"
)

echo "==> Archiving" >&2
xcodebuild archive \
  -project "$APPLE/Waddle.xcodeproj" \
  -scheme Waddle-macOS \
  -destination 'generic/platform=macOS' \
  -archivePath "$WORK/Waddle.xcarchive" \
  "${AUTH[@]}" \
  ${BUILD_NUMBER:+CURRENT_PROJECT_VERSION="$BUILD_NUMBER"} >&2

echo "==> Exporting for Developer ID (team $TEAM)" >&2
cat > "$WORK/ExportOptions.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>method</key><string>developer-id</string>
  <key>signingStyle</key><string>automatic</string>
  <key>teamID</key><string>$TEAM</string>
</dict>
</plist>
EOF
xcodebuild -exportArchive \
  -archivePath "$WORK/Waddle.xcarchive" \
  -exportPath "$WORK/export" \
  -exportOptionsPlist "$WORK/ExportOptions.plist" \
  "${AUTH[@]}" >&2

# The product is Waddle-macOS.app so both apps can share a module name; people
# install it as Waddle.app. The signature does not cover the bundle's name.
mkdir "$WORK/dmg"
APP="$WORK/dmg/Waddle.app"
ditto "$WORK/export/Waddle-macOS.app" "$APP"

# Release builds register for production push, so the signature has to carry
# the production APNs environment or the server's pushes never arrive.
ENTITLEMENTS="$(codesign -d --entitlements - --xml "$APP" 2>/dev/null | plutil -convert json -o - -)"
if [[ "$ENTITLEMENTS" != *'"com.apple.developer.aps-environment":"production"'* ]]; then
  echo "exported app is not signed for production push: $ENTITLEMENTS" >&2
  exit 1
fi

echo "==> Notarizing" >&2
ditto -c -k --keepParent "$APP" "$WORK/Waddle.zip"
xcrun notarytool submit "$WORK/Waddle.zip" \
  --key "$ASC_KEY_PATH" --key-id "$ASC_KEY_ID" --issuer "$ASC_ISSUER_ID" \
  --wait >&2
xcrun stapler staple "$APP" >&2
spctl --assess --type execute --verbose=2 "$APP" >&2

echo "==> Building disk image" >&2
VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP/Contents/Info.plist")"
DMG="$OUT/Waddle-$VERSION-${COMMIT:0:8}.dmg"
ln -s /Applications "$WORK/dmg/Applications"
hdiutil create -volname Waddle -srcfolder "$WORK/dmg" -format UDZO -ov "$DMG" >&2

echo "$DMG"
