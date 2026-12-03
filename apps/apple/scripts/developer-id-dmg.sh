#!/usr/bin/env bash
# Archive Waddle-macOS-Direct (the Mac app with its updater), sign it for Developer ID distribution, notarize it and
# put it in a signed disk image anyone can open.
#
# Usage:
#   ./apps/apple/scripts/developer-id-dmg.sh <output-directory>
#
# Environment:
#   DEVELOPER_ID_PROFILE  Developer ID provisioning profile for the app
#                         (.provisionprofile); the app uses push, so it needs one
#   ASC_KEY_PATH          App Store Connect API key file (.p8), for notarization
#   ASC_KEY_ID            its key ID
#   ASC_ISSUER_ID         its issuer ID
#   NOTARIZE              0 skips notarization, to try the signing locally
#   BUILD_NUMBER          CFBundleVersion for this build (default: project.yml's)
#   COMMIT                commit named in the file name (default: HEAD)
#   UPDATE_SIGNING_KEY_PATH  file holding the private Ed25519 key, base64, that
#                         signs the disk image as an update; without it the
#                         image is built but cannot be offered in the feed
#   UPDATE_FEED_URL       update feed the app reads (default: project.yml's);
#   UPDATE_PUBLIC_KEY     and the key its updates are signed with. Set both to
#                         try an update locally against a throwaway key.
#
# The team's "Developer ID Application" certificate and its private key must be
# in a keychain on the search list. Signing is manual here and automatic
# everywhere else: automatic signing has to development-sign the archive
# first, which on a fresh CI machine means minting a new development
# certificate on every run.
#
# Prerequisite: scripts/build-xcframework.sh --platform macos
#
# Output: <output-directory>/Waddle-<version>-<commit>.dmg, path on stdout,
# a matching .dSYM.zip for symbolication and, when signed as an update, a
# matching .update.json for update-feed.ts.

set -euo pipefail

