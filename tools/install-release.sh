#!/usr/bin/env bash
# Fast prebuilt installer for Axle on Apple Silicon macOS (no Rust toolchain required):
#   1. Downloads the latest GitHub Release tarball and verifies its SHA-256 checksum
#   2. Ensures a local code-signing identity ("Axle Local Signing") exists in login keychain
#   3. Assembles and signs ~/Applications/Axle.app, axle, and axle-mcp
#   4. Installs the LaunchAgent (com.orellius.axle.agent) and Antigravity plugin if present
#   5. Runs `axle doctor`
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/Orellius/axle/main/tools/install-release.sh | bash
#   AXLE_VERSION=v0.4.0 bash tools/install-release.sh

set -euo pipefail

REPO="Orellius/axle"
IDENTITY="${AXLE_SIGN_IDENTITY:-Axle Local Signing}"
KEYCHAIN="$HOME/Library/Keychains/login.keychain-db"
APP="${AXLE_APP:-$HOME/Applications/Axle.app}"
BUNDLE_ID="com.orellius.axle.agent"
BIN="$HOME/Library/Application Support/axle/bin"

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "error: Axle runs on macOS only." >&2
  exit 1
fi

if [[ "$(uname -m)" != "arm64" ]]; then
  echo "error: prebuilt releases currently target Apple Silicon (arm64). Build from source with tools/install.sh." >&2
  exit 1
fi

for cmd in curl tar shasum codesign security openssl; do
  if ! command -v "$cmd" >/dev/null 2>&1; then
    echo "error: missing required tool '$cmd'." >&2
    exit 1
  fi
done

resolve_tag() {
  if [[ -n "${AXLE_VERSION:-}" ]]; then
    echo "$AXLE_VERSION"
    return 0
  fi
  local tag
  tag="$(curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
    | sed -n 's/.*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' | head -1)"
  if [[ -z "$tag" ]]; then
    echo "error: could not determine latest release tag from GitHub. Set AXLE_VERSION=v0.4.0 explicitly." >&2
    exit 1
  fi
  echo "$tag"
}

ensure_signing_identity() {
  if security find-identity -v -p codesigning "$KEYCHAIN" 2>/dev/null | grep -Fq "\"$IDENTITY\""; then
    echo "ok   signing identity '$IDENTITY' already present in login keychain"
    return 0
  fi

  echo "info creating local code-signing certificate '$IDENTITY' in login keychain..."
  local certdir
  certdir="$(mktemp -d "${TMPDIR:-/tmp}/axle-cert.XXXXXX")"
  trap 'rm -rf "$certdir"' RETURN

  cat >"$certdir/cert.cfg" <<EOF
[ req ]
default_bits       = 2048
distinguished_name = dn
x509_extensions    = codesign
prompt             = no

[ dn ]
CN = $IDENTITY

[ codesign ]
keyUsage         = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
basicConstraints = critical, CA:false
EOF

  openssl req -x509 -newkey rsa:2048 -nodes \
    -keyout "$certdir/key.pem" \
    -out "$certdir/cert.pem" \
    -days 3650 \
    -config "$certdir/cert.cfg" >/dev/null 2>&1

  openssl pkcs12 -export -legacy \
    -inkey "$certdir/key.pem" \
    -in "$certdir/cert.pem" \
    -out "$certdir/id.p12" \
    -passout pass:axle >/dev/null 2>&1

  security import "$certdir/id.p12" -k "$KEYCHAIN" -P axle -T /usr/bin/codesign >/dev/null
  security add-trusted-cert -d -r trustRoot -p codeSign -k "$KEYCHAIN" "$certdir/cert.pem" >/dev/null
  echo "ok   created and trusted '$IDENTITY'"
}

TAG="$(resolve_tag)"
VERSION="${TAG#v}"
PKG="axle-${TAG}-aarch64-apple-darwin"
BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"

WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/axle-install.XXXXXX")"
trap 'rm -rf "$WORKDIR"' EXIT

echo "==> Downloading Axle ${TAG} (macOS arm64)"
curl -fsSL "${BASE_URL}/${PKG}.tar.gz" -o "${WORKDIR}/${PKG}.tar.gz"
curl -fsSL "${BASE_URL}/SHA256SUMS.txt" -o "${WORKDIR}/SHA256SUMS.txt"

echo "==> Verifying SHA-256 checksum"
(cd "$WORKDIR" && shasum -a 256 -c SHA256SUMS.txt)

tar -C "$WORKDIR" -xzf "${WORKDIR}/${PKG}.tar.gz"
SRC="${WORKDIR}/${PKG}"
xattr -dr com.apple.quarantine "$SRC" 2>/dev/null || true

ensure_signing_identity

echo "==> Installing and signing ${APP}"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
rm -f "$APP/Contents/MacOS/axle-agent" "$APP/Contents/Resources/Axle.icns"
cp "$SRC/axle-agent" "$APP/Contents/MacOS/axle-agent"
cp "$SRC/assets/icon/Axle.icns" "$APP/Contents/Resources/Axle.icns"
chmod 755 "$APP/Contents/MacOS/axle-agent"

cat >"$APP/Contents/Info.plist" <<PLIST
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

mkdir -p "$BIN"
for b in axle-mcp axle; do
  rm -f "${BIN:?}/${b:?}"
  cp "$SRC/$b" "$BIN/$b"
  chmod 755 "$BIN/$b"
done
codesign --force -i "com.orellius.axle.mcp" -s "$IDENTITY" "$BIN/axle-mcp" 2>/dev/null
codesign --force -i "com.orellius.axle.cli" -s "$IDENTITY" "$BIN/axle" 2>/dev/null

AGY_PLUGINS_DIR="$HOME/.gemini/config/plugins"
if [[ -d "$AGY_PLUGINS_DIR" && -d "$SRC/plugin" ]]; then
  echo "==> Installing Antigravity plugin to $AGY_PLUGINS_DIR/axle"
  rm -rf "$AGY_PLUGINS_DIR/axle"
  cp -R "$SRC/plugin" "$AGY_PLUGINS_DIR/axle"
fi

echo "==> Installing LaunchAgent"
"$BIN/axle" install
if launchctl print "gui/$(id -u)/$BUNDLE_ID" >/dev/null 2>&1; then
  launchctl kickstart -k "gui/$(id -u)/$BUNDLE_ID"
fi

echo "==> Verifying installation with axle doctor"
if ! "$BIN/axle" doctor; then
  echo ""
  echo "Note: if Accessibility or Screen Recording is not granted yet, run:"
  echo "  \"$BIN/axle\" request-grants"
fi

echo ""
echo "MCP server binary: $BIN/axle-mcp"
echo "CLI binary:        $BIN/axle"
