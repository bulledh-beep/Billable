#!/bin/bash
# Builds the release app and its disk image: release/Billable.app and
# release/Billable-<version>-universal.dmg. The app is universal, with one
# binary that runs natively on both Apple Silicon (arm64) and Intel (x86_64).
# Usage: scripts/bundle.sh [--no-dmg]
# BILLABLE_SLICES=<dir> uses slices already built at <dir>/<target>/billable.
# It never opens the app (the release build uses the real data folder).
set -euo pipefail
cd "$(dirname "$0")/.."

VERSION=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -1)
TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
SLICES=()
for T in "${TARGETS[@]}"; do
  if [[ -n "${BILLABLE_SLICES:-}" ]]; then
    # CI builds each slice on its own Mac at the same time, then hands them here.
    SLICES+=("$BILLABLE_SLICES/$T/billable")
  else
    SLICES+=("$(scripts/build-slice.sh "$T" "${BILLABLE_PROFILE:-release}")")
  fi
done

OUT=release
APP="$OUT/Billable.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
lipo -create "${SLICES[@]}" -output "$APP/Contents/MacOS/billable"
chmod +x "$APP/Contents/MacOS/billable"
lipo "$APP/Contents/MacOS/billable" -verify_arch arm64 x86_64
cp ../resources/icon.icns "$APP/Contents/Resources/icon.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>com.billable.app</string>
  <key>CFBundleName</key><string>Billable</string>
  <key>CFBundleDisplayName</key><string>Billable</string>
  <key>CFBundleExecutable</key><string>billable</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.productivity</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>Billable uses the microphone so you can dictate in FeedHQ.</string>
  <key>NSAppleEventsUsageDescription</key><string>Billable sends your FeedHQ texts and tapbacks through Messages.</string>
  <key>NSSpeechRecognitionUsageDescription</key><string>Billable turns your speech into text when you dictate in FeedHQ, and puts voice messages texted to FeedHQ into words on this Mac.</string>
  <key>CFBundleURLTypes</key>
  <array><dict>
    <key>CFBundleURLName</key><string>Billable</string>
    <key>CFBundleURLSchemes</key><array><string>billable</string></array>
  </dict></array>
</dict></plist>
PLIST
# Signed with Billable's own certificate, so the app's designated requirement
# is the same in every build and macOS keeps Full Disk Access, Accessibility
# and the rest across updates. (Ad-hoc signing ties each grant to one build's
# hash, so every update looks like a new app.) The certificate is
# self-signed; its private key would be the BILLABLE_SIGNING_P12 secret.
# Without that secret the app is signed ad-hoc, as before.
if [[ -n "${BILLABLE_SIGNING_P12:-}" ]]; then
  KC_DIR=$(mktemp -d)
  KC="$KC_DIR/billable-signing.keychain-db"
  KC_PW=$(openssl rand -hex 16)
  security create-keychain -p "$KC_PW" "$KC"
  security set-keychain-settings -lut 3600 "$KC"
  security unlock-keychain -p "$KC_PW" "$KC"
  printf '%s' "$BILLABLE_SIGNING_P12" | base64 --decode > "$KC_DIR/signing.p12"
  security import "$KC_DIR/signing.p12" -k "$KC" -P "${BILLABLE_SIGNING_PASSWORD:-billable}" -T /usr/bin/codesign >/dev/null
  rm -f "$KC_DIR/signing.p12"
  security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$KC_PW" "$KC" >/dev/null
  # The certificate's own hash, unless given: every build signed with it
  # carries the same requirement.
  SIGN_SHA1=${BILLABLE_SIGNING_SHA1:-$(security find-certificate -a -Z "$KC" | awk '/SHA-1 hash:/ {print $3; exit}')}
  [[ -n "$SIGN_SHA1" ]] || { echo "No certificate in BILLABLE_SIGNING_P12." >&2; exit 1; }
  REQUIREMENT="designated => identifier \"com.billable.app\" and certificate leaf = H\"$SIGN_SHA1\""
  OLD_KCS=$(security list-keychains -d user | tr -d '"')
  # shellcheck disable=SC2086
  security list-keychains -d user -s "$KC" $OLD_KCS
  codesign --force --deep --keychain "$KC" --sign "$SIGN_SHA1" -r="$REQUIREMENT" "$APP"
  # shellcheck disable=SC2086
  security list-keychains -d user -s $OLD_KCS
  security delete-keychain "$KC"
  rm -rf "$KC_DIR"
  codesign -d -r- "$APP" 2>&1 | grep -qi "certificate leaf = H\"$SIGN_SHA1\"" || { echo "Billable.app isn't signed with Billable's certificate." >&2; exit 1; }
elif [[ -n "${BILLABLE_REQUIRE_SIGNING:-}" ]]; then
  echo "BILLABLE_SIGNING_P12 isn't set: a release must be signed with Billable's certificate." >&2
  exit 1
else
  echo "warning: signed ad-hoc; macOS permissions won't carry over to another build" >&2
  codesign --force --deep --sign - "$APP"
fi
echo "$APP ($(du -sh "$APP" | cut -f1), $(lipo -archs "$APP/Contents/MacOS/billable"))"

if [[ " ${*:-} " != *" --no-dmg "* ]]; then
  DMG="$OUT/Billable-$VERSION-universal.dmg"
  STAGE=$(mktemp -d)
  cp -R "$APP" "$STAGE/"
  ln -s /Applications "$STAGE/Applications"
  rm -f "$DMG"
  # GitHub's Macs sometimes answer "Resource busy" here; try a few times.
  for try in 1 2 3 4 5; do
    if hdiutil create -volname Billable -srcfolder "$STAGE" -fs HFS+ -format UDZO -ov "$DMG" >/dev/null; then
      break
    fi
    [[ $try == 5 ]] && exit 1
    echo "hdiutil busy, trying again ($try)"
    sleep $((try * 5))
  done
  rm -rf "$STAGE"
  echo "$DMG ($(du -sh "$DMG" | cut -f1))"
fi
