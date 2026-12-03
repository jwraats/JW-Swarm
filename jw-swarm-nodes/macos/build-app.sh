#!/usr/bin/env bash
# Build JWSwarmNode and wrap it in a proper .app bundle so the menu-bar agent
# works reliably. Running the bare `swift run` binary does NOT register a
# clickable status-bar menu on macOS; an LSUIElement .app bundle is required.
#
# Usage:
#   ./build-app.sh [debug|release] [--dmg]
#
# Environment (all optional):
#   VERSION              Marketing version written to Info.plist (default 0.1.0).
#                        A leading "nodes-v" or "v" is stripped, so a git tag works.
#   BUILD_NUMBER         CFBundleVersion (default 1).
#   MACOS_SIGN_IDENTITY  "Developer ID Application: ..." identity in the keychain.
#                        Without it the app is ad-hoc signed, which Gatekeeper
#                        blocks on other Macs.
#   Notarization (only with MACOS_SIGN_IDENTITY and --dmg), either:
#   NOTARY_PROFILE       a `xcrun notarytool store-credentials` keychain profile, or
#   APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD  (app-specific password).
set -euo pipefail

cd "$(dirname "$0")"

APP_NAME="JWSwarmNode"
CONFIG="debug"
MAKE_DMG=false
for arg in "$@"; do
  case "$arg" in
    debug|release) CONFIG="$arg" ;;
    --dmg) MAKE_DMG=true ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

VERSION="${VERSION:-0.1.0}"
VERSION="${VERSION#nodes-v}"
VERSION="${VERSION#v}"
BUILD_NUMBER="${BUILD_NUMBER:-1}"
ICON_SVG="Sources/JWSwarmNode/Resources/JWIcon.svg"

echo "Building ($CONFIG, version $VERSION)..."
swift build -c "$CONFIG"
BIN_DIR="$(swift build -c "$CONFIG" --show-bin-path)"
BIN="$BIN_DIR/$APP_NAME"

APP_BUNDLE="build/$APP_NAME.app"
rm -rf "$APP_BUNDLE"
mkdir -p "$APP_BUNDLE/Contents/MacOS" "$APP_BUNDLE/Contents/Resources" "$APP_BUNDLE/Contents/Frameworks"

cp "$BIN" "$APP_BUNDLE/Contents/MacOS/$APP_NAME"
chmod +x "$APP_BUNDLE/Contents/MacOS/$APP_NAME"

# Copy SwiftPM-generated resource bundle(s) into Resources (codesign-safe
# location). Icon loading resolves this path directly.
for b in "$BIN_DIR"/*.bundle; do
  [ -e "$b" ] || continue
  cp -R "$b" "$APP_BUNDLE/Contents/Resources/"
done

# llama.swift ships llama.cpp as a dynamic xcframework. SwiftPM leaves
# llama.framework next to the binary and links it via @rpath, which only
# resolves inside .build. Embed every framework in Contents/Frameworks and add
# the standard app rpath so the bundle runs on any Mac.
FOUND_FRAMEWORK=false
for f in "$BIN_DIR"/*.framework; do
  [ -e "$f" ] || continue
  FOUND_FRAMEWORK=true
  cp -R "$f" "$APP_BUNDLE/Contents/Frameworks/"
done
if $FOUND_FRAMEWORK; then
  install_name_tool -add_rpath "@executable_path/../Frameworks" \
    "$APP_BUNDLE/Contents/MacOS/$APP_NAME" 2>/dev/null || true
else
  rmdir "$APP_BUNDLE/Contents/Frameworks"
fi

# Build a macOS app icon from the SVG source.
if [ -f "$ICON_SVG" ]; then
  TMP_DIR=$(mktemp -d)
  ICONSET_DIR="$TMP_DIR/AppIcon.iconset"
  mkdir -p "$ICONSET_DIR"
  BASE_PNG="$TMP_DIR/icon_1024.png"

  sips -s format png "$ICON_SVG" --out "$BASE_PNG" >/dev/null

  for spec in 16:16x16 32:16x16@2x 32:32x32 64:32x32@2x 128:128x128 \
              256:128x128@2x 256:256x256 512:256x256@2x 512:512x512; do
    size="${spec%%:*}"; name="${spec#*:}"
    sips -z "$size" "$size" "$BASE_PNG" --out "$ICONSET_DIR/icon_$name.png" >/dev/null
  done
  cp "$BASE_PNG" "$ICONSET_DIR/icon_512x512@2x.png"

  iconutil -c icns "$ICONSET_DIR" -o "$APP_BUNDLE/Contents/Resources/AppIcon.icns"
  rm -rf "$TMP_DIR"
fi

cat > "$APP_BUNDLE/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>en</string>
  <key>CFBundleExecutable</key>
  <string>$APP_NAME</string>
  <key>CFBundleIdentifier</key>
  <string>com.jwraats.jwswarmnode</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleIconFile</key>
  <string>AppIcon</string>
  <key>CFBundleName</key>
  <string>JW Swarm Node</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>$VERSION</string>
  <key>CFBundleVersion</key>
  <string>$BUILD_NUMBER</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.3</string>
  <key>LSUIElement</key>
  <true/>
</dict>
</plist>
PLIST

# Sign: Developer ID with hardened runtime when an identity is given, ad-hoc
# otherwise (stable code identity for local runs).
if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
  echo "Signing with: $MACOS_SIGN_IDENTITY"
  if [ -d "$APP_BUNDLE/Contents/Frameworks" ]; then
    for f in "$APP_BUNDLE/Contents/Frameworks"/*.framework; do
      codesign --force --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$f"
    done
  fi
  codesign --force --options runtime --timestamp --sign "$MACOS_SIGN_IDENTITY" "$APP_BUNDLE"
else
  echo "MACOS_SIGN_IDENTITY not set; ad-hoc signing (Gatekeeper will block this build on other Macs)."
  codesign --force --deep --sign - "$APP_BUNDLE"
fi
codesign --verify --deep --strict --verbose=2 "$APP_BUNDLE"

echo "Built $APP_BUNDLE"

if $MAKE_DMG; then
  DMG="build/$APP_NAME-$VERSION.dmg"
  rm -f "$DMG"
  STAGE=$(mktemp -d)
  cp -R "$APP_BUNDLE" "$STAGE/"
  ln -s /Applications "$STAGE/Applications"
  hdiutil create -volname "JW Swarm Node" -srcfolder "$STAGE" -ov -format UDZO "$DMG"
  rm -rf "$STAGE"

  if [ -n "${MACOS_SIGN_IDENTITY:-}" ]; then
    codesign --force --timestamp --sign "$MACOS_SIGN_IDENTITY" "$DMG"
    NOTARY_ARGS=()
    if [ -n "${NOTARY_PROFILE:-}" ]; then
      NOTARY_ARGS=(--keychain-profile "$NOTARY_PROFILE")
    elif [ -n "${APPLE_ID:-}" ] && [ -n "${APPLE_TEAM_ID:-}" ] && [ -n "${APPLE_APP_PASSWORD:-}" ]; then
      NOTARY_ARGS=(--apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" --password "$APPLE_APP_PASSWORD")
    fi
    if [ ${#NOTARY_ARGS[@]} -gt 0 ]; then
      echo "Notarizing $DMG..."
      xcrun notarytool submit "$DMG" "${NOTARY_ARGS[@]}" --wait
      xcrun stapler staple "$DMG"
      xcrun stapler validate "$DMG"
    else
      echo "No notarization credentials; $DMG is signed but not notarized."
    fi
  fi
  echo "Built $DMG"
else
  echo "Launch with: open \"$APP_BUNDLE\""
fi