[[ $# -eq 1 ]] || { echo "usage: $0 <output-directory>" >&2; exit 64; }
: "${DEVELOPER_ID_PROFILE:?}"
NOTARIZE="${NOTARIZE:-1}"
[[ "$NOTARIZE" == 0 ]] || : "${ASC_KEY_PATH:?}" "${ASC_KEY_ID:?}" "${ASC_ISSUER_ID:?}"

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"
APPLE="$REPO_ROOT/apps/apple"
IDENTITY="Developer ID Application"
mkdir -p "$1"
OUT="$(cd "$1" && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

TEAM="$(sed -n 's/^ *DEVELOPMENT_TEAM: *//p' "$APPLE/project.yml")"
COMMIT="${COMMIT:-$(git -C "$REPO_ROOT" rev-parse HEAD)}"

# Xcode finds a profile by name among the installed ones.
security cms -D -i "$DEVELOPER_ID_PROFILE" > "$WORK/profile.plist"
PROFILE_NAME="$(plutil -extract Name raw "$WORK/profile.plist")"
PROFILE_UUID="$(plutil -extract UUID raw "$WORK/profile.plist")"
PROFILES="$HOME/Library/Developer/Xcode/UserData/Provisioning Profiles"
mkdir -p "$PROFILES"
cp "$DEVELOPER_ID_PROFILE" "$PROFILES/$PROFILE_UUID.provisionprofile"

notarize() {
  [[ "$NOTARIZE" != 0 ]] || { echo "==> Skipping notarization of $(basename "$1")" >&2; return; }
  echo "==> Notarizing $(basename "$1")" >&2
  xcrun notarytool submit "$1" \
    --key "$ASC_KEY_PATH" --key-id "$ASC_KEY_ID" --issuer "$ASC_ISSUER_ID" \
    --wait >&2
  xcrun stapler staple "$2" >&2
}

echo "==> Archiving (team $TEAM, profile $PROFILE_NAME)" >&2
xcodebuild archive \
  -project "$APPLE/Waddle.xcodeproj" \
  -scheme Waddle-macOS-Direct \
  -destination 'generic/platform=macOS' \
  -archivePath "$WORK/Waddle.xcarchive" \
  CODE_SIGN_STYLE=Manual \
  CODE_SIGN_IDENTITY="$IDENTITY" \
  DEVELOPMENT_TEAM="$TEAM" \
  WADDLE_DEVELOPER_ID_PROFILE="$PROFILE_NAME" \
  ${UPDATE_FEED_URL:+WADDLE_UPDATE_FEED_URL="$UPDATE_FEED_URL"} \
  ${UPDATE_PUBLIC_KEY:+WADDLE_UPDATE_PUBLIC_KEY="$UPDATE_PUBLIC_KEY"} \
  ${BUILD_NUMBER:+CURRENT_PROJECT_VERSION="$BUILD_NUMBER"} >&2

echo "==> Exporting for Developer ID" >&2
BUNDLE_ID="$(/usr/libexec/PlistBuddy -c 'Print :ApplicationProperties:CFBundleIdentifier' "$WORK/Waddle.xcarchive/Info.plist")"
cat > "$WORK/ExportOptions.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>method</key><string>developer-id</string>
  <key>signingStyle</key><string>manual</string>
  <key>teamID</key><string>$TEAM</string>
  <key>signingCertificate</key><string>$IDENTITY</string>
  <key>provisioningProfiles</key>
  <dict><key>$BUNDLE_ID</key><string>$PROFILE_NAME</string></dict>
</dict>
</plist>
EOF
xcodebuild -exportArchive \
  -archivePath "$WORK/Waddle.xcarchive" \
  -exportPath "$WORK/export" \
  -exportOptionsPlist "$WORK/ExportOptions.plist" >&2

mkdir "$WORK/dmg"
APP="$WORK/dmg/Waddle.app"
ditto "$WORK/export/Waddle.app" "$APP"
codesign --verify --deep --strict "$APP"

# An app shipped without its updater, or with no key to check updates
# against, can never be updated from the feed again.
[[ -d "$APP/Contents/Frameworks/Sparkle.framework" ]] || { echo "exported app has no Sparkle.framework" >&2; exit 1; }
for key in SUFeedURL SUPublicEDKey; do
  [[ -n "$(/usr/libexec/PlistBuddy -c "Print :$key" "$APP/Contents/Info.plist" 2>/dev/null)" ]] \
    || { echo "exported app has no $key (see WADDLE_UPDATE_* in project.yml)" >&2; exit 1; }
done

# Release builds register for production push, so the signature has to carry
# the production APNs environment or the server's pushes never arrive.
ENTITLEMENTS="$(codesign -d --entitlements - --xml "$APP" 2>/dev/null | plutil -convert json -o - -)"
if [[ "$ENTITLEMENTS" != *'"com.apple.developer.aps-environment":"production"'* ]]; then
  echo "exported app is not signed for production push: $ENTITLEMENTS" >&2
  exit 1
fi

# The app carries its own ticket so it still opens offline once it has been
# copied out of the disk image.
ditto -c -k --keepParent "$APP" "$WORK/Waddle.zip"
notarize "$WORK/Waddle.zip" "$APP"

echo "==> Building disk image" >&2
VERSION="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$APP/Contents/Info.plist")"
DMG="$OUT/Waddle-$VERSION-${COMMIT:0:8}.dmg"
ln -s /Applications "$WORK/dmg/Applications"
hdiutil create -volname Waddle -srcfolder "$WORK/dmg" -format UDZO -ov "$DMG" >&2
codesign --sign "$IDENTITY" --timestamp "$DMG"
notarize "$DMG" "$DMG"
[[ "$NOTARIZE" == 0 ]] || spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG" >&2

# Keep the archive's matching symbols after the temporary archive is removed.
ditto -c -k --keepParent "$WORK/Waddle.xcarchive/dSYMs/Waddle.app.dSYM" "${DMG%.dmg}.dSYM.zip"

# Sparkle installs an update only if this signature matches the public key in
# the installed app. Signed last: stapling the ticket changes the file.
if [[ -n "${UPDATE_SIGNING_KEY_PATH:-}" ]]; then
  echo "==> Signing as an update" >&2
  BUILD_DIR="$(xcodebuild -project "$APPLE/Waddle.xcodeproj" -scheme Waddle-macOS-Direct -showBuildSettings 2>/dev/null \
    | sed -n 's/^ *BUILD_DIR = //p' | head -1)"
  # An archive leaves no Build/Products to walk up from, so cut the path instead.
  SIGN_UPDATE="${BUILD_DIR%/Build/Products}/SourcePackages/artifacts/sparkle/Sparkle/bin/sign_update"
  [[ -x "$SIGN_UPDATE" ]] || { echo "no sign_update at $SIGN_UPDATE" >&2; exit 1; }
  # Each value on its own line: a command that fails inside a here-document
  # does not stop the script, and an unsigned feed entry breaks every update.
  SIGNATURE="$("$SIGN_UPDATE" -p --ed-key-file "$UPDATE_SIGNING_KEY_PATH" "$DMG")"
  BUILD="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$APP/Contents/Info.plist")"
  MINIMUM_SYSTEM="$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$APP/Contents/Info.plist")"
  LENGTH="$(stat -f %z "$DMG")"
  [[ -n "$SIGNATURE" && "$BUILD" =~ ^[0-9]+$ && -n "$MINIMUM_SYSTEM" ]] || { echo "could not sign $DMG as an update" >&2; exit 1; }
  cat > "${DMG%.dmg}.update.json" <<EOF
{
  "build": $BUILD,
  "version": "$VERSION",
  "length": $LENGTH,
  "edSignature": "$SIGNATURE",
  "minimumSystemVersion": "$MINIMUM_SYSTEM"
}
EOF
fi

echo "$DMG"
