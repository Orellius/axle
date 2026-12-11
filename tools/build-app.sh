#!/usr/bin/env bash
# Builds the axle agent into a signed bundle at a FIXED path (~/Applications/Axle.app), so its
# TCC grants (Accessibility, Screen Recording) survive rebuilds: the designated requirement is
# pinned to the bundle id and the local certificate "Axle Local Signing", not to the code hash.
# Also builds the `axle` CLI, `axle-mcp`, and `fixture-app` into target/release.
#
# Usage: tools/build-app.sh            build, sign, print the requirement
#        tools/build-app.sh --restart  also restart the running LaunchAgent
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
APP="${AXLE_APP:-$HOME/Applications/Axle.app}"
IDENTITY="${AXLE_SIGN_IDENTITY:-Axle Local Signing}"
BUNDLE_ID="com.orellius.axle.agent"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)"

security find-identity -v -p codesigning | grep -qF "$IDENTITY" || {
  echo "error: signing identity '$IDENTITY' not found (create local cert 'Axle Local Signing' in Keychain; see README.md)" >&2; exit 1; }

[ -f "$root/assets/icon/Axle.icns" ] || {
  echo "error: assets/icon/Axle.icns missing" >&2; exit 1; }

cargo build --release --quiet --manifest-path "$root/Cargo.toml" -p axle-agent -p axle-cli -p axle-mcp -p fixture-app

mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
# Replace, never overwrite in place: writing into the running agent's inode can get it killed
# for an invalid code signature.
rm -f "$APP/Contents/MacOS/axle-agent"
cp "$root/target/release/axle-agent" "$APP/Contents/MacOS/axle-agent"
# The app icon (assets/icon/Axle.icns).
rm -f "$APP/Contents/Resources/Axle.icns"
cp "$root/assets/icon/Axle.icns" "$APP/Contents/Resources/Axle.icns"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleExecutable</key><string>axle-agent</string>
  <key>CFBundleIdentifier</key><string>$BUNDLE_ID</string>
  <key>CFBundleName</key><string>Axle</string>
  <key>CFBundleDisplayName</key><string>Axle</string>
  <key>CFBundleIconFile</key><string>Axle</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$VERSION</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
</dict></plist>
PLIST

codesign --force -s "$IDENTITY" "$APP" 2>/dev/null
codesign --verify --strict "$APP"
codesign -d -r- "$APP" 2>&1 | sed -n 's/^#* *designated => /requirement: /p'
echo "built: $APP"
# Sign axle-mcp and axle with the same local signing identity so axle-agent's
# LOCAL_PEERTOKEN + SecCodeCopyGuestWithAttributes peer verification accepts them.
codesign --force -i "com.orellius.axle.mcp" -s "$IDENTITY" "$root/target/release/axle-mcp" 2>/dev/null
codesign --force -i "com.orellius.axle.cli" -s "$IDENTITY" "$root/target/release/axle" 2>/dev/null
# The MCP server and the CLI, where the plugin's launcher (plugin/bin/axle-mcp) finds them.
# Replaced, not overwritten: a running axle-mcp keeps its old inode.
BIN="$HOME/Library/Application Support/axle/bin"
mkdir -p "$BIN"
for b in axle-mcp axle; do
  rm -f "${BIN:?}/${b:?}"
  cp "$root/target/release/$b" "$BIN/$b"
done
echo "cli:   $root/target/release/axle"
echo "mcp:   $BIN/axle-mcp"

if [ "${1:-}" = "--restart" ] && launchctl print "gui/$(id -u)/$BUNDLE_ID" >/dev/null 2>&1; then
  launchctl kickstart -k "gui/$(id -u)/$BUNDLE_ID"
  echo "restarted the LaunchAgent"
fi
